pub mod hex;
pub mod terminal_buf;
pub mod traits;
pub mod types;

pub use hex::{HexParseError, format_hex_upper, validate_and_parse_hex};
pub use terminal_buf::{
    DEFAULT_MAX_BYTES, DEFAULT_MAX_LINES, DisplayMode, MAX_LINE_BYTES, TerminalBuffer,
    TerminalLine, TextCursor, format_timestamp_prefix,
};
pub use traits::{
    ProtocolCodec, SerialControl, TransportCanceller, TransportReader, TransportWriter,
};
pub use types::{
    DataBits, DecodedEvent, Direction, FlowControlMode, PRESET_BAUD_RATES, ParityMode, PortInfo,
    RawChunk, SerialConfig, StopBitsMode, TransportError, TransportState,
};
