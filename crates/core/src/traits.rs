use std::sync::Arc;

use crate::types::{DecodedEvent, TransportError};

pub trait TransportReader: Send {
    fn read_chunk(&mut self, buf: &mut [u8]) -> Result<usize, TransportError>;
    fn cancel(&self);
}

pub trait TransportWriter: Send {
    fn write_all(&mut self, data: &[u8]) -> Result<(), TransportError>;
}

pub trait SerialControl: Send + Sync {
    fn set_dtr(&self, level: bool) -> Result<(), TransportError>;
    fn set_rts(&self, level: bool) -> Result<(), TransportError>;
    fn set_baud_rate(&self, baud: u32) -> Result<(), TransportError>;
}

pub type SplitTransport = (
    Box<dyn TransportReader>,
    Box<dyn TransportWriter>,
    Option<Arc<dyn SerialControl>>,
);

pub trait Transport: Send {
    fn split(self: Box<Self>) -> Result<SplitTransport, TransportError>;
}

pub trait ProtocolCodec: Send {
    fn decode(&mut self, data: &[u8], ts_ns: u64, out: &mut Vec<DecodedEvent>);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_send<T: Send + ?Sized>() {}
    fn assert_sync<T: Sync + ?Sized>() {}

    struct DummyCodec;

    impl ProtocolCodec for DummyCodec {
        fn decode(&mut self, data: &[u8], ts_ns: u64, out: &mut Vec<DecodedEvent>) {
            if !data.is_empty() {
                out.push(DecodedEvent::WaveformBatch {
                    timestamp_ns: ts_ns,
                    channels: vec![f64::from(data[0])],
                });
            }
        }
    }

    #[test]
    fn test_trait_object_safety_and_thread_bounds() {
        assert_send::<Box<dyn TransportReader>>();
        assert_send::<Box<dyn TransportWriter>>();
        assert_send::<Arc<dyn SerialControl>>();
        assert_sync::<Arc<dyn SerialControl>>();
        assert_send::<Box<dyn Transport>>();
        assert_send::<Box<dyn ProtocolCodec>>();

        let mut codec: Box<dyn ProtocolCodec> = Box::new(DummyCodec);
        let mut events = Vec::new();
        codec.decode(&[42], 1_000, &mut events);
        assert_eq!(
            events,
            vec![DecodedEvent::WaveformBatch {
                timestamp_ns: 1_000,
                channels: vec![42.0],
            }]
        );
    }
}
