//! Precision offline recording loader and playback transport (`.bcrec` / `.log` / `.bin`).

use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use baudcraft_core::{
    DataSource, MAX_REPLAY_BIN_INTERVAL_MS, MAX_REPLAY_CHUNK_SIZE, MAX_REPLAY_SPEED,
    MIN_REPLAY_SPEED, ReplayConfig, ReplayControl, ReplayProgress, ReplayRecord,
    TransportCanceller, TransportError, TransportReader, TransportWriter, validate_and_parse_hex,
};
use serde::Deserialize;
use spin_sleep::SpinSleeper;

use crate::GenericTransportParts;

/// Maximum permitted recording file size loaded into memory (64 MiB).
pub const MAX_REPLAY_FILE_BYTES: u64 = 64 * 1024 * 1024;

const NS_PER_MS: u64 = 1_000_000;
const NS_PER_DAY: u64 = 86_400 * 1_000_000_000;
const REPLAY_IDLE_POLL: Duration = Duration::from_millis(15);
const REPLAY_WAIT_SLICE_CAP: Duration = Duration::from_millis(15);
/// Windows `Condvar::wait_timeout` is quantized to the 15.625 ms system clock tick, so park on
/// the condvar only while more than one tick + safety margin remains; hand the remaining tail to
/// `SpinSleeper` in `<= 8 ms` interruptible slices for sub-millisecond accuracy without overshoot.
#[cfg(windows)]
const REPLAY_CVAR_THRESHOLD: Duration = Duration::from_millis(20);
#[cfg(windows)]
const REPLAY_CVAR_MARGIN: Duration = Duration::from_millis(18);
#[cfg(not(windows))]
const REPLAY_CVAR_THRESHOLD: Duration = Duration::from_millis(3);
#[cfg(not(windows))]
const REPLAY_CVAR_MARGIN: Duration = Duration::from_millis(2);
const REPLAY_SPIN_SLICE_MAX: Duration = Duration::from_millis(8);
const MIN_LOOP_TAIL_GAP_NS: u64 = 1_000_000; // 1 ms floor for monotonic loop timestamps

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReplayFileFormat {
    Bcrec,
    Log,
    Bin,
}

#[derive(Debug, Deserialize)]
struct BcrecLine {
    ts_ns: u64,
    dir: String,
    #[serde(default)]
    src: Option<DataSource>,
    hex: String,
}

fn validate_chunk_and_interval(config: &ReplayConfig) -> Result<(), TransportError> {
    if !(1..=MAX_REPLAY_CHUNK_SIZE).contains(&config.chunk_size) {
        return Err(TransportError::Io(format!(
            "replay chunk size {} is out of range (1..={MAX_REPLAY_CHUNK_SIZE} bytes)",
            config.chunk_size
        )));
    }
    if !(1..=MAX_REPLAY_BIN_INTERVAL_MS).contains(&config.bin_interval_ms) {
        return Err(TransportError::Io(format!(
            "replay binary chunk interval {} ms is out of range (1..={MAX_REPLAY_BIN_INTERVAL_MS} ms)",
            config.bin_interval_ms
        )));
    }
    Ok(())
}

fn validate_speed(speed: f64) -> Result<(), TransportError> {
    if !speed.is_finite() || !(MIN_REPLAY_SPEED..=MAX_REPLAY_SPEED).contains(&speed) {
        return Err(TransportError::Io(format!(
            "replay speed {speed} is out of range ({MIN_REPLAY_SPEED}..={MAX_REPLAY_SPEED})"
        )));
    }
    Ok(())
}

fn read_bounded_file(path: &Path) -> Result<Vec<u8>, TransportError> {
    let file = File::open(path).map_err(|err| {
        TransportError::Io(format!(
            "failed to open replay file '{}': {err}",
            path.display()
        ))
    })?;

    if let Ok(meta) = file.metadata()
        && meta.len() > MAX_REPLAY_FILE_BYTES
    {
        return Err(TransportError::Io(format!(
            "replay file '{}' size {} bytes exceeds maximum allowed limit ({MAX_REPLAY_FILE_BYTES} bytes)",
            path.display(),
            meta.len()
        )));
    }

    let mut bytes = Vec::new();
    let mut limited = file.take(MAX_REPLAY_FILE_BYTES.saturating_add(1));
    limited.read_to_end(&mut bytes).map_err(|err| {
        TransportError::Io(format!(
            "failed to read replay file '{}': {err}",
            path.display()
        ))
    })?;

    if bytes.len() as u64 > MAX_REPLAY_FILE_BYTES {
        return Err(TransportError::Io(format!(
            "replay file '{}' exceeds maximum allowed limit ({MAX_REPLAY_FILE_BYTES} bytes)",
            path.display()
        )));
    }

    Ok(bytes)
}

fn detect_format(path: &Path, bytes: &[u8]) -> ReplayFileFormat {
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        if ext.eq_ignore_ascii_case("bcrec") || ext.eq_ignore_ascii_case("jsonl") {
            return ReplayFileFormat::Bcrec;
        }
        if ext.eq_ignore_ascii_case("log") {
            return ReplayFileFormat::Log;
        }
        if ext.eq_ignore_ascii_case("bin") {
            return ReplayFileFormat::Bin;
        }
    }

    // Content sniff for extensionless or custom-extension files.
    if let Ok(text) = std::str::from_utf8(bytes) {
        let trimmed = text.trim_start_matches('\u{FEFF}').trim_start();
        if trimmed.starts_with('{') {
            return ReplayFileFormat::Bcrec;
        }
        if parse_log_timestamp_prefix(trimmed).is_some() {
            return ReplayFileFormat::Log;
        }
    }

    ReplayFileFormat::Bin
}

fn parse_bcrec_bytes(bytes: &[u8], path: &Path) -> Result<Vec<ReplayRecord>, TransportError> {
    let text = std::str::from_utf8(bytes).map_err(|err| {
        TransportError::Io(format!(
            "replay .bcrec file '{}' is not valid UTF-8: {err}",
            path.display()
        ))
    })?;
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);

    let mut records = Vec::new();
    let mut first_rx_ts: Option<u64> = None;
    let mut last_offset_ns: u64 = 0;

    for (idx, raw_line) in text.lines().enumerate() {
        let line_no = idx + 1;
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let entry: BcrecLine = serde_json::from_str(trimmed).map_err(|err| {
            TransportError::Io(format!(
                "malformed .bcrec JSON at line {line_no} in '{}': {err}",
                path.display()
            ))
        })?;

        let is_rx = if entry.dir.eq_ignore_ascii_case("Rx") {
            true
        } else if entry.dir.eq_ignore_ascii_case("Tx") {
            false
        } else {
            return Err(TransportError::Io(format!(
                "malformed .bcrec entry at line {line_no} in '{}': unsupported direction '{}' (expected 'Rx' or 'Tx')",
                path.display(),
                entry.dir
            )));
        };

        let payload = validate_and_parse_hex(&entry.hex).map_err(|err| {
            TransportError::Io(format!(
                "malformed .bcrec hex payload at line {line_no} in '{}': {err}",
                path.display()
            ))
        })?;

        if !is_rx || payload.is_empty() {
            continue;
        }

        let offset_ns = match first_rx_ts {
            Some(base) => entry.ts_ns.saturating_sub(base).max(last_offset_ns),
            None => {
                first_rx_ts = Some(entry.ts_ns);
                0
            }
        };
        last_offset_ns = offset_ns;

        records.push(ReplayRecord {
            offset_ns,
            data: payload,
            source: entry.src,
        });
    }

    if records.is_empty() {
        return Err(TransportError::Io(
            "replay file contains no RX records".to_string(),
        ));
    }

    Ok(records)
}

fn parse_ascii_digits(bytes: &[u8]) -> Option<u64> {
    if bytes.is_empty() {
        return None;
    }
    let mut acc = 0u64;
    for &b in bytes {
        if !b.is_ascii_digit() {
            return None;
        }
        acc = acc * 10 + u64::from(b - b'0');
    }
    Some(acc)
}

/// Parses a leading `[HH:MM:SS.mmm]` timestamp prefix, returning `(time_of_day_ns, rest_of_line)`.
fn parse_log_timestamp_prefix(line: &str) -> Option<(u64, &str)> {
    let bytes = line.as_bytes();
    if bytes.len() < 14 {
        return None;
    }
    if bytes[0] != b'['
        || bytes[3] != b':'
        || bytes[6] != b':'
        || bytes[9] != b'.'
        || bytes[13] != b']'
    {
        return None;
    }

    let hh = parse_ascii_digits(&bytes[1..3])?;
    let mm = parse_ascii_digits(&bytes[4..6])?;
    let ss = parse_ascii_digits(&bytes[7..9])?;
    let mmm = parse_ascii_digits(&bytes[10..13])?;

    if hh > 23 || mm > 59 || ss > 59 || mmm > 999 {
        return None;
    }

    let total_ms = ((hh * 3_600) + (mm * 60) + ss) * 1_000 + mmm;
    Some((total_ms * NS_PER_MS, &line[14..]))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LogDir {
    Rx,
    Tx,
}

fn parse_log_direction(rest: &str) -> Option<(LogDir, &str)> {
    let trimmed = rest.trim_start_matches([' ', '\t']);
    let candidates: &[(&str, LogDir)] = &[
        ("[RX]", LogDir::Rx),
        ("[rx]", LogDir::Rx),
        ("[TX]", LogDir::Tx),
        ("[tx]", LogDir::Tx),
        ("RX", LogDir::Rx),
        ("rx", LogDir::Rx),
        ("TX", LogDir::Tx),
        ("tx", LogDir::Tx),
    ];

    for &(token, dir) in candidates {
        if let Some(after) = trimmed.strip_prefix(token) {
            if after.is_empty() {
                return Some((dir, after));
            }
            if let Some(payload) = after.strip_prefix(' ') {
                return Some((dir, payload));
            }
            if let Some(payload) = after.strip_prefix('\t') {
                return Some((dir, payload));
            }
        }
    }

    None
}

fn parse_log_bytes(bytes: &[u8], path: &Path) -> Result<Vec<ReplayRecord>, TransportError> {
    let text = std::str::from_utf8(bytes).map_err(|err| {
        TransportError::Io(format!(
            "replay .log file '{}' is not valid UTF-8: {err}",
            path.display()
        ))
    })?;
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);

    let mut records: Vec<ReplayRecord> = Vec::new();
    let mut day_offset_ns: u64 = 0;
    let mut prev_tod_ns: Option<u64> = None;
    let mut first_rx_abs_ns: Option<u64> = None;
    let mut last_offset_ns: u64 = 0;
    let mut last_dir: Option<LogDir> = None;

    for (idx, raw_line) in text.lines().enumerate() {
        let line_no = idx + 1;
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.trim().is_empty() {
            continue;
        }

        let Some((tod_ns, rest)) = parse_log_timestamp_prefix(line) else {
            // Preserve multiline RX/TX continuation lines written by BaudCraft's `TextLog` sink
            // (e.g. a single RX chunk containing `1.0,2.0\n3.0,4.0\n`), while still rejecting
            // malformed timestamp headers starting with `[` or orphan lines before any record.
            if !line.starts_with('[')
                && let Some(prev_dir) = last_dir
            {
                if prev_dir == LogDir::Rx
                    && let Some(last_rec) = records.last_mut()
                {
                    last_rec.data.extend_from_slice(line.as_bytes());
                    last_rec.data.push(b'\n');
                }
                continue;
            }
            return Err(TransportError::Io(format!(
                "malformed .log timestamp at line {line_no} in '{}': expected '[HH:MM:SS.mmm]'",
                path.display()
            )));
        };

        let Some((dir, payload_str)) = parse_log_direction(rest) else {
            return Err(TransportError::Io(format!(
                "malformed .log direction at line {line_no} in '{}': expected '[RX]', 'RX', '[TX]', or 'TX'",
                path.display()
            )));
        };

        // Only treat backward jumps exceeding half a day (> 12h) as a genuine midnight rollover;
        // small backward jitter (e.g. concurrent RX/TX 1ms reorder) stays on the same day.
        if let Some(prev) = prev_tod_ns {
            if prev.saturating_sub(tod_ns) > NS_PER_DAY / 2 {
                day_offset_ns = day_offset_ns.saturating_add(NS_PER_DAY);
                prev_tod_ns = Some(tod_ns);
            } else {
                prev_tod_ns = Some(prev.max(tod_ns));
            }
        } else {
            prev_tod_ns = Some(tod_ns);
        }
        let abs_ns = day_offset_ns.saturating_add(tod_ns);
        last_dir = Some(dir);

        if dir != LogDir::Rx {
            continue;
        }

        let offset_ns = match first_rx_abs_ns {
            Some(base) => abs_ns.saturating_sub(base).max(last_offset_ns),
            None => {
                first_rx_abs_ns = Some(abs_ns);
                0
            }
        };
        last_offset_ns = offset_ns;

        let mut payload = Vec::with_capacity(payload_str.len() + 1);
        payload.extend_from_slice(payload_str.as_bytes());
        payload.push(b'\n');

        records.push(ReplayRecord {
            offset_ns,
            data: payload,
            source: None,
        });
    }

    if records.is_empty() {
        return Err(TransportError::Io(
            "replay file contains no RX records".to_string(),
        ));
    }

    Ok(records)
}

fn parse_bin_bytes(
    bytes: &[u8],
    config: &ReplayConfig,
) -> Result<Vec<ReplayRecord>, TransportError> {
    if bytes.is_empty() {
        return Err(TransportError::Io(
            "replay file contains no RX records".to_string(),
        ));
    }

    let step_ns = config.bin_interval_ms.saturating_mul(NS_PER_MS);
    let mut records = Vec::with_capacity(bytes.len().div_ceil(config.chunk_size));
    for (idx, chunk) in bytes.chunks(config.chunk_size).enumerate() {
        records.push(ReplayRecord {
            offset_ns: (idx as u64).saturating_mul(step_ns),
            data: chunk.to_vec(),
            source: None,
        });
    }

    Ok(records)
}

/// Summarizes the [`DataSource`] provenance across a loaded replay recording.
///
/// Returns `Some(src)` only when at least one non-empty record is present and **every** non-empty
/// record carries the exact same `Some(src)` tag. Returns `None` if `records` is empty, if any
/// non-empty record is untagged (`None`, such as legacy `.bcrec`, `.log`, `.bin`, or concatenated
/// legacy+tagged captures), or if distinct sources are mixed in the same file.
#[must_use]
pub fn summarize_replay_source(records: &[ReplayRecord]) -> Option<DataSource> {
    let mut found: Option<DataSource> = None;
    for rec in records {
        if rec.data.is_empty() {
            continue;
        }
        let src = rec.source?;
        match found {
            None => found = Some(src),
            Some(prev) if prev == src => {}
            Some(_) => return None,
        }
    }
    found
}

/// Loads replay records from a `.bcrec`/`.jsonl`, `.log`, or `.bin` recording file.
///
/// Enforces [`MAX_REPLAY_FILE_BYTES`] (64 MiB) to guard against out-of-memory loads and
/// returns clear line-numbered errors for malformed `.bcrec` / `.log` entries.
pub fn load_replay_records(
    path: &Path,
    config: &ReplayConfig,
) -> Result<Vec<ReplayRecord>, TransportError> {
    validate_chunk_and_interval(config)?;
    let bytes = read_bounded_file(path)?;
    match detect_format(path, &bytes) {
        ReplayFileFormat::Bcrec => parse_bcrec_bytes(&bytes, path),
        ReplayFileFormat::Log => parse_log_bytes(&bytes, path),
        ReplayFileFormat::Bin => parse_bin_bytes(&bytes, config),
    }
}

struct ReplaySharedState {
    playing: bool,
    speed: f64,
    loop_enabled: bool,
    paused_in_tail_gap: bool,
    cancelled: bool,
    next_index: usize,
    record_byte_offset: usize,
    seek_epoch: u64,
    last_emitted_offset_ns: u64,
    total_duration_ns: u64,
    cycle_base_ns: u64,
    anchor_wall: Instant,
    anchor_offset_ns: u64,
}

impl ReplaySharedState {
    fn current_virtual_offset_ns(&self, now: Instant) -> u64 {
        if !self.playing {
            return self.anchor_offset_ns;
        }
        #[allow(clippy::cast_precision_loss)]
        let wall_ns = now.saturating_duration_since(self.anchor_wall).as_nanos() as f64;
        let scaled = (wall_ns * self.speed).max(0.0);
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss
        )]
        let advance = if !scaled.is_finite() || scaled >= u64::MAX as f64 {
            u64::MAX
        } else {
            scaled as u64
        };
        self.anchor_offset_ns.saturating_add(advance)
    }
}

struct ReplayShared {
    records: Vec<ReplayRecord>,
    base_offset_ns: u64,
    total_duration_ns: u64,
    fallback_gap_ns: u64,
    state: Mutex<ReplaySharedState>,
    cvar: Condvar,
}

impl ReplayShared {
    fn loop_tail_gap_ns(&self) -> u64 {
        if self.records.len() > 1 && self.total_duration_ns > 0 {
            let intervals = (self.records.len() - 1) as u64;
            (self.total_duration_ns / intervals).max(MIN_LOOP_TAIL_GAP_NS)
        } else {
            self.fallback_gap_ns.max(MIN_LOOP_TAIL_GAP_NS)
        }
    }

    fn max_virtual_offset_ns(&self, state: &ReplaySharedState) -> u64 {
        let end = self.base_offset_ns.saturating_add(self.total_duration_ns);
        if state.loop_enabled && state.next_index >= self.records.len() {
            end.saturating_add(self.loop_tail_gap_ns())
        } else {
            end
        }
    }

    fn reset_for_next_cycle(&self, state: &mut ReplaySharedState, now: Instant) {
        let tail_gap = self.loop_tail_gap_ns();
        state.cycle_base_ns = state
            .cycle_base_ns
            .saturating_add(self.total_duration_ns)
            .saturating_add(tail_gap);
        state.next_index = 0;
        state.record_byte_offset = 0;
        state.paused_in_tail_gap = false;
        state.anchor_offset_ns = self.base_offset_ns;
        state.last_emitted_offset_ns = self.base_offset_ns;
        state.anchor_wall = now;
        state.seek_epoch = state.seek_epoch.wrapping_add(1);
    }

    fn cancel(&self) {
        {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.cancelled = true;
            state.playing = false;
            state.paused_in_tail_gap = false;
            state.seek_epoch = state.seek_epoch.wrapping_add(1);
        }
        self.cvar.notify_all();
    }
}

struct ReplayCanceller {
    shared: Arc<ReplayShared>,
}

impl TransportCanceller for ReplayCanceller {
    fn cancel(&self) {
        self.shared.cancel();
    }
}

struct ReplayControlHandle {
    shared: Arc<ReplayShared>,
}

impl ReplayControl for ReplayControlHandle {
    fn play(&self) {
        {
            let mut state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if state.cancelled || state.playing {
                return;
            }
            let now = Instant::now();
            if state.next_index >= self.shared.records.len() {
                if state.paused_in_tail_gap && state.loop_enabled {
                    state.paused_in_tail_gap = false;
                    state.anchor_wall = now;
                    state.seek_epoch = state.seek_epoch.wrapping_add(1);
                } else {
                    self.shared.reset_for_next_cycle(&mut state, now);
                }
            } else {
                state.paused_in_tail_gap = false;
                state.anchor_wall = now;
                state.seek_epoch = state.seek_epoch.wrapping_add(1);
            }
            state.playing = true;
        }
        self.shared.cvar.notify_all();
    }

    fn pause(&self) {
        {
            let mut state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if !state.playing {
                return;
            }
            let now = Instant::now();
            let max_offset = self.shared.max_virtual_offset_ns(&state);
            state.paused_in_tail_gap =
                state.loop_enabled && state.next_index >= self.shared.records.len();
            state.anchor_offset_ns = state.current_virtual_offset_ns(now).min(max_offset);
            state.anchor_wall = now;
            state.playing = false;
            state.seek_epoch = state.seek_epoch.wrapping_add(1);
        }
        self.shared.cvar.notify_all();
    }

    fn is_playing(&self) -> bool {
        self.shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .playing
    }

    fn set_speed(&self, multiplier: f64) -> Result<(), TransportError> {
        validate_speed(multiplier)?;
        {
            let mut state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if state.playing {
                let now = Instant::now();
                let max_offset = self.shared.max_virtual_offset_ns(&state);
                state.anchor_offset_ns = state.current_virtual_offset_ns(now).min(max_offset);
                state.anchor_wall = now;
            }
            state.speed = multiplier;
            state.seek_epoch = state.seek_epoch.wrapping_add(1);
        }
        self.shared.cvar.notify_all();
        Ok(())
    }

    fn speed(&self) -> f64 {
        self.shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .speed
    }

    fn seek_ratio(&self, ratio: f64) -> Result<(), TransportError> {
        if !ratio.is_finite() || !(0.0..=1.0).contains(&ratio) {
            return Err(TransportError::Io(format!(
                "replay seek ratio {ratio} is out of range (0.0..=1.0)"
            )));
        }

        let last_idx = self.shared.records.len().saturating_sub(1);
        let idx = if self.shared.total_duration_ns > 0 {
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                clippy::cast_precision_loss
            )]
            let target_rel_ns = (ratio * (self.shared.total_duration_ns as f64)).round() as u64;
            let target_abs_ns = self.shared.base_offset_ns.saturating_add(target_rel_ns);
            self.shared
                .records
                .partition_point(|r| r.offset_ns < target_abs_ns)
                .min(last_idx)
        } else {
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                clippy::cast_precision_loss
            )]
            {
                ((last_idx as f64) * ratio).round() as usize
            }
        };

        let target_offset_ns = self.shared.records[idx].offset_ns;
        {
            let mut state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            state.next_index = idx;
            state.record_byte_offset = 0;
            state.paused_in_tail_gap = false;
            state.anchor_offset_ns = target_offset_ns;
            state.last_emitted_offset_ns = target_offset_ns;
            state.anchor_wall = Instant::now();
            state.seek_epoch = state.seek_epoch.wrapping_add(1);
        }
        self.shared.cvar.notify_all();
        Ok(())
    }

    fn set_loop_enabled(&self, enabled: bool) {
        {
            let mut state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            state.loop_enabled = enabled;
            if !enabled {
                state.paused_in_tail_gap = false;
            }
        }
        self.shared.cvar.notify_all();
    }

    fn progress(&self) -> ReplayProgress {
        let state = self
            .shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let total_records = self.shared.records.len();
        let elapsed_ns = if state.next_index >= total_records {
            state.total_duration_ns
        } else {
            let next_offset = self.shared.records[state.next_index].offset_ns;
            state
                .current_virtual_offset_ns(Instant::now())
                .max(state.last_emitted_offset_ns)
                .min(next_offset)
                .saturating_sub(self.shared.base_offset_ns)
                .min(state.total_duration_ns)
        };
        ReplayProgress {
            current_index: state.next_index.min(total_records),
            total_records,
            elapsed_ns,
            total_duration_ns: state.total_duration_ns,
            playing: state.playing,
            speed: state.speed,
            loop_enabled: state.loop_enabled,
        }
    }
}

struct ReplayReader {
    shared: Arc<ReplayShared>,
    canceller: Arc<ReplayCanceller>,
    sleeper: SpinSleeper,
    last_chunk_ts_ns: Option<u64>,
}

impl ReplayReader {
    fn compute_wait_duration(delta_ns: u64, speed: f64) -> Duration {
        #[allow(clippy::cast_precision_loss)]
        let secs = (delta_ns as f64) / 1_000_000_000.0 / speed;
        if !secs.is_finite() || secs <= 0.0 {
            Duration::ZERO
        } else {
            Duration::try_from_secs_f64(secs).unwrap_or(REPLAY_WAIT_SLICE_CAP)
        }
    }

    fn deliver_current_record(
        shared: &ReplayShared,
        last_chunk_ts_ns: &mut Option<u64>,
        state: &mut ReplaySharedState,
        buf: &mut [u8],
    ) -> usize {
        let rec = &shared.records[state.next_index];
        let start = state.record_byte_offset;
        let remaining = &rec.data[start..];
        let take = remaining.len().min(buf.len());
        buf[..take].copy_from_slice(&remaining[..take]);

        let delivered_ts = state.cycle_base_ns.saturating_add(rec.offset_ns);
        state.last_emitted_offset_ns = rec.offset_ns;
        state.record_byte_offset = start + take;
        if state.record_byte_offset >= rec.data.len() {
            state.next_index += 1;
            state.record_byte_offset = 0;
            if state.next_index >= shared.records.len() && !state.loop_enabled {
                state.playing = false;
                state.paused_in_tail_gap = false;
            }
        }

        *last_chunk_ts_ns = Some(delivered_ts);
        take
    }
}

impl TransportReader for ReplayReader {
    fn read_chunk(&mut self, buf: &mut [u8]) -> Result<usize, TransportError> {
        if buf.is_empty() {
            let cancelled = self
                .shared
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .cancelled;
            if cancelled {
                return Err(TransportError::Disconnected(
                    "replay read cancelled".to_string(),
                ));
            }
            return Ok(0);
        }

        loop {
            let mut state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);

            if state.cancelled {
                return Err(TransportError::Disconnected(
                    "replay read cancelled".to_string(),
                ));
            }

            if !state.playing {
                let (guard, _) = self
                    .shared
                    .cvar
                    .wait_timeout(state, REPLAY_IDLE_POLL)
                    .unwrap_or_else(PoisonError::into_inner);
                if guard.cancelled {
                    return Err(TransportError::Disconnected(
                        "replay read cancelled".to_string(),
                    ));
                }
                if !guard.playing {
                    return Ok(0);
                }
                continue;
            }

            if state.next_index < self.shared.records.len() {
                // Deliver remaining fragment of an oversized record immediately without re-waiting.
                if state.record_byte_offset > 0 {
                    let take = Self::deliver_current_record(
                        &self.shared,
                        &mut self.last_chunk_ts_ns,
                        &mut state,
                        buf,
                    );
                    return Ok(take);
                }

                let target_offset = self.shared.records[state.next_index].offset_ns;
                let current_virtual = state.current_virtual_offset_ns(Instant::now());
                if target_offset > current_virtual {
                    let delta_ns = target_offset - current_virtual;
                    let wait_dur = Self::compute_wait_duration(delta_ns, state.speed);
                    if wait_dur > REPLAY_CVAR_THRESHOLD {
                        let coarse = (wait_dur - REPLAY_CVAR_MARGIN).min(REPLAY_WAIT_SLICE_CAP);
                        let epoch_before = state.seek_epoch;
                        let (_guard, _) = self
                            .shared
                            .cvar
                            .wait_timeout_while(state, coarse, |s| {
                                s.playing && !s.cancelled && s.seek_epoch == epoch_before
                            })
                            .unwrap_or_else(PoisonError::into_inner);
                        continue;
                    }
                    if wait_dur > REPLAY_SPIN_SLICE_MAX {
                        drop(state);
                        self.sleeper.sleep(REPLAY_SPIN_SLICE_MAX);
                        continue;
                    }
                    if !wait_dur.is_zero() {
                        drop(state);
                        self.sleeper.sleep(wait_dur);
                        // Re-enter main loop to re-check virtual clock, `playing`, `cancelled`,
                        // and `seek_epoch` so pause/play or speed changes during spin-sleep never
                        // emit a frame early.
                        continue;
                    }
                }

                let take = Self::deliver_current_record(
                    &self.shared,
                    &mut self.last_chunk_ts_ns,
                    &mut state,
                    buf,
                );
                return Ok(take);
            }

            // Reached end of recording (`next_index >= records.len()`).
            if !state.loop_enabled {
                state.playing = false;
                state.paused_in_tail_gap = false;
                let (guard, _) = self
                    .shared
                    .cvar
                    .wait_timeout(state, REPLAY_IDLE_POLL)
                    .unwrap_or_else(PoisonError::into_inner);
                if guard.cancelled {
                    return Err(TransportError::Disconnected(
                        "replay read cancelled".to_string(),
                    ));
                }
                if !guard.playing {
                    return Ok(0);
                }
                continue;
            }

            // Loop enabled: wait one inter-frame tail gap, then advance `cycle_base_ns` for monotonic timestamps.
            let tail_gap = self.shared.loop_tail_gap_ns();
            let wrap_offset = self
                .shared
                .base_offset_ns
                .saturating_add(self.shared.total_duration_ns)
                .saturating_add(tail_gap);
            let current_virtual = state.current_virtual_offset_ns(Instant::now());
            if wrap_offset > current_virtual {
                let delta_ns = wrap_offset - current_virtual;
                let wait_dur = Self::compute_wait_duration(delta_ns, state.speed);
                if wait_dur > REPLAY_CVAR_THRESHOLD {
                    let coarse = (wait_dur - REPLAY_CVAR_MARGIN).min(REPLAY_WAIT_SLICE_CAP);
                    let epoch_before = state.seek_epoch;
                    let (_guard, _) = self
                        .shared
                        .cvar
                        .wait_timeout_while(state, coarse, |s| {
                            s.playing
                                && s.loop_enabled
                                && !s.cancelled
                                && s.seek_epoch == epoch_before
                        })
                        .unwrap_or_else(PoisonError::into_inner);
                    continue;
                }
                if wait_dur > REPLAY_SPIN_SLICE_MAX {
                    drop(state);
                    self.sleeper.sleep(REPLAY_SPIN_SLICE_MAX);
                    continue;
                }
                if !wait_dur.is_zero() {
                    drop(state);
                    self.sleeper.sleep(wait_dur);
                    continue;
                }
            }

            self.shared.reset_for_next_cycle(&mut state, Instant::now());
        }
    }

    fn cancel(&self) {
        self.canceller.cancel();
    }

    fn canceller(&self) -> Arc<dyn TransportCanceller> {
        Arc::clone(&self.canceller) as Arc<dyn TransportCanceller>
    }

    fn last_chunk_timestamp_ns(&self) -> Option<u64> {
        self.last_chunk_ts_ns
    }
}

struct ReplayWriter;

impl TransportWriter for ReplayWriter {
    fn write_all(&mut self, _data: &[u8]) -> Result<(), TransportError> {
        Err(TransportError::Io(
            "replay transport is read-only; cannot transmit bytes during offline replay"
                .to_string(),
        ))
    }
}

/// Opens a replay transport backed by the file specified in `config.path`.
///
/// The returned transport starts in paused state (`is_playing() == false`) so callers can attach
/// a [`SessionEngine`](crate::SessionEngine) and configure a protocol codec before invoking
/// [`ReplayControl::play`] without racing against initial frames.
pub fn open_replay_transport(
    config: &ReplayConfig,
) -> Result<GenericTransportParts, TransportError> {
    config.validate()?;
    let records = load_replay_records(Path::new(config.path.trim()), config)?;
    open_replay_from_records(records, config)
}

/// Opens a replay transport directly from in-memory [`ReplayRecord`] entries with zero temporary
/// files.
///
/// The returned transport starts in paused state (`is_playing() == false`) so callers can attach
/// a [`SessionEngine`](crate::SessionEngine) and configure a protocol codec before invoking
/// [`ReplayControl::play`].
pub fn open_replay_from_records(
    records: Vec<ReplayRecord>,
    config: &ReplayConfig,
) -> Result<GenericTransportParts, TransportError> {
    validate_speed(config.speed)?;
    if !(1..=MAX_REPLAY_BIN_INTERVAL_MS).contains(&config.bin_interval_ms) {
        return Err(TransportError::Io(format!(
            "replay binary chunk interval {} ms is out of range (1..={MAX_REPLAY_BIN_INTERVAL_MS} ms)",
            config.bin_interval_ms
        )));
    }

    let mut normalized: Vec<ReplayRecord> = Vec::with_capacity(records.len());
    let mut last_offset: u64 = 0;
    for mut rec in records {
        if rec.data.is_empty() {
            continue;
        }
        if !normalized.is_empty() && rec.offset_ns < last_offset {
            rec.offset_ns = last_offset;
        }
        last_offset = rec.offset_ns;
        normalized.push(rec);
    }

    if normalized.is_empty() {
        return Err(TransportError::Io(
            "replay file contains no RX records".to_string(),
        ));
    }

    let base_offset_ns = normalized[0].offset_ns;
    let total_duration_ns = normalized
        .last()
        .map_or(0, |r| r.offset_ns.saturating_sub(base_offset_ns));
    let fallback_gap_ns = config.bin_interval_ms.saturating_mul(NS_PER_MS);

    let shared = Arc::new(ReplayShared {
        records: normalized,
        base_offset_ns,
        total_duration_ns,
        fallback_gap_ns,
        state: Mutex::new(ReplaySharedState {
            playing: false,
            speed: config.speed,
            loop_enabled: config.loop_enabled,
            paused_in_tail_gap: false,
            cancelled: false,
            next_index: 0,
            record_byte_offset: 0,
            seek_epoch: 0,
            last_emitted_offset_ns: base_offset_ns,
            total_duration_ns,
            cycle_base_ns: 0,
            anchor_wall: Instant::now(),
            anchor_offset_ns: base_offset_ns,
        }),
        cvar: Condvar::new(),
    });

    let canceller = Arc::new(ReplayCanceller {
        shared: Arc::clone(&shared),
    });
    let reader = Box::new(ReplayReader {
        shared: Arc::clone(&shared),
        canceller,
        sleeper: SpinSleeper::default(),
        last_chunk_ts_ns: None,
    });
    let writer = Box::new(ReplayWriter);
    let replay_control: Arc<dyn ReplayControl> = Arc::new(ReplayControlHandle { shared });

    Ok(GenericTransportParts {
        reader,
        writer,
        serial_control: None,
        replay_control: Some(replay_control),
    })
}

#[cfg(test)]
mod tests {
    use std::io::ErrorKind;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::thread;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use baudcraft_core::{
        DecodedEvent, DecodedFrameRecord, ProtocolKind, ProtocolTemplate, ReplayConfig,
        ReplayRecord, TransportError,
    };
    use baudcraft_protocols::{
        FaultInjection, TemplateCodec, TemplateEncodeInput, encode_template_frame,
    };

    use super::*;
    use crate::SessionEngine;

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn unique_temp_path(name: &str, ext: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "baudcraft_replay_{name}_{}_{nanos}_{seq}.{ext}",
            std::process::id()
        ))
    }

    fn remove_if_exists(path: &Path) {
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => panic!("failed to remove temp file '{}': {err}", path.display()),
        }
    }

    #[test]
    fn test_load_bcrec_log_midnight_and_bin_formats_with_error_guards() {
        let cfg = ReplayConfig {
            chunk_size: 4,
            bin_interval_ms: 25,
            ..ReplayConfig::default()
        };

        // 1. .bcrec JSONL: skips Tx & blank lines, normalizes first Rx ts_ns to 0, keeps monotonic
        let bcrec_path = unique_temp_path("valid", "bcrec");
        std::fs::write(
            &bcrec_path,
            concat!(
                "\n",
                "{\"ts_ns\":1000000000,\"dir\":\"Tx\",\"hex\":\"FF00\"}\n",
                "{\"ts_ns\":1500000000,\"dir\":\"Rx\",\"hex\":\"0102AB\"}\n",
                "   \n",
                "{\"ts_ns\":1750000000,\"dir\":\"Rx\",\"hex\":\"DE AD BE EF\"}\n",
            ),
        )
        .unwrap();
        let bcrec_records = load_replay_records(&bcrec_path, &cfg).expect("valid .bcrec");
        assert_eq!(bcrec_records.len(), 2);
        assert_eq!(bcrec_records[0].offset_ns, 0);
        assert_eq!(bcrec_records[0].data, vec![0x01, 0x02, 0xAB]);
        assert_eq!(bcrec_records[1].offset_ns, 250_000_000);
        assert_eq!(bcrec_records[1].data, vec![0xDE, 0xAD, 0xBE, 0xEF]);
        remove_if_exists(&bcrec_path);

        // 2. Auto-detect JSONL by leading '{' even without .bcrec/.jsonl extension
        let sniff_path = unique_temp_path("sniff", "txt");
        std::fs::write(
            &sniff_path,
            "{\"ts_ns\":500,\"dir\":\"Rx\",\"hex\":\"AA55\"}\n",
        )
        .unwrap();
        let sniff_records = load_replay_records(&sniff_path, &cfg).expect("auto-detected jsonl");
        assert_eq!(sniff_records.len(), 1);
        assert_eq!(sniff_records[0].offset_ns, 0);
        assert_eq!(sniff_records[0].data, vec![0xAA, 0x55]);
        remove_if_exists(&sniff_path);

        // 3. .log format with midnight wraparound (23:59:59.900 -> 00:00:00.100 = +200ms)
        let log_path = unique_temp_path("midnight", "log");
        std::fs::write(
            &log_path,
            concat!(
                "[23:59:59.800] [TX] PING\n",
                "[23:59:59.900] [RX] 1.5,2.5\n",
                "[00:00:00.100] RX 3.5,4.5\n",
                "[00:00:00.250] TX ACK\n",
                "[00:00:00.400] [RX] 5.5,6.5\n",
            ),
        )
        .unwrap();
        let log_records = load_replay_records(&log_path, &cfg).expect("valid .log with wraparound");
        assert_eq!(log_records.len(), 3);
        assert_eq!(log_records[0].offset_ns, 0);
        assert_eq!(log_records[0].data, b"1.5,2.5\n");
        assert_eq!(log_records[1].offset_ns, 200_000_000);
        assert_eq!(log_records[1].data, b"3.5,4.5\n");
        assert_eq!(log_records[2].offset_ns, 500_000_000);
        assert_eq!(log_records[2].data, b"5.5,6.5\n");
        remove_if_exists(&log_path);

        // 4. .bin format chunking with configured chunk_size & bin_interval_ms
        let bin_path = unique_temp_path("raw", "bin");
        std::fs::write(&bin_path, [1u8, 2, 3, 4, 5, 6, 7, 8, 9, 10]).unwrap();
        let bin_records = load_replay_records(&bin_path, &cfg).expect("valid .bin");
        assert_eq!(bin_records.len(), 3);
        assert_eq!(bin_records[0].offset_ns, 0);
        assert_eq!(bin_records[0].data, vec![1, 2, 3, 4]);
        assert_eq!(bin_records[1].offset_ns, 25_000_000);
        assert_eq!(bin_records[1].data, vec![5, 6, 7, 8]);
        assert_eq!(bin_records[2].offset_ns, 50_000_000);
        assert_eq!(bin_records[2].data, vec![9, 10]);
        remove_if_exists(&bin_path);

        // 5. Empty files and TX-only files must fail with clear no-RX-records error
        let empty_bin = unique_temp_path("empty", "bin");
        std::fs::write(&empty_bin, []).unwrap();
        let err_empty = load_replay_records(&empty_bin, &cfg).unwrap_err();
        assert!(
            err_empty.to_string().contains("no RX records"),
            "unexpected empty error: {err_empty}"
        );
        remove_if_exists(&empty_bin);

        let tx_only = unique_temp_path("tx_only", "bcrec");
        std::fs::write(&tx_only, "{\"ts_ns\":1,\"dir\":\"Tx\",\"hex\":\"AA\"}\n").unwrap();
        let err_tx = load_replay_records(&tx_only, &cfg).unwrap_err();
        assert!(
            err_tx.to_string().contains("no RX records"),
            "unexpected tx-only error: {err_tx}"
        );
        remove_if_exists(&tx_only);

        // 6. Malformed .bcrec line returns error mentioning line number
        let bad_bcrec = unique_temp_path("bad", "bcrec");
        std::fs::write(
            &bad_bcrec,
            "{\"ts_ns\":1,\"dir\":\"Rx\",\"hex\":\"AA\"}\n{not valid json}\n",
        )
        .unwrap();
        let err_bad = load_replay_records(&bad_bcrec, &cfg).unwrap_err();
        assert!(
            err_bad.to_string().contains("line 2"),
            "malformed .bcrec error must cite line 2, got: {err_bad}"
        );
        remove_if_exists(&bad_bcrec);

        // 7. Malformed .log line returns error mentioning line number
        let bad_log = unique_temp_path("bad", "log");
        std::fs::write(
            &bad_log,
            "[12:00:00.000] [RX] ok\n[99:00:00.000] [RX] invalid hour\n",
        )
        .unwrap();
        let err_bad_log = load_replay_records(&bad_log, &cfg).unwrap_err();
        assert!(
            err_bad_log.to_string().contains("line 2"),
            "malformed .log error must cite line 2, got: {err_bad_log}"
        );
        remove_if_exists(&bad_log);

        // 8. open_replay_transport loads from disk path cleanly
        let disk_rec = unique_temp_path("open_disk", "bcrec");
        std::fs::write(
            &disk_rec,
            "{\"ts_ns\":100,\"dir\":\"Rx\",\"hex\":\"CAFE\"}\n{\"ts_ns\":200,\"dir\":\"Rx\",\"hex\":\"BABE\"}\n",
        )
        .unwrap();
        let disk_cfg = ReplayConfig {
            path: disk_rec.to_string_lossy().into_owned(),
            speed: 10.0,
            ..ReplayConfig::default()
        };
        let mut disk_parts = open_replay_transport(&disk_cfg).expect("open_replay_transport");
        let disk_ctrl = disk_parts.replay_control.unwrap();
        disk_ctrl.play();
        let mut out = [0u8; 8];
        let n = disk_parts.reader.read_chunk(&mut out).unwrap();
        assert_eq!(&out[..n], &[0xCA, 0xFE]);
        remove_if_exists(&disk_rec);
    }

    fn build_generic_replay_records() -> Vec<ReplayRecord> {
        let tpl = ProtocolTemplate::generic_binary_example();
        let mut records = Vec::with_capacity(37);
        for seq in 1u64..=38 {
            if seq == 13 {
                continue;
            }
            let offset_ns = (seq - 1) * 150_000_000;
            let ch1 = 24.50 + ((seq % 12) as f64) * 0.05;
            let ch2 = if seq == 23 {
                99.00
            } else {
                58.00 + ((seq % 12) as f64) * 0.15
            };
            let fault = if seq == 24 {
                FaultInjection::CorruptChecksum
            } else {
                FaultInjection::None
            };
            let encoded = encode_template_frame(
                &tpl,
                &TemplateEncodeInput {
                    field_values: vec![
                        ("节点地址".to_string(), 1.0),
                        ("通道 1".to_string(), ch1),
                        ("通道 2".to_string(), ch2),
                    ],
                    seq: Some(seq),
                    device_ts_ms: Some((seq - 1) * 150),
                    fault,
                    ..TemplateEncodeInput::default()
                },
            )
            .expect("encode generic replay record");
            records.push(ReplayRecord {
                offset_ns,
                data: encoded.wire_bytes,
                source: None,
            });
        }
        records
    }

    #[test]
    fn test_generic_binary_e2e_replay_37_frames_with_template_codec() {
        let demo_records = build_generic_replay_records();
        assert_eq!(demo_records.len(), 37);

        let cfg = ReplayConfig {
            speed: 50.0, // 5.55s recording completes in ~111ms
            loop_enabled: false,
            ..ReplayConfig::default()
        };
        let parts =
            open_replay_from_records(demo_records.clone(), &cfg).expect("open generic replay");
        let session = SessionEngine::spawn_with_controls_default(parts);
        assert!(!session.has_serial_control());
        let replay_ctrl = session
            .replay_control()
            .expect("replay session must expose ReplayControl");

        session
            .set_codec(
                ProtocolKind::CustomTemplate,
                Some(Box::new(TemplateCodec::generic_binary_example())),
            )
            .expect("set TemplateCodec");

        replay_ctrl.play();

        let mut frames: Vec<DecodedFrameRecord> = Vec::new();
        let mut topology_events: Vec<usize> = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && frames.len() < 37 {
            session.drain_waveform_with_budget(Duration::from_millis(10), |ev| match ev {
                DecodedEvent::StructuredFrame(rec) => frames.push(*rec),
                DecodedEvent::ChannelTopologyChanged { channel_count } => {
                    topology_events.push(channel_count);
                }
                DecodedEvent::WaveformBatch { .. }
                | DecodedEvent::WaveformBatchWithNames { .. }
                | DecodedEvent::CodecWarning(_) => {}
            });
            if frames.len() < 37 {
                thread::sleep(Duration::from_millis(2));
            }
        }

        assert_eq!(frames.len(), 37, "must decode all 37 encoded replay frames");
        assert_eq!(
            topology_events,
            vec![2],
            "generic binary example emits 2-channel topology change once"
        );
        let plotted_count = frames.iter().filter(|f| !f.plot_values.is_empty()).count();
        assert_eq!(
            plotted_count, 36,
            "36 valid frames carry 2 plot channels (#1..12, #14..23, #25..38); #24 bad CRC does not plot"
        );

        // Timestamps must exactly preserve recorded acquisition offsets (independent of 50x speed)
        for (rec, frame) in demo_records.iter().zip(frames.iter()) {
            assert_eq!(
                frame.host_rx_ns, rec.offset_ns,
                "frame seq {:?} must preserve recorded acquisition offset_ns",
                frame.seq
            );
        }

        // Verify #12 -> #14 sequence gap (missing #13)
        let seqs: Vec<Option<u64>> = frames.iter().map(|f| f.seq).collect();
        assert!(seqs.contains(&Some(12)));
        assert!(!seqs.contains(&Some(13)));
        assert!(seqs.contains(&Some(14)));

        // Verify #23: valid CRC, 99.00 spike on channel 2
        let f23 = frames
            .iter()
            .find(|f| f.seq == Some(23))
            .expect("frame #23");
        assert_eq!(f23.checksum_ok, Some(true));
        assert_eq!(f23.plot_values.len(), 2);
        assert!((f23.plot_values[1] - 99.0).abs() < 1e-6);

        // Verify #24: intentionally bad CRC preserved in StructuredFrame without plot pollution
        let f24 = frames
            .iter()
            .find(|f| f.seq == Some(24))
            .expect("frame #24");
        assert_eq!(f24.checksum_ok, Some(false));
        assert!(f24.plot_values.is_empty());

        // Non-loop playback must auto-pause cleanly at EOF without emitting Disconnected error
        thread::sleep(Duration::from_millis(20));
        assert!(!replay_ctrl.is_playing());
        let progress = replay_ctrl.progress();
        assert_eq!(progress.current_index, 37);
        assert_eq!(progress.total_records, 37);
        assert!((progress.ratio() - 1.0).abs() < 1e-12);
        while let Some(state) = session.try_recv_state() {
            assert!(
                !matches!(state, baudcraft_core::TransportState::Error(_)),
                "EOF in non-loop replay must not emit transport error, got {state:?}"
            );
        }

        // Calling play() at EOF restarts playback cleanly without reconnecting the session
        replay_ctrl.play();
        assert!(replay_ctrl.is_playing());

        session.shutdown_and_flush();
    }

    #[test]
    fn test_replay_speed_1x_and_2x_timing_accuracy_under_2_percent() {
        // 11 records spaced 40ms apart = 400ms total recorded duration
        let records: Vec<ReplayRecord> = (0u64..=10)
            .map(|i| ReplayRecord {
                offset_ns: i * 40_000_000,
                data: vec![i as u8],
                source: None,
            })
            .collect();

        // 1x speed: expected wall span = 400ms
        let cfg_1x = ReplayConfig {
            speed: 1.0,
            loop_enabled: false,
            ..ReplayConfig::default()
        };
        let parts_1x = open_replay_from_records(records.clone(), &cfg_1x).unwrap();
        let ctrl_1x = parts_1x.replay_control.unwrap();
        let mut reader_1x = parts_1x.reader;
        ctrl_1x.play();
        let mut buf = [0u8; 16];
        let mut wall_1x = Vec::with_capacity(records.len());
        for (i, rec) in records.iter().enumerate() {
            let n = loop {
                let got = reader_1x.read_chunk(&mut buf).unwrap();
                if got > 0 {
                    break got;
                }
            };
            wall_1x.push(Instant::now());
            assert_eq!(n, 1);
            assert_eq!(buf[0], i as u8);
            assert_eq!(reader_1x.last_chunk_timestamp_ns(), Some(rec.offset_ns));
        }
        let span_1x = wall_1x.last().unwrap().duration_since(wall_1x[0]);
        let err_1x = (span_1x.as_secs_f64() - 0.400).abs() / 0.400;
        assert!(
            err_1x < 0.02,
            "1x replay relative timing error {:.3}% exceeded 2% (span={span_1x:?})",
            err_1x * 100.0
        );

        // 2x speed: expected wall span = 200ms
        let cfg_2x = ReplayConfig {
            speed: 2.0,
            loop_enabled: false,
            ..ReplayConfig::default()
        };
        let parts_2x = open_replay_from_records(records.clone(), &cfg_2x).unwrap();
        let ctrl_2x = parts_2x.replay_control.unwrap();
        let mut reader_2x = parts_2x.reader;
        ctrl_2x.play();
        let mut wall_2x = Vec::with_capacity(records.len());
        for (i, rec) in records.iter().enumerate() {
            let n = loop {
                let got = reader_2x.read_chunk(&mut buf).unwrap();
                if got > 0 {
                    break got;
                }
            };
            wall_2x.push(Instant::now());
            assert_eq!(n, 1);
            assert_eq!(buf[0], i as u8);
            assert_eq!(reader_2x.last_chunk_timestamp_ns(), Some(rec.offset_ns));
        }
        let span_2x = wall_2x.last().unwrap().duration_since(wall_2x[0]);
        let err_2x = (span_2x.as_secs_f64() - 0.200).abs() / 0.200;
        assert!(
            err_2x < 0.02,
            "2x replay relative timing error {:.3}% exceeded 2% (span={span_2x:?})",
            err_2x * 100.0
        );
    }

    #[test]
    fn test_replay_pause_resume_seek_loop_fragmented_read_cancel_and_readonly_writer() {
        // 1. Read-only writer always fails cleanly
        let records = vec![
            ReplayRecord {
                offset_ns: 0,
                data: b"AAAA".to_vec(),
                source: None,
            },
            ReplayRecord {
                offset_ns: 20_000_000,
                data: b"BBBB".to_vec(),
                source: None,
            },
            ReplayRecord {
                offset_ns: 40_000_000,
                data: b"CCCC".to_vec(),
                source: None,
            },
            ReplayRecord {
                offset_ns: 60_000_000,
                data: b"DDDD".to_vec(),
                source: None,
            },
        ];
        let cfg = ReplayConfig {
            speed: 1.0,
            loop_enabled: false,
            ..ReplayConfig::default()
        };
        let parts = open_replay_from_records(records, &cfg).unwrap();
        let ctrl = parts.replay_control.unwrap();
        let mut reader = parts.reader;
        let mut writer = parts.writer;

        let write_err = writer.write_all(b"TX").unwrap_err();
        assert!(
            write_err.to_string().contains("read-only"),
            "unexpected writer error: {write_err}"
        );

        // Parameter validation for set_speed & seek_ratio
        assert!(ctrl.set_speed(0.0).is_err());
        assert!(ctrl.set_speed(101.0).is_err());
        assert!(ctrl.set_speed(f64::NAN).is_err());
        assert!(ctrl.seek_ratio(-0.01).is_err());
        assert!(ctrl.seek_ratio(1.01).is_err());
        assert!(ctrl.seek_ratio(f64::INFINITY).is_err());

        // 2. Paused reader returns Ok(0) without advancing
        let mut buf = [0u8; 8];
        assert!(!ctrl.is_playing());
        assert_eq!(reader.read_chunk(&mut buf), Ok(0));
        assert_eq!(ctrl.progress().current_index, 0);

        // 3. Seek to 0.5 -> jumps to offset 30ms -> index 2 ("CCCC", offset 40ms)
        ctrl.seek_ratio(0.5).unwrap();
        assert_eq!(ctrl.progress().current_index, 2);
        ctrl.play();
        let n = reader.read_chunk(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"CCCC");
        assert_eq!(reader.last_chunk_timestamp_ns(), Some(40_000_000));

        // 4. Pause stops further delivery; resume continues to "DDDD"
        ctrl.pause();
        assert!(!ctrl.is_playing());
        assert_eq!(reader.read_chunk(&mut buf), Ok(0));

        ctrl.set_speed(10.0).unwrap();
        assert!((ctrl.speed() - 10.0).abs() < 1e-12);
        ctrl.set_loop_enabled(true);
        ctrl.play();

        let n2 = loop {
            let got = reader.read_chunk(&mut buf).unwrap();
            if got > 0 {
                break got;
            }
        };
        assert_eq!(&buf[..n2], b"DDDD");
        let ts_end_cycle0 = reader.last_chunk_timestamp_ns().unwrap();
        assert_eq!(ts_end_cycle0, 60_000_000);

        // 5. Loop wraparound produces "AAAA" with strictly greater monotonic timestamp
        let n3 = loop {
            let got = reader.read_chunk(&mut buf).unwrap();
            if got > 0 {
                break got;
            }
        };
        assert_eq!(&buf[..n3], b"AAAA");
        let ts_start_cycle1 = reader.last_chunk_timestamp_ns().unwrap();
        assert!(
            ts_start_cycle1 > ts_end_cycle0,
            "loop wrap must emit strictly increasing timestamps: {ts_start_cycle1} <= {ts_end_cycle0}"
        );

        // 6. Long record exceeding caller buffer is fragmented losslessly across reads
        let long_payload: Vec<u8> = (0u8..25).collect();
        let long_parts = open_replay_from_records(
            vec![ReplayRecord {
                offset_ns: 0,
                data: long_payload.clone(),
                source: None,
            }],
            &ReplayConfig::default(),
        )
        .unwrap();
        let long_ctrl = long_parts.replay_control.unwrap();
        let mut long_reader = long_parts.reader;
        long_ctrl.play();
        let mut small_buf = [0u8; 7];
        let mut reassembled = Vec::new();
        while reassembled.len() < long_payload.len() {
            let got = long_reader.read_chunk(&mut small_buf).unwrap();
            assert!(got > 0);
            assert_eq!(long_reader.last_chunk_timestamp_ns(), Some(0));
            reassembled.extend_from_slice(&small_buf[..got]);
        }
        assert_eq!(reassembled, long_payload);

        // 7. Zero-duration records seek cleanly by index
        let zero_dur_parts = open_replay_from_records(
            vec![
                ReplayRecord {
                    offset_ns: 0,
                    data: vec![10],
                    source: None,
                },
                ReplayRecord {
                    offset_ns: 0,
                    data: vec![20],
                    source: None,
                },
                ReplayRecord {
                    offset_ns: 0,
                    data: vec![30],
                    source: None,
                },
            ],
            &ReplayConfig::default(),
        )
        .unwrap();
        let zero_ctrl = zero_dur_parts.replay_control.unwrap();
        zero_ctrl.seek_ratio(0.5).unwrap();
        assert_eq!(zero_ctrl.progress().current_index, 1);
        zero_ctrl.seek_ratio(1.0).unwrap();
        assert_eq!(zero_ctrl.progress().current_index, 2);

        // 8. Cancel wakes blocked reader in < 50ms
        let slow_parts = open_replay_from_records(
            vec![
                ReplayRecord {
                    offset_ns: 0,
                    data: vec![1],
                    source: None,
                },
                ReplayRecord {
                    offset_ns: 5_000_000_000, // 5s gap
                    data: vec![2],
                    source: None,
                },
            ],
            &ReplayConfig::default(),
        )
        .unwrap();
        let slow_ctrl = slow_parts.replay_control.unwrap();
        let mut slow_reader = slow_parts.reader;
        let canceller = slow_reader.canceller();
        slow_ctrl.play();
        let mut one = [0u8; 4];
        assert_eq!(slow_reader.read_chunk(&mut one), Ok(1));

        let reader_thread = thread::spawn(move || {
            let mut b = [0u8; 4];
            slow_reader.read_chunk(&mut b)
        });
        thread::sleep(Duration::from_millis(10));
        let start = Instant::now();
        canceller.cancel();
        let cancel_res = reader_thread.join().expect("reader thread panicked");
        let cancel_elapsed = start.elapsed();
        assert!(matches!(cancel_res, Err(TransportError::Disconnected(_))));
        assert!(
            cancel_elapsed < Duration::from_millis(50),
            "cancel must wake reader within 50ms, took {cancel_elapsed:?}"
        );

        // 9. Dynamic set_speed mid-wait re-anchors smoothly without instant jump
        let dyn_parts = open_replay_from_records(
            vec![
                ReplayRecord {
                    offset_ns: 0,
                    data: vec![1],
                    source: None,
                },
                ReplayRecord {
                    offset_ns: 200_000_000, // 200ms
                    data: vec![2],
                    source: None,
                },
            ],
            &ReplayConfig {
                speed: 1.0,
                ..ReplayConfig::default()
            },
        )
        .unwrap();
        let dyn_ctrl = dyn_parts.replay_control.unwrap();
        let mut dyn_reader = dyn_parts.reader;
        dyn_ctrl.play();
        assert_eq!(dyn_reader.read_chunk(&mut one), Ok(1));

        let t0 = Instant::now();
        let ctrl_for_bg = Arc::clone(&dyn_ctrl);
        let speed_changer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(80));
            ctrl_for_bg.set_speed(4.0).unwrap();
        });
        let got_second = loop {
            let n = dyn_reader.read_chunk(&mut one).unwrap();
            if n > 0 {
                break n;
            }
        };
        let elapsed_dyn = t0.elapsed();
        speed_changer.join().unwrap();
        assert_eq!(got_second, 1);
        assert_eq!(one[0], 2);
        // 80ms at 1x (= 80ms virtual) + remaining 120ms at 4x (= 30ms wall) => ~110ms total
        assert!(
            elapsed_dyn >= Duration::from_millis(95) && elapsed_dyn <= Duration::from_millis(160),
            "dynamic set_speed mid-playback should smoothly re-anchor (~110ms), got {elapsed_dyn:?}"
        );
    }

    #[test]
    fn test_log_small_backward_jitter_and_session_text_log_multiline_roundtrip() {
        use crate::{LogSinkConfig, MockTransport, SessionCapacities};

        let cfg = ReplayConfig::default();

        // 1. Small 1ms concurrent RX/TX backward jitter must NOT trigger +24h midnight rollover
        let jitter_path = unique_temp_path("jitter", "log");
        std::fs::write(
            &jitter_path,
            concat!(
                "[00:00:10.005] [RX] 1.0,2.0\n",
                "[00:00:10.004] [TX] PING\n",
                "[00:00:10.015] [RX] 3.0,4.0\n",
            ),
        )
        .unwrap();
        let jitter_records =
            load_replay_records(&jitter_path, &cfg).expect("jitter .log must parse cleanly");
        assert_eq!(jitter_records.len(), 2);
        assert_eq!(jitter_records[0].offset_ns, 0);
        assert_eq!(jitter_records[0].data, b"1.0,2.0\n");
        assert_eq!(
            jitter_records[1].offset_ns, 10_000_000,
            "1ms backward TX jitter must not add 24 hours; expected 10ms"
        );
        assert_eq!(jitter_records[1].data, b"3.0,4.0\n");
        remove_if_exists(&jitter_path);

        // 2. Real SessionEngine LogSinkConfig::TextLog recording with multiline RX and TX chunks
        let text_log_path = unique_temp_path("session_multiline", "log");
        remove_if_exists(&text_log_path);
        let (parts, harness) = MockTransport::new_pair();
        let session = SessionEngine::spawn_with_capacities(
            parts,
            SessionCapacities::default(),
            Some(LogSinkConfig::TextLog(text_log_path.clone())),
        );
        let rx_multiline = b"1.0,2.0\n3.0,4.0\n";
        let tx_multiline = b"CMD_LINE_1\nCMD_LINE_2\n";
        harness.inject_rx(rx_multiline);
        assert!(session.send_bytes(tx_multiline.to_vec()));
        let rx_second = b"5.0,6.0\n";
        thread::sleep(Duration::from_millis(5));
        harness.inject_rx(rx_second);

        let deadline = Instant::now() + Duration::from_secs(1);
        while Instant::now() < deadline {
            let s = session.stats();
            if s.rx_bytes == (rx_multiline.len() + rx_second.len()) as u64
                && s.tx_bytes == tx_multiline.len() as u64
            {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        session.shutdown_and_flush();
        assert_eq!(session.log_errors(), 0);

        let loaded = load_replay_records(&text_log_path, &cfg)
            .expect("load_replay_records must parse SessionEngine multiline TextLog");
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].data, rx_multiline);
        assert_eq!(loaded[1].data, rx_second);
        remove_if_exists(&text_log_path);
    }

    #[test]
    fn test_sparse_progress_tracking_loop_tail_gap_speed_change_and_spin_sleep_pause_fence() {
        // 1. Sparse-frame progress reflects virtual elapsed time mid-gap and freezes on pause
        let sparse_records = vec![
            ReplayRecord {
                offset_ns: 0,
                data: vec![0xA1],
                source: None,
            },
            ReplayRecord {
                offset_ns: 400_000_000, // 400ms sparse gap
                data: vec![0xA2],
                source: None,
            },
        ];
        let sparse_parts =
            open_replay_from_records(sparse_records, &ReplayConfig::default()).unwrap();
        let sparse_ctrl = sparse_parts.replay_control.unwrap();
        let mut sparse_reader = sparse_parts.reader;

        assert_eq!(sparse_ctrl.progress().elapsed_ns, 0);
        sparse_ctrl.play();
        let mut b = [0u8; 4];
        assert_eq!(sparse_reader.read_chunk(&mut b), Ok(1));

        thread::sleep(Duration::from_millis(120));
        sparse_ctrl.pause();
        let paused_progress = sparse_ctrl.progress();
        assert!(
            paused_progress.elapsed_ns >= 80_000_000 && paused_progress.elapsed_ns <= 250_000_000,
            "sparse mid-gap progress must reflect virtual position (~120ms), got {} ns",
            paused_progress.elapsed_ns
        );
        thread::sleep(Duration::from_millis(40));
        assert_eq!(
            sparse_ctrl.progress().elapsed_ns,
            paused_progress.elapsed_ns,
            "elapsed_ns must remain frozen while paused"
        );
        sparse_reader.cancel();

        // 2. Loop tail-gap mid-wait set_speed preserves already-waited progress & resets elapsed_ns on wrap
        let loop_records = vec![
            ReplayRecord {
                offset_ns: 0,
                data: vec![1],
                source: None,
            },
            ReplayRecord {
                offset_ns: 200_000_000, // total_duration = 200ms, tail_gap = 200ms
                data: vec![2],
                source: None,
            },
        ];
        let loop_parts = open_replay_from_records(
            loop_records,
            &ReplayConfig {
                speed: 1.0,
                loop_enabled: true,
                ..ReplayConfig::default()
            },
        )
        .unwrap();
        let loop_ctrl = loop_parts.replay_control.unwrap();
        let mut loop_reader = loop_parts.reader;
        loop_ctrl.play();
        assert_eq!(loop_reader.read_chunk(&mut b), Ok(1));
        assert_eq!(b[0], 1);
        // Deliver second record at t ~ 200ms
        let n2 = loop {
            let n = loop_reader.read_chunk(&mut b).unwrap();
            if n > 0 {
                break n;
            }
        };
        assert_eq!(n2, 1);
        assert_eq!(b[0], 2);

        // Now inside the 200ms tail gap: wait 120ms at 1x, then call set_speed(1.0).
        // With tail-gap preservation, total wait remains ~200ms; if anchor were wrongly clamped
        // back to total_duration_ns (200ms), remaining would reset to 200ms => >=320ms total!
        let tail_start = Instant::now();
        let loop_ctrl_bg = Arc::clone(&loop_ctrl);
        let tail_thread = thread::spawn(move || {
            thread::sleep(Duration::from_millis(120));
            loop_ctrl_bg.set_speed(1.0).unwrap();
        });
        let n3 = loop {
            let n = loop_reader.read_chunk(&mut b).unwrap();
            if n > 0 {
                break n;
            }
        };
        let tail_elapsed = tail_start.elapsed();
        tail_thread.join().unwrap();
        assert_eq!(n3, 1);
        assert_eq!(b[0], 1);
        assert!(
            tail_elapsed >= Duration::from_millis(180)
                && tail_elapsed <= Duration::from_millis(260),
            "tail-gap set_speed must preserve waited progress (~200ms, not >=320ms reset), got {tail_elapsed:?}"
        );
        // Right after wrap + delivering record 0 at offset 0, elapsed_ns must be near 0 (not stuck at 200ms)
        let after_wrap = loop_ctrl.progress();
        assert!(
            after_wrap.elapsed_ns < 50_000_000,
            "elapsed_ns must reset on loop wrap, got {} ns",
            after_wrap.elapsed_ns
        );

        // 2b. Loop tail-gap mid-wait pause() -> 60ms -> play() must neither skip remaining gap
        // nor reset the entire 200ms tail gap.
        let n4 = loop {
            let n = loop_reader.read_chunk(&mut b).unwrap();
            if n > 0 {
                break n;
            }
        };
        assert_eq!(n4, 1);
        assert_eq!(b[0], 2);

        // Inside cycle 1's 200ms tail gap: wait 80ms -> pause() -> sleep 60ms -> play().
        // Remaining tail gap after play() is ~120ms (total from record 2 ~260ms).
        let tail_pause_start = Instant::now();
        let loop_ctrl_pause_bg = Arc::clone(&loop_ctrl);
        let (resumed_tx, resumed_rx) = std::sync::mpsc::channel();
        let pause_thread = thread::spawn(move || {
            thread::sleep(Duration::from_millis(80));
            loop_ctrl_pause_bg.pause();
            thread::sleep(Duration::from_millis(60));
            let resumed_at = Instant::now();
            loop_ctrl_pause_bg.play();
            resumed_tx.send(resumed_at).unwrap();
        });
        let n5 = loop {
            let n = loop_reader.read_chunk(&mut b).unwrap();
            if n > 0 {
                break n;
            }
        };
        let wrapped_at = Instant::now();
        let resumed_at = resumed_rx.recv().unwrap();
        pause_thread.join().unwrap();
        assert_eq!(n5, 1);
        assert_eq!(b[0], 1);
        let post_resume_wait = wrapped_at.saturating_duration_since(resumed_at);
        let total_tail_with_pause = wrapped_at.duration_since(tail_pause_start);
        assert!(
            post_resume_wait >= Duration::from_millis(70)
                && post_resume_wait <= Duration::from_millis(165),
            "tail-gap pause/play must wait remaining ~120ms (neither immediate skip nor 200ms reset), got {post_resume_wait:?}"
        );
        assert!(
            total_tail_with_pause >= Duration::from_millis(240)
                && total_tail_with_pause <= Duration::from_millis(330),
            "tail-gap total including 60ms pause should be ~260ms, got {total_tail_with_pause:?}"
        );
        loop_reader.cancel();

        // 3. Pause + resume during short <= 8ms SpinSleeper window must NOT emit frame early
        let spin_records = vec![
            ReplayRecord {
                offset_ns: 0,
                data: vec![0x11],
                source: None,
            },
            ReplayRecord {
                offset_ns: 7_000_000, // 7ms -> enters <= 8ms SpinSleeper window directly
                data: vec![0x22],
                source: None,
            },
        ];
        let spin_parts = open_replay_from_records(spin_records, &ReplayConfig::default()).unwrap();
        let spin_ctrl = spin_parts.replay_control.unwrap();
        let mut spin_reader = spin_parts.reader;
        spin_ctrl.play();
        assert_eq!(spin_reader.read_chunk(&mut b), Ok(1));
        assert_eq!(b[0], 0x11);

        let spin_ctrl_bg = Arc::clone(&spin_ctrl);
        let pause_dur = Duration::from_millis(40);
        let pause_started = Instant::now();
        let pauser = thread::spawn(move || {
            thread::sleep(Duration::from_millis(1));
            spin_ctrl_bg.pause();
            thread::sleep(pause_dur);
            spin_ctrl_bg.play();
        });
        let n_spin = loop {
            let n = spin_reader.read_chunk(&mut b).unwrap();
            if n > 0 {
                break n;
            }
        };
        let spin_total = pause_started.elapsed();
        pauser.join().unwrap();
        assert_eq!(n_spin, 1);
        assert_eq!(b[0], 0x22);
        assert!(
            spin_total >= Duration::from_millis(38),
            "pause/resume during SpinSleeper window must honor pause duration (~47ms) without early emit, got {spin_total:?}"
        );
    }

    #[test]
    fn test_bcrec_source_provenance_roundtrip_and_legacy_compat() {
        let cfg = ReplayConfig::default();

        // 1. Tagged simulator .bcrec restores DataSource::Simulator
        let sim_path = unique_temp_path("provenance_sim", "bcrec");
        std::fs::write(
            &sim_path,
            concat!(
                "{\"ts_ns\":1000,\"dir\":\"Tx\",\"src\":\"simulator\",\"hex\":\"0102\"}\n",
                "{\"ts_ns\":2000,\"dir\":\"Rx\",\"src\":\"simulator\",\"hex\":\"AA5501\"}\n",
                "{\"ts_ns\":3000,\"dir\":\"Rx\",\"src\":\"simulator\",\"hex\":\"AA5502\"}\n",
            ),
        )
        .unwrap();
        let sim_records = load_replay_records(&sim_path, &cfg).expect("load simulator .bcrec");
        assert_eq!(sim_records.len(), 2);
        assert_eq!(sim_records[0].source, Some(DataSource::Simulator));
        assert_eq!(sim_records[1].source, Some(DataSource::Simulator));
        assert_eq!(
            summarize_replay_source(&sim_records),
            Some(DataSource::Simulator)
        );
        remove_if_exists(&sim_path);

        // 2. Tagged serial .bcrec restores DataSource::Serial
        let serial_path = unique_temp_path("provenance_serial", "bcrec");
        std::fs::write(
            &serial_path,
            concat!(
                "{\"ts_ns\":1000,\"dir\":\"Rx\",\"src\":\"serial\",\"hex\":\"1122\"}\n",
                "{\"ts_ns\":2000,\"dir\":\"Rx\",\"src\":\"serial\",\"hex\":\"3344\"}\n",
            ),
        )
        .unwrap();
        let serial_records = load_replay_records(&serial_path, &cfg).expect("load serial .bcrec");
        assert_eq!(serial_records.len(), 2);
        assert_eq!(serial_records[0].source, Some(DataSource::Serial));
        assert_eq!(serial_records[1].source, Some(DataSource::Serial));
        assert_eq!(
            summarize_replay_source(&serial_records),
            Some(DataSource::Serial)
        );
        remove_if_exists(&serial_path);

        // 3. Legacy .bcrec without "src" parses losslessly with source == None
        let legacy_path = unique_temp_path("provenance_legacy", "bcrec");
        std::fs::write(
            &legacy_path,
            concat!(
                "{\"ts_ns\":1000,\"dir\":\"Rx\",\"hex\":\"DEAD\"}\n",
                "{\"ts_ns\":2000,\"dir\":\"Rx\",\"hex\":\"BEEF\"}\n",
            ),
        )
        .unwrap();
        let legacy_records = load_replay_records(&legacy_path, &cfg).expect("load legacy .bcrec");
        assert_eq!(legacy_records.len(), 2);
        assert_eq!(legacy_records[0].source, None);
        assert_eq!(legacy_records[1].source, None);
        assert_eq!(summarize_replay_source(&legacy_records), None);
        remove_if_exists(&legacy_path);

        // 4. Mixed sources summarize to None so real/simulated captures are never mislabeled
        let mixed_path = unique_temp_path("provenance_mixed", "bcrec");
        std::fs::write(
            &mixed_path,
            concat!(
                "{\"ts_ns\":1000,\"dir\":\"Rx\",\"src\":\"serial\",\"hex\":\"AA\"}\n",
                "{\"ts_ns\":2000,\"dir\":\"Rx\",\"src\":\"simulator\",\"hex\":\"BB\"}\n",
            ),
        )
        .unwrap();
        let mixed_records = load_replay_records(&mixed_path, &cfg).expect("load mixed .bcrec");
        assert_eq!(mixed_records[0].source, Some(DataSource::Serial));
        assert_eq!(mixed_records[1].source, Some(DataSource::Simulator));
        assert_eq!(summarize_replay_source(&mixed_records), None);
        remove_if_exists(&mixed_path);

        // 4b. Concatenated legacy untagged + tagged records must also summarize to None
        let partial_path = unique_temp_path("provenance_partial", "bcrec");
        std::fs::write(
            &partial_path,
            concat!(
                "{\"ts_ns\":1000,\"dir\":\"Rx\",\"hex\":\"AA\"}\n",
                "{\"ts_ns\":2000,\"dir\":\"Rx\",\"src\":\"simulator\",\"hex\":\"BB\"}\n",
            ),
        )
        .unwrap();
        let partial_records =
            load_replay_records(&partial_path, &cfg).expect("load partial .bcrec");
        assert_eq!(partial_records[0].source, None);
        assert_eq!(partial_records[1].source, Some(DataSource::Simulator));
        assert_eq!(summarize_replay_source(&partial_records), None);
        assert_eq!(summarize_replay_source(&[]), None);
        remove_if_exists(&partial_path);

        // 5. .log and .bin always produce source == None
        let bin_path = unique_temp_path("provenance_bin", "bin");
        std::fs::write(&bin_path, [0x01u8, 0x02, 0x03, 0x04]).unwrap();
        let bin_records = load_replay_records(&bin_path, &cfg).expect("load .bin");
        assert_eq!(bin_records[0].source, None);
        assert_eq!(summarize_replay_source(&bin_records), None);
        remove_if_exists(&bin_path);
    }
}
