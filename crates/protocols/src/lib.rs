//! Streaming protocol codecs (FireWater, JustFloat, custom binary frames) for BaudCraft.

pub mod checksum;
pub mod firewater;
pub mod frame_encoder;
pub mod justfloat;
pub mod template_codec;

pub use baudcraft_core::{DecodedEvent, ProtocolCodec, ProtocolKind, ProtocolTemplate};
pub use checksum::{
    checksum_matches, compute_checksum, crc16_ccitt, crc16_modbus, sum8, verify_checksum, xor8,
};
pub use firewater::FireWaterCodec;
pub use frame_encoder::{
    DEFAULT_COALESCE_TIMESTAMP_STEP_MS, EncodedFramePreview, FaultInjection,
    MAX_COALESCE_STICKY_COUNT, MIN_COALESCE_STICKY_COUNT, SignalWaveformKind, TemplateEncodeInput,
    deterministic_noise, encode_coalesced_template_frames, encode_firewater_line,
    encode_justfloat_frame, encode_template_frame, evaluate_signal,
};
pub use justfloat::{JUSTFLOAT_TAIL, JustFloatCodec};
pub use template_codec::TemplateCodec;

/// Maximum buffered remainder bytes retained across streaming chunks before forced resync (64 KiB).
pub const MAX_REMAINDER_BYTES: usize = 64 * 1024;

/// Default outlier guard threshold (`|v| <= 1e12`) preventing garbled frames from exploding plot Y-axes.
pub const DEFAULT_MAX_ABS_VALUE: f64 = 1e12;

/// Creates a boxed [`ProtocolCodec`] instance for the requested [`ProtocolKind`].
///
/// - [`ProtocolKind::Raw`] returns `None` (bypass).
/// - [`ProtocolKind::CustomTemplate`] returns a decoder configured with
///   [`ProtocolTemplate::generic_binary_example`].
#[must_use]
pub fn create_codec(kind: ProtocolKind) -> Option<Box<dyn ProtocolCodec>> {
    match kind {
        ProtocolKind::Raw => None,
        ProtocolKind::FireWater => Some(Box::new(FireWaterCodec::default())),
        ProtocolKind::JustFloat => Some(Box::new(JustFloatCodec::default())),
        ProtocolKind::CustomTemplate => Some(Box::new(TemplateCodec::generic_binary_example())),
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
            None => Ok(Some(Box::new(TemplateCodec::generic_binary_example()))),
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

        // CustomTemplate defaults to built-in generic binary telemetry example decoder
        let mut custom = create_codec(ProtocolKind::CustomTemplate)
            .expect("CustomTemplate factory must return default generic example codec");
        let tpl = ProtocolTemplate::generic_binary_example();
        let encoded = encode_template_frame(
            &tpl,
            &TemplateEncodeInput {
                field_values: vec![
                    ("节点地址".to_string(), 1.0),
                    ("通道 1".to_string(), 12.34),
                    ("通道 2".to_string(), -5.67),
                ],
                seq: Some(1),
                device_ts_ms: Some(100),
                ..TemplateEncodeInput::default()
            },
        )
        .expect("encode generic example frame");
        out.clear();
        custom.decode(&encoded.wire_bytes, 300, &mut out);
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

        let valid_tpl = ProtocolTemplate::generic_binary_example();
        let mut codec =
            try_create_codec_with_template(ProtocolKind::CustomTemplate, Some(valid_tpl.clone()))
                .expect("valid template ok")
                .expect("codec present");
        let encoded = encode_template_frame(
            &valid_tpl,
            &TemplateEncodeInput {
                seq: Some(2),
                ..TemplateEncodeInput::default()
            },
        )
        .expect("encode generic example frame");
        let mut out = Vec::new();
        codec.decode(&encoded.wire_bytes, 50, &mut out);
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
