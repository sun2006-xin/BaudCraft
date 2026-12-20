//! Built-in in-memory virtual simulator transport (`VirtualSimTransport`).
//!
//! Provides deterministic discrete-chunk RX injection (including mid-frame splits),
//! bounded-backpressure periodic streaming, optional TX-to-RX loopback, event-driven
//! TX-to-RX responder rules with bounded delayed dispatch, simulated disconnect faults,
//! and lock-free cross-thread cancellation for testing and live protocol simulation without
//! physical hardware.

use std::cmp::{Ordering as CmpOrdering, Reverse};
use std::collections::{BinaryHeap, VecDeque};
use std::fmt;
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
/// Maximum number of delayed responder replies queued concurrently before excess replies drop.
pub const MAX_PENDING_SIM_REPLIES: usize = 256;
/// Maximum delay applied to a simulated responder reply (`10 s`).
pub const MAX_SIM_REPLY_DELAY: Duration = Duration::from_secs(10);

const SIM_READ_IDLE_TIMEOUT: Duration = Duration::from_millis(15);
const DEFAULT_DISCONNECT_REASON: &str = "simulator transport closed";

/// Matching predicate evaluated against outbound host TX payloads in [`SimResponderRule`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SimMatchPattern {
    /// Matches UTF-8 TX payloads containing the non-empty substring.
    TextContains(String),
    /// Matches UTF-8 TX payloads equal to the non-empty expected text after stripping trailing
    /// `\r` / `\n` line endings from both sides.
    TextExact(String),
    /// Matches raw TX payloads beginning with the non-empty byte prefix.
    HexPrefix(Vec<u8>),
}

impl SimMatchPattern {
    /// Returns `true` when outbound TX slice `tx` matches this rule pattern.
    ///
    /// Empty patterns always return `false` to prevent accidental match-all responder storms.
    #[must_use]
    pub fn matches(&self, tx: &[u8]) -> bool {
        match self {
            Self::TextContains(needle) => {
                if needle.is_empty() {
                    return false;
                }
                std::str::from_utf8(tx).is_ok_and(|s| s.contains(needle.as_str()))
            }
            Self::TextExact(expected) => {
                if expected.is_empty() {
                    return false;
                }
                let expected_trimmed = expected.trim_end_matches(['\r', '\n']);
                std::str::from_utf8(tx)
                    .is_ok_and(|s| s.trim_end_matches(['\r', '\n']) == expected_trimmed)
            }
            Self::HexPrefix(prefix) => {
                if prefix.is_empty() {
                    return false;
                }
                tx.starts_with(prefix.as_slice())
            }
        }
    }
}

/// Callback type used by [`SimReplyPayload::Dynamic`] to synthesize reply bytes from outbound TX.
pub type SimDynamicReplyFn = Arc<dyn Fn(&[u8]) -> Vec<u8> + Send + Sync>;

/// Reply payload emitted into simulated RX when a [`SimResponderRule`] matches outbound TX.
#[derive(Clone)]
pub enum SimReplyPayload {
    /// Fixed byte sequence emitted verbatim.
    StaticBytes(Vec<u8>),
    /// Callback invoked with the matched outbound TX slice to synthesize dynamic reply bytes.
    Dynamic(SimDynamicReplyFn),
}

impl fmt::Debug for SimReplyPayload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StaticBytes(bytes) => f.debug_tuple("StaticBytes").field(bytes).finish(),
            Self::Dynamic(_) => f.write_str("Dynamic(<callback>)"),
        }
    }
}

/// Event-driven TX-to-RX responder rule evaluated on host [`TransportWriter::write_all`] writes.
#[derive(Debug, Clone)]
pub struct SimResponderRule {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub pattern: SimMatchPattern,
    pub delay: Duration,
    pub reply: SimReplyPayload,
}

struct PendingReply {
    due_at: Instant,
    seq: u64,
    payload: Vec<u8>,
}

impl PartialEq for PendingReply {
    fn eq(&self, other: &Self) -> bool {
        self.due_at == other.due_at && self.seq == other.seq
    }
}

impl Eq for PendingReply {}

impl Ord for PendingReply {
    fn cmp(&self, other: &Self) -> CmpOrdering {
        self.due_at
            .cmp(&other.due_at)
            .then_with(|| self.seq.cmp(&other.seq))
    }
}

impl PartialOrd for PendingReply {
    fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
        Some(self.cmp(other))
    }
}

struct ResponderQueueState {
    pending: BinaryHeap<Reverse<PendingReply>>,
    next_seq: u64,
    stop: bool,
}

impl ResponderQueueState {
    fn new() -> Self {
        Self {
            pending: BinaryHeap::new(),
            next_seq: 0,
            stop: true,
        }
    }
}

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

/// Shared data-plane state referenced by reader, writer, canceller, background workers, and handles.
///
/// Kept strictly separate from [`StreamWorkerGuard`] so background worker threads never hold
/// references to their own [`JoinHandle`]s, eliminating any possibility of `Arc` reference cycles.
/// No two mutexes in `SimShared` are ever acquired simultaneously.
struct SimShared {
    rx: Mutex<SimRxQueue>,
    rx_cv: Condvar,
    tx_capture: Mutex<Vec<u8>>,
    tx_loopback: AtomicBool,
    closed: AtomicBool,
    disconnect_reason: Mutex<Option<String>>,
    stream_stop: Mutex<bool>,
    stream_cv: Condvar,
    stream_active: AtomicBool,
    stream_frame_count: AtomicU64,
    dropped_stream_frames: AtomicU64,
    responder_rules: Mutex<Vec<SimResponderRule>>,
    responder_queue: Mutex<ResponderQueueState>,
    responder_cv: Condvar,
    responder_active: AtomicBool,
    responder_hits: AtomicU64,
    responder_dropped: AtomicU64,
}

impl SimShared {
    fn new() -> Self {
        Self {
            rx: Mutex::new(SimRxQueue::new()),
            rx_cv: Condvar::new(),
            tx_capture: Mutex::new(Vec::new()),
            tx_loopback: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            disconnect_reason: Mutex::new(None),
            stream_stop: Mutex::new(false),
            stream_cv: Condvar::new(),
            stream_active: AtomicBool::new(false),
            stream_frame_count: AtomicU64::new(0),
            dropped_stream_frames: AtomicU64::new(0),
            responder_rules: Mutex::new(Vec::new()),
            responder_queue: Mutex::new(ResponderQueueState::new()),
            responder_cv: Condvar::new(),
            responder_active: AtomicBool::new(false),
            responder_hits: AtomicU64::new(0),
            responder_dropped: AtomicU64::new(0),
        }
    }

    #[inline]
    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    fn closed_error(&self) -> TransportError {
        let reason = self
            .disconnect_reason
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .unwrap_or_else(|| DEFAULT_DISCONNECT_REASON.to_string());
        TransportError::Disconnected(reason)
    }

    fn mark_closed_with_reason(&self, reason: Option<String>) {
        if let Some(custom) = reason {
            let trimmed = custom.trim();
            if !trimmed.is_empty() {
                let mut slot = self
                    .disconnect_reason
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if slot.is_none() {
                    *slot = Some(trimmed.to_string());
                }
            }
        }
        self.closed.store(true, Ordering::Release);
        // Acquire each condvar's mutex briefly before notifying so no thread checking `closed`
        // inside `wait_while` / `wait_timeout_while` can suffer a lost wakeup.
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
        {
            let mut responder = self
                .responder_queue
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            responder.stop = true;
            responder.pending.clear();
        }
        self.responder_cv.notify_all();
    }

    fn mark_closed(&self) {
        self.mark_closed_with_reason(None);
    }

    #[cfg(test)]
    fn pending_responder_count(&self) -> usize {
        self.responder_queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pending
            .len()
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
            return Err(self.closed_error());
        }
        if data.is_empty() {
            return Ok(0);
        }

        let closed_during_lock = {
            let mut rx = self.rx.lock().unwrap_or_else(PoisonError::into_inner);
            if self.is_closed() {
                true
            } else {
                if rx.queued_bytes.saturating_add(data.len()) > MAX_SIM_RX_QUEUE_BYTES {
                    return Err(TransportError::Io(overflow_msg.to_string()));
                }
                rx.chunks.push_back(data.to_vec());
                rx.queued_bytes = rx.queued_bytes.saturating_add(data.len());
                false
            }
        };
        if closed_during_lock {
            return Err(self.closed_error());
        }
        self.rx_cv.notify_all();
        Ok(data.len())
    }

    fn push_responder_reply(&self, payload: Vec<u8>) -> Result<usize, TransportError> {
        if self.is_closed() {
            return Err(self.closed_error());
        }
        if payload.is_empty() {
            return Ok(0);
        }

        let len = payload.len();
        let closed_during_lock = {
            let mut rx = self.rx.lock().unwrap_or_else(PoisonError::into_inner);
            if self.is_closed() {
                true
            } else {
                if rx.queued_bytes.saturating_add(len) > MAX_SIM_RX_QUEUE_BYTES {
                    return Err(TransportError::Io(
                        "simulator RX queue full during responder reply".to_string(),
                    ));
                }
                rx.chunks.push_back(payload);
                rx.queued_bytes = rx.queued_bytes.saturating_add(len);
                // Count hit inside RX critical section so any reader observing these reply bytes
                // is guaranteed to also observe the incremented hit counter.
                self.responder_hits.fetch_add(1, Ordering::Release);
                false
            }
        };
        if closed_during_lock {
            return Err(self.closed_error());
        }
        self.rx_cv.notify_all();
        Ok(len)
    }

    fn push_split_chunks(&self, data: &[u8], split_at: usize) -> Result<usize, TransportError> {
        if self.is_closed() {
            return Err(self.closed_error());
        }
        if data.is_empty() {
            return Ok(0);
        }
        if data.len() == 1 {
            return self.push_single_chunk(data, "simulator RX queue capacity exceeded");
        }

        let split = split_at.clamp(1, data.len() - 1);
        let closed_during_lock = {
            let mut rx = self.rx.lock().unwrap_or_else(PoisonError::into_inner);
            if self.is_closed() {
                true
            } else {
                if rx.queued_bytes.saturating_add(data.len()) > MAX_SIM_RX_QUEUE_BYTES {
                    return Err(TransportError::Io(
                        "simulator RX queue capacity exceeded".to_string(),
                    ));
                }
                rx.chunks.push_back(data[..split].to_vec());
                rx.chunks.push_back(data[split..].to_vec());
                rx.queued_bytes = rx.queued_bytes.saturating_add(data.len());
                false
            }
        };
        if closed_during_lock {
            return Err(self.closed_error());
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
            return Err(self.closed_error());
        }
        if total_bytes == 0 {
            return Ok(0);
        }

        let closed_during_lock = {
            let mut rx = self.rx.lock().unwrap_or_else(PoisonError::into_inner);
            if self.is_closed() {
                true
            } else {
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
                false
            }
        };
        if closed_during_lock {
            return Err(self.closed_error());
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

/// RAII guard inside the delayed responder thread guaranteeing `responder_active` always resets
/// to `false` on normal exit or panic unwind.
struct ResponderActiveGuard {
    shared: Arc<SimShared>,
}

impl Drop for ResponderActiveGuard {
    fn drop(&mut self) {
        self.shared.responder_active.store(false, Ordering::Release);
    }
}

/// Owns the optional background stream and delayed-responder thread handles and ensures
/// deterministic stop + join when the last [`SimHandle`] is dropped.
struct StreamWorkerGuard {
    shared: Arc<SimShared>,
    /// Serializes stream and responder worker lifecycle transitions so concurrent handle clones
    /// cannot spawn overlapping worker threads. Never acquired by worker threads, reader, writer,
    /// or canceller.
    lifecycle: Mutex<()>,
    worker: Mutex<Option<JoinHandle<()>>>,
    responder_worker: Mutex<Option<JoinHandle<()>>>,
}

impl StreamWorkerGuard {
    fn new(shared: Arc<SimShared>) -> Self {
        Self {
            shared,
            lifecycle: Mutex::new(()),
            worker: Mutex::new(None),
            responder_worker: Mutex::new(None),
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

    fn stop_responder_locked(&self) {
        {
            let mut queue = self
                .shared
                .responder_queue
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            queue.stop = true;
            queue.pending.clear();
        }
        self.shared.responder_cv.notify_all();

        // Release `responder_worker` mutex BEFORE calling `.join()` to prevent deadlocks.
        let maybe_handle = {
            let mut worker = self
                .responder_worker
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            worker.take()
        };

        if let Some(handle) = maybe_handle
            && handle.join().is_err()
        {
            self.shared.responder_active.store(false, Ordering::Release);
        }
    }

    fn ensure_responder_running_locked(&self) -> Result<(), TransportError> {
        // Reap any previously finished worker handle before deciding whether to spawn.
        let finished_handle = {
            let mut worker = self
                .responder_worker
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if worker.as_ref().is_some_and(JoinHandle::is_finished) {
                worker.take()
            } else {
                if worker.is_some() {
                    return Ok(());
                }
                None
            }
        };
        if let Some(handle) = finished_handle
            && handle.join().is_err()
        {
            self.shared.responder_active.store(false, Ordering::Release);
        }

        let closed_now = {
            let mut queue = self
                .shared
                .responder_queue
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if self.shared.is_closed() {
                queue.stop = true;
                queue.pending.clear();
                true
            } else {
                queue.stop = false;
                queue.pending.clear();
                false
            }
        };
        if closed_now {
            return Err(self.shared.closed_error());
        }

        self.shared.responder_active.store(true, Ordering::Release);
        let shared_for_thread = Arc::clone(&self.shared);
        let spawn_result = thread::Builder::new()
            .name("baudcraft-sim-responder".to_string())
            .spawn(move || {
                let _active_guard = ResponderActiveGuard {
                    shared: Arc::clone(&shared_for_thread),
                };

                loop {
                    let due_payloads: Vec<Vec<u8>> = {
                        let mut queue = shared_for_thread
                            .responder_queue
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner);

                        loop {
                            if queue.stop || shared_for_thread.is_closed() {
                                queue.pending.clear();
                                return;
                            }

                            let Some(Reverse(next)) = queue.pending.peek() else {
                                queue = shared_for_thread
                                    .responder_cv
                                    .wait_while(queue, |q| {
                                        q.pending.is_empty()
                                            && !q.stop
                                            && !shared_for_thread.is_closed()
                                    })
                                    .unwrap_or_else(PoisonError::into_inner);
                                continue;
                            };

                            let now = Instant::now();
                            if next.due_at <= now {
                                let mut ready = Vec::new();
                                while let Some(Reverse(top)) = queue.pending.peek() {
                                    if top.due_at <= now {
                                        if let Some(Reverse(item)) = queue.pending.pop() {
                                            ready.push(item.payload);
                                        }
                                    } else {
                                        break;
                                    }
                                }
                                break ready;
                            }

                            let next_due = next.due_at;
                            let wait_for = next_due.saturating_duration_since(now);
                            let (guard, _wait_res) = shared_for_thread
                                .responder_cv
                                .wait_timeout_while(queue, wait_for, |q| {
                                    if q.stop || shared_for_thread.is_closed() {
                                        return false;
                                    }
                                    match q.pending.peek() {
                                        Some(Reverse(head)) => {
                                            head.due_at >= next_due && Instant::now() < next_due
                                        }
                                        None => false,
                                    }
                                })
                                .unwrap_or_else(PoisonError::into_inner);
                            queue = guard;
                        }
                    };

                    for payload in due_payloads {
                        if shared_for_thread.is_closed() {
                            return;
                        }
                        match shared_for_thread.push_responder_reply(payload) {
                            Ok(_) => {}
                            Err(TransportError::Disconnected(_)) => return,
                            Err(_) => {
                                shared_for_thread
                                    .responder_dropped
                                    .fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }
                }
            });

        match spawn_result {
            Ok(handle) => {
                let mut worker = self
                    .responder_worker
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                *worker = Some(handle);
                Ok(())
            }
            Err(err) => {
                self.shared.responder_active.store(false, Ordering::Release);
                {
                    let mut queue = self
                        .shared
                        .responder_queue
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    queue.stop = true;
                    queue.pending.clear();
                }
                Err(TransportError::Io(format!(
                    "failed to spawn simulator responder thread: {err}"
                )))
            }
        }
    }

    fn set_responder_rules(&self, rules: Vec<SimResponderRule>) -> Result<(), TransportError> {
        let _lifecycle = self
            .lifecycle
            .lock()
            .unwrap_or_else(PoisonError::into_inner);

        if self.shared.is_closed() {
            return Err(self.shared.closed_error());
        }

        let needs_delayed_worker = rules
            .iter()
            .any(|rule| rule.enabled && !rule.delay.is_zero());

        if needs_delayed_worker {
            self.ensure_responder_running_locked()?;
            {
                let mut active = self
                    .shared
                    .responder_rules
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                *active = rules;
            }
            {
                let mut queue = self
                    .shared
                    .responder_queue
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                queue.pending.clear();
            }
            self.shared.responder_cv.notify_all();
        } else {
            {
                let mut active = self
                    .shared
                    .responder_rules
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                *active = rules;
            }
            self.stop_responder_locked();
        }

        Ok(())
    }

    fn clear_responder_rules(&self) {
        let _lifecycle = self
            .lifecycle
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        {
            let mut active = self
                .shared
                .responder_rules
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            active.clear();
        }
        self.stop_responder_locked();
    }

    fn stop_stream(&self) {
        let _lifecycle = self
            .lifecycle
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.stop_stream_locked();
    }

    fn stop_all(&self) {
        let _lifecycle = self
            .lifecycle
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        {
            let mut active = self
                .shared
                .responder_rules
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            active.clear();
        }
        self.stop_stream_locked();
        self.stop_responder_locked();
    }

    fn start_chunk_stream(
        &self,
        interval: Duration,
        mut generator: Box<dyn FnMut(u64) -> Vec<Vec<u8>> + Send>,
    ) -> Result<(), TransportError> {
        if self.shared.is_closed() {
            return Err(self.shared.closed_error());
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

        let closed_now = {
            let mut stop = self
                .shared
                .stream_stop
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if self.shared.is_closed() {
                true
            } else {
                *stop = false;
                false
            }
        };
        if closed_now {
            return Err(self.shared.closed_error());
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
        self.stop_all();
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
            return Err(self.shared.closed_error());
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
                drop(rx);
                return Err(self.shared.closed_error());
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
            drop(rx);
            return Err(self.shared.closed_error());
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
            return Err(self.shared.closed_error());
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

        // Only outbound host TX writes evaluate responder rules; RX injections and loopback
        // deliveries never re-enter here, preventing infinite echo storms.
        let matched = {
            let rules = self
                .shared
                .responder_rules
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            rules
                .iter()
                .find(|rule| rule.enabled && rule.pattern.matches(data))
                .map(|rule| (rule.delay.min(MAX_SIM_REPLY_DELAY), rule.reply.clone()))
        };

        if let Some((delay, reply_payload)) = matched {
            let reply_bytes = match reply_payload {
                SimReplyPayload::StaticBytes(bytes) => bytes,
                SimReplyPayload::Dynamic(cb) => cb(data),
            };

            if !reply_bytes.is_empty() && !self.shared.is_closed() {
                if delay.is_zero() {
                    match self.shared.push_responder_reply(reply_bytes) {
                        Ok(_) | Err(TransportError::Disconnected(_)) => {}
                        Err(_) => {
                            self.shared
                                .responder_dropped
                                .fetch_add(1, Ordering::Relaxed);
                        }
                    }
                } else if let Some(due_at) = Instant::now().checked_add(delay) {
                    let should_notify = {
                        let mut queue = self
                            .shared
                            .responder_queue
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner);
                        if queue.stop || self.shared.is_closed() {
                            false
                        } else if queue.pending.len() >= MAX_PENDING_SIM_REPLIES {
                            self.shared
                                .responder_dropped
                                .fetch_add(1, Ordering::Relaxed);
                            false
                        } else {
                            let seq = queue.next_seq;
                            queue.next_seq = queue.next_seq.wrapping_add(1);
                            queue.pending.push(Reverse(PendingReply {
                                due_at,
                                seq,
                                payload: reply_bytes,
                            }));
                            true
                        }
                    };
                    if should_notify {
                        self.shared.responder_cv.notify_all();
                    }
                }
            }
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

    /// Replaces the active TX-to-RX responder rule set, clearing any stale delayed replies.
    ///
    /// Lazily starts the `"baudcraft-sim-responder"` background thread when any enabled rule has a
    /// non-zero delay, and stops/joins it cleanly when no enabled rule requires delayed dispatch.
    pub fn set_responder_rules(&self, rules: Vec<SimResponderRule>) -> Result<(), TransportError> {
        self.stream_worker.set_responder_rules(rules)
    }

    /// Clears all responder rules, discards all pending delayed replies, and joins the responder
    /// worker thread if running.
    pub fn clear_responder_rules(&self) {
        self.stream_worker.clear_responder_rules();
    }

    /// Returns the cumulative number of responder replies delivered into the RX queue.
    #[must_use]
    pub fn responder_hits(&self) -> u64 {
        self.shared.responder_hits.load(Ordering::Acquire)
    }

    /// Returns the cumulative number of responder replies dropped due to pending-queue or RX
    /// capacity backpressure.
    #[must_use]
    pub fn responder_dropped(&self) -> u64 {
        self.shared.responder_dropped.load(Ordering::Relaxed)
    }

    /// Simulates a physical disconnect fault with a custom diagnostic `reason`, immediately waking
    /// blocked readers, discarding pending delayed replies, and joining background worker threads.
    pub fn trigger_disconnect(&self, reason: impl Into<String>) {
        self.shared.mark_closed_with_reason(Some(reason.into()));
        self.stream_worker.stop_all();
    }

    /// Returns `true` once the simulator transport has been shut down or cancelled.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.shared.is_closed()
    }

    /// Closes the simulator transport, wakes any blocked reader, discards pending delayed replies,
    /// and joins any active stream and responder threads.
    pub fn shutdown(&self) {
        self.shared.mark_closed();
        self.stream_worker.stop_all();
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
        DecodedEvent, DecodedFrameRecord, Direction, ProtocolCodec, ProtocolKind, ProtocolTemplate,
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

    #[test]
    fn test_simulator_responder_text_and_hex_rules_reply_with_delay() {
        let (parts, sim) = open_simulator_transport();
        let mut reader = parts.reader;
        let mut writer = parts.writer;

        let tpl = ProtocolTemplate::generic_binary_example();
        let tpl_for_cb = tpl.clone();
        let dynamic_rule = SimResponderRule {
            id: "r-hex".to_string(),
            name: "Hex Modbus Query".to_string(),
            enabled: true,
            pattern: SimMatchPattern::HexPrefix(vec![0x01, 0x03]),
            delay: Duration::ZERO,
            reply: SimReplyPayload::Dynamic(Arc::new(move |tx| {
                let ch1 = f64::from(*tx.get(2).unwrap_or(&0)) + 12.5;
                encode_template_frame(
                    &tpl_for_cb,
                    &TemplateEncodeInput {
                        field_values: vec![
                            ("节点地址".to_string(), 1.0),
                            ("通道 1".to_string(), ch1),
                            ("通道 2".to_string(), -4.25),
                        ],
                        seq: Some(7),
                        device_ts_ms: Some(700),
                        fault: FaultInjection::None,
                        ..TemplateEncodeInput::default()
                    },
                )
                .map(|enc| enc.wire_bytes)
                .unwrap_or_default()
            })),
        };
        assert!(format!("{dynamic_rule:?}").contains("Dynamic(<callback>)"));

        sim.set_responder_rules(vec![
            // Empty patterns must never match anything.
            SimResponderRule {
                id: "r-empty-contains".to_string(),
                name: "Empty Contains".to_string(),
                enabled: true,
                pattern: SimMatchPattern::TextContains(String::new()),
                delay: Duration::ZERO,
                reply: SimReplyPayload::StaticBytes(b"BAD".to_vec()),
            },
            SimResponderRule {
                id: "r-empty-exact".to_string(),
                name: "Empty Exact".to_string(),
                enabled: true,
                pattern: SimMatchPattern::TextExact(String::new()),
                delay: Duration::ZERO,
                reply: SimReplyPayload::StaticBytes(b"BAD".to_vec()),
            },
            SimResponderRule {
                id: "r-empty-hex".to_string(),
                name: "Empty Hex".to_string(),
                enabled: true,
                pattern: SimMatchPattern::HexPrefix(Vec::new()),
                delay: Duration::ZERO,
                reply: SimReplyPayload::StaticBytes(b"BAD".to_vec()),
            },
            // Disabled rule must be ignored even if placed before an enabled match.
            SimResponderRule {
                id: "r-disabled".to_string(),
                name: "Disabled PING".to_string(),
                enabled: false,
                pattern: SimMatchPattern::TextExact("PING".to_string()),
                delay: Duration::ZERO,
                reply: SimReplyPayload::StaticBytes(b"WRONG\r\n".to_vec()),
            },
            SimResponderRule {
                id: "r-ping".to_string(),
                name: "PING Pong".to_string(),
                enabled: true,
                pattern: SimMatchPattern::TextExact("PING".to_string()),
                delay: Duration::from_millis(20),
                reply: SimReplyPayload::StaticBytes(b"PONG\r\n".to_vec()),
            },
            SimResponderRule {
                id: "r-temp".to_string(),
                name: "Temp Query".to_string(),
                enabled: true,
                pattern: SimMatchPattern::TextContains("TEMP".to_string()),
                delay: Duration::ZERO,
                reply: SimReplyPayload::StaticBytes(b"TEMP=24.5\r\n".to_vec()),
            },
            dynamic_rule,
        ])
        .unwrap();

        let mut buf = [0u8; 256];

        // 1. TextExact("PING") with 20ms delay matches "PING\r\n".
        let ping_start = Instant::now();
        writer.write_all(b"PING\r\n").unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut got_pong = Vec::new();
        while Instant::now() < deadline {
            match reader.read_chunk(&mut buf).unwrap() {
                0 => continue,
                n => {
                    got_pong.extend_from_slice(&buf[..n]);
                    break;
                }
            }
        }
        let ping_elapsed = ping_start.elapsed();
        assert_eq!(got_pong, b"PONG\r\n");
        assert!(
            ping_elapsed >= Duration::from_millis(15),
            "expected >= 15ms delay for 20ms rule, got {ping_elapsed:?}"
        );
        assert_eq!(sim.responder_hits(), 1);

        // 2. TextContains("TEMP") with 0ms delay replies immediately.
        writer.write_all(b"READ TEMP?\r\n").unwrap();
        let n_temp = reader.read_chunk(&mut buf).unwrap();
        assert_eq!(&buf[..n_temp], b"TEMP=24.5\r\n");
        assert_eq!(sim.responder_hits(), 2);

        // 3. HexPrefix([0x01, 0x03]) with Dynamic callback emits a valid TemplateCodec frame.
        writer.write_all(&[0x01, 0x03, 0x05, 0x00]).unwrap();
        let n_hex = reader.read_chunk(&mut buf).unwrap();
        assert!(n_hex > 0);
        assert_eq!(sim.responder_hits(), 3);

        let mut codec = TemplateCodec::new(tpl).expect("generic binary template must be valid");
        let mut events = Vec::new();
        codec.decode(&buf[..n_hex], 1_000, &mut events);
        let frame = events
            .into_iter()
            .find_map(|ev| match ev {
                DecodedEvent::StructuredFrame(rec) => Some(*rec),
                _ => None,
            })
            .expect("dynamic hex responder must emit decodable template frame");
        assert_eq!(frame.checksum_ok, Some(true));
        assert_eq!(frame.seq, Some(7));
        assert!((frame.plot_values[0] - 17.5).abs() < 1e-6);
        assert!((frame.plot_values[1] - (-4.25)).abs() < 1e-6);

        // Unmatched TX produces no RX reply.
        writer.write_all(b"NO_MATCH").unwrap();
        assert_eq!(reader.read_chunk(&mut buf), Ok(0));
        assert_eq!(sim.responder_hits(), 3);

        // 4. Min-heap preemption: a 5s delayed reply queued first must NOT block a subsequent
        // 20ms delayed reply from firing on schedule.
        sim.set_responder_rules(vec![
            SimResponderRule {
                id: "r-slow".to_string(),
                name: "Slow 5s".to_string(),
                enabled: true,
                pattern: SimMatchPattern::TextExact("SLOW".to_string()),
                delay: Duration::from_secs(5),
                reply: SimReplyPayload::StaticBytes(b"SLOW_OK".to_vec()),
            },
            SimResponderRule {
                id: "r-fast".to_string(),
                name: "Fast 20ms".to_string(),
                enabled: true,
                pattern: SimMatchPattern::TextExact("FAST".to_string()),
                delay: Duration::from_millis(20),
                reply: SimReplyPayload::StaticBytes(b"FAST_OK".to_vec()),
            },
        ])
        .unwrap();

        writer.write_all(b"SLOW").unwrap();
        std::thread::sleep(Duration::from_millis(5));
        let fast_start = Instant::now();
        writer.write_all(b"FAST").unwrap();
        let fast_deadline = Instant::now() + Duration::from_millis(500);
        let mut got_fast = Vec::new();
        while Instant::now() < fast_deadline {
            match reader.read_chunk(&mut buf).unwrap() {
                0 => continue,
                n => {
                    got_fast.extend_from_slice(&buf[..n]);
                    break;
                }
            }
        }
        assert_eq!(got_fast, b"FAST_OK");
        assert!(
            fast_start.elapsed() < Duration::from_millis(250),
            "20ms reply must preempt earlier 5s reply, took {:?}",
            fast_start.elapsed()
        );
        sim.clear_responder_rules();
    }

    #[test]
    fn test_simulator_responder_never_loops_on_rx_and_enforces_pending_cap() {
        let (parts, sim) = open_simulator_transport();
        let mut reader = parts.reader;
        let mut writer = parts.writer;

        // Enable BOTH tx_loopback AND a self-matching ECHO responder rule.
        sim.set_tx_loopback(true);
        sim.set_responder_rules(vec![SimResponderRule {
            id: "r-echo".to_string(),
            name: "Echo".to_string(),
            enabled: true,
            pattern: SimMatchPattern::TextContains("ECHO".to_string()),
            delay: Duration::ZERO,
            reply: SimReplyPayload::StaticBytes(b"ECHO".to_vec()),
        }])
        .unwrap();

        writer.write_all(b"ECHO").unwrap();

        let mut buf = [0u8; 64];
        // Chunk 1: TX loopback copy.
        let n1 = reader.read_chunk(&mut buf).unwrap();
        assert_eq!(&buf[..n1], b"ECHO");
        // Chunk 2: Single responder reply.
        let n2 = reader.read_chunk(&mut buf).unwrap();
        assert_eq!(&buf[..n2], b"ECHO");
        // Chunk 3: Idle (NO infinite loopback storm!).
        assert_eq!(reader.read_chunk(&mut buf), Ok(0));
        assert_eq!(sim.responder_hits(), 1);

        // Direct RX injection must NEVER trigger responder rules either.
        sim.inject_bytes(b"ECHO").unwrap();
        let n3 = reader.read_chunk(&mut buf).unwrap();
        assert_eq!(&buf[..n3], b"ECHO");
        assert_eq!(reader.read_chunk(&mut buf), Ok(0));
        assert_eq!(sim.responder_hits(), 1);

        // Bursting a 5-second delayed rule past MAX_PENDING_SIM_REPLIES drops excess cleanly.
        sim.set_tx_loopback(false);
        sim.set_responder_rules(vec![SimResponderRule {
            id: "r-burst".to_string(),
            name: "Slow Burst".to_string(),
            enabled: true,
            pattern: SimMatchPattern::TextContains("BURST".to_string()),
            delay: Duration::from_secs(5),
            reply: SimReplyPayload::StaticBytes(b"OK".to_vec()),
        }])
        .unwrap();

        for _ in 0..(MAX_PENDING_SIM_REPLIES + 20) {
            writer.write_all(b"BURST").unwrap();
        }
        assert!(
            sim.responder_dropped() >= 20,
            "expected >= 20 dropped pending replies, got {}",
            sim.responder_dropped()
        );
        assert_eq!(
            sim.shared.pending_responder_count(),
            MAX_PENDING_SIM_REPLIES
        );

        let clear_start = Instant::now();
        sim.clear_responder_rules();
        let clear_elapsed = clear_start.elapsed();
        assert!(
            clear_elapsed < Duration::from_millis(50),
            "clear_responder_rules on 5s pending queue must finish in < 50ms, took {clear_elapsed:?}"
        );
        assert_eq!(sim.shared.pending_responder_count(), 0);
        assert_eq!(reader.read_chunk(&mut buf), Ok(0));
    }

    #[test]
    fn test_simulator_responder_cancels_pending_replies_fast_on_shutdown() {
        // Sub-case A: SimHandle::shutdown() cancels 5s delayed reply in < 50ms.
        {
            let (parts, sim) = open_simulator_transport();
            let mut writer = parts.writer;
            sim.set_responder_rules(vec![SimResponderRule {
                id: "r-wait".to_string(),
                name: "Wait 5s".to_string(),
                enabled: true,
                pattern: SimMatchPattern::TextExact("WAIT".to_string()),
                delay: Duration::from_secs(5),
                reply: SimReplyPayload::StaticBytes(b"LATE".to_vec()),
            }])
            .unwrap();

            writer.write_all(b"WAIT").unwrap();
            assert_eq!(sim.shared.pending_responder_count(), 1);

            let start = Instant::now();
            sim.shutdown();
            let elapsed = start.elapsed();
            assert!(
                elapsed < Duration::from_millis(50),
                "shutdown with 5s pending reply must exit in < 50ms, took {elapsed:?}"
            );
            assert_eq!(sim.shared.pending_responder_count(), 0);
            assert!(!sim.shared.responder_active.load(Ordering::Acquire));
            assert_eq!(sim.responder_hits(), 0);
        }

        // Sub-case B: reader.canceller().cancel() wakes and clears 5s delayed reply in < 50ms.
        {
            let (parts, sim) = open_simulator_transport();
            let reader = parts.reader;
            let mut writer = parts.writer;
            let canceller = reader.canceller();

            sim.set_responder_rules(vec![SimResponderRule {
                id: "r-wait-cancel".to_string(),
                name: "Wait 5s Cancel".to_string(),
                enabled: true,
                pattern: SimMatchPattern::TextExact("WAIT".to_string()),
                delay: Duration::from_secs(5),
                reply: SimReplyPayload::StaticBytes(b"LATE".to_vec()),
            }])
            .unwrap();

            writer.write_all(b"WAIT").unwrap();
            assert_eq!(sim.shared.pending_responder_count(), 1);

            let start = Instant::now();
            canceller.cancel();
            assert_eq!(sim.shared.pending_responder_count(), 0);

            while sim.shared.responder_active.load(Ordering::Acquire)
                && start.elapsed() < Duration::from_millis(50)
            {
                std::thread::sleep(Duration::from_millis(1));
            }
            let elapsed = start.elapsed();
            assert!(
                !sim.shared.responder_active.load(Ordering::Acquire),
                "responder thread must exit promptly on canceller.cancel()"
            );
            assert!(
                elapsed < Duration::from_millis(50),
                "canceller.cancel() must stop responder thread in < 50ms, took {elapsed:?}"
            );
            assert_eq!(sim.responder_hits(), 0);
        }

        // Sub-case C: Dropping last SimHandle joins responder thread and releases Dynamic callback.
        {
            struct DropSentinel(Arc<AtomicBool>);
            impl Drop for DropSentinel {
                fn drop(&mut self) {
                    self.0.store(true, Ordering::Release);
                }
            }

            let (parts, sim) = open_simulator_transport();
            let mut writer = parts.writer;
            let cb_dropped = Arc::new(AtomicBool::new(false));
            let sentinel = DropSentinel(Arc::clone(&cb_dropped));

            sim.set_responder_rules(vec![SimResponderRule {
                id: "r-drop".to_string(),
                name: "Drop Check".to_string(),
                enabled: true,
                pattern: SimMatchPattern::TextExact("HOLD".to_string()),
                delay: Duration::from_secs(5),
                reply: SimReplyPayload::Dynamic(Arc::new(move |_| {
                    let _keep = &sentinel;
                    b"LATE".to_vec()
                })),
            }])
            .unwrap();

            writer.write_all(b"HOLD").unwrap();

            let drop_start = Instant::now();
            drop(sim);
            let drop_elapsed = drop_start.elapsed();
            assert!(
                drop_elapsed < Duration::from_millis(50),
                "SimHandle drop must join 5s responder thread in < 50ms, took {drop_elapsed:?}"
            );
            assert!(
                cb_dropped.load(Ordering::Acquire),
                "Dynamic responder callback must be released when last SimHandle drops"
            );
        }
    }

    #[test]
    fn test_simulator_trigger_disconnect_emits_disconnected_error() {
        let (parts, sim) = open_simulator_transport();
        let mut reader = parts.reader;
        let mut writer = parts.writer;

        // Start both a 5s periodic stream and a 5s delayed responder rule.
        sim.start_stream(Duration::from_secs(5), Box::new(|_| Vec::new()))
            .unwrap();
        sim.set_responder_rules(vec![SimResponderRule {
            id: "r-disc".to_string(),
            name: "Delayed".to_string(),
            enabled: true,
            pattern: SimMatchPattern::TextExact("PING".to_string()),
            delay: Duration::from_secs(5),
            reply: SimReplyPayload::StaticBytes(b"PONG".to_vec()),
        }])
        .unwrap();
        writer.write_all(b"PING").unwrap();
        assert!(sim.is_streaming());
        assert_eq!(sim.shared.pending_responder_count(), 1);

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

        let reason = "模拟 RS-485 线缆拔出";
        let start = Instant::now();
        sim.trigger_disconnect(reason);
        let elapsed = start.elapsed();

        assert!(
            elapsed < Duration::from_millis(50),
            "trigger_disconnect must stop workers in < 50ms, took {elapsed:?}"
        );
        assert!(sim.is_closed());
        assert!(!sim.is_streaming());
        assert!(!sim.shared.responder_active.load(Ordering::Acquire));
        assert_eq!(sim.shared.pending_responder_count(), 0);

        let reader_res = reader_thread.join().expect("reader thread must not panic");
        match reader_res {
            Err(TransportError::Disconnected(msg)) => {
                assert!(
                    msg.contains(reason),
                    "reader Disconnected error must contain '{reason}', got '{msg}'"
                );
            }
            other => panic!("expected Disconnected from reader, got {other:?}"),
        }

        match writer.write_all(b"AFTER_DISCONNECT") {
            Err(TransportError::Disconnected(msg)) => {
                assert!(
                    msg.contains(reason),
                    "writer Disconnected error must contain '{reason}', got '{msg}'"
                );
            }
            other => panic!("expected Disconnected from writer, got {other:?}"),
        }

        match sim.set_responder_rules(Vec::new()) {
            Err(TransportError::Disconnected(msg)) => {
                assert!(
                    msg.contains(reason),
                    "set_responder_rules Disconnected error must contain '{reason}', got '{msg}'"
                );
            }
            other => panic!("expected Disconnected from set_responder_rules, got {other:?}"),
        }
    }
}
