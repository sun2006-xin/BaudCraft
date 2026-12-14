//! Streaming protocol codecs (FireWater, JustFloat, custom binary frames) for BaudCraft.

pub mod firewater;
pub mod justfloat;

pub use baudcraft_core::{DecodedEvent, ProtocolCodec, ProtocolKind};
pub use firewater::FireWaterCodec;
pub use justfloat::{JUSTFLOAT_TAIL, JustFloatCodec};

/// Maximum buffered remainder bytes retained across streaming chunks before forced resync (64 KiB).
pub const MAX_REMAINDER_BYTES: usize = 64 * 1024;

/// Default outlier guard threshold (`|v| <= 1e12`) preventing garbled frames from exploding plot Y-axes.
pub const DEFAULT_MAX_ABS_VALUE: f64 = 1e12;

/// Creates a boxed [`ProtocolCodec`] instance for the requested [`ProtocolKind`].
///
/// Returns `None` for [`ProtocolKind::Raw`] (bypass) and [`ProtocolKind::CustomTemplate`]
/// (which requires an explicit [`baudcraft_core::ProtocolTemplate`] definition).
#[must_use]
pub fn create_codec(kind: ProtocolKind) -> Option<Box<dyn ProtocolCodec>> {
    match kind {
        ProtocolKind::Raw | ProtocolKind::CustomTemplate => None,
        ProtocolKind::FireWater => Some(Box::new(FireWaterCodec::default())),
        ProtocolKind::JustFloat => Some(Box::new(JustFloatCodec::default())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_create_codec_factory_dispatches_all_protocol_kinds() {
        assert!(create_codec(ProtocolKind::Raw).is_none());

        let mut fw = create_codec(ProtocolKind::FireWater)
            .expect("FireWater factory must return a codec instance");
        let mut out = Vec::new();
        fw.decode(b"1.0,2.0\n", 100, &mut out);
        assert!(out.iter().any(|e| matches!(
            e,
            DecodedEvent::WaveformBatch { timestamp_ns: 100, channels } if channels == &vec![1.0, 2.0]
        )));

        let mut jf = create_codec(ProtocolKind::JustFloat)
            .expect("JustFloat factory must return a codec instance");
        out.clear();
        let mut frame = Vec::new();
        frame.extend_from_slice(&3.25f32.to_le_bytes());
        frame.extend_from_slice(&JUSTFLOAT_TAIL);
        jf.decode(&frame, 200, &mut out);
        assert!(out.iter().any(|e| matches!(
            e,
            DecodedEvent::WaveformBatch { timestamp_ns: 200, channels } if channels == &vec![3.25]
        )));
    }
}
