//! Multi-threaded serial session engine with isolated control/data channels,
//! reader-side direct disk logging, and generation-guarded periodic TX.

use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use baudcraft_core::{
    Direction, RawChunk, SerialControl, TransportCanceller, TransportError, TransportReader,
    TransportState, TransportWriter, format_timestamp_prefix,
};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TrySendError};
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

const READER_BUF_SIZE: usize = 4096;
const TIMER_SLEEP_SLICE: Duration = Duration::from_millis(5);
const LOG_BACKPRESSURE_TIMEOUT: Duration = Duration::from_millis(5);
const RATE_WINDOW_BUCKETS: usize = 10;
const RATE_BUCKET_MS: u64 = 100;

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

enum LogMsg {
    Chunk(RawChunk),
    OpenSink {
        sink: ActiveSink,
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
    rx_rate: Mutex<SlidingRateWindow>,
    tx_rate: Mutex<SlidingRateWindow>,
    log_active: AtomicBool,
    shutting_down: AtomicBool,
    terminal_state_emitted: AtomicBool,
    state_tx: Sender<TransportState>,
    repaint_hook: RwLock<Option<RepaintHook>>,
}

impl SessionShared {
    fn new(state_tx: Sender<TransportState>, log_active: bool) -> Self {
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
            rx_rate: Mutex::new(SlidingRateWindow::new(epoch_instant)),
            tx_rate: Mutex::new(SlidingRateWindow::new(epoch_instant)),
            log_active: AtomicBool::new(log_active),
            shutting_down: AtomicBool::new(false),
            terminal_state_emitted: AtomicBool::new(false),
            state_tx,
            repaint_hook: RwLock::new(None),
        }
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
        let _ = self.state_tx.send(state);
        self.notify_repaint();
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
        self.rx_bytes.fetch_add(len, Ordering::Relaxed);
        let mut rate = self.rx_rate.lock().unwrap_or_else(PoisonError::into_inner);
        rate.record(len);
    }

    fn record_tx_bytes(&self, len: u64) {
        self.tx_bytes.fetch_add(len, Ordering::Relaxed);
        let mut rate = self.tx_rate.lock().unwrap_or_else(PoisonError::into_inner);
        rate.record(len);
    }

    fn forward_to_logger(&self, log_tx: &Sender<LogMsg>, chunk: RawChunk) {
        match log_tx.try_send(LogMsg::Chunk(chunk)) {
            Ok(()) => {}
            Err(TrySendError::Full(msg)) => {
                // Brief bounded backoff gives the async disk thread a chance to drain
                // without ever deadlocking the reader on a stalled storage device.
                if log_tx.send_timeout(msg, LOG_BACKPRESSURE_TIMEOUT).is_err() {
                    self.log_dropped.fetch_add(1, Ordering::Relaxed);
                }
            }
            Err(TrySendError::Disconnected(_)) => {
                self.log_dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

/// Handle controlling an active periodic TX background timer thread.
///
/// Uses [`SpinSleeper`] for millisecond-accurate cadence while slicing long waits into
/// `<= 5 ms` segments so stopping even a multi-second periodic sender exits promptly.
pub struct TxTimerHandle {
    generation: u64,
    stop_flag: Arc<AtomicBool>,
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
        if payload.is_empty() {
            return Err(TransportError::Io(
                "periodic TX payload must not be empty".to_string(),
            ));
        }

        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop_flag);

        let handle = thread::Builder::new()
            .name("baudcraft-tx-timer".to_string())
            .spawn(move || {
                let sleeper = SpinSleeper::default();
                let mut next_tick = Instant::now();

                loop {
                    if stop_clone.load(Ordering::Acquire)
                        || shared.shutting_down.load(Ordering::Acquire)
                        || shared.active_tx_gen.load(Ordering::Acquire) != generation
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
                            shared.tx_dropped.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(TrySendError::Disconnected(_)) => break,
                    }

                    let now = Instant::now();
                    next_tick += interval;
                    if next_tick <= now {
                        next_tick = now + interval;
                    }

                    while !stop_clone.load(Ordering::Acquire)
                        && !shared.shutting_down.load(Ordering::Acquire)
                        && shared.active_tx_gen.load(Ordering::Acquire) == generation
                    {
                        let current = Instant::now();
                        if current >= next_tick {
                            break;
                        }
                        let step = (next_tick - current).min(TIMER_SLEEP_SLICE);
                        sleeper.sleep(step);
                    }
                }
            })
            .map_err(|err| {
                TransportError::Io(format!("failed to spawn periodic TX timer thread: {err}"))
            })?;

        Ok(Self {
            generation,
            stop_flag,
            thread: Some(handle),
        })
    }

    /// Generation identifier bound to this periodic sender.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Signals the timer thread to stop and waits for it to exit cleanly.
    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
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

        let shared = Arc::new(SessionShared::new(state_tx, initial_sink.is_some()));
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
            rx_bytes: self.shared.rx_bytes.load(Ordering::Relaxed),
            tx_bytes: self.shared.tx_bytes.load(Ordering::Relaxed),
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

    /// Atomically advances the active TX generation identifier, invalidating all queued stale frames.
    pub fn bump_tx_generation(&self) -> u64 {
        self.shared.active_tx_gen.fetch_add(1, Ordering::AcqRel) + 1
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

    /// Starts (or replaces) the periodic TX timer thread with `interval >= 1ms` and non-empty `payload`.
    ///
    /// Advances the TX generation so any queued frames from a prior periodic schedule are dropped.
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
        if payload.is_empty() {
            return Err(TransportError::Io(
                "periodic TX payload must not be empty".to_string(),
            ));
        }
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

        let mut timer_slot = self
            .periodic_tx
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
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

    /// Returns whether a periodic TX timer is currently active.
    #[must_use]
    pub fn is_periodic_tx_running(&self) -> bool {
        self.periodic_tx
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    /// Dynamically starts or switches disk logging at runtime.
    ///
    /// Opens the target file immediately so path/permission failures surface deterministically
    /// (both via the returned `Err` and via control-plane error reporting), then installs the
    /// sink synchronously in FIFO order on the logger thread.
    pub fn start_logging(&self, config: LogSinkConfig) -> Result<(), TransportError> {
        if self.shared.shutting_down.load(Ordering::Acquire) {
            return Err(TransportError::Disconnected(
                "cannot start disk logging on a shut-down session".to_string(),
            ));
        }

        let sink = match ActiveSink::open(&config) {
            Ok(sink) => sink,
            Err(err) => {
                self.shared.record_log_error(err.clone());
                return Err(err);
            }
        };

        let log_tx = {
            let guard = self.log_tx.read().unwrap_or_else(PoisonError::into_inner);
            guard.clone().ok_or_else(|| {
                TransportError::Disconnected("disk logger channel is already closed".to_string())
            })?
        };

        let (ack_tx, ack_rx) = crossbeam_channel::bounded(1);
        log_tx
            .send(LogMsg::OpenSink { sink, ack: ack_tx })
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
        self.shared.log_active.load(Ordering::Acquire)
    }

    /// Gracefully cancels transport I/O, stops periodic TX, joins all worker threads, and
    /// flushes all pending disk capture buffers.
    ///
    /// Idempotent: may be invoked explicitly before drop and is also invoked automatically by
    /// [`Drop`]. Emits [`TransportState::Disconnected`] rather than an error state when no
    /// prior hardware error occurred.
    pub fn shutdown_and_flush(&self) {
        self.shared.shutting_down.store(true, Ordering::Release);
        let _ = self.stop_periodic_tx();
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

        if let Some(reader_handle) = threads.reader.take() {
            let _ = reader_handle.join();
        }
        if let Some(writer_handle) = threads.writer.take() {
            let _ = writer_handle.join();
        }

        // Reader and writer have exited; no further chunks can be enqueued to the logger.
        let taken_log_tx = {
            let mut guard = self.log_tx.write().unwrap_or_else(PoisonError::into_inner);
            guard.take()
        };
        if let Some(log_tx) = taken_log_tx {
            let _ = log_tx.send(LogMsg::FlushAndShutdown);
            drop(log_tx);
        }

        if let Some(logger_handle) = threads.logger.take() {
            let _ = logger_handle.join();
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
                        shared.record_rx_bytes(n as u64);

                        let chunk = RawChunk {
                            timestamp_ns: shared.now_timestamp_ns(),
                            direction: Direction::Rx,
                            data,
                        };

                        if shared.log_active.load(Ordering::Acquire) {
                            shared.forward_to_logger(&log_tx, chunk.clone());
                        }

                        match rx_tx.try_send(chunk) {
                            Ok(()) => shared.notify_repaint(),
                            Err(TrySendError::Full(_)) => {
                                shared.rx_dropped.fetch_add(1, Ordering::Relaxed);
                            }
                            Err(TrySendError::Disconnected(_)) => {}
                        }
                    }
                    Err(err) => {
                        if shared.shutting_down.load(Ordering::Acquire) {
                            shared.emit_clean_disconnected();
                        } else {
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
                        shared.record_tx_bytes(len);

                        let chunk = RawChunk {
                            timestamp_ns: shared.now_timestamp_ns(),
                            direction: Direction::Tx,
                            data: envelope.payload,
                        };

                        // Forward TX chunks to logger so TextLog captures TX lines; RawBinary
                        // ignores Direction::Tx to keep binary RX capture bit-exact.
                        if shared.log_active.load(Ordering::Acquire) {
                            shared.forward_to_logger(&log_tx, chunk.clone());
                        }

                        match rx_tx.try_send(chunk) {
                            Ok(()) => shared.notify_repaint(),
                            Err(TrySendError::Full(_)) => {
                                shared.rx_dropped.fetch_add(1, Ordering::Relaxed);
                            }
                            Err(TrySendError::Disconnected(_)) => {}
                        }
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
                            shared.log_active.store(false, Ordering::Release);
                        }
                    }
                    LogMsg::OpenSink { sink, ack } => {
                        if let Some(mut prev) = active_sink.take()
                            && let Err(err) = prev.flush()
                        {
                            shared.record_log_error(err);
                        }
                        active_sink = Some(sink);
                        shared.log_active.store(true, Ordering::Release);
                        let _ = ack.send(Ok(()));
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
                        shared.log_active.store(false, Ordering::Release);
                        let _ = ack.send(flush_res);
                    }
                    LogMsg::FlushAndShutdown => {
                        if let Some(mut prev) = active_sink.take()
                            && let Err(err) = prev.flush()
                        {
                            shared.record_log_error(err);
                        }
                        shared.log_active.store(false, Ordering::Release);
                        break;
                    }
                }
            }

            if let Some(mut prev) = active_sink.take()
                && let Err(err) = prev.flush()
            {
                shared.record_log_error(err);
            }
            shared.log_active.store(false, Ordering::Release);
        })
        .expect("failed to spawn baudcraft-logger thread")
}

#[cfg(test)]
mod tests {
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
        let _ = std::fs::remove_file(&temp_log);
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
        let _ = std::fs::remove_file(&temp_log);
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

        // Start a 5000ms periodic TX and verify stop_periodic_tx exits well under 20ms!
        let _ = session
            .start_periodic_tx(Duration::from_millis(5000), b"SLOW".to_vec())
            .expect("5000ms periodic TX must start");
        std::thread::sleep(Duration::from_millis(10));
        let start = Instant::now();
        let _ = session.stop_periodic_tx();
        let stop_elapsed = start.elapsed();
        assert!(
            stop_elapsed < Duration::from_millis(50),
            "stopping 5000ms periodic TX took too long: {stop_elapsed:?}"
        );
        // Tight upper bound check (< 20ms in normal scheduling; 5ms slice guarantees quick wakeup)
        assert!(
            stop_elapsed < Duration::from_millis(20),
            "expected segmented sleep stop < 20ms, took {stop_elapsed:?}"
        );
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
        std::thread::sleep(Duration::from_millis(40));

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
        let _ = std::fs::remove_file(&bin_path);
        let _ = std::fs::remove_file(&txt_path);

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
        std::thread::sleep(Duration::from_millis(30));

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
        std::thread::sleep(Duration::from_millis(30));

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
        let _ = std::fs::remove_file(&bin_path);
        let _ = std::fs::remove_file(&txt_path);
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
        std::thread::sleep(Duration::from_millis(30));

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
}
