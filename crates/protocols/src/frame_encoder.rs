//! Symmetric protocol frame encoder, fault injector, and FireWater/JustFloat helpers.
//!
//! Enables BaudCraft's built-in serial simulator and diagnostic test suites to synthesize real
//! wire-format streams from any user-defined [`ProtocolTemplate`] without duplicating framing or
//! checksum logic.

use std::fmt::Write as _;

use baudcraft_core::{
    ByteEndian, ChecksumKind, FieldDataType, FieldRole, FrameLengthMode, LengthFieldWidth,
    MAX_WAVEFORM_CHANNELS, ProtocolTemplate, TemplateField,
};

use crate::checksum::{crc16_ccitt, crc16_modbus, sum8, xor8};
use crate::justfloat::JUSTFLOAT_TAIL;

/// Fault injection mode applied when generating simulated wire bytes.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum FaultInjection {
    #[default]
    None,
    /// Advance the encoded sequence number by `skip_count` on top of `input.seq` (subject to
    /// `template.seq_modulus`), simulating `skip_count` dropped frames.
    SkipSequence(u64),
    /// Flip bits (`^= 0xFF`) in the trailing checksum byte (or last payload byte if
    /// [`ChecksumKind::None`]).
    CorruptChecksum,
    /// Prepend arbitrary noise bytes before the valid frame (tests streaming resync).
    PrependNoise(Vec<u8>),
    /// Truncate `drop_tail_bytes` from the end of the encoded frame (tests incomplete frame
    /// handling).
    TruncateTail(usize),
}

/// Input parameters for encoding a single structured binary frame from a [`ProtocolTemplate`].
#[derive(Debug, Clone, Default)]
pub struct TemplateEncodeInput {
    /// Field physical values keyed by [`TemplateField::name`] (missing fields default to `0.0`).
    pub field_values: Vec<(String, f64)>,
    /// Optional explicit raw byte overrides (applied in the non-checksum region).
    pub raw_byte_overrides: Vec<(usize, u8)>,
    /// Optional sequence value applied to the [`FieldRole::Sequence`] field.
    pub seq: Option<u64>,
    /// Optional device timestamp (ms) applied to the [`FieldRole::DeviceTimestampMs`] field.
    pub device_ts_ms: Option<u64>,
    /// Optional fault injection applied when producing `wire_bytes`.
    pub fault: FaultInjection,
}

/// Result of encoding a single template frame, exposing both clean and fault-injected wire bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedFramePreview {
    /// Exact bytes that will be injected onto the simulated wire (with fault applied).
    pub wire_bytes: Vec<u8>,
    /// Clean valid frame bytes before checksum corruption / noise / truncation.
    pub clean_bytes: Vec<u8>,
    /// Human-readable checksum summary (e.g. `"CRC16-Modbus(LE) = 0x4B37"`).
    pub checksum_detail: String,
    /// Non-fatal clamping or skipped-field warnings for immediate user feedback.
    pub warnings: Vec<String>,
}

/// Encodes a single binary protocol frame matching `template` and applies any requested
/// [`FaultInjection`].
///
/// # Sequence & Fault Conventions
/// - For fields with [`FieldRole::Sequence`], `input.seq` takes precedence over `field_values`.
/// - [`FaultInjection::SkipSequence(k)`] adds `k` to the base sequence value and applies
///   `template.seq_modulus` (if configured) before writing the wire bytes.
pub fn encode_template_frame(
    template: &ProtocolTemplate,
    input: &TemplateEncodeInput,
) -> Result<EncodedFramePreview, String> {
    template.validate()?;

    let checksum_len = template.checksum.byte_len();
    let min_frame_len = template.min_frame_len();
    let max_frame_len = template.max_frame_len();
    let max_data_end = max_frame_len.saturating_sub(checksum_len);
    let min_data_end = min_frame_len.saturating_sub(checksum_len);

    let mut warnings = Vec::new();
    let mut staging = vec![0u8; max_data_end];
    let mut explicit = vec![false; max_data_end];
    let mut raw_override_mask = vec![false; max_data_end];
    let mut auto_cond_mask = vec![false; max_data_end];

    // Seed header into staging buffer.
    let header_len = template.header.len();
    staging[..header_len].copy_from_slice(&template.header);

    // Track length-field byte range (if any) so auto-condition population never corrupts it.
    let len_range = match template.length_mode {
        FrameLengthMode::Fixed { .. } => None,
        FrameLengthMode::LengthField { offset, width, .. } => {
            Some(offset..offset.saturating_add(width.byte_len()))
        }
    };

    // Pass 1: Apply explicit raw byte overrides within the maximum non-checksum region.
    let mut required_data_end = min_data_end;
    for &(offset, val) in &input.raw_byte_overrides {
        if offset >= max_data_end {
            warnings.push(format!(
                "忽略越界或落入校验区的原始字节覆盖：偏移 {offset} >= 非校验区上限 {max_data_end}"
            ));
            continue;
        }
        staging[offset] = val;
        explicit[offset] = true;
        raw_override_mask[offset] = true;
        required_data_end = required_data_end.max(offset.saturating_add(1));
    }

    // Pass 2: Pre-evaluate unconditional fields that have explicit inputs so condition bytes
    // driven by fields like `功能码` (MsgType) are visible before resolving conditional fields.
    for field in &template.fields {
        if field.when_byte_eq.is_some() {
            continue;
        }
        if let Some(phys) = resolve_explicit_field_phys(field, template, input)? {
            let mut tmp_warnings = Vec::new();
            let encoded_bytes = encode_field_bytes(field, phys, &mut tmp_warnings)?;
            let end = field.offset.saturating_add(encoded_bytes.len());
            if end <= max_data_end {
                staging[field.offset..end].copy_from_slice(&encoded_bytes);
                for flag in &mut explicit[field.offset..end] {
                    *flag = true;
                }
            }
        }
    }

    // Pass 3: Auto-populate condition bytes for explicitly supplied conditional fields whenever
    // the condition byte has not already been explicitly fixed by overrides or earlier fields.
    for field in &template.fields {
        let Some((cond_off, cond_val)) = field.when_byte_eq else {
            continue;
        };
        if resolve_explicit_field_phys(field, template, input)?.is_none() {
            continue;
        }
        if cond_off >= max_data_end {
            continue;
        }
        if staging[cond_off] == cond_val {
            continue;
        }
        let overlaps_len = len_range
            .as_ref()
            .is_some_and(|range| range.contains(&cond_off));
        if !explicit[cond_off] && cond_off >= header_len && !overlaps_len {
            staging[cond_off] = cond_val;
            explicit[cond_off] = true;
            auto_cond_mask[cond_off] = true;
            required_data_end = required_data_end.max(cond_off.saturating_add(1));
        }
    }

    // Pass 4: Determine active fields and compute required non-checksum frame end.
    let mut active_fields = Vec::with_capacity(template.fields.len());
    for field in &template.fields {
        if let Some((cond_off, cond_val)) = field.when_byte_eq
            && (cond_off >= max_data_end || staging[cond_off] != cond_val)
        {
            if resolve_explicit_field_phys(field, template, input)?.is_some() {
                let actual = staging.get(cond_off).copied().unwrap_or(0);
                warnings.push(format!(
                    "跳过条件字段 '{}'：条件字节 [{cond_off}] = 0x{actual:02X} != 0x{cond_val:02X}",
                    field.name
                ));
            }
            active_fields.push(false);
            continue;
        }
        let field_end = field.offset.saturating_add(field.data_type.byte_len());
        required_data_end = required_data_end.max(field_end);
        active_fields.push(true);
    }

    // Determine final frame length and payload length.
    let (total_len, payload_len_opt) = match template.length_mode {
        FrameLengthMode::Fixed { total_bytes } => (total_bytes, None),
        FrameLengthMode::LengthField {
            extra_bytes,
            max_payload,
            ..
        } => {
            let base_data_len = extra_bytes.saturating_sub(checksum_len);
            let payload_len = required_data_end.saturating_sub(base_data_len);
            if payload_len > max_payload {
                return Err(format!(
                    "计算所得载荷长度 {payload_len} 字节超过模板允许上限 {max_payload} 字节"
                ));
            }
            let total = extra_bytes
                .checked_add(payload_len)
                .ok_or_else(|| "模板总帧长计算溢出".to_string())?;
            if total < min_frame_len || total > max_frame_len {
                return Err(format!(
                    "计算所得总帧长 {total} 字节超出模板范围 ({min_frame_len}..={max_frame_len})"
                ));
            }
            (total, Some(payload_len))
        }
    };

    let data_end = total_len.saturating_sub(checksum_len);
    let mut buf = vec![0u8; total_len];

    // Write header.
    buf[..header_len].copy_from_slice(&template.header);

    // Apply raw byte overrides inside final non-checksum region.
    for &(offset, val) in &input.raw_byte_overrides {
        if offset < data_end {
            buf[offset] = val;
        }
    }

    // Apply any auto-populated condition bytes.
    for offset in 0..data_end {
        if auto_cond_mask[offset] {
            buf[offset] = staging[offset];
        }
    }

    // Write active fields.
    for (field, &is_active) in template.fields.iter().zip(active_fields.iter()) {
        if !is_active {
            continue;
        }
        let field_len = field.data_type.byte_len();
        let field_end = field.offset.saturating_add(field_len);
        if field_end > data_end {
            warnings.push(format!(
                "跳过越界字段 '{}' ({}..{} 超出数据区 {data_end})",
                field.name, field.offset, field_end
            ));
            continue;
        }

        let explicit_phys = resolve_explicit_field_phys(field, template, input)?;
        let phys = match explicit_phys {
            Some(v) => v,
            None => {
                // If caller set raw byte overrides or an auto-populated condition byte inside
                // this field's byte range without supplying a field value, preserve those bytes
                // instead of clobbering them with default 0.0.
                let protected = (field.offset..field_end)
                    .any(|idx| raw_override_mask[idx] || auto_cond_mask[idx]);
                if protected {
                    continue;
                }
                0.0
            }
        };

        let encoded_bytes = encode_field_bytes(field, phys, &mut warnings)?;
        buf[field.offset..field_end].copy_from_slice(&encoded_bytes);
    }

    // Backfill variable length field automatically.
    if let (
        FrameLengthMode::LengthField {
            offset,
            width,
            endian,
            ..
        },
        Some(payload_len),
    ) = (&template.length_mode, payload_len_opt)
    {
        match width {
            LengthFieldWidth::U8 => {
                let len_u8 = u8::try_from(payload_len).map_err(|_| {
                    format!("载荷长度 {payload_len} 超出 U8 长度字段范围 (0..=255)")
                })?;
                buf[*offset] = len_u8;
            }
            LengthFieldWidth::U16 => {
                let len_u16 = u16::try_from(payload_len).map_err(|_| {
                    format!("载荷长度 {payload_len} 超出 U16 长度字段范围 (0..=65535)")
                })?;
                let bytes = match endian {
                    ByteEndian::Big => len_u16.to_be_bytes(),
                    ByteEndian::Little => len_u16.to_le_bytes(),
                };
                buf[*offset..offset.saturating_add(2)].copy_from_slice(&bytes);
            }
        }
    }

    // Compute and write trailing checksum.
    let mut checksum_detail = write_checksum(template.checksum, &mut buf, data_end);
    let clean_bytes = buf;

    // Apply requested fault injection to derive wire_bytes.
    let wire_bytes = match &input.fault {
        FaultInjection::None | FaultInjection::SkipSequence(_) => clean_bytes.clone(),
        FaultInjection::CorruptChecksum => {
            let mut corrupted = clean_bytes.clone();
            if let Some(last) = corrupted.last_mut() {
                *last ^= 0xFF;
            }
            checksum_detail.push_str(" (已故意破坏校验)");
            corrupted
        }
        FaultInjection::PrependNoise(noise) => {
            let mut noisy = Vec::with_capacity(noise.len().saturating_add(clean_bytes.len()));
            noisy.extend_from_slice(noise);
            noisy.extend_from_slice(&clean_bytes);
            noisy
        }
        FaultInjection::TruncateTail(drop_tail) => {
            let keep = clean_bytes.len().saturating_sub(*drop_tail);
            clean_bytes[..keep].to_vec()
        }
    };

    Ok(EncodedFramePreview {
        wire_bytes,
        clean_bytes,
        checksum_detail,
        warnings,
    })
}

fn find_field_value(field_values: &[(String, f64)], name: &str) -> Option<f64> {
    field_values
        .iter()
        .rev()
        .find_map(|(k, v)| (k == name).then_some(*v))
}

#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]
fn resolve_explicit_field_phys(
    field: &TemplateField,
    template: &ProtocolTemplate,
    input: &TemplateEncodeInput,
) -> Result<Option<f64>, String> {
    match field.role {
        FieldRole::Sequence => {
            let skip = match input.fault {
                FaultInjection::SkipSequence(k) => k,
                _ => 0,
            };
            let base_opt = if let Some(seq) = input.seq {
                Some(seq)
            } else if let Some(v) = find_field_value(&input.field_values, &field.name) {
                if !v.is_finite() {
                    return Err(format!("序号字段 '{}' 的输入值 {v} 非有限数值", field.name));
                }
                if v >= 0.0 && v <= (u64::MAX as f64) {
                    Some(v.round() as u64)
                } else {
                    return Ok(Some(v + (skip as f64)));
                }
            } else if skip > 0 {
                Some(0)
            } else {
                None
            };

            let Some(base) = base_opt else {
                return Ok(None);
            };
            let effective = if let Some(modulus) = template.seq_modulus {
                ((base % modulus).saturating_add(skip % modulus)) % modulus
            } else {
                base.saturating_add(skip)
            };
            Ok(Some(effective as f64))
        }
        FieldRole::DeviceTimestampMs => {
            if let Some(ts_ms) = input.device_ts_ms {
                return Ok(Some(ts_ms as f64));
            }
            if let Some(v) = find_field_value(&input.field_values, &field.name) {
                if !v.is_finite() {
                    return Err(format!(
                        "设备时间字段 '{}' 的输入值 {v} 非有限数值",
                        field.name
                    ));
                }
                return Ok(Some(v));
            }
            Ok(None)
        }
        FieldRole::NodeId | FieldRole::MsgType | FieldRole::PlotChannel | FieldRole::Field => {
            if let Some(v) = find_field_value(&input.field_values, &field.name) {
                if !v.is_finite() {
                    return Err(format!("字段 '{}' 的物理值 {v} 非有限数值", field.name));
                }
                return Ok(Some(v));
            }
            Ok(None)
        }
    }
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn encode_field_bytes(
    field: &TemplateField,
    phys: f64,
    warnings: &mut Vec<String>,
) -> Result<Vec<u8>, String> {
    if !phys.is_finite() {
        return Err(format!("字段 '{}' 的物理值 {phys} 非有限数值", field.name));
    }
    let raw_f64 = (phys - field.bias) / field.scale;
    if !raw_f64.is_finite() {
        return Err(format!(
            "字段 '{}' 反缩放原始值非有限数值 (phys={phys}, scale={}, bias={})",
            field.name, field.scale, field.bias
        ));
    }

    let bytes = match field.data_type {
        FieldDataType::U8 => {
            let clamped = clamp_int_f64(field, raw_f64, 0.0, f64::from(u8::MAX), warnings);
            vec![clamped as u8]
        }
        FieldDataType::I8 => {
            let clamped = clamp_int_f64(
                field,
                raw_f64,
                f64::from(i8::MIN),
                f64::from(i8::MAX),
                warnings,
            );
            (clamped as i8).to_be_bytes().to_vec()
        }
        FieldDataType::U16 => {
            let clamped = clamp_int_f64(field, raw_f64, 0.0, f64::from(u16::MAX), warnings);
            let v = clamped as u16;
            match field.endian {
                ByteEndian::Big => v.to_be_bytes().to_vec(),
                ByteEndian::Little => v.to_le_bytes().to_vec(),
            }
        }
        FieldDataType::I16 => {
            let clamped = clamp_int_f64(
                field,
                raw_f64,
                f64::from(i16::MIN),
                f64::from(i16::MAX),
                warnings,
            );
            let v = clamped as i16;
            match field.endian {
                ByteEndian::Big => v.to_be_bytes().to_vec(),
                ByteEndian::Little => v.to_le_bytes().to_vec(),
            }
        }
        FieldDataType::U32 => {
            let clamped = clamp_int_f64(field, raw_f64, 0.0, f64::from(u32::MAX), warnings);
            let v = clamped as u32;
            match field.endian {
                ByteEndian::Big => v.to_be_bytes().to_vec(),
                ByteEndian::Little => v.to_le_bytes().to_vec(),
            }
        }
        FieldDataType::I32 => {
            let clamped = clamp_int_f64(
                field,
                raw_f64,
                f64::from(i32::MIN),
                f64::from(i32::MAX),
                warnings,
            );
            let v = clamped as i32;
            match field.endian {
                ByteEndian::Big => v.to_be_bytes().to_vec(),
                ByteEndian::Little => v.to_le_bytes().to_vec(),
            }
        }
        FieldDataType::F32 => {
            let mut v = raw_f64 as f32;
            if !v.is_finite() {
                v = if raw_f64.is_sign_negative() {
                    f32::MIN
                } else {
                    f32::MAX
                };
                warnings.push(format!(
                    "字段 '{}' 原始值 {raw_f64} 超出 F32 范围，已钳位至 {v}",
                    field.name
                ));
            }
            match field.endian {
                ByteEndian::Big => v.to_be_bytes().to_vec(),
                ByteEndian::Little => v.to_le_bytes().to_vec(),
            }
        }
        FieldDataType::F64 => match field.endian {
            ByteEndian::Big => raw_f64.to_be_bytes().to_vec(),
            ByteEndian::Little => raw_f64.to_le_bytes().to_vec(),
        },
    };

    Ok(bytes)
}

fn clamp_int_f64(
    field: &TemplateField,
    raw_f64: f64,
    min: f64,
    max: f64,
    warnings: &mut Vec<String>,
) -> f64 {
    let rounded = raw_f64.round();
    if rounded < min {
        warnings.push(format!(
            "字段 '{}' 原始值 {rounded} 低于 {:?} 下限 {min}，已钳位",
            field.name, field.data_type
        ));
        min
    } else if rounded > max {
        warnings.push(format!(
            "字段 '{}' 原始值 {rounded} 高于 {:?} 上限 {max}，已钳位",
            field.name, field.data_type
        ));
        max
    } else {
        rounded
    }
}

fn write_checksum(kind: ChecksumKind, buf: &mut [u8], data_end: usize) -> String {
    let (body, tail) = buf.split_at_mut(data_end);
    match kind {
        ChecksumKind::None => "无校验".to_string(),
        ChecksumKind::Sum8 => {
            let val = sum8(body);
            if let Some(slot) = tail.first_mut() {
                *slot = val;
            }
            format!("Sum8 = 0x{val:02X}")
        }
        ChecksumKind::Xor8 => {
            let val = xor8(body);
            if let Some(slot) = tail.first_mut() {
                *slot = val;
            }
            format!("Xor8 = 0x{val:02X}")
        }
        ChecksumKind::Crc16ModbusLe => {
            let val = crc16_modbus(body);
            if tail.len() >= 2 {
                tail[..2].copy_from_slice(&val.to_le_bytes());
            }
            format!("CRC16-Modbus(LE) = 0x{val:04X}")
        }
        ChecksumKind::Crc16ModbusBe => {
            let val = crc16_modbus(body);
            if tail.len() >= 2 {
                tail[..2].copy_from_slice(&val.to_be_bytes());
            }
            format!("CRC16-Modbus(BE) = 0x{val:04X}")
        }
        ChecksumKind::Crc16CcittBe => {
            let val = crc16_ccitt(body);
            if tail.len() >= 2 {
                tail[..2].copy_from_slice(&val.to_be_bytes());
            }
            format!("CRC16-CCITT(BE) = 0x{val:04X}")
        }
    }
}

/// Encodes a FireWater ASCII CSV line (`"[prefix:]v0,v1,...\n"`).
pub fn encode_firewater_line(channels: &[f64], prefix: Option<&str>) -> Result<Vec<u8>, String> {
    if channels.is_empty() {
        return Err("FireWater 编码失败：通道列表不能为空".to_string());
    }
    if channels.len() > MAX_WAVEFORM_CHANNELS {
        return Err(format!(
            "FireWater 编码失败：通道数 {} 超过上限 {MAX_WAVEFORM_CHANNELS}",
            channels.len()
        ));
    }

    let mut line = String::with_capacity(channels.len().saturating_mul(10).saturating_add(16));
    if let Some(raw_prefix) = prefix {
        let trimmed = raw_prefix.trim();
        if !trimmed.is_empty() {
            if trimmed.contains([':', '\n', '\r']) {
                return Err(format!(
                    "FireWater 编码失败：前缀 \"{trimmed}\" 不能包含 ':' 或换行符"
                ));
            }
            line.push_str(trimmed);
            line.push(':');
        }
    }

    for (idx, &v) in channels.iter().enumerate() {
        if !v.is_finite() {
            return Err(format!(
                "FireWater 编码失败：通道 #{} 的值 {v} 非有限数值",
                idx + 1
            ));
        }
        if idx > 0 {
            line.push(',');
        }
        let normalized = if v == 0.0 { 0.0 } else { v };
        write!(&mut line, "{normalized}")
            .map_err(|err| format!("FireWater 格式化通道数值失败: {err}"))?;
    }
    line.push('\n');
    Ok(line.into_bytes())
}

/// Encodes a JustFloat binary frame (`N × f32(LE)` + [`JUSTFLOAT_TAIL`]).
pub fn encode_justfloat_frame(channels: &[f64]) -> Result<Vec<u8>, String> {
    if channels.is_empty() {
        return Err("JustFloat 编码失败：通道列表不能为空".to_string());
    }
    if channels.len() > MAX_WAVEFORM_CHANNELS {
        return Err(format!(
            "JustFloat 编码失败：通道数 {} 超过上限 {MAX_WAVEFORM_CHANNELS}",
            channels.len()
        ));
    }

    let mut buf = Vec::with_capacity(
        channels
            .len()
            .saturating_mul(4)
            .saturating_add(JUSTFLOAT_TAIL.len()),
    );
    for (idx, &v) in channels.iter().enumerate() {
        if !v.is_finite() {
            return Err(format!(
                "JustFloat 编码失败：通道 #{} 的值 {v} 非有限数值",
                idx + 1
            ));
        }
        #[allow(clippy::cast_possible_truncation)]
        let f = v as f32;
        if !f.is_finite() {
            return Err(format!(
                "JustFloat 编码失败：通道 #{} 的值 {v} 超出 IEEE 754 f32 范围",
                idx + 1
            ));
        }
        buf.extend_from_slice(&f.to_le_bytes());
    }
    buf.extend_from_slice(&JUSTFLOAT_TAIL);
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use baudcraft_core::{
        ByteEndian, ChecksumKind, DecodedEvent, FieldDataType, FieldRole, FrameLengthMode,
        LengthFieldWidth, MAX_WAVEFORM_CHANNELS, PROTOCOL_TEMPLATE_SCHEMA_VERSION, ProtocolCodec,
        ProtocolTemplate, TemplateField, TimeSource,
    };

    use super::*;
    use crate::checksum::verify_checksum;
    use crate::{FireWaterCodec, JustFloatCodec, TemplateCodec};

    fn decode_single_frame(
        template: &ProtocolTemplate,
        wire_bytes: &[u8],
    ) -> (
        Vec<DecodedEvent>,
        Option<baudcraft_core::DecodedFrameRecord>,
    ) {
        let mut codec = TemplateCodec::new(template.clone()).expect("valid template");
        let mut events = Vec::new();
        codec.decode(wire_bytes, 1_000_000, &mut events);
        let frame = events.iter().find_map(|ev| match ev {
            DecodedEvent::StructuredFrame(rec) => Some((**rec).clone()),
            _ => None,
        });
        (events, frame)
    }

    #[test]
    fn test_generic_binary_example_encode_decode_roundtrip() {
        let tpl = ProtocolTemplate::generic_binary_example();
        let input = TemplateEncodeInput {
            field_values: vec![
                ("节点地址".to_string(), 1.0),
                ("通道 1".to_string(), 24.65),
                ("通道 2".to_string(), -12.34),
            ],
            raw_byte_overrides: Vec::new(),
            seq: Some(42),
            device_ts_ms: Some(12_345),
            fault: FaultInjection::None,
        };

        let encoded = encode_template_frame(&tpl, &input).expect("encode generic binary example");
        assert!(
            encoded.warnings.is_empty(),
            "warnings: {:?}",
            encoded.warnings
        );
        assert_eq!(encoded.clean_bytes.len(), 15);
        assert_eq!(encoded.wire_bytes, encoded.clean_bytes);
        assert_eq!(&encoded.clean_bytes[0..2], &[0xAA, 0x55]);
        assert_eq!(encoded.clean_bytes[2], 1);
        assert_eq!(encoded.clean_bytes[3], 42);
        assert_eq!(encoded.clean_bytes[4], 8); // 4B ts + 2B ch1 + 2B ch2
        assert_eq!(&encoded.clean_bytes[5..9], &12_345u32.to_be_bytes());
        assert_eq!(&encoded.clean_bytes[9..11], &2465i16.to_be_bytes());
        assert_eq!(&encoded.clean_bytes[11..13], &(-1234i16).to_be_bytes());
        assert!(
            encoded.checksum_detail.contains("CRC16-Modbus(LE)"),
            "detail: {}",
            encoded.checksum_detail
        );

        let (_events, frame) = decode_single_frame(&tpl, &encoded.wire_bytes);
        let rec = frame.expect("decoded frame");
        assert_eq!(rec.checksum_ok, Some(true));
        assert_eq!(rec.node_id.as_deref(), Some("0x01"));
        assert_eq!(rec.seq, Some(42));
        assert_eq!(rec.time_source, TimeSource::DeviceSample);
        assert_eq!(rec.device_ts_ns, Some(12_345_000_000));
        assert_eq!(rec.plot_values.len(), 2);
        assert!((rec.plot_values[0] - 24.65).abs() < 1e-9);
        assert!((rec.plot_values[1] - (-12.34)).abs() < 1e-9);
    }

    #[test]
    fn test_all_data_types_endianness_scaling_bias_and_clamping_warnings() {
        let tpl = ProtocolTemplate {
            version: PROTOCOL_TEMPLATE_SCHEMA_VERSION,
            name: "AllTypes".to_string(),
            description: "All 8 data types with BE/LE + scale/bias".to_string(),
            header: vec![0xDE, 0xAD],
            length_mode: FrameLengthMode::LengthField {
                offset: 2,
                width: LengthFieldWidth::U16,
                endian: ByteEndian::Little,
                extra_bytes: 6, // 2 header + 2 len + 2 crc
                max_payload: 64,
            },
            checksum: ChecksumKind::Crc16CcittBe,
            seq_modulus: None,
            fields: vec![
                TemplateField {
                    name: "f_u8".to_string(),
                    offset: 4,
                    data_type: FieldDataType::U8,
                    endian: ByteEndian::Big,
                    scale: 1.0,
                    bias: 0.0,
                    unit: String::new(),
                    role: FieldRole::Field,
                    when_byte_eq: None,
                    value_labels: Vec::new(),
                },
                TemplateField {
                    name: "f_i8".to_string(),
                    offset: 5,
                    data_type: FieldDataType::I8,
                    endian: ByteEndian::Big,
                    scale: 1.0,
                    bias: 0.0,
                    unit: String::new(),
                    role: FieldRole::Field,
                    when_byte_eq: None,
                    value_labels: Vec::new(),
                },
                TemplateField {
                    name: "f_u16_le".to_string(),
                    offset: 6,
                    data_type: FieldDataType::U16,
                    endian: ByteEndian::Little,
                    scale: 1.0,
                    bias: 0.0,
                    unit: String::new(),
                    role: FieldRole::Field,
                    when_byte_eq: None,
                    value_labels: Vec::new(),
                },
                TemplateField {
                    name: "f_i16_be".to_string(),
                    offset: 8,
                    data_type: FieldDataType::I16,
                    endian: ByteEndian::Big,
                    scale: 0.1,
                    bias: -10.0,
                    unit: "A".to_string(),
                    role: FieldRole::PlotChannel,
                    when_byte_eq: None,
                    value_labels: Vec::new(),
                },
                TemplateField {
                    name: "f_u32_le".to_string(),
                    offset: 10,
                    data_type: FieldDataType::U32,
                    endian: ByteEndian::Little,
                    scale: 1.0,
                    bias: 0.0,
                    unit: String::new(),
                    role: FieldRole::Field,
                    when_byte_eq: None,
                    value_labels: Vec::new(),
                },
                TemplateField {
                    name: "f_i32_be".to_string(),
                    offset: 14,
                    data_type: FieldDataType::I32,
                    endian: ByteEndian::Big,
                    scale: 0.001,
                    bias: 0.0,
                    unit: "m".to_string(),
                    role: FieldRole::PlotChannel,
                    when_byte_eq: None,
                    value_labels: Vec::new(),
                },
                TemplateField {
                    name: "f_f32_le".to_string(),
                    offset: 18,
                    data_type: FieldDataType::F32,
                    endian: ByteEndian::Little,
                    scale: 1.0,
                    bias: 0.0,
                    unit: "V".to_string(),
                    role: FieldRole::PlotChannel,
                    when_byte_eq: None,
                    value_labels: Vec::new(),
                },
                TemplateField {
                    name: "f_f64_be".to_string(),
                    offset: 22,
                    data_type: FieldDataType::F64,
                    endian: ByteEndian::Big,
                    scale: 1.0,
                    bias: 0.0,
                    unit: "rad".to_string(),
                    role: FieldRole::PlotChannel,
                    when_byte_eq: None,
                    value_labels: Vec::new(),
                },
            ],
        };

        let input = TemplateEncodeInput {
            field_values: vec![
                ("f_u8".to_string(), 250.0),
                ("f_i8".to_string(), -42.0),
                ("f_u16_le".to_string(), 4660.0), // 0x1234
                ("f_i16_be".to_string(), 5.0),    // (5 - (-10)) / 0.1 = 150
                ("f_u32_le".to_string(), 3_000_000_000.0),
                ("f_i32_be".to_string(), -12.345),
                ("f_f32_le".to_string(), 3.3),
                ("f_f64_be".to_string(), std::f64::consts::PI),
            ],
            ..TemplateEncodeInput::default()
        };

        let encoded = encode_template_frame(&tpl, &input).expect("encode all types");
        assert!(
            encoded.warnings.is_empty(),
            "warnings: {:?}",
            encoded.warnings
        );
        // Header(2) + Len(2) + Payload(26) + CRC(2) = 32 bytes
        assert_eq!(encoded.clean_bytes.len(), 32);
        assert_eq!(
            u16::from_le_bytes([encoded.clean_bytes[2], encoded.clean_bytes[3]]),
            26
        );

        let (_ev, frame) = decode_single_frame(&tpl, &encoded.wire_bytes);
        let rec = frame.expect("decoded all types");
        assert_eq!(rec.checksum_ok, Some(true));
        assert_eq!(rec.fields[0].numeric_value, Some(250.0));
        assert_eq!(rec.fields[1].numeric_value, Some(-42.0));
        assert_eq!(rec.fields[2].numeric_value, Some(4660.0));
        assert!((rec.fields[3].numeric_value.expect("i16") - 5.0).abs() < 1e-9);
        assert_eq!(rec.fields[4].numeric_value, Some(3_000_000_000.0));
        assert!((rec.fields[5].numeric_value.expect("i32") - (-12.345)).abs() < 1e-9);
        assert!((rec.fields[6].numeric_value.expect("f32") - 3.3).abs() < 1e-5);
        assert!((rec.fields[7].numeric_value.expect("f64") - std::f64::consts::PI).abs() < 1e-12);

        // Clamping test: out-of-range integer values clamp safely and emit warnings
        let clamp_input = TemplateEncodeInput {
            field_values: vec![
                ("f_u8".to_string(), 999.0),
                ("f_i8".to_string(), -500.0),
                ("f_i16_be".to_string(), 99_999.0),
            ],
            ..TemplateEncodeInput::default()
        };
        let clamped = encode_template_frame(&tpl, &clamp_input).expect("clamped encode succeeds");
        assert!(
            clamped.warnings.len() >= 3,
            "expected clamping warnings, got: {:?}",
            clamped.warnings
        );
        let (_ev2, frame2) = decode_single_frame(&tpl, &clamped.wire_bytes);
        let rec2 = frame2.expect("decoded clamped frame");
        assert_eq!(rec2.fields[0].numeric_value, Some(255.0));
        assert_eq!(rec2.fields[1].numeric_value, Some(-128.0));
        assert!(
            (rec2.fields[3].numeric_value.expect("clamped i16") - (32767.0 * 0.1 - 10.0)).abs()
                < 1e-9
        );

        // Non-finite physical value must return Err
        let nan_input = TemplateEncodeInput {
            field_values: vec![("f_f32_le".to_string(), f64::NAN)],
            ..TemplateEncodeInput::default()
        };
        assert!(encode_template_frame(&tpl, &nan_input).is_err());
    }

    #[test]
    fn test_all_checksum_kinds_fixed_frame_and_verify_match() {
        for kind in [
            ChecksumKind::None,
            ChecksumKind::Sum8,
            ChecksumKind::Xor8,
            ChecksumKind::Crc16ModbusLe,
            ChecksumKind::Crc16ModbusBe,
            ChecksumKind::Crc16CcittBe,
        ] {
            let total_bytes = 6 + kind.byte_len();
            let tpl = ProtocolTemplate {
                version: PROTOCOL_TEMPLATE_SCHEMA_VERSION,
                name: format!("Fixed-{kind:?}"),
                description: String::new(),
                header: vec![0x5A, 0xA5],
                length_mode: FrameLengthMode::Fixed { total_bytes },
                checksum: kind,
                seq_modulus: Some(256),
                fields: vec![
                    TemplateField {
                        name: "seq".to_string(),
                        offset: 2,
                        data_type: FieldDataType::U8,
                        endian: ByteEndian::Big,
                        scale: 1.0,
                        bias: 0.0,
                        unit: String::new(),
                        role: FieldRole::Sequence,
                        when_byte_eq: None,
                        value_labels: Vec::new(),
                    },
                    TemplateField {
                        name: "val".to_string(),
                        offset: 3,
                        data_type: FieldDataType::U16,
                        endian: ByteEndian::Big,
                        scale: 1.0,
                        bias: 0.0,
                        unit: String::new(),
                        role: FieldRole::PlotChannel,
                        when_byte_eq: None,
                        value_labels: Vec::new(),
                    },
                ],
            };

            let input = TemplateEncodeInput {
                field_values: vec![("val".to_string(), 1234.0)],
                seq: Some(7),
                ..TemplateEncodeInput::default()
            };
            let encoded = encode_template_frame(&tpl, &input).expect("encode fixed");
            assert_eq!(encoded.clean_bytes.len(), total_bytes);
            let (st, _detail) = verify_checksum(kind, &encoded.clean_bytes);
            let expected_ok = if kind == ChecksumKind::None {
                None
            } else {
                Some(true)
            };
            assert_eq!(st, expected_ok, "checksum mismatch for {kind:?}");

            let (_ev, frame) = decode_single_frame(&tpl, &encoded.wire_bytes);
            let rec = frame.expect("decode fixed");
            assert_eq!(rec.checksum_ok, expected_ok);
            assert_eq!(rec.seq, Some(7));
            assert_eq!(rec.plot_values, vec![1234.0]);
        }
    }

    #[test]
    fn test_conditional_fields_and_external_autolink_v22_json_roundtrip() {
        let json = include_str!("../../../examples/autolink-v2.2-grainsilo.template.json");
        let tpl = ProtocolTemplate::from_json_str(json).expect("load external AutoLink JSON");

        // Case A: Auto-populate condition byte [3] = 0x03 when user supplies SHT31 fields
        let sample_input = TemplateEncodeInput {
            field_values: vec![
                ("节点地址".to_string(), 1.0),
                ("传感器类型".to_string(), 1.0),
                ("粮温 (SHT31)".to_string(), 24.60),
                ("粮湿 (SHT31)".to_string(), 99.00),
                ("状态标志".to_string(), 1.0),
            ],
            seq: Some(23),
            ..TemplateEncodeInput::default()
        };
        let sample_encoded =
            encode_template_frame(&tpl, &sample_input).expect("encode AutoLink 0x03 sample");
        assert!(sample_encoded.warnings.is_empty());
        assert_eq!(sample_encoded.clean_bytes.len(), 20);
        assert_eq!(sample_encoded.clean_bytes[3], 0x03);
        assert_eq!(sample_encoded.clean_bytes[4], 13);

        let (_ev, rec) = decode_single_frame(&tpl, &sample_encoded.wire_bytes);
        let rec = rec.expect("decode AutoLink 0x03");
        assert_eq!(rec.checksum_ok, Some(true));
        assert_eq!(rec.seq, Some(23));
        assert_eq!(rec.msg_type.as_deref(), Some("0x03 READ_SAMPLE"));
        assert_eq!(rec.plot_values, vec![24.60, 99.00]);
        let status = rec
            .fields
            .iter()
            .find(|f| f.name == "状态标志")
            .expect("status field");
        assert_eq!(status.value_display, "SENSOR_ERR (1)");

        // Case B: Explicit 0x04 READ_INFO skips conditional 0x03 fields and sizes payload to raw overrides
        let info_payload = b"GS-SHT31";
        let overrides: Vec<(usize, u8)> = info_payload
            .iter()
            .enumerate()
            .map(|(i, &b)| (5 + i, b))
            .collect();
        let info_input = TemplateEncodeInput {
            field_values: vec![("节点地址".to_string(), 1.0), ("功能码".to_string(), 4.0)],
            raw_byte_overrides: overrides,
            seq: Some(39),
            ..TemplateEncodeInput::default()
        };
        let info_encoded =
            encode_template_frame(&tpl, &info_input).expect("encode AutoLink 0x04 info");
        assert_eq!(info_encoded.clean_bytes.len(), 7 + info_payload.len());
        assert_eq!(info_encoded.clean_bytes[3], 0x04);
        assert_eq!(info_encoded.clean_bytes[4], info_payload.len() as u8);
        let (_ev_info, rec_info) = decode_single_frame(&tpl, &info_encoded.wire_bytes);
        let rec_info = rec_info.expect("decode AutoLink 0x04");
        assert_eq!(rec_info.checksum_ok, Some(true));
        assert_eq!(rec_info.msg_type.as_deref(), Some("0x04 READ_INFO"));
        assert!(rec_info.plot_values.is_empty());

        // Case C: Raw byte override setting byte [3]=0x03 without field_values must NOT be clobbered
        let raw_cond_input = TemplateEncodeInput {
            raw_byte_overrides: vec![(3, 0x03)],
            seq: Some(5),
            ..TemplateEncodeInput::default()
        };
        let raw_cond_encoded =
            encode_template_frame(&tpl, &raw_cond_input).expect("encode raw override cond");
        assert_eq!(raw_cond_encoded.clean_bytes[3], 0x03);
        assert_eq!(raw_cond_encoded.clean_bytes.len(), 20);

        // Case D: Explicit conflicting MsgType (0x04) + conditional 0x03 field skips conditional
        // field with a clear warning without clobbering byte [3]
        let conflict_input = TemplateEncodeInput {
            field_values: vec![
                ("功能码".to_string(), 4.0),
                ("粮温 (SHT31)".to_string(), 25.0),
            ],
            seq: Some(6),
            ..TemplateEncodeInput::default()
        };
        let conflict_encoded =
            encode_template_frame(&tpl, &conflict_input).expect("encode conflicting cond");
        assert_eq!(conflict_encoded.clean_bytes[3], 0x04);
        assert_eq!(conflict_encoded.clean_bytes.len(), 7);
        assert!(
            conflict_encoded
                .warnings
                .iter()
                .any(|w| w.contains("跳过条件字段")),
            "expected skipped conditional warning, got {:?}",
            conflict_encoded.warnings
        );

        // Case E: Out-of-bounds raw_byte_override emits warning instead of panicking, and invalid
        // template is rejected
        let oob_override = encode_template_frame(
            &tpl,
            &TemplateEncodeInput {
                raw_byte_overrides: vec![(999, 0xAA)],
                ..TemplateEncodeInput::default()
            },
        )
        .expect("oob override warns cleanly");
        assert!(
            oob_override
                .warnings
                .iter()
                .any(|w| w.contains("忽略越界或落入校验区")),
            "expected oob warning, got {:?}",
            oob_override.warnings
        );

        let mut bad_tpl = tpl;
        bad_tpl.header.clear();
        assert!(encode_template_frame(&bad_tpl, &TemplateEncodeInput::default()).is_err());
    }

    #[test]
    fn test_all_four_fault_injections_and_streaming_resync() {
        let tpl = ProtocolTemplate::generic_binary_example();

        // 1. SkipSequence(3) wraps cleanly via seq_modulus (254 + 3) % 256 = 1
        let skip_encoded = encode_template_frame(
            &tpl,
            &TemplateEncodeInput {
                seq: Some(254),
                fault: FaultInjection::SkipSequence(3),
                ..TemplateEncodeInput::default()
            },
        )
        .expect("encode SkipSequence");
        assert_eq!(skip_encoded.wire_bytes, skip_encoded.clean_bytes);
        let (_ev, rec) = decode_single_frame(&tpl, &skip_encoded.wire_bytes);
        let rec = rec.expect("decoded skip seq");
        assert_eq!(rec.seq, Some(1));
        assert_eq!(rec.checksum_ok, Some(true));

        // 2. CorruptChecksum flips trailing byte & triggers checksum_ok == Some(false)
        let corrupt = encode_template_frame(
            &tpl,
            &TemplateEncodeInput {
                field_values: vec![("通道 1".to_string(), 12.34)],
                seq: Some(10),
                fault: FaultInjection::CorruptChecksum,
                ..TemplateEncodeInput::default()
            },
        )
        .expect("encode CorruptChecksum");
        assert_ne!(corrupt.wire_bytes, corrupt.clean_bytes);
        assert_eq!(
            corrupt.wire_bytes.last().copied(),
            corrupt.clean_bytes.last().map(|b| b ^ 0xFF)
        );
        assert!(
            corrupt.checksum_detail.contains("已故意破坏校验"),
            "detail: {}",
            corrupt.checksum_detail
        );
        let (_ev, rec_bad) = decode_single_frame(&tpl, &corrupt.wire_bytes);
        let rec_bad = rec_bad.expect("decoded corrupt frame");
        assert_eq!(rec_bad.checksum_ok, Some(false));
        assert!(rec_bad.plot_values.is_empty());

        // 3. PrependNoise prepends garbage bytes; streaming decoder drops noise and recovers valid frame
        let noisy = encode_template_frame(
            &tpl,
            &TemplateEncodeInput {
                field_values: vec![("通道 1".to_string(), 8.88)],
                seq: Some(11),
                fault: FaultInjection::PrependNoise(vec![0xDE, 0xAD, 0xBE, 0xEF]),
                ..TemplateEncodeInput::default()
            },
        )
        .expect("encode PrependNoise");
        assert_eq!(noisy.wire_bytes.len(), noisy.clean_bytes.len() + 4);
        assert_eq!(&noisy.wire_bytes[..4], &[0xDE, 0xAD, 0xBE, 0xEF]);
        let (events_noisy, rec_noisy) = decode_single_frame(&tpl, &noisy.wire_bytes);
        let rec_noisy = rec_noisy.expect("recovered noisy frame");
        assert_eq!(rec_noisy.checksum_ok, Some(true));
        assert_eq!(rec_noisy.seq, Some(11));
        assert!((rec_noisy.plot_values[0] - 8.88).abs() < 1e-9);
        assert!(
            events_noisy
                .iter()
                .any(|e| matches!(e, DecodedEvent::CodecWarning(_)))
        );

        // 4. TruncateTail truncates cleanly without emitting a spurious complete frame
        let truncated = encode_template_frame(
            &tpl,
            &TemplateEncodeInput {
                seq: Some(12),
                fault: FaultInjection::TruncateTail(4),
                ..TemplateEncodeInput::default()
            },
        )
        .expect("encode TruncateTail");
        assert_eq!(truncated.wire_bytes.len(), truncated.clean_bytes.len() - 4);
        let (_ev_t, rec_t) = decode_single_frame(&tpl, &truncated.wire_bytes);
        assert!(
            rec_t.is_none(),
            "truncated frame must not emit complete record"
        );

        let over_truncated = encode_template_frame(
            &tpl,
            &TemplateEncodeInput {
                seq: Some(12),
                fault: FaultInjection::TruncateTail(999),
                ..TemplateEncodeInput::default()
            },
        )
        .expect("encode huge TruncateTail");
        assert!(over_truncated.wire_bytes.is_empty());
    }

    #[test]
    fn test_firewater_and_justfloat_helper_encoders_roundtrip_and_guards() {
        // FireWater without prefix
        let fw_line = encode_firewater_line(&[1.25, -3.5, -0.0], None).expect("fw no prefix");
        assert_eq!(fw_line, b"1.25,-3.5,0\n");
        let mut fw_codec = FireWaterCodec::default();
        let mut out = Vec::new();
        fw_codec.decode(&fw_line, 100, &mut out);
        assert!(out.iter().any(|e| matches!(
            e,
            DecodedEvent::WaveformBatch { channels, .. } if channels == &vec![1.25, -3.5, 0.0]
        )));

        // FireWater with prefix
        let fw_pref = encode_firewater_line(&[10.0, 20.5], Some("imu")).expect("fw prefix");
        assert_eq!(fw_pref, b"imu:10,20.5\n");
        out.clear();
        fw_codec.decode(&fw_pref, 200, &mut out);
        assert!(out.iter().any(|e| matches!(
            e,
            DecodedEvent::WaveformBatch { channels, .. } if channels == &vec![10.0, 20.5]
        )));

        // FireWater validation guards
        assert!(encode_firewater_line(&[], None).is_err());
        assert!(encode_firewater_line(&[f64::NAN], None).is_err());
        assert!(encode_firewater_line(&[f64::INFINITY], None).is_err());
        assert!(encode_firewater_line(&vec![1.0; MAX_WAVEFORM_CHANNELS + 1], None).is_err());
        assert!(encode_firewater_line(&[1.0], Some("bad:prefix")).is_err());
        assert!(encode_firewater_line(&[1.0], Some("bad\nprefix")).is_err());

        // JustFloat roundtrip
        let jf_bytes = encode_justfloat_frame(&[1.5, -2.25, 0.0]).expect("justfloat");
        assert_eq!(jf_bytes.len(), 3 * 4 + 4);
        assert_eq!(&jf_bytes[12..], &JUSTFLOAT_TAIL);
        let mut jf_codec = JustFloatCodec::default();
        out.clear();
        jf_codec.decode(&jf_bytes, 300, &mut out);
        assert!(out.iter().any(|e| matches!(
            e,
            DecodedEvent::WaveformBatch { channels, .. } if channels == &vec![1.5, -2.25, 0.0]
        )));

        // JustFloat validation guards
        assert!(encode_justfloat_frame(&[]).is_err());
        assert!(encode_justfloat_frame(&[f64::NAN]).is_err());
        assert!(encode_justfloat_frame(&[f64::MAX]).is_err());
        assert!(encode_justfloat_frame(&vec![1.0; MAX_WAVEFORM_CHANNELS + 1]).is_err());
    }
}
