//! Streaming protocol codecs (FireWater, JustFloat, custom binary frames) for BaudCraft.

pub mod checksum;
pub mod firewater;
pub mod justfloat;
pub mod template_codec;

pub use baudcraft_core::{DecodedEvent, ProtocolCodec, ProtocolKind, ProtocolTemplate};
pub use checksum::{checksum_matches, crc16_ccitt, crc16_modbus, sum8, verify_checksum, xor8};
pub use firewater::FireWaterCodec;
pub use justfloat::{JUSTFLOAT_TAIL, JustFloatCodec};
pub use template_codec::TemplateCodec;

/// Maximum buffered remainder bytes retained across streaming chunks before forced resync (64 KiB).
pub const MAX_REMAINDER_BYTES: usize = 64 * 1024;

/// Default outlier guard threshold (`|v| <= 1e12`) preventing garbled frames from exploding plot Y-axes.
pub const DEFAULT_MAX_ABS_VALUE: f64 = 1e12;

/// Creates a boxed [`ProtocolCodec`] instance for the requested [`ProtocolKind`].
///
/// - [`ProtocolKind::Raw`] returns `None` (bypass).
/// - [`ProtocolKind::CustomTemplate`] returns the built-in `AutoLink v2.2.0` GrainSilo probe
///   decoder.
#[must_use]
pub fn create_codec(kind: ProtocolKind) -> Option<Box<dyn ProtocolCodec>> {
    match kind {
        ProtocolKind::Raw => None,
        ProtocolKind::FireWater => Some(Box::new(FireWaterCodec::default())),
        ProtocolKind::JustFloat => Some(Box::new(JustFloatCodec::default())),
        ProtocolKind::CustomTemplate => Some(Box::new(TemplateCodec::autolink_v22_grainsilo())),
    }
}

/// Fallible factory creating a boxed [`ProtocolCodec`] with an optional custom
/// [`ProtocolTemplate`].
///
/// Propagates template validation errors instead of silently ignoring malformed configurations.
pub fn try_create_codec_with_template(
    kind: ProtocolKind,
    template: Option<ProtocolTemplate>,
) -> Result<Option<Box<dyn ProtocolCodec>>, String> {
    match kind {
        ProtocolKind::Raw => Ok(None),
        ProtocolKind::FireWater => Ok(Some(Box::new(FireWaterCodec::default()))),
        ProtocolKind::JustFloat => Ok(Some(Box::new(JustFloatCodec::default()))),
        ProtocolKind::CustomTemplate => match template {
            Some(tpl) => Ok(Some(Box::new(TemplateCodec::new(tpl)?))),
            None => Ok(Some(Box::new(TemplateCodec::autolink_v22_grainsilo()))),
        },
    }
}

/// Convenience factory creating a boxed [`ProtocolCodec`] with an optional custom
/// [`ProtocolTemplate`], returning `None` if validation fails.
///
/// Prefer [`try_create_codec_with_template`] when callers need explicit error reporting.
#[must_use]
pub fn create_codec_with_template(
    kind: ProtocolKind,
    template: Option<ProtocolTemplate>,
) -> Option<Box<dyn ProtocolCodec>> {
    try_create_codec_with_template(kind, template)
        .ok()
        .flatten()
}

#[cfg(test)]
mod tests {
    use baudcraft_core::build_grainsilo_demo_records;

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

        // CustomTemplate defaults to built-in AutoLink v2.2.0 GrainSilo probe decoder
        let mut custom = create_codec(ProtocolKind::CustomTemplate)
            .expect("CustomTemplate factory must return default AutoLink codec");
        let demo = build_grainsilo_demo_records();
        out.clear();
        custom.decode(&demo[0].data, demo[0].offset_ns, &mut out);
        assert!(out.iter().any(|e| matches!(
            e,
            DecodedEvent::StructuredFrame(rec) if rec.checksum_ok == Some(true) && rec.seq == Some(1)
        )));
    }

    #[test]
    fn test_try_create_codec_with_template_valid_and_invalid() {
        assert!(
            try_create_codec_with_template(ProtocolKind::Raw, None)
                .expect("raw ok")
                .is_none()
        );

        let valid_tpl = ProtocolTemplate::autolink_v22_grainsilo_probe();
        let mut codec =
            try_create_codec_with_template(ProtocolKind::CustomTemplate, Some(valid_tpl.clone()))
                .expect("valid template ok")
                .expect("codec present");
        let demo = build_grainsilo_demo_records();
        let mut out = Vec::new();
        codec.decode(&demo[0].data, 50, &mut out);
        assert!(
            out.iter()
                .any(|e| matches!(e, DecodedEvent::StructuredFrame(_)))
        );

        // Invalid template must return Err instead of silently swallowing
        let mut invalid_tpl = valid_tpl;
        invalid_tpl.name = "  ".to_string();
        assert!(
            try_create_codec_with_template(ProtocolKind::CustomTemplate, Some(invalid_tpl.clone()))
                .is_err()
        );
        assert!(
            create_codec_with_template(ProtocolKind::CustomTemplate, Some(invalid_tpl)).is_none()
        );
    }
}
