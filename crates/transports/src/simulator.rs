//! Built-in in-memory virtual simulator transport (`VirtualSimTransport`).
//!
//! Provides deterministic discrete-chunk RX injection (including mid-frame splits),
//! bounded-backpressure periodic streaming, optional TX-to-RX loopback, and lock-free
//! cross-thread cancellation for testing and live protocol simulation without physical hardware.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use baudcraft_core::{TransportCanceller, TransportError, TransportReader, TransportWriter};

use crate::GenericTransportParts;

/// Minimum supported periodic simulator stream interval (`5 ms`).
pub const MIN_SIM_STREAM_INTERVAL: Duration = Duration::from_millis(5);
/// Maximum supported periodic simulator stream interval (`60 s`).
pub const MAX_SIM_STREAM_INTERVAL: Duration = Duration::from_secs(60);
/// Maximum queued simulated RX bytes before backpressure rejects new chunks (`4 MiB`).
pub const MAX_SIM_RX_QUEUE_BYTES: usize = 4 * 1024 * 1024;
/// Maximum retained TX capture buffer bytes (`64 KiB`).
pub const MAX_SIM_TX_CAPTURE_BYTES: usize = 64 * 1024;

const SIM_READ_IDLE_TIMEOUT: Duration = Duration::from_millis(15);

struct SimRxQueue {
    chunks: VecDeque<Vec<u8>>,
    queued_bytes: usize,
}

impl SimRxQueue {
    fn new() -> Self {
        Self {
            chunks: VecDeque::new(),
            queued_bytes: 0,
        }
    }
}

/// Shared data-plane state referenced by reader, writer, canceller, stream thread, and handles.
///
/// Kept strictly separate from [`StreamWorkerGuard`] so the background stream thread never holds
/// a reference to its own [`JoinHandle`], eliminating any possibility of `Arc` reference cycles.
struct SimShared {
    rx: Mutex<SimRxQueue>,
    rx_cv: Condvar,
    tx_capture: Mutex<Vec<u8>>,
    tx_loopback: AtomicBool,
    closed: AtomicBool,
    stream_stop: Mutex<bool>,
    stream_cv: Condvar,
    stream_active: AtomicBool,
    stream_frame_count: AtomicU64,
    dropped_stream_frames: AtomicU64,
}

impl SimShared {
    fn new() -> Self {
        Self {
            rx: Mutex::new(SimRxQueue::new()),
            rx_cv: Condvar::new(),
            tx_capture: Mutex::new(Vec::new()),
            tx_loopback: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            stream_stop: Mutex::new(false),
            stream_cv: Condvar::new(),
            stream_active: AtomicBool::new(false),
            stream_frame_count: AtomicU64::new(0),
            dropped_stream_frames: AtomicU64::new(0),
        }
    }

    #[inline]
    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    fn closed_error() -> TransportError {
        TransportError::Disconnected("simulator transport closed".to_string())
    }

    fn mark_closed(&self) {
        self.closed.store(true, Ordering::Release);
        // Acquire each condvar's mutex briefly before notifying so no thread checking `closed`
        // inside `wait_timeout_while` can suffer a lost wakeup.
        drop(self.rx.lock().unwrap_or_else(PoisonError::into_inner));
        self.rx_cv.notify_all();
        {
            let mut stop = self
                .stream_stop
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            *stop = true;
        }
        self.stream_cv.notify_all();
    }

    fn should_stop_stream(&self) -> bool {
        if self.is_closed() {
            return true;
        }
        *self
            .stream_stop
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn push_single_chunk(
        &self,
        data: &[u8],
        overflow_msg: &'static str,
    ) -> Result<usize, TransportError> {
        if self.is_closed() {
            return Err(Self::closed_error());
        }
        if data.is_empty() {
            return Ok(0);
        }

        {
            let mut rx = self.rx.lock().unwrap_or_else(PoisonError::into_inner);
            if self.is_closed() {
                return Err(Self::closed_error());
            }
            if rx.queued_bytes.saturating_add(data.len()) > MAX_SIM_RX_QUEUE_BYTES {
                return Err(TransportError::Io(overflow_msg.to_string()));
            }
            rx.chunks.push_back(data.to_vec());
            rx.queued_bytes = rx.queued_bytes.saturating_add(data.len());
        }
        self.rx_cv.notify_all();
        Ok(data.len())
    }

    fn push_split_chunks(&self, data: &[u8], split_at: usize) -> Result<usize, TransportError> {
        if self.is_closed() {
            return Err(Self::closed_error());
        }
        if data.is_empty() {
            return Ok(0);
        }
        if data.len() == 1 {
            return self.push_single_chunk(data, "simulator RX queue capacity exceeded");
        }

        let split = split_at.clamp(1, data.len() - 1);
        {
            let mut rx = self.rx.lock().unwrap_or_else(PoisonError::into_inner);
            if self.is_closed() {
                return Err(Self::closed_error());
            }
            if rx.queued_bytes.saturating_add(data.len()) > MAX_SIM_RX_QUEUE_BYTES {
                return Err(TransportError::Io(
                    "simulator RX queue capacity exceeded".to_string(),
                ));
            }
            rx.chunks.push_back(data[..split].to_vec());
            rx.chunks.push_back(data[split..].to_vec());
            rx.queued_bytes = rx.queued_bytes.saturating_add(data.len());
        }
        self.rx_cv.notify_all();
        Ok(data.len())
    }

    fn push_chunks_iter<I>(
        &self,
        total_bytes: usize,
        chunks: I,
        count_stream_frame: bool,
    ) -> Result<usize, TransportError>
    where
        I: IntoIterator<Item = Vec<u8>>,
    {
        if self.is_closed() {
            return Err(Self::closed_error());
        }
        if total_bytes == 0 {
            return Ok(0);
        }

        {
            let mut rx = self.rx.lock().unwrap_or_else(PoisonError::into_inner);
            if self.is_closed() {
                return Err(Self::closed_error());
            }
            if rx.queued_bytes.saturating_add(total_bytes) > MAX_SIM_RX_QUEUE_BYTES {
                return Err(TransportError::Io(
                    "simulator RX queue capacity exceeded".to_string(),
                ));
            }
            for chunk in chunks {
                if !chunk.is_empty() {
                    rx.chunks.push_back(chunk);
                }
            }
            rx.queued_bytes = rx.queued_bytes.saturating_add(total_bytes);
            // Count the stream frame inside the RX critical section so any reader that observes
            // these bytes is guaranteed to also observe the incremented counter.
            if count_stream_frame {
                self.stream_frame_count.fetch_add(1, Ordering::Release);
            }
        }
        self.rx_cv.notify_all();
        Ok(total_bytes)
    }

    fn push_chunks_slice(&self, chunks: &[Vec<u8>]) -> Result<usize, TransportError> {
        let total_bytes = chunks
            .iter()
            .map(Vec::len)
            .fold(0usize, usize::saturating_add);
        self.push_chunks_iter(total_bytes, chunks.iter().cloned(), false)
    }

    fn push_stream_chunks(&self, chunks: Vec<Vec<u8>>) -> Result<usize, TransportError> {
        let total_bytes = chunks
            .iter()
            .map(Vec::len)
            .fold(0usize, usize::saturating_add);
        self.push_chunks_iter(total_bytes, chunks, true)
    }
}

/// RAII guard inside the stream worker thread guaranteeing `stream_active` always resets to
/// `false` on normal exit or panic unwind.
struct StreamActiveGuard {
    shared: Arc<SimShared>,
}

impl Drop for StreamActiveGuard {
    fn drop(&mut self) {
        self.shared.stream_active.store(false, Ordering::Release);
    }
}

/// Owns the optional background stream thread handle and ensures deterministic stop + join when
/// the last [`SimHandle`] is dropped.
struct StreamWorkerGuard {
    shared: Arc<SimShared>,
    /// Serializes `start_chunk_stream` and `stop_stream` so concurrent handle clones cannot spawn
    /// overlapping stream threads. Never acquired by the stream thread, reader, writer, or canceller.
    lifecycle: Mutex<()>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl StreamWorkerGuard {
    fn new(shared: Arc<SimShared>) -> Self {
        Self {
            shared,
            lifecycle: Mutex::new(()),
            worker: Mutex::new(None),
        }
    }

    fn stop_stream_locked(&self) {
        {
            let mut stop = self
                .shared
                .stream_stop
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            *stop = true;
        }
        self.shared.stream_cv.notify_all();

        // Release `worker` mutex BEFORE calling `.join()` to prevent deadlocks.
        let maybe_handle = {
            let mut worker = self.worker.lock().unwrap_or_else(PoisonError::into_inner);
            worker.take()
        };

        if let Some(handle) = maybe_handle
            && handle.join().is_err()
        {
            self.shared.stream_active.store(false, Ordering::Release);
        }
    }

    fn stop_stream(&self) {
        let _lifecycle = self
            .lifecycle
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.stop_stream_locked();
    }

    fn start_chunk_stream(
        &self,
        interval: Duration,
        mut generator: Box<dyn FnMut(u64) -> Vec<Vec<u8>> + Send>,
    ) -> Result<(), TransportError> {
        if self.shared.is_closed() {
            return Err(SimShared::closed_error());
        }
        if !(MIN_SIM_STREAM_INTERVAL..=MAX_SIM_STREAM_INTERVAL).contains(&interval) {
            return Err(TransportError::Io(format!(
                "simulator stream interval {interval:?} out of supported range ({MIN_SIM_STREAM_INTERVAL:?}..={MAX_SIM_STREAM_INTERVAL:?})"
            )));
        }

        let _lifecycle = self
            .lifecycle
            .lock()
            .unwrap_or_else(PoisonError::into_inner);

        // Idempotent restart: stop and join any prior stream thread first.
        self.stop_stream_locked();

        {
            let mut stop = self
                .shared
                .stream_stop
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if self.shared.is_closed() {
                return Err(SimShared::closed_error());
            }
            *stop = false;
        }
        self.shared.stream_active.store(true, Ordering::Release);

        let shared_for_thread = Arc::clone(&self.shared);
        let spawn_result = thread::Builder::new()
            .name("baudcraft-sim-stream".to_string())
            .spawn(move || {
                let _active_guard = StreamActiveGuard {
                    shared: Arc::clone(&shared_for_thread),
                };
                let mut tick: u64 = 0;
                let mut next_deadline = Instant::now();

                loop {
                    if shared_for_thread.should_stop_stream() {
                        break;
                    }

                    let chunks = generator(tick);
                    tick = tick.wrapping_add(1);

                    if !chunks.is_empty() {
                        match shared_for_thread.push_stream_chunks(chunks) {
                            Ok(_) => {}
                            Err(TransportError::Disconnected(_)) => break,
                            Err(_) => {
                                shared_for_thread
                                    .dropped_stream_frames
                                    .fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }

                    let now = Instant::now();
                    next_deadline = match next_deadline.checked_add(interval) {
                        Some(candidate) if now.saturating_duration_since(candidate) <= interval => {
                            candidate
                        }
                        _ => match now.checked_add(interval) {
                            Some(resynced) => resynced,
                            None => break,
                        },
                    };

                    let mut stop_guard = shared_for_thread
                        .stream_stop
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    loop {
                        if *stop_guard || shared_for_thread.is_closed() {
                            return;
                        }
                        let current = Instant::now();
                        if current >= next_deadline {
                            break;
                        }
                        let remaining = next_deadline.saturating_duration_since(current);
                        let (guard, wait_res) = shared_for_thread
                            .stream_cv
                            .wait_timeout_while(stop_guard, remaining, |stopped| {
                                !*stopped && !shared_for_thread.is_closed()
                            })
                            .unwrap_or_else(PoisonError::into_inner);
                        stop_guard = guard;
                        if wait_res.timed_out() && Instant::now() >= next_deadline {
                            break;
                        }
                    }
                }
            });

        match spawn_result {
            Ok(handle) => {
                let mut worker = self.worker.lock().unwrap_or_else(PoisonError::into_inner);
                *worker = Some(handle);
                Ok(())
            }
            Err(err) => {
                self.shared.stream_active.store(false, Ordering::Release);
                Err(TransportError::Io(format!(
                    "failed to spawn simulator stream thread: {err}"
                )))
            }
        }
    }
}

impl Drop for StreamWorkerGuard {
    fn drop(&mut self) {
        self.stop_stream();
    }
}

struct SimCanceller {
    shared: Arc<SimShared>,
}

impl TransportCanceller for SimCanceller {
    fn cancel(&self) {
        self.shared.mark_closed();
    }
}

struct SimReader {
    shared: Arc<SimShared>,
    canceller: Arc<SimCanceller>,
}

impl TransportReader for SimReader {
    fn read_chunk(&mut self, buf: &mut [u8]) -> Result<usize, TransportError> {
        if self.shared.is_closed() {
            return Err(SimShared::closed_error());
        }
        if buf.is_empty() {
            return Ok(0);
        }

        let mut rx = self
            .shared
            .rx
            .lock()
            .unwrap_or_else(PoisonError::into_inner);

        if rx.chunks.is_empty() {
            if self.shared.is_closed() {
                return Err(SimShared::closed_error());
            }
            let (guard, _wait_res) = self
                .shared
                .rx_cv
                .wait_timeout_while(rx, SIM_READ_IDLE_TIMEOUT, |queue| {
                    queue.chunks.is_empty() && !self.shared.is_closed()
                })
                .unwrap_or_else(PoisonError::into_inner);
            rx = guard;
        }

        if self.shared.is_closed() {
            return Err(SimShared::closed_error());
        }

        let Some(front_len) = rx.chunks.front().map(Vec::len) else {
            return Ok(0);
        };

        // Deliver at most ONE discrete chunk per `read_chunk` call so split-frame injections
        // reach `ProtocolCodec::decode` across exact chunk boundaries deterministically.
        if front_len <= buf.len() {
            if let Some(chunk) = rx.chunks.pop_front() {
                let n = chunk.len();
                buf[..n].copy_from_slice(&chunk);
                rx.queued_bytes = rx.queued_bytes.saturating_sub(n);
                return Ok(n);
            }
            Ok(0)
        } else {
            let take = buf.len();
            if let Some(front) = rx.chunks.front_mut() {
                buf.copy_from_slice(&front[..take]);
                front.drain(..take);
                rx.queued_bytes = rx.queued_bytes.saturating_sub(take);
                return Ok(take);
            }
            Ok(0)
        }
    }

    fn cancel(&self) {
        self.canceller.cancel();
    }

    fn canceller(&self) -> Arc<dyn TransportCanceller> {
        Arc::clone(&self.canceller) as Arc<dyn TransportCanceller>
    }
}

struct SimWriter {
    shared: Arc<SimShared>,
}

impl TransportWriter for SimWriter {
    fn write_all(&mut self, data: &[u8]) -> Result<(), TransportError> {
        if self.shared.is_closed() {
            return Err(SimShared::closed_error());
        }
        if data.is_empty() {
            return Ok(());
        }

        {
            let mut capture = self
                .shared
                .tx_capture
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if data.len() >= MAX_SIM_TX_CAPTURE_BYTES {
                capture.clear();
                capture.extend_from_slice(&data[data.len() - MAX_SIM_TX_CAPTURE_BYTES..]);
            } else {
                let overflow = capture
                    .len()
                    .saturating_add(data.len())
                    .saturating_sub(MAX_SIM_TX_CAPTURE_BYTES);
                if overflow > 0 {
                    capture.drain(..overflow);
                }
                capture.extend_from_slice(data);
            }
        }

        if self.shared.tx_loopback.load(Ordering::Acquire) {
            self.shared
                .push_single_chunk(data, "simulator RX queue full during TX loopback")?;
        }

        Ok(())
    }
}

/// Thread-safe control handle for a virtual simulator transport session.
///
/// Cloning shares the same underlying simulator queues and stream lifecycle. When the final
/// [`SimHandle`] clone is dropped, any active periodic stream thread is stopped and joined cleanly.
#[derive(Clone)]
pub struct SimHandle {
    shared: Arc<SimShared>,
    stream_worker: Arc<StreamWorkerGuard>,
}

impl SimHandle {
    /// Enqueues `data` as a single discrete RX chunk and wakes any waiting reader immediately.
    pub fn inject_bytes(&self, data: &[u8]) -> Result<usize, TransportError> {
        self.shared
            .push_single_chunk(data, "simulator RX queue capacity exceeded")
    }

    /// Atomically enqueues `data` split into two discrete RX chunks at `split_at` (clamped to
    /// `1..=data.len()-1` for multi-byte payloads) to test streaming mid-frame reassembly.
    pub fn inject_split(&self, data: &[u8], split_at: usize) -> Result<usize, TransportError> {
        self.shared.push_split_chunks(data, split_at)
    }

    /// Atomically enqueues all non-empty chunks in `chunks` under a single lock acquisition.
    pub fn inject_chunks(&self, chunks: &[Vec<u8>]) -> Result<usize, TransportError> {
        self.shared.push_chunks_slice(chunks)
    }

    /// Enables or disables automatic TX-to-RX loopback on [`TransportWriter::write_all`].
    pub fn set_tx_loopback(&self, enabled: bool) {
        self.shared.tx_loopback.store(enabled, Ordering::Release);
    }

    /// Returns whether TX-to-RX loopback is currently enabled.
    #[must_use]
    pub fn tx_loopback(&self) -> bool {
        self.shared.tx_loopback.load(Ordering::Acquire)
    }

    /// Drains and returns all captured outbound TX bytes (bounded by [`MAX_SIM_TX_CAPTURE_BYTES`]).
    #[must_use]
    pub fn take_tx(&self) -> Vec<u8> {
        let mut capture = self
            .shared
            .tx_capture
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        std::mem::take(&mut *capture)
    }

    /// Starts (or idempotently restarts) a periodic single-chunk RX stream at `interval`.
    pub fn start_stream(
        &self,
        interval: Duration,
        mut generator: Box<dyn FnMut(u64) -> Vec<u8> + Send>,
    ) -> Result<(), TransportError> {
        self.start_chunk_stream(
            interval,
            Box::new(move |tick| {
                let bytes = generator(tick);
                if bytes.is_empty() {
                    Vec::new()
                } else {
                    vec![bytes]
                }
            }),
        )
    }

    /// Starts (or idempotently restarts) a periodic multi-chunk RX stream at `interval`.
    ///
    /// Tick `0` fires immediately; subsequent ticks follow fixed-cadence scheduling with
    /// burst-flood clamping if the host thread falls behind by more than one interval.
    pub fn start_chunk_stream(
        &self,
        interval: Duration,
        generator: Box<dyn FnMut(u64) -> Vec<Vec<u8>> + Send>,
    ) -> Result<(), TransportError> {
        self.stream_worker.start_chunk_stream(interval, generator)
    }

    /// Stops any active periodic stream immediately and joins its background thread.
    pub fn stop_stream(&self) {
        self.stream_worker.stop_stream();
    }

    /// Returns `true` if a periodic simulator stream is currently running.
    #[must_use]
    pub fn is_streaming(&self) -> bool {
        self.shared.stream_active.load(Ordering::Acquire)
    }

    /// Returns the cumulative number of non-empty stream ticks successfully enqueued.
    #[must_use]
    pub fn stream_frame_count(&self) -> u64 {
        self.shared.stream_frame_count.load(Ordering::Acquire)
    }

    /// Returns the cumulative number of stream ticks dropped due to RX queue backpressure.
    #[must_use]
    pub fn dropped_stream_frames(&self) -> u64 {
        self.shared.dropped_stream_frames.load(Ordering::Relaxed)
    }

    /// Returns `true` once the simulator transport has been shut down or cancelled.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.shared.is_closed()
    }

    /// Closes the simulator transport, wakes any blocked reader, and joins any active stream thread.
    pub fn shutdown(&self) {
        self.shared.mark_closed();
        self.stop_stream();
    }
}

/// Opens a new virtual simulator transport paired with its [`SimHandle`] controller.
#[must_use]
pub fn open_simulator_transport() -> (GenericTransportParts, SimHandle) {
    let shared = Arc::new(SimShared::new());
    let canceller = Arc::new(SimCanceller {
        shared: Arc::clone(&shared),
    });
    let reader = Box::new(SimReader {
        shared: Arc::clone(&shared),
        canceller,
    });
    let writer = Box::new(SimWriter {
        shared: Arc::clone(&shared),
    });
    let stream_worker = Arc::new(StreamWorkerGuard::new(Arc::clone(&shared)));

    (
        GenericTransportParts {
            reader,
            writer,
            serial_control: None,
            replay_control: None,
        },
        SimHandle {
            shared,
            stream_worker,
        },
    )
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use baudcraft_core::{
        DecodedEvent, DecodedFrameRecord, Direction, ProtocolKind, ProtocolTemplate,
        TransportError, WaveformStore, detect_sequence_gap,
    };
    use baudcraft_protocols::{
        FaultInjection, FireWaterCodec, JustFloatCodec, TemplateCodec, TemplateEncodeInput,
        encode_firewater_line, encode_justfloat_frame, encode_template_frame,
    };

    use super::*;
    use crate::SessionEngine;

    fn assert_handle_traits<T: Clone + Send + Sync>() {}

    #[test]
    fn test_simulator_inject_bytes_and_discrete_split_chunks() {
        assert_handle_traits::<SimHandle>();

        let (parts, sim) = open_simulator_transport();
        assert!(parts.serial_control.is_none());
        assert!(parts.replay_control.is_none());
        let mut reader = parts.reader;

        // Idle read returns Ok(0) when queue is empty.
        let mut buf = [0u8; 64];
        assert_eq!(reader.read_chunk(&mut buf), Ok(0));

        // inject_bytes delivers a single chunk cleanly.
        assert_eq!(sim.inject_bytes(b"HELLO"), Ok(5));
        let n = reader.read_chunk(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"HELLO");

        // Empty inject_bytes / inject_split / inject_chunks are no-ops returning Ok(0).
        assert_eq!(sim.inject_bytes(&[]), Ok(0));
        assert_eq!(sim.inject_split(&[], 3), Ok(0));
        assert_eq!(sim.inject_chunks(&[Vec::new()]), Ok(0));

        // inject_split(frame, 5) delivers two discrete chunks on two separate read_chunk calls.
        let frame = b"0123456789ABCDEF";
        assert_eq!(sim.inject_split(frame, 5), Ok(frame.len()));

        let n1 = reader.read_chunk(&mut buf).unwrap();
        assert_eq!(&buf[..n1], b"01234");

        let n2 = reader.read_chunk(&mut buf).unwrap();
        assert_eq!(&buf[..n2], b"56789ABCDEF");

        // Single-byte inject_split delivers 1 byte cleanly.
        assert_eq!(sim.inject_split(b"Z", 0), Ok(1));
        let n_single = reader.read_chunk(&mut buf).unwrap();
        assert_eq!(&buf[..n_single], b"Z");

        // Clamped split_at (0 and >= len) still produces two non-empty chunks.
        assert_eq!(sim.inject_split(b"ABCD", 0), Ok(4));
        assert_eq!(reader.read_chunk(&mut buf), Ok(1));
        assert_eq!(&buf[..1], b"A");
        assert_eq!(reader.read_chunk(&mut buf), Ok(3));
        assert_eq!(&buf[..3], b"BCD");

        assert_eq!(sim.inject_split(b"ABCD", 99), Ok(4));
        assert_eq!(reader.read_chunk(&mut buf), Ok(3));
        assert_eq!(&buf[..3], b"ABC");
        assert_eq!(reader.read_chunk(&mut buf), Ok(1));
        assert_eq!(&buf[..1], b"D");

        // Small-buffer partial reads drain one chunk across multiple calls without losing bytes
        // and still preserve the boundary before the next chunk.
        assert_eq!(
            sim.inject_chunks(&[b"ABCDEFGH".to_vec(), b"XY".to_vec()]),
            Ok(10)
        );
        let mut small = [0u8; 3];
        assert_eq!(reader.read_chunk(&mut small), Ok(3));
        assert_eq!(&small, b"ABC");
        assert_eq!(reader.read_chunk(&mut small), Ok(3));
        assert_eq!(&small, b"DEF");
        assert_eq!(reader.read_chunk(&mut small), Ok(2));
        assert_eq!(&small[..2], b"GH");
        // Next chunk delivered separately even though small buffer had room.
        assert_eq!(reader.read_chunk(&mut small), Ok(2));
        assert_eq!(&small[..2], b"XY");

        // Zero-length buffer returns Ok(0) without discarding queued bytes.
        assert_eq!(sim.inject_bytes(b"KEEP"), Ok(4));
        assert_eq!(reader.read_chunk(&mut []), Ok(0));
        let n_keep = reader.read_chunk(&mut buf).unwrap();
        assert_eq!(&buf[..n_keep], b"KEEP");
    }

    #[test]
    fn test_simulator_tx_loopback_toggle_and_capture() {
        let (parts, sim) = open_simulator_transport();
        let mut reader = parts.reader;
        let mut writer = parts.writer;

        assert!(!sim.tx_loopback());

        // With loopback OFF, TX is captured and RX stays idle.
        writer.write_all(b"AT+PING\r\n").unwrap();
        assert_eq!(sim.take_tx(), b"AT+PING\r\n");
        assert!(sim.take_tx().is_empty());

        let mut buf = [0u8; 64];
        assert_eq!(reader.read_chunk(&mut buf), Ok(0));

        // Enable TX loopback -> writer writes are captured AND immediately delivered to RX.
        sim.set_tx_loopback(true);
        assert!(sim.tx_loopback());

        writer.write_all(b"CMD").unwrap();
        assert_eq!(sim.take_tx(), b"CMD");

        let n = reader.read_chunk(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"CMD");

        // TX capture retains at most MAX_SIM_TX_CAPTURE_BYTES (newest bytes).
        sim.set_tx_loopback(false);
        let big = vec![0xA5u8; MAX_SIM_TX_CAPTURE_BYTES + 128];
        writer.write_all(&big).unwrap();
        writer.write_all(b"TAIL").unwrap();
        let captured = sim.take_tx();
        assert_eq!(captured.len(), MAX_SIM_TX_CAPTURE_BYTES);
        assert_eq!(&captured[captured.len() - 4..], b"TAIL");
    }

    #[test]
    fn test_simulator_stream_start_restart_stop_and_fast_wakeup() {
        let (parts, sim) = open_simulator_transport();
        let mut reader = parts.reader;

        // Start a 5-second interval stream -> tick 0 arrives promptly.
        sim.start_stream(
            Duration::from_secs(5),
            Box::new(|tick| format!("SLOW-{tick}").into_bytes()),
        )
        .unwrap();
        assert!(sim.is_streaming());

        let mut buf = [0u8; 64];
        let deadline = Instant::now() + Duration::from_millis(500);
        let mut got_tick0 = Vec::new();
        while Instant::now() < deadline {
            match reader.read_chunk(&mut buf).unwrap() {
                0 => continue,
                n => {
                    got_tick0.extend_from_slice(&buf[..n]);
                    break;
                }
            }
        }
        assert_eq!(got_tick0, b"SLOW-0");
        assert_eq!(sim.stream_frame_count(), 1);

        // Restart with a 20ms interval -> stops the 5s stream fast and begins producing frames.
        let restart_start = Instant::now();
        sim.start_stream(
            Duration::from_millis(20),
            Box::new(|tick| format!("FAST-{tick}").into_bytes()),
        )
        .unwrap();
        assert!(
            restart_start.elapsed() < Duration::from_millis(100),
            "restarting 5s stream should wake immediately, took {:?}",
            restart_start.elapsed()
        );
        assert!(sim.is_streaming());

        let wait_deadline = Instant::now() + Duration::from_secs(2);
        let mut fast_frames = 0usize;
        while Instant::now() < wait_deadline && fast_frames < 3 {
            let n = reader.read_chunk(&mut buf).unwrap();
            if n > 0 {
                assert!(buf[..n].starts_with(b"FAST-"));
                fast_frames += 1;
            }
        }
        assert!(fast_frames >= 3, "expected at least 3 fast stream frames");
        assert!(sim.stream_frame_count() >= 4);

        // Restart back to 5-second interval and verify stop_stream() completes in < 50ms.
        sim.start_stream(Duration::from_secs(5), Box::new(|_| b"LONG".to_vec()))
            .unwrap();
        std::thread::sleep(Duration::from_millis(5));
        let stop_start = Instant::now();
        sim.stop_stream();
        let stop_elapsed = stop_start.elapsed();
        assert!(
            stop_elapsed < Duration::from_millis(50),
            "stop_stream on 5s interval must wake in < 50ms, took {stop_elapsed:?}"
        );
        assert!(!sim.is_streaming());
    }

    #[test]
    fn test_simulator_canceller_stops_active_stream_and_unblocks_reader() {
        let (parts, sim) = open_simulator_transport();
        let mut reader = parts.reader;
        let canceller = reader.canceller();

        // Start a 5-second interval stream.
        sim.start_stream(
            Duration::from_secs(5),
            Box::new(|tick| {
                if tick == 0 {
                    Vec::new()
                } else {
                    b"LATE".to_vec()
                }
            }),
        )
        .unwrap();
        assert!(sim.is_streaming());

        // Block reader on a background thread looping over Ok(0) idle reads.
        let (entered_tx, entered_rx) = mpsc::channel();
        let reader_thread = std::thread::spawn(move || {
            let mut local_buf = [0u8; 32];
            entered_tx.send(()).unwrap();
            loop {
                match reader.read_chunk(&mut local_buf) {
                    Ok(0) => continue,
                    other => return other,
                }
            }
        });

        entered_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        std::thread::sleep(Duration::from_millis(5));

        // Canceller must unblock reader AND stop the 5s stream in < 50ms.
        let start = Instant::now();
        canceller.cancel();

        let reader_res = reader_thread.join().expect("reader thread must not panic");
        assert!(matches!(reader_res, Err(TransportError::Disconnected(_))));

        while sim.is_streaming() && start.elapsed() < Duration::from_millis(50) {
            std::thread::sleep(Duration::from_millis(1));
        }
        let elapsed = start.elapsed();
        assert!(
            !sim.is_streaming(),
            "active stream must exit promptly on canceller.cancel()"
        );
        assert!(
            elapsed < Duration::from_millis(50),
            "canceller must unblock reader and stop stream in < 50ms, took {elapsed:?}"
        );
        assert!(sim.is_closed());
    }

    #[test]
    fn test_simulator_rx_queue_cap_enforces_backpressure_without_oom() {
        let (parts, sim) = open_simulator_transport();
        let mut writer = parts.writer;

        // Fill RX queue to exact MAX_SIM_RX_QUEUE_BYTES capacity.
        let chunk = vec![0x5Au8; 256 * 1024];
        let count = MAX_SIM_RX_QUEUE_BYTES / chunk.len();
        for _ in 0..count {
            assert_eq!(sim.inject_bytes(&chunk), Ok(chunk.len()));
        }

        // Next injection must fail with TransportError::Io without growing memory.
        assert!(matches!(
            sim.inject_bytes(&[1u8]),
            Err(TransportError::Io(_))
        ));
        assert!(matches!(
            sim.inject_split(&[1u8, 2u8], 1),
            Err(TransportError::Io(_))
        ));

        // TX loopback hitting full RX queue must return Err(TransportError::Io(_)) instead of
        // silently dropping bytes.
        sim.set_tx_loopback(true);
        assert!(matches!(
            writer.write_all(b"OVERFLOW"),
            Err(TransportError::Io(_))
        ));
        sim.set_tx_loopback(false);

        // Active stream hitting full RX queue increments dropped_stream_frames instead of panicking/OOM.
        sim.start_stream(Duration::from_millis(5), Box::new(|_| vec![0xAA; 64]))
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(1);
        while sim.dropped_stream_frames() == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            sim.dropped_stream_frames() >= 1,
            "stream must count dropped frames when RX queue is full"
        );
        sim.stop_stream();
    }

    #[test]
    fn test_simulator_interval_validation_and_closed_errors() {
        let (parts, sim) = open_simulator_transport();
        let mut reader = parts.reader;
        let mut writer = parts.writer;

        // Invalid intervals: zero, < 5ms, > 60s.
        for bad in [
            Duration::ZERO,
            Duration::from_millis(4),
            Duration::from_secs(61),
        ] {
            assert!(
                matches!(
                    sim.start_stream(bad, Box::new(|_| vec![1])),
                    Err(TransportError::Io(_))
                ),
                "interval {bad:?} should be rejected"
            );
        }
        assert!(!sim.is_streaming());

        // Shutdown marks closed and all operations return Err(TransportError::Disconnected(_)).
        sim.shutdown();
        assert!(sim.is_closed());

        assert!(matches!(
            sim.inject_bytes(b"A"),
            Err(TransportError::Disconnected(_))
        ));
        assert!(matches!(
            sim.inject_split(b"AB", 1),
            Err(TransportError::Disconnected(_))
        ));
        assert!(matches!(
            sim.inject_chunks(&[vec![1, 2]]),
            Err(TransportError::Disconnected(_))
        ));
        assert!(matches!(
            sim.start_stream(Duration::from_millis(10), Box::new(|_| vec![1])),
            Err(TransportError::Disconnected(_))
        ));
        let mut buf = [0u8; 16];
        assert!(matches!(
            reader.read_chunk(&mut buf),
            Err(TransportError::Disconnected(_))
        ));
        assert!(matches!(
            writer.write_all(b"TX"),
            Err(TransportError::Disconnected(_))
        ));
    }

    #[test]
    fn test_simulator_handle_drop_stops_and_joins_stream_without_arc_cycle() {
        struct DropSentinel(Arc<AtomicBool>);
        impl Drop for DropSentinel {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }

        let (_parts, sim) = open_simulator_transport();
        let generator_dropped = Arc::new(AtomicBool::new(false));
        let sentinel = DropSentinel(Arc::clone(&generator_dropped));

        sim.start_stream(
            Duration::from_secs(5),
            Box::new(move |_| {
                let _keep = &sentinel;
                b"TICK".to_vec()
            }),
        )
        .unwrap();
        assert!(sim.is_streaming());
        std::thread::sleep(Duration::from_millis(5));

        // Dropping the last SimHandle must stop and join the 5s stream thread immediately,
        // dropping the generator closure (proving zero thread leak and zero Arc cycle).
        let drop_start = Instant::now();
        drop(sim);
        let drop_elapsed = drop_start.elapsed();

        assert!(
            generator_dropped.load(Ordering::Acquire),
            "stream thread and generator closure must be joined and dropped when last SimHandle drops"
        );
        assert!(
            drop_elapsed < Duration::from_millis(50),
            "SimHandle drop must join 5s stream in < 50ms, took {drop_elapsed:?}"
        );
    }

    #[test]
    fn test_simulator_end_to_end_session_engine_with_template_faults_and_split() {
        let tpl = ProtocolTemplate::generic_binary_example();
        let codec = TemplateCodec::new(tpl.clone()).expect("generic binary template must be valid");

        let (parts, sim) = open_simulator_transport();
        let engine = SessionEngine::spawn_with_controls_default(parts);
        engine
            .set_codec(ProtocolKind::CustomTemplate, Some(Box::new(codec)))
            .expect("set_codec CustomTemplate must succeed");

        let encode = |seq: u64, ch1: f64, ch2: f64, fault: FaultInjection| {
            encode_template_frame(
                &tpl,
                &TemplateEncodeInput {
                    field_values: vec![
                        ("节点地址".to_string(), 1.0),
                        ("通道 1".to_string(), ch1),
                        ("通道 2".to_string(), ch2),
                    ],
                    seq: Some(seq),
                    device_ts_ms: Some(seq * 100),
                    fault,
                    ..TemplateEncodeInput::default()
                },
            )
            .expect("encode generic binary frame")
        };

        // 1. Normal frame (seq = 1)
        let f1 = encode(1, 10.50, -3.25, FaultInjection::None);
        // 2. Split frame delivered in 2 discrete chunks (seq = 2)
        let f2 = encode(2, 20.00, 4.75, FaultInjection::None);
        // 3. SkipSequence(2) from seq=2 -> encoded seq = 4 (verifies gap detection!)
        let f3 = encode(2, 30.25, -8.50, FaultInjection::SkipSequence(2));
        // 4. CorruptChecksum (seq = 5 -> checksum_ok == Some(false))
        let f4 = encode(5, 40.00, 1.00, FaultInjection::CorruptChecksum);
        // 5. PrependNoise (seq = 6 -> header resync & checksum_ok == Some(true))
        let f5 = encode(
            6,
            50.50,
            9.25,
            FaultInjection::PrependNoise(vec![0xDE, 0xAD, 0xBE, 0xEF, 0xAA]),
        );

        let expected_rx_bytes = f1.wire_bytes.len()
            + f2.wire_bytes.len()
            + f3.wire_bytes.len()
            + f4.wire_bytes.len()
            + f5.wire_bytes.len();

        sim.inject_bytes(&f1.wire_bytes).unwrap();
        sim.inject_split(&f2.wire_bytes, 5).unwrap();
        sim.inject_bytes(&f3.wire_bytes).unwrap();
        sim.inject_bytes(&f4.wire_bytes).unwrap();
        sim.inject_bytes(&f5.wire_bytes).unwrap();

        let mut frames: Vec<DecodedFrameRecord> = Vec::new();
        let mut rx_total_bytes = 0usize;
        let mut waveform_store = WaveformStore::default();
        let deadline = Instant::now() + Duration::from_secs(3);

        while Instant::now() < deadline && (frames.len() < 5 || rx_total_bytes < expected_rx_bytes)
        {
            while let Some(chunk) = engine.try_recv_rx() {
                if chunk.direction == Direction::Rx {
                    rx_total_bytes += chunk.data.len();
                }
            }
            while let Some(event) = engine.try_recv_waveform() {
                if let DecodedEvent::StructuredFrame(rec) = event {
                    if rec.checksum_ok != Some(false) && !rec.plot_values.is_empty() {
                        waveform_store.push_sample_with_meta(
                            rec.effective_timestamp_ns(),
                            &rec.plot_values,
                            rec.time_source,
                            rec.seq,
                            rec.seq_modulus,
                            Some(rec.frame_id),
                        );
                    }
                    frames.push(*rec);
                }
            }
            if frames.len() < 5 || rx_total_bytes < expected_rx_bytes {
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        assert_eq!(rx_total_bytes, expected_rx_bytes);
        assert_eq!(frames.len(), 5, "expected all 5 decoded frames");

        // Frame 1: normal seq=1
        assert_eq!(frames[0].seq, Some(1));
        assert_eq!(frames[0].checksum_ok, Some(true));
        assert!((frames[0].plot_values[0] - 10.50).abs() < 1e-6);

        // Frame 2: reassembled mid-frame split seq=2
        assert_eq!(frames[1].seq, Some(2));
        assert_eq!(frames[1].checksum_ok, Some(true));
        assert!((frames[1].plot_values[0] - 20.00).abs() < 1e-6);

        // Frame 3: SkipSequence(2) -> seq=4 -> gap detected between seq=2 and seq=4!
        assert_eq!(frames[2].seq, Some(4));
        assert_eq!(frames[2].checksum_ok, Some(true));
        assert_eq!(detect_sequence_gap(2, 4, tpl.seq_modulus), 1);

        // Frame 4: CorruptChecksum -> checksum_ok == Some(false)
        assert_eq!(frames[3].seq, Some(5));
        assert_eq!(frames[3].checksum_ok, Some(false));

        // Frame 5: PrependNoise -> resynced cleanly, checksum_ok == Some(true)
        assert_eq!(frames[4].seq, Some(6));
        assert_eq!(frames[4].checksum_ok, Some(true));
        assert!((frames[4].plot_values[0] - 50.50).abs() < 1e-6);

        // WaveformStore recorded all 4 valid frames plus gap sentinels (2->4 and 4->6).
        assert_eq!(waveform_store.channel_count(), 2);
        assert!(waveform_store.len() >= 4);
        assert!(
            waveform_store
                .gaps()
                .iter()
                .any(|g| g.prev_seq == 2 && g.next_seq == 4 && g.missing_count == 1),
            "WaveformStore must record the seq 2 -> 4 gap"
        );

        engine.shutdown_and_flush();
        assert!(sim.is_closed());
    }

    #[test]
    fn test_simulator_end_to_end_firewater_and_justfloat_codecs() {
        let (parts, sim) = open_simulator_transport();
        let engine = SessionEngine::spawn_with_controls_default(parts);

        // FireWater streaming
        engine
            .set_codec(
                ProtocolKind::FireWater,
                Some(Box::new(FireWaterCodec::default())),
            )
            .unwrap();
        let fw_line = encode_firewater_line(&[1.25, -2.5], Some("sim")).expect("encode firewater");
        sim.inject_split(&fw_line, 4).unwrap();

        let fw_event = engine
            .wait_for_waveform_timeout(Duration::from_secs(2))
            .expect("expected FireWater WaveformBatch");
        assert!(matches!(
            fw_event,
            DecodedEvent::WaveformBatch { channels, .. } if channels == vec![1.25, -2.5]
        ));

        // Hot-switch to JustFloat
        engine
            .set_codec(
                ProtocolKind::JustFloat,
                Some(Box::new(JustFloatCodec::default())),
            )
            .unwrap();
        let jf_frame = encode_justfloat_frame(&[3.5, 7.25]).expect("encode justfloat");
        sim.inject_split(&jf_frame, 3).unwrap();

        let jf_event = engine
            .wait_for_waveform_timeout(Duration::from_secs(2))
            .expect("expected JustFloat WaveformBatch");
        assert!(matches!(
            jf_event,
            DecodedEvent::WaveformBatch { channels, .. } if channels == vec![3.5, 7.25]
        ));

        engine.shutdown_and_flush();
    }
}
