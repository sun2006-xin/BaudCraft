//! Multi-threaded serial session engine with isolated control/data channels,
//! reader-side direct disk logging, and generation-guarded periodic TX.

use std::any::Any;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use baudcraft_core::{
    Direction, RawChunk, SerialControl, TransportCanceller, TransportError, TransportReader,
    TransportState, TransportWriter, format_timestamp_prefix,
};
use crossbeam_channel::{Receiver, RecvTimeoutError, SendTimeoutError, Sender, TrySendError};
use spin_sleep::SpinSleeper;

use crate::TransportParts;

/// Default bounded capacity for the UI RX/echo display channel.
pub const DEFAULT_RX_CAP: usize = 4096;
/// Default bounded capacity for the outbound TX command channel.
pub const DEFAULT_TX_CAP: usize = 256;
/// Default bounded capacity for the reader-to-disk logging channel.
pub const DEFAULT_LOG_CAP: usize = 4096;
/// Minimum permitted periodic transmission interval (`1 ms`).
pub const MIN_PERIODIC_TX_INTERVAL: Duration = Duration::from_millis(1);
/// Maximum permitted periodic transmission interval (`24 hours` / `86_400_000 ms`).
pub const MAX_PERIODIC_TX_INTERVAL: Duration = Duration::from_secs(86_400);

const READER_BUF_SIZE: usize = 4096;
/// Final precision trim window handed to `SpinSleeper` after kernel-parked coarse wait.
const TIMER_SPIN_TAIL: Duration = Duration::from_millis(2);
const LOG_BACKPRESSURE_TIMEOUT: Duration = Duration::from_millis(5);
const RATE_WINDOW_BUCKETS: usize = 10;
const RATE_BUCKET_MS: u64 = 100;

const LOG_MODE_OFF: u8 = 0;
const LOG_MODE_RAW_BINARY: u8 = 1;
const LOG_MODE_TEXT_LOG: u8 = 2;

/// UI wakeup callback invoked whenever new RX/TX chunks or transport state transitions arrive.
pub type RepaintHook = Arc<dyn Fn() + Send + Sync>;

/// Channel capacities for [`SessionEngine`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionCapacities {
    pub rx_cap: usize,
    pub tx_cap: usize,
    pub log_cap: usize,
}

impl Default for SessionCapacities {
    fn default() -> Self {
        Self {
            rx_cap: DEFAULT_RX_CAP,
            tx_cap: DEFAULT_TX_CAP,
            log_cap: DEFAULT_LOG_CAP,
        }
    }
}

/// Disk capture sink configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogSinkConfig {
    /// Captures raw `Direction::Rx` bytes verbatim (binary capture `.bin`).
    RawBinary(PathBuf),
    /// Captures timestamped human-readable `[RX]` / `[TX]` text lines (`.log`).
    TextLog(PathBuf),
}

impl LogSinkConfig {
    fn path(&self) -> &Path {
        match self {
            Self::RawBinary(path) | Self::TextLog(path) => path.as_path(),
        }
    }
}

/// Point-in-time throughput and backpressure statistics for an active session.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct SessionStatsSnapshot {
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    pub rx_bps: f64,
    pub tx_bps: f64,
    pub rx_dropped: u64,
    pub tx_dropped: u64,
}

#[derive(Debug, Clone)]
struct TxEnvelope {
    generation: u64,
    payload: Vec<u8>,
}

enum ActiveSinkKind {
    RawBinary,
    TextLog,
}

struct ActiveSink {
    kind: ActiveSinkKind,
    path: PathBuf,
    writer: BufWriter<File>,
}

impl ActiveSink {
    fn open(config: &LogSinkConfig) -> Result<Self, TransportError> {
        let (kind, path) = match config {
            LogSinkConfig::RawBinary(p) => (ActiveSinkKind::RawBinary, p.clone()),
            LogSinkConfig::TextLog(p) => (ActiveSinkKind::TextLog, p.clone()),
        };

        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&path)
            .map_err(|err| {
                TransportError::Io(format!(
                    "failed to open disk log '{}': {err}",
                    path.display()
                ))
            })?;

        Ok(Self {
            kind,
            path,
            writer: BufWriter::new(file),
        })
    }

    fn mode(&self) -> u8 {
        match self.kind {
            ActiveSinkKind::RawBinary => LOG_MODE_RAW_BINARY,
            ActiveSinkKind::TextLog => LOG_MODE_TEXT_LOG,
        }
    }

    fn write_chunk(&mut self, chunk: &RawChunk) -> Result<(), TransportError> {
        let result = match self.kind {
            ActiveSinkKind::RawBinary => {
                if chunk.direction != Direction::Rx {
                    return Ok(());
                }
                self.writer.write_all(&chunk.data)
            }
            ActiveSinkKind::TextLog => {
                let prefix = format_timestamp_prefix(chunk.timestamp_ns);
                let dir = match chunk.direction {
                    Direction::Rx => "[RX]",
                    Direction::Tx => "[TX]",
                };
                let text = String::from_utf8_lossy(&chunk.data);
                if text.ends_with('\n') {
                    write!(self.writer, "{prefix}{dir} {text}")
                } else {
                    writeln!(self.writer, "{prefix}{dir} {text}")
                }
            }
        };

        result.map_err(|err| {
            TransportError::Io(format!(
                "failed to write disk log '{}': {err}",
                self.path.display()
            ))
        })
    }

    fn flush(&mut self) -> Result<(), TransportError> {
        self.writer.flush().map_err(|err| {
            TransportError::Io(format!(
                "failed to flush disk log '{}': {err}",
                self.path.display()
            ))
        })
    }
}

fn paths_refer_to_same_file(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    if let (Ok(ca), Ok(cb)) = (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        return ca == cb;
    }
    #[cfg(windows)]
    {
        a.to_string_lossy()
            .eq_ignore_ascii_case(&b.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn panic_payload_message(payload: Box<dyn Any + Send>) -> String {
    if let Some(msg) = payload.downcast_ref::<&str>() {
        (*msg).to_string()
    } else if let Some(msg) = payload.downcast_ref::<String>() {
        msg.clone()
    } else {
        "unknown non-string panic payload".to_string()
    }
}

enum LogMsg {
    Chunk(RawChunk),
    OpenSink {
        config: LogSinkConfig,
        ack: Sender<Result<(), TransportError>>,
    },
    CloseSink {
        ack: Sender<Result<(), TransportError>>,
    },
    FlushAndShutdown,
}

/// Fixed-size 1-second sliding window throughput tracker (`10 x 100ms` buckets).
struct SlidingRateWindow {
    epoch: Instant,
    buckets: [(u64, u64); RATE_WINDOW_BUCKETS],
}

impl SlidingRateWindow {
    fn new(epoch: Instant) -> Self {
        Self {
            epoch,
            buckets: [(u64::MAX, 0); RATE_WINDOW_BUCKETS],
        }
    }

    fn record(&mut self, bytes: u64) {
        if bytes == 0 {
            return;
        }
        let now_ms = self.epoch.elapsed().as_millis() as u64;
        let slot = now_ms / RATE_BUCKET_MS;
        let idx = (slot as usize) % RATE_WINDOW_BUCKETS;
        let entry = &mut self.buckets[idx];
        if entry.0 == slot {
            entry.1 = entry.1.saturating_add(bytes);
        } else {
            *entry = (slot, bytes);
        }
    }

    fn bytes_per_second(&self) -> f64 {
        let now_ms = self.epoch.elapsed().as_millis() as u64;
        let current_slot = now_ms / RATE_BUCKET_MS;
        let mut total = 0u64;
        for &(slot, bytes) in &self.buckets {
            if slot != u64::MAX
                && slot <= current_slot
                && current_slot.saturating_sub(slot) < RATE_WINDOW_BUCKETS as u64
            {
                total = total.saturating_add(bytes);
            }
        }
        total as f64
    }
}

struct SessionShared {
    epoch_instant: Instant,
    epoch_wall_ns: u64,
    active_tx_gen: AtomicU64,
    rx_bytes: AtomicU64,
    tx_bytes: AtomicU64,
    rx_dropped: AtomicU64,
    tx_dropped: AtomicU64,
    log_dropped: AtomicU64,
    log_errors: AtomicU64,
    state_dropped: AtomicU64,
    rx_rate: Mutex<SlidingRateWindow>,
    tx_rate: Mutex<SlidingRateWindow>,
    log_mode: AtomicU8,
    shutting_down: AtomicBool,
    terminal_state_emitted: AtomicBool,
    state_tx: Sender<TransportState>,
    repaint_hook: RwLock<Option<RepaintHook>>,
    /// Leaf condition variable waking any kernel-parked periodic TX timer immediately on
    /// stop, external TX generation bump, or session shutdown.
    tx_timer_wakeup_mutex: Mutex<()>,
    tx_timer_wakeup_cvar: Condvar,
}

impl SessionShared {
    fn new(state_tx: Sender<TransportState>, initial_log_mode: u8) -> Self {
        let epoch_instant = Instant::now();
        let epoch_wall_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
            .unwrap_or(0);
        Self {
            epoch_instant,
            epoch_wall_ns,
            active_tx_gen: AtomicU64::new(1),
            rx_bytes: AtomicU64::new(0),
            tx_bytes: AtomicU64::new(0),
            rx_dropped: AtomicU64::new(0),
            tx_dropped: AtomicU64::new(0),
            log_dropped: AtomicU64::new(0),
            log_errors: AtomicU64::new(0),
            state_dropped: AtomicU64::new(0),
            rx_rate: Mutex::new(SlidingRateWindow::new(epoch_instant)),
            tx_rate: Mutex::new(SlidingRateWindow::new(epoch_instant)),
            log_mode: AtomicU8::new(initial_log_mode),
            shutting_down: AtomicBool::new(false),
            terminal_state_emitted: AtomicBool::new(false),
            state_tx,
            repaint_hook: RwLock::new(None),
            tx_timer_wakeup_mutex: Mutex::new(()),
            tx_timer_wakeup_cvar: Condvar::new(),
        }
    }

    fn log_mode(&self) -> u8 {
        self.log_mode.load(Ordering::Acquire)
    }

    fn set_log_mode(&self, mode: u8) {
        self.log_mode.store(mode, Ordering::Release);
    }

    fn wake_periodic_timers(&self) {
        let _guard = self
            .tx_timer_wakeup_mutex
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.tx_timer_wakeup_cvar.notify_all();
    }

    fn now_timestamp_ns(&self) -> u64 {
        let elapsed_ns = u64::try_from(self.epoch_instant.elapsed().as_nanos()).unwrap_or(u64::MAX);
        self.epoch_wall_ns.saturating_add(elapsed_ns)
    }

    fn notify_repaint(&self) {
        let hook = self
            .repaint_hook
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(cb) = hook {
            cb();
        }
    }

    fn emit_state(&self, state: TransportState) {
        match self.state_tx.send(state) {
            Ok(()) => self.notify_repaint(),
            Err(_) => {
                self.state_dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    fn emit_terminal_error(&self, err: TransportError) {
        if !self.terminal_state_emitted.swap(true, Ordering::AcqRel) {
            self.emit_state(TransportState::Error(err));
        }
    }

    fn emit_clean_disconnected(&self) {
        if !self.terminal_state_emitted.swap(true, Ordering::AcqRel) {
            self.emit_state(TransportState::Disconnected);
        }
    }

    fn record_log_error(&self, err: TransportError) {
        self.log_errors.fetch_add(1, Ordering::Relaxed);
        self.emit_state(TransportState::Error(err));
    }

    fn record_rx_bytes(&self, len: u64) {
        {
            let mut rate = self.rx_rate.lock().unwrap_or_else(PoisonError::into_inner);
            rate.record(len);
        }
        // Release store publishes prior `log_tx`/`rx_tx`/`notify_repaint`/`rx_rate` updates
        // to any observer reading `rx_bytes` via `Ordering::Acquire` in `stats()`.
        self.rx_bytes.fetch_add(len, Ordering::Release);
    }

    fn record_tx_bytes(&self, len: u64) {
        {
            let mut rate = self.tx_rate.lock().unwrap_or_else(PoisonError::into_inner);
            rate.record(len);
        }
        // Release store publishes prior `log_tx`/`rx_tx`/`notify_repaint`/`tx_rate` updates
        // to any observer reading `tx_bytes` via `Ordering::Acquire` in `stats()`.
        self.tx_bytes.fetch_add(len, Ordering::Release);
    }

    fn handle_logger_disconnect(&self) {
        self.log_dropped.fetch_add(1, Ordering::Relaxed);
        if !self.shutting_down.load(Ordering::Acquire) {
            let prev_mode = self.log_mode.swap(LOG_MODE_OFF, Ordering::AcqRel);
            if prev_mode != LOG_MODE_OFF {
                self.record_log_error(TransportError::Io(
                    "disk logger channel disconnected unexpectedly while logging was active"
                        .to_string(),
                ));
            }
        }
    }

    fn forward_to_logger(&self, log_tx: &Sender<LogMsg>, chunk: RawChunk) {
        match log_tx.try_send(LogMsg::Chunk(chunk)) {
            Ok(()) => {}
            Err(TrySendError::Full(msg)) => {
                // Brief bounded backoff gives the async disk thread a chance to drain
                // without ever deadlocking the reader on a stalled storage device.
                match log_tx.send_timeout(msg, LOG_BACKPRESSURE_TIMEOUT) {
                    Ok(()) => {}
                    Err(SendTimeoutError::Timeout(_)) => {
                        self.log_dropped.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(SendTimeoutError::Disconnected(_)) => {
                        self.handle_logger_disconnect();
                    }
                }
            }
            Err(TrySendError::Disconnected(_)) => {
                self.handle_logger_disconnect();
            }
        }
    }
}

struct RunningFlagGuard(Arc<AtomicBool>);

impl Drop for RunningFlagGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Handle controlling an active periodic TX background timer thread.
///
/// Parks in the OS kernel via [`Condvar::wait_timeout_while`] for coarse intervals (near-zero CPU
/// usage and `< 1 ms` wake on stop/generation bump) and hands only the final `<= 2 ms` tail to
/// [`SpinSleeper`] for millisecond-accurate cadence.
pub struct TxTimerHandle {
    generation: u64,
    stop_flag: Arc<AtomicBool>,
    running: Arc<AtomicBool>,
    shared: Arc<SessionShared>,
    thread: Option<JoinHandle<()>>,
}

impl TxTimerHandle {
    fn spawn(
        interval: Duration,
        payload: Vec<u8>,
        generation: u64,
        tx_cmd_tx: Sender<TxEnvelope>,
        shared: Arc<SessionShared>,
    ) -> Result<Self, TransportError> {
        if interval < MIN_PERIODIC_TX_INTERVAL {
            return Err(TransportError::Io(format!(
                "periodic TX interval {interval:?} is below minimum {MIN_PERIODIC_TX_INTERVAL:?}"
            )));
        }
        if interval > MAX_PERIODIC_TX_INTERVAL {
            return Err(TransportError::Io(format!(
                "periodic TX interval {interval:?} exceeds maximum {MAX_PERIODIC_TX_INTERVAL:?}"
            )));
        }
        if payload.is_empty() {
            return Err(TransportError::Io(
                "periodic TX payload must not be empty".to_string(),
            ));
        }

        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop_flag);
        let running = Arc::new(AtomicBool::new(true));
        let running_clone = Arc::clone(&running);
        let shared_for_thread = Arc::clone(&shared);

        let handle = thread::Builder::new()
            .name("baudcraft-tx-timer".to_string())
            .spawn(move || {
                let _running_guard = RunningFlagGuard(running_clone);
                let sleeper = SpinSleeper::default();
                let mut next_tick = Instant::now();

                loop {
                    if stop_clone.load(Ordering::Acquire)
                        || shared_for_thread.shutting_down.load(Ordering::Acquire)
                        || shared_for_thread.active_tx_gen.load(Ordering::Acquire) != generation
                    {
                        break;
                    }

                    let envelope = TxEnvelope {
                        generation,
                        payload: payload.clone(),
                    };
                    match tx_cmd_tx.try_send(envelope) {
                        Ok(()) => {}
                        Err(TrySendError::Full(_)) => {
                            shared_for_thread.tx_dropped.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(TrySendError::Disconnected(_)) => break,
                    }

                    let now = Instant::now();
                    let Some(candidate_tick) = next_tick.checked_add(interval) else {
                        shared_for_thread.emit_terminal_error(TransportError::Io(format!(
                            "periodic TX timer deadline overflowed for interval {interval:?}"
                        )));
                        break;
                    };
                    next_tick = if candidate_tick <= now {
                        let Some(resynced) = now.checked_add(interval) else {
                            shared_for_thread.emit_terminal_error(TransportError::Io(format!(
                                "periodic TX timer resync deadline overflowed for interval {interval:?}"
                            )));
                            break;
                        };
                        resynced
                    } else {
                        candidate_tick
                    };

                    while !stop_clone.load(Ordering::Acquire)
                        && !shared_for_thread.shutting_down.load(Ordering::Acquire)
                        && shared_for_thread.active_tx_gen.load(Ordering::Acquire) == generation
                    {
                        let current = Instant::now();
                        if current >= next_tick {
                            break;
                        }
                        let remaining = next_tick.saturating_duration_since(current);
                        if remaining > TIMER_SPIN_TAIL {
                            let coarse = remaining - TIMER_SPIN_TAIL;
                            let guard = shared_for_thread
                                .tx_timer_wakeup_mutex
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner);
                            let (_guard, _wait_res) = shared_for_thread
                                .tx_timer_wakeup_cvar
                                .wait_timeout_while(guard, coarse, |_| {
                                    !stop_clone.load(Ordering::Acquire)
                                        && !shared_for_thread.shutting_down.load(Ordering::Acquire)
                                        && shared_for_thread.active_tx_gen.load(Ordering::Acquire)
                                            == generation
                                })
                                .unwrap_or_else(PoisonError::into_inner);
                        } else {
                            sleeper.sleep(remaining);
                            break;
                        }
                    }
                }
            })
            .map_err(|err| {
                TransportError::Io(format!("failed to spawn periodic TX timer thread: {err}"))
            })?;

        Ok(Self {
            generation,
            stop_flag,
            running,
            shared,
            thread: Some(handle),
        })
    }

    /// Generation identifier bound to this periodic sender.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Returns `true` if the background periodic timer thread is still alive and running.
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
            && self
                .thread
                .as_ref()
                .is_some_and(|handle| !handle.is_finished())
    }

    /// Signals the timer thread to stop immediately and joins it, surfacing any thread panic
    /// to the session control plane.
    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        self.shared.wake_periodic_timers();
        if let Some(handle) = self.thread.take()
            && let Err(payload) = handle.join()
        {
            let detail = panic_payload_message(payload);
            self.shared.emit_terminal_error(TransportError::Io(format!(
                "periodic TX timer thread panicked: {detail}"
            )));
        }
    }
}

impl Drop for TxTimerHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

struct SessionThreads {
    reader: Option<JoinHandle<()>>,
    writer: Option<JoinHandle<()>>,
    logger: Option<JoinHandle<()>>,
}

/// Multi-threaded full-duplex serial session engine.
///
/// Isolates high-priority control-plane state transitions (`unbounded` channel) from bounded
/// UI RX data delivery (`try_send` drop-on-full), reader-side direct disk logging (`BufWriter`),
/// and generation-guarded TX transmission.
pub struct SessionEngine {
    shared: Arc<SessionShared>,
    control: Arc<dyn SerialControl>,
    canceller: Arc<dyn TransportCanceller>,
    rx_rx: Receiver<RawChunk>,
    state_rx: Receiver<TransportState>,
    tx_cmd_tx: RwLock<Option<Sender<TxEnvelope>>>,
    log_tx: RwLock<Option<Sender<LogMsg>>>,
    periodic_tx: Mutex<Option<TxTimerHandle>>,
    threads: Mutex<SessionThreads>,
}

impl SessionEngine {
    /// Spawns a session engine with default channel capacities and no initial disk log sink.
    #[must_use]
    pub fn spawn_default(parts: TransportParts) -> Self {
        Self::spawn_with_log(parts, None)
    }

    /// Spawns a session engine with default channel capacities and an optional initial disk log sink.
    #[must_use]
    pub fn spawn_with_log(parts: TransportParts, log_sink: Option<LogSinkConfig>) -> Self {
        Self::spawn_with_capacities(parts, SessionCapacities::default(), log_sink)
    }

    /// Spawns a session engine with explicit channel capacities and an optional initial disk log sink.
    #[must_use]
    pub fn spawn_with_capacities(
        parts: TransportParts,
        caps: SessionCapacities,
        log_sink: Option<LogSinkConfig>,
    ) -> Self {
        let (reader, writer, control) = parts;
        // Extract the Send + Sync canceller handle BEFORE moving `reader` into the reader thread.
        let canceller = reader.canceller();

        let rx_cap = caps.rx_cap.max(1);
        let tx_cap = caps.tx_cap.max(1);
        let log_cap = caps.log_cap.max(1);

        let (state_tx, state_rx) = crossbeam_channel::unbounded::<TransportState>();
        let (rx_tx, rx_rx) = crossbeam_channel::bounded::<RawChunk>(rx_cap);
        let (tx_cmd_tx, tx_cmd_rx) = crossbeam_channel::bounded::<TxEnvelope>(tx_cap);
        let (log_tx, log_rx) = crossbeam_channel::bounded::<LogMsg>(log_cap);

        let mut initial_sink = None;
        let mut initial_open_error = None;
        if let Some(ref cfg) = log_sink {
            match ActiveSink::open(cfg) {
                Ok(sink) => initial_sink = Some(sink),
                Err(err) => initial_open_error = Some(err),
            }
        }

        let initial_mode = initial_sink.as_ref().map_or(LOG_MODE_OFF, ActiveSink::mode);
        let shared = Arc::new(SessionShared::new(state_tx, initial_mode));
        shared.emit_state(TransportState::Connected);
        if let Some(err) = initial_open_error {
            shared.record_log_error(err);
        }

        let logger_handle = spawn_logger_thread(log_rx, initial_sink, Arc::clone(&shared));
        let reader_handle =
            spawn_reader_thread(reader, rx_tx.clone(), log_tx.clone(), Arc::clone(&shared));
        let writer_handle = spawn_writer_thread(
            writer,
            tx_cmd_rx,
            rx_tx,
            log_tx.clone(),
            Arc::clone(&shared),
        );

        Self {
            shared,
            control,
            canceller,
            rx_rx,
            state_rx,
            tx_cmd_tx: RwLock::new(Some(tx_cmd_tx)),
            log_tx: RwLock::new(Some(log_tx)),
            periodic_tx: Mutex::new(None),
            threads: Mutex::new(SessionThreads {
                reader: Some(reader_handle),
                writer: Some(writer_handle),
                logger: Some(logger_handle),
            }),
        }
    }

    /// Non-blockingly pops the next queued RX or TX-echo [`RawChunk`] for UI display.
    #[must_use]
    pub fn try_recv_rx(&self) -> Option<RawChunk> {
        self.rx_rx.try_recv().ok()
    }

    /// Returns `true` if at least one RX or TX-echo [`RawChunk`] is queued for UI consumption.
    #[must_use]
    pub fn has_pending_rx(&self) -> bool {
        !self.rx_rx.is_empty()
    }

    /// Drains queued RX/TX-echo chunks into `on_chunk` within a per-frame time `budget`.
    ///
    /// Always processes at least one queued chunk (when available) before checking the deadline so
    /// even a tight or zero budget guarantees forward progress without starvation. Returns the
    /// number of drained chunks.
    pub fn drain_rx_with_budget(
        &self,
        budget: Duration,
        mut on_chunk: impl FnMut(RawChunk),
    ) -> usize {
        let start = Instant::now();
        let mut drained = 0usize;
        while let Some(chunk) = self.try_recv_rx() {
            on_chunk(chunk);
            drained += 1;
            if start.elapsed() >= budget {
                break;
            }
        }
        drained
    }

    /// Non-blockingly pops the next control-plane [`TransportState`] event.
    #[must_use]
    pub fn try_recv_state(&self) -> Option<TransportState> {
        self.state_rx.try_recv().ok()
    }

    /// Waits up to `timeout` for a [`TransportState::Error`] event on the isolated control channel.
    ///
    /// Non-error lifecycle states (such as initial [`TransportState::Connected`]) are skipped
    /// while waiting for an error state.
    #[must_use]
    pub fn wait_for_error_timeout(&self, timeout: Duration) -> Option<TransportState> {
        let deadline = Instant::now() + timeout;
        loop {
            match self.state_rx.recv_deadline(deadline) {
                Ok(state @ TransportState::Error(_)) => return Some(state),
                Ok(_) => continue,
                Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => return None,
            }
        }
    }

    /// Returns the shared out-of-band hardware line control interface (`DTR` / `RTS` / baud rate).
    #[must_use]
    pub fn control(&self) -> Arc<dyn SerialControl> {
        Arc::clone(&self.control)
    }

    /// Returns a snapshot of cumulative byte totals, 1-second sliding-window throughput, and drops.
    #[must_use]
    pub fn stats(&self) -> SessionStatsSnapshot {
        // Acquire-load byte totals before querying rate windows so all prior channel deliveries,
        // repaint notifications, and rate bucket updates happen-before any observed byte count.
        let rx_bytes = self.shared.rx_bytes.load(Ordering::Acquire);
        let tx_bytes = self.shared.tx_bytes.load(Ordering::Acquire);
        let rx_bps = self
            .shared
            .rx_rate
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .bytes_per_second();
        let tx_bps = self
            .shared
            .tx_rate
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .bytes_per_second();

        SessionStatsSnapshot {
            rx_bytes,
            tx_bytes,
            rx_bps,
            tx_bps,
            rx_dropped: self.shared.rx_dropped.load(Ordering::Relaxed),
            tx_dropped: self.shared.tx_dropped.load(Ordering::Relaxed),
        }
    }

    /// Returns the cumulative number of disk logger open/write/flush errors observed.
    #[must_use]
    pub fn log_errors(&self) -> u64 {
        self.shared.log_errors.load(Ordering::Relaxed)
    }

    /// Returns the cumulative number of chunks dropped on the disk logger channel.
    #[must_use]
    pub fn log_dropped(&self) -> u64 {
        self.shared.log_dropped.load(Ordering::Relaxed)
    }

    /// Returns the currently active TX generation identifier.
    #[must_use]
    pub fn current_tx_generation(&self) -> u64 {
        self.shared.active_tx_gen.load(Ordering::Acquire)
    }

    /// Atomically advances the active TX generation identifier, invalidating all queued stale
    /// frames and immediately waking any periodic timer bound to an older generation.
    pub fn bump_tx_generation(&self) -> u64 {
        let next = self.shared.active_tx_gen.fetch_add(1, Ordering::AcqRel) + 1;
        self.shared.wake_periodic_timers();
        next
    }

    /// Enqueues a TX payload tagged with `generation` without blocking the caller.
    ///
    /// Returns `true` if the frame was accepted into the bounded TX queue. If the queue is full,
    /// increments `tx_dropped` and returns `false`.
    pub fn enqueue_tx(&self, payload: Vec<u8>, generation: u64) -> bool {
        if payload.is_empty() || self.shared.shutting_down.load(Ordering::Acquire) {
            return false;
        }
        let guard = self
            .tx_cmd_tx
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        let Some(tx) = guard.as_ref() else {
            return false;
        };
        match tx.try_send(TxEnvelope {
            generation,
            payload,
        }) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) => {
                self.shared.tx_dropped.fetch_add(1, Ordering::Relaxed);
                false
            }
            Err(TrySendError::Disconnected(_)) => false,
        }
    }

    /// Convenience helper that enqueues `payload` using the current TX generation.
    pub fn send_bytes(&self, payload: Vec<u8>) -> bool {
        self.enqueue_tx(payload, self.current_tx_generation())
    }

    /// Registers or clears the UI wakeup callback invoked on new data or state transitions.
    pub fn set_repaint_hook(&self, hook: Option<RepaintHook>) {
        let mut guard = self
            .shared
            .repaint_hook
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        *guard = hook;
    }

    /// Starts (or replaces) the periodic TX timer thread with
    /// `MIN_PERIODIC_TX_INTERVAL <= interval <= MAX_PERIODIC_TX_INTERVAL` and non-empty `payload`.
    ///
    /// Serialized against [`Self::shutdown_and_flush`] via the `periodic_tx` lock so a concurrent
    /// shutdown can never leave an orphaned timer handle running.
    pub fn start_periodic_tx(
        &self,
        interval: Duration,
        payload: Vec<u8>,
    ) -> Result<u64, TransportError> {
        if interval < MIN_PERIODIC_TX_INTERVAL {
            return Err(TransportError::Io(format!(
                "periodic TX interval {interval:?} is below minimum {MIN_PERIODIC_TX_INTERVAL:?}"
            )));
        }
        if interval > MAX_PERIODIC_TX_INTERVAL {
            return Err(TransportError::Io(format!(
                "periodic TX interval {interval:?} exceeds maximum {MAX_PERIODIC_TX_INTERVAL:?}"
            )));
        }
        if payload.is_empty() {
            return Err(TransportError::Io(
                "periodic TX payload must not be empty".to_string(),
            ));
        }

        // Acquire `periodic_tx` BEFORE checking `shutting_down` and `tx_cmd_tx` to eliminate
        // the TOCTOU window against `shutdown_and_flush()`.
        let mut timer_slot = self
            .periodic_tx
            .lock()
            .unwrap_or_else(PoisonError::into_inner);

        if self.shared.shutting_down.load(Ordering::Acquire) {
            return Err(TransportError::Disconnected(
                "cannot start periodic TX on a shut-down session".to_string(),
            ));
        }

        let tx_sender = {
            let guard = self
                .tx_cmd_tx
                .read()
                .unwrap_or_else(PoisonError::into_inner);
            guard.clone().ok_or_else(|| {
                TransportError::Disconnected("TX channel is already closed".to_string())
            })?
        };

        if let Some(mut existing) = timer_slot.take() {
            existing.stop();
        }

        let generation = self.bump_tx_generation();
        let handle = TxTimerHandle::spawn(
            interval,
            payload,
            generation,
            tx_sender,
            Arc::clone(&self.shared),
        )?;
        *timer_slot = Some(handle);
        Ok(generation)
    }

    /// Stops any active periodic TX timer and immediately advances the TX generation to discard
    /// residual queued frames.
    pub fn stop_periodic_tx(&self) -> u64 {
        let new_gen = self.bump_tx_generation();
        let mut timer_slot = self
            .periodic_tx
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(mut handle) = timer_slot.take() {
            handle.stop();
        }
        new_gen
    }

    /// Returns whether a periodic TX timer is currently active and its background thread is alive.
    #[must_use]
    pub fn is_periodic_tx_running(&self) -> bool {
        let guard = self
            .periodic_tx
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        guard.as_ref().is_some_and(TxTimerHandle::is_running)
    }

    /// Dynamically starts or switches disk logging at runtime.
    ///
    /// All file open/truncate/flush transitions execute serially on the dedicated logger thread
    /// in FIFO order with queued chunks:
    /// - Reopening the same path flushes and closes the previous `BufWriter` BEFORE truncating.
    /// - Switching to a different path opens the new file first; on failure the previous sink
    ///   remains active and continues recording uninterrupted.
    pub fn start_logging(&self, config: LogSinkConfig) -> Result<(), TransportError> {
        if self.shared.shutting_down.load(Ordering::Acquire) {
            return Err(TransportError::Disconnected(
                "cannot start disk logging on a shut-down session".to_string(),
            ));
        }

        let log_tx = {
            let guard = self.log_tx.read().unwrap_or_else(PoisonError::into_inner);
            guard.clone().ok_or_else(|| {
                TransportError::Disconnected("disk logger channel is already closed".to_string())
            })?
        };

        let (ack_tx, ack_rx) = crossbeam_channel::bounded(1);
        log_tx
            .send(LogMsg::OpenSink {
                config,
                ack: ack_tx,
            })
            .map_err(|_| {
                TransportError::Disconnected("disk logger thread has exited".to_string())
            })?;

        ack_rx.recv().map_err(|_| {
            TransportError::Disconnected(
                "disk logger thread exited before acknowledging open".to_string(),
            )
        })?
    }

    /// Dynamically flushes and closes the active disk log sink without tearing down the session.
    pub fn stop_logging(&self) -> Result<(), TransportError> {
        if self.shared.shutting_down.load(Ordering::Acquire) {
            return Ok(());
        }

        let log_tx = {
            let guard = self.log_tx.read().unwrap_or_else(PoisonError::into_inner);
            match guard.as_ref() {
                Some(tx) => tx.clone(),
                None => return Ok(()),
            }
        };

        let (ack_tx, ack_rx) = crossbeam_channel::bounded(1);
        log_tx
            .send(LogMsg::CloseSink { ack: ack_tx })
            .map_err(|_| {
                TransportError::Disconnected("disk logger thread has exited".to_string())
            })?;

        ack_rx.recv().map_err(|_| {
            TransportError::Disconnected(
                "disk logger thread exited before acknowledging close".to_string(),
            )
        })?
    }

    /// Returns whether a disk log sink is currently active.
    #[must_use]
    pub fn is_logging(&self) -> bool {
        self.shared.log_mode() != LOG_MODE_OFF
    }

    /// Gracefully cancels transport I/O, stops periodic TX, joins all worker threads, and
    /// flushes all pending disk capture buffers.
    ///
    /// Idempotent: may be invoked explicitly before drop and is also invoked automatically by
    /// [`Drop`]. Emits [`TransportState::Disconnected`] rather than an error state when no
    /// prior hardware error or worker panic occurred.
    pub fn shutdown_and_flush(&self) {
        self.shared.shutting_down.store(true, Ordering::Release);
        self.shared.wake_periodic_timers();
        self.stop_periodic_tx();
        self.canceller.cancel();

        // Close TX command channel so an idle writer thread wakes immediately.
        let dropped_tx = {
            let mut guard = self
                .tx_cmd_tx
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            guard.take()
        };
        drop(dropped_tx);

        let mut threads = self.threads.lock().unwrap_or_else(PoisonError::into_inner);

        if let Some(reader_handle) = threads.reader.take()
            && let Err(payload) = reader_handle.join()
        {
            let detail = panic_payload_message(payload);
            self.shared.emit_terminal_error(TransportError::Io(format!(
                "session reader thread panicked: {detail}"
            )));
        }
        if let Some(writer_handle) = threads.writer.take()
            && let Err(payload) = writer_handle.join()
        {
            let detail = panic_payload_message(payload);
            self.shared.emit_terminal_error(TransportError::Io(format!(
                "session writer thread panicked: {detail}"
            )));
        }

        // Reader and writer have exited; no further chunks can be enqueued to the logger.
        let taken_log_tx = {
            let mut guard = self.log_tx.write().unwrap_or_else(PoisonError::into_inner);
            guard.take()
        };
        if let Some(log_tx) = taken_log_tx {
            if let Err(err) = log_tx.send(LogMsg::FlushAndShutdown) {
                self.shared.record_log_error(TransportError::Io(format!(
                    "failed to send FlushAndShutdown to disk logger thread: {err}"
                )));
            }
            drop(log_tx);
        }

        if let Some(logger_handle) = threads.logger.take()
            && let Err(payload) = logger_handle.join()
        {
            let detail = panic_payload_message(payload);
            let err = TransportError::Io(format!("session logger thread panicked: {detail}"));
            self.shared.record_log_error(err.clone());
            self.shared.emit_terminal_error(err);
        }

        self.shared.emit_clean_disconnected();
    }
}

impl Drop for SessionEngine {
    fn drop(&mut self) {
        self.shutdown_and_flush();
    }
}

fn spawn_reader_thread(
    mut reader: Box<dyn TransportReader>,
    rx_tx: Sender<RawChunk>,
    log_tx: Sender<LogMsg>,
    shared: Arc<SessionShared>,
) -> JoinHandle<()> {
    thread::Builder::new()
        .name("baudcraft-reader".to_string())
        .spawn(move || {
            let mut buf = vec![0u8; READER_BUF_SIZE];
            loop {
                match reader.read_chunk(&mut buf) {
                    Ok(0) => {
                        if shared.shutting_down.load(Ordering::Acquire) {
                            break;
                        }
                    }
                    Ok(n) => {
                        let data = buf[..n].to_vec();
                        let chunk = RawChunk {
                            timestamp_ns: shared.now_timestamp_ns(),
                            direction: Direction::Rx,
                            data,
                        };

                        if shared.log_mode() != LOG_MODE_OFF {
                            shared.forward_to_logger(&log_tx, chunk.clone());
                        }

                        match rx_tx.try_send(chunk) {
                            Ok(()) => shared.notify_repaint(),
                            Err(TrySendError::Full(_)) => {
                                shared.rx_dropped.fetch_add(1, Ordering::Relaxed);
                            }
                            Err(TrySendError::Disconnected(_)) => {
                                shared.rx_dropped.fetch_add(1, Ordering::Relaxed);
                                if !shared.shutting_down.load(Ordering::Acquire) {
                                    shared.emit_terminal_error(TransportError::Io(
                                        "UI RX channel disconnected unexpectedly".to_string(),
                                    ));
                                }
                                shared.record_rx_bytes(n as u64);
                                break;
                            }
                        }

                        shared.record_rx_bytes(n as u64);
                    }
                    Err(err) => {
                        if !shared.shutting_down.load(Ordering::Acquire) {
                            shared.emit_terminal_error(err);
                        }
                        break;
                    }
                }
            }
        })
        .expect("failed to spawn baudcraft-reader thread")
}

fn spawn_writer_thread(
    mut writer: Box<dyn TransportWriter>,
    tx_cmd_rx: Receiver<TxEnvelope>,
    rx_tx: Sender<RawChunk>,
    log_tx: Sender<LogMsg>,
    shared: Arc<SessionShared>,
) -> JoinHandle<()> {
    thread::Builder::new()
        .name("baudcraft-writer".to_string())
        .spawn(move || {
            while let Ok(envelope) = tx_cmd_rx.recv() {
                if shared.shutting_down.load(Ordering::Acquire) {
                    break;
                }
                if envelope.generation != shared.active_tx_gen.load(Ordering::Acquire) {
                    continue;
                }
                if envelope.payload.is_empty() {
                    continue;
                }

                match writer.write_all(&envelope.payload) {
                    Ok(()) => {
                        let len = envelope.payload.len() as u64;
                        let chunk = RawChunk {
                            timestamp_ns: shared.now_timestamp_ns(),
                            direction: Direction::Tx,
                            data: envelope.payload,
                        };

                        // Only forward TX chunks to the logger in TextLog mode; RawBinary
                        // captures RX bytes exclusively with zero TX clone or channel pressure.
                        if shared.log_mode() == LOG_MODE_TEXT_LOG {
                            shared.forward_to_logger(&log_tx, chunk.clone());
                        }

                        match rx_tx.try_send(chunk) {
                            Ok(()) => shared.notify_repaint(),
                            Err(TrySendError::Full(_)) => {
                                shared.rx_dropped.fetch_add(1, Ordering::Relaxed);
                            }
                            Err(TrySendError::Disconnected(_)) => {
                                shared.rx_dropped.fetch_add(1, Ordering::Relaxed);
                                if !shared.shutting_down.load(Ordering::Acquire) {
                                    shared.emit_terminal_error(TransportError::Io(
                                        "UI RX echo channel disconnected unexpectedly".to_string(),
                                    ));
                                }
                                shared.record_tx_bytes(len);
                                break;
                            }
                        }

                        shared.record_tx_bytes(len);
                    }
                    Err(err) => {
                        if shared.shutting_down.load(Ordering::Acquire) {
                            break;
                        }
                        shared.emit_terminal_error(err);
                        break;
                    }
                }
            }
        })
        .expect("failed to spawn baudcraft-writer thread")
}

fn send_logger_ack(
    ack: Sender<Result<(), TransportError>>,
    result: Result<(), TransportError>,
    shared: &SessionShared,
    op_name: &str,
) {
    if let Err(err) = ack.send(result) {
        shared.record_log_error(TransportError::Io(format!(
            "caller disconnected before receiving disk logger {op_name} acknowledgement: {err}"
        )));
    }
}

fn spawn_logger_thread(
    log_rx: Receiver<LogMsg>,
    mut active_sink: Option<ActiveSink>,
    shared: Arc<SessionShared>,
) -> JoinHandle<()> {
    thread::Builder::new()
        .name("baudcraft-logger".to_string())
        .spawn(move || {
            while let Ok(msg) = log_rx.recv() {
                match msg {
                    LogMsg::Chunk(chunk) => {
                        if let Some(sink) = active_sink.as_mut()
                            && let Err(err) = sink.write_chunk(&chunk)
                        {
                            shared.record_log_error(err);
                            active_sink = None;
                            shared.set_log_mode(LOG_MODE_OFF);
                        }
                    }
                    LogMsg::OpenSink { config, ack } => {
                        let same_file = active_sink.as_ref().is_some_and(|prev| {
                            paths_refer_to_same_file(&prev.path, config.path())
                        });

                        if same_file {
                            // Flush and release the existing file handle BEFORE reopening with
                            // `truncate(true)` so stale buffered bytes cannot corrupt the new log.
                            if let Some(mut prev) = active_sink.take()
                                && let Err(err) = prev.flush()
                            {
                                shared.record_log_error(err);
                            }
                            shared.set_log_mode(LOG_MODE_OFF);

                            match ActiveSink::open(&config) {
                                Ok(new_sink) => {
                                    let mode = new_sink.mode();
                                    active_sink = Some(new_sink);
                                    shared.set_log_mode(mode);
                                    send_logger_ack(ack, Ok(()), &shared, "open");
                                }
                                Err(err) => {
                                    shared.record_log_error(err.clone());
                                    send_logger_ack(ack, Err(err), &shared, "open");
                                }
                            }
                        } else {
                            // Open the replacement path first; if opening fails, preserve the
                            // existing active sink so ongoing capture continues uninterrupted.
                            match ActiveSink::open(&config) {
                                Ok(new_sink) => {
                                    if let Some(mut prev) = active_sink.take()
                                        && let Err(err) = prev.flush()
                                    {
                                        shared.record_log_error(err);
                                    }
                                    let mode = new_sink.mode();
                                    active_sink = Some(new_sink);
                                    shared.set_log_mode(mode);
                                    send_logger_ack(ack, Ok(()), &shared, "open");
                                }
                                Err(err) => {
                                    shared.record_log_error(err.clone());
                                    send_logger_ack(ack, Err(err), &shared, "open");
                                }
                            }
                        }
                    }
                    LogMsg::CloseSink { ack } => {
                        let flush_res = if let Some(mut prev) = active_sink.take() {
                            let res = prev.flush();
                            if let Err(ref err) = res {
                                shared.record_log_error(err.clone());
                            }
                            res
                        } else {
                            Ok(())
                        };
                        shared.set_log_mode(LOG_MODE_OFF);
                        send_logger_ack(ack, flush_res, &shared, "close");
                    }
                    LogMsg::FlushAndShutdown => {
                        if let Some(mut prev) = active_sink.take()
                            && let Err(err) = prev.flush()
                        {
                            shared.record_log_error(err);
                        }
                        shared.set_log_mode(LOG_MODE_OFF);
                        break;
                    }
                }
            }

            if let Some(mut prev) = active_sink.take()
                && let Err(err) = prev.flush()
            {
                shared.record_log_error(err);
            }
            shared.set_log_mode(LOG_MODE_OFF);
        })
        .expect("failed to spawn baudcraft-logger thread")
}

#[cfg(test)]
mod tests {
    use std::io::ErrorKind;
    use std::sync::atomic::AtomicUsize;

    use super::*;
    use crate::MockTransport;

    fn unique_temp_path(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        std::env::temp_dir().join(format!("baudcraft_{name}_{}_{nanos}", std::process::id()))
    }

    fn remove_temp_file_if_exists(path: &Path) {
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => panic!("failed to remove temp file '{}': {err}", path.display()),
        }
    }

    fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if pred() {
                return true;
            }
            thread::sleep(Duration::from_millis(2));
        }
        pred()
    }

    #[test]
    fn test_control_disconnect_delivered_when_rx_channel_full() {
        let (parts, harness) = MockTransport::new_pair();
        // 缩小测试用 rx_capacity 为 4，故意不消费 UI 数据通道使其塞满
        let session = SessionEngine::spawn_with_capacities(
            parts,
            SessionCapacities {
                rx_cap: 4,
                tx_cap: 16,
                log_cap: 16,
            },
            None,
        );
        for _ in 0..20 {
            harness.inject_rx(&[0x55; 64]);
        }
        harness.trigger_disconnect();
        // 即使 RxRaw 已满且触发 rx_dropped > 0，控制通道也必须在 200ms 内收到 Disconnected 状态
        let state = session.wait_for_error_timeout(Duration::from_millis(200));
        assert!(matches!(
            state,
            Some(TransportState::Error(TransportError::Disconnected(_)))
        ));
        assert!(session.stats().rx_dropped > 0);
    }

    #[test]
    fn test_disk_logger_receives_100_percent_bytes_under_ui_backpressure() {
        let temp_log = std::env::temp_dir().join("baudcraft_test_capture.bin");
        remove_temp_file_if_exists(&temp_log);
        let (parts, harness) = MockTransport::new_pair();
        let session = SessionEngine::spawn_with_capacities(
            parts,
            SessionCapacities {
                rx_cap: 2,
                tx_cap: 16,
                log_cap: 4096,
            },
            Some(LogSinkConfig::RawBinary(temp_log.clone())),
        );
        let expected: Vec<u8> = (0..10_000u32).map(|i| (i & 0xFF) as u8).collect();
        for chunk in expected.chunks(128) {
            harness.inject_rx(chunk);
        }
        session.shutdown_and_flush();
        assert_eq!(std::fs::read(&temp_log).unwrap(), expected);
        remove_temp_file_if_exists(&temp_log);
    }

    #[test]
    fn test_stale_generation_tx_commands_discarded() {
        let (parts, harness) = MockTransport::new_pair();
        harness.pause_tx_drain(true);
        let session = SessionEngine::spawn_default(parts);
        let gen1 = session.current_tx_generation();
        for _ in 0..20 {
            session.enqueue_tx(b"OLD".to_vec(), gen1);
        }
        // 用户点击停止定时发送，递增 Generation ID
        let gen2 = session.bump_tx_generation();
        session.enqueue_tx(b"NEW".to_vec(), gen2);
        harness.pause_tx_drain(false);
        std::thread::sleep(Duration::from_millis(50));
        let sent = harness.take_tx();
        // 最多只有已被 Writer pop 出的第 1 帧在途，其余 19 帧 OLD 必须全部被丢弃，且 NEW 成功发出
        assert!(sent.ends_with(b"NEW"));
        assert!(sent.len() <= 6);
    }

    #[test]
    fn test_periodic_tx_validation_cadence_and_fast_stop_for_long_interval() {
        let (parts, harness) = MockTransport::new_pair();
        let session = SessionEngine::spawn_default(parts);

        // Reject sub-millisecond interval and empty payload.
        assert!(
            session
                .start_periodic_tx(Duration::from_micros(500), b"A".to_vec())
                .is_err()
        );
        assert!(
            session
                .start_periodic_tx(Duration::from_millis(5), Vec::new())
                .is_err()
        );
        assert!(!session.is_periodic_tx_running());

        // Start 5ms periodic TX and verify multiple frames arrive.
        let gen1 = session
            .start_periodic_tx(Duration::from_millis(5), b"PING".to_vec())
            .expect("valid periodic TX must start");
        assert!(session.is_periodic_tx_running());
        std::thread::sleep(Duration::from_millis(45));
        let gen2 = session.stop_periodic_tx();
        assert!(gen2 > gen1);
        assert!(!session.is_periodic_tx_running());

        let sent = harness.take_tx();
        assert!(
            sent.len() >= 8,
            "expected at least 2 periodic PING frames, got {} bytes",
            sent.len()
        );
        assert_eq!(sent.len() % 4, 0);

        // Start a 5000ms periodic TX and verify Condvar wakeup stops it well under 20ms!
        let _slow_gen = session
            .start_periodic_tx(Duration::from_millis(5000), b"SLOW".to_vec())
            .expect("5000ms periodic TX must start");
        std::thread::sleep(Duration::from_millis(10));
        let start = Instant::now();
        let _stopped_gen = session.stop_periodic_tx();
        let stop_elapsed = start.elapsed();
        assert!(
            stop_elapsed < Duration::from_millis(20),
            "expected Condvar-parked 5000ms timer to stop in < 20ms, took {stop_elapsed:?}"
        );
    }

    #[test]
    fn test_is_periodic_tx_running_turns_false_after_external_generation_bump() {
        let (parts, _harness) = MockTransport::new_pair();
        let session = SessionEngine::spawn_default(parts);

        let _gen = session
            .start_periodic_tx(Duration::from_millis(5000), b"TICK".to_vec())
            .expect("periodic TX should start");
        assert!(session.is_periodic_tx_running());

        // Externally bump generation WITHOUT calling `stop_periodic_tx()`.
        let _bumped = session.bump_tx_generation();

        assert!(
            wait_until(Duration::from_millis(100), || {
                !session.is_periodic_tx_running()
            }),
            "is_periodic_tx_running() must become false promptly after external generation bump"
        );
    }

    #[test]
    fn test_start_periodic_tx_rejected_after_shutdown_leaves_no_orphan() {
        let (parts, _harness) = MockTransport::new_pair();
        let session = SessionEngine::spawn_default(parts);
        session.shutdown_and_flush();

        let res = session.start_periodic_tx(Duration::from_millis(10), b"ORPHAN".to_vec());
        assert!(matches!(res, Err(TransportError::Disconnected(_))));
        assert!(!session.is_periodic_tx_running());
    }

    #[test]
    fn test_tx_queue_full_increments_tx_dropped_and_echoes_tx_chunks() {
        let (parts, harness) = MockTransport::new_pair();
        harness.pause_tx_drain(true);
        let session = SessionEngine::spawn_with_capacities(
            parts,
            SessionCapacities {
                rx_cap: 32,
                tx_cap: 4,
                log_cap: 16,
            },
            None,
        );

        let tx_gen = session.current_tx_generation();
        let mut accepted = 0usize;
        for _ in 0..20 {
            if session.enqueue_tx(b"TX".to_vec(), tx_gen) {
                accepted += 1;
            }
        }
        let dropped = session.stats().tx_dropped;
        assert!(
            dropped > 0,
            "expected tx_dropped > 0 when tx_cap=4 is saturated"
        );
        assert_eq!(accepted + dropped as usize, 20);

        harness.pause_tx_drain(false);
        assert!(wait_until(Duration::from_millis(200), || {
            session.stats().tx_bytes as usize == accepted * 2
        }));

        // Verify TX echo chunks arrived on rx_rx with Direction::Tx.
        let mut tx_echo_bytes = 0usize;
        while let Some(chunk) = session.try_recv_rx() {
            assert_eq!(chunk.direction, Direction::Tx);
            tx_echo_bytes += chunk.data.len();
        }
        assert_eq!(tx_echo_bytes, accepted * 2);
        assert_eq!(session.stats().tx_bytes as usize, accepted * 2);
    }

    #[test]
    fn test_clean_shutdown_emits_disconnected_without_false_error_and_is_idempotent() {
        let (parts, _harness) = MockTransport::new_pair();
        let session = SessionEngine::spawn_default(parts);

        session.shutdown_and_flush();
        // Calling shutdown_and_flush a second time must be a safe no-op.
        session.shutdown_and_flush();

        let mut states = Vec::new();
        while let Some(st) = session.try_recv_state() {
            states.push(st);
        }
        assert!(
            states.contains(&TransportState::Connected),
            "expected Connected state, got {states:?}"
        );
        assert!(
            states.contains(&TransportState::Disconnected),
            "expected clean Disconnected state, got {states:?}"
        );
        assert!(
            !states
                .iter()
                .any(|st| matches!(st, TransportState::Error(_))),
            "clean shutdown must NOT report TransportState::Error, got {states:?}"
        );
        assert_eq!(
            session.wait_for_error_timeout(Duration::from_millis(20)),
            None
        );
    }

    #[test]
    fn test_runtime_dynamic_text_and_raw_binary_logging_and_tx_isolation() {
        let bin_path = unique_temp_path("dynamic.bin");
        let txt_path = unique_temp_path("dynamic.log");
        remove_temp_file_if_exists(&bin_path);
        remove_temp_file_if_exists(&txt_path);

        let (parts, harness) = MockTransport::new_pair();
        let session = SessionEngine::spawn_default(parts);
        assert!(!session.is_logging());

        // 1. Dynamically enable RawBinary logging; TX must NOT pollute raw binary RX capture!
        session
            .start_logging(LogSinkConfig::RawBinary(bin_path.clone()))
            .expect("RawBinary start_logging should succeed");
        assert!(session.is_logging());

        harness.inject_rx(b"\x01\x02\x03\x04");
        assert!(session.send_bytes(b"TX_MUST_NOT_BE_IN_RAW_BIN".to_vec()));
        assert!(wait_until(Duration::from_millis(200), || {
            session.stats().rx_bytes == 4 && session.stats().tx_bytes == 25
        }));

        session
            .stop_logging()
            .expect("stop_logging should flush cleanly");
        assert!(!session.is_logging());
        assert_eq!(std::fs::read(&bin_path).unwrap(), b"\x01\x02\x03\x04");

        // 2. Dynamically enable TextLog logging; BOTH RX and TX should appear with timestamps & tags.
        session
            .start_logging(LogSinkConfig::TextLog(txt_path.clone()))
            .expect("TextLog start_logging should succeed");
        assert!(session.is_logging());

        harness.inject_rx(b"HELLO_RX\n");
        assert!(session.send_bytes(b"HELLO_TX".to_vec()));
        assert!(wait_until(Duration::from_millis(200), || {
            session.stats().rx_bytes == 13 && session.stats().tx_bytes == 33
        }));

        session
            .stop_logging()
            .expect("stop_logging for TextLog should succeed");
        let log_text = std::fs::read_to_string(&txt_path).unwrap();
        assert!(
            log_text.contains("[RX] HELLO_RX"),
            "TextLog missing RX line: {log_text:?}"
        );
        assert!(
            log_text.contains("[TX] HELLO_TX"),
            "TextLog missing TX line: {log_text:?}"
        );
        assert!(
            log_text.starts_with('['),
            "TextLog missing timestamp prefix: {log_text:?}"
        );
        assert_eq!(session.log_errors(), 0);

        session.shutdown_and_flush();
        remove_temp_file_if_exists(&bin_path);
        remove_temp_file_if_exists(&txt_path);
    }

    #[test]
    fn test_start_logging_same_path_reopen_no_corruption_and_invalid_switch_preserves_active_sink()
    {
        let log_path = unique_temp_path("same_path_reopen.bin");
        let bad_path = unique_temp_path("missing_switch_dir")
            .join("nested")
            .join("fail.bin");
        remove_temp_file_if_exists(&log_path);

        let (parts, harness) = MockTransport::new_pair();
        let session = SessionEngine::spawn_default(parts);

        // 1. Start logging and write initial data (still buffered inside BufWriter).
        session
            .start_logging(LogSinkConfig::RawBinary(log_path.clone()))
            .expect("initial RawBinary open should succeed");
        let first_payload = b"OLD_BUFFERED_BYTES_MUST_NOT_CORRUPT";
        harness.inject_rx(first_payload);
        assert!(wait_until(Duration::from_millis(200), || {
            session.stats().rx_bytes == first_payload.len() as u64
        }));

        // 2. Without calling stop_logging(), reopen the EXACT same path and write fresh data.
        session
            .start_logging(LogSinkConfig::RawBinary(log_path.clone()))
            .expect("same-path reopen should flush+close prev before truncating");
        let second_payload = b"FRESH_SECOND_STREAM";
        harness.inject_rx(second_payload);
        assert!(wait_until(Duration::from_millis(200), || {
            session.stats().rx_bytes == (first_payload.len() + second_payload.len()) as u64
        }));

        // 3. Attempt to switch to an invalid path: must return Err AND keep previous sink intact!
        let switch_res = session.start_logging(LogSinkConfig::RawBinary(bad_path));
        assert!(matches!(switch_res, Err(TransportError::Io(_))));
        assert!(
            session.is_logging(),
            "failed switch to invalid path must preserve previous active sink"
        );
        assert_eq!(session.log_errors(), 1);

        let tail_payload = b"_STILL_RECORDING";
        harness.inject_rx(tail_payload);
        assert!(wait_until(Duration::from_millis(200), || {
            session.stats().rx_bytes
                == (first_payload.len() + second_payload.len() + tail_payload.len()) as u64
        }));

        session
            .stop_logging()
            .expect("stop_logging must flush remaining bytes cleanly");

        let mut expected = Vec::new();
        expected.extend_from_slice(second_payload);
        expected.extend_from_slice(tail_payload);
        assert_eq!(
            std::fs::read(&log_path).unwrap(),
            expected,
            "same-path reopen must contain strictly fresh data + post-failed-switch tail with zero stale bytes or holes"
        );

        session.shutdown_and_flush();
        remove_temp_file_if_exists(&log_path);
    }

    #[test]
    fn test_raw_binary_mode_writer_skips_log_channel_and_preserves_rx_only() {
        let bin_path = unique_temp_path("raw_bin_tx_skip.bin");
        remove_temp_file_if_exists(&bin_path);

        let (parts, harness) = MockTransport::new_pair();
        // Tiny `log_cap: 2` exposes any unnecessary TX traffic hitting `log_tx`.
        let session = SessionEngine::spawn_with_capacities(
            parts,
            SessionCapacities {
                rx_cap: 4096,
                tx_cap: 256,
                log_cap: 2,
            },
            Some(LogSinkConfig::RawBinary(bin_path.clone())),
        );

        let rx_expected = b"EXACT_RX_PAYLOAD_ONLY";
        harness.inject_rx(rx_expected);

        let tx_frame = b"TX_HEAVY_FRAME";
        let mut tx_enqueued = 0usize;
        for _ in 0..200 {
            if session.send_bytes(tx_frame.to_vec()) {
                tx_enqueued += 1;
            }
        }
        assert!(
            wait_until(Duration::from_millis(500), || {
                session.stats().tx_bytes as usize == tx_enqueued * tx_frame.len()
                    && session.stats().rx_bytes == rx_expected.len() as u64
            }),
            "all enqueued TX frames and RX payload must drain"
        );

        session.shutdown_and_flush();
        assert_eq!(
            session.log_dropped(),
            0,
            "RawBinary mode must not flood log_tx with TX frames"
        );
        assert_eq!(session.log_errors(), 0);
        assert_eq!(std::fs::read(&bin_path).unwrap(), rx_expected);
        remove_temp_file_if_exists(&bin_path);
    }

    #[test]
    fn test_invalid_log_path_surfaces_error_without_silent_swallowing() {
        let nonexistent_dir = unique_temp_path("missing_dir")
            .join("nested")
            .join("capture.bin");

        // Case A: invalid initial log sink passed to spawn_with_log reports error to control plane.
        let (parts_a, _harness_a) = MockTransport::new_pair();
        let session_a = SessionEngine::spawn_with_log(
            parts_a,
            Some(LogSinkConfig::RawBinary(nonexistent_dir.clone())),
        );
        let err_state = session_a.wait_for_error_timeout(Duration::from_millis(200));
        assert!(matches!(
            err_state,
            Some(TransportState::Error(TransportError::Io(_)))
        ));
        assert_eq!(session_a.log_errors(), 1);
        assert!(!session_a.is_logging());
        session_a.shutdown_and_flush();

        // Case B: invalid path passed to runtime start_logging returns Err AND updates error count/control plane.
        let (parts_b, _harness_b) = MockTransport::new_pair();
        let session_b = SessionEngine::spawn_default(parts_b);
        let res = session_b.start_logging(LogSinkConfig::TextLog(nonexistent_dir));
        assert!(matches!(res, Err(TransportError::Io(_))));
        assert_eq!(session_b.log_errors(), 1);
        assert!(matches!(
            session_b.wait_for_error_timeout(Duration::from_millis(100)),
            Some(TransportState::Error(TransportError::Io(_)))
        ));
        session_b.shutdown_and_flush();
    }

    #[test]
    fn test_worker_thread_panic_surfaces_error_instead_of_clean_disconnected() {
        struct NoopCanceller;
        impl TransportCanceller for NoopCanceller {
            fn cancel(&self) {}
        }

        struct PanickingReader;
        impl TransportReader for PanickingReader {
            fn read_chunk(&mut self, _buf: &mut [u8]) -> Result<usize, TransportError> {
                panic!("simulated reader panic");
            }

            fn cancel(&self) {}

            fn canceller(&self) -> Arc<dyn TransportCanceller> {
                Arc::new(NoopCanceller)
            }
        }

        let ((_mock_reader, writer, control), _harness) = MockTransport::new_pair();
        let parts: TransportParts = (Box::new(PanickingReader), writer, control);
        let session = SessionEngine::spawn_default(parts);

        // Give the panicking reader a moment to unwind, then shut down and verify error surfaced.
        std::thread::sleep(Duration::from_millis(20));
        session.shutdown_and_flush();

        let err = session.wait_for_error_timeout(Duration::from_millis(100));
        assert!(
            matches!(
                err,
                Some(TransportState::Error(TransportError::Io(ref msg)))
                    if msg.contains("simulated reader panic")
            ),
            "reader panic must surface TransportState::Error with panic detail, got {err:?}"
        );
    }

    #[test]
    fn test_writer_thread_panic_surfaces_error_instead_of_clean_disconnected() {
        struct PanickingWriter;
        impl TransportWriter for PanickingWriter {
            fn write_all(&mut self, _data: &[u8]) -> Result<(), TransportError> {
                panic!("simulated writer panic");
            }
        }

        // Healthy MockReader + panicking Writer: Reader cancels normally during shutdown,
        // so it must NOT preempt terminal state with Disconnected before writer join runs.
        let ((reader, _mock_writer, control), _harness) = MockTransport::new_pair();
        let parts: TransportParts = (reader, Box::new(PanickingWriter), control);
        let session = SessionEngine::spawn_default(parts);

        assert!(session.send_bytes(b"TRIGGER_WRITER_PANIC".to_vec()));
        std::thread::sleep(Duration::from_millis(20));
        session.shutdown_and_flush();

        let mut states = Vec::new();
        while let Some(st) = session.try_recv_state() {
            states.push(st);
        }
        assert!(
            states.iter().any(|st| matches!(
                st,
                TransportState::Error(TransportError::Io(msg))
                    if msg.contains("simulated writer panic")
            )),
            "writer panic must surface TransportState::Error with panic detail, got {states:?}"
        );
        assert!(
            !states.contains(&TransportState::Disconnected),
            "writer panic must NOT be masked as clean TransportState::Disconnected, got {states:?}"
        );
    }

    #[test]
    fn test_rate_stats_control_handle_and_repaint_hook_notifications() {
        let (parts, harness) = MockTransport::new_pair();
        let session = SessionEngine::spawn_default(parts);

        let repaint_hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&repaint_hits);
        session.set_repaint_hook(Some(Arc::new(move || {
            hits_clone.fetch_add(1, Ordering::Relaxed);
        })));

        // Verify out-of-band SerialControl works through SessionEngine::control().
        session.control().set_dtr(true).unwrap();
        session.control().set_baud_rate(921_600).unwrap();
        assert!(harness.dtr_level());
        assert_eq!(harness.baud_rate(), 921_600);

        // Inject RX and send TX, verify stats & sliding window rates & repaint notifications.
        harness.inject_rx(&[0xAA; 512]);
        assert!(session.send_bytes(vec![0xBB; 256]));
        assert!(wait_until(Duration::from_millis(200), || {
            let st = session.stats();
            st.rx_bytes == 512 && st.tx_bytes == 256
        }));

        let stats = session.stats();
        assert_eq!(stats.rx_bytes, 512);
        assert_eq!(stats.tx_bytes, 256);
        assert!(
            stats.rx_bps >= 512.0,
            "expected rx_bps >= 512, got {}",
            stats.rx_bps
        );
        assert!(
            stats.tx_bps >= 256.0,
            "expected tx_bps >= 256, got {}",
            stats.tx_bps
        );
        assert!(
            repaint_hits.load(Ordering::Relaxed) >= 2,
            "expected repaint_hook to fire for RX and TX chunks"
        );

        // Clearing repaint hook stops further invocations cleanly.
        session.set_repaint_hook(None);
        let hits_before = repaint_hits.load(Ordering::Relaxed);
        session.shutdown_and_flush();
        assert_eq!(repaint_hits.load(Ordering::Relaxed), hits_before);
    }

    #[test]
    fn test_drop_while_tx_paused_never_deadlocks() {
        let (parts, harness) = MockTransport::new_pair();
        harness.pause_tx_drain(true);
        let session = SessionEngine::spawn_default(parts);
        assert!(session.send_bytes(b"BLOCKED_IN_WRITER".to_vec()));
        std::thread::sleep(Duration::from_millis(15));

        let start = Instant::now();
        drop(session);
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_millis(200),
            "dropping SessionEngine while writer is paused should unblock immediately, took {elapsed:?}"
        );
    }

    #[test]
    fn test_start_periodic_tx_rejects_excessive_interval_without_panic() {
        let (parts, _harness) = MockTransport::new_pair();
        let session = SessionEngine::spawn_default(parts);

        for excessive in [
            Duration::from_millis(86_400_001),
            Duration::from_millis(u64::MAX),
            Duration::MAX,
        ] {
            let res = session.start_periodic_tx(excessive, b"OVERFLOW".to_vec());
            assert!(
                matches!(res, Err(TransportError::Io(ref msg)) if msg.contains("exceeds maximum")),
                "interval {excessive:?} must be rejected safely, got {res:?}"
            );
            assert!(!session.is_periodic_tx_running());
        }

        // Exact upper boundary (24 hours) is permitted and stops promptly via Condvar wakeup.
        let gen_id = session
            .start_periodic_tx(MAX_PERIODIC_TX_INTERVAL, b"BOUNDARY".to_vec())
            .expect("exact MAX_PERIODIC_TX_INTERVAL must be accepted");
        assert!(gen_id > 1);
        assert!(session.is_periodic_tx_running());
        let stop_start = Instant::now();
        session.stop_periodic_tx();
        assert!(!session.is_periodic_tx_running());
        assert!(stop_start.elapsed() < Duration::from_millis(50));
    }
}
