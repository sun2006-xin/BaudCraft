use std::sync::Arc;

use crate::types::{DecodedEvent, TransportError};

/// Thread-safe cancellation handle detached from [`TransportReader`] ownership.
///
/// Allows a session supervisor or UI controller thread to interrupt an in-flight
/// blocking [`TransportReader::read_chunk`] call while the `Box<dyn TransportReader>`
/// itself is exclusively owned (`&mut self`) by a dedicated reader thread.
pub trait TransportCanceller: Send + Sync {
    fn cancel(&self);
}

pub trait TransportReader: Send {
    fn read_chunk(&mut self, buf: &mut [u8]) -> Result<usize, TransportError>;
    fn cancel(&self);
    fn canceller(&self) -> Arc<dyn TransportCanceller>;
}

pub trait TransportWriter: Send {
    fn write_all(&mut self, data: &[u8]) -> Result<(), TransportError>;
}

pub trait SerialControl: Send + Sync {
    fn set_dtr(&self, level: bool) -> Result<(), TransportError>;
    fn set_rts(&self, level: bool) -> Result<(), TransportError>;
    fn set_baud_rate(&self, baud: u32) -> Result<(), TransportError>;
}

pub trait ProtocolCodec: Send {
    fn decode(&mut self, data: &[u8], ts_ns: u64, out: &mut Vec<DecodedEvent>);
}

#[cfg(test)]
mod tests {
    use std::sync::{Condvar, Mutex};
    use std::time::Duration;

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

    struct BlockingCancelState {
        in_read: bool,
        cancelled: bool,
    }

    struct StubCanceller {
        state: Mutex<BlockingCancelState>,
        cvar: Condvar,
    }

    impl StubCanceller {
        fn new() -> Self {
            Self {
                state: Mutex::new(BlockingCancelState {
                    in_read: false,
                    cancelled: false,
                }),
                cvar: Condvar::new(),
            }
        }

        fn wait_until_reader_entered(&self, timeout: Duration) -> bool {
            let guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let (guard, _) = self
                .cvar
                .wait_timeout_while(guard, timeout, |s| !s.in_read)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.in_read
        }
    }

    impl TransportCanceller for StubCanceller {
        fn cancel(&self) {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.cancelled = true;
            self.cvar.notify_all();
        }
    }

    struct BlockingStubReader {
        canceller: Arc<StubCanceller>,
    }

    impl BlockingStubReader {
        fn new(canceller: Arc<StubCanceller>) -> Self {
            Self { canceller }
        }
    }

    impl TransportReader for BlockingStubReader {
        fn read_chunk(&mut self, _buf: &mut [u8]) -> Result<usize, TransportError> {
            let mut guard = self
                .canceller
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.in_read = true;
            self.canceller.cvar.notify_all();

            let (guard, timeout_res) = self
                .canceller
                .cvar
                .wait_timeout_while(guard, Duration::from_secs(2), |s| !s.cancelled)
                .unwrap_or_else(std::sync::PoisonError::into_inner);

            if timeout_res.timed_out() && !guard.cancelled {
                return Err(TransportError::Io(
                    "timed out waiting for cross-thread cancellation".to_string(),
                ));
            }

            Err(TransportError::Disconnected(
                "read cancelled by supervisor".to_string(),
            ))
        }

        fn cancel(&self) {
            self.canceller.cancel();
        }

        fn canceller(&self) -> Arc<dyn TransportCanceller> {
            Arc::clone(&self.canceller) as Arc<dyn TransportCanceller>
        }
    }

    #[test]
    fn test_trait_object_safety_and_thread_bounds() {
        assert_send::<Box<dyn TransportReader>>();
        assert_send::<Box<dyn TransportWriter>>();
        assert_send::<Arc<dyn TransportCanceller>>();
        assert_sync::<Arc<dyn TransportCanceller>>();
        assert_send::<Arc<dyn SerialControl>>();
        assert_sync::<Arc<dyn SerialControl>>();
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

    #[test]
    fn test_cross_thread_cancel_while_reader_exclusively_borrowed() {
        let raw_canceller = Arc::new(StubCanceller::new());
        let mut reader: Box<dyn TransportReader> =
            Box::new(BlockingStubReader::new(Arc::clone(&raw_canceller)));

        // Supervisor extracts a Send + Sync canceller handle before moving reader to I/O thread
        let canceller: Arc<dyn TransportCanceller> = reader.canceller();

        let reader_handle = std::thread::spawn(move || {
            let mut buf = [0u8; 64];
            reader.read_chunk(&mut buf)
        });

        assert!(
            raw_canceller.wait_until_reader_entered(Duration::from_secs(2)),
            "reader thread failed to enter blocking read_chunk"
        );

        // Trigger cancellation across threads while reader_handle holds `&mut *reader`
        canceller.cancel();

        let read_result = reader_handle.join().expect("reader thread panicked");
        assert_eq!(
            read_result,
            Err(TransportError::Disconnected(
                "read cancelled by supervisor".to_string()
            ))
        );
    }
}
