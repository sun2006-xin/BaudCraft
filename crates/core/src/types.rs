use std::fmt;
use std::net::{Ipv6Addr, SocketAddr};

use serde::{Deserialize, Serialize};

pub const PRESET_BAUD_RATES: &[u32] = &[
    1200, 2400, 4800, 9600, 19200, 38400, 57600, 115200, 230400, 460800, 921600, 1000000, 1500000,
    2000000, 3000000,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum ParityMode {
    #[default]
    None,
    Odd,
    Even,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum StopBitsMode {
    #[default]
    One,
    Two,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum FlowControlMode {
    #[default]
    None,
    HardwareRtsCts,
    SoftwareXonXoff,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum ProtocolKind {
    #[default]
    Raw,
    FireWater,
    JustFloat,
    CustomTemplate,
}

impl ProtocolKind {
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        match self {
            Self::Raw => 0,
            Self::FireWater => 1,
            Self::JustFloat => 2,
            Self::CustomTemplate => 3,
        }
    }

    #[must_use]
    pub const fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::FireWater,
            2 => Self::JustFloat,
            3 => Self::CustomTemplate,
            _ => Self::Raw,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataSource {
    #[default]
    Serial,
    Simulator,
    Replay,
}

impl DataSource {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Serial => "真实串口",
            Self::Simulator => "仿真模拟",
            Self::Replay => "离线回放",
        }
    }

    #[must_use]
    pub const fn as_bcrec_str(self) -> &'static str {
        match self {
            Self::Serial => "serial",
            Self::Simulator => "simulator",
            Self::Replay => "replay",
        }
    }

    #[must_use]
    pub const fn as_u8(self) -> u8 {
        match self {
            Self::Serial => 0,
            Self::Simulator => 1,
            Self::Replay => 2,
        }
    }

    #[must_use]
    pub const fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::Simulator,
            2 => Self::Replay,
            _ => Self::Serial,
        }
    }
}

impl fmt::Display for DataSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum TimeSource {
    #[default]
    HostRx,
    DeviceSample,
}

impl TimeSource {
    #[must_use]
    pub const fn label(&self) -> &'static str {
        match self {
            Self::HostRx => "电脑接收时间",
            Self::DeviceSample => "设备采样时间",
        }
    }
}

impl fmt::Display for TimeSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DecodedField {
    pub name: String,
    pub offset: usize,
    pub byte_len: usize,
    pub raw_display: String,
    pub value_display: String,
    pub unit: String,
    pub numeric_value: Option<f64>,
    pub plotted: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DecodedFrameRecord {
    pub frame_id: u64,
    pub host_rx_ns: u64,
    pub device_ts_ns: Option<u64>,
    pub time_source: TimeSource,
    pub seq: Option<u64>,
    pub seq_modulus: Option<u64>,
    pub node_id: Option<String>,
    pub msg_type: Option<String>,
    pub checksum_ok: Option<bool>,
    pub checksum_detail: String,
    pub raw_bytes: Vec<u8>,
    pub header_len: usize,
    pub checksum_len: usize,
    pub fields: Vec<DecodedField>,
    pub plot_channel_names: Vec<String>,
    pub plot_values: Vec<f64>,
}

impl DecodedFrameRecord {
    #[must_use]
    pub const fn effective_timestamp_ns(&self) -> u64 {
        match self.device_ts_ns {
            Some(ts) => ts,
            None => self.host_rx_ns,
        }
    }

    #[must_use]
    pub fn summary(&self) -> String {
        let mut parts: Vec<String> = Vec::with_capacity(5);
        if let Some(seq) = self.seq {
            parts.push(format!("#{seq}"));
        } else {
            parts.push(format!("F#{}", self.frame_id));
        }
        if let Some(node) = self.node_id.as_deref().filter(|s| !s.is_empty()) {
            parts.push(node.to_string());
        }
        if let Some(msg) = self.msg_type.as_deref().filter(|s| !s.is_empty()) {
            parts.push(msg.to_string());
        }
        if self.checksum_ok == Some(false) {
            parts.push("✖ 校验错".to_string());
        } else {
            let mut value_snippets: Vec<String> = Vec::with_capacity(2);
            for field in self.fields.iter().filter(|f| f.plotted).take(2) {
                if field.unit.is_empty() {
                    value_snippets.push(field.value_display.clone());
                } else {
                    value_snippets.push(format!("{}{}", field.value_display, field.unit));
                }
            }
            if !value_snippets.is_empty() {
                parts.push(value_snippets.join(" / "));
            } else {
                parts.push(format!("{}B", self.raw_bytes.len()));
            }
        }
        parts.join(" · ")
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
    WaveformBatchWithNames {
        timestamp_ns: u64,
        channel_names: Vec<String>,
        channels: Vec<f64>,
    },
    ChannelTopologyChanged {
        channel_count: usize,
    },
    CodecWarning(String),
    StructuredFrame(Box<DecodedFrameRecord>),
}

pub const DEFAULT_TCP_PORT: u16 = 9000;
pub const MIN_TCP_CONNECT_TIMEOUT_MS: u64 = 100;
pub const MAX_TCP_CONNECT_TIMEOUT_MS: u64 = 60_000;
pub const DEFAULT_TCP_CONNECT_TIMEOUT_MS: u64 = 3_000;

pub const MIN_REPLAY_SPEED: f64 = 0.1;
pub const MAX_REPLAY_SPEED: f64 = 100.0;
pub const DEFAULT_REPLAY_CHUNK_SIZE: usize = 64;
pub const MAX_REPLAY_CHUNK_SIZE: usize = 65_536;
pub const DEFAULT_REPLAY_BIN_INTERVAL_MS: u64 = 10;
pub const MAX_REPLAY_BIN_INTERVAL_MS: u64 = 10_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum TransportKind {
    #[default]
    Serial,
    TcpClient,
    TcpServer,
    Udp,
    Replay,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TcpConfig {
    pub host: String,
    pub port: u16,
    pub connect_timeout_ms: u64,
}

impl Default for TcpConfig {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".to_string(),
            port: DEFAULT_TCP_PORT,
            connect_timeout_ms: DEFAULT_TCP_CONNECT_TIMEOUT_MS,
        }
    }
}

impl TcpConfig {
    pub fn validate(&self) -> Result<(), TransportError> {
        self.validate_client()
    }

    pub fn validate_client(&self) -> Result<(), TransportError> {
        self.validate_bind(false)?;
        if !(MIN_TCP_CONNECT_TIMEOUT_MS..=MAX_TCP_CONNECT_TIMEOUT_MS)
            .contains(&self.connect_timeout_ms)
        {
            return Err(TransportError::Io(format!(
                "TCP connect timeout {} ms is out of range ({MIN_TCP_CONNECT_TIMEOUT_MS}..={MAX_TCP_CONNECT_TIMEOUT_MS} ms)",
                self.connect_timeout_ms
            )));
        }
        Ok(())
    }

    pub fn validate_server(&self) -> Result<(), TransportError> {
        self.validate_bind(true)
    }

    /// Returns the trimmed host string with optional surrounding IPv6 brackets (`[...]`) stripped.
    #[must_use]
    pub fn normalized_host(&self) -> &str {
        let trimmed = self.host.trim();
        if let Some(inner) = trimmed
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
        {
            inner
        } else {
            trimmed
        }
    }

    pub fn validate_bind(&self, allow_ephemeral_port: bool) -> Result<(), TransportError> {
        let host = self.host.trim();
        if host.is_empty() {
            return Err(TransportError::Io(
                "TCP host address cannot be empty; specify an IP address or hostname".to_string(),
            ));
        }
        if host.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(TransportError::Io(format!(
                "TCP host '{host}' contains whitespace or control characters; specify a valid IP address or hostname"
            )));
        }
        if host.starts_with('[') || host.ends_with(']') {
            let Some(inner) = host
                .strip_prefix('[')
                .and_then(|rest| rest.strip_suffix(']'))
            else {
                return Err(TransportError::Io(format!(
                    "TCP host '{host}' has unmatched brackets; specify IPv6 as '::1' or '[::1]' without a port suffix"
                )));
            };
            if inner.parse::<Ipv6Addr>().is_err() {
                return Err(TransportError::Io(format!(
                    "TCP bracketed host '{host}' is not a valid IPv6 literal"
                )));
            }
        } else if host.contains('[') || host.contains(']') {
            return Err(TransportError::Io(format!(
                "TCP host '{host}' contains stray brackets; specify a valid IP address or hostname"
            )));
        } else if host.contains(':') && host.parse::<Ipv6Addr>().is_err() {
            return Err(TransportError::Io(format!(
                "TCP host '{host}' must not include a ':port' suffix or malformed IPv6 address; configure the port field separately"
            )));
        }
        if !allow_ephemeral_port && self.port == 0 {
            return Err(TransportError::Io(
                "TCP port must be greater than 0 (1..=65535)".to_string(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UdpConfig {
    pub bind_addr: String,
    pub remote_addr: String,
}

impl Default for UdpConfig {
    fn default() -> Self {
        Self {
            bind_addr: "0.0.0.0:9001".to_string(),
            remote_addr: "127.0.0.1:9002".to_string(),
        }
    }
}

impl UdpConfig {
    pub fn validate(&self) -> Result<(), TransportError> {
        let bind = self.parsed_bind_addr()?;
        if let Some(remote) = self.parsed_remote_addr()?
            && bind.is_ipv4() != remote.is_ipv4()
        {
            return Err(TransportError::Io(format!(
                "UDP address family mismatch: bind address '{bind}' and remote address '{remote}' must both be IPv4 or both be IPv6"
            )));
        }
        Ok(())
    }

    pub fn parsed_bind_addr(&self) -> Result<SocketAddr, TransportError> {
        let bind = self.bind_addr.trim();
        if bind.is_empty() {
            return Err(TransportError::Io(
                "UDP bind address cannot be empty; specify a valid host:port (e.g. 0.0.0.0:9001)"
                    .to_string(),
            ));
        }
        bind.parse::<SocketAddr>().map_err(|err| {
            TransportError::Io(format!(
                "invalid UDP bind address '{bind}': {err}; expected IP:port (e.g. 0.0.0.0:9001)"
            ))
        })
    }

    pub fn parsed_remote_addr(&self) -> Result<Option<SocketAddr>, TransportError> {
        let remote = self.remote_addr.trim();
        if remote.is_empty() {
            return Ok(None);
        }
        let addr = remote.parse::<SocketAddr>().map_err(|err| {
            TransportError::Io(format!(
                "invalid UDP remote address '{remote}': {err}; expected IP:port or leave empty for auto-reply"
            ))
        })?;
        if addr.port() == 0 {
            return Err(TransportError::Io(format!(
                "invalid UDP remote address '{remote}': remote port must be greater than 0 (1..=65535)"
            )));
        }
        Ok(Some(addr))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReplayConfig {
    pub path: String,
    pub speed: f64,
    pub loop_enabled: bool,
    pub chunk_size: usize,
    pub bin_interval_ms: u64,
}

impl Default for ReplayConfig {
    fn default() -> Self {
        Self {
            path: String::new(),
            speed: 1.0,
            loop_enabled: false,
            chunk_size: DEFAULT_REPLAY_CHUNK_SIZE,
            bin_interval_ms: DEFAULT_REPLAY_BIN_INTERVAL_MS,
        }
    }
}

impl ReplayConfig {
    pub fn validate(&self) -> Result<(), TransportError> {
        if self.path.trim().is_empty() {
            return Err(TransportError::Io(
                "replay file path cannot be empty; select a .bcrec, .log, or .bin recording"
                    .to_string(),
            ));
        }
        if !self.speed.is_finite() || !(MIN_REPLAY_SPEED..=MAX_REPLAY_SPEED).contains(&self.speed) {
            return Err(TransportError::Io(format!(
                "replay speed {} is out of range ({MIN_REPLAY_SPEED}..={MAX_REPLAY_SPEED})",
                self.speed
            )));
        }
        if !(1..=MAX_REPLAY_CHUNK_SIZE).contains(&self.chunk_size) {
            return Err(TransportError::Io(format!(
                "replay chunk size {} is out of range (1..={MAX_REPLAY_CHUNK_SIZE} bytes)",
                self.chunk_size
            )));
        }
        if !(1..=MAX_REPLAY_BIN_INTERVAL_MS).contains(&self.bin_interval_ms) {
            return Err(TransportError::Io(format!(
                "replay binary chunk interval {} ms is out of range (1..={MAX_REPLAY_BIN_INTERVAL_MS} ms)",
                self.bin_interval_ms
            )));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ReplayProgress {
    pub current_index: usize,
    pub total_records: usize,
    pub elapsed_ns: u64,
    pub total_duration_ns: u64,
    pub playing: bool,
    pub speed: f64,
    pub loop_enabled: bool,
}

impl Default for ReplayProgress {
    fn default() -> Self {
        Self {
            current_index: 0,
            total_records: 0,
            elapsed_ns: 0,
            total_duration_ns: 0,
            playing: false,
            speed: 1.0,
            loop_enabled: false,
        }
    }
}

impl ReplayProgress {
    /// Returns normalized playback progress in `0.0..=1.0`.
    ///
    /// Contract:
    /// - `total_records == 0` => `0.0`
    /// - `current_index >= total_records` => `1.0`
    /// - `total_duration_ns > 0` => `(elapsed_ns as f64 / total_duration_ns as f64).clamp(0.0, 1.0)`
    ///   so non-uniform burst recordings reflect true timeline progress
    /// - `total_duration_ns == 0` => `(current_index as f64 / total_records as f64).clamp(0.0, 1.0)`
    #[must_use]
    pub fn ratio(&self) -> f64 {
        if self.total_records == 0 {
            return 0.0;
        }
        if self.current_index >= self.total_records {
            return 1.0;
        }
        #[allow(clippy::cast_precision_loss)]
        let raw = if self.total_duration_ns > 0 {
            (self.elapsed_ns as f64) / (self.total_duration_ns as f64)
        } else {
            (self.current_index as f64) / (self.total_records as f64)
        };
        raw.clamp(0.0, 1.0)
    }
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

    #[test]
    fn test_transport_kind_default_and_serde_roundtrip() {
        assert_eq!(TransportKind::default(), TransportKind::Serial);
        for kind in [
            TransportKind::Serial,
            TransportKind::TcpClient,
            TransportKind::TcpServer,
            TransportKind::Udp,
            TransportKind::Replay,
        ] {
            let json = serde_json::to_string(&kind).expect("serialize TransportKind");
            let decoded: TransportKind =
                serde_json::from_str(&json).expect("deserialize TransportKind");
            assert_eq!(decoded, kind);
        }
    }

    #[test]
    fn test_tcp_config_defaults_and_validation_boundaries() {
        let default_cfg = TcpConfig::default();
        assert_eq!(default_cfg.host, "127.0.0.1");
        assert_eq!(default_cfg.port, 9000);
        assert_eq!(default_cfg.connect_timeout_ms, 3_000);
        assert_eq!(default_cfg.validate_client(), Ok(()));
        assert_eq!(default_cfg.validate(), Ok(()));
        assert_eq!(default_cfg.validate_server(), Ok(()));
        assert_eq!(default_cfg.validate_bind(false), Ok(()));
        assert_eq!(default_cfg.validate_bind(true), Ok(()));

        // Client rejects empty/whitespace host, port 0, and out-of-range timeouts
        let mut bad = TcpConfig {
            host: "   ".to_string(),
            ..TcpConfig::default()
        };
        assert!(bad.validate_client().is_err());
        assert!(bad.validate_server().is_err());

        bad.host = "127.0.0.1".to_string();
        bad.port = 0;
        assert!(bad.validate_client().is_err());
        assert!(bad.validate_bind(false).is_err());
        assert_eq!(bad.validate_bind(true), Ok(()));
        assert_eq!(bad.validate_server(), Ok(()));

        // Internal whitespace and control characters in host are rejected
        for bad_host in [
            "127.0.0.1 extra",
            "127.0.0.1\x00",
            "127.0.0.1:8080",
            "localhost:9000",
            "[::1",
            "::1]",
            "[::1]:8080",
            "[127.0.0.1]",
            "[]",
            "foo[bar]",
        ] {
            let bad_cfg = TcpConfig {
                host: bad_host.to_string(),
                ..TcpConfig::default()
            };
            assert!(
                bad_cfg.validate_client().is_err(),
                "expected client validation to reject host '{bad_host}'"
            );
            assert!(
                bad_cfg.validate_server().is_err(),
                "expected server validation to reject host '{bad_host}'"
            );
        }

        // Valid bare IPv6, bracketed IPv6, and hostnames with normalized_host()
        let bare_v6 = TcpConfig {
            host: "::1".to_string(),
            ..TcpConfig::default()
        };
        assert_eq!(bare_v6.validate_client(), Ok(()));
        assert_eq!(bare_v6.normalized_host(), "::1");

        let bracketed_v6 = TcpConfig {
            host: " [::1] ".to_string(),
            ..TcpConfig::default()
        };
        assert_eq!(bracketed_v6.validate_client(), Ok(()));
        assert_eq!(bracketed_v6.normalized_host(), "::1");

        let hostname = TcpConfig {
            host: " device.local ".to_string(),
            ..TcpConfig::default()
        };
        assert_eq!(hostname.validate_client(), Ok(()));
        assert_eq!(hostname.normalized_host(), "device.local");

        // Timeout bounds: [100, 60_000]
        let mut timeout_cfg = TcpConfig {
            connect_timeout_ms: 99,
            ..TcpConfig::default()
        };
        assert!(timeout_cfg.validate_client().is_err());
        timeout_cfg.connect_timeout_ms = 100;
        assert_eq!(timeout_cfg.validate_client(), Ok(()));
        timeout_cfg.connect_timeout_ms = 60_000;
        assert_eq!(timeout_cfg.validate_client(), Ok(()));
        timeout_cfg.connect_timeout_ms = 60_001;
        assert!(timeout_cfg.validate_client().is_err());

        // JSON roundtrip
        let json = serde_json::to_string(&default_cfg).expect("serialize TcpConfig");
        let parsed: TcpConfig = serde_json::from_str(&json).expect("deserialize TcpConfig");
        assert_eq!(parsed, default_cfg);
    }

    #[test]
    fn test_udp_config_defaults_and_validation() {
        let default_cfg = UdpConfig::default();
        assert_eq!(default_cfg.bind_addr, "0.0.0.0:9001");
        assert_eq!(default_cfg.remote_addr, "127.0.0.1:9002");
        assert_eq!(default_cfg.validate(), Ok(()));
        assert!(default_cfg.parsed_bind_addr().is_ok());
        assert!(default_cfg.parsed_remote_addr().unwrap().is_some());

        // Empty remote_addr is allowed (auto-reply to latest peer)
        let auto_reply = UdpConfig {
            bind_addr: "127.0.0.1:0".to_string(),
            remote_addr: "   ".to_string(),
        };
        assert_eq!(auto_reply.validate(), Ok(()));
        assert_eq!(auto_reply.parsed_remote_addr().unwrap(), None);

        // IPv6 SocketAddr is valid
        let ipv6 = UdpConfig {
            bind_addr: "[::1]:9001".to_string(),
            remote_addr: "[::1]:9002".to_string(),
        };
        assert_eq!(ipv6.validate(), Ok(()));

        // Invalid bind_addr or remote_addr fails
        let bad_bind = UdpConfig {
            bind_addr: "not-an-addr".to_string(),
            remote_addr: String::new(),
        };
        assert!(bad_bind.validate().is_err());

        let bad_remote = UdpConfig {
            bind_addr: "127.0.0.1:9001".to_string(),
            remote_addr: "127.0.0.1".to_string(),
        };
        assert!(bad_remote.validate().is_err());

        // Remote port 0 rejected (while bind port 0 remains allowed for ephemeral local sockets)
        let zero_remote_port = UdpConfig {
            bind_addr: "127.0.0.1:0".to_string(),
            remote_addr: "127.0.0.1:0".to_string(),
        };
        assert!(zero_remote_port.parsed_remote_addr().is_err());
        assert!(zero_remote_port.validate().is_err());

        // IPv4 / IPv6 address family mismatch rejected
        let v4_bind_v6_remote = UdpConfig {
            bind_addr: "0.0.0.0:9001".to_string(),
            remote_addr: "[::1]:9002".to_string(),
        };
        assert!(v4_bind_v6_remote.validate().is_err());

        let v6_bind_v4_remote = UdpConfig {
            bind_addr: "[::1]:9001".to_string(),
            remote_addr: "127.0.0.1:9002".to_string(),
        };
        assert!(v6_bind_v4_remote.validate().is_err());

        let json = serde_json::to_string(&default_cfg).expect("serialize UdpConfig");
        let parsed: UdpConfig = serde_json::from_str(&json).expect("deserialize UdpConfig");
        assert_eq!(parsed, default_cfg);
    }

    #[test]
    fn test_replay_config_validation_and_progress_ratio() {
        let default_cfg = ReplayConfig::default();
        assert_eq!(default_cfg.path, "");
        assert_eq!(default_cfg.speed, 1.0);
        assert!(!default_cfg.loop_enabled);
        assert_eq!(default_cfg.chunk_size, DEFAULT_REPLAY_CHUNK_SIZE);
        assert_eq!(default_cfg.bin_interval_ms, DEFAULT_REPLAY_BIN_INTERVAL_MS);
        // Empty path rejected
        assert!(default_cfg.validate().is_err());

        let mut cfg = ReplayConfig {
            path: "captures/session.bcrec".to_string(),
            ..ReplayConfig::default()
        };
        assert_eq!(cfg.validate(), Ok(()));

        // Speed boundaries [0.1, 100.0] and non-finite rejection
        for bad_speed in [
            0.0,
            0.09,
            -1.0,
            100.1,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ] {
            cfg.speed = bad_speed;
            assert!(
                cfg.validate().is_err(),
                "expected speed {bad_speed} to fail"
            );
        }
        for good_speed in [MIN_REPLAY_SPEED, 1.0, 2.5, MAX_REPLAY_SPEED] {
            cfg.speed = good_speed;
            assert_eq!(cfg.validate(), Ok(()));
        }

        // Chunk size boundaries [1, 65_536]
        cfg.chunk_size = 0;
        assert!(cfg.validate().is_err());
        cfg.chunk_size = MAX_REPLAY_CHUNK_SIZE + 1;
        assert!(cfg.validate().is_err());
        cfg.chunk_size = 1;
        assert_eq!(cfg.validate(), Ok(()));
        cfg.chunk_size = MAX_REPLAY_CHUNK_SIZE;
        assert_eq!(cfg.validate(), Ok(()));

        // Bin interval boundaries [1, 10_000]
        cfg.bin_interval_ms = 0;
        assert!(cfg.validate().is_err());
        cfg.bin_interval_ms = MAX_REPLAY_BIN_INTERVAL_MS + 1;
        assert!(cfg.validate().is_err());
        cfg.bin_interval_ms = 1;
        assert_eq!(cfg.validate(), Ok(()));
        cfg.bin_interval_ms = MAX_REPLAY_BIN_INTERVAL_MS;
        assert_eq!(cfg.validate(), Ok(()));

        // ReplayProgress ratio: empty, time-based burst, zero-duration fallback, clamping & completion
        let empty = ReplayProgress {
            current_index: 0,
            total_records: 0,
            elapsed_ns: 500,
            total_duration_ns: 1_000,
            ..ReplayProgress::default()
        };
        assert_eq!(empty.ratio(), 0.0);

        // Non-uniform burst: 90 of 100 records arrived in the first 10% of recording duration
        let burst = ReplayProgress {
            current_index: 90,
            total_records: 100,
            elapsed_ns: 100_000,
            total_duration_ns: 1_000_000,
            playing: true,
            speed: 2.0,
            loop_enabled: true,
        };
        assert!((burst.ratio() - 0.10).abs() < 1e-12);

        // Zero total duration falls back to record-count ratio
        let zero_duration = ReplayProgress {
            current_index: 3,
            total_records: 10,
            elapsed_ns: 0,
            total_duration_ns: 0,
            ..burst
        };
        assert!((zero_duration.ratio() - 0.30).abs() < 1e-12);

        // elapsed_ns > total_duration_ns clamps to 1.0
        let elapsed_overflow = ReplayProgress {
            current_index: 50,
            total_records: 100,
            elapsed_ns: 1_500_000,
            total_duration_ns: 1_000_000,
            ..burst
        };
        assert_eq!(elapsed_overflow.ratio(), 1.0);

        // current_index >= total_records immediately reports 1.0 even if elapsed_ns lags
        let finished = ReplayProgress {
            current_index: 100,
            total_records: 100,
            elapsed_ns: 800_000,
            total_duration_ns: 1_000_000,
            ..burst
        };
        assert_eq!(finished.ratio(), 1.0);

        let index_overflow = ReplayProgress {
            current_index: 150,
            total_records: 100,
            elapsed_ns: 0,
            total_duration_ns: 0,
            ..burst
        };
        assert_eq!(index_overflow.ratio(), 1.0);
    }

    #[test]
    fn test_protocol_kind_custom_template_and_time_source_labels() {
        assert_eq!(ProtocolKind::CustomTemplate.as_u8(), 3);
        assert_eq!(ProtocolKind::from_u8(3), ProtocolKind::CustomTemplate);

        assert_eq!(TimeSource::default(), TimeSource::HostRx);
        assert_eq!(TimeSource::HostRx.label(), "电脑接收时间");
        assert_eq!(TimeSource::DeviceSample.label(), "设备采样时间");
        assert_eq!(TimeSource::HostRx.to_string(), "电脑接收时间");
        assert_eq!(TimeSource::DeviceSample.to_string(), "设备采样时间");

        let json = serde_json::to_string(&TimeSource::DeviceSample).unwrap();
        let parsed: TimeSource = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, TimeSource::DeviceSample);
    }

    #[test]
    fn test_decoded_frame_record_effective_timestamp_summary_and_serde() {
        let host_record = DecodedFrameRecord {
            frame_id: 7,
            host_rx_ns: 1_500_000_000,
            device_ts_ns: None,
            time_source: TimeSource::HostRx,
            seq: Some(23),
            seq_modulus: Some(256),
            node_id: Some("0x01".to_string()),
            msg_type: Some("READ_SAMPLE".to_string()),
            checksum_ok: Some(true),
            checksum_detail: "CRC16-Modbus OK (0x1234)".to_string(),
            raw_bytes: vec![0x01, 0x01, 0x17, 0x03],
            header_len: 1,
            checksum_len: 2,
            fields: vec![DecodedField {
                name: "粮温 (SHT31)".to_string(),
                offset: 11,
                byte_len: 2,
                raw_display: "09 9C (2460)".to_string(),
                value_display: "24.60".to_string(),
                unit: "°C".to_string(),
                numeric_value: Some(24.60),
                plotted: true,
            }],
            plot_channel_names: vec!["粮温 (SHT31)".to_string()],
            plot_values: vec![24.60],
        };
        assert_eq!(host_record.effective_timestamp_ns(), 1_500_000_000);
        let summary = host_record.summary();
        assert!(summary.contains("#23"), "summary was: {summary}");
        assert!(summary.contains("READ_SAMPLE"), "summary was: {summary}");
        assert!(summary.contains("24.60"), "summary was: {summary}");

        let mut dev_record = host_record.clone();
        dev_record.device_ts_ns = Some(2_000_000_000);
        dev_record.time_source = TimeSource::DeviceSample;
        dev_record.checksum_ok = Some(false);
        assert_eq!(dev_record.effective_timestamp_ns(), 2_000_000_000);
        let bad_summary = dev_record.summary();
        assert!(
            bad_summary.contains("校验") || bad_summary.contains("CRC"),
            "bad checksum summary was: {bad_summary}"
        );

        let json = serde_json::to_string(&host_record).unwrap();
        let decoded: DecodedFrameRecord = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, host_record);

        let ev = DecodedEvent::StructuredFrame(Box::new(host_record));
        assert!(matches!(ev, DecodedEvent::StructuredFrame(_)));
    }
}
