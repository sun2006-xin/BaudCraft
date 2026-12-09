use std::fmt;

pub const PRESET_BAUD_RATES: &[u32] = &[
    1200, 2400, 4800, 9600, 19200, 38400, 57600, 115200, 230400, 460800, 921600, 1000000, 1500000,
    2000000, 3000000,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum DataBits {
    Five,
    Six,
    Seven,
    #[default]
    Eight,
}

impl DataBits {
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        match self {
            Self::Five => 5,
            Self::Six => 6,
            Self::Seven => 7,
            Self::Eight => 8,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ParityMode {
    #[default]
    None,
    Odd,
    Even,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum StopBitsMode {
    #[default]
    One,
    Two,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum FlowControlMode {
    #[default]
    None,
    HardwareRtsCts,
    SoftwareXonXoff,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SerialConfig {
    pub port_name: String,
    pub baud_rate: u32,
    pub data_bits: DataBits,
    pub parity: ParityMode,
    pub stop_bits: StopBitsMode,
    pub flow_control: FlowControlMode,
    pub initial_dtr: bool,
    pub initial_rts: bool,
}

impl Default for SerialConfig {
    fn default() -> Self {
        Self {
            port_name: String::new(),
            baud_rate: 115_200,
            data_bits: DataBits::Eight,
            parity: ParityMode::None,
            stop_bits: StopBitsMode::One,
            flow_control: FlowControlMode::None,
            initial_dtr: false,
            initial_rts: false,
        }
    }
}

impl SerialConfig {
    pub fn set_flow_control(&mut self, mode: FlowControlMode) {
        self.flow_control = mode;
    }

    #[must_use]
    pub fn can_manual_toggle_rts(&self) -> bool {
        self.flow_control != FlowControlMode::HardwareRtsCts
    }

    pub fn set_baud_rate(&mut self, baud_rate: u32) -> Result<(), TransportError> {
        if baud_rate == 0 {
            return Err(TransportError::UnsupportedBaudRate(0));
        }
        self.baud_rate = baud_rate;
        Ok(())
    }

    pub fn validate(&self) -> Result<(), TransportError> {
        if self.baud_rate == 0 {
            return Err(TransportError::UnsupportedBaudRate(0));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortInfo {
    pub port_name: String,
    pub description: String,
    pub vid_pid: Option<(u16, u16)>,
    pub serial_number: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportError {
    PortBusy,
    PortNotFound,
    PermissionDenied,
    UnsupportedBaudRate(u32),
    Disconnected(String),
    Io(String),
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PortBusy => write!(
                f,
                "serial port is busy; close other applications occupying the port and retry"
            ),
            Self::PortNotFound => write!(
                f,
                "serial port not found; refresh the device list and verify the cable connection"
            ),
            Self::PermissionDenied => write!(
                f,
                "permission denied while accessing serial port; check OS device permissions"
            ),
            Self::UnsupportedBaudRate(baud) => write!(
                f,
                "unsupported or invalid baud rate ({baud} bps); specify a positive rate supported by the adapter"
            ),
            Self::Disconnected(reason) => {
                write!(
                    f,
                    "device disconnected ({reason}); reconnect hardware and reopen session"
                )
            }
            Self::Io(detail) => write!(f, "transport I/O failure: {detail}"),
        }
    }
}

impl std::error::Error for TransportError {}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum TransportState {
    #[default]
    Disconnected,
    Connecting,
    Connected,
    Error(TransportError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Direction {
    Rx,
    Tx,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawChunk {
    pub timestamp_ns: u64,
    pub direction: Direction,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ProtocolKind {
    #[default]
    Raw,
    FireWater,
    JustFloat,
}

impl ProtocolKind {
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        match self {
            Self::Raw => 0,
            Self::FireWater => 1,
            Self::JustFloat => 2,
        }
    }

    #[must_use]
    pub const fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::FireWater,
            2 => Self::JustFloat,
            _ => Self::Raw,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct WaveformSample {
    pub timestamp_ns: u64,
    pub values: Vec<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum DecodedEvent {
    WaveformBatch {
        timestamp_ns: u64,
        channels: Vec<f64>,
    },
    ChannelTopologyChanged {
        channel_count: usize,
    },
    CodecWarning(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(clippy::field_reassign_with_default)]
    fn test_serial_config_flow_control_rts_mutex() {
        let mut cfg = SerialConfig::default();
        cfg.initial_rts = true;
        cfg.set_flow_control(FlowControlMode::HardwareRtsCts);
        assert!(!cfg.can_manual_toggle_rts());

        cfg.set_flow_control(FlowControlMode::SoftwareXonXoff);
        assert!(cfg.can_manual_toggle_rts());

        cfg.set_flow_control(FlowControlMode::None);
        assert!(cfg.can_manual_toggle_rts());
    }

    #[test]
    fn test_serial_config_defaults_and_presets() {
        let cfg = SerialConfig::default();
        assert_eq!(cfg.port_name, "");
        assert_eq!(cfg.baud_rate, 115_200);
        assert_eq!(cfg.data_bits, DataBits::Eight);
        assert_eq!(cfg.data_bits.as_u8(), 8);
        assert_eq!(DataBits::Five.as_u8(), 5);
        assert_eq!(DataBits::Six.as_u8(), 6);
        assert_eq!(DataBits::Seven.as_u8(), 7);
        assert_eq!(cfg.parity, ParityMode::None);
        assert_eq!(cfg.stop_bits, StopBitsMode::One);
        assert_eq!(cfg.flow_control, FlowControlMode::None);
        assert!(!cfg.initial_dtr);
        assert!(!cfg.initial_rts);
        assert!(cfg.can_manual_toggle_rts());
        assert_eq!(cfg.validate(), Ok(()));

        assert_eq!(PRESET_BAUD_RATES.len(), 15);
        assert_eq!(PRESET_BAUD_RATES.first(), Some(&1200));
        assert_eq!(PRESET_BAUD_RATES.last(), Some(&3_000_000));
        assert!(PRESET_BAUD_RATES.contains(&115_200));
        assert!(PRESET_BAUD_RATES.contains(&921_600));
        assert!(PRESET_BAUD_RATES.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn test_serial_config_rejects_zero_baud_rate() {
        let mut cfg = SerialConfig::default();
        assert_eq!(
            cfg.set_baud_rate(0),
            Err(TransportError::UnsupportedBaudRate(0))
        );
        assert_eq!(cfg.baud_rate, 115_200);

        cfg.baud_rate = 0;
        assert_eq!(cfg.validate(), Err(TransportError::UnsupportedBaudRate(0)));

        cfg.set_baud_rate(921_600).unwrap();
        assert_eq!(cfg.baud_rate, 921_600);
        assert_eq!(cfg.validate(), Ok(()));
    }

    #[test]
    fn test_transport_error_display_and_state_defaults() {
        assert_eq!(TransportState::default(), TransportState::Disconnected);
        let variants = [
            TransportError::PortBusy,
            TransportError::PortNotFound,
            TransportError::PermissionDenied,
            TransportError::UnsupportedBaudRate(0),
            TransportError::Disconnected("USB cable unplugged".to_string()),
            TransportError::Io("overlapped wait failed".to_string()),
        ];
        for err in &variants {
            let msg = err.to_string();
            assert!(!msg.is_empty());
            let dyn_err: &dyn std::error::Error = err;
            assert!(dyn_err.source().is_none());
        }
    }

    #[test]
    fn test_protocol_kind_defaults_and_u8_roundtrip() {
        assert_eq!(ProtocolKind::default(), ProtocolKind::Raw);
        for kind in [
            ProtocolKind::Raw,
            ProtocolKind::FireWater,
            ProtocolKind::JustFloat,
        ] {
            assert_eq!(ProtocolKind::from_u8(kind.as_u8()), kind);
        }
        assert_eq!(ProtocolKind::from_u8(0), ProtocolKind::Raw);
        assert_eq!(ProtocolKind::from_u8(1), ProtocolKind::FireWater);
        assert_eq!(ProtocolKind::from_u8(2), ProtocolKind::JustFloat);
        assert_eq!(ProtocolKind::from_u8(99), ProtocolKind::Raw);

        let sample = WaveformSample {
            timestamp_ns: 1_500_000,
            values: vec![1.0, -2.5],
        };
        assert_eq!(sample.timestamp_ns, 1_500_000);
        assert_eq!(sample.values, vec![1.0, -2.5]);
    }
}
