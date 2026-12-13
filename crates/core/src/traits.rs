use std::sync::Arc;

use crate::types::{DecodedEvent, ReplayProgress, TransportError};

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

    /// Optional acquisition timestamp (nanoseconds) for the most recently read chunk.
    ///
    /// Real-time transports return `None` (session engine stamps current wall clock);
    /// `ReplayTransport` returns `Some(recorded_offset_ns)` so downstream waveforms preserve
    /// original acquisition timing independently of playback speed.
    fn last_chunk_timestamp_ns(&self) -> Option<u64> {
        None
    }
}

pub trait TransportWriter: Send {
    fn write_all(&mut self, data: &[u8]) -> Result<(), TransportError>;
}

pub trait SerialControl: Send + Sync {
    fn set_dtr(&self, level: bool) -> Result<(), TransportError>;
    fn set_rts(&self, level: bool) -> Result<(), TransportError>;
    fn set_baud_rate(&self, baud: u32) -> Result<(), TransportError>;
}

/// Thread-safe playback controller for recorded transport streams.
pub trait ReplayControl: Send + Sync {
    fn play(&self);
    fn pause(&self);
    fn is_playing(&self) -> bool;
    fn set_speed(&self, multiplier: f64) -> Result<(), TransportError>;
    fn speed(&self) -> f64;
    fn seek_ratio(&self, ratio: f64) -> Result<(), TransportError>;
    fn set_loop_enabled(&self, enabled: bool);
    fn progress(&self) -> ReplayProgress;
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
        assert_send::<Arc<dyn ReplayControl>>();
        assert_sync::<Arc<dyn ReplayControl>>();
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

    struct TimestampedStubReader {
        canceller: Arc<StubCanceller>,
        last_ts_ns: Option<u64>,
    }

    impl TransportReader for TimestampedStubReader {
        fn read_chunk(&mut self, buf: &mut [u8]) -> Result<usize, TransportError> {
            if buf.is_empty() {
                return Ok(0);
            }
            buf[0] = 0xAA;
            self.last_ts_ns = Some(42_000_000);
            Ok(1)
        }

        fn cancel(&self) {
            self.canceller.cancel();
        }

        fn canceller(&self) -> Arc<dyn TransportCanceller> {
            Arc::clone(&self.canceller) as Arc<dyn TransportCanceller>
        }

        fn last_chunk_timestamp_ns(&self) -> Option<u64> {
            self.last_ts_ns
        }
    }

    struct StubReplayControl {
        state: Mutex<ReplayProgress>,
    }

    impl ReplayControl for StubReplayControl {
        fn play(&self) {
            self.state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .playing = true;
        }

        fn pause(&self) {
            self.state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .playing = false;
        }

        fn is_playing(&self) -> bool {
            self.state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .playing
        }

        fn set_speed(&self, multiplier: f64) -> Result<(), TransportError> {
            if !multiplier.is_finite() || multiplier <= 0.0 {
                return Err(TransportError::Io("invalid speed".to_string()));
            }
            self.state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .speed = multiplier;
            Ok(())
        }

        fn speed(&self) -> f64 {
            self.state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .speed
        }

        fn seek_ratio(&self, ratio: f64) -> Result<(), TransportError> {
            if !ratio.is_finite() || !(0.0..=1.0).contains(&ratio) {
                return Err(TransportError::Io("invalid seek ratio".to_string()));
            }
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                clippy::cast_precision_loss
            )]
            {
                guard.current_index = ((guard.total_records as f64) * ratio).round() as usize;
            }
            Ok(())
        }

        fn set_loop_enabled(&self, enabled: bool) {
            self.state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .loop_enabled = enabled;
        }

        fn progress(&self) -> ReplayProgress {
            *self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        }
    }

    #[test]
    fn test_reader_timestamp_default_and_replay_control_dynamic_dispatch() {
        let default_reader = BlockingStubReader::new(Arc::new(StubCanceller::new()));
        assert_eq!(default_reader.last_chunk_timestamp_ns(), None);

        let mut replay_reader: Box<dyn TransportReader> = Box::new(TimestampedStubReader {
            canceller: Arc::new(StubCanceller::new()),
            last_ts_ns: None,
        });
        assert_eq!(replay_reader.last_chunk_timestamp_ns(), None);
        let mut buf = [0u8; 8];
        assert_eq!(replay_reader.read_chunk(&mut buf), Ok(1));
        assert_eq!(replay_reader.last_chunk_timestamp_ns(), Some(42_000_000));

        let ctrl: Arc<dyn ReplayControl> = Arc::new(StubReplayControl {
            state: Mutex::new(ReplayProgress {
                total_records: 10,
                ..ReplayProgress::default()
            }),
        });
        assert!(!ctrl.is_playing());
        ctrl.play();
        assert!(ctrl.is_playing());
        ctrl.set_speed(2.0).expect("set speed");
        assert!((ctrl.speed() - 2.0).abs() < 1e-12);
        ctrl.seek_ratio(0.5).expect("seek ratio");
        ctrl.set_loop_enabled(true);
        let progress = ctrl.progress();
        assert_eq!(progress.current_index, 5);
        assert!(progress.loop_enabled);
        assert!((progress.ratio() - 0.5).abs() < 1e-12);
        ctrl.pause();
        assert!(!ctrl.is_playing());
    }
}
