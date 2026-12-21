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
    DataSource, DecodedEvent, Direction, ProtocolCodec, ProtocolKind, RawChunk, ReplayControl,
    SerialControl, TransportCanceller, TransportError, TransportReader, TransportState,
    TransportWriter, format_timestamp_prefix,
};
use crossbeam_channel::{Receiver, RecvTimeoutError, SendTimeoutError, Sender, TrySendError};
use spin_sleep::SpinSleeper;

use crate::{GenericTransportParts, TransportParts};

/// Default bounded capacity for the UI RX/echo display channel.
pub const DEFAULT_RX_CAP: usize = 4096;
/// Default bounded capacity for the outbound TX command channel.
pub const DEFAULT_TX_CAP: usize = 256;
/// Default bounded capacity for the reader-to-disk logging channel.
pub const DEFAULT_LOG_CAP: usize = 4096;
/// Default bounded capacity for the reader-to-decoder byte-chunk channel.
pub const DEFAULT_DECODER_IN_CAP: usize = 4096;
/// Default bounded capacity for the decoded waveform event channel toward UI.
pub const DEFAULT_WAVEFORM_CAP: usize = 4096;
/// Minimum permitted periodic transmission interval (`1 ms`).
pub const MIN_PERIODIC_TX_INTERVAL: Duration = Duration::from_millis(1);
/// Maximum permitted periodic transmission interval (`24 hours` / `86_400_000 ms`).
pub const MAX_PERIODIC_TX_INTERVAL: Duration = Duration::from_secs(86_400);

const READER_BUF_SIZE: usize = 4096;
/// Final precision trim window handed to `SpinSleeper` after kernel-parked coarse wait.
const TIMER_SPIN_TAIL: Duration = Duration::from_millis(2);
const LOG_BACKPRESSURE_TIMEOUT: Duration = Duration::from_millis(5);
const CODEC_SWITCH_TIMEOUT: Duration = Duration::from_millis(500);
const DECODER_EVENT_BUF_INITIAL_CAP: usize = 64;
const RATE_WINDOW_BUCKETS: usize = 10;
const RATE_BUCKET_MS: u64 = 100;

const LOG_MODE_OFF: u8 = 0;
const LOG_MODE_RAW_BINARY: u8 = 1;
const LOG_MODE_TEXT_LOG: u8 = 2;
const LOG_MODE_STRUCTURED_REC: u8 = 3;

const SERIAL_CONTROL_UNSUPPORTED_MSG: &str =
    "serial line control is only available for Serial transports";

struct UnsupportedSerialControl;

impl SerialControl for UnsupportedSerialControl {
    fn set_dtr(&self, _level: bool) -> Result<(), TransportError> {
        Err(TransportError::Io(
            SERIAL_CONTROL_UNSUPPORTED_MSG.to_string(),
        ))
    }

    fn set_rts(&self, _level: bool) -> Result<(), TransportError> {
        Err(TransportError::Io(
            SERIAL_CONTROL_UNSUPPORTED_MSG.to_string(),
        ))
    }

    fn set_baud_rate(&self, _baud: u32) -> Result<(), TransportError> {
        Err(TransportError::Io(
            SERIAL_CONTROL_UNSUPPORTED_MSG.to_string(),
        ))
    }
}

fn write_compact_hex_upper(writer: &mut impl Write, data: &[u8]) -> std::io::Result<()> {
    const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";
    let mut hex_buf = [0u8; 512];
    for slice in data.chunks(hex_buf.len() / 2) {
        for (i, &byte) in slice.iter().enumerate() {
            hex_buf[i * 2] = HEX_UPPER[(byte >> 4) as usize];
            hex_buf[i * 2 + 1] = HEX_UPPER[(byte & 0x0F) as usize];
        }
        writer.write_all(&hex_buf[..slice.len() * 2])?;
    }
    Ok(())
}

/// UI wakeup callback invoked whenever new RX/TX chunks or transport state transitions arrive.
pub type RepaintHook = Arc<dyn Fn() + Send + Sync>;

/// Channel capacities for [`SessionEngine`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionCapacities {
    pub rx_cap: usize,
    pub tx_cap: usize,
    pub log_cap: usize,
    pub decoder_in_cap: usize,
    pub waveform_cap: usize,
}

impl Default for SessionCapacities {
    fn default() -> Self {
        Self {
            rx_cap: DEFAULT_RX_CAP,
            tx_cap: DEFAULT_TX_CAP,
            log_cap: DEFAULT_LOG_CAP,
            decoder_in_cap: DEFAULT_DECODER_IN_CAP,
            waveform_cap: DEFAULT_WAVEFORM_CAP,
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
    /// Captures nanosecond-timestamped RX/TX chunks as compact JSONL (`.bcrec`).
    StructuredRec(PathBuf),
}

impl LogSinkConfig {
    fn path(&self) -> &Path {
        match self {
            Self::RawBinary(path) | Self::TextLog(path) | Self::StructuredRec(path) => {
                path.as_path()
            }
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
    pub waveform_dropped: u64,
    pub decode_errors: u64,
}

#[derive(Debug, Clone)]
struct TxEnvelope {
    generation: u64,
    payload: Vec<u8>,
}

enum ActiveSinkKind {
    RawBinary,
    TextLog,
    StructuredRec,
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
            LogSinkConfig::StructuredRec(p) => (ActiveSinkKind::StructuredRec, p.clone()),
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
            ActiveSinkKind::StructuredRec => LOG_MODE_STRUCTURED_REC,
        }
    }

    fn write_chunk(&mut self, chunk: &RawChunk, source: DataSource) -> Result<(), TransportError> {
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
            ActiveSinkKind::StructuredRec => {
                let dir = match chunk.direction {
                    Direction::Rx => "Rx",
                    Direction::Tx => "Tx",
                };
                let src = source.as_bcrec_str();
                write!(
                    self.writer,
                    "{{\"ts_ns\":{},\"dir\":\"{dir}\",\"src\":\"{src}\",\"hex\":\"",
                    chunk.timestamp_ns
                )
                .and_then(|()| write_compact_hex_upper(&mut self.writer, &chunk.data))
                .and_then(|()| self.writer.write_all(b"\"}\n"))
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

#[derive(Debug, Clone)]
struct WaveformEnvelope {
    generation: u64,
    event: DecodedEvent,
}

enum DecoderMsg {
    Chunk {
        timestamp_ns: u64,
        data: Vec<u8>,
    },
    SwitchCodec {
        kind: ProtocolKind,
        codec: Option<Box<dyn ProtocolCodec>>,
        generation: u64,
    },
    Shutdown,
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
    waveform_dropped: AtomicU64,
    decode_errors: AtomicU64,
    log_dropped: AtomicU64,
    log_errors: AtomicU64,
    state_dropped: AtomicU64,
    rx_rate: Mutex<SlidingRateWindow>,
    tx_rate: Mutex<SlidingRateWindow>,
    log_mode: AtomicU8,
    data_source: AtomicU8,
    active_protocol: AtomicU8,
    active_codec_gen: AtomicU64,
    shutting_down: AtomicBool,
    terminal_state_emitted: AtomicBool,
    state_tx: Sender<TransportState>,
    repaint_hook: RwLock<Option<RepaintHook>>,
    /// Leaf condition variable waking any kernel-parked periodic TX timer immediately on
    /// stop, external TX generation bump, or session shutdown.
    tx_timer_wakeup_mutex: Mutex<()>,
    tx_timer_wakeup_cvar: Condvar,
}

/// Returns the host's current local-minus-UTC offset in seconds (e.g., `+28_800` for UTC+8).
#[cfg(windows)]
fn local_utc_offset_secs() -> i64 {
    use windows_sys::Win32::System::Time::{
        GetTimeZoneInformation, TIME_ZONE_ID_INVALID, TIME_ZONE_INFORMATION,
    };

    const TIME_ZONE_ID_STANDARD: u32 = 1;
    const TIME_ZONE_ID_DAYLIGHT: u32 = 2;

    // SAFETY: `TIME_ZONE_INFORMATION` is a plain Win32 C struct of integer/array POD fields;
    // zero-initializing it and passing a valid mutable pointer to `GetTimeZoneInformation`
    // upholds all Win32 FFI invariants.
    let mut tzi: TIME_ZONE_INFORMATION = unsafe { std::mem::zeroed() };
    let tz_id = unsafe { GetTimeZoneInformation(&mut tzi) };
    if tz_id == TIME_ZONE_ID_INVALID {
        return 0;
    }
    let active_bias = if tz_id == TIME_ZONE_ID_DAYLIGHT {
        tzi.DaylightBias
    } else if tz_id == TIME_ZONE_ID_STANDARD {
        tzi.StandardBias
    } else {
        0
    };
    // Win32 defines `UTC = local + bias`, so `local - UTC = -(Bias + active_bias) * 60`.
    let total_bias_mins = i64::from(tzi.Bias).saturating_add(i64::from(active_bias));
    total_bias_mins.saturating_neg().saturating_mul(60)
}

#[cfg(not(windows))]
fn local_utc_offset_secs() -> i64 {
    0
}

fn apply_utc_offset_ns(utc_ns: u64, offset_secs: i64) -> u64 {
    if offset_secs >= 0 {
        let offset_ns = offset_secs.unsigned_abs().saturating_mul(1_000_000_000);
        utc_ns.saturating_add(offset_ns)
    } else {
        let offset_ns = offset_secs.unsigned_abs().saturating_mul(1_000_000_000);
        utc_ns.saturating_sub(offset_ns)
    }
}

impl SessionShared {
    fn new(
        state_tx: Sender<TransportState>,
        initial_log_mode: u8,
        data_source: DataSource,
    ) -> Self {
        let epoch_instant = Instant::now();
        let utc_wall_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
            .unwrap_or(0);
        let epoch_wall_ns = apply_utc_offset_ns(utc_wall_ns, local_utc_offset_secs());
        Self {
            epoch_instant,
            epoch_wall_ns,
            active_tx_gen: AtomicU64::new(1),
            rx_bytes: AtomicU64::new(0),
            tx_bytes: AtomicU64::new(0),
            rx_dropped: AtomicU64::new(0),
            tx_dropped: AtomicU64::new(0),
            waveform_dropped: AtomicU64::new(0),
            decode_errors: AtomicU64::new(0),
            log_dropped: AtomicU64::new(0),
            log_errors: AtomicU64::new(0),
            state_dropped: AtomicU64::new(0),
            rx_rate: Mutex::new(SlidingRateWindow::new(epoch_instant)),
            tx_rate: Mutex::new(SlidingRateWindow::new(epoch_instant)),
            log_mode: AtomicU8::new(initial_log_mode),
            data_source: AtomicU8::new(data_source.as_u8()),
            active_protocol: AtomicU8::new(ProtocolKind::Raw.as_u8()),
            active_codec_gen: AtomicU64::new(0),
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

    fn data_source(&self) -> DataSource {
        DataSource::from_u8(self.data_source.load(Ordering::Acquire))
    }

    fn set_data_source(&self, source: DataSource) {
        self.data_source.store(source.as_u8(), Ordering::Release);
    }

    fn active_protocol(&self) -> ProtocolKind {
        ProtocolKind::from_u8(self.active_protocol.load(Ordering::Acquire))
    }

    fn set_active_protocol(&self, kind: ProtocolKind) {
        self.active_protocol.store(kind.as_u8(), Ordering::Release);
    }

    fn active_codec_gen(&self) -> u64 {
        self.active_codec_gen.load(Ordering::Acquire)
    }

    fn set_active_codec_gen(&self, generation: u64) {
        self.active_codec_gen.store(generation, Ordering::Release);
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
    decoder: Option<JoinHandle<()>>,
    logger: Option<JoinHandle<()>>,
}

/// Multi-threaded full-duplex serial session engine.
///
/// Isolates high-priority control-plane state transitions (`unbounded` channel) from bounded
/// UI RX data delivery (`try_send` drop-on-full), reader-side direct disk logging (`BufWriter`),
/// dedicated protocol waveform decoding (`baudcraft-decoder`), and generation-guarded TX
/// transmission.
pub struct SessionEngine {
    shared: Arc<SessionShared>,
    has_serial_control: bool,
    control: Arc<dyn SerialControl>,
    replay_control: Option<Arc<dyn ReplayControl>>,
    canceller: Arc<dyn TransportCanceller>,
    rx_rx: Receiver<RawChunk>,
    waveform_rx: Receiver<WaveformEnvelope>,
    state_rx: Receiver<TransportState>,
    tx_cmd_tx: RwLock<Option<Sender<TxEnvelope>>>,
    decoder_tx: RwLock<Option<Sender<DecoderMsg>>>,
    codec_switch_lock: Mutex<()>,
    log_tx: RwLock<Option<Sender<LogMsg>>>,
    periodic_tx: Mutex<Option<TxTimerHandle>>,
    threads: Mutex<SessionThreads>,
}

impl SessionEngine {
    /// Spawns a session engine with generalized transport parts and explicit channel capacities.
    #[must_use]
    pub fn spawn_with_controls(
        parts: GenericTransportParts,
        capacities: SessionCapacities,
    ) -> Self {
        Self::spawn_with_controls_and_log(parts, capacities, None)
    }

    /// Spawns a session engine with generalized transport parts and default channel capacities.
    #[must_use]
    pub fn spawn_with_controls_default(parts: GenericTransportParts) -> Self {
        Self::spawn_with_controls(parts, SessionCapacities::default())
    }

    /// Spawns a session engine with generalized transport parts, explicit capacities, and optional log sink.
    ///
    /// Defaults the recorded data source provenance to [`DataSource::Serial`].
    #[must_use]
    pub fn spawn_with_controls_and_log(
        parts: GenericTransportParts,
        caps: SessionCapacities,
        log_sink: Option<LogSinkConfig>,
    ) -> Self {
        Self::spawn_with_controls_log_and_source(parts, caps, log_sink, DataSource::Serial)
    }

    /// Spawns a session engine with generalized transport parts, explicit capacities, optional log
    /// sink, and explicit [`DataSource`] provenance recorded in `.bcrec` captures.
    #[must_use]
    pub fn spawn_with_controls_log_and_source(
        parts: GenericTransportParts,
        caps: SessionCapacities,
        log_sink: Option<LogSinkConfig>,
        data_source: DataSource,
    ) -> Self {
        let GenericTransportParts {
            reader,
            writer,
            serial_control,
            replay_control,
        } = parts;
        let has_serial_control = serial_control.is_some();
        let control = serial_control
            .unwrap_or_else(|| Arc::new(UnsupportedSerialControl) as Arc<dyn SerialControl>);

        // Extract the Send + Sync canceller handle BEFORE moving `reader` into the reader thread.
        let canceller = reader.canceller();

        let rx_cap = caps.rx_cap.max(1);
        let tx_cap = caps.tx_cap.max(1);
        let log_cap = caps.log_cap.max(1);
        let decoder_in_cap = caps.decoder_in_cap.max(1);
        let waveform_cap = caps.waveform_cap.max(1);

        let (state_tx, state_rx) = crossbeam_channel::unbounded::<TransportState>();
        let (rx_tx, rx_rx) = crossbeam_channel::bounded::<RawChunk>(rx_cap);
        let (tx_cmd_tx, tx_cmd_rx) = crossbeam_channel::bounded::<TxEnvelope>(tx_cap);
        let (log_tx, log_rx) = crossbeam_channel::bounded::<LogMsg>(log_cap);
        let (decoder_tx, decoder_rx) = crossbeam_channel::bounded::<DecoderMsg>(decoder_in_cap);
        let (waveform_tx, waveform_rx) =
            crossbeam_channel::bounded::<WaveformEnvelope>(waveform_cap);

        let mut initial_sink = None;
        let mut initial_open_error = None;
        if let Some(ref cfg) = log_sink {
            match ActiveSink::open(cfg) {
                Ok(sink) => initial_sink = Some(sink),
                Err(err) => initial_open_error = Some(err),
            }
        }

        let initial_mode = initial_sink.as_ref().map_or(LOG_MODE_OFF, ActiveSink::mode);
        let shared = Arc::new(SessionShared::new(state_tx, initial_mode, data_source));
        shared.emit_state(TransportState::Connected);
        if let Some(err) = initial_open_error {
            shared.record_log_error(err);
        }

        let logger_handle = spawn_logger_thread(log_rx, initial_sink, Arc::clone(&shared));
        let decoder_handle = spawn_decoder_thread(decoder_rx, waveform_tx, Arc::clone(&shared));
        let reader_handle = spawn_reader_thread(
            reader,
            rx_tx.clone(),
            log_tx.clone(),
            decoder_tx.clone(),
            Arc::clone(&shared),
        );
        let writer_handle = spawn_writer_thread(
            writer,
            tx_cmd_rx,
            rx_tx,
            log_tx.clone(),
            Arc::clone(&shared),
        );

        Self {
            shared,
            has_serial_control,
            control,
            replay_control,
            canceller,
            rx_rx,
            waveform_rx,
            state_rx,
            tx_cmd_tx: RwLock::new(Some(tx_cmd_tx)),
            decoder_tx: RwLock::new(Some(decoder_tx)),
            codec_switch_lock: Mutex::new(()),
            log_tx: RwLock::new(Some(log_tx)),
            periodic_tx: Mutex::new(None),
            threads: Mutex::new(SessionThreads {
                reader: Some(reader_handle),
                writer: Some(writer_handle),
                decoder: Some(decoder_handle),
                logger: Some(logger_handle),
            }),
        }
    }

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
        Self::spawn_with_controls_and_log(parts.into(), caps, log_sink)
    }

    /// Returns the active [`DataSource`] provenance tagged on `.bcrec` recordings.
    #[must_use]
    pub fn data_source(&self) -> DataSource {
        self.shared.data_source()
    }

    /// Updates the [`DataSource`] provenance tagged on subsequent `.bcrec` recordings.
    pub fn set_data_source(&self, source: DataSource) {
        self.shared.set_data_source(source);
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

    /// Hot-switches the active streaming protocol codec on the dedicated `baudcraft-decoder`
    /// thread without disconnecting the underlying serial transport.
    ///
    /// # Contract
    /// - [`ProtocolKind::Raw`] MUST be paired with `None` (bypasses decoding with zero RX cloning).
    /// - Non-`Raw` protocols (`FireWater`, `JustFloat`) MUST be paired with `Some(codec)`.
    /// - Mismatched `(kind, codec)` combinations return `Err(TransportError::Io(_))` without
    ///   mutating session state.
    /// - Calling after session shutdown returns `Err(TransportError::Disconnected(_))`.
    pub fn set_codec(
        &self,
        kind: ProtocolKind,
        codec: Option<Box<dyn ProtocolCodec>>,
    ) -> Result<(), TransportError> {
        match (kind, codec.is_some()) {
            (ProtocolKind::Raw, false) => {}
            (ProtocolKind::Raw, true) => {
                return Err(TransportError::Io(
                    "ProtocolKind::Raw must be paired with None codec".to_string(),
                ));
            }
            (
                ProtocolKind::FireWater | ProtocolKind::JustFloat | ProtocolKind::CustomTemplate,
                false,
            ) => {
                return Err(TransportError::Io(format!(
                    "protocol {kind:?} requires a Some(Box<dyn ProtocolCodec>) instance"
                )));
            }
            (
                ProtocolKind::FireWater | ProtocolKind::JustFloat | ProtocolKind::CustomTemplate,
                true,
            ) => {}
        }

        let _switch_guard = self
            .codec_switch_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);

        if self.shared.shutting_down.load(Ordering::Acquire) {
            return Err(TransportError::Disconnected(
                "cannot switch protocol codec on a shut-down session".to_string(),
            ));
        }

        let decoder_tx = {
            let guard = self
                .decoder_tx
                .read()
                .unwrap_or_else(PoisonError::into_inner);
            guard.clone().ok_or_else(|| {
                TransportError::Disconnected(
                    "protocol decoder channel is already closed".to_string(),
                )
            })?
        };

        let prev_gen = self.shared.active_codec_gen();
        let next_gen = prev_gen.wrapping_add(1);

        if kind == ProtocolKind::Raw {
            let prev_kind = self.shared.active_protocol();
            // Stop Reader cloning/forwarding immediately BEFORE asking decoder to drop old state.
            self.shared.set_active_protocol(ProtocolKind::Raw);
            decoder_tx
                .send_timeout(
                    DecoderMsg::SwitchCodec {
                        kind,
                        codec: None,
                        generation: next_gen,
                    },
                    CODEC_SWITCH_TIMEOUT,
                )
                .map_err(|err| match err {
                    SendTimeoutError::Timeout(_) => {
                        if !self.shared.shutting_down.load(Ordering::Acquire) {
                            self.shared.set_active_protocol(prev_kind);
                        }
                        TransportError::Io(
                            "timed out waiting for protocol decoder thread to switch to Raw"
                                .to_string(),
                        )
                    }
                    SendTimeoutError::Disconnected(_) => TransportError::Disconnected(
                        "protocol decoder thread has exited".to_string(),
                    ),
                })?;
            if !self.shared.shutting_down.load(Ordering::Acquire) {
                self.shared.set_active_codec_gen(next_gen);
            }
            return Ok(());
        }

        // Enqueue `SwitchCodec` BEFORE publishing the non-Raw `active_protocol` (Release) so all
        // subsequent Reader byte chunks enter the FIFO decoder queue strictly after the switch.
        decoder_tx
            .send_timeout(
                DecoderMsg::SwitchCodec {
                    kind,
                    codec,
                    generation: next_gen,
                },
                CODEC_SWITCH_TIMEOUT,
            )
            .map_err(|err| match err {
                SendTimeoutError::Timeout(_) => TransportError::Io(format!(
                    "timed out waiting for protocol decoder thread to switch to {kind:?}"
                )),
                SendTimeoutError::Disconnected(_) => {
                    TransportError::Disconnected("protocol decoder thread has exited".to_string())
                }
            })?;
        // Re-check `shutting_down` while still holding `codec_switch_lock` so a concurrent
        // `shutdown_and_flush()` can never race and observe a stale non-Raw protocol.
        if self.shared.shutting_down.load(Ordering::Acquire) {
            return Err(TransportError::Disconnected(
                "cannot switch protocol codec on a shut-down session".to_string(),
            ));
        }
        self.shared.set_active_codec_gen(next_gen);
        self.shared.set_active_protocol(kind);
        Ok(())
    }

    /// Returns the currently active decoding protocol mode.
    #[must_use]
    pub fn active_protocol(&self) -> ProtocolKind {
        self.shared.active_protocol()
    }

    /// Non-blockingly pops the next queued [`DecodedEvent`] from the bounded waveform channel,
    /// discarding any stale envelopes tagged with a superseded codec generation.
    #[must_use]
    pub fn try_recv_waveform(&self) -> Option<DecodedEvent> {
        let active_gen = self.shared.active_codec_gen();
        loop {
            match self.waveform_rx.try_recv() {
                Ok(envelope) if envelope.generation == active_gen => return Some(envelope.event),
                Ok(_) => continue,
                Err(_) => return None,
            }
        }
    }

    /// Returns `true` if at least one [`DecodedEvent`] is queued for UI waveform consumption.
    #[must_use]
    pub fn has_pending_waveform(&self) -> bool {
        !self.waveform_rx.is_empty()
    }

    /// Drains queued waveform [`DecodedEvent`] items into `on_event` within a per-frame time
    /// `budget`.
    ///
    /// Always processes at least one queued event (when available) before checking the deadline so
    /// even a tight or zero budget guarantees forward progress without starvation. Returns the
    /// number of drained events.
    pub fn drain_waveform_with_budget(
        &self,
        budget: Duration,
        mut on_event: impl FnMut(DecodedEvent),
    ) -> usize {
        let start = Instant::now();
        let mut drained = 0usize;
        while let Some(event) = self.try_recv_waveform() {
            on_event(event);
            drained += 1;
            if start.elapsed() >= budget {
                break;
            }
        }
        drained
    }

    /// Waits up to `timeout` for the next [`DecodedEvent::WaveformBatch`] event on the waveform
    /// channel.
    ///
    /// Auxiliary non-batch events (such as [`DecodedEvent::ChannelTopologyChanged`]) are skipped
    /// while waiting, mirroring [`Self::wait_for_error_timeout`]. Use [`Self::try_recv_waveform`]
    /// or [`Self::drain_waveform_with_budget`] to observe every event in exact FIFO order.
    #[must_use]
    pub fn wait_for_waveform_timeout(&self, timeout: Duration) -> Option<DecodedEvent> {
        let deadline = Instant::now() + timeout;
        loop {
            match self.waveform_rx.recv_deadline(deadline) {
                Ok(envelope)
                    if envelope.generation == self.shared.active_codec_gen()
                        && matches!(
                            envelope.event,
                            DecodedEvent::WaveformBatch { .. }
                                | DecodedEvent::WaveformBatchWithNames { .. }
                        ) =>
                {
                    return Some(envelope.event);
                }
                Ok(_) => continue,
                Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => return None,
            }
        }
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

    /// Returns whether this session is backed by a hardware serial line-control interface.
    #[must_use]
    pub fn has_serial_control(&self) -> bool {
        self.has_serial_control
    }

    /// Returns the optional replay controller when this session is backed by a replay transport.
    #[must_use]
    pub fn replay_control(&self) -> Option<Arc<dyn ReplayControl>> {
        self.replay_control.as_ref().map(Arc::clone)
    }

    /// Sets the hardware DTR line level if supported by the underlying transport.
    pub fn set_dtr(&self, level: bool) -> Result<(), TransportError> {
        self.control.set_dtr(level)
    }

    /// Sets the hardware RTS line level if supported by the underlying transport.
    pub fn set_rts(&self, level: bool) -> Result<(), TransportError> {
        self.control.set_rts(level)
    }

    /// Reconfigures the hardware serial baud rate if supported by the underlying transport.
    pub fn set_baud_rate(&self, baud: u32) -> Result<(), TransportError> {
        self.control.set_baud_rate(baud)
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
            waveform_dropped: self.shared.waveform_dropped.load(Ordering::Relaxed),
            decode_errors: self.shared.decode_errors.load(Ordering::Relaxed),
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

        // Reader has exited (dropping its `decoder_tx` clone). Serialize with any in-flight
        // `set_codec()` via `codec_switch_lock` (lock order: `threads -> codec_switch_lock ->
        // decoder_tx`) while taking, notifying, and dropping `self.decoder_tx` so no caller
        // retains a cloned sender or writes `active_protocol` after shutdown closes the channel.
        {
            let _switch_guard = self
                .codec_switch_lock
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let taken_decoder_tx = {
                let mut guard = self
                    .decoder_tx
                    .write()
                    .unwrap_or_else(PoisonError::into_inner);
                guard.take()
            };
            if let Some(decoder_tx) = taken_decoder_tx {
                match decoder_tx.try_send(DecoderMsg::Shutdown) {
                    Ok(()) | Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => {
                        // Full: decoder is actively draining and will exit on `shutting_down`.
                        // Disconnected: decoder already exited (any panic is caught on `join()`).
                    }
                }
                drop(decoder_tx);
            }
        }

        if let Some(decoder_handle) = threads.decoder.take()
            && let Err(payload) = decoder_handle.join()
        {
            let detail = panic_payload_message(payload);
            self.shared.emit_terminal_error(TransportError::Io(format!(
                "session decoder thread panicked: {detail}"
            )));
        }
        // Unconditionally reset `active_protocol` to Raw once decoder has terminated (including
        // unwind-on-panic exits where the decoder epilogue did not run).
        self.shared.set_active_protocol(ProtocolKind::Raw);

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
    decoder_tx: Sender<DecoderMsg>,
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
                        let timestamp_ns = reader
                            .last_chunk_timestamp_ns()
                            .unwrap_or_else(|| shared.now_timestamp_ns());
                        let chunk = RawChunk {
                            timestamp_ns,
                            direction: Direction::Rx,
                            data,
                        };

                        if shared.log_mode() != LOG_MODE_OFF {
                            shared.forward_to_logger(&log_tx, chunk.clone());
                        }

                        // Zero-overhead Raw bypass: only clone payload when a protocol decoder is active.
                        let decoder_payload = if shared.active_protocol() != ProtocolKind::Raw {
                            Some(chunk.data.clone())
                        } else {
                            None
                        };

                        // Deliver to Raw bypass channel BEFORE forwarding to decoder so any observer
                        // waking on a decoded waveform event is guaranteed to see the raw chunk too.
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

                        if let Some(data) = decoder_payload {
                            match decoder_tx.try_send(DecoderMsg::Chunk { timestamp_ns, data }) {
                                Ok(()) => {}
                                Err(TrySendError::Full(_)) => {
                                    shared.waveform_dropped.fetch_add(1, Ordering::Relaxed);
                                }
                                Err(TrySendError::Disconnected(_)) => {
                                    shared.waveform_dropped.fetch_add(1, Ordering::Relaxed);
                                    if !shared.shutting_down.load(Ordering::Acquire) {
                                        let prev = shared
                                            .active_protocol
                                            .swap(ProtocolKind::Raw.as_u8(), Ordering::AcqRel);
                                        if prev != ProtocolKind::Raw.as_u8() {
                                            shared.emit_state(TransportState::Error(
                                                TransportError::Io(
                                                    "protocol decoder channel disconnected unexpectedly"
                                                        .to_string(),
                                                ),
                                            ));
                                        }
                                    }
                                }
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

fn spawn_decoder_thread(
    decoder_rx: Receiver<DecoderMsg>,
    waveform_tx: Sender<WaveformEnvelope>,
    shared: Arc<SessionShared>,
) -> JoinHandle<()> {
    thread::Builder::new()
        .name("baudcraft-decoder".to_string())
        .spawn(move || {
            let mut active_codec: Option<Box<dyn ProtocolCodec>> = None;
            let mut active_generation: u64 = 0;
            let mut events: Vec<DecodedEvent> = Vec::with_capacity(DECODER_EVENT_BUF_INITIAL_CAP);

            while let Ok(msg) = decoder_rx.recv() {
                if shared.shutting_down.load(Ordering::Acquire) {
                    break;
                }
                match msg {
                    DecoderMsg::SwitchCodec {
                        kind,
                        codec,
                        generation,
                    } => {
                        active_generation = generation;
                        active_codec = match (kind, codec) {
                            (ProtocolKind::Raw, None) => None,
                            (
                                ProtocolKind::FireWater
                                | ProtocolKind::JustFloat
                                | ProtocolKind::CustomTemplate,
                                Some(new_codec),
                            ) => Some(new_codec),
                            (invalid_kind, invalid_codec) => {
                                shared.emit_state(TransportState::Error(TransportError::Io(
                                    format!(
                                        "decoder received mismatched codec switch ({invalid_kind:?}, has_codec={})",
                                        invalid_codec.is_some()
                                    ),
                                )));
                                None
                            }
                        };
                    }
                    DecoderMsg::Chunk { timestamp_ns, data } => {
                        let Some(codec) = active_codec.as_mut() else {
                            continue;
                        };
                        events.clear();
                        codec.decode(&data, timestamp_ns, &mut events);

                        let mut emitted_any = false;
                        let mut channel_disconnected = false;
                        for event in events.drain(..) {
                            match event {
                                DecodedEvent::WaveformBatch { .. }
                                | DecodedEvent::WaveformBatchWithNames { .. }
                                | DecodedEvent::ChannelTopologyChanged { .. }
                                | DecodedEvent::StructuredFrame(_) => {
                                    match waveform_tx.try_send(WaveformEnvelope {
                                        generation: active_generation,
                                        event,
                                    }) {
                                        Ok(()) => {
                                            emitted_any = true;
                                        }
                                        Err(TrySendError::Full(_)) => {
                                            shared
                                                .waveform_dropped
                                                .fetch_add(1, Ordering::Relaxed);
                                        }
                                        Err(TrySendError::Disconnected(_)) => {
                                            shared
                                                .waveform_dropped
                                                .fetch_add(1, Ordering::Relaxed);
                                            if !shared.shutting_down.load(Ordering::Acquire) {
                                                shared.emit_terminal_error(TransportError::Io(
                                                    "UI waveform channel disconnected unexpectedly"
                                                        .to_string(),
                                                ));
                                            }
                                            channel_disconnected = true;
                                            break;
                                        }
                                    }
                                }
                                DecodedEvent::CodecWarning(_warning) => {
                                    shared.decode_errors.fetch_add(1, Ordering::Relaxed);
                                }
                            }
                        }

                        if emitted_any {
                            shared.notify_repaint();
                        }
                        if channel_disconnected {
                            break;
                        }
                    }
                    DecoderMsg::Shutdown => {
                        break;
                    }
                }
            }

            shared.set_active_protocol(ProtocolKind::Raw);
        })
        .expect("failed to spawn baudcraft-decoder thread")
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

                        // Forward TX chunks to the logger in TextLog and StructuredRec modes;
                        // RawBinary captures RX bytes exclusively with zero TX clone pressure.
                        if matches!(
                            shared.log_mode(),
                            LOG_MODE_TEXT_LOG | LOG_MODE_STRUCTURED_REC
                        ) {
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
                            && let Err(err) = sink.write_chunk(&chunk, shared.data_source())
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
                ..SessionCapacities::default()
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
                ..SessionCapacities::default()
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
                ..SessionCapacities::default()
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
                ..SessionCapacities::default()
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

    #[test]
    fn test_runtime_protocol_hot_switch_clears_state_without_disconnect() {
        use baudcraft_core::{DecodedEvent, ProtocolKind};
        use baudcraft_protocols::create_codec;

        let (parts, harness) = MockTransport::new_pair();
        let session = SessionEngine::spawn_default(parts);
        assert_eq!(session.active_protocol(), ProtocolKind::Raw);

        session
            .set_codec(
                ProtocolKind::FireWater,
                create_codec(ProtocolKind::FireWater),
            )
            .unwrap();
        assert_eq!(session.active_protocol(), ProtocolKind::FireWater);

        harness.inject_rx(b"1.0,2.0\n");
        // Wait until waveform event arrives and raw chunk also arrived on Raw bypass
        let wf = session
            .wait_for_waveform_timeout(Duration::from_millis(500))
            .unwrap();
        assert!(
            matches!(wf, DecodedEvent::WaveformBatch { ref channels, .. } if channels == &[1.0, 2.0])
        );
        assert!(session.try_recv_rx().is_some());

        // Inject an incomplete FireWater partial line so the FireWater codec holds residual state,
        // then wait for reader to ingest it before hot-switching to JustFloat.
        let before_partial = session.stats().rx_bytes;
        let partial = b"99.0,100.";
        harness.inject_rx(partial);
        assert!(wait_until(Duration::from_millis(200), || {
            session.stats().rx_bytes >= before_partial + partial.len() as u64
        }));

        // Hot switch to JustFloat mid-session without disconnecting; old partial remainder MUST be discarded.
        session
            .set_codec(
                ProtocolKind::JustFloat,
                create_codec(ProtocolKind::JustFloat),
            )
            .unwrap();
        assert_eq!(session.active_protocol(), ProtocolKind::JustFloat);

        let mut jf = Vec::new();
        jf.extend_from_slice(&3.5f32.to_le_bytes());
        jf.extend_from_slice(&[0x00, 0x00, 0x80, 0x7F]);
        harness.inject_rx(&jf);
        let wf2 = session
            .wait_for_waveform_timeout(Duration::from_millis(500))
            .unwrap();
        assert!(
            matches!(wf2, DecodedEvent::WaveformBatch { ref channels, .. } if channels.len() == 1 && (channels[0] - 3.5).abs() < 1e-6),
            "expected clean JustFloat [3.5] after hot-switch, got {wf2:?}"
        );
        // Verify Raw bypass also delivered the JustFloat bytes without disconnecting.
        let mut raw_bytes = Vec::new();
        while let Some(chunk) = session.try_recv_rx() {
            raw_bytes.extend_from_slice(&chunk.data);
        }
        assert!(raw_bytes.ends_with(&jf));
        assert_eq!(
            session.wait_for_error_timeout(Duration::from_millis(20)),
            None
        );

        session.shutdown_and_flush();
    }

    #[test]
    fn test_raw_mode_zero_forwarding_and_switching_back_to_raw_stops_waveforms() {
        use baudcraft_protocols::create_codec;

        let (parts, harness) = MockTransport::new_pair();
        let session = SessionEngine::spawn_default(parts);
        assert_eq!(session.active_protocol(), ProtocolKind::Raw);

        // In initial Raw mode, FireWater-looking data must pass to Raw RX bypass ONLY,
        // producing zero waveform events and zero decode errors.
        harness.inject_rx(b"1.0,2.0\nnot_a_number\n");
        assert!(wait_until(Duration::from_millis(200), || {
            session.stats().rx_bytes == 21
        }));
        assert_eq!(
            session.wait_for_waveform_timeout(Duration::from_millis(40)),
            None
        );
        assert!(!session.has_pending_waveform());
        assert_eq!(session.stats().decode_errors, 0);
        assert_eq!(session.stats().waveform_dropped, 0);
        assert!(session.try_recv_rx().is_some());

        // Enable FireWater -> waveform arrives.
        session
            .set_codec(
                ProtocolKind::FireWater,
                create_codec(ProtocolKind::FireWater),
            )
            .unwrap();
        harness.inject_rx(b"4.5,5.5\n");
        let wf = session
            .wait_for_waveform_timeout(Duration::from_millis(500))
            .expect("FireWater waveform should arrive");
        assert!(
            matches!(wf, DecodedEvent::WaveformBatch { ref channels, .. } if channels == &[4.5, 5.5])
        );

        // Switch back to Raw -> no further waveform events are emitted, Raw RX continues unaffected.
        session.set_codec(ProtocolKind::Raw, None).unwrap();
        assert_eq!(session.active_protocol(), ProtocolKind::Raw);
        while session.try_recv_rx().is_some() {}

        let bytes_before = session.stats().rx_bytes;
        harness.inject_rx(b"9.0,10.0\n");
        assert!(wait_until(Duration::from_millis(200), || {
            session.stats().rx_bytes >= bytes_before + 9
        }));
        assert_eq!(
            session.wait_for_waveform_timeout(Duration::from_millis(40)),
            None
        );
        assert!(!session.has_pending_waveform());
        let raw_chunk = session
            .try_recv_rx()
            .expect("Raw bypass must remain active after switching back to Raw");
        assert_eq!(raw_chunk.data, b"9.0,10.0\n");

        session.shutdown_and_flush();
    }

    #[test]
    fn test_set_codec_rejects_mismatched_arguments_and_calls_after_shutdown() {
        use baudcraft_protocols::create_codec;

        let (parts, _harness) = MockTransport::new_pair();
        let session = SessionEngine::spawn_default(parts);

        // Raw + Some(_) must error and keep active_protocol == Raw
        let raw_with_codec =
            session.set_codec(ProtocolKind::Raw, create_codec(ProtocolKind::FireWater));
        assert!(matches!(raw_with_codec, Err(TransportError::Io(_))));
        assert_eq!(session.active_protocol(), ProtocolKind::Raw);

        // FireWater + None must error and keep active_protocol == Raw
        let fw_without_codec = session.set_codec(ProtocolKind::FireWater, None);
        assert!(matches!(fw_without_codec, Err(TransportError::Io(_))));
        assert_eq!(session.active_protocol(), ProtocolKind::Raw);

        // JustFloat + None must error and keep active_protocol == Raw
        let jf_without_codec = session.set_codec(ProtocolKind::JustFloat, None);
        assert!(matches!(jf_without_codec, Err(TransportError::Io(_))));
        assert_eq!(session.active_protocol(), ProtocolKind::Raw);

        // Valid switch succeeds, then mismatched switch preserves FireWater
        session
            .set_codec(
                ProtocolKind::FireWater,
                create_codec(ProtocolKind::FireWater),
            )
            .unwrap();
        assert_eq!(session.active_protocol(), ProtocolKind::FireWater);
        assert!(matches!(
            session.set_codec(ProtocolKind::JustFloat, None),
            Err(TransportError::Io(_))
        ));
        assert_eq!(session.active_protocol(), ProtocolKind::FireWater);

        // Calling set_codec after shutdown returns Disconnected
        session.shutdown_and_flush();
        assert!(matches!(
            session.set_codec(
                ProtocolKind::JustFloat,
                create_codec(ProtocolKind::JustFloat)
            ),
            Err(TransportError::Disconnected(_))
        ));
        assert!(matches!(
            session.set_codec(ProtocolKind::Raw, None),
            Err(TransportError::Disconnected(_))
        ));
    }

    #[test]
    fn test_waveform_queue_full_increments_waveform_dropped_without_blocking_reader() {
        use baudcraft_protocols::create_codec;

        let (parts, harness) = MockTransport::new_pair();
        let session = SessionEngine::spawn_with_capacities(
            parts,
            SessionCapacities {
                rx_cap: 256,
                tx_cap: 16,
                log_cap: 16,
                decoder_in_cap: 4,
                waveform_cap: 2,
            },
            None,
        );
        session
            .set_codec(
                ProtocolKind::FireWater,
                create_codec(ProtocolKind::FireWater),
            )
            .unwrap();

        // Inject 50 FireWater frames without consuming waveform_rx -> saturates waveform_cap=2.
        let mut total_bytes = 0u64;
        for i in 0..50u32 {
            let line = format!("{i}.0,{i}.5\n");
            total_bytes += line.len() as u64;
            harness.inject_rx(line.as_bytes());
        }

        // Reader must NOT block even though waveform_rx is completely full.
        assert!(
            wait_until(Duration::from_millis(500), || {
                session.stats().rx_bytes == total_bytes && session.stats().waveform_dropped > 0
            }),
            "reader must stay unblocked and waveform_dropped must increment; stats={:?}",
            session.stats()
        );
        assert!(session.stats().waveform_dropped > 0);
        assert!(session.has_pending_waveform());

        // Raw bypass still delivered all bytes unimpeded.
        let mut raw_total = 0u64;
        while let Some(chunk) = session.try_recv_rx() {
            raw_total += chunk.data.len() as u64;
        }
        assert_eq!(raw_total, total_bytes);

        session.shutdown_and_flush();
    }

    #[test]
    fn test_malformed_frames_increment_decode_errors_without_flooding_waveform_queue() {
        use baudcraft_protocols::create_codec;

        let (parts, harness) = MockTransport::new_pair();
        let session = SessionEngine::spawn_default(parts);
        session
            .set_codec(
                ProtocolKind::FireWater,
                create_codec(ProtocolKind::FireWater),
            )
            .unwrap();

        // 3 malformed FireWater lines (prefixed non-numeric, NaN, inf) followed by 1 valid line
        harness.inject_rx(b"sensor:garble_abc\nNaN,1.0\ninf,2.0\n12.5,25.0\n");

        let wf = session
            .wait_for_waveform_timeout(Duration::from_millis(500))
            .expect("valid FireWater line after malformed lines must still decode");
        assert!(
            matches!(wf, DecodedEvent::WaveformBatch { ref channels, .. } if channels == &[12.5, 25.0])
        );
        assert!(
            wait_until(Duration::from_millis(200), || {
                session.stats().decode_errors == 3
            }),
            "expected 3 FireWater decode_errors, got {}",
            session.stats().decode_errors
        );

        // Hot-switch to JustFloat and inject 1 misaligned garbage frame + 1 valid frame
        session
            .set_codec(
                ProtocolKind::JustFloat,
                create_codec(ProtocolKind::JustFloat),
            )
            .unwrap();
        let mut jf_payload = Vec::new();
        jf_payload.extend_from_slice(&[0xAA, 0xBB, 0xCC, 0x00, 0x00, 0x80, 0x7F]); // misaligned
        jf_payload.extend_from_slice(&(-7.25f32).to_le_bytes());
        jf_payload.extend_from_slice(&[0x00, 0x00, 0x80, 0x7F]);
        harness.inject_rx(&jf_payload);

        let wf2 = session
            .wait_for_waveform_timeout(Duration::from_millis(500))
            .expect("valid JustFloat frame after misaligned prefix must decode");
        assert!(
            matches!(wf2, DecodedEvent::WaveformBatch { ref channels, .. } if channels.len() == 1 && (channels[0] + 7.25).abs() < 1e-6)
        );
        assert!(
            wait_until(Duration::from_millis(200), || {
                session.stats().decode_errors == 4
            }),
            "expected cumulative 4 decode_errors, got {}",
            session.stats().decode_errors
        );

        // CodecWarning events must NOT be pushed into waveform_rx.
        while let Some(ev) = session.try_recv_waveform() {
            assert!(
                !matches!(ev, DecodedEvent::CodecWarning(_)),
                "CodecWarning must not be sent into waveform_rx"
            );
        }

        session.shutdown_and_flush();
    }

    #[test]
    fn test_drain_waveform_with_budget_has_pending_and_topology_ordering() {
        use baudcraft_protocols::create_codec;

        let (parts, harness) = MockTransport::new_pair();
        let session = SessionEngine::spawn_default(parts);
        let repaint_hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&repaint_hits);
        session.set_repaint_hook(Some(Arc::new(move || {
            hits_clone.fetch_add(1, Ordering::Relaxed);
        })));

        session
            .set_codec(
                ProtocolKind::FireWater,
                create_codec(ProtocolKind::FireWater),
            )
            .unwrap();

        assert!(!session.has_pending_waveform());
        // Single chunk containing 2-channel frames then a 3-channel frame (2 topology + 3 batches = 5 events)
        harness.inject_rx(b"1.0,2.0\n3.0,4.0\n5.0,6.0,7.0\n");

        assert!(wait_until(Duration::from_millis(500), || {
            session.has_pending_waveform()
        }));
        // Give decoder a brief moment to push all 5 events from the single chunk
        assert!(wait_until(Duration::from_millis(200), || {
            session.stats().rx_bytes == 28
        }));
        // Wait until all 5 events are drained using both zero-budget and generous-budget calls.
        let mut collected = Vec::new();
        let first_drained = session.drain_waveform_with_budget(Duration::ZERO, |ev| {
            collected.push(ev);
        });
        assert_eq!(
            first_drained, 1,
            "zero budget must still make forward progress with exactly 1 event"
        );

        assert!(wait_until(Duration::from_millis(500), || {
            session.drain_waveform_with_budget(Duration::from_millis(50), |ev| {
                collected.push(ev);
            });
            collected.len() == 5
        }));
        assert!(!session.has_pending_waveform());
        assert_eq!(session.try_recv_waveform(), None);

        assert_eq!(
            collected[0],
            DecodedEvent::ChannelTopologyChanged { channel_count: 2 }
        );
        assert!(matches!(
            collected[1],
            DecodedEvent::WaveformBatch { ref channels, .. } if channels == &[1.0, 2.0]
        ));
        assert!(matches!(
            collected[2],
            DecodedEvent::WaveformBatch { ref channels, .. } if channels == &[3.0, 4.0]
        ));
        assert_eq!(
            collected[3],
            DecodedEvent::ChannelTopologyChanged { channel_count: 3 }
        );
        assert!(matches!(
            collected[4],
            DecodedEvent::WaveformBatch { ref channels, .. } if channels == &[5.0, 6.0, 7.0]
        ));
        assert!(repaint_hits.load(Ordering::Relaxed) >= 1);

        session.shutdown_and_flush();
    }

    #[test]
    fn test_decoder_thread_panic_surfaces_error_and_direct_drop_exits_without_deadlock() {
        use baudcraft_protocols::create_codec;

        // Part A: custom ProtocolCodec panicking inside decoder thread surfaces error on shutdown
        struct PanickingCodec;
        impl ProtocolCodec for PanickingCodec {
            fn decode(&mut self, _data: &[u8], _ts_ns: u64, _out: &mut Vec<DecodedEvent>) {
                panic!("simulated decoder panic");
            }
        }

        let (parts_a, harness_a) = MockTransport::new_pair();
        let session_a = SessionEngine::spawn_default(parts_a);
        session_a
            .set_codec(ProtocolKind::FireWater, Some(Box::new(PanickingCodec)))
            .unwrap();
        harness_a.inject_rx(b"TRIGGER_DECODER_PANIC\n");
        std::thread::sleep(Duration::from_millis(30));
        session_a.shutdown_and_flush();

        let mut states = Vec::new();
        while let Some(st) = session_a.try_recv_state() {
            states.push(st);
        }
        assert!(
            states.iter().any(|st| matches!(
                st,
                TransportState::Error(TransportError::Io(msg))
                    if msg.contains("simulated decoder panic")
            )),
            "decoder panic must surface TransportState::Error with panic detail, got {states:?}"
        );
        assert!(
            !states.contains(&TransportState::Disconnected),
            "decoder panic must NOT be masked as clean TransportState::Disconnected, got {states:?}"
        );

        // Part B: direct Drop with active codec & saturated waveform queue never deadlocks
        let (parts_b, harness_b) = MockTransport::new_pair();
        let session_b = SessionEngine::spawn_with_capacities(
            parts_b,
            SessionCapacities {
                rx_cap: 4,
                tx_cap: 4,
                log_cap: 4,
                decoder_in_cap: 2,
                waveform_cap: 1,
            },
            None,
        );
        session_b
            .set_codec(
                ProtocolKind::FireWater,
                create_codec(ProtocolKind::FireWater),
            )
            .unwrap();
        for i in 0..40u32 {
            harness_b.inject_rx(format!("{i}.0,{i}.0\n").as_bytes());
        }
        std::thread::sleep(Duration::from_millis(15));

        let drop_start = Instant::now();
        drop(session_b);
        let drop_elapsed = drop_start.elapsed();
        assert!(
            drop_elapsed < Duration::from_millis(300),
            "direct drop with active decoder and full waveform queue must exit cleanly without deadlock, took {drop_elapsed:?}"
        );
    }

    #[test]
    fn test_decoder_input_channel_full_increments_waveform_dropped_without_blocking_reader() {
        use std::sync::mpsc;

        struct BlockingOnceCodec {
            entered_tx: Option<mpsc::Sender<()>>,
            release_rx: mpsc::Receiver<()>,
        }

        impl ProtocolCodec for BlockingOnceCodec {
            fn decode(&mut self, data: &[u8], ts_ns: u64, out: &mut Vec<DecodedEvent>) {
                if let Some(tx) = self.entered_tx.take() {
                    let send_res = tx.send(());
                    assert!(send_res.is_ok(), "test barrier receiver dropped early");
                    let recv_res = self.release_rx.recv_timeout(Duration::from_secs(2));
                    assert!(recv_res.is_ok(), "test barrier release timed out");
                }
                if !data.is_empty() {
                    out.push(DecodedEvent::WaveformBatch {
                        timestamp_ns: ts_ns,
                        channels: vec![f64::from(data[0])],
                    });
                }
            }
        }

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let codec = BlockingOnceCodec {
            entered_tx: Some(entered_tx),
            release_rx,
        };

        let (parts, harness) = MockTransport::new_pair();
        let session = SessionEngine::spawn_with_capacities(
            parts,
            SessionCapacities {
                rx_cap: 128,
                tx_cap: 16,
                log_cap: 16,
                // Cap 2 guarantees `SwitchCodec` + first chunk `b"A"` both fit without racing
                // before the decoder thread wakes, while still overflowing on the burst below.
                decoder_in_cap: 2,
                waveform_cap: 64,
            },
            None,
        );
        session
            .set_codec(ProtocolKind::FireWater, Some(Box::new(codec)))
            .unwrap();

        // First chunk parks the decoder thread inside `decode()`.
        harness.inject_rx(b"A");
        entered_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("decoder thread must enter blocking decode");
        assert!(wait_until(Duration::from_millis(200), || {
            session.stats().rx_bytes == 1
        }));

        // While decoder is parked, inject 20 more chunks (each 4 bytes); decoder_in_cap=2
        // overflows immediately, incrementing `waveform_dropped`, while Reader stays unblocked.
        for _ in 0..20 {
            harness.inject_rx(b"BCDE");
            // Brief yield so MockReader delivers distinct chunks to exercise decoder_tx saturation
            thread::sleep(Duration::from_millis(1));
        }

        let expected_bytes = 1 + 20 * 4;
        assert!(
            wait_until(Duration::from_millis(500), || {
                session.stats().rx_bytes == expected_bytes && session.stats().waveform_dropped > 0
            }),
            "reader must remain unblocked and record waveform_dropped on decoder_tx full; stats={:?}",
            session.stats()
        );

        // Release the decoder barrier and verify clean shutdown without deadlock.
        release_tx.send(()).unwrap();
        let wf = session
            .wait_for_waveform_timeout(Duration::from_millis(500))
            .expect("unblocked decoder must emit waveform event");
        assert!(matches!(
            wf,
            DecodedEvent::WaveformBatch { ref channels, .. } if channels == &[f64::from(b'A')]
        ));
        session.shutdown_and_flush();
    }

    #[test]
    fn test_switch_to_raw_timeout_rolls_back_active_protocol_without_state_tear() {
        use std::sync::mpsc;

        struct BlockingOnceCodec {
            entered_tx: Option<mpsc::Sender<()>>,
            release_rx: mpsc::Receiver<()>,
        }

        impl ProtocolCodec for BlockingOnceCodec {
            fn decode(&mut self, data: &[u8], ts_ns: u64, out: &mut Vec<DecodedEvent>) {
                if let Some(tx) = self.entered_tx.take() {
                    let send_res = tx.send(());
                    assert!(send_res.is_ok(), "test barrier receiver dropped early");
                    let recv_res = self.release_rx.recv_timeout(Duration::from_secs(3));
                    assert!(recv_res.is_ok(), "test barrier release timed out");
                }
                for &b in data {
                    out.push(DecodedEvent::WaveformBatch {
                        timestamp_ns: ts_ns,
                        channels: vec![f64::from(b)],
                    });
                }
            }
        }

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let codec = BlockingOnceCodec {
            entered_tx: Some(entered_tx),
            release_rx,
        };

        let (parts, harness) = MockTransport::new_pair();
        let session = SessionEngine::spawn_with_capacities(
            parts,
            SessionCapacities {
                rx_cap: 64,
                tx_cap: 16,
                log_cap: 16,
                // Cap 2 guarantees `SwitchCodec` + chunk `A` never race before decoder wakes.
                decoder_in_cap: 2,
                waveform_cap: 64,
            },
            None,
        );
        session
            .set_codec(ProtocolKind::FireWater, Some(Box::new(codec)))
            .unwrap();
        assert_eq!(session.active_protocol(), ProtocolKind::FireWater);

        // Chunk 1 parks the decoder inside `decode()`.
        harness.inject_rx(b"A");
        entered_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("decoder must enter blocking decode");
        assert!(wait_until(Duration::from_millis(200), || {
            session.stats().rx_bytes == 1
        }));

        // Fill both bounded slots (`decoder_in_cap = 2`) with distinct chunks while decoder is parked.
        harness.inject_rx(b"B");
        assert!(wait_until(Duration::from_millis(500), || {
            session.stats().rx_bytes == 2
        }));
        harness.inject_rx(b"C");
        assert!(wait_until(Duration::from_millis(500), || {
            session.stats().rx_bytes == 3
        }));

        // Switching FireWater -> Raw must time out on the full decoder queue AND roll back
        // `active_protocol` to FireWater so Reader and Decoder remain in sync.
        let res = session.set_codec(ProtocolKind::Raw, None);
        assert!(
            matches!(res, Err(TransportError::Io(ref msg)) if msg.contains("timed out")),
            "expected timeout error when decoder_tx is saturated, got {res:?}"
        );
        assert_eq!(
            session.active_protocol(),
            ProtocolKind::FireWater,
            "active_protocol must roll back to FireWater on Raw switch timeout"
        );

        // Release the decoder: queued chunks A, B, C plus a new chunk D must all decode under
        // the preserved FireWater codec without state tear.
        release_tx.send(()).unwrap();
        for expected in *b"ABC" {
            let wf = session
                .wait_for_waveform_timeout(Duration::from_millis(500))
                .expect("queued chunk must decode after unblock");
            assert!(matches!(
                wf,
                DecodedEvent::WaveformBatch { ref channels, .. } if channels == &[f64::from(expected)]
            ));
        }

        harness.inject_rx(b"D");
        let wf_d = session
            .wait_for_waveform_timeout(Duration::from_millis(500))
            .expect("chunk D must still be forwarded after rollback");
        assert!(matches!(
            wf_d,
            DecodedEvent::WaveformBatch { ref channels, .. } if channels == &[f64::from(b'D')]
        ));

        // Now that the decoder is healthy, switching to Raw succeeds cleanly.
        session.set_codec(ProtocolKind::Raw, None).unwrap();
        assert_eq!(session.active_protocol(), ProtocolKind::Raw);
        session.shutdown_and_flush();
    }

    #[test]
    fn test_concurrent_set_codec_and_shutdown_and_decoder_panic_reset_active_protocol_to_raw() {
        use std::sync::Barrier;

        use baudcraft_protocols::create_codec;

        // Part A: race `set_codec()` against `shutdown_and_flush()` repeatedly; after shutdown,
        // `active_protocol` must ALWAYS be `Raw` and subsequent `set_codec` must return Disconnected.
        for _ in 0..20 {
            let (parts, harness) = MockTransport::new_pair();
            let session = Arc::new(SessionEngine::spawn_default(parts));
            let barrier = Arc::new(Barrier::new(2));

            let s_switch = Arc::clone(&session);
            let b_switch = Arc::clone(&barrier);
            let switcher = thread::spawn(move || {
                b_switch.wait();
                for step in 0..16usize {
                    let res = match step % 3 {
                        0 => s_switch.set_codec(
                            ProtocolKind::FireWater,
                            create_codec(ProtocolKind::FireWater),
                        ),
                        1 => s_switch.set_codec(
                            ProtocolKind::JustFloat,
                            create_codec(ProtocolKind::JustFloat),
                        ),
                        _ => s_switch.set_codec(ProtocolKind::Raw, None),
                    };
                    if matches!(res, Err(TransportError::Disconnected(_))) {
                        break;
                    }
                }
            });

            let s_shutdown = Arc::clone(&session);
            let b_shutdown = Arc::clone(&barrier);
            let closer = thread::spawn(move || {
                b_shutdown.wait();
                harness.inject_rx(b"1.0,2.0\n");
                s_shutdown.shutdown_and_flush();
            });

            switcher.join().expect("switcher thread must not panic");
            closer.join().expect("closer thread must not panic");

            assert_eq!(
                session.active_protocol(),
                ProtocolKind::Raw,
                "active_protocol must be Raw after concurrent set_codec + shutdown_and_flush"
            );
            assert!(matches!(
                session.set_codec(
                    ProtocolKind::FireWater,
                    create_codec(ProtocolKind::FireWater)
                ),
                Err(TransportError::Disconnected(_))
            ));
            assert_eq!(session.active_protocol(), ProtocolKind::Raw);
        }

        // Part B: single-chunk decoder panic (Reader never sends a second chunk) -> `shutdown_and_flush`
        // must still surface the panic AND unconditionally reset `active_protocol()` to `Raw`.
        struct PanickingCodec {
            entered_tx: Option<Sender<()>>,
        }
        impl ProtocolCodec for PanickingCodec {
            fn decode(&mut self, _data: &[u8], _ts_ns: u64, _out: &mut Vec<DecodedEvent>) {
                if let Some(tx) = self.entered_tx.take() {
                    tx.send(()).expect("test panic-entry signal receiver alive");
                }
                panic!("simulated decoder panic for active_protocol reset");
            }
        }

        let (entered_tx, entered_rx) = crossbeam_channel::bounded(1);
        let (parts_p, harness_p) = MockTransport::new_pair();
        let session_p = SessionEngine::spawn_default(parts_p);
        session_p
            .set_codec(
                ProtocolKind::FireWater,
                Some(Box::new(PanickingCodec {
                    entered_tx: Some(entered_tx),
                })),
            )
            .unwrap();
        assert_eq!(session_p.active_protocol(), ProtocolKind::FireWater);

        // Inject strictly one chunk so Reader does not observe Disconnected on a second chunk.
        harness_p.inject_rx(b"PANIC_ONCE\n");
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("decoder must enter PanickingCodec::decode before shutdown");

        session_p.shutdown_and_flush();
        assert_eq!(
            session_p.active_protocol(),
            ProtocolKind::Raw,
            "shutdown_and_flush must reset active_protocol to Raw even after decoder panic"
        );
        assert!(matches!(
            session_p.set_codec(
                ProtocolKind::JustFloat,
                create_codec(ProtocolKind::JustFloat)
            ),
            Err(TransportError::Disconnected(_))
        ));
        assert_eq!(session_p.active_protocol(), ProtocolKind::Raw);

        let mut states = Vec::new();
        while let Some(st) = session_p.try_recv_state() {
            states.push(st);
        }
        assert!(states.iter().any(|st| matches!(
            st,
            TransportState::Error(TransportError::Io(msg))
                if msg.contains("simulated decoder panic for active_protocol reset")
        )));
        assert!(!states.contains(&TransportState::Disconnected));
    }

    #[test]
    fn test_hot_switch_filters_stale_queued_waveform_events_across_codec_generations() {
        use baudcraft_protocols::create_codec;

        let (parts, harness) = MockTransport::new_pair();
        let session = SessionEngine::spawn_default(parts);

        // 1. Enable FireWater and queue 6-channel waveform events in `waveform_rx` WITHOUT consuming them.
        session
            .set_codec(
                ProtocolKind::FireWater,
                create_codec(ProtocolKind::FireWater),
            )
            .unwrap();
        harness.inject_rx(b"1.0,2.0,3.0,4.0,5.0,6.0\n10.0,20.0,30.0,40.0,50.0,60.0\n");
        assert!(
            wait_until(Duration::from_secs(1), || session.has_pending_waveform()),
            "FireWater events must be queued in waveform_rx prior to hot-switch"
        );

        // 2. Hot-switch to JustFloat while stale FireWater events remain unread in `waveform_rx`.
        session
            .set_codec(
                ProtocolKind::JustFloat,
                create_codec(ProtocolKind::JustFloat),
            )
            .unwrap();

        // 3. Inject a 2-channel JustFloat frame and drain via both `drain_waveform_with_budget`
        //    and `try_recv_waveform`: ZERO stale 6-channel FireWater events may leak through.
        let mut jf_frame = Vec::with_capacity(12);
        jf_frame.extend_from_slice(&1.5_f32.to_le_bytes());
        jf_frame.extend_from_slice(&(-2.25_f32).to_le_bytes());
        jf_frame.extend_from_slice(&[0x00, 0x00, 0x80, 0x7F]);
        harness.inject_rx(&jf_frame);

        let mut received = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            session.drain_waveform_with_budget(Duration::from_millis(5), |ev| {
                received.push(ev);
            });
            if received
                .iter()
                .any(|ev| matches!(ev, DecodedEvent::WaveformBatch { .. }))
            {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }

        // Confirm no stale 6-channel topology or batch events leaked through.
        assert!(
            !received.is_empty(),
            "expected new JustFloat events after hot-switch"
        );
        for ev in &received {
            match ev {
                DecodedEvent::ChannelTopologyChanged { channel_count } => {
                    assert_eq!(
                        *channel_count, 2,
                        "stale 6-channel FireWater topology event must be discarded"
                    );
                }
                DecodedEvent::WaveformBatch { channels, .. }
                | DecodedEvent::WaveformBatchWithNames { channels, .. } => {
                    assert_eq!(
                        channels.len(),
                        2,
                        "stale 6-channel FireWater batch must be discarded, got {channels:?}"
                    );
                    assert!((channels[0] - 1.5).abs() < 1e-6);
                    assert!((channels[1] - (-2.25)).abs() < 1e-6);
                }
                DecodedEvent::CodecWarning(w) => panic!("unexpected warning: {w}"),
                DecodedEvent::StructuredFrame(frame) => {
                    panic!("unexpected structured frame: {}", frame.summary())
                }
            }
        }
        assert!(session.try_recv_waveform().is_none());
        assert!(!session.has_pending_waveform());

        // 4. Verify `wait_for_waveform_timeout` also filters stale envelopes across switches.
        harness.inject_rx(&jf_frame);
        assert!(wait_until(Duration::from_secs(1), || {
            session.has_pending_waveform()
        }));
        session
            .set_codec(
                ProtocolKind::FireWater,
                create_codec(ProtocolKind::FireWater),
            )
            .unwrap();
        harness.inject_rx(b"7.5,8.5,9.5\n");
        let wf = session
            .wait_for_waveform_timeout(Duration::from_secs(1))
            .expect("new FireWater frame must arrive");
        assert!(
            matches!(wf, DecodedEvent::WaveformBatch { ref channels, .. } if channels == &[7.5, 8.5, 9.5]),
            "wait_for_waveform_timeout must skip stale JustFloat batch and return FireWater [7.5, 8.5, 9.5], got {wf:?}"
        );

        session.shutdown_and_flush();
    }

    struct FixedTimestampReader {
        chunks: Mutex<std::collections::VecDeque<(u64, Vec<u8>)>>,
        last_ts: Option<u64>,
        cancelled: Arc<AtomicBool>,
    }

    struct SimpleBoolCanceller(Arc<AtomicBool>);

    impl TransportCanceller for SimpleBoolCanceller {
        fn cancel(&self) {
            self.0.store(true, Ordering::Release);
        }
    }

    impl TransportReader for FixedTimestampReader {
        fn read_chunk(&mut self, buf: &mut [u8]) -> Result<usize, TransportError> {
            if self.cancelled.load(Ordering::Acquire) {
                return Err(TransportError::Disconnected("cancelled".to_string()));
            }
            let mut guard = self.chunks.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some((ts, data)) = guard.pop_front() {
                let n = data.len().min(buf.len());
                buf[..n].copy_from_slice(&data[..n]);
                self.last_ts = Some(ts);
                return Ok(n);
            }
            drop(guard);
            thread::sleep(Duration::from_millis(5));
            Ok(0)
        }

        fn cancel(&self) {
            self.cancelled.store(true, Ordering::Release);
        }

        fn canceller(&self) -> Arc<dyn TransportCanceller> {
            Arc::new(SimpleBoolCanceller(Arc::clone(&self.cancelled)))
        }

        fn last_chunk_timestamp_ns(&self) -> Option<u64> {
            self.last_ts
        }
    }

    #[test]
    fn test_spawn_with_controls_non_serial_errors_and_timestamp_passthrough_to_structured_frame() {
        use baudcraft_core::ProtocolTemplate;
        use baudcraft_protocols::{TemplateCodec, TemplateEncodeInput, encode_template_frame};

        let tpl = ProtocolTemplate::generic_binary_example();
        let demo_frames: Vec<Vec<u8>> = (1u64..=10)
            .map(|seq| {
                encode_template_frame(
                    &tpl,
                    &TemplateEncodeInput {
                        field_values: vec![
                            ("节点地址".to_string(), 1.0),
                            ("通道 1".to_string(), 24.5),
                            ("通道 2".to_string(), 58.0),
                        ],
                        seq: Some(seq),
                        device_ts_ms: Some(seq * 100),
                        ..TemplateEncodeInput::default()
                    },
                )
                .expect("encode generic test frame")
                .wire_bytes
            })
            .collect();
        let sample_ts = 123_456_789u64;
        let sample_frame = demo_frames[0].clone();

        let ((_, writer, _), _harness) = MockTransport::new_pair();
        let mut queue = std::collections::VecDeque::new();
        queue.push_back((sample_ts, sample_frame.clone()));
        let reader = Box::new(FixedTimestampReader {
            chunks: Mutex::new(queue),
            last_ts: None,
            cancelled: Arc::new(AtomicBool::new(false)),
        });

        let session = SessionEngine::spawn_with_controls(
            GenericTransportParts {
                reader,
                writer,
                serial_control: None,
                replay_control: None,
            },
            SessionCapacities::default(),
        );

        assert!(!session.has_serial_control());
        assert!(session.replay_control().is_none());

        for err in [
            session.set_dtr(true).unwrap_err(),
            session.set_rts(false).unwrap_err(),
            session.set_baud_rate(115_200).unwrap_err(),
            session.control().set_dtr(true).unwrap_err(),
            session.control().set_rts(false).unwrap_err(),
            session.control().set_baud_rate(9600).unwrap_err(),
        ] {
            assert_eq!(
                err,
                TransportError::Io(
                    "serial line control is only available for Serial transports".to_string()
                )
            );
        }

        // Wait for raw chunk and verify timestamp passthrough
        assert!(wait_until(Duration::from_secs(1), || {
            session.has_pending_rx()
        }));
        let raw = session.try_recv_rx().expect("raw chunk");
        assert_eq!(raw.timestamp_ns, sample_ts);
        assert_eq!(raw.data, sample_frame);
        session.shutdown_and_flush();

        // Also verify last_chunk_timestamp_ns passes through to DecodedEvent::StructuredFrame
        let ((_, writer2, _), _harness2) = MockTransport::new_pair();
        let reader_ready = Arc::new(AtomicBool::new(false));
        struct GatedTimestampReader {
            ready: Arc<AtomicBool>,
            payload: Option<(u64, Vec<u8>)>,
            last_ts: Option<u64>,
            cancelled: Arc<AtomicBool>,
        }
        impl TransportReader for GatedTimestampReader {
            fn read_chunk(&mut self, buf: &mut [u8]) -> Result<usize, TransportError> {
                if self.cancelled.load(Ordering::Acquire) {
                    return Err(TransportError::Disconnected("cancelled".to_string()));
                }
                if self.ready.load(Ordering::Acquire)
                    && let Some((ts, data)) = self.payload.take()
                {
                    let n = data.len().min(buf.len());
                    buf[..n].copy_from_slice(&data[..n]);
                    self.last_ts = Some(ts);
                    return Ok(n);
                }
                thread::sleep(Duration::from_millis(2));
                Ok(0)
            }
            fn cancel(&self) {
                self.cancelled.store(true, Ordering::Release);
            }
            fn canceller(&self) -> Arc<dyn TransportCanceller> {
                Arc::new(SimpleBoolCanceller(Arc::clone(&self.cancelled)))
            }
            fn last_chunk_timestamp_ns(&self) -> Option<u64> {
                self.last_ts
            }
        }
        let session2 = SessionEngine::spawn_with_controls_default(GenericTransportParts {
            reader: Box::new(GatedTimestampReader {
                ready: Arc::clone(&reader_ready),
                payload: Some((987_654_321, sample_frame)),
                last_ts: None,
                cancelled: Arc::new(AtomicBool::new(false)),
            }),
            writer: writer2,
            serial_control: None,
            replay_control: None,
        });
        session2
            .set_codec(
                ProtocolKind::CustomTemplate,
                Some(Box::new(TemplateCodec::generic_binary_example())),
            )
            .expect("switch to CustomTemplate");
        reader_ready.store(true, Ordering::Release);

        let mut got_frame = None;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && got_frame.is_none() {
            session2.drain_waveform_with_budget(Duration::from_millis(10), |ev| {
                if let DecodedEvent::StructuredFrame(rec) = ev {
                    got_frame = Some(*rec);
                }
            });
            if got_frame.is_none() {
                thread::sleep(Duration::from_millis(2));
            }
        }
        let frame = got_frame.expect("StructuredFrame must be forwarded through waveform channel");
        assert_eq!(frame.host_rx_ns, 987_654_321);
        assert_eq!(frame.seq, Some(1));
        assert_eq!(frame.checksum_ok, Some(true));
        session2.shutdown_and_flush();

        // Verify StructuredFrame triggers repaint hook and accounts waveform_dropped when full
        let (parts3, harness3) = MockTransport::new_pair();
        let session3 = SessionEngine::spawn_with_capacities(
            parts3,
            SessionCapacities {
                waveform_cap: 1,
                ..SessionCapacities::default()
            },
            None,
        );
        let repaint_hits = Arc::new(AtomicUsize::new(0));
        let repaint_hits_clone = Arc::clone(&repaint_hits);
        session3.set_repaint_hook(Some(Arc::new(move || {
            repaint_hits_clone.fetch_add(1, Ordering::Relaxed);
        })));
        session3
            .set_codec(
                ProtocolKind::CustomTemplate,
                Some(Box::new(TemplateCodec::generic_binary_example())),
            )
            .expect("switch to CustomTemplate");

        // Inject 10 frames without draining waveform channel -> waveform_dropped must increment
        for frame in &demo_frames {
            harness3.inject_rx(frame);
        }
        assert!(wait_until(Duration::from_secs(1), || {
            session3.stats().waveform_dropped > 0
        }));
        assert!(repaint_hits.load(Ordering::Relaxed) > 0);
        session3.shutdown_and_flush();
    }

    #[test]
    fn test_structured_rec_bcrec_recording_roundtrips_through_load_replay_records() {
        use baudcraft_core::ReplayConfig;

        let temp_rec = unique_temp_path("session_structured.bcrec");
        remove_temp_file_if_exists(&temp_rec);

        let (parts, harness) = MockTransport::new_pair();
        // Tight rx_cap=2 to confirm .bcrec recording bypasses UI backpressure
        let session = SessionEngine::spawn_with_capacities(
            parts,
            SessionCapacities {
                rx_cap: 2,
                tx_cap: 16,
                log_cap: 128,
                ..SessionCapacities::default()
            },
            Some(LogSinkConfig::StructuredRec(temp_rec.clone())),
        );
        assert!(session.is_logging());

        let expected_rx: Vec<Vec<u8>> = vec![
            vec![0x01, 0x02, 0x03],
            vec![0xAA, 0x55, 0x00, 0xFF],
            vec![0xDE, 0xAD, 0xBE, 0xEF],
            vec![0x10, 0x20],
        ];
        assert!(session.send_bytes(vec![0xFE, 0xED]));
        for chunk in &expected_rx {
            harness.inject_rx(chunk);
            thread::sleep(Duration::from_millis(3));
        }

        assert!(wait_until(Duration::from_secs(1), || {
            let s = session.stats();
            s.rx_bytes == expected_rx.iter().map(|c| c.len() as u64).sum::<u64>() && s.tx_bytes == 2
        }));
        session.shutdown_and_flush();
        assert_eq!(session.log_errors(), 0);
        assert_eq!(session.log_dropped(), 0);

        // Verify raw file contains both Rx and Tx compact JSONL entries
        let raw_text = std::fs::read_to_string(&temp_rec).expect("read .bcrec");
        let lines: Vec<&str> = raw_text.lines().collect();
        assert_eq!(
            lines.len(),
            expected_rx.len() + 1,
            "expected {} Rx + 1 Tx lines, got:\n{raw_text}",
            expected_rx.len()
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("\"dir\":\"Tx\"") && l.contains("\"hex\":\"FEED\"")),
            "expected compact Tx line in .bcrec, got:\n{raw_text}"
        );

        // Lossless roundtrip via load_replay_records (filters Rx only and normalizes offsets)
        let loaded = crate::load_replay_records(&temp_rec, &ReplayConfig::default())
            .expect("load_replay_records must parse recorded .bcrec");
        assert_eq!(loaded.len(), expected_rx.len());
        assert_eq!(loaded[0].offset_ns, 0);
        assert!(loaded.windows(2).all(|w| w[0].offset_ns <= w[1].offset_ns));
        for (rec, exp) in loaded.iter().zip(expected_rx.iter()) {
            assert_eq!(&rec.data, exp);
            assert_eq!(rec.source, Some(DataSource::Serial));
        }

        remove_temp_file_if_exists(&temp_rec);
    }

    #[test]
    fn test_session_structured_rec_writes_simulator_and_serial_source_provenance() {
        use baudcraft_core::ReplayConfig;

        for (tag, source, expected_src_field) in [
            ("serial", DataSource::Serial, "\"src\":\"serial\""),
            ("simulator", DataSource::Simulator, "\"src\":\"simulator\""),
        ] {
            let temp_rec = unique_temp_path(&format!("session_provenance_{tag}.bcrec"));
            remove_temp_file_if_exists(&temp_rec);

            let (parts, harness) = MockTransport::new_pair();
            let session = SessionEngine::spawn_with_controls_log_and_source(
                parts.into(),
                SessionCapacities::default(),
                Some(LogSinkConfig::StructuredRec(temp_rec.clone())),
                source,
            );
            assert_eq!(session.data_source(), source);

            assert!(session.send_bytes(vec![0xDE, 0xAD]));
            harness.inject_rx(&[0xAA, 0x55, 0x01]);
            thread::sleep(Duration::from_millis(2));
            harness.inject_rx(&[0xAA, 0x55, 0x02]);

            assert!(wait_until(Duration::from_secs(1), || {
                let s = session.stats();
                s.rx_bytes == 6 && s.tx_bytes == 2
            }));
            session.shutdown_and_flush();
            assert_eq!(session.log_errors(), 0);

            let raw_text = std::fs::read_to_string(&temp_rec).expect("read .bcrec");
            let lines: Vec<&str> = raw_text.lines().collect();
            assert_eq!(lines.len(), 3, "expected 1 Tx + 2 Rx lines:\n{raw_text}");
            for line in &lines {
                assert!(
                    line.contains(expected_src_field),
                    "expected {expected_src_field} in line: {line}"
                );
            }

            let loaded = crate::load_replay_records(&temp_rec, &ReplayConfig::default())
                .expect("load recorded .bcrec");
            assert_eq!(loaded.len(), 2);
            assert_eq!(loaded[0].source, Some(source));
            assert_eq!(loaded[1].source, Some(source));
            assert_eq!(crate::summarize_replay_source(&loaded), Some(source));

            remove_temp_file_if_exists(&temp_rec);
        }
    }

    #[test]
    fn test_local_utc_offset_sane_range_midnight_wraparound_and_replay_unaffected() {
        let offset = local_utc_offset_secs();
        assert!(
            (-14 * 3_600..=14 * 3_600).contains(&offset),
            "host UTC offset {offset}s outside valid timezone range (-14h..=+14h)"
        );

        // Realistic 2026 Unix epoch base (2026-01-01 00:00:00 UTC) so negative offsets never underflow
        let day_base_ns: u64 = 1_767_225_600u64 * 1_000_000_000;

        // 1) Beijing UTC+8: 06:30:00.123 UTC -> [14:30:00.123]
        let utc_morning = day_base_ns + (6 * 3_600 + 30 * 60) * 1_000_000_000 + 123_000_000;
        let local_beijing = apply_utc_offset_ns(utc_morning, 8 * 3_600);
        assert_eq!(format_timestamp_prefix(local_beijing), "[14:30:00.123] ");

        // 2) Positive wrap across midnight: 20:30:00.456 UTC + 8h -> [04:30:00.456]
        let utc_evening = day_base_ns + (20 * 3_600 + 30 * 60) * 1_000_000_000 + 456_000_000;
        let local_next_day = apply_utc_offset_ns(utc_evening, 8 * 3_600);
        assert_eq!(format_timestamp_prefix(local_next_day), "[04:30:00.456] ");

        // 3) Negative wrap backward across midnight: 02:15:00.789 UTC - 8h -> [18:15:00.789]
        let utc_early = day_base_ns + (2 * 3_600 + 15 * 60) * 1_000_000_000 + 789_000_000;
        let local_prev_day = apply_utc_offset_ns(utc_early, -8 * 3_600);
        assert_eq!(format_timestamp_prefix(local_prev_day), "[18:15:00.789] ");

        // 4) Replay timestamps bypass local wall-clock offset and remain 0-based relative (00:00:00.xxx)
        let records = vec![
            baudcraft_core::ReplayRecord {
                offset_ns: 0,
                data: b"R0\n".to_vec(),
                source: Some(DataSource::Replay),
            },
            baudcraft_core::ReplayRecord {
                offset_ns: 250_000_000,
                data: b"R1\n".to_vec(),
                source: Some(DataSource::Replay),
            },
        ];
        let replay_cfg = baudcraft_core::ReplayConfig {
            path: "in-memory-tz-check.bcrec".to_string(),
            speed: 100.0,
            loop_enabled: false,
            ..baudcraft_core::ReplayConfig::default()
        };
        let parts =
            crate::open_replay_from_records(records, &replay_cfg).expect("open in-memory replay");
        let replay_ctrl = parts
            .replay_control
            .clone()
            .expect("replay must expose ReplayControl");
        let session = SessionEngine::spawn_with_controls_log_and_source(
            parts,
            SessionCapacities::default(),
            None,
            DataSource::Replay,
        );
        replay_ctrl.play();

        let mut chunks = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && chunks.len() < 2 {
            session.drain_rx_with_budget(Duration::from_millis(10), |chunk| {
                chunks.push(chunk);
            });
            if chunks.len() < 2 {
                thread::sleep(Duration::from_millis(2));
            }
        }
        session.shutdown_and_flush();
        assert_eq!(chunks.len(), 2);
        assert_eq!(
            format_timestamp_prefix(chunks[0].timestamp_ns),
            "[00:00:00.000] "
        );
        assert_eq!(
            format_timestamp_prefix(chunks[1].timestamp_ns),
            "[00:00:00.250] "
        );
    }
}
