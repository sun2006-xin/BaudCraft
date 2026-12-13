pub mod hex;
pub mod macros;
pub mod terminal_buf;
pub mod traits;
pub mod types;
pub mod waveform;

pub use hex::{HexParseError, format_hex_upper, validate_and_parse_hex};
pub use macros::{
    MACRO_LIBRARY_SCHEMA_VERSION, MAX_MACRO_COMMANDS_TOTAL, MAX_MACRO_GROUPS,
    MAX_MACRO_IMPORT_BYTES, MAX_MACRO_PAYLOAD_BYTES, MacroCommand, MacroGroup, MacroLibrary,
    MacroLineEnding, MacroSendMode, is_valid_macro_shortcut,
};
pub use terminal_buf::{
    DEFAULT_MAX_BYTES, DEFAULT_MAX_LINES, DisplayMode, MAX_LINE_BYTES, TerminalBuffer,
    TerminalLine, TextCursor, format_timestamp_prefix,
};
pub use traits::{
    ProtocolCodec, ReplayControl, SerialControl, TransportCanceller, TransportReader,
    TransportWriter,
};
pub use types::{
    DEFAULT_REPLAY_BIN_INTERVAL_MS, DEFAULT_REPLAY_CHUNK_SIZE, DEFAULT_TCP_CONNECT_TIMEOUT_MS,
    DEFAULT_TCP_PORT, DataBits, DecodedEvent, Direction, FlowControlMode,
    MAX_REPLAY_BIN_INTERVAL_MS, MAX_REPLAY_CHUNK_SIZE, MAX_REPLAY_SPEED,
    MAX_TCP_CONNECT_TIMEOUT_MS, MIN_REPLAY_SPEED, MIN_TCP_CONNECT_TIMEOUT_MS, PRESET_BAUD_RATES,
    ParityMode, PortInfo, ProtocolKind, RawChunk, ReplayConfig, ReplayProgress, SerialConfig,
    StopBitsMode, TcpConfig, TransportError, TransportKind, TransportState, UdpConfig,
    WaveformSample,
};
pub use waveform::{
    CursorMeasurement, DEFAULT_MAX_WAVEFORM_POINTS, MAX_WAVEFORM_CHANNELS, SnappedPoint,
    WaveformStore,
};
