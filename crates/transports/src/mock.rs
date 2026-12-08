use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

use baudcraft_core::{
    FlowControlMode, SerialConfig, SerialControl, TransportCanceller, TransportError,
    TransportReader, TransportWriter,
};

use crate::TransportParts;

const MOCK_READ_IDLE_TIMEOUT: Duration = Duration::from_millis(15);

struct MockRxState {
    chunks: VecDeque<Vec<u8>>,
    disconnected: bool,
    cancelled: bool,
}

struct MockTxState {
    buffer: Vec<u8>,
    paused: bool,
    disconnected: bool,
    cancelled: bool,
}

struct MockControlState {
    flow_control: FlowControlMode,
    dtr: bool,
    rts: bool,
    baud_rate: u32,
    disconnected: bool,
}

struct MockShared {
    rx_mutex: Mutex<MockRxState>,
    rx_cvar: Condvar,
    tx_mutex: Mutex<MockTxState>,
    tx_cvar: Condvar,
    ctrl_mutex: Mutex<MockControlState>,
}

impl MockShared {
    fn new(config: &SerialConfig) -> Self {
        let effective_baud = if config.baud_rate == 0 {
            115_200
        } else {
            config.baud_rate
        };
        Self {
            rx_mutex: Mutex::new(MockRxState {
                chunks: VecDeque::new(),
                disconnected: false,
                cancelled: false,
            }),
            rx_cvar: Condvar::new(),
            tx_mutex: Mutex::new(MockTxState {
                buffer: Vec::new(),
                paused: false,
                disconnected: false,
                cancelled: false,
            }),
            tx_cvar: Condvar::new(),
            ctrl_mutex: Mutex::new(MockControlState {
                flow_control: config.flow_control,
                dtr: config.initial_dtr,
                rts: config.initial_rts,
                baud_rate: effective_baud,
                disconnected: false,
            }),
        }
    }
}

struct MockCanceller {
    shared: Arc<MockShared>,
}

impl TransportCanceller for MockCanceller {
    fn cancel(&self) {
        {
            let mut rx = self
                .shared
                .rx_mutex
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            rx.cancelled = true;
        }
        self.shared.rx_cvar.notify_all();

        {
            let mut tx = self
                .shared
                .tx_mutex
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            tx.cancelled = true;
        }
        self.shared.tx_cvar.notify_all();
    }
}

struct MockReader {
    shared: Arc<MockShared>,
    canceller: Arc<MockCanceller>,
}

impl TransportReader for MockReader {
    fn read_chunk(&mut self, buf: &mut [u8]) -> Result<usize, TransportError> {
        let mut rx = self
            .shared
            .rx_mutex
            .lock()
            .unwrap_or_else(PoisonError::into_inner);

        if rx.chunks.is_empty() {
            if rx.disconnected {
                return Err(TransportError::Disconnected(
                    "mock serial device disconnected".to_string(),
                ));
            }
            if rx.cancelled {
                return Err(TransportError::Disconnected(
                    "mock serial read cancelled".to_string(),
                ));
            }
            if buf.is_empty() {
                return Ok(0);
            }

            let (guard, _) = self
                .shared
                .rx_cvar
                .wait_timeout_while(rx, MOCK_READ_IDLE_TIMEOUT, |state| {
                    state.chunks.is_empty() && !state.disconnected && !state.cancelled
                })
                .unwrap_or_else(PoisonError::into_inner);
            rx = guard;

            if rx.chunks.is_empty() {
                if rx.disconnected {
                    return Err(TransportError::Disconnected(
                        "mock serial device disconnected".to_string(),
                    ));
                }
                if rx.cancelled {
                    return Err(TransportError::Disconnected(
                        "mock serial read cancelled".to_string(),
                    ));
                }
                return Ok(0);
            }
        }

        if buf.is_empty() {
            return Ok(0);
        }

        // Preserve injected chunk boundaries while splitting cleanly if `buf` is smaller
        // than the queued chunk. Any bytes already injected prior to `cancel()` or
        // `trigger_disconnect()` are drained first before surfacing the terminal error.
        let front_len = rx.chunks.front().map_or(0, Vec::len);
        if front_len <= buf.len() {
            if let Some(chunk) = rx.chunks.pop_front() {
                buf[..chunk.len()].copy_from_slice(&chunk);
                return Ok(chunk.len());
            }
            Ok(0)
        } else {
            let take = buf.len();
            if let Some(front) = rx.chunks.front_mut() {
                buf.copy_from_slice(&front[..take]);
                front.drain(..take);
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

struct MockWriter {
    shared: Arc<MockShared>,
}

impl TransportWriter for MockWriter {
    fn write_all(&mut self, data: &[u8]) -> Result<(), TransportError> {
        let mut tx = self
            .shared
            .tx_mutex
            .lock()
            .unwrap_or_else(PoisonError::into_inner);

        if tx.disconnected {
            return Err(TransportError::Disconnected(
                "mock serial device disconnected".to_string(),
            ));
        }
        if tx.cancelled {
            return Err(TransportError::Disconnected(
                "mock serial write cancelled".to_string(),
            ));
        }

        if tx.paused {
            tx = self
                .shared
                .tx_cvar
                .wait_while(tx, |state| {
                    state.paused && !state.disconnected && !state.cancelled
                })
                .unwrap_or_else(PoisonError::into_inner);
        }

        if tx.disconnected {
            return Err(TransportError::Disconnected(
                "mock serial device disconnected".to_string(),
            ));
        }
        if tx.cancelled {
            return Err(TransportError::Disconnected(
                "mock serial write cancelled".to_string(),
            ));
        }

        tx.buffer.extend_from_slice(data);
        Ok(())
    }
}

struct MockControl {
    shared: Arc<MockShared>,
}

impl SerialControl for MockControl {
    fn set_dtr(&self, level: bool) -> Result<(), TransportError> {
        let mut ctrl = self
            .shared
            .ctrl_mutex
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if ctrl.disconnected {
            return Err(TransportError::Disconnected(
                "mock serial device disconnected".to_string(),
            ));
        }
        ctrl.dtr = level;
        Ok(())
    }

    fn set_rts(&self, level: bool) -> Result<(), TransportError> {
        let mut ctrl = self
            .shared
            .ctrl_mutex
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if ctrl.disconnected {
            return Err(TransportError::Disconnected(
                "mock serial device disconnected".to_string(),
            ));
        }
        if ctrl.flow_control == FlowControlMode::HardwareRtsCts {
            return Err(TransportError::Io(
                "cannot manually toggle RTS while HardwareRtsCts flow control is enabled"
                    .to_string(),
            ));
        }
        ctrl.rts = level;
        Ok(())
    }

    fn set_baud_rate(&self, baud: u32) -> Result<(), TransportError> {
        if baud == 0 {
            return Err(TransportError::UnsupportedBaudRate(0));
        }
        let mut ctrl = self
            .shared
            .ctrl_mutex
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if ctrl.disconnected {
            return Err(TransportError::Disconnected(
                "mock serial device disconnected".to_string(),
            ));
        }
        ctrl.baud_rate = baud;
        Ok(())
    }
}

/// Deterministic in-memory full-duplex transport for unit and integration testing.
pub struct MockTransport;

impl MockTransport {
    /// Creates a split `(reader, writer, control)` tuple paired with a test [`MockHarness`].
    #[must_use]
    pub fn new_pair() -> (TransportParts, MockHarness) {
        Self::new_pair_with_config(&SerialConfig::default())
    }

    /// Creates a split mock transport initialized with `config` (flow control, initial DTR/RTS, baud rate).
    #[must_use]
    pub fn new_pair_with_config(config: &SerialConfig) -> (TransportParts, MockHarness) {
        let shared = Arc::new(MockShared::new(config));
        let canceller = Arc::new(MockCanceller {
            shared: Arc::clone(&shared),
        });
        let reader = Box::new(MockReader {
            shared: Arc::clone(&shared),
            canceller,
        });
        let writer = Box::new(MockWriter {
            shared: Arc::clone(&shared),
        });
        let control = Arc::new(MockControl {
            shared: Arc::clone(&shared),
        });

        ((reader, writer, control), MockHarness { shared })
    }
}

/// Test controller handle for injecting RX bytes, inspecting TX bytes, simulating backpressure,
/// and triggering hardware disconnect events on a paired [`MockTransport`].
#[derive(Clone)]
pub struct MockHarness {
    shared: Arc<MockShared>,
}

impl MockHarness {
    /// Appends inbound `data` into the mock RX buffer and wakes any waiting reader immediately.
    pub fn inject_rx(&self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        {
            let mut rx = self
                .shared
                .rx_mutex
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            rx.chunks.push_back(data.to_vec());
        }
        self.shared.rx_cvar.notify_all();
    }

    /// Atomically drains and returns all bytes written so far by [`TransportWriter::write_all`].
    #[must_use]
    pub fn take_tx(&self) -> Vec<u8> {
        let mut tx = self
            .shared
            .tx_mutex
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        std::mem::take(&mut tx.buffer)
    }

    /// Pauses or resumes TX draining to simulate UART/USB write backpressure.
    ///
    /// While `paused == true`, calls to [`TransportWriter::write_all`] block on an internal
    /// condition variable until `pause_tx_drain(false)` or [`Self::trigger_disconnect`] is called.
    pub fn pause_tx_drain(&self, paused: bool) {
        {
            let mut tx = self
                .shared
                .tx_mutex
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            tx.paused = paused;
        }
        if !paused {
            self.shared.tx_cvar.notify_all();
        }
    }

    /// Simulates an immediate physical cable disconnect, waking any blocked reader or writer.
    pub fn trigger_disconnect(&self) {
        {
            let mut rx = self
                .shared
                .rx_mutex
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            rx.disconnected = true;
        }
        self.shared.rx_cvar.notify_all();

        {
            let mut tx = self
                .shared
                .tx_mutex
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            tx.disconnected = true;
        }
        self.shared.tx_cvar.notify_all();

        {
            let mut ctrl = self
                .shared
                .ctrl_mutex
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            ctrl.disconnected = true;
        }
    }

    /// Returns the most recently configured DTR line level.
    #[must_use]
    pub fn dtr_level(&self) -> bool {
        self.shared
            .ctrl_mutex
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .dtr
    }

    /// Returns the most recently configured RTS line level.
    #[must_use]
    pub fn rts_level(&self) -> bool {
        self.shared
            .ctrl_mutex
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .rts
    }

    /// Returns the most recently configured baud rate.
    #[must_use]
    pub fn baud_rate(&self) -> u32 {
        self.shared
            .ctrl_mutex
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .baud_rate
    }
}
