//! Physical, network, and replay transport implementations for BaudCraft.

pub mod enumerate;
pub mod mock;
pub mod replay;
pub mod session;
pub mod simulator;
pub mod win_serial;

use std::sync::Arc;

pub use baudcraft_core::{
    DataSource, DecodedEvent, PortInfo, ProtocolCodec, ProtocolKind, ReplayConfig, ReplayControl,
    ReplayProgress, ReplayRecord, SerialConfig, SerialControl, TransportCanceller, TransportError,
    TransportReader, TransportState, TransportWriter,
};
pub use enumerate::enumerate_serial_ports;
pub use mock::{MockHarness, MockTransport};
pub use replay::{
    MAX_REPLAY_FILE_BYTES, load_replay_records, open_replay_from_records, open_replay_transport,
    summarize_replay_source,
};
pub use session::{
    DEFAULT_DECODER_IN_CAP, DEFAULT_LOG_CAP, DEFAULT_RX_CAP, DEFAULT_TX_CAP, DEFAULT_WAVEFORM_CAP,
    LogSinkConfig, MAX_PERIODIC_TX_INTERVAL, MIN_PERIODIC_TX_INTERVAL, RepaintHook,
    SessionCapacities, SessionEngine, SessionStatsSnapshot, TxTimerHandle,
};
pub use simulator::{
    MAX_PENDING_SIM_REPLIES, MAX_SIM_REPLY_DELAY, MAX_SIM_RX_QUEUE_BYTES, MAX_SIM_STREAM_INTERVAL,
    MAX_SIM_TX_CAPTURE_BYTES, MIN_SIM_STREAM_INTERVAL, SimDynamicReplyFn, SimHandle,
    SimMatchPattern, SimReplyPayload, SimResponderRule, open_simulator_transport,
};
pub use win_serial::{classify_win32_serial_error, normalize_com_path};

/// Split transport handles enabling lock-free full-duplex I/O and concurrent line control.
pub type TransportParts = (
    Box<dyn TransportReader>,
    Box<dyn TransportWriter>,
    Arc<dyn SerialControl>,
);

/// Generalized transport handles supporting both hardware serial ports and non-serial transports
/// (such as offline replay or network streams) with optional line/playback control planes.
pub struct GenericTransportParts {
    pub reader: Box<dyn TransportReader>,
    pub writer: Box<dyn TransportWriter>,
    pub serial_control: Option<Arc<dyn SerialControl>>,
    pub replay_control: Option<Arc<dyn ReplayControl>>,
}

impl From<TransportParts> for GenericTransportParts {
    fn from((reader, writer, control): TransportParts) -> Self {
        Self {
            reader,
            writer,
            serial_control: Some(control),
            replay_control: None,
        }
    }
}

/// Opens a physical serial port according to `config`.
///
/// Validates `config` (rejecting zero baud rate and empty port names), routing to the native
/// Win32 `FILE_FLAG_OVERLAPPED` driver implementation on Windows and a portable `serialport`
/// fallback on non-Windows hosts.
pub fn open_serial_transport(config: &SerialConfig) -> Result<TransportParts, TransportError> {
    config.validate()?;
    if config.port_name.trim().is_empty() {
        return Err(TransportError::PortNotFound);
    }

    #[cfg(windows)]
    {
        win_serial::open_win_serial(config)
    }

    #[cfg(not(windows))]
    {
        fallback_serial::open_fallback_serial(config)
    }
}

#[cfg(not(windows))]
mod fallback_serial {
    use std::io::{Read, Write};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, PoisonError};
    use std::time::Duration;

    use baudcraft_core::{
        DataBits, FlowControlMode, ParityMode, SerialConfig, SerialControl, StopBitsMode,
        TransportCanceller, TransportError, TransportReader, TransportWriter,
    };

    use crate::TransportParts;

    fn map_serialport_error(err: serialport::Error, baud: u32, connected: bool) -> TransportError {
        match err.kind() {
            serialport::ErrorKind::NoDevice => {
                if connected {
                    TransportError::Disconnected(err.to_string())
                } else {
                    TransportError::PortNotFound
                }
            }
            serialport::ErrorKind::InvalidInput => TransportError::UnsupportedBaudRate(baud),
            serialport::ErrorKind::Io(std::io::ErrorKind::PermissionDenied) => {
                TransportError::PermissionDenied
            }
            serialport::ErrorKind::Io(std::io::ErrorKind::NotFound) => {
                if connected {
                    TransportError::Disconnected(err.to_string())
                } else {
                    TransportError::PortNotFound
                }
            }
            serialport::ErrorKind::Io(
                std::io::ErrorKind::BrokenPipe
                | std::io::ErrorKind::NotConnected
                | std::io::ErrorKind::UnexpectedEof,
            ) => TransportError::Disconnected(err.to_string()),
            _ => TransportError::Io(err.to_string()),
        }
    }

    struct FallbackCanceller {
        cancelled: AtomicBool,
    }

    impl TransportCanceller for FallbackCanceller {
        fn cancel(&self) {
            self.cancelled.store(true, Ordering::Release);
        }
    }

    struct FallbackReader {
        port: Box<dyn serialport::SerialPort>,
        canceller: Arc<FallbackCanceller>,
    }

    impl TransportReader for FallbackReader {
        fn read_chunk(&mut self, buf: &mut [u8]) -> Result<usize, TransportError> {
            if self.canceller.cancelled.load(Ordering::Acquire) {
                return Err(TransportError::Disconnected(
                    "serial read cancelled".to_string(),
                ));
            }
            match self.port.read(buf) {
                Ok(n) => Ok(n),
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                    ) =>
                {
                    if self.canceller.cancelled.load(Ordering::Acquire) {
                        Err(TransportError::Disconnected(
                            "serial read cancelled".to_string(),
                        ))
                    } else {
                        Ok(0)
                    }
                }
                Err(e) => Err(TransportError::Disconnected(e.to_string())),
            }
        }

        fn cancel(&self) {
            self.canceller.cancel();
        }

        fn canceller(&self) -> Arc<dyn TransportCanceller> {
            Arc::clone(&self.canceller) as Arc<dyn TransportCanceller>
        }
    }

    struct FallbackWriter {
        port: Box<dyn serialport::SerialPort>,
    }

    impl TransportWriter for FallbackWriter {
        fn write_all(&mut self, data: &[u8]) -> Result<(), TransportError> {
            Write::write_all(&mut self.port, data)
                .map_err(|e| TransportError::Disconnected(e.to_string()))
        }
    }

    struct FallbackControl {
        flow_control: FlowControlMode,
        port: Mutex<Box<dyn serialport::SerialPort>>,
    }

    impl SerialControl for FallbackControl {
        fn set_dtr(&self, level: bool) -> Result<(), TransportError> {
            let mut port = self.port.lock().unwrap_or_else(PoisonError::into_inner);
            port.write_data_terminal_ready(level)
                .map_err(|e| map_serialport_error(e, 0, true))
        }

        fn set_rts(&self, level: bool) -> Result<(), TransportError> {
            if self.flow_control == FlowControlMode::HardwareRtsCts {
                return Err(TransportError::Io(
                    "cannot manually toggle RTS while HardwareRtsCts flow control is enabled"
                        .to_string(),
                ));
            }
            let mut port = self.port.lock().unwrap_or_else(PoisonError::into_inner);
            port.write_request_to_send(level)
                .map_err(|e| map_serialport_error(e, 0, true))
        }

        fn set_baud_rate(&self, baud: u32) -> Result<(), TransportError> {
            if baud == 0 {
                return Err(TransportError::UnsupportedBaudRate(0));
            }
            let mut port = self.port.lock().unwrap_or_else(PoisonError::into_inner);
            port.set_baud_rate(baud)
                .map_err(|e| map_serialport_error(e, baud, true))
        }
    }

    pub(super) fn open_fallback_serial(
        config: &SerialConfig,
    ) -> Result<TransportParts, TransportError> {
        let data_bits = match config.data_bits {
            DataBits::Five => serialport::DataBits::Five,
            DataBits::Six => serialport::DataBits::Six,
            DataBits::Seven => serialport::DataBits::Seven,
            DataBits::Eight => serialport::DataBits::Eight,
        };
        let parity = match config.parity {
            ParityMode::None => serialport::Parity::None,
            ParityMode::Odd => serialport::Parity::Odd,
            ParityMode::Even => serialport::Parity::Even,
        };
        let stop_bits = match config.stop_bits {
            StopBitsMode::One => serialport::StopBits::One,
            StopBitsMode::Two => serialport::StopBits::Two,
        };
        let flow_control = match config.flow_control {
            FlowControlMode::None => serialport::FlowControl::None,
            FlowControlMode::HardwareRtsCts => serialport::FlowControl::Hardware,
            FlowControlMode::SoftwareXonXoff => serialport::FlowControl::Software,
        };

        let mut port = serialport::new(config.port_name.trim(), config.baud_rate)
            .data_bits(data_bits)
            .parity(parity)
            .stop_bits(stop_bits)
            .flow_control(flow_control)
            .dtr_on_open(config.initial_dtr)
            .timeout(Duration::from_millis(15))
            .open()
            .map_err(|e| map_serialport_error(e, config.baud_rate, false))?;

        if config.flow_control != FlowControlMode::HardwareRtsCts {
            port.write_request_to_send(config.initial_rts)
                .map_err(|e| map_serialport_error(e, config.baud_rate, false))?;
        }

        let writer_port = port
            .try_clone()
            .map_err(|e| map_serialport_error(e, config.baud_rate, false))?;
        let control_port = port
            .try_clone()
            .map_err(|e| map_serialport_error(e, config.baud_rate, false))?;

        let canceller = Arc::new(FallbackCanceller {
            cancelled: AtomicBool::new(false),
        });

        Ok((
            Box::new(FallbackReader { port, canceller }),
            Box::new(FallbackWriter { port: writer_port }),
            Arc::new(FallbackControl {
                flow_control: config.flow_control,
                port: Mutex::new(control_port),
            }),
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use baudcraft_core::FlowControlMode;

    use super::*;

    #[test]
    fn test_windows_com_device_path_normalization_and_disconnect_codes() {
        assert_eq!(normalize_com_path("COM3"), r"\\.\COM3");
        assert_eq!(normalize_com_path("COM15"), r"\\.\COM15");
        assert_eq!(normalize_com_path(r"\\.\COM15"), r"\\.\COM15");

        // 未连接打开阶段 AccessDenied(5) -> 端口被占用/权限不足
        assert!(matches!(
            classify_win32_serial_error(false, 5),
            TransportError::PortBusy
        ));
        // 已连接通信阶段 AccessDenied(5) / OperationAborted(995) / GenFailure(31) / BadCommand(22) -> 物理断线
        for code in [5u32, 22, 31, 995, 1167] {
            assert!(matches!(
                classify_win32_serial_error(true, code),
                TransportError::Disconnected(_)
            ));
        }
        assert!(matches!(
            classify_win32_serial_error(false, 87),
            TransportError::UnsupportedBaudRate(_)
        ));
    }

    #[test]
    fn test_com1_to_com256_normalization_and_all_error_classifications() {
        for idx in 1..=256 {
            let bare = format!("COM{idx}");
            let expected = format!(r"\\.\COM{idx}");
            assert_eq!(normalize_com_path(&bare), expected);
            assert_eq!(normalize_com_path(&expected), expected);
            assert_eq!(normalize_com_path(&format!("  COM{idx}  ")), expected);
        }
        assert_eq!(normalize_com_path(""), "");

        // Open-phase error classifications
        for not_found in [2u32, 3, 55, 433, 1167, 1617] {
            assert_eq!(
                classify_win32_serial_error(false, not_found),
                TransportError::PortNotFound,
                "open-phase code {not_found} should map to PortNotFound"
            );
        }
        for busy in [5u32, 32, 170] {
            assert_eq!(
                classify_win32_serial_error(false, busy),
                TransportError::PortBusy,
                "open-phase code {busy} should map to PortBusy"
            );
        }
        assert_eq!(
            classify_win32_serial_error(false, 1314),
            TransportError::PermissionDenied
        );
        assert_eq!(
            classify_win32_serial_error(true, 1314),
            TransportError::PermissionDenied
        );
        assert!(matches!(
            classify_win32_serial_error(true, 87),
            TransportError::UnsupportedBaudRate(_)
        ));

        // Connected-phase disconnect vs generic I/O error
        for disc in [2u32, 3, 5, 6, 20, 21, 22, 31, 55, 433, 995, 1167, 1617] {
            assert!(
                matches!(
                    classify_win32_serial_error(true, disc),
                    TransportError::Disconnected(_)
                ),
                "connected-phase code {disc} should map to Disconnected"
            );
        }
        assert!(matches!(
            classify_win32_serial_error(false, 9999),
            TransportError::Io(_)
        ));
        assert!(matches!(
            classify_win32_serial_error(true, 9999),
            TransportError::Io(_)
        ));
    }

    #[test]
    fn test_open_serial_transport_validates_empty_port_and_zero_baud() {
        let mut cfg = SerialConfig::default();
        assert_eq!(
            open_serial_transport(&cfg).err(),
            Some(TransportError::PortNotFound)
        );

        cfg.port_name = "COM9999".to_string();
        cfg.baud_rate = 0;
        assert_eq!(
            open_serial_transport(&cfg).err(),
            Some(TransportError::UnsupportedBaudRate(0))
        );
    }

    #[test]
    fn test_mock_transport_split_concurrent_rw_and_disconnect() {
        let (transport, harness) = MockTransport::new_pair();
        let (mut reader, mut writer, _ctrl) = transport;
        harness.inject_rx(b"PING");
        let mut buf = [0u8; 16];
        let n = reader.read_chunk(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"PING");
        writer.write_all(b"PONG").unwrap();
        assert_eq!(harness.take_tx(), b"PONG");
        harness.trigger_disconnect();
        assert!(matches!(
            reader.read_chunk(&mut buf),
            Err(TransportError::Disconnected(_))
        ));
    }

    #[test]
    fn test_mock_reader_idle_timeout_and_cross_thread_canceller_wakeup() {
        let ((mut reader, _writer, _ctrl), _harness) = MockTransport::new_pair();

        // 1. Idle read with no injected data returns Ok(0) after ~15ms short timeout.
        let mut buf = [0u8; 32];
        let idle_res = reader.read_chunk(&mut buf);
        assert_eq!(idle_res, Ok(0));

        // 2. While reader is blocked in read_chunk on a dedicated thread, calling
        // `canceller.cancel()` from supervisor wakes it in milliseconds (well before 15ms timeout
        // or without retrying indefinitely).
        let canceller = reader.canceller();
        let (entered_tx, entered_rx) = mpsc::channel();

        let handle = std::thread::spawn(move || {
            let mut local_buf = [0u8; 32];
            entered_tx.send(()).unwrap();
            // Loop over Ok(0) idle timeouts just like a real reader thread so ONLY cancellation
            // can terminate the loop!
            loop {
                match reader.read_chunk(&mut local_buf) {
                    Ok(0) => continue,
                    other => return other,
                }
            }
        });

        entered_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        std::thread::sleep(Duration::from_millis(3));

        let start = Instant::now();
        canceller.cancel();
        let res = handle.join().expect("mock reader thread must not panic");
        let elapsed = start.elapsed();

        assert!(matches!(res, Err(TransportError::Disconnected(_))));
        assert!(
            elapsed < Duration::from_millis(50),
            "canceller wakeup should be immediate, took {elapsed:?}"
        );
    }

    #[test]
    fn test_mock_harness_pause_tx_drain_blocks_resumes_and_wakes_on_disconnect() {
        // Part A: pause -> block -> resume -> drain
        let ((mut reader, mut writer, ctrl), harness) = MockTransport::new_pair();
        harness.pause_tx_drain(true);

        let (started_tx, started_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();

        let writer_thread = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            let res = writer.write_all(b"BACKPRESSURE_FRAME");
            done_tx.send(res).unwrap();
            writer
        });

        started_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        // Writer must remain blocked while TX drain is paused.
        assert!(
            done_rx.recv_timeout(Duration::from_millis(40)).is_err(),
            "MockWriter::write_all must block while pause_tx_drain(true) is active"
        );

        // Full-duplex check: RX and SerialControl continue operating unimpeded while TX is paused!
        harness.inject_rx(b"RX_UNBLOCKED");
        let mut rx_buf = [0u8; 32];
        let n = reader.read_chunk(&mut rx_buf).unwrap();
        assert_eq!(&rx_buf[..n], b"RX_UNBLOCKED");
        ctrl.set_dtr(true).unwrap();
        assert!(harness.dtr_level());

        // Resume TX draining -> writer unblocks immediately and delivers bytes.
        harness.pause_tx_drain(false);
        let write_res = done_rx
            .recv_timeout(Duration::from_millis(200))
            .expect("MockWriter::write_all must wake immediately on pause_tx_drain(false)");
        assert_eq!(write_res, Ok(()));
        assert_eq!(harness.take_tx(), b"BACKPRESSURE_FRAME");

        let mut writer = writer_thread.join().unwrap();

        // Part B: pause -> block -> trigger_disconnect wakes blocked writer with Disconnected
        harness.pause_tx_drain(true);
        let (disc_started_tx, disc_started_rx) = mpsc::channel();
        let disc_writer = std::thread::spawn(move || {
            disc_started_tx.send(()).unwrap();
            writer.write_all(b"DROPPED_ON_UNPLUG")
        });

        disc_started_rx
            .recv_timeout(Duration::from_secs(1))
            .unwrap();
        std::thread::sleep(Duration::from_millis(10));
        harness.trigger_disconnect();

        let disc_res = disc_writer.join().unwrap();
        assert!(matches!(disc_res, Err(TransportError::Disconnected(_))));
        assert!(harness.take_tx().is_empty());
    }

    #[test]
    fn test_mock_control_flow_control_rts_mutex_and_baud_validation() {
        let mut hw_cfg = SerialConfig {
            port_name: "MOCK0".to_string(),
            flow_control: FlowControlMode::HardwareRtsCts,
            initial_dtr: true,
            initial_rts: false,
            ..SerialConfig::default()
        };
        let ((_r, _w, hw_ctrl), hw_harness) = MockTransport::new_pair_with_config(&hw_cfg);
        assert!(hw_harness.dtr_level());
        assert!(matches!(hw_ctrl.set_rts(true), Err(TransportError::Io(_))));
        assert_eq!(
            hw_ctrl.set_baud_rate(0),
            Err(TransportError::UnsupportedBaudRate(0))
        );
        hw_ctrl.set_baud_rate(921_600).unwrap();
        assert_eq!(hw_harness.baud_rate(), 921_600);

        hw_cfg.flow_control = FlowControlMode::None;
        let ((_r2, _w2, sw_ctrl), sw_harness) = MockTransport::new_pair_with_config(&hw_cfg);
        sw_ctrl.set_rts(true).unwrap();
        assert!(sw_harness.rts_level());
    }
}
