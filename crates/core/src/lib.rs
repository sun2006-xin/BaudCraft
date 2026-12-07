pub mod hex;
pub mod traits;
pub mod types;

pub use hex::{HexParseError, format_hex_upper, validate_and_parse_hex};
pub use traits::{
    ProtocolCodec, SerialControl, SplitTransport, Transport, TransportReader, TransportWriter,
};
pub use types::{
    DataBits, DecodedEvent, Direction, FlowControlMode, PRESET_BAUD_RATES, ParityMode, PortInfo,
    RawChunk, SerialConfig, StopBitsMode, TransportError, TransportState,
};
