//! Generic streaming binary protocol codec driven by [`baudcraft_core::ProtocolTemplate`].

use baudcraft_core::{
    ByteEndian, ChecksumKind, DecodedEvent, DecodedField, DecodedFrameRecord, FieldDataType,
    FieldRole, FrameLengthMode, LengthFieldWidth, MAX_TEMPLATE_FRAME_BYTES, MAX_WAVEFORM_CHANNELS,
    ProtocolCodec, ProtocolTemplate, TemplateField, TimeSource, format_hex_upper,
};

use crate::checksum::{checksum_matches, verify_checksum};
use crate::{DEFAULT_MAX_ABS_VALUE, MAX_REMAINDER_BYTES};

/// Maximum cumulative bytes checksummed during a single lookahead scan (16 KiB).
///
/// Guarantees worst-case linear time even under adversarial bursts of repeated fake headers
/// paired with maximum length fields.
const MAX_LOOKAHEAD_CRC_BYTES: usize = 16 * 1024;

/// Streaming sliding-window binary protocol decoder configured by a [`ProtocolTemplate`].
///
/// # Framing & Diagnostic Guarantees
/// - Scans incoming byte streams using a sliding window with bounded `remainder` memory
///   (strictly capped at [`MAX_REMAINDER_BYTES`] = 64 KiB).
/// - Uses lookahead checksum validation to recover immediately from noise bytes containing false
///   frame headers (even with bogus huge length fields) without stalling.
/// - Preserves genuine corrupted frames (`checksum_ok == Some(false)`) in
///   [`DecodedEvent::StructuredFrame`] for Hex/field root-cause inspection alongside a
///   [`DecodedEvent::CodecWarning`], while leaving `plot_values` empty so corrupted packets never
///   pollute the waveform.
#[derive(Debug, Clone)]
pub struct TemplateCodec {
    template: ProtocolTemplate,
    plot_field_to_slot: Vec<Option<usize>>,
    plot_slot_labels: Vec<String>,
    remainder: Vec<u8>,
    lookahead_checked_len: usize,
    next_frame_id: u64,
    last_channel_count: Option<usize>,
    max_abs_value: f64,
}

impl TemplateCodec {
    /// Creates a new `TemplateCodec` after validating `template`.
    pub fn new(template: ProtocolTemplate) -> Result<Self, String> {
        template.validate()?;
        let (plot_field_to_slot, plot_slot_labels) = build_plot_slot_mapping(&template);
        Ok(Self {
            template,
            plot_field_to_slot,
            plot_slot_labels,
            remainder: Vec::new(),
            lookahead_checked_len: 0,
            next_frame_id: 1,
            last_channel_count: None,
            max_abs_value: DEFAULT_MAX_ABS_VALUE,
        })
    }

    /// Creates a `TemplateCodec` preconfigured with the built-in
    /// [`ProtocolTemplate::generic_binary_example`] protocol template.
    #[must_use]
    pub fn generic_binary_example() -> Self {
        let template = ProtocolTemplate::generic_binary_example();
        let (plot_field_to_slot, plot_slot_labels) = build_plot_slot_mapping(&template);
        Self {
            template,
            plot_field_to_slot,
            plot_slot_labels,
            remainder: Vec::new(),
            lookahead_checked_len: 0,
            next_frame_id: 1,
            last_channel_count: None,
            max_abs_value: DEFAULT_MAX_ABS_VALUE,
        }
    }

    /// Resets the buffered streaming remainder, frame ID sequence, and channel topology state.
    pub fn reset(&mut self) {
        self.remainder.clear();
        self.lookahead_checked_len = 0;
        self.next_frame_id = 1;
        self.last_channel_count = None;
    }

    /// Returns the active [`ProtocolTemplate`] backing this codec.
    #[must_use]
    pub fn template(&self) -> &ProtocolTemplate {
        &self.template
    }

    /// Returns the current number of buffered partial bytes held across streaming chunks.
    #[must_use]
    pub fn remainder_len(&self) -> usize {
        self.remainder.len()
    }

    fn decode_slice(&mut self, buf: &[u8], ts_ns: u64, out: &mut Vec<DecodedEvent>) -> usize {
        let header_len = self.template.header.len();
        let mut cursor = 0usize;
        let mut discarded_noise = 0usize;

        while cursor < buf.len() {
            let Some(rel_start) = find_subslice(&buf[cursor..], &self.template.header) else {
                let remaining = buf.len() - cursor;
                let keep = header_len.saturating_sub(1).min(remaining);
                discarded_noise = discarded_noise.saturating_add(remaining - keep);
                flush_noise_warning(&mut discarded_noise, out);
                self.lookahead_checked_len = 0;
                return buf.len() - keep;
            };

            let start = cursor + rel_start;
            if start > 0 {
                self.lookahead_checked_len = 0;
            }
            discarded_noise = discarded_noise.saturating_add(rel_start);

            match candidate_frame_len(&self.template, buf, start) {
                FrameLenStatus::NeedMoreLengthBytes => {
                    // Validated templates guarantee `len_end <= min_frame_len`, so no complete
                    // frame can fit inside `buf[start + 1..]` yet.
                    flush_noise_warning(&mut discarded_noise, out);
                    return start;
                }
                FrameLenStatus::InvalidLength => {
                    discarded_noise = discarded_noise.saturating_add(1);
                    cursor = start + 1;
                    self.lookahead_checked_len = 0;
                    continue;
                }
                FrameLenStatus::Len(frame_len) => {
                    let Some(frame_end) = start.checked_add(frame_len) else {
                        discarded_noise = discarded_noise.saturating_add(1);
                        cursor = start + 1;
                        self.lookahead_checked_len = 0;
                        continue;
                    };

                    if frame_end <= buf.len() {
                        let frame = &buf[start..frame_end];
                        let quick_ok = checksum_matches(self.template.checksum, frame);

                        if quick_ok == Some(false)
                            && let Some(valid_pos) =
                                self.find_valid_frame_start(buf, start + 1, frame_end, 0)
                        {
                            discarded_noise = discarded_noise.saturating_add(valid_pos - start);
                            cursor = valid_pos;
                            self.lookahead_checked_len = 0;
                            continue;
                        }

                        let (checksum_ok, checksum_detail) =
                            verify_checksum(self.template.checksum, frame);
                        flush_noise_warning(&mut discarded_noise, out);
                        self.emit_frame(frame, ts_ns, checksum_ok, checksum_detail, out);
                        cursor = frame_end;
                        self.lookahead_checked_len = 0;
                    } else {
                        let min_cand_end = start.saturating_add(self.lookahead_checked_len);
                        if let Some(valid_pos) =
                            self.find_valid_frame_start(buf, start + 1, buf.len(), min_cand_end)
                        {
                            discarded_noise = discarded_noise.saturating_add(valid_pos - start);
                            cursor = valid_pos;
                            self.lookahead_checked_len = 0;
                            continue;
                        }
                        self.lookahead_checked_len = buf.len() - start;
                        flush_noise_warning(&mut discarded_noise, out);
                        return start;
                    }
                }
            }
        }

        flush_noise_warning(&mut discarded_noise, out);
        self.lookahead_checked_len = 0;
        buf.len()
    }

    fn find_valid_frame_start(
        &self,
        buf: &[u8],
        scan_start: usize,
        scan_end: usize,
        min_cand_end: usize,
    ) -> Option<usize> {
        if self.template.checksum == ChecksumKind::None {
            return None;
        }
        let header = &self.template.header;
        let limit = scan_end.min(buf.len());
        let search_end = limit
            .saturating_add(header.len().saturating_sub(1))
            .min(buf.len());
        let mut pos = scan_start;
        let mut crc_bytes_checked = 0usize;

        while pos < limit {
            let rel = find_subslice(&buf[pos..search_end], header)?;
            let candidate = pos + rel;
            if candidate >= limit {
                break;
            }
            if let FrameLenStatus::Len(cand_len) =
                candidate_frame_len(&self.template, buf, candidate)
                && let Some(cand_end) = candidate.checked_add(cand_len)
                && cand_end <= buf.len()
                && cand_end > min_cand_end
            {
                if crc_bytes_checked.saturating_add(cand_len) > MAX_LOOKAHEAD_CRC_BYTES {
                    break;
                }
                crc_bytes_checked = crc_bytes_checked.saturating_add(cand_len);
                if checksum_matches(self.template.checksum, &buf[candidate..cand_end]) == Some(true)
                {
                    return Some(candidate);
                }
            }
            pos = candidate + 1;
        }

        None
    }

    fn emit_frame(
        &mut self,
        frame: &[u8],
        ts_ns: u64,
        checksum_ok: Option<bool>,
        checksum_detail: String,
        out: &mut Vec<DecodedEvent>,
    ) {
        let frame_id = self.next_frame_id;
        self.next_frame_id = self.next_frame_id.saturating_add(1);

        let checksum_len = self.template.checksum.byte_len();
        let payload_end = frame.len().saturating_sub(checksum_len);
        let checksum_failed = checksum_ok == Some(false);

        let mut node_id: Option<String> = None;
        let mut msg_type: Option<String> = None;
        let mut seq: Option<u64> = None;
        let mut device_ts_ns: Option<u64> = None;
        let mut time_source = TimeSource::HostRx;
        let mut fields = Vec::with_capacity(self.template.fields.len());
        let mut slot_values = vec![f64::NAN; self.plot_slot_labels.len()];
        let mut any_plotted = false;
        let mut plot_field_indices = Vec::new();
        let mut plot_outlier_warning: Option<String> = None;

        for (tpl_idx, tpl_field) in self.template.fields.iter().enumerate() {
            if let Some((cond_offset, expected_byte)) = tpl_field.when_byte_eq
                && (cond_offset >= payload_end || frame[cond_offset] != expected_byte)
            {
                continue;
            }

            let byte_len = tpl_field.data_type.byte_len();
            let Some(field_end) = tpl_field.offset.checked_add(byte_len) else {
                continue;
            };
            if field_end > payload_end {
                continue;
            }

            let field_bytes = &frame[tpl_field.offset..field_end];
            let Some(raw) = decode_raw_value(field_bytes, tpl_field.data_type, tpl_field.endian)
            else {
                continue;
            };

            let raw_f64 = raw.as_f64();
            let phys = raw_f64 * tpl_field.scale + tpl_field.bias;
            let raw_display = format_raw_display(field_bytes, raw);
            let matched_label = raw.as_i64_for_label().and_then(|v| {
                tpl_field
                    .value_labels
                    .iter()
                    .find_map(|(k, label)| (*k == v).then_some(label.as_str()))
            });
            let value_display = format_value_display(tpl_field, raw, phys, matched_label);

            let mut plotted = false;
            match tpl_field.role {
                FieldRole::NodeId => {
                    node_id = Some(value_display.clone());
                }
                FieldRole::MsgType => {
                    msg_type = Some(value_display.clone());
                }
                FieldRole::Sequence => {
                    seq = extract_sequence(raw, phys);
                }
                FieldRole::DeviceTimestampMs => {
                    if !checksum_failed
                        && let Some(ts) = extract_device_timestamp_ns(tpl_field, raw, phys)
                    {
                        device_ts_ns = Some(ts);
                        time_source = TimeSource::DeviceSample;
                    }
                }
                FieldRole::PlotChannel => {
                    if !checksum_failed
                        && let Some(slot_idx) =
                            self.plot_field_to_slot.get(tpl_idx).copied().flatten()
                    {
                        if phys.is_finite() && phys.abs() <= self.max_abs_value {
                            plotted = true;
                            slot_values[slot_idx] = phys;
                            any_plotted = true;
                            plot_field_indices.push(fields.len());
                        } else if plot_outlier_warning.is_none() {
                            plot_outlier_warning = Some(format!(
                                "TemplateCodec rejected non-finite or out-of-range plot channel '{}' ({phys}) on frame #{frame_id}",
                                tpl_field.name
                            ));
                        }
                    }
                }
                FieldRole::Field => {}
            }

            fields.push(DecodedField {
                name: tpl_field.name.clone(),
                offset: tpl_field.offset,
                byte_len,
                raw_display,
                value_display,
                unit: tpl_field.unit.clone(),
                numeric_value: phys.is_finite().then_some(phys),
                plotted,
            });
        }

        // If any plot channel was non-finite or out of range, drop all plot values for this frame
        // so downstream channels never shift indices or pollute the Y-axis.
        let (plot_channel_names, plot_values) = if let Some(warning) = plot_outlier_warning {
            for idx in plot_field_indices {
                if let Some(field) = fields.get_mut(idx) {
                    field.plotted = false;
                }
            }
            out.push(DecodedEvent::CodecWarning(warning));
            (Vec::new(), Vec::new())
        } else if any_plotted {
            (self.plot_slot_labels.clone(), slot_values)
        } else {
            (Vec::new(), Vec::new())
        };

        if !checksum_failed && !plot_values.is_empty() {
            let channel_count = plot_values.len();
            if self.last_channel_count != Some(channel_count) {
                self.last_channel_count = Some(channel_count);
                out.push(DecodedEvent::ChannelTopologyChanged { channel_count });
            }
        }

        let warning_detail = checksum_failed.then(|| checksum_detail.clone());

        let record = DecodedFrameRecord {
            frame_id,
            host_rx_ns: ts_ns,
            device_ts_ns,
            time_source,
            seq,
            seq_modulus: self.template.seq_modulus,
            node_id,
            msg_type,
            checksum_ok,
            checksum_detail,
            raw_bytes: frame.to_vec(),
            header_len: self.template.header.len(),
            checksum_len,
            fields,
            plot_channel_names,
            plot_values,
        };

        out.push(DecodedEvent::StructuredFrame(Box::new(record)));

        if let Some(detail) = warning_detail {
            out.push(DecodedEvent::CodecWarning(detail));
        }
    }

    fn store_tail(&mut self, tail: &[u8], out: &mut Vec<DecodedEvent>) {
        if tail.is_empty() {
            self.lookahead_checked_len = 0;
            return;
        }
        if tail.len() > MAX_REMAINDER_BYTES {
            self.remainder.clear();
            self.lookahead_checked_len = 0;
            out.push(DecodedEvent::CodecWarning(format!(
                "TemplateCodec remainder exceeded {MAX_REMAINDER_BYTES} bytes ({} bytes); cleared buffer to resync",
                tail.len()
            )));
        } else {
            self.remainder.extend_from_slice(tail);
        }
    }
}

impl Default for TemplateCodec {
    fn default() -> Self {
        Self::generic_binary_example()
    }
}

impl ProtocolCodec for TemplateCodec {
    fn decode(&mut self, data: &[u8], ts_ns: u64, out: &mut Vec<DecodedEvent>) {
        if data.is_empty() {
            return;
        }

        if self.remainder.is_empty() {
            let retain_from = self.decode_slice(data, ts_ns, out);
            self.store_tail(&data[retain_from..], out);
            return;
        }

        let mut offset = 0usize;
        while offset < data.len() {
            if self.remainder.is_empty() {
                let rest = &data[offset..];
                let retain_from = self.decode_slice(rest, ts_ns, out);
                self.store_tail(&rest[retain_from..], out);
                return;
            }

            if self.remainder.len() >= MAX_REMAINDER_BYTES {
                let dropped = self.remainder.len();
                self.remainder.clear();
                self.lookahead_checked_len = 0;
                out.push(DecodedEvent::CodecWarning(format!(
                    "TemplateCodec remainder exceeded {MAX_REMAINDER_BYTES} bytes ({dropped} bytes); cleared buffer to resync"
                )));
                continue;
            }

            let available = MAX_REMAINDER_BYTES - self.remainder.len();
            let take = available.min(data.len() - offset);
            self.remainder
                .extend_from_slice(&data[offset..offset + take]);
            offset += take;

            let buf = std::mem::take(&mut self.remainder);
            let retain_from = self.decode_slice(&buf, ts_ns, out);
            self.store_tail(&buf[retain_from..], out);
        }
    }
}

enum FrameLenStatus {
    NeedMoreLengthBytes,
    InvalidLength,
    Len(usize),
}

fn candidate_frame_len(template: &ProtocolTemplate, buf: &[u8], start: usize) -> FrameLenStatus {
    match template.length_mode {
        FrameLengthMode::Fixed { total_bytes } => FrameLenStatus::Len(total_bytes),
        FrameLengthMode::LengthField {
            offset,
            width,
            endian,
            extra_bytes,
            max_payload,
        } => {
            let Some(len_start) = start.checked_add(offset) else {
                return FrameLenStatus::InvalidLength;
            };
            let Some(len_end) = len_start.checked_add(width.byte_len()) else {
                return FrameLenStatus::InvalidLength;
            };
            if len_end > buf.len() {
                return FrameLenStatus::NeedMoreLengthBytes;
            }
            let payload_len = match (width, &buf[len_start..len_end]) {
                (LengthFieldWidth::U8, [b0]) => usize::from(*b0),
                (LengthFieldWidth::U16, [b0, b1]) => match endian {
                    ByteEndian::Big => usize::from(u16::from_be_bytes([*b0, *b1])),
                    ByteEndian::Little => usize::from(u16::from_le_bytes([*b0, *b1])),
                },
                _ => return FrameLenStatus::InvalidLength,
            };
            if payload_len > max_payload {
                return FrameLenStatus::InvalidLength;
            }
            let Some(frame_len) = extra_bytes.checked_add(payload_len) else {
                return FrameLenStatus::InvalidLength;
            };
            let checksum_len = template.checksum.byte_len();
            let len_field_end = offset.saturating_add(width.byte_len());
            let min_valid = template
                .min_frame_len()
                .max(len_field_end.saturating_add(checksum_len))
                .max(template.header.len().saturating_add(checksum_len));
            let max_valid = template.max_frame_len().min(MAX_TEMPLATE_FRAME_BYTES);
            if frame_len < min_valid || frame_len > max_valid {
                return FrameLenStatus::InvalidLength;
            }
            FrameLenStatus::Len(frame_len)
        }
    }
}

fn build_plot_slot_mapping(template: &ProtocolTemplate) -> (Vec<Option<usize>>, Vec<String>) {
    let mut field_to_slot = Vec::with_capacity(template.fields.len());
    let mut labels = Vec::new();
    for field in &template.fields {
        if field.role == FieldRole::PlotChannel && labels.len() < MAX_WAVEFORM_CHANNELS {
            let slot_idx = labels.len();
            let unit = field.unit.trim();
            let label = if unit.is_empty() {
                field.name.clone()
            } else {
                format!("{} ({unit})", field.name)
            };
            labels.push(label);
            field_to_slot.push(Some(slot_idx));
        } else {
            field_to_slot.push(None);
        }
    }
    (field_to_slot, labels)
}

#[inline]
fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return None;
    }
    if let [single] = *needle {
        return haystack.iter().position(|&b| b == single);
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn flush_noise_warning(discarded_noise: &mut usize, out: &mut Vec<DecodedEvent>) {
    if *discarded_noise > 0 {
        let count = *discarded_noise;
        *discarded_noise = 0;
        out.push(DecodedEvent::CodecWarning(format!(
            "TemplateCodec 丢弃 {count} 字节同步噪声以重同步帧头"
        )));
    }
}

#[derive(Debug, Clone, Copy)]
enum RawFieldValue {
    Unsigned(u64),
    Signed(i64),
    Float(f64),
}

impl RawFieldValue {
    #[allow(clippy::cast_precision_loss)]
    fn as_f64(self) -> f64 {
        match self {
            Self::Unsigned(v) => v as f64,
            Self::Signed(v) => v as f64,
            Self::Float(v) => v,
        }
    }

    fn as_i64_for_label(self) -> Option<i64> {
        match self {
            Self::Unsigned(v) => i64::try_from(v).ok(),
            Self::Signed(v) => Some(v),
            Self::Float(_) => None,
        }
    }

    fn as_u64_exact(self) -> Option<u64> {
        match self {
            Self::Unsigned(v) => Some(v),
            Self::Signed(v) => u64::try_from(v).ok(),
            Self::Float(_) => None,
        }
    }
}

fn decode_raw_value(
    bytes: &[u8],
    data_type: FieldDataType,
    endian: ByteEndian,
) -> Option<RawFieldValue> {
    match (data_type, bytes) {
        (FieldDataType::U8, [b0]) => Some(RawFieldValue::Unsigned(u64::from(*b0))),
        (FieldDataType::I8, [b0]) => {
            Some(RawFieldValue::Signed(i64::from(i8::from_be_bytes([*b0]))))
        }
        (FieldDataType::U16, [b0, b1]) => {
            let v = match endian {
                ByteEndian::Big => u16::from_be_bytes([*b0, *b1]),
                ByteEndian::Little => u16::from_le_bytes([*b0, *b1]),
            };
            Some(RawFieldValue::Unsigned(u64::from(v)))
        }
        (FieldDataType::I16, [b0, b1]) => {
            let v = match endian {
                ByteEndian::Big => i16::from_be_bytes([*b0, *b1]),
                ByteEndian::Little => i16::from_le_bytes([*b0, *b1]),
            };
            Some(RawFieldValue::Signed(i64::from(v)))
        }
        (FieldDataType::U32, [b0, b1, b2, b3]) => {
            let v = match endian {
                ByteEndian::Big => u32::from_be_bytes([*b0, *b1, *b2, *b3]),
                ByteEndian::Little => u32::from_le_bytes([*b0, *b1, *b2, *b3]),
            };
            Some(RawFieldValue::Unsigned(u64::from(v)))
        }
        (FieldDataType::I32, [b0, b1, b2, b3]) => {
            let v = match endian {
                ByteEndian::Big => i32::from_be_bytes([*b0, *b1, *b2, *b3]),
                ByteEndian::Little => i32::from_le_bytes([*b0, *b1, *b2, *b3]),
            };
            Some(RawFieldValue::Signed(i64::from(v)))
        }
        (FieldDataType::F32, [b0, b1, b2, b3]) => {
            let v = match endian {
                ByteEndian::Big => f32::from_be_bytes([*b0, *b1, *b2, *b3]),
                ByteEndian::Little => f32::from_le_bytes([*b0, *b1, *b2, *b3]),
            };
            Some(RawFieldValue::Float(f64::from(v)))
        }
        (FieldDataType::F64, [b0, b1, b2, b3, b4, b5, b6, b7]) => {
            let v = match endian {
                ByteEndian::Big => f64::from_be_bytes([*b0, *b1, *b2, *b3, *b4, *b5, *b6, *b7]),
                ByteEndian::Little => f64::from_le_bytes([*b0, *b1, *b2, *b3, *b4, *b5, *b6, *b7]),
            };
            Some(RawFieldValue::Float(v))
        }
        _ => None,
    }
}

fn format_raw_display(bytes: &[u8], raw: RawFieldValue) -> String {
    let hex = format_hex_upper(bytes);
    match raw {
        RawFieldValue::Unsigned(v) => format!("{hex} ({v})"),
        RawFieldValue::Signed(v) => format!("{hex} ({v})"),
        RawFieldValue::Float(v) => format!("{hex} ({v})"),
    }
}

fn format_value_display(
    field: &TemplateField,
    raw: RawFieldValue,
    phys: f64,
    matched_label: Option<&str>,
) -> String {
    let hex_width = field.data_type.byte_len().saturating_mul(2);

    if matches!(field.role, FieldRole::NodeId | FieldRole::MsgType) {
        if let RawFieldValue::Unsigned(v) = raw {
            return match matched_label {
                Some(label) => format!("0x{v:0hex_width$X} {label}"),
                None => format!("0x{v:0hex_width$X}"),
            };
        }
        if let Some(label) = matched_label
            && let Some(int_v) = raw.as_i64_for_label()
        {
            return format!("{label} ({int_v})");
        }
    }

    if let Some(label) = matched_label
        && let Some(int_v) = raw.as_i64_for_label()
    {
        return format!("{label} ({int_v})");
    }

    if !phys.is_finite() {
        return format!("{phys}");
    }

    let is_float = matches!(field.data_type, FieldDataType::F32 | FieldDataType::F64);
    let precision = infer_precision(field.scale, field.bias, is_float);
    if precision == 0 && (field.scale - 1.0).abs() < 1e-12 && field.bias == 0.0 {
        match raw {
            RawFieldValue::Unsigned(v) => format!("{v}"),
            RawFieldValue::Signed(v) => format!("{v}"),
            RawFieldValue::Float(_) => format!("{phys:.0}"),
        }
    } else {
        format!("{phys:.precision$}")
    }
}

fn infer_precision(scale: f64, bias: f64, is_float_type: bool) -> usize {
    if !is_float_type {
        let mut factor = 1.0f64;
        for d in 0..=6usize {
            let s = scale * factor;
            let b = bias * factor;
            if (s - s.round()).abs() < 1e-9 && (b - b.round()).abs() < 1e-9 {
                return d;
            }
            factor *= 10.0;
        }
    }
    3
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]
fn extract_sequence(raw: RawFieldValue, phys: f64) -> Option<u64> {
    if let Some(exact) = raw.as_u64_exact() {
        return Some(exact);
    }
    if phys.is_finite() && phys >= 0.0 && phys <= (u64::MAX as f64) {
        return Some(phys.round() as u64);
    }
    None
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]
fn extract_device_timestamp_ns(
    field: &TemplateField,
    raw: RawFieldValue,
    phys: f64,
) -> Option<u64> {
    if (field.scale - 1.0).abs() < 1e-12
        && field.bias == 0.0
        && let Some(ms) = raw.as_u64_exact()
    {
        return Some(ms.saturating_mul(1_000_000));
    }
    if phys.is_finite() && phys >= 0.0 {
        let ns = (phys * 1_000_000.0).round();
        if ns.is_finite() && ns >= 0.0 {
            if ns >= (u64::MAX as f64) {
                return Some(u64::MAX);
            }
            return Some(ns as u64);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use baudcraft_core::{
        ByteEndian, ChecksumKind, DecodedFrameRecord, FieldDataType, FieldRole, FrameLengthMode,
        PROTOCOL_TEMPLATE_SCHEMA_VERSION, ReplayRecord, TemplateField, TimeSource,
    };

    use super::*;
    use crate::MAX_REMAINDER_BYTES;
    use crate::checksum::crc16_ccitt;
    use crate::frame_encoder::{FaultInjection, TemplateEncodeInput, encode_template_frame};

    fn extract_frames(events: &[DecodedEvent]) -> Vec<&DecodedFrameRecord> {
        events
            .iter()
            .filter_map(|ev| match ev {
                DecodedEvent::StructuredFrame(rec) => Some(rec.as_ref()),
                _ => None,
            })
            .collect()
    }

    fn build_generic_test_records() -> Vec<ReplayRecord> {
        let tpl = ProtocolTemplate::generic_binary_example();
        let mut records = Vec::with_capacity(37);
        for seq in 1u64..=38 {
            if seq == 13 {
                continue;
            }
            let offset_ns = (seq - 1) * 150_000_000;
            let ch1 = 24.50 + ((seq % 12) as f64) * 0.05;
            let ch2 = if seq == 23 {
                99.00
            } else {
                58.00 + ((seq % 12) as f64) * 0.15
            };
            let fault = if seq == 24 {
                FaultInjection::CorruptChecksum
            } else {
                FaultInjection::None
            };
            let encoded = encode_template_frame(
                &tpl,
                &TemplateEncodeInput {
                    field_values: vec![
                        ("节点地址".to_string(), 1.0),
                        ("通道 1".to_string(), ch1),
                        ("通道 2".to_string(), ch2),
                    ],
                    seq: Some(seq),
                    device_ts_ms: Some((seq - 1) * 150),
                    fault,
                    ..TemplateEncodeInput::default()
                },
            )
            .expect("encode generic test record");
            records.push(ReplayRecord {
                offset_ns,
                data: encoded.wire_bytes,
                source: None,
            });
        }
        records
    }

    fn verify_generic_37_frames(events: &[DecodedEvent]) {
        let frames = extract_frames(events);
        assert_eq!(frames.len(), 37, "expected all 37 encoded frames");

        for (idx, frame) in frames.iter().enumerate() {
            assert_eq!(frame.frame_id, (idx as u64) + 1);
            assert_eq!(frame.header_len, 2);
            assert_eq!(frame.checksum_len, 2);
            assert_eq!(frame.seq_modulus, Some(256));
            assert_eq!(frame.node_id.as_deref(), Some("0x01"));
        }

        let topo_events: Vec<usize> = events
            .iter()
            .filter_map(|e| match e {
                DecodedEvent::ChannelTopologyChanged { channel_count } => Some(*channel_count),
                _ => None,
            })
            .collect();
        assert_eq!(topo_events, vec![2]);

        let seqs: Vec<u64> = frames.iter().filter_map(|f| f.seq).collect();
        assert!(seqs.contains(&12));
        assert!(!seqs.contains(&13));
        assert!(seqs.contains(&14));

        // Frame #23: valid CRC, ch2 = 99.00, DeviceSample timestamp
        let f23 = frames
            .iter()
            .find(|f| f.seq == Some(23))
            .expect("frame #23");
        assert_eq!(f23.checksum_ok, Some(true));
        assert_eq!(f23.time_source, TimeSource::DeviceSample);
        assert_eq!(f23.device_ts_ns, Some(22 * 150_000_000));
        assert_eq!(
            f23.plot_channel_names,
            vec!["通道 1".to_string(), "通道 2".to_string()]
        );
        assert!((f23.plot_values[1] - 99.00).abs() < 1e-9);

        // Frame #24: bad CRC, empty plot_values (zero waveform pollution), plus CodecWarning
        let f24 = frames
            .iter()
            .find(|f| f.seq == Some(24))
            .expect("frame #24");
        assert_eq!(f24.checksum_ok, Some(false));
        assert!(f24.plot_values.is_empty());
        assert!(f24.plot_channel_names.is_empty());
        assert!(f24.fields.iter().all(|f| !f.plotted));
        assert!(
            events.iter().any(
                |e| matches!(e, DecodedEvent::CodecWarning(msg) if msg.contains("CRC16") || msg.contains("校验"))
            ),
            "expected CodecWarning for bad CRC frame #24"
        );
    }

    #[test]
    fn test_generic_binary_example_whole_and_byte_by_byte() {
        let records = build_generic_test_records();
        assert_eq!(records.len(), 37);

        // Mode 1: whole-record delivery preserving original timestamps
        let mut codec = TemplateCodec::default();
        let mut out = Vec::new();
        for rec in &records {
            codec.decode(&rec.data, rec.offset_ns, &mut out);
        }
        assert_eq!(codec.remainder_len(), 0);
        verify_generic_37_frames(&out);

        let frames = extract_frames(&out);
        for (frame, rec) in frames.iter().zip(records.iter()) {
            assert_eq!(frame.host_rx_ns, rec.offset_ns);
            assert_eq!(frame.raw_bytes, rec.data);
        }

        // Mode 2: concatenated stream fed strictly 1 byte at a time
        let mut byte_codec = TemplateCodec::generic_binary_example();
        let mut byte_out = Vec::new();
        for rec in &records {
            for &b in &rec.data {
                byte_codec.decode(&[b], rec.offset_ns, &mut byte_out);
            }
        }
        assert_eq!(byte_codec.remainder_len(), 0);
        verify_generic_37_frames(&byte_out);
    }

    #[test]
    fn test_lookahead_recovers_from_fake_header_with_huge_len_and_short_bad_crc_prefix() {
        let tpl = ProtocolTemplate::generic_binary_example();
        let valid_frame = encode_template_frame(
            &tpl,
            &TemplateEncodeInput {
                field_values: vec![("节点地址".to_string(), 1.0), ("通道 1".to_string(), 12.34)],
                seq: Some(1),
                device_ts_ms: Some(100),
                ..TemplateEncodeInput::default()
            },
        )
        .expect("encode valid generic frame")
        .wire_bytes;
        assert_eq!(valid_frame.len(), 15);

        // Case A: Noise contains fake header AA 55 + huge LEN=200 (would claim 207 bytes!)
        // followed immediately by a real 15-byte valid frame.
        let mut stream_huge = vec![0xAA, 0x55, 0xCC, 0xDD, 200];
        stream_huge.extend_from_slice(&valid_frame);

        let mut codec = TemplateCodec::generic_binary_example();
        let mut out = Vec::new();
        codec.decode(&stream_huge, 1_000, &mut out);
        let frames = extract_frames(&out);
        assert_eq!(frames.len(), 1, "must immediately recover real frame");
        assert_eq!(frames[0].checksum_ok, Some(true));
        assert_eq!(frames[0].seq, Some(1));
        assert_eq!(frames[0].raw_bytes, valid_frame);
        assert!(
            out.iter()
                .any(|e| matches!(e, DecodedEvent::CodecWarning(_)))
        );
        assert_eq!(codec.remainder_len(), 0);

        // Byte-by-byte feeding must ALSO recover immediately when byte 15 of real frame arrives
        let mut byte_codec = TemplateCodec::generic_binary_example();
        let mut byte_out = Vec::new();
        for &b in &stream_huge {
            byte_codec.decode(&[b], 2_000, &mut byte_out);
        }
        let byte_frames = extract_frames(&byte_out);
        assert_eq!(byte_frames.len(), 1);
        assert_eq!(byte_frames[0].checksum_ok, Some(true));
        assert_eq!(byte_frames[0].raw_bytes, valid_frame);
        assert_eq!(byte_codec.remainder_len(), 0);

        // Case B: Noise contains fake header AA 55 + short LEN=5 (claims 12 bytes, fails CRC)
        // with a real 15-byte valid frame starting at offset 5 (inside 1..12).
        let mut stream_short = vec![0xAA, 0x55, 0xCC, 0xDD, 5];
        stream_short.extend_from_slice(&valid_frame);

        let mut codec_b = TemplateCodec::generic_binary_example();
        let mut out_b = Vec::new();
        codec_b.decode(&stream_short, 3_000, &mut out_b);
        let frames_b = extract_frames(&out_b);
        assert_eq!(frames_b.len(), 1, "must skip fake short header noise");
        assert_eq!(frames_b[0].checksum_ok, Some(true));
        assert_eq!(frames_b[0].raw_bytes, valid_frame);
        assert!(
            out_b
                .iter()
                .any(|e| matches!(e, DecodedEvent::CodecWarning(_)))
        );
    }

    #[test]
    fn test_fixed_length_template_device_timestamp_ms_and_64kb_garble_guard() {
        let tpl = ProtocolTemplate {
            version: PROTOCOL_TEMPLATE_SCHEMA_VERSION,
            name: "Fixed Telemetry".to_string(),
            description: "16-byte fixed frame with DeviceTimestampMs + F32 + I16 + CRC16-CCITT"
                .to_string(),
            header: vec![0xAA, 0x55],
            length_mode: FrameLengthMode::Fixed { total_bytes: 16 },
            checksum: ChecksumKind::Crc16CcittBe,
            seq_modulus: Some(256),
            fields: vec![
                TemplateField {
                    name: "Node".to_string(),
                    offset: 2,
                    data_type: FieldDataType::U8,
                    endian: ByteEndian::Big,
                    scale: 1.0,
                    bias: 0.0,
                    unit: String::new(),
                    role: FieldRole::NodeId,
                    when_byte_eq: None,
                    value_labels: Vec::new(),
                },
                TemplateField {
                    name: "Seq".to_string(),
                    offset: 3,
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
                    name: "DeviceTime".to_string(),
                    offset: 4,
                    data_type: FieldDataType::U32,
                    endian: ByteEndian::Little,
                    scale: 1.0,
                    bias: 0.0,
                    unit: "ms".to_string(),
                    role: FieldRole::DeviceTimestampMs,
                    when_byte_eq: None,
                    value_labels: Vec::new(),
                },
                TemplateField {
                    name: "Voltage".to_string(),
                    offset: 8,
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
                    name: "Current".to_string(),
                    offset: 12,
                    data_type: FieldDataType::I16,
                    endian: ByteEndian::Big,
                    scale: 0.1,
                    bias: -10.0,
                    unit: "A".to_string(),
                    role: FieldRole::PlotChannel,
                    when_byte_eq: None,
                    value_labels: Vec::new(),
                },
            ],
        };

        let mut codec = TemplateCodec::new(tpl.clone()).expect("valid fixed template");
        assert_eq!(codec.template(), &tpl);

        let build_fixed_frame = |node: u8, seq: u8, dev_ms: u32, volt: f32, raw_curr: i16| {
            let mut f = Vec::with_capacity(16);
            f.extend_from_slice(&[0xAA, 0x55, node, seq]);
            f.extend_from_slice(&dev_ms.to_le_bytes());
            f.extend_from_slice(&volt.to_le_bytes());
            f.extend_from_slice(&raw_curr.to_be_bytes());
            let crc = crc16_ccitt(&f);
            f.extend_from_slice(&crc.to_be_bytes());
            f
        };

        // 1) Feed > 64 KiB of garble (80 KiB) — must stay bounded, warn, and resync immediately!
        let mut out = Vec::new();
        codec.decode(&vec![0x5A; 80 * 1024], 100, &mut out);
        assert!(codec.remainder_len() <= MAX_REMAINDER_BYTES);
        assert!(
            out.iter()
                .any(|e| matches!(e, DecodedEvent::CodecWarning(_)))
        );

        // 2) Valid fixed frame with DeviceTimestampMs = 1234 ms -> 1_234_000_000 ns
        out.clear();
        let valid_f = build_fixed_frame(0x07, 42, 1_234, 3.30, 150);
        codec.decode(&valid_f, 999_999, &mut out);
        let frames = extract_frames(&out);
        assert_eq!(frames.len(), 1);
        let rec = frames[0];
        assert_eq!(rec.checksum_ok, Some(true));
        assert_eq!(rec.time_source, TimeSource::DeviceSample);
        assert_eq!(rec.device_ts_ns, Some(1_234_000_000));
        assert_eq!(rec.effective_timestamp_ns(), 1_234_000_000);
        assert_eq!(rec.host_rx_ns, 999_999);
        assert_eq!(rec.node_id.as_deref(), Some("0x07"));
        assert_eq!(rec.seq, Some(42));
        assert_eq!(rec.plot_values.len(), 2);
        assert!((rec.plot_values[0] - 3.30).abs() < 1e-5);
        assert!((rec.plot_values[1] - 5.0).abs() < 1e-9); // 150 * 0.1 - 10.0 = 5.0 A

        // 3) Frame with NaN F32 plot channel must NOT pollute plot_values
        out.clear();
        let nan_f = build_fixed_frame(0x07, 43, 1_500, f32::NAN, 150);
        codec.decode(&nan_f, 1_000_000, &mut out);
        let frames = extract_frames(&out);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].checksum_ok, Some(true));
        assert!(frames[0].plot_values.is_empty());
        assert!(
            out.iter()
                .any(|e| matches!(e, DecodedEvent::CodecWarning(_)))
        );

        // 4) Reset clears remainder, frame_id, and topology state
        codec.decode(&[0xAA], 1_100_000, &mut out);
        assert_eq!(codec.remainder_len(), 1);
        codec.reset();
        assert_eq!(codec.remainder_len(), 0);
        out.clear();
        codec.decode(&valid_f, 1_200_000, &mut out);
        assert!(matches!(
            out.first(),
            Some(DecodedEvent::ChannelTopologyChanged { channel_count: 2 })
        ));
        assert_eq!(extract_frames(&out)[0].frame_id, 1);

        // 5) Invalid template rejected by TemplateCodec::new
        let mut bad_tpl = tpl;
        bad_tpl.header.clear();
        assert!(TemplateCodec::new(bad_tpl).is_err());
    }

    #[test]
    fn test_all_data_types_u16_length_no_checksum_and_boundary_resync() {
        // 1) Variable U16-LE length template with ChecksumKind::None covering all 8 FieldDataTypes
        let all_types_tpl = ProtocolTemplate {
            version: PROTOCOL_TEMPLATE_SCHEMA_VERSION,
            name: "AllTypes".to_string(),
            description: "Covers U8/I8/U16/I16/U32/I32/F32/F64 + U16-LE len + None checksum"
                .to_string(),
            header: vec![0xDE, 0xAD],
            length_mode: FrameLengthMode::LengthField {
                offset: 2,
                width: LengthFieldWidth::U16,
                endian: ByteEndian::Little,
                extra_bytes: 4,
                max_payload: 64,
            },
            checksum: ChecksumKind::None,
            seq_modulus: None,
            fields: vec![
                TemplateField {
                    name: "u8".to_string(),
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
                    name: "i8".to_string(),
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
                    name: "u16_le".to_string(),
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
                    name: "i32_be".to_string(),
                    offset: 8,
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
                    name: "f64_le".to_string(),
                    offset: 12,
                    data_type: FieldDataType::F64,
                    endian: ByteEndian::Little,
                    scale: 1.0,
                    bias: 0.0,
                    unit: "rad".to_string(),
                    role: FieldRole::PlotChannel,
                    when_byte_eq: None,
                    value_labels: Vec::new(),
                },
            ],
        };

        let mut codec = TemplateCodec::new(all_types_tpl).expect("valid all-types template");
        let mut frame = vec![0xDE, 0xAD];
        frame.extend_from_slice(&16u16.to_le_bytes()); // payload len = 16 -> total 20 bytes
        frame.push(250u8);
        frame.push((-42i8).to_be_bytes()[0]);
        frame.extend_from_slice(&0x1234u16.to_le_bytes());
        frame.extend_from_slice(&(-12_345i32).to_be_bytes());
        frame.extend_from_slice(&std::f64::consts::PI.to_le_bytes());
        assert_eq!(frame.len(), 20);

        let mut out = Vec::new();
        codec.decode(&frame, 777, &mut out);
        let frames = extract_frames(&out);
        assert_eq!(frames.len(), 1);
        let rec = frames[0];
        assert_eq!(rec.checksum_ok, None);
        assert_eq!(rec.checksum_detail, "无校验");
        assert_eq!(rec.checksum_len, 0);
        assert_eq!(rec.fields[0].numeric_value, Some(250.0));
        assert_eq!(rec.fields[1].numeric_value, Some(-42.0));
        assert_eq!(rec.fields[2].numeric_value, Some(f64::from(0x1234u16)));
        assert!((rec.plot_values[0] - (-12.345)).abs() < 1e-9);
        assert!((rec.plot_values[1] - std::f64::consts::PI).abs() < 1e-12);

        // 2) Multi-byte header straddling bad-CRC frame_end boundary + 64 KiB boundary with non-empty remainder
        let fixed_tpl = ProtocolTemplate {
            version: PROTOCOL_TEMPLATE_SCHEMA_VERSION,
            name: "Straddle".to_string(),
            description: "2-byte header straddle test".to_string(),
            header: vec![0xAA, 0x55],
            length_mode: FrameLengthMode::Fixed { total_bytes: 8 },
            checksum: ChecksumKind::Crc16CcittBe,
            seq_modulus: Some(256),
            fields: vec![TemplateField {
                name: "Seq".to_string(),
                offset: 2,
                data_type: FieldDataType::U8,
                endian: ByteEndian::Big,
                scale: 1.0,
                bias: 0.0,
                unit: String::new(),
                role: FieldRole::Sequence,
                when_byte_eq: None,
                value_labels: Vec::new(),
            }],
        };

        let make_fixed8 = |seq: u8| {
            let mut f = vec![0xAA, 0x55, seq, 0x11, 0x22, 0x33];
            let crc = crc16_ccitt(&f);
            f.extend_from_slice(&crc.to_be_bytes());
            f
        };

        // Fake header at 0..8 where index 7 is 0xAA and index 8 is 0x55 (real valid frame starts at 7!)
        let real_frame = make_fixed8(99);
        let mut straddle_buf = vec![0xAA, 0x55, 0x00, 0x00, 0x00, 0x00, 0x00];
        straddle_buf.extend_from_slice(&real_frame);

        let mut straddle_codec = TemplateCodec::new(fixed_tpl).expect("valid fixed8 template");
        let mut out2 = Vec::new();
        straddle_codec.decode(&straddle_buf, 10, &mut out2);
        let frames2 = extract_frames(&out2);
        assert_eq!(frames2.len(), 1);
        assert_eq!(frames2[0].checksum_ok, Some(true));
        assert_eq!(frames2[0].seq, Some(99));

        // Non-empty remainder + >64 KiB noise chunk with a valid frame straddling the 64 KiB boundary
        out2.clear();
        straddle_codec.decode(&[0xAA], 20, &mut out2);
        assert_eq!(straddle_codec.remainder_len(), 1);
        let mut huge_with_straddle = vec![0x00; MAX_REMAINDER_BYTES - 5];
        huge_with_straddle.extend_from_slice(&make_fixed8(123));
        huge_with_straddle.extend_from_slice(&[0x00; 1024]);
        straddle_codec.decode(&huge_with_straddle, 30, &mut out2);
        let frames3 = extract_frames(&out2);
        assert_eq!(frames3.len(), 1);
        assert_eq!(frames3[0].checksum_ok, Some(true));
        assert_eq!(frames3[0].seq, Some(123));
        assert!(straddle_codec.remainder_len() <= MAX_REMAINDER_BYTES);
    }

    #[test]
    fn test_adversarial_garble_bounded_lookahead_and_incremental_byte_by_byte_recovery() {
        use std::time::Instant;

        use crate::checksum::crc16_modbus;

        // (a) 64 KiB of repeated [0xAA, 0x55, 0x01, 0x01, 240, 240, 240, 240] fed in one chunk
        //     to generic binary decoder, followed by a valid frame.
        let pattern = [0xAAu8, 0x55, 0x01, 0x01, 240, 240, 240, 240];
        let mut adversarial_64k = Vec::with_capacity(64 * 1024 + 15);
        for _ in 0..(64 * 1024 / pattern.len()) {
            adversarial_64k.extend_from_slice(&pattern);
        }
        let valid_generic = encode_template_frame(
            &ProtocolTemplate::generic_binary_example(),
            &TemplateEncodeInput {
                field_values: vec![("节点地址".to_string(), 1.0), ("通道 1".to_string(), 24.5)],
                seq: Some(1),
                device_ts_ms: Some(100),
                ..TemplateEncodeInput::default()
            },
        )
        .expect("encode valid generic frame")
        .wire_bytes;

        let mut codec = TemplateCodec::generic_binary_example();
        let mut out = Vec::new();
        let started = Instant::now();
        codec.decode(&adversarial_64k, 1_000, &mut out);
        // Feed valid frame right after the 64 KiB adversarial burst
        out.clear();
        codec.decode(&valid_generic, 2_000, &mut out);
        let elapsed_a = started.elapsed();
        assert!(
            elapsed_a.as_millis() < 500,
            "64 KiB adversarial decode took too long: {elapsed_a:?}"
        );
        let recovered_a: Vec<_> = extract_frames(&out)
            .into_iter()
            .filter(|f| f.checksum_ok == Some(true))
            .collect();
        assert_eq!(recovered_a.len(), 1, "must recover valid frame");
        assert_eq!(recovered_a[0].raw_bytes, valid_generic);
        assert_eq!(recovered_a[0].seq, Some(1));

        // (b) U16 length-field template with L_max = 4096 fed byte-by-byte with ~4 KiB of fake
        //     headers (claiming L=4096 at offset 0 and many short/medium fake headers inside),
        //     followed immediately by a real valid frame.
        let u16_tpl = ProtocolTemplate {
            version: PROTOCOL_TEMPLATE_SCHEMA_VERSION,
            name: "U16-4096".to_string(),
            description: "Adversarial byte-by-byte U16 L_max=4096 incremental lookahead test"
                .to_string(),
            header: vec![0x01],
            length_mode: FrameLengthMode::LengthField {
                offset: 1,
                width: LengthFieldWidth::U16,
                endian: ByteEndian::Big,
                extra_bytes: 5,
                max_payload: 4091,
            },
            checksum: ChecksumKind::Crc16ModbusLe,
            seq_modulus: Some(256),
            fields: vec![TemplateField {
                name: "Seq".to_string(),
                offset: 3,
                data_type: FieldDataType::U8,
                endian: ByteEndian::Big,
                scale: 1.0,
                bias: 0.0,
                unit: String::new(),
                role: FieldRole::Sequence,
                when_byte_eq: None,
                value_labels: Vec::new(),
            }],
        };

        let make_u16_frame = |seq: u8, payload_extra: &[u8]| {
            let payload_len = (1 + payload_extra.len()) as u16;
            let mut f = Vec::with_capacity(5 + usize::from(payload_len));
            f.push(0x01);
            f.extend_from_slice(&payload_len.to_be_bytes());
            f.push(seq);
            f.extend_from_slice(payload_extra);
            let crc = crc16_modbus(&f);
            f.extend_from_slice(&crc.to_le_bytes());
            f
        };

        let real_u16_frame = make_u16_frame(77, &[0xDE, 0xAD, 0xBE, 0xEF, 0x42]);
        assert_eq!(real_u16_frame.len(), 11);

        // Build ~4 KiB stream: byte 0 claims full L=4096 (payload=4091), followed by dense fake
        // headers [0x01, 0x00, 0x08, ...] every 4 bytes up to 4060 bytes, then real valid frame
        // (total 4071 < 4096, so recovery MUST occur via incremental lookahead!).
        let mut byte_stream = Vec::with_capacity(4096);
        byte_stream.push(0x01);
        byte_stream.extend_from_slice(&4091u16.to_be_bytes());
        while byte_stream.len() < 4060 {
            byte_stream.extend_from_slice(&[0x01, 0x00, 0x08, 0x55]);
        }
        byte_stream.extend_from_slice(&real_u16_frame);

        let mut u16_codec = TemplateCodec::new(u16_tpl).expect("valid U16 template");
        let mut out_b = Vec::new();
        let started_b = Instant::now();
        for &b in &byte_stream {
            u16_codec.decode(&[b], 5_000, &mut out_b);
        }
        let elapsed_b = started_b.elapsed();
        assert!(
            elapsed_b.as_millis() < 500,
            "4 KiB byte-by-byte U16 lookahead took too long: {elapsed_b:?}"
        );
        let frames_b = extract_frames(&out_b);
        assert_eq!(
            frames_b.len(),
            1,
            "must recover valid U16 frame via lookahead"
        );
        assert_eq!(frames_b[0].checksum_ok, Some(true));
        assert_eq!(frames_b[0].seq, Some(77));
        assert_eq!(frames_b[0].raw_bytes, real_u16_frame);
        assert_eq!(u16_codec.remainder_len(), 0);
    }

    #[test]
    fn test_length_field_total_frame_len_extra_bytes_zero_and_payload_plus_crc_roundtrip() {
        // Case 1: extra_bytes = 0 (LEN = total frame length including header + len + payload + CRC)
        let total_len_tpl = ProtocolTemplate {
            version: PROTOCOL_TEMPLATE_SCHEMA_VERSION,
            name: "TotalLenFrame".to_string(),
            description: "LEN equals total frame bytes (extra_bytes = 0)".to_string(),
            header: vec![0xAA, 0x55],
            length_mode: FrameLengthMode::LengthField {
                offset: 2,
                width: LengthFieldWidth::U8,
                endian: ByteEndian::Big,
                extra_bytes: 0,
                max_payload: 64,
            },
            checksum: ChecksumKind::Crc16ModbusLe,
            seq_modulus: Some(256),
            fields: vec![
                TemplateField {
                    name: "Seq".to_string(),
                    offset: 3,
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
                    name: "Temp".to_string(),
                    offset: 4,
                    data_type: FieldDataType::I16,
                    endian: ByteEndian::Big,
                    scale: 0.1,
                    bias: 0.0,
                    unit: "°C".to_string(),
                    role: FieldRole::PlotChannel,
                    when_byte_eq: None,
                    value_labels: Vec::new(),
                },
            ],
        };

        let encoded_total = encode_template_frame(
            &total_len_tpl,
            &TemplateEncodeInput {
                field_values: vec![("Temp".to_string(), 25.6)],
                seq: Some(7),
                ..TemplateEncodeInput::default()
            },
        )
        .expect("encode extra_bytes=0 template");
        // [AA 55][LEN=8][SEQ=7][TEMP=01 00][CRC16:2] -> total 8 bytes, LEN byte = 8
        assert_eq!(encoded_total.wire_bytes.len(), 8);
        assert_eq!(encoded_total.wire_bytes[2], 8);

        // Prepend corrupt undersized LEN frames (LEN=0, LEN=1, LEN=4 < min_valid 5) before valid frame
        let mut stream = vec![0xAA, 0x55, 0x00, 0xAA, 0x55, 0x01, 0xAA, 0x55, 0x04];
        stream.extend_from_slice(&encoded_total.wire_bytes);

        let mut codec = TemplateCodec::new(total_len_tpl).expect("valid extra_bytes=0 codec");
        let mut out = Vec::new();
        for &b in &stream {
            codec.decode(&[b], 10_000, &mut out);
        }
        let frames = extract_frames(&out);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].checksum_ok, Some(true));
        assert_eq!(frames[0].seq, Some(7));
        assert_eq!(frames[0].plot_channel_names, vec!["Temp (°C)".to_string()]);
        assert!((frames[0].plot_values[0] - 25.6).abs() < 1e-9);
        assert_eq!(frames[0].raw_bytes, encoded_total.wire_bytes);

        // Case 2: extra_bytes = 3 (LEN = payload + CRC, i.e., total = 3 + LEN)
        let payload_crc_tpl = ProtocolTemplate {
            version: PROTOCOL_TEMPLATE_SCHEMA_VERSION,
            name: "PayloadPlusCrcFrame".to_string(),
            description: "LEN equals payload + CRC (extra_bytes = 3)".to_string(),
            header: vec![0xAA, 0x55],
            length_mode: FrameLengthMode::LengthField {
                offset: 2,
                width: LengthFieldWidth::U8,
                endian: ByteEndian::Big,
                extra_bytes: 3,
                max_payload: 64,
            },
            checksum: ChecksumKind::Crc16ModbusLe,
            seq_modulus: Some(256),
            fields: vec![
                TemplateField {
                    name: "Seq".to_string(),
                    offset: 3,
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
                    name: "Pressure".to_string(),
                    offset: 4,
                    data_type: FieldDataType::U16,
                    endian: ByteEndian::Big,
                    scale: 0.01,
                    bias: 0.0,
                    unit: "kPa".to_string(),
                    role: FieldRole::PlotChannel,
                    when_byte_eq: None,
                    value_labels: Vec::new(),
                },
            ],
        };

        let encoded_pc = encode_template_frame(
            &payload_crc_tpl,
            &TemplateEncodeInput {
                field_values: vec![("Pressure".to_string(), 101.32)],
                seq: Some(9),
                ..TemplateEncodeInput::default()
            },
        )
        .expect("encode payload+CRC template");
        // [AA 55][LEN=5][SEQ=9][PRESS=27 94][CRC16:2] -> total 8 bytes, LEN = 8 - 3 = 5
        assert_eq!(encoded_pc.wire_bytes.len(), 8);
        assert_eq!(encoded_pc.wire_bytes[2], 5);

        let mut codec_pc = TemplateCodec::new(payload_crc_tpl).expect("valid payload+CRC codec");
        let mut out_pc = Vec::new();
        codec_pc.decode(&encoded_pc.wire_bytes, 20_000, &mut out_pc);
        let frames_pc = extract_frames(&out_pc);
        assert_eq!(frames_pc.len(), 1);
        assert_eq!(frames_pc[0].checksum_ok, Some(true));
        assert_eq!(frames_pc[0].seq, Some(9));
        assert_eq!(
            frames_pc[0].plot_channel_names,
            vec!["Pressure (kPa)".to_string()]
        );
        assert!((frames_pc[0].plot_values[0] - 101.32).abs() < 1e-9);
    }

    #[test]
    fn test_conditional_multi_message_template_preserves_fixed_plot_slots_and_units() {
        let tpl = ProtocolTemplate {
            version: PROTOCOL_TEMPLATE_SCHEMA_VERSION,
            name: "MultiMsg".to_string(),
            description: "Conditional multi-message telemetry with fixed plot slots".to_string(),
            header: vec![0xAA, 0x55],
            length_mode: FrameLengthMode::Fixed { total_bytes: 10 },
            checksum: ChecksumKind::Crc16ModbusLe,
            seq_modulus: Some(256),
            fields: vec![
                TemplateField {
                    name: "Seq".to_string(),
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
                    name: "MsgType".to_string(),
                    offset: 3,
                    data_type: FieldDataType::U8,
                    endian: ByteEndian::Big,
                    scale: 1.0,
                    bias: 0.0,
                    unit: String::new(),
                    role: FieldRole::MsgType,
                    when_byte_eq: None,
                    value_labels: vec![
                        (1, "ENV".to_string()),
                        (2, "POWER".to_string()),
                        (3, "ACK".to_string()),
                    ],
                },
                TemplateField {
                    name: "温度".to_string(),
                    offset: 4,
                    data_type: FieldDataType::I16,
                    endian: ByteEndian::Big,
                    scale: 0.1,
                    bias: 0.0,
                    unit: "°C".to_string(),
                    role: FieldRole::PlotChannel,
                    when_byte_eq: Some((3, 1)),
                    value_labels: Vec::new(),
                },
                TemplateField {
                    name: "湿度".to_string(),
                    offset: 6,
                    data_type: FieldDataType::U16,
                    endian: ByteEndian::Big,
                    scale: 0.1,
                    bias: 0.0,
                    unit: "%RH".to_string(),
                    role: FieldRole::PlotChannel,
                    when_byte_eq: Some((3, 1)),
                    value_labels: Vec::new(),
                },
                TemplateField {
                    name: "电池电压".to_string(),
                    offset: 4,
                    data_type: FieldDataType::U16,
                    endian: ByteEndian::Big,
                    scale: 0.01,
                    bias: 0.0,
                    unit: "V".to_string(),
                    role: FieldRole::PlotChannel,
                    when_byte_eq: Some((3, 2)),
                    value_labels: Vec::new(),
                },
            ],
        };

        let frame_a = encode_template_frame(
            &tpl,
            &TemplateEncodeInput {
                field_values: vec![
                    ("MsgType".to_string(), 1.0),
                    ("温度".to_string(), 25.5),
                    ("湿度".to_string(), 60.0),
                ],
                seq: Some(1),
                ..TemplateEncodeInput::default()
            },
        )
        .expect("encode frame A")
        .wire_bytes;

        let frame_b = encode_template_frame(
            &tpl,
            &TemplateEncodeInput {
                field_values: vec![("MsgType".to_string(), 2.0), ("电池电压".to_string(), 3.70)],
                seq: Some(2),
                ..TemplateEncodeInput::default()
            },
        )
        .expect("encode frame B")
        .wire_bytes;

        let frame_ack = encode_template_frame(
            &tpl,
            &TemplateEncodeInput {
                field_values: vec![("MsgType".to_string(), 3.0)],
                seq: Some(3),
                ..TemplateEncodeInput::default()
            },
        )
        .expect("encode ACK frame")
        .wire_bytes;

        let mut codec = TemplateCodec::new(tpl).expect("valid multi-msg codec");
        let mut out = Vec::new();
        codec.decode(&frame_a, 1_000, &mut out);
        codec.decode(&frame_b, 2_000, &mut out);
        codec.decode(&frame_ack, 3_000, &mut out);

        let expected_names = vec![
            "温度 (°C)".to_string(),
            "湿度 (%RH)".to_string(),
            "电池电压 (V)".to_string(),
        ];
        let topo: Vec<usize> = out
            .iter()
            .filter_map(|e| match e {
                DecodedEvent::ChannelTopologyChanged { channel_count } => Some(*channel_count),
                _ => None,
            })
            .collect();
        assert_eq!(
            topo,
            vec![3],
            "topology must stabilize once to 3 fixed slots"
        );

        let frames = extract_frames(&out);
        assert_eq!(frames.len(), 3);

        // Frame A: slots 0 & 1 active, slot 2 = NaN
        assert_eq!(frames[0].plot_channel_names, expected_names);
        assert_eq!(frames[0].plot_values.len(), 3);
        assert!((frames[0].plot_values[0] - 25.5).abs() < 1e-9);
        assert!((frames[0].plot_values[1] - 60.0).abs() < 1e-9);
        assert!(frames[0].plot_values[2].is_nan());

        // Frame B: slots 0 & 1 = NaN, slot 2 = 3.70 (ZERO aliasing onto slot 0!)
        assert_eq!(frames[1].plot_channel_names, expected_names);
        assert_eq!(frames[1].plot_values.len(), 3);
        assert!(frames[1].plot_values[0].is_nan());
        assert!(frames[1].plot_values[1].is_nan());
        assert!((frames[1].plot_values[2] - 3.70).abs() < 1e-9);

        // Frame C (ACK): no PlotChannel matched -> plot_values & plot_channel_names stay empty
        assert!(frames[2].plot_values.is_empty());
        assert!(frames[2].plot_channel_names.is_empty());
    }
}
