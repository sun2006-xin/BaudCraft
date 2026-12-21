//! Symmetric protocol frame encoder, fault injector, and FireWater/JustFloat helpers.
//!
//! Enables BaudCraft's built-in serial simulator and diagnostic test suites to synthesize real
//! wire-format streams from any user-defined [`ProtocolTemplate`] without duplicating framing or
//! checksum logic.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::ops::Range;

use baudcraft_core::{
    ByteEndian, ChecksumKind, FieldDataType, FieldRole, FrameLengthMode, LengthFieldWidth,
    MAX_WAVEFORM_CHANNELS, ProtocolTemplate, TemplateField,
};

use crate::MAX_REMAINDER_BYTES;
use crate::checksum::{crc16_ccitt, crc16_modbus, sum8, xor8};
use crate::justfloat::JUSTFLOAT_TAIL;

/// Exact IEEE 754 `f64` value equal to `2^64` (`u64::MAX as f64` rounds up to this value).
const U64_MAX_PLUS_ONE_F64: f64 = 18_446_744_073_709_551_616.0;

/// Minimum number of frames packed together by [`FaultInjection::CoalesceSticky`].
pub const MIN_COALESCE_STICKY_COUNT: usize = 2;

/// Maximum number of frames packed together by [`FaultInjection::CoalesceSticky`].
pub const MAX_COALESCE_STICKY_COUNT: usize = 5;

/// Default device timestamp step (ms) applied between consecutive extra frames in
/// [`FaultInjection::CoalesceSticky`].
pub const DEFAULT_COALESCE_TIMESTAMP_STEP_MS: u64 = 10;

/// Standard waveform synthesis shapes supported by [`evaluate_signal`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SignalWaveformKind {
    #[default]
    Fixed,
    Sine,
    Square,
    Triangle,
    Sawtooth,
    Step,
    Ramp,
    Noise,
}

#[inline]
const fn splitmix64(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Pure deterministic PRNG sample in `[-1.0, 1.0]` derived from `(seed, channel_id, tick)`.
///
/// Same inputs produce bit-identical outputs across threads and restarts, using domain-separated
/// SplitMix64 avalanche rounds so equal or swapped `(seed, channel_id)` inputs never cancel.
#[must_use]
#[allow(clippy::cast_precision_loss)]
pub fn deterministic_noise(seed: u64, channel_id: u64, tick: u64) -> f64 {
    let s0 = splitmix64(seed ^ 0xA076_1D64_78BD_642F);
    let s1 = splitmix64(s0 ^ channel_id.wrapping_mul(0xE703_7ED1_A0B4_28DB));
    let s2 = splitmix64(s1 ^ tick.wrapping_mul(0x8EBC_6AF0_9C88_C6E3));
    let mixed = splitmix64(s2);
    let top53 = mixed >> 11;
    let unit = (top53 as f64) * (1.0 / ((1u64 << 53) as f64));
    (unit * 2.0 - 1.0).clamp(-1.0, 1.0)
}

#[inline]
fn sanitize_finite_result(val: f64, fallback: f64) -> f64 {
    if val.is_finite() {
        val
    } else if val.is_infinite() {
        if val.is_sign_negative() {
            f64::MIN
        } else {
            f64::MAX
        }
    } else {
        fallback
    }
}

/// Pure deterministic signal evaluator covering 8 standard waveform shapes.
///
/// Non-finite `base`, `amplitude`, or `phase_deg` degrade safely to `0.0`, and
/// `period_frames == 0` is clamped to `1` so division by zero or `NaN` can never occur.
#[must_use]
#[allow(clippy::too_many_arguments, clippy::cast_precision_loss)]
pub fn evaluate_signal(
    kind: SignalWaveformKind,
    base: f64,
    amplitude: f64,
    period_frames: u32,
    phase_deg: f64,
    seed: u64,
    channel_id: u64,
    tick: u64,
) -> f64 {
    let base = if base.is_finite() { base } else { 0.0 };
    let amp = if amplitude.is_finite() {
        amplitude
    } else {
        0.0
    };
    let phase_deg = if phase_deg.is_finite() {
        phase_deg
    } else {
        0.0
    };
    let period_u64 = u64::from(period_frames.max(1));
    let period = period_u64 as f64;
    let raw_u = (((tick % period_u64) as f64) / period + (phase_deg / 360.0)).rem_euclid(1.0);
    let u = if !raw_u.is_finite() || raw_u >= 1.0 {
        0.0
    } else {
        raw_u
    };

    let raw_val = match kind {
        SignalWaveformKind::Fixed => base,
        SignalWaveformKind::Sine => base + amp * (std::f64::consts::TAU * u).sin(),
        SignalWaveformKind::Square => {
            if u < 0.5 {
                base + amp
            } else {
                base - amp
            }
        }
        SignalWaveformKind::Triangle => {
            let wave = if u < 0.25 {
                4.0 * u
            } else if u < 0.75 {
                2.0 - 4.0 * u
            } else {
                4.0 * u - 4.0
            };
            base + amp * wave
        }
        SignalWaveformKind::Sawtooth => base + amp * (2.0 * u - 1.0),
        SignalWaveformKind::Step => {
            if period_u64 <= 1 {
                if tick == 0 { base } else { base + amp }
            } else if (tick % period_u64) >= (period_u64 / 2) {
                base + amp
            } else {
                base
            }
        }
        SignalWaveformKind::Ramp => base + amp * ((tick as f64) / period),
        SignalWaveformKind::Noise => base + amp * deterministic_noise(seed, channel_id, tick),
    };

    sanitize_finite_result(raw_val, base)
}

/// Fault injection mode applied when generating simulated wire bytes.
#[derive(Debug, Clone, PartialEq, Default)]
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
    /// Pack `count` (clamped to `2..=5`) consecutive valid frames into a single contiguous
    /// `wire_bytes` buffer to test sticky-packet framing.
    CoalesceSticky { count: usize },
    /// Append an identical second copy of the current valid frame (same sequence and valid CRC)
    /// back-to-back in `wire_bytes`.
    DuplicateFrame,
    /// Override `field_name` to `override_value` BEFORE encoding and checksum computation,
    /// emitting a 100% CRC-valid sensor anomaly frame.
    DataSpike {
        field_name: String,
        override_value: f64,
    },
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

#[derive(Debug, Clone, Copy)]
enum ResolvedFieldValue {
    /// Physical value inverse-scaled via `(phys - bias) / scale`.
    Physical(f64),
    /// Raw non-negative integer sequence value written directly (bypassing scale/bias) to stay
    /// 100% symmetric with [`crate::TemplateCodec`]'s integer sequence extraction.
    RawSequence(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FieldProtection {
    Allowed,
    OverlapsHeader,
    OverlapsLengthField,
}

struct PreparedField {
    explicit_value: Option<ResolvedFieldValue>,
    resolve_warnings: Vec<String>,
    protection: FieldProtection,
    field_end: usize,
}

#[inline]
fn ranges_overlap(a_start: usize, a_end: usize, b: &Range<usize>) -> bool {
    a_start < b.end && b.start < a_end
}

struct SingleCleanFrame {
    clean_bytes: Vec<u8>,
    checksum_detail: String,
    warnings: Vec<String>,
}

#[allow(clippy::cast_possible_truncation)]
fn advance_seq_mod(base: u64, delta: u64, seq_modulus: Option<u64>) -> u64 {
    match seq_modulus {
        Some(modulus) if modulus > 0 => {
            let m = u128::from(modulus);
            let sum = u128::from(base % modulus) + u128::from(delta % modulus);
            (sum % m) as u64
        }
        _ => base.saturating_add(delta),
    }
}

fn resolve_base_sequence_for_coalesce(
    template: &ProtocolTemplate,
    input: &TemplateEncodeInput,
) -> Option<u64> {
    if let Some(seq) = input.seq {
        return Some(seq);
    }
    let seq_field = template
        .fields
        .iter()
        .find(|f| f.role == FieldRole::Sequence)?;
    if let Some(v) = find_field_value(&input.field_values, &seq_field.name) {
        let mut ignored = Vec::new();
        Some(clamp_sequence_f64(seq_field, v, &mut ignored))
    } else {
        Some(0)
    }
}

#[allow(clippy::cast_precision_loss)]
fn advance_timestamp_field_values(
    template: &ProtocolTemplate,
    field_values: &[(String, f64)],
    step: u64,
) -> Vec<(String, f64)> {
    let delta_ms = step.saturating_mul(DEFAULT_COALESCE_TIMESTAMP_STEP_MS) as f64;
    field_values
        .iter()
        .map(|(name, val)| {
            let is_ts = template
                .fields
                .iter()
                .any(|f| f.name == *name && f.role == FieldRole::DeviceTimestampMs);
            if is_ts && val.is_finite() {
                (name.clone(), val + delta_ms)
            } else {
                (name.clone(), *val)
            }
        })
        .collect()
}

/// Encodes a single binary protocol frame matching `template` and applies any requested
/// [`FaultInjection`].
///
/// # Sequence & Fault Conventions
/// - For fields with [`FieldRole::Sequence`], `input.seq` takes precedence over `field_values`.
/// - [`FaultInjection::SkipSequence(k)`] adds `k` to the base sequence value using overflow-safe
///   `u128` modular arithmetic under `template.seq_modulus` (if configured) before writing wire
///   bytes.
/// - [`FaultInjection::DataSpike`] replaces the targeted field's value BEFORE encoding and
///   checksum calculation, yielding a 100% CRC-valid sensor anomaly frame.
/// - [`FaultInjection::CoalesceSticky`] packs `2..=5` consecutive valid frames back-to-back into a
///   single contiguous `wire_bytes` buffer.
/// - [`FaultInjection::DuplicateFrame`] appends an identical copy of `clean_bytes` back-to-back.
///
/// # Precedence & Protected Regions
/// - Frame header (`0..header.len()`) and variable length field (`LengthField`) bytes are strictly
///   protected: any overlapping `raw_byte_overrides` or `TemplateField` writes are skipped with a
///   clear warning.
/// - Valid `raw_byte_overrides` deterministically take precedence over `field_values` at the same
///   byte offset, and conditional fields (`when_byte_eq`) resolve to a fixed point over the single
///   staging buffer.
pub fn encode_template_frame(
    template: &ProtocolTemplate,
    input: &TemplateEncodeInput,
) -> Result<EncodedFramePreview, String> {
    template.validate()?;
    let SingleCleanFrame {
        clean_bytes,
        mut checksum_detail,
        mut warnings,
    } = encode_single_clean_frame(template, input)?;

    // Apply requested fault injection to derive wire_bytes.
    let wire_bytes = match &input.fault {
        FaultInjection::None
        | FaultInjection::SkipSequence(_)
        | FaultInjection::DataSpike { .. } => clean_bytes.clone(),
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
        FaultInjection::DuplicateFrame => {
            let mut dup = Vec::with_capacity(clean_bytes.len().saturating_mul(2));
            dup.extend_from_slice(&clean_bytes);
            dup.extend_from_slice(&clean_bytes);
            checksum_detail = format!("重复帧 ×2 (同序号，校验有效) · {checksum_detail}");
            dup
        }
        FaultInjection::CoalesceSticky { count } => {
            let effective_count =
                (*count).clamp(MIN_COALESCE_STICKY_COUNT, MAX_COALESCE_STICKY_COUNT);
            if *count != effective_count {
                warnings.push(format!(
                    "粘包合并帧数 {count} 超出支持范围 ({MIN_COALESCE_STICKY_COUNT}..={MAX_COALESCE_STICKY_COUNT})，已钳位至 {effective_count}"
                ));
            }
            let base_seq = resolve_base_sequence_for_coalesce(template, input);
            let mut sticky = Vec::with_capacity(clean_bytes.len().saturating_mul(effective_count));
            sticky.extend_from_slice(&clean_bytes);

            for idx in 1..effective_count {
                let step = idx as u64;
                let next_seq = base_seq.map(|s| advance_seq_mod(s, step, template.seq_modulus));
                let next_ts = input.device_ts_ms.map(|ts| {
                    ts.saturating_add(step.saturating_mul(DEFAULT_COALESCE_TIMESTAMP_STEP_MS))
                });
                let next_field_values = if input.device_ts_ms.is_none() {
                    advance_timestamp_field_values(template, &input.field_values, step)
                } else {
                    input.field_values.clone()
                };
                let extra_input = TemplateEncodeInput {
                    field_values: next_field_values,
                    raw_byte_overrides: input.raw_byte_overrides.clone(),
                    seq: next_seq,
                    device_ts_ms: next_ts,
                    fault: FaultInjection::None,
                };
                let extra = encode_single_clean_frame(template, &extra_input)?;
                sticky.extend_from_slice(&extra.clean_bytes);
                for w in extra.warnings {
                    if !warnings.contains(&w) {
                        warnings.push(w);
                    }
                }
            }

            checksum_detail = format!(
                "粘包合并 {effective_count} 帧 ({} B)，逐帧校验有效",
                sticky.len()
            );
            sticky
        }
    };

    Ok(EncodedFramePreview {
        wire_bytes,
        clean_bytes,
        checksum_detail,
        warnings,
    })
}

/// Encodes `1..=MAX_COALESCE_STICKY_COUNT` caller-supplied [`TemplateEncodeInput`]s as clean valid
/// frames and concatenates all of them into a single contiguous `wire_bytes` buffer (sticky-packet
/// burst).
///
/// Allows callers such as the interactive simulator to pass exact per-frame evaluated signals,
/// sequence numbers, and timestamps for each coalesced frame. Returns `Err` if `inputs` is empty
/// or exceeds [`MAX_COALESCE_STICKY_COUNT`].
pub fn encode_coalesced_template_frames(
    template: &ProtocolTemplate,
    inputs: &[TemplateEncodeInput],
) -> Result<EncodedFramePreview, String> {
    template.validate()?;
    if inputs.is_empty() {
        return Err("粘包合并编码失败：至少需要 1 帧输入".to_string());
    }
    if inputs.len() > MAX_COALESCE_STICKY_COUNT {
        return Err(format!(
            "粘包合并编码失败：输入帧数 {} 超过上限 {MAX_COALESCE_STICKY_COUNT}",
            inputs.len()
        ));
    }

    let mut wire_bytes = Vec::new();
    let mut first_clean_bytes = Vec::new();
    let mut warnings = Vec::new();

    for (idx, item) in inputs.iter().enumerate() {
        if !matches!(
            item.fault,
            FaultInjection::None
                | FaultInjection::SkipSequence(_)
                | FaultInjection::DataSpike { .. }
        ) {
            warnings.push(format!(
                "粘包合并第 {} 帧忽略线缆级故障 {:?}，保持逐帧校验有效",
                idx + 1,
                item.fault
            ));
        }
        let frame = encode_single_clean_frame(template, item)?;
        if idx == 0 {
            first_clean_bytes = frame.clean_bytes.clone();
        }
        wire_bytes.extend_from_slice(&frame.clean_bytes);
        warnings.extend(frame.warnings);
    }

    let checksum_detail = format!(
        "粘包合并 {} 帧 ({} B)，逐帧校验有效",
        inputs.len(),
        wire_bytes.len()
    );

    Ok(EncodedFramePreview {
        wire_bytes,
        clean_bytes: first_clean_bytes,
        checksum_detail,
        warnings,
    })
}

fn encode_single_clean_frame(
    template: &ProtocolTemplate,
    input: &TemplateEncodeInput,
) -> Result<SingleCleanFrame, String> {
    let checksum_len = template.checksum.byte_len();
    let min_frame_len = template.min_frame_len();
    let max_frame_len = template.max_frame_len();
    let max_data_end = max_frame_len.saturating_sub(checksum_len);
    let min_data_end = min_frame_len.saturating_sub(checksum_len);
    let header_len = template.header.len();
    let header_range = 0..header_len;

    let len_range = match template.length_mode {
        FrameLengthMode::Fixed { .. } => None,
        FrameLengthMode::LengthField { offset, width, .. } => {
            Some(offset..offset.saturating_add(width.byte_len()))
        }
    };

    let mut warnings = Vec::new();

    // Validate optional pre-encoding DataSpike override BEFORE resolving fields & checksum.
    let active_spike: Option<(&str, f64)> = match &input.fault {
        FaultInjection::DataSpike {
            field_name,
            override_value,
        } => {
            if !override_value.is_finite() {
                warnings.push(format!(
                    "合法校验突跳字段 '{field_name}' 的目标值 {override_value} 非有限数值，已忽略本次突跳"
                ));
                None
            } else if !template.fields.iter().any(|f| f.name == *field_name) {
                warnings.push(format!(
                    "合法校验突跳指定的字段 '{field_name}' 不存在于当前模板，已忽略本次突跳"
                ));
                None
            } else {
                Some((field_name.as_str(), *override_value))
            }
        }
        _ => None,
    };

    // Step 1: Validate & deduplicate `raw_byte_overrides` (last override wins per offset).
    // Strictly reject overrides hitting frame header, LengthField, or checksum/out-of-bounds area.
    let mut valid_overrides: BTreeMap<usize, u8> = BTreeMap::new();
    for &(offset, val) in &input.raw_byte_overrides {
        if offset < header_len {
            warnings.push(format!(
                "原始字节覆盖 offset={offset} 命中帧头区域 (0..{header_len})，已跳过"
            ));
            continue;
        }
        if let Some(ref lr) = len_range
            && lr.contains(&offset)
        {
            warnings.push(format!(
                "原始字节覆盖 offset={offset} 命中长度字段区域 ({}..{})，已跳过",
                lr.start, lr.end
            ));
            continue;
        }
        if offset >= max_data_end {
            warnings.push(format!(
                "忽略越界或落入校验区的原始字节覆盖：偏移 {offset} >= 非校验区上限 {max_data_end}"
            ));
            continue;
        }
        valid_overrides.insert(offset, val);
    }

    // Pre-resolve explicit field values and classify protected-region overlaps once.
    let mut prepared = Vec::with_capacity(template.fields.len());
    for field in &template.fields {
        let field_end = field.offset.saturating_add(field.data_type.byte_len());
        let protection = if ranges_overlap(field.offset, field_end, &header_range) {
            FieldProtection::OverlapsHeader
        } else if len_range
            .as_ref()
            .is_some_and(|lr| ranges_overlap(field.offset, field_end, lr))
        {
            FieldProtection::OverlapsLengthField
        } else {
            FieldProtection::Allowed
        };

        let mut resolve_warnings = Vec::new();
        let explicit_value = resolve_explicit_field_value(
            field,
            template,
            input,
            active_spike,
            &mut resolve_warnings,
        )?;
        prepared.push(PreparedField {
            explicit_value,
            resolve_warnings,
            protection,
            field_end,
        });
    }

    // Step 2: Single-truth fixed-point staging resolution.
    // Conditional fields react to both earlier/chained field writes and `valid_overrides`,
    // while `valid_overrides` deterministically win over field values on every iteration.
    let mut staging = vec![0u8; max_data_end];
    staging[..header_len].copy_from_slice(&template.header);
    for (&off, &val) in &valid_overrides {
        staging[off] = val;
    }

    let mut auto_cond: BTreeMap<usize, u8> = BTreeMap::new();
    let max_iters = template.fields.len().saturating_add(2);
    let mut final_field_warnings = Vec::new();

    for _ in 0..max_iters {
        let mut next_staging = vec![0u8; max_data_end];
        let mut explicit_written = vec![false; max_data_end];
        let mut iter_field_warnings = Vec::new();

        next_staging[..header_len].copy_from_slice(&template.header);
        for (&off, &val) in &auto_cond {
            next_staging[off] = val;
        }

        let cond_matched: Vec<bool> = template
            .fields
            .iter()
            .map(|field| match field.when_byte_eq {
                None => true,
                Some((cond_off, cond_val)) => {
                    cond_off < max_data_end && staging[cond_off] == cond_val
                }
            })
            .collect();

        // Sub-pass A: Write active allowed fields with explicit inputs.
        for ((field, prep), &matched) in template
            .fields
            .iter()
            .zip(prepared.iter())
            .zip(cond_matched.iter())
        {
            if !matched
                || prep.protection != FieldProtection::Allowed
                || prep.field_end > max_data_end
            {
                continue;
            }
            if let Some(val) = prep.explicit_value {
                let encoded = encode_resolved_field_bytes(field, val, &mut iter_field_warnings)?;
                next_staging[field.offset..prep.field_end].copy_from_slice(&encoded);
                for flag in &mut explicit_written[field.offset..prep.field_end] {
                    *flag = true;
                }
            }
        }

        // Sub-pass B: Write active allowed fields without explicit inputs, preserving bytes
        // controlled by `valid_overrides`, `auto_cond`, or explicit field writes.
        for ((field, prep), &matched) in template
            .fields
            .iter()
            .zip(prepared.iter())
            .zip(cond_matched.iter())
        {
            if !matched
                || prep.protection != FieldProtection::Allowed
                || prep.field_end > max_data_end
                || prep.explicit_value.is_some()
            {
                continue;
            }
            let protected = (field.offset..prep.field_end).any(|idx| {
                valid_overrides.contains_key(&idx)
                    || auto_cond.contains_key(&idx)
                    || explicit_written[idx]
            });
            if protected {
                continue;
            }
            let encoded = encode_resolved_field_bytes(
                field,
                default_field_value(field),
                &mut iter_field_warnings,
            )?;
            next_staging[field.offset..prep.field_end].copy_from_slice(&encoded);
        }

        // Sub-pass C: Apply valid raw byte overrides ON TOP so raw overrides always win over
        // field values deterministically.
        for (&off, &val) in &valid_overrides {
            next_staging[off] = val;
        }

        // Sub-pass D: Auto-populate condition bytes for explicitly supplied conditional fields
        // whose condition byte is not protected, not owned by an inactive or explicitly supplied
        // field, and not already explicitly controlled.
        let mut added_auto_cond = false;
        for (field, prep) in template.fields.iter().zip(prepared.iter()) {
            let Some((cond_off, cond_val)) = field.when_byte_eq else {
                continue;
            };
            if prep.explicit_value.is_none() || prep.protection != FieldProtection::Allowed {
                continue;
            }
            if cond_off >= max_data_end || next_staging[cond_off] == cond_val {
                continue;
            }
            let overlaps_len = len_range
                .as_ref()
                .is_some_and(|range| range.contains(&cond_off));
            let blocked_by_field = template
                .fields
                .iter()
                .zip(prepared.iter())
                .zip(cond_matched.iter())
                .any(|((f, p), &matched)| {
                    cond_off >= f.offset
                        && cond_off < p.field_end
                        && (!matched || p.explicit_value.is_some())
                });
            if cond_off >= header_len
                && !overlaps_len
                && !blocked_by_field
                && !valid_overrides.contains_key(&cond_off)
                && !explicit_written[cond_off]
                && !auto_cond.contains_key(&cond_off)
            {
                auto_cond.insert(cond_off, cond_val);
                next_staging[cond_off] = cond_val;
                added_auto_cond = true;
            }
        }

        final_field_warnings = iter_field_warnings;
        if next_staging == staging && !added_auto_cond {
            break;
        }
        staging = next_staging;
    }

    // Step 3: Compute final `required_data_end` and emit per-field diagnostic warnings once.
    let mut required_data_end = min_data_end;
    for &off in valid_overrides.keys() {
        required_data_end = required_data_end.max(off.saturating_add(1));
    }
    for &off in auto_cond.keys() {
        required_data_end = required_data_end.max(off.saturating_add(1));
    }

    let mut spike_applied = false;
    for (field, prep) in template.fields.iter().zip(prepared.iter()) {
        if let Some((cond_off, cond_val)) = field.when_byte_eq {
            if cond_off >= max_data_end {
                warnings.push(format!(
                    "跳过条件字段 '{}'：条件字节偏移 {cond_off} 超出非校验区上限 {max_data_end}",
                    field.name
                ));
                continue;
            }
            if staging[cond_off] != cond_val {
                if prep.explicit_value.is_some() {
                    let actual = staging[cond_off];
                    warnings.push(format!(
                        "跳过条件字段 '{}'：条件字节 [{cond_off}] = 0x{actual:02X} != 0x{cond_val:02X}",
                        field.name
                    ));
                }
                continue;
            }
        }

        match prep.protection {
            FieldProtection::OverlapsHeader => {
                warnings.push(format!(
                    "跳过与帧头区域 (0..{header_len}) 重叠的字段 '{}' ({}..{})",
                    field.name, field.offset, prep.field_end
                ));
                continue;
            }
            FieldProtection::OverlapsLengthField => {
                if let Some(ref lr) = len_range {
                    warnings.push(format!(
                        "跳过与长度字段区域 ({}..{}) 重叠的字段 '{}' ({}..{})",
                        lr.start, lr.end, field.name, field.offset, prep.field_end
                    ));
                }
                continue;
            }
            FieldProtection::Allowed => {}
        }

        if prep.field_end > max_data_end {
            warnings.push(format!(
                "跳过越界字段 '{}' ({}..{} 超出数据区 {max_data_end})",
                field.name, field.offset, prep.field_end
            ));
            continue;
        }

        if active_spike.is_some_and(|(name, _)| name == field.name) {
            spike_applied = true;
        }

        warnings.extend(prep.resolve_warnings.iter().cloned());
        required_data_end = required_data_end.max(prep.field_end);
        if let Some((cond_off, _)) = field.when_byte_eq {
            required_data_end = required_data_end.max(cond_off.saturating_add(1));
        }
    }
    warnings.extend(final_field_warnings);

    // Step 4: Determine final frame length and construct `clean_bytes` directly from `staging`.
    let (total_len, payload_len_opt) = match template.length_mode {
        FrameLengthMode::Fixed { total_bytes } => (total_bytes, None),
        FrameLengthMode::LengthField {
            extra_bytes,
            max_payload,
            ..
        } => {
            let required_total = required_data_end
                .checked_add(checksum_len)
                .ok_or_else(|| "模板总帧长计算溢出".to_string())?;
            let total = required_total.max(min_frame_len);
            let raw_len_val = total.checked_sub(extra_bytes).ok_or_else(|| {
                format!("计算所得总帧长 {total} 小于固定附加字节数 {extra_bytes}")
            })?;
            if raw_len_val > max_payload {
                return Err(format!(
                    "计算所得长度字段值 {raw_len_val} 超过模板允许上限 {max_payload}"
                ));
            }
            if total < min_frame_len || total > max_frame_len {
                return Err(format!(
                    "计算所得总帧长 {total} 字节超出模板范围 ({min_frame_len}..={max_frame_len})"
                ));
            }
            (total, Some(raw_len_val))
        }
    };

    let data_end = total_len.saturating_sub(checksum_len);
    let mut buf = vec![0u8; total_len];
    buf[..data_end].copy_from_slice(&staging[..data_end]);
    buf[..header_len].copy_from_slice(&template.header);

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
    if spike_applied && let Some((spike_field, spike_val)) = active_spike {
        checksum_detail = format!("合法校验突跳 ({spike_field}={spike_val}) · {checksum_detail}");
    }

    Ok(SingleCleanFrame {
        clean_bytes: buf,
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

fn default_field_value(field: &TemplateField) -> ResolvedFieldValue {
    if field.role == FieldRole::Sequence
        && !matches!(field.data_type, FieldDataType::F32 | FieldDataType::F64)
    {
        ResolvedFieldValue::RawSequence(0)
    } else {
        ResolvedFieldValue::Physical(0.0)
    }
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn clamp_sequence_f64(field: &TemplateField, v: f64, warnings: &mut Vec<String>) -> u64 {
    if !v.is_finite() {
        if v.is_infinite() && v.is_sign_positive() {
            warnings.push(format!(
                "序号字段 '{}' 的输入值 {v} 非有限数值，已钳位至 {}",
                field.name,
                u64::MAX
            ));
            return u64::MAX;
        }
        warnings.push(format!(
            "序号字段 '{}' 的输入值 {v} 非有限数值，已钳位至 0",
            field.name
        ));
        return 0;
    }
    if v < 0.0 {
        warnings.push(format!(
            "序号字段 '{}' 的输入值 {v} 小于 0，已钳位至 0",
            field.name
        ));
        return 0;
    }
    if v >= U64_MAX_PLUS_ONE_F64 {
        warnings.push(format!(
            "序号字段 '{}' 的输入值 {v} 超出 u64 上限，已钳位至 {}",
            field.name,
            u64::MAX
        ));
        return u64::MAX;
    }
    let rounded = v.round();
    if rounded >= U64_MAX_PLUS_ONE_F64 {
        warnings.push(format!(
            "序号字段 '{}' 的输入值 {v} 超出 u64 上限，已钳位至 {}",
            field.name,
            u64::MAX
        ));
        return u64::MAX;
    }
    rounded as u64
}

#[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
fn resolve_explicit_field_value(
    field: &TemplateField,
    template: &ProtocolTemplate,
    input: &TemplateEncodeInput,
    active_spike: Option<(&str, f64)>,
    warnings: &mut Vec<String>,
) -> Result<Option<ResolvedFieldValue>, String> {
    let spike_override = active_spike.and_then(|(name, val)| (name == field.name).then_some(val));

    match field.role {
        FieldRole::Sequence => {
            if let Some(spike_val) = spike_override {
                let raw_seq = clamp_sequence_f64(field, spike_val, warnings);
                let effective = advance_seq_mod(raw_seq, 0, template.seq_modulus);
                return if matches!(field.data_type, FieldDataType::F32 | FieldDataType::F64) {
                    Ok(Some(ResolvedFieldValue::Physical(effective as f64)))
                } else {
                    Ok(Some(ResolvedFieldValue::RawSequence(effective)))
                };
            }
            let skip = match input.fault {
                FaultInjection::SkipSequence(k) => k,
                _ => 0,
            };
            let base_opt = if let Some(seq) = input.seq {
                Some(seq)
            } else if let Some(v) = find_field_value(&input.field_values, &field.name) {
                Some(clamp_sequence_f64(field, v, warnings))
            } else if skip > 0 {
                Some(0)
            } else {
                None
            };

            let Some(base) = base_opt else {
                return Ok(None);
            };
            let effective = advance_seq_mod(base, skip, template.seq_modulus);
            if matches!(field.data_type, FieldDataType::F32 | FieldDataType::F64) {
                Ok(Some(ResolvedFieldValue::Physical(effective as f64)))
            } else {
                Ok(Some(ResolvedFieldValue::RawSequence(effective)))
            }
        }
        FieldRole::DeviceTimestampMs => {
            if let Some(spike_val) = spike_override {
                return Ok(Some(ResolvedFieldValue::Physical(spike_val)));
            }
            if let Some(ts_ms) = input.device_ts_ms {
                return Ok(Some(ResolvedFieldValue::Physical(ts_ms as f64)));
            }
            if let Some(v) = find_field_value(&input.field_values, &field.name) {
                if !v.is_finite() {
                    return Err(format!(
                        "设备时间字段 '{}' 的输入值 {v} 非有限数值",
                        field.name
                    ));
                }
                return Ok(Some(ResolvedFieldValue::Physical(v)));
            }
            Ok(None)
        }
        FieldRole::NodeId | FieldRole::MsgType | FieldRole::PlotChannel | FieldRole::Field => {
            if let Some(spike_val) = spike_override {
                return Ok(Some(ResolvedFieldValue::Physical(spike_val)));
            }
            if let Some(v) = find_field_value(&input.field_values, &field.name) {
                if !v.is_finite() {
                    return Err(format!("字段 '{}' 的物理值 {v} 非有限数值", field.name));
                }
                return Ok(Some(ResolvedFieldValue::Physical(v)));
            }
            Ok(None)
        }
    }
}

fn encode_resolved_field_bytes(
    field: &TemplateField,
    value: ResolvedFieldValue,
    warnings: &mut Vec<String>,
) -> Result<Vec<u8>, String> {
    match value {
        ResolvedFieldValue::Physical(phys) => encode_field_bytes(field, phys, warnings),
        ResolvedFieldValue::RawSequence(seq) => Ok(encode_raw_sequence_bytes(field, seq, warnings)),
    }
}

#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
fn encode_raw_sequence_bytes(
    field: &TemplateField,
    seq: u64,
    warnings: &mut Vec<String>,
) -> Vec<u8> {
    let clamp_u64 = |max_val: u64, warnings: &mut Vec<String>| -> u64 {
        if seq > max_val {
            warnings.push(format!(
                "字段 '{}' 原始序号值 {seq} 高于 {:?} 上限 {max_val}，已钳位",
                field.name, field.data_type
            ));
            max_val
        } else {
            seq
        }
    };

    match field.data_type {
        FieldDataType::U8 => vec![clamp_u64(u64::from(u8::MAX), warnings) as u8],
        FieldDataType::I8 => {
            let v = clamp_u64(i8::MAX as u64, warnings) as i8;
            v.to_be_bytes().to_vec()
        }
        FieldDataType::U16 => {
            let v = clamp_u64(u64::from(u16::MAX), warnings) as u16;
            match field.endian {
                ByteEndian::Big => v.to_be_bytes().to_vec(),
                ByteEndian::Little => v.to_le_bytes().to_vec(),
            }
        }
        FieldDataType::I16 => {
            let v = clamp_u64(i16::MAX as u64, warnings) as i16;
            match field.endian {
                ByteEndian::Big => v.to_be_bytes().to_vec(),
                ByteEndian::Little => v.to_le_bytes().to_vec(),
            }
        }
        FieldDataType::U32 => {
            let v = clamp_u64(u64::from(u32::MAX), warnings) as u32;
            match field.endian {
                ByteEndian::Big => v.to_be_bytes().to_vec(),
                ByteEndian::Little => v.to_le_bytes().to_vec(),
            }
        }
        FieldDataType::I32 => {
            let v = clamp_u64(i32::MAX as u64, warnings) as i32;
            match field.endian {
                ByteEndian::Big => v.to_be_bytes().to_vec(),
                ByteEndian::Little => v.to_le_bytes().to_vec(),
            }
        }
        FieldDataType::F32 => {
            let v = seq as f32;
            match field.endian {
                ByteEndian::Big => v.to_be_bytes().to_vec(),
                ByteEndian::Little => v.to_le_bytes().to_vec(),
            }
        }
        FieldDataType::F64 => {
            let v = seq as f64;
            match field.endian {
                ByteEndian::Big => v.to_be_bytes().to_vec(),
                ByteEndian::Little => v.to_le_bytes().to_vec(),
            }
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

    let sanitized_prefix = if let Some(raw_prefix) = prefix {
        if raw_prefix
            .chars()
            .any(|c| matches!(c, ':' | ',' | '\n' | '\r') || c.is_control())
        {
            return Err("FireWater 编码失败：前缀不能包含 ':'、','、换行符或控制字符".to_string());
        }
        let trimmed = raw_prefix.trim_matches([' ', '\t']);
        if trimmed.len() >= MAX_REMAINDER_BYTES {
            return Err(format!(
                "FireWater 编码失败：前缀长度 {} 字节超过解码器行上限 {MAX_REMAINDER_BYTES} 字节",
                trimmed.len()
            ));
        }
        (!trimmed.is_empty()).then_some(trimmed)
    } else {
        None
    };

    let mut line = String::with_capacity(
        sanitized_prefix
            .map_or(0, |p| p.len().saturating_add(1))
            .saturating_add(channels.len().saturating_mul(10))
            .saturating_add(16),
    );
    if let Some(p) = sanitized_prefix {
        line.push_str(p);
        line.push(':');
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
        if line.len() >= MAX_REMAINDER_BYTES {
            return Err(format!(
                "FireWater 编码失败：输出行长度超过解码器上限 {MAX_REMAINDER_BYTES} 字节"
            ));
        }
    }
    line.push('\n');
    if line.len() > MAX_REMAINDER_BYTES {
        return Err(format!(
            "FireWater 编码失败：输出行长度 {} 字节超过解码器上限 {MAX_REMAINDER_BYTES} 字节",
            line.len()
        ));
    }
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

    #[test]
    fn test_protected_header_and_length_field_guards_for_overrides_and_fields() {
        // 1. raw_byte_overrides targeting header (0..2) and LengthField (4..5) must be skipped
        //    with warnings while preserving header and length integrity.
        let tpl = ProtocolTemplate::generic_binary_example();
        let encoded = encode_template_frame(
            &tpl,
            &TemplateEncodeInput {
                field_values: vec![("节点地址".to_string(), 7.0), ("通道 1".to_string(), 12.50)],
                raw_byte_overrides: vec![(0, 0x00), (1, 0xFF), (4, 0x99)],
                seq: Some(9),
                device_ts_ms: Some(500),
                fault: FaultInjection::None,
            },
        )
        .expect("encode with protected overrides");

        assert!(
            encoded
                .warnings
                .iter()
                .any(|w| w.contains("offset=0") && w.contains("帧头区域")),
            "expected header warning for offset=0, got: {:?}",
            encoded.warnings
        );
        assert!(
            encoded
                .warnings
                .iter()
                .any(|w| w.contains("offset=1") && w.contains("帧头区域")),
            "expected header warning for offset=1, got: {:?}",
            encoded.warnings
        );
        assert!(
            encoded
                .warnings
                .iter()
                .any(|w| w.contains("offset=4") && w.contains("长度字段区域")),
            "expected length-field warning for offset=4, got: {:?}",
            encoded.warnings
        );
        assert_eq!(&encoded.clean_bytes[0..2], &[0xAA, 0x55]);
        assert_eq!(encoded.clean_bytes[4], 8);

        let (_ev, rec) = decode_single_frame(&tpl, &encoded.wire_bytes);
        let rec = rec.expect("decoded intact frame");
        assert_eq!(rec.checksum_ok, Some(true));
        assert_eq!(rec.node_id.as_deref(), Some("0x07"));
        assert_eq!(rec.seq, Some(9));
        assert!((rec.plot_values[0] - 12.50).abs() < 1e-9);

        // 2. Template fields overlapping header (0..2) or LengthField (4..5) must be skipped
        //    with warnings without corrupting frame framing.
        let overlap_tpl = ProtocolTemplate {
            version: PROTOCOL_TEMPLATE_SCHEMA_VERSION,
            name: "ProtectedFieldOverlap".to_string(),
            description: String::new(),
            header: vec![0xAA, 0x55],
            length_mode: FrameLengthMode::LengthField {
                offset: 4,
                width: LengthFieldWidth::U8,
                endian: ByteEndian::Big,
                extra_bytes: 7, // header(2) + pad(2) + len(1) + crc(2)
                max_payload: 32,
            },
            checksum: ChecksumKind::Crc16ModbusLe,
            seq_modulus: None,
            fields: vec![
                TemplateField {
                    name: "bad_header_field".to_string(),
                    offset: 1, // 1..3 overlaps header 0..2
                    data_type: FieldDataType::U16,
                    endian: ByteEndian::Big,
                    scale: 1.0,
                    bias: 0.0,
                    unit: String::new(),
                    role: FieldRole::Field,
                    when_byte_eq: None,
                    value_labels: Vec::new(),
                },
                TemplateField {
                    name: "bad_len_field".to_string(),
                    offset: 3, // 3..5 overlaps LengthField 4..5
                    data_type: FieldDataType::U16,
                    endian: ByteEndian::Big,
                    scale: 1.0,
                    bias: 0.0,
                    unit: String::new(),
                    role: FieldRole::Field,
                    when_byte_eq: None,
                    value_labels: Vec::new(),
                },
                TemplateField {
                    name: "good_val".to_string(),
                    offset: 5,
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

        let overlap_encoded = encode_template_frame(
            &overlap_tpl,
            &TemplateEncodeInput {
                field_values: vec![
                    ("bad_header_field".to_string(), 0x1122 as f64),
                    ("bad_len_field".to_string(), 0x3344 as f64),
                    ("good_val".to_string(), 0x0567 as f64),
                ],
                ..TemplateEncodeInput::default()
            },
        )
        .expect("encode with overlapping fields");

        assert!(
            overlap_encoded
                .warnings
                .iter()
                .any(|w| w.contains("bad_header_field") && w.contains("帧头区域")),
            "expected header-overlap field warning, got: {:?}",
            overlap_encoded.warnings
        );
        assert!(
            overlap_encoded
                .warnings
                .iter()
                .any(|w| w.contains("bad_len_field") && w.contains("长度字段区域")),
            "expected length-overlap field warning, got: {:?}",
            overlap_encoded.warnings
        );
        assert_eq!(&overlap_encoded.clean_bytes[0..2], &[0xAA, 0x55]);
        assert_eq!(overlap_encoded.clean_bytes[4], 2); // only good_val (2B) in payload
        let (_ev2, rec2) = decode_single_frame(&overlap_tpl, &overlap_encoded.wire_bytes);
        let rec2 = rec2.expect("decoded overlap-guarded frame");
        assert_eq!(rec2.checksum_ok, Some(true));
        assert_eq!(rec2.plot_values, vec![f64::from(0x0567u16)]);
    }

    #[test]
    fn test_when_byte_eq_zero_past_min_and_field_end_extends_frame_for_symmetric_decode() {
        let tpl = ProtocolTemplate {
            version: PROTOCOL_TEMPLATE_SCHEMA_VERSION,
            name: "CondZeroExtend".to_string(),
            description: String::new(),
            header: vec![0xAA, 0x55],
            length_mode: FrameLengthMode::LengthField {
                offset: 2,
                width: LengthFieldWidth::U8,
                endian: ByteEndian::Big,
                extra_bytes: 5, // header(2) + len(1) + crc(2) => min_data_end = 3
                max_payload: 32,
            },
            checksum: ChecksumKind::Crc16ModbusLe,
            seq_modulus: None,
            fields: vec![TemplateField {
                name: "cond_zero_field".to_string(),
                offset: 3, // field_end = 4
                data_type: FieldDataType::U8,
                endian: ByteEndian::Big,
                scale: 1.0,
                bias: 0.0,
                unit: String::new(),
                role: FieldRole::PlotChannel,
                // cond_off = 10 is strictly past both min_data_end (3) and field_end (4),
                // and matches default zero byte 0x00.
                when_byte_eq: Some((10, 0x00)),
                value_labels: Vec::new(),
            }],
        };

        let encoded = encode_template_frame(
            &tpl,
            &TemplateEncodeInput {
                field_values: vec![("cond_zero_field".to_string(), 77.0)],
                ..TemplateEncodeInput::default()
            },
        )
        .expect("encode cond_zero_field");

        assert!(
            encoded.warnings.is_empty(),
            "warnings: {:?}",
            encoded.warnings
        );
        // data_end must be at least cond_off + 1 = 11 => payload_len = 11 - 3 = 8, total = 13
        assert_eq!(encoded.clean_bytes.len(), 13);
        assert_eq!(encoded.clean_bytes[2], 8);
        assert_eq!(encoded.clean_bytes[3], 77);
        assert_eq!(encoded.clean_bytes[10], 0x00);

        let (_ev, rec) = decode_single_frame(&tpl, &encoded.wire_bytes);
        let rec = rec.expect("decoded cond_zero frame");
        assert_eq!(rec.checksum_ok, Some(true));
        assert_eq!(rec.plot_values, vec![77.0]);
        assert_eq!(rec.fields.len(), 1);
        assert_eq!(rec.fields[0].name, "cond_zero_field");
        assert_eq!(rec.fields[0].numeric_value, Some(77.0));
    }

    #[test]
    fn test_raw_byte_override_precedence_and_chained_conditional_fixed_point() {
        // Fields listed in reverse dependency order [C, B, A] to prove order-independent
        // fixed-point convergence.
        let tpl = ProtocolTemplate {
            version: PROTOCOL_TEMPLATE_SCHEMA_VERSION,
            name: "ChainedCondAndPrecedence".to_string(),
            description: String::new(),
            header: vec![0xAA, 0x55],
            length_mode: FrameLengthMode::LengthField {
                offset: 2,
                width: LengthFieldWidth::U8,
                endian: ByteEndian::Big,
                extra_bytes: 5, // header(2) + len(1) + crc(2)
                max_payload: 32,
            },
            checksum: ChecksumKind::Crc16ModbusLe,
            seq_modulus: None,
            fields: vec![
                TemplateField {
                    name: "field_c".to_string(),
                    offset: 5,
                    data_type: FieldDataType::U8,
                    endian: ByteEndian::Big,
                    scale: 1.0,
                    bias: 0.0,
                    unit: String::new(),
                    role: FieldRole::PlotChannel,
                    when_byte_eq: Some((4, 0x09)),
                    value_labels: Vec::new(),
                },
                TemplateField {
                    name: "field_b".to_string(),
                    offset: 4,
                    data_type: FieldDataType::U8,
                    endian: ByteEndian::Big,
                    scale: 1.0,
                    bias: 0.0,
                    unit: String::new(),
                    role: FieldRole::Field,
                    when_byte_eq: Some((3, 0x02)),
                    value_labels: Vec::new(),
                },
                TemplateField {
                    name: "field_a".to_string(),
                    offset: 3,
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
                    name: "word_val".to_string(),
                    offset: 6,
                    data_type: FieldDataType::U16,
                    endian: ByteEndian::Big,
                    scale: 1.0,
                    bias: 0.0,
                    unit: String::new(),
                    role: FieldRole::Field,
                    when_byte_eq: None,
                    value_labels: Vec::new(),
                },
            ],
        };

        // Case 1: Chained activation A(3)=0x02 -> B(4)=0x09 -> C(5)=0x77, PLUS raw_byte_override
        // winning over explicit `word_val` on byte 6 (duplicate override keeps last value 0xAB).
        let enc1 = encode_template_frame(
            &tpl,
            &TemplateEncodeInput {
                field_values: vec![
                    ("field_a".to_string(), 2.0),
                    ("field_b".to_string(), 9.0),
                    ("field_c".to_string(), 119.0),
                    ("word_val".to_string(), f64::from(0x1234u16)),
                ],
                raw_byte_overrides: vec![(6, 0x99), (6, 0xAB)],
                ..TemplateEncodeInput::default()
            },
        )
        .expect("encode chained + override precedence");
        assert!(enc1.warnings.is_empty(), "warnings: {:?}", enc1.warnings);
        assert_eq!(&enc1.clean_bytes[3..8], &[0x02, 0x09, 0x77, 0xAB, 0x34]);

        let (_ev1, rec1) = decode_single_frame(&tpl, &enc1.wire_bytes);
        let rec1 = rec1.expect("decoded chained frame");
        assert_eq!(rec1.checksum_ok, Some(true));
        assert_eq!(rec1.plot_values, vec![119.0]);
        let word = rec1
            .fields
            .iter()
            .find(|f| f.name == "word_val")
            .expect("word_val decoded");
        assert_eq!(word.numeric_value, Some(f64::from(0xAB34u16)));

        // Case 2: raw_byte_override at offset 3 overrides `field_a = 2.0` to 0x05, disabling
        // downstream chained fields `field_b` and `field_c` deterministically.
        let enc2 = encode_template_frame(
            &tpl,
            &TemplateEncodeInput {
                field_values: vec![
                    ("field_a".to_string(), 2.0),
                    ("field_b".to_string(), 9.0),
                    ("field_c".to_string(), 119.0),
                ],
                raw_byte_overrides: vec![(3, 0x05)],
                ..TemplateEncodeInput::default()
            },
        )
        .expect("encode override breaking chain");
        assert_eq!(enc2.clean_bytes[3], 0x05);
        assert!(
            enc2.warnings
                .iter()
                .any(|w| w.contains("field_b") && w.contains("跳过条件字段")),
            "expected field_b skipped warning, got: {:?}",
            enc2.warnings
        );
        assert!(
            enc2.warnings
                .iter()
                .any(|w| w.contains("field_c") && w.contains("跳过条件字段")),
            "expected field_c skipped warning, got: {:?}",
            enc2.warnings
        );
        let (_ev2, rec2) = decode_single_frame(&tpl, &enc2.wire_bytes);
        let rec2 = rec2.expect("decoded broken-chain frame");
        assert_eq!(rec2.checksum_ok, Some(true));
        assert!(rec2.plot_values.is_empty());
    }

    #[test]
    fn test_skip_sequence_u128_modular_wrap_and_sequence_clamping() {
        let big_mod_tpl = ProtocolTemplate {
            version: PROTOCOL_TEMPLATE_SCHEMA_VERSION,
            name: "BigSeqMod".to_string(),
            description: String::new(),
            header: vec![0xAA, 0x55],
            length_mode: FrameLengthMode::Fixed { total_bytes: 8 }, // 2 hdr + 4 u32 + 2 crc
            checksum: ChecksumKind::Crc16ModbusLe,
            seq_modulus: Some(u64::MAX),
            fields: vec![TemplateField {
                name: "seq".to_string(),
                offset: 2,
                data_type: FieldDataType::U32,
                endian: ByteEndian::Big,
                scale: 1.0,
                bias: 0.0,
                unit: String::new(),
                role: FieldRole::Sequence,
                when_byte_eq: None,
                value_labels: Vec::new(),
            }],
        };

        // ((u64::MAX - 2) + 5) % u64::MAX == 3 (would saturate/break under u64::saturating_add)
        let wrapped = encode_template_frame(
            &big_mod_tpl,
            &TemplateEncodeInput {
                seq: Some(u64::MAX - 2),
                fault: FaultInjection::SkipSequence(5),
                ..TemplateEncodeInput::default()
            },
        )
        .expect("encode u128 wrap");
        assert!(
            wrapped.warnings.is_empty(),
            "warnings: {:?}",
            wrapped.warnings
        );
        let (_ev, rec) = decode_single_frame(&big_mod_tpl, &wrapped.wire_bytes);
        let rec = rec.expect("decoded u128 wrap");
        assert_eq!(rec.seq, Some(3));

        // Negative, overflowing (> u64::MAX), and non-finite sequence values via field_values
        // must warn and clamp to [0, u64::MAX] before applying seq_modulus + SkipSequence.
        let mod256_tpl = ProtocolTemplate::generic_binary_example();

        let neg_seq = encode_template_frame(
            &mod256_tpl,
            &TemplateEncodeInput {
                field_values: vec![("帧序号".to_string(), -5.0)],
                fault: FaultInjection::SkipSequence(3),
                ..TemplateEncodeInput::default()
            },
        )
        .expect("negative seq clamped");
        assert!(
            neg_seq.warnings.iter().any(|w| w.contains("小于 0")),
            "expected negative seq warning, got: {:?}",
            neg_seq.warnings
        );
        let (_e1, r1) = decode_single_frame(&mod256_tpl, &neg_seq.wire_bytes);
        assert_eq!(r1.expect("decoded neg seq").seq, Some(3));

        let huge_seq = encode_template_frame(
            &mod256_tpl,
            &TemplateEncodeInput {
                field_values: vec![("帧序号".to_string(), 1e25)],
                fault: FaultInjection::SkipSequence(2),
                ..TemplateEncodeInput::default()
            },
        )
        .expect("huge seq clamped");
        assert!(
            huge_seq
                .warnings
                .iter()
                .any(|w| w.contains("超出 u64 上限")),
            "expected overflow seq warning, got: {:?}",
            huge_seq.warnings
        );
        // u64::MAX % 256 == 255; (255 + 2) % 256 == 1
        let (_e2, r2) = decode_single_frame(&mod256_tpl, &huge_seq.wire_bytes);
        assert_eq!(r2.expect("decoded huge seq").seq, Some(1));

        let nan_seq = encode_template_frame(
            &mod256_tpl,
            &TemplateEncodeInput {
                field_values: vec![("帧序号".to_string(), f64::NAN)],
                fault: FaultInjection::SkipSequence(4),
                ..TemplateEncodeInput::default()
            },
        )
        .expect("NaN seq clamped");
        assert!(
            nan_seq.warnings.iter().any(|w| w.contains("非有限数值")),
            "expected non-finite seq warning, got: {:?}",
            nan_seq.warnings
        );
        let (_e3, r3) = decode_single_frame(&mod256_tpl, &nan_seq.wire_bytes);
        assert_eq!(r3.expect("decoded nan seq").seq, Some(4));
    }

    #[test]
    fn test_sequence_field_with_non_unit_scale_and_bias_roundtrip_symmetry() {
        // Integer sequence field with scale != 1.0 and bias != 0.0:
        // TemplateCodec::extract_sequence reads the raw integer directly, so encoder must match.
        let int_seq_tpl = ProtocolTemplate {
            version: PROTOCOL_TEMPLATE_SCHEMA_VERSION,
            name: "ScaledIntSeq".to_string(),
            description: String::new(),
            header: vec![0xAA, 0x55],
            length_mode: FrameLengthMode::Fixed { total_bytes: 6 }, // 2 hdr + 2 u16 + 2 crc
            checksum: ChecksumKind::Crc16ModbusLe,
            seq_modulus: Some(65536),
            fields: vec![TemplateField {
                name: "seq".to_string(),
                offset: 2,
                data_type: FieldDataType::U16,
                endian: ByteEndian::Big,
                scale: 2.0,
                bias: 10.0,
                unit: String::new(),
                role: FieldRole::Sequence,
                when_byte_eq: None,
                value_labels: Vec::new(),
            }],
        };

        let int_enc = encode_template_frame(
            &int_seq_tpl,
            &TemplateEncodeInput {
                seq: Some(42),
                ..TemplateEncodeInput::default()
            },
        )
        .expect("encode scaled int seq");
        assert!(int_enc.warnings.is_empty());
        assert_eq!(&int_enc.clean_bytes[2..4], &42u16.to_be_bytes());
        let (_ev, rec) = decode_single_frame(&int_seq_tpl, &int_enc.wire_bytes);
        assert_eq!(rec.expect("decoded scaled int seq").seq, Some(42));

        // Float sequence field with scale != 1.0 and bias != 0.0:
        // TemplateCodec::extract_sequence falls back to phys = raw * scale + bias.
        let float_seq_tpl = ProtocolTemplate {
            version: PROTOCOL_TEMPLATE_SCHEMA_VERSION,
            name: "ScaledFloatSeq".to_string(),
            description: String::new(),
            header: vec![0xAA, 0x55],
            length_mode: FrameLengthMode::Fixed { total_bytes: 8 }, // 2 hdr + 4 f32 + 2 crc
            checksum: ChecksumKind::Crc16ModbusLe,
            seq_modulus: None,
            fields: vec![TemplateField {
                name: "seq".to_string(),
                offset: 2,
                data_type: FieldDataType::F32,
                endian: ByteEndian::Little,
                scale: 2.0,
                bias: 10.0,
                unit: String::new(),
                role: FieldRole::Sequence,
                when_byte_eq: None,
                value_labels: Vec::new(),
            }],
        };

        let float_enc = encode_template_frame(
            &float_seq_tpl,
            &TemplateEncodeInput {
                seq: Some(42),
                ..TemplateEncodeInput::default()
            },
        )
        .expect("encode scaled float seq");
        assert!(float_enc.warnings.is_empty());
        let (_ev2, rec2) = decode_single_frame(&float_seq_tpl, &float_enc.wire_bytes);
        assert_eq!(rec2.expect("decoded scaled float seq").seq, Some(42));
    }

    #[test]
    fn test_firewater_prefix_strict_validation_and_max_length_guard() {
        // Must inspect raw prefix BEFORE trimming and reject ':', ',', '\n', '\r', and control chars.
        assert!(encode_firewater_line(&[1.0], Some("imu\n")).is_err());
        assert!(encode_firewater_line(&[1.0], Some("\r\n")).is_err());
        assert!(encode_firewater_line(&[1.0], Some("a,b")).is_err());
        assert!(encode_firewater_line(&[1.0], Some("a:b")).is_err());
        assert!(encode_firewater_line(&[1.0], Some("a\x07b")).is_err());
        assert!(encode_firewater_line(&[1.0], Some("a\u{0000}b")).is_err());

        // Horizontal spaces around valid prefix are trimmed cleanly.
        let trimmed_line =
            encode_firewater_line(&[1.5, -2.5], Some(" imu ")).expect("spaces trimmed");
        assert_eq!(trimmed_line, b"imu:1.5,-2.5\n");

        let spaces_only = encode_firewater_line(&[3.0], Some("   ")).expect("spaces-only prefix");
        assert_eq!(spaces_only, b"3\n");

        let mut codec = FireWaterCodec::default();
        let mut out = Vec::new();
        codec.decode(&trimmed_line, 100, &mut out);
        assert!(out.iter().any(|e| matches!(
            e,
            DecodedEvent::WaveformBatch { channels, .. } if channels == &vec![1.5, -2.5]
        )));

        // Output line exceeding MAX_REMAINDER_BYTES must fail cleanly.
        let too_long_prefix = "p".repeat(MAX_REMAINDER_BYTES - 2);
        assert!(encode_firewater_line(&[1.0], Some(&too_long_prefix)).is_err());

        // Exact boundary: prefix + ":" + "1" + "\n" == MAX_REMAINDER_BYTES succeeds and decodes back.
        let exact_prefix = "p".repeat(MAX_REMAINDER_BYTES - 3);
        let boundary_line =
            encode_firewater_line(&[1.0], Some(&exact_prefix)).expect("exact boundary succeeds");
        assert_eq!(boundary_line.len(), MAX_REMAINDER_BYTES);
        out.clear();
        codec.decode(&boundary_line, 200, &mut out);
        assert!(out.iter().any(|e| matches!(
            e,
            DecodedEvent::WaveformBatch { channels, .. } if channels == &vec![1.0]
        )));
    }

    fn decode_all_frames(
        template: &ProtocolTemplate,
        wire_bytes: &[u8],
    ) -> (Vec<DecodedEvent>, Vec<baudcraft_core::DecodedFrameRecord>) {
        let mut codec = TemplateCodec::new(template.clone()).expect("valid template");
        let mut events = Vec::new();
        codec.decode(wire_bytes, 1_000_000, &mut events);
        let frames = events
            .iter()
            .filter_map(|ev| match ev {
                DecodedEvent::StructuredFrame(rec) => Some((**rec).clone()),
                _ => None,
            })
            .collect();
        (events, frames)
    }

    #[test]
    fn test_signal_generator_triangle_sawtooth_ramp_and_deterministic_seeded_noise() {
        // Fixed
        for tick in 0..8 {
            assert_eq!(
                evaluate_signal(SignalWaveformKind::Fixed, 12.5, 9.0, 4, 45.0, 1, 0, tick),
                12.5
            );
        }

        // Sine anchors (period=4, base=10, amp=5, phase=0)
        assert!(
            (evaluate_signal(SignalWaveformKind::Sine, 10.0, 5.0, 4, 0.0, 0, 0, 0) - 10.0).abs()
                < 1e-12
        );
        assert!(
            (evaluate_signal(SignalWaveformKind::Sine, 10.0, 5.0, 4, 0.0, 0, 0, 1) - 15.0).abs()
                < 1e-12
        );
        assert!(
            (evaluate_signal(SignalWaveformKind::Sine, 10.0, 5.0, 4, 0.0, 0, 0, 2) - 10.0).abs()
                < 1e-12
        );
        assert!(
            (evaluate_signal(SignalWaveformKind::Sine, 10.0, 5.0, 4, 0.0, 0, 0, 3) - 5.0).abs()
                < 1e-12
        );

        // Square anchors (period=4, base=10, amp=5)
        assert_eq!(
            evaluate_signal(SignalWaveformKind::Square, 10.0, 5.0, 4, 0.0, 0, 0, 0),
            15.0
        );
        assert_eq!(
            evaluate_signal(SignalWaveformKind::Square, 10.0, 5.0, 4, 0.0, 0, 0, 1),
            15.0
        );
        assert_eq!(
            evaluate_signal(SignalWaveformKind::Square, 10.0, 5.0, 4, 0.0, 0, 0, 2),
            5.0
        );
        assert_eq!(
            evaluate_signal(SignalWaveformKind::Square, 10.0, 5.0, 4, 0.0, 0, 0, 3),
            5.0
        );

        // Triangle anchors: u=0 -> base, u=0.25 -> base+amp, u=0.5 -> base, u=0.75 -> base-amp
        assert!(
            (evaluate_signal(SignalWaveformKind::Triangle, 10.0, 5.0, 4, 0.0, 0, 0, 0) - 10.0)
                .abs()
                < 1e-12
        );
        assert!(
            (evaluate_signal(SignalWaveformKind::Triangle, 10.0, 5.0, 4, 0.0, 0, 0, 1) - 15.0)
                .abs()
                < 1e-12
        );
        assert!(
            (evaluate_signal(SignalWaveformKind::Triangle, 10.0, 5.0, 4, 0.0, 0, 0, 2) - 10.0)
                .abs()
                < 1e-12
        );
        assert!(
            (evaluate_signal(SignalWaveformKind::Triangle, 10.0, 5.0, 4, 0.0, 0, 0, 3) - 5.0).abs()
                < 1e-12
        );
        assert!(
            (evaluate_signal(SignalWaveformKind::Triangle, 10.0, 5.0, 4, 90.0, 0, 0, 0) - 15.0)
                .abs()
                < 1e-12
        );

        // Sawtooth anchors: u=0 -> base-amp, u=0.5 -> base, u=0.75 -> base+0.5*amp
        assert!(
            (evaluate_signal(SignalWaveformKind::Sawtooth, 10.0, 5.0, 4, 0.0, 0, 0, 0) - 5.0).abs()
                < 1e-12
        );
        assert!(
            (evaluate_signal(SignalWaveformKind::Sawtooth, 10.0, 5.0, 4, 0.0, 0, 0, 2) - 10.0)
                .abs()
                < 1e-12
        );
        assert!(
            (evaluate_signal(SignalWaveformKind::Sawtooth, 10.0, 5.0, 4, 0.0, 0, 0, 3) - 12.5)
                .abs()
                < 1e-12
        );

        // Step anchors (consistent with SimFieldConfig::evaluate)
        assert_eq!(
            evaluate_signal(SignalWaveformKind::Step, 10.0, 5.0, 4, 0.0, 0, 0, 0),
            10.0
        );
        assert_eq!(
            evaluate_signal(SignalWaveformKind::Step, 10.0, 5.0, 4, 0.0, 0, 0, 1),
            10.0
        );
        assert_eq!(
            evaluate_signal(SignalWaveformKind::Step, 10.0, 5.0, 4, 0.0, 0, 0, 2),
            15.0
        );
        assert_eq!(
            evaluate_signal(SignalWaveformKind::Step, 10.0, 5.0, 4, 0.0, 0, 0, 3),
            15.0
        );
        assert_eq!(
            evaluate_signal(SignalWaveformKind::Step, 10.0, 5.0, 1, 0.0, 0, 0, 0),
            10.0
        );
        assert_eq!(
            evaluate_signal(SignalWaveformKind::Step, 10.0, 5.0, 1, 0.0, 0, 0, 1),
            15.0
        );

        // Ramp monotonic linear progression
        assert!(
            (evaluate_signal(SignalWaveformKind::Ramp, 10.0, 2.0, 4, 0.0, 0, 0, 0) - 10.0).abs()
                < 1e-12
        );
        assert!(
            (evaluate_signal(SignalWaveformKind::Ramp, 10.0, 2.0, 4, 0.0, 0, 0, 2) - 11.0).abs()
                < 1e-12
        );
        assert!(
            (evaluate_signal(SignalWaveformKind::Ramp, 10.0, 2.0, 4, 0.0, 0, 0, 10) - 15.0).abs()
                < 1e-12
        );

        // Deterministic seeded noise: strictly within [-1.0, 1.0], bit-identical across runs,
        // distinct across seed/channel_id/tick, and asymmetric when seed/channel are swapped.
        let run_a: Vec<u64> = (0..128)
            .map(|t| {
                let s = deterministic_noise(42, 3, t);
                assert!(
                    s.is_finite() && (-1.0..=1.0).contains(&s),
                    "out of range: {s}"
                );
                s.to_bits()
            })
            .collect();
        let run_b: Vec<u64> = (0..128)
            .map(|t| deterministic_noise(42, 3, t).to_bits())
            .collect();
        assert_eq!(
            run_a, run_b,
            "same (seed, channel_id, tick) must be bit-identical"
        );

        let diff_seed: Vec<u64> = (0..128)
            .map(|t| deterministic_noise(43, 3, t).to_bits())
            .collect();
        let diff_channel: Vec<u64> = (0..128)
            .map(|t| deterministic_noise(42, 4, t).to_bits())
            .collect();
        assert_ne!(
            run_a, diff_seed,
            "different seeds must produce distinct sequences"
        );
        assert_ne!(
            run_a, diff_channel,
            "different channels must produce distinct sequences"
        );
        assert_ne!(
            deterministic_noise(7, 11, 0).to_bits(),
            deterministic_noise(11, 7, 0).to_bits(),
            "swapped (seed, channel_id) must not collide"
        );
        assert_ne!(
            deterministic_noise(0, 0, 0).to_bits(),
            deterministic_noise(0, 0, 1).to_bits(),
            "zero seed/channel must still evolve cleanly across ticks"
        );

        let noise_eval_1 = evaluate_signal(SignalWaveformKind::Noise, 20.0, 2.5, 10, 0.0, 99, 1, 5);
        let noise_eval_2 = evaluate_signal(SignalWaveformKind::Noise, 20.0, 2.5, 10, 0.0, 99, 1, 5);
        assert_eq!(noise_eval_1.to_bits(), noise_eval_2.to_bits());
        assert!((17.5..=22.5).contains(&noise_eval_1));

        // Guard rails: period_frames == 0 and NaN/Inf inputs must never panic or yield NaN.
        for kind in [
            SignalWaveformKind::Fixed,
            SignalWaveformKind::Sine,
            SignalWaveformKind::Square,
            SignalWaveformKind::Triangle,
            SignalWaveformKind::Sawtooth,
            SignalWaveformKind::Step,
            SignalWaveformKind::Ramp,
            SignalWaveformKind::Noise,
        ] {
            let v0 = evaluate_signal(kind, 5.0, 2.0, 0, 0.0, 1, 0, 0);
            assert!(
                v0.is_finite(),
                "period=0 yielded non-finite for {kind:?}: {v0}"
            );
            let v_nan =
                evaluate_signal(kind, f64::NAN, f64::INFINITY, 0, f64::NEG_INFINITY, 1, 0, 3);
            assert!(
                v_nan.is_finite(),
                "non-finite inputs yielded non-finite for {kind:?}: {v_nan}"
            );
        }
    }

    #[test]
    fn test_fault_coalesce_sticky_packs_multiple_valid_frames_and_decodes_all() {
        let tpl = ProtocolTemplate::generic_binary_example();

        // 1. CoalesceSticky { count: 3 } via encode_template_frame
        let sticky = encode_template_frame(
            &tpl,
            &TemplateEncodeInput {
                field_values: vec![
                    ("节点地址".to_string(), 2.0),
                    ("通道 1".to_string(), 15.25),
                    ("通道 2".to_string(), -4.50),
                ],
                seq: Some(10),
                device_ts_ms: Some(1_000),
                fault: FaultInjection::CoalesceSticky { count: 3 },
                ..TemplateEncodeInput::default()
            },
        )
        .expect("encode CoalesceSticky");
        assert!(
            sticky.warnings.is_empty(),
            "warnings: {:?}",
            sticky.warnings
        );
        assert_eq!(sticky.wire_bytes.len(), sticky.clean_bytes.len() * 3);
        assert!(
            sticky.checksum_detail.contains("粘包合并 3 帧"),
            "detail: {}",
            sticky.checksum_detail
        );

        let (_ev, frames) = decode_all_frames(&tpl, &sticky.wire_bytes);
        assert_eq!(frames.len(), 3, "all 3 sticky frames must decode");
        for (idx, rec) in frames.iter().enumerate() {
            assert_eq!(rec.checksum_ok, Some(true));
            assert_eq!(rec.seq, Some(10 + idx as u64));
            assert_eq!(
                rec.device_ts_ns,
                Some((1_000 + idx as u64 * 10) * 1_000_000)
            );
            assert!((rec.plot_values[0] - 15.25).abs() < 1e-9);
            assert!((rec.plot_values[1] - (-4.50)).abs() < 1e-9);
        }

        // 2. seq_modulus wraparound across 254 -> 255 -> 0 inside a sticky burst
        let wrap_sticky = encode_template_frame(
            &tpl,
            &TemplateEncodeInput {
                seq: Some(254),
                device_ts_ms: Some(500),
                fault: FaultInjection::CoalesceSticky { count: 3 },
                ..TemplateEncodeInput::default()
            },
        )
        .expect("encode wrapping sticky burst");
        let (_ev_w, wrap_frames) = decode_all_frames(&tpl, &wrap_sticky.wire_bytes);
        let seqs: Vec<Option<u64>> = wrap_frames.iter().map(|r| r.seq).collect();
        assert_eq!(seqs, vec![Some(254), Some(255), Some(0)]);
        assert!(wrap_frames.iter().all(|r| r.checksum_ok == Some(true)));

        // 3. Out-of-range counts clamp to 2..=5 with clear warnings
        let clamped_low = encode_template_frame(
            &tpl,
            &TemplateEncodeInput {
                seq: Some(1),
                fault: FaultInjection::CoalesceSticky { count: 1 },
                ..TemplateEncodeInput::default()
            },
        )
        .expect("encode low-clamped sticky");
        assert!(
            clamped_low
                .warnings
                .iter()
                .any(|w| w.contains("粘包合并帧数")),
            "expected clamp warning: {:?}",
            clamped_low.warnings
        );
        assert_eq!(
            clamped_low.wire_bytes.len(),
            clamped_low.clean_bytes.len() * 2
        );

        let clamped_high = encode_template_frame(
            &tpl,
            &TemplateEncodeInput {
                seq: Some(1),
                fault: FaultInjection::CoalesceSticky { count: 9 },
                ..TemplateEncodeInput::default()
            },
        )
        .expect("encode high-clamped sticky");
        assert!(
            clamped_high
                .warnings
                .iter()
                .any(|w| w.contains("粘包合并帧数")),
            "expected clamp warning: {:?}",
            clamped_high.warnings
        );
        assert_eq!(
            clamped_high.wire_bytes.len(),
            clamped_high.clean_bytes.len() * 5
        );

        // 4. Multi-input helper `encode_coalesced_template_frames` with distinct per-frame signals
        let inputs = vec![
            TemplateEncodeInput {
                field_values: vec![("通道 1".to_string(), 1.11), ("通道 2".to_string(), 2.22)],
                seq: Some(254),
                device_ts_ms: Some(100),
                ..TemplateEncodeInput::default()
            },
            TemplateEncodeInput {
                field_values: vec![("通道 1".to_string(), 3.33), ("通道 2".to_string(), 4.44)],
                seq: Some(255),
                device_ts_ms: Some(150),
                ..TemplateEncodeInput::default()
            },
            TemplateEncodeInput {
                field_values: vec![("通道 1".to_string(), 5.55), ("通道 2".to_string(), 6.66)],
                seq: Some(0),
                device_ts_ms: Some(200),
                ..TemplateEncodeInput::default()
            },
        ];
        let multi = encode_coalesced_template_frames(&tpl, &inputs).expect("coalesced multi");
        assert!(multi.warnings.is_empty(), "warnings: {:?}", multi.warnings);
        let (_ev_m, multi_frames) = decode_all_frames(&tpl, &multi.wire_bytes);
        assert_eq!(multi_frames.len(), 3);
        assert_eq!(multi_frames[0].seq, Some(254));
        assert_eq!(multi_frames[1].seq, Some(255));
        assert_eq!(multi_frames[2].seq, Some(0));
        assert!((multi_frames[0].plot_values[0] - 1.11).abs() < 1e-9);
        assert!((multi_frames[1].plot_values[0] - 3.33).abs() < 1e-9);
        assert!((multi_frames[2].plot_values[0] - 5.55).abs() < 1e-9);
        assert!(encode_coalesced_template_frames(&tpl, &[]).is_err());
        let too_many = vec![TemplateEncodeInput::default(); MAX_COALESCE_STICKY_COUNT + 1];
        assert!(
            encode_coalesced_template_frames(&tpl, &too_many).is_err(),
            "inputs exceeding MAX_COALESCE_STICKY_COUNT must return Err"
        );
    }

    #[test]
    fn test_fault_duplicate_frame_emits_same_sequence_without_false_gap() {
        let tpl = ProtocolTemplate::generic_binary_example();
        let dup = encode_template_frame(
            &tpl,
            &TemplateEncodeInput {
                field_values: vec![
                    ("节点地址".to_string(), 1.0),
                    ("通道 1".to_string(), 22.50),
                    ("通道 2".to_string(), 44.75),
                ],
                seq: Some(42),
                device_ts_ms: Some(2_000),
                fault: FaultInjection::DuplicateFrame,
                ..TemplateEncodeInput::default()
            },
        )
        .expect("encode DuplicateFrame");

        assert!(dup.warnings.is_empty(), "warnings: {:?}", dup.warnings);
        assert_eq!(dup.wire_bytes.len(), dup.clean_bytes.len() * 2);
        assert_eq!(
            &dup.wire_bytes[..dup.clean_bytes.len()],
            &dup.clean_bytes[..]
        );
        assert_eq!(
            &dup.wire_bytes[dup.clean_bytes.len()..],
            &dup.clean_bytes[..]
        );
        assert!(
            dup.checksum_detail.contains("重复帧 ×2"),
            "detail: {}",
            dup.checksum_detail
        );

        let (_ev, frames) = decode_all_frames(&tpl, &dup.wire_bytes);
        assert_eq!(
            frames.len(),
            2,
            "duplicate fault must decode as 2 identical frames"
        );
        assert_eq!(frames[0].checksum_ok, Some(true));
        assert_eq!(frames[1].checksum_ok, Some(true));
        assert_eq!(frames[0].seq, Some(42));
        assert_eq!(frames[1].seq, Some(42));
        assert_eq!(frames[0].plot_values, frames[1].plot_values);

        // Feed into WaveformStore and confirm NO false missing-frame gap is reported
        assert_eq!(
            baudcraft_core::detect_sequence_gap(42, 42, tpl.seq_modulus),
            0
        );
        let mut store = baudcraft_core::WaveformStore::new(256);
        for rec in &frames {
            let ts = rec.device_ts_ns.unwrap_or(rec.host_rx_ns);
            store.push_sample_with_meta(
                ts,
                &rec.plot_values,
                rec.time_source,
                rec.seq,
                tpl.seq_modulus,
                Some(rec.frame_id),
            );
        }
        assert!(
            store.gaps().is_empty(),
            "duplicate sequence must not produce false gap: {:?}",
            store.gaps()
        );
        assert_eq!(store.total_missing_frames(), 0);
    }

    #[test]
    fn test_fault_data_spike_keeps_valid_crc_and_plots_anomaly_for_traceback() {
        let tpl = ProtocolTemplate::generic_binary_example();

        let spike = encode_template_frame(
            &tpl,
            &TemplateEncodeInput {
                field_values: vec![
                    ("节点地址".to_string(), 1.0),
                    ("通道 1".to_string(), 12.34),
                    ("通道 2".to_string(), 25.00),
                ],
                seq: Some(77),
                device_ts_ms: Some(3_000),
                fault: FaultInjection::DataSpike {
                    field_name: "通道 2".to_string(),
                    override_value: 99.0,
                },
                ..TemplateEncodeInput::default()
            },
        )
        .expect("encode DataSpike");

        assert!(spike.warnings.is_empty(), "warnings: {:?}", spike.warnings);
        assert_eq!(spike.wire_bytes, spike.clean_bytes);
        assert!(
            spike.checksum_detail.contains("合法校验突跳")
                && spike.checksum_detail.contains("通道 2=99"),
            "detail: {}",
            spike.checksum_detail
        );

        let (_ev, rec) = decode_single_frame(&tpl, &spike.wire_bytes);
        let rec = rec.expect("decoded DataSpike frame");
        assert_eq!(
            rec.checksum_ok,
            Some(true),
            "DataSpike must produce 100% valid CRC"
        );
        assert_eq!(rec.seq, Some(77));
        assert_eq!(rec.plot_values.len(), 2);
        assert!((rec.plot_values[0] - 12.34).abs() < 1e-2);
        assert!((rec.plot_values[1] - 99.0).abs() < 1e-2);

        // Unknown field_name warns cleanly without panicking and preserves valid CRC
        let unknown = encode_template_frame(
            &tpl,
            &TemplateEncodeInput {
                field_values: vec![("通道 2".to_string(), 25.00)],
                seq: Some(78),
                fault: FaultInjection::DataSpike {
                    field_name: "不存在字段".to_string(),
                    override_value: 99.0,
                },
                ..TemplateEncodeInput::default()
            },
        )
        .expect("unknown DataSpike field warns cleanly");
        assert!(
            unknown.warnings.iter().any(|w| w.contains("不存在字段")),
            "expected missing-field warning: {:?}",
            unknown.warnings
        );
        let (_ev_u, rec_u) = decode_single_frame(&tpl, &unknown.wire_bytes);
        let rec_u = rec_u.expect("decoded intact frame after unknown spike");
        assert_eq!(rec_u.checksum_ok, Some(true));
        assert!((rec_u.plot_values[1] - 25.00).abs() < 1e-2);

        // Non-finite override_value warns cleanly without panicking and preserves valid CRC
        let nan_spike = encode_template_frame(
            &tpl,
            &TemplateEncodeInput {
                field_values: vec![("通道 2".to_string(), 25.00)],
                seq: Some(79),
                fault: FaultInjection::DataSpike {
                    field_name: "通道 2".to_string(),
                    override_value: f64::NAN,
                },
                ..TemplateEncodeInput::default()
            },
        )
        .expect("NaN DataSpike warns cleanly");
        assert!(
            nan_spike.warnings.iter().any(|w| w.contains("非有限数值")),
            "expected non-finite warning: {:?}",
            nan_spike.warnings
        );
        let (_ev_n, rec_n) = decode_single_frame(&tpl, &nan_spike.wire_bytes);
        let rec_n = rec_n.expect("decoded intact frame after NaN spike");
        assert_eq!(rec_n.checksum_ok, Some(true));
        assert!((rec_n.plot_values[1] - 25.00).abs() < 1e-2);
    }

    #[test]
    fn test_signal_and_fault_extreme_edge_cases_hardening() {
        // 1. evaluate_signal extreme edges: tick == u64::MAX, negative phase_deg (-90.0, -1e-20),
        //    and f64::MAX overflow clamping across all waveform kinds.
        let tri_neg90 = evaluate_signal(SignalWaveformKind::Triangle, 10.0, 5.0, 4, -90.0, 0, 0, 0);
        assert!(
            (tri_neg90 - 5.0).abs() < 1e-12,
            "Triangle at phase=-90 deg (u=0.75) should equal base - amp (5.0), got {tri_neg90}"
        );
        // -1e-20 / 360.0 rem_euclid(1.0) rounds to 1.0 in IEEE 754; guard must clamp u to 0.0.
        let sq_tiny_neg =
            evaluate_signal(SignalWaveformKind::Square, 10.0, 5.0, 4, -1e-20, 0, 0, 0);
        assert_eq!(
            sq_tiny_neg, 15.0,
            "tiny negative phase must normalize to u=0.0 (< 0.5 -> base+amp)"
        );

        for kind in [
            SignalWaveformKind::Fixed,
            SignalWaveformKind::Sine,
            SignalWaveformKind::Square,
            SignalWaveformKind::Triangle,
            SignalWaveformKind::Sawtooth,
            SignalWaveformKind::Step,
            SignalWaveformKind::Ramp,
            SignalWaveformKind::Noise,
        ] {
            let at_max_tick = evaluate_signal(kind, 10.0, 2.0, 7, -90.0, 123, 2, u64::MAX);
            assert!(
                at_max_tick.is_finite(),
                "{kind:?} at tick=u64::MAX must stay finite, got {at_max_tick}"
            );
            let pos_overflow = evaluate_signal(kind, f64::MAX, f64::MAX, 4, 0.0, 1, 0, 1);
            assert!(
                pos_overflow.is_finite(),
                "{kind:?} positive overflow must clamp finite, got {pos_overflow}"
            );
            let neg_overflow = evaluate_signal(kind, f64::MIN, -f64::MAX, 4, 0.0, 1, 0, 2);
            assert!(
                neg_overflow.is_finite(),
                "{kind:?} negative overflow must clamp finite, got {neg_overflow}"
            );
        }

        // 2. CoalesceSticky with seq_modulus == Some(u64::MAX) wraparound (u64::MAX-1 -> 0 -> 1)
        //    and device_ts_ms == Some(u64::MAX - 5) saturation without overflow.
        let big_tpl = ProtocolTemplate {
            version: PROTOCOL_TEMPLATE_SCHEMA_VERSION,
            name: "BigModAndTsSat".to_string(),
            description: String::new(),
            header: vec![0xAA, 0x55],
            length_mode: FrameLengthMode::Fixed { total_bytes: 12 }, // 2 hdr + 4 seq + 4 ts + 2 crc
            checksum: ChecksumKind::Crc16ModbusLe,
            seq_modulus: Some(u64::MAX),
            fields: vec![
                TemplateField {
                    name: "seq".to_string(),
                    offset: 2,
                    data_type: FieldDataType::U32,
                    endian: ByteEndian::Big,
                    scale: 1.0,
                    bias: 0.0,
                    unit: String::new(),
                    role: FieldRole::Sequence,
                    when_byte_eq: None,
                    value_labels: Vec::new(),
                },
                TemplateField {
                    name: "ts_ms".to_string(),
                    offset: 6,
                    data_type: FieldDataType::U32,
                    endian: ByteEndian::Big,
                    scale: 1.0,
                    bias: 0.0,
                    unit: "ms".to_string(),
                    role: FieldRole::DeviceTimestampMs,
                    when_byte_eq: None,
                    value_labels: Vec::new(),
                },
            ],
        };
        let sat_sticky = encode_template_frame(
            &big_tpl,
            &TemplateEncodeInput {
                seq: Some(u64::MAX - 1),
                device_ts_ms: Some(u64::MAX - 5),
                fault: FaultInjection::CoalesceSticky { count: 3 },
                ..TemplateEncodeInput::default()
            },
        )
        .expect("u64::MAX sticky burst encodes safely");
        let (_ev_s, sat_frames) = decode_all_frames(&big_tpl, &sat_sticky.wire_bytes);
        assert_eq!(sat_frames.len(), 3);
        assert!(sat_frames.iter().all(|f| f.checksum_ok == Some(true)));
        // Frame 0: seq = u64::MAX - 1 (clamped to u32::MAX); Frame 1: (u64::MAX-1 + 1) % u64::MAX = 0;
        // Frame 2: (u64::MAX-1 + 2) % u64::MAX = 1.
        assert_eq!(sat_frames[0].seq, Some(u64::from(u32::MAX)));
        assert_eq!(sat_frames[1].seq, Some(0));
        assert_eq!(sat_frames[2].seq, Some(1));
        // Saturated timestamps clamp cleanly to u32::MAX ms on the wire.
        let expected_ts_ns = u64::from(u32::MAX).saturating_mul(1_000_000);
        assert!(
            sat_frames
                .iter()
                .all(|f| f.device_ts_ns == Some(expected_ts_ns))
        );

        // 3. DataSpike targeting FieldRole::Sequence and FieldRole::DeviceTimestampMs
        let generic = ProtocolTemplate::generic_binary_example();
        let seq_spike = encode_template_frame(
            &generic,
            &TemplateEncodeInput {
                seq: Some(5),
                device_ts_ms: Some(1_000),
                fault: FaultInjection::DataSpike {
                    field_name: "帧序号".to_string(),
                    override_value: 200.0,
                },
                ..TemplateEncodeInput::default()
            },
        )
        .expect("DataSpike on Sequence");
        assert!(seq_spike.warnings.is_empty());
        assert!(seq_spike.checksum_detail.contains("合法校验突跳"));
        let (_ev_sq, rec_sq) = decode_single_frame(&generic, &seq_spike.wire_bytes);
        let rec_sq = rec_sq.expect("decoded Sequence spike");
        assert_eq!(rec_sq.checksum_ok, Some(true));
        assert_eq!(rec_sq.seq, Some(200));

        let ts_spike = encode_template_frame(
            &generic,
            &TemplateEncodeInput {
                seq: Some(6),
                device_ts_ms: Some(1_000),
                fault: FaultInjection::DataSpike {
                    field_name: "设备时间".to_string(),
                    override_value: 9_876.0,
                },
                ..TemplateEncodeInput::default()
            },
        )
        .expect("DataSpike on DeviceTimestampMs");
        assert!(ts_spike.warnings.is_empty());
        assert!(ts_spike.checksum_detail.contains("合法校验突跳"));
        let (_ev_ts, rec_ts) = decode_single_frame(&generic, &ts_spike.wire_bytes);
        let rec_ts = rec_ts.expect("decoded DeviceTimestampMs spike");
        assert_eq!(rec_ts.checksum_ok, Some(true));
        assert_eq!(rec_ts.device_ts_ns, Some(9_876_000_000));

        // 4. DataSpike targeting fields overlapping header or LengthField must leave protected
        //    bytes untouched and NOT falsely claim "合法校验突跳" in checksum_detail.
        let protected_tpl = ProtocolTemplate {
            version: PROTOCOL_TEMPLATE_SCHEMA_VERSION,
            name: "ProtectedSpikeTarget".to_string(),
            description: String::new(),
            header: vec![0xAA, 0x55],
            length_mode: FrameLengthMode::LengthField {
                offset: 3,
                width: LengthFieldWidth::U8,
                endian: ByteEndian::Big,
                extra_bytes: 6, // header(2) + pad(1) + len(1) + crc(2)
                max_payload: 32,
            },
            checksum: ChecksumKind::Crc16ModbusLe,
            seq_modulus: None,
            fields: vec![
                TemplateField {
                    name: "hdr_overlap".to_string(),
                    offset: 1, // overlaps header 0..2
                    data_type: FieldDataType::U16,
                    endian: ByteEndian::Big,
                    scale: 1.0,
                    bias: 0.0,
                    unit: String::new(),
                    role: FieldRole::Field,
                    when_byte_eq: None,
                    value_labels: Vec::new(),
                },
                TemplateField {
                    name: "len_overlap".to_string(),
                    offset: 3, // overlaps LengthField 3..4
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
                    name: "good_ch".to_string(),
                    offset: 4,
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

        for target in ["hdr_overlap", "len_overlap"] {
            let spiked = encode_template_frame(
                &protected_tpl,
                &TemplateEncodeInput {
                    field_values: vec![("good_ch".to_string(), 1234.0)],
                    fault: FaultInjection::DataSpike {
                        field_name: target.to_string(),
                        override_value: 255.0,
                    },
                    ..TemplateEncodeInput::default()
                },
            )
            .expect("protected-field DataSpike encodes intact frame");
            assert_eq!(&spiked.clean_bytes[0..2], &[0xAA, 0x55]);
            assert_eq!(spiked.clean_bytes[3], 2);
            assert!(
                !spiked.checksum_detail.contains("合法校验突跳"),
                "skipped protected spike for '{target}' must not claim spike applied: {}",
                spiked.checksum_detail
            );
            assert!(
                spiked.warnings.iter().any(|w| w.contains(target)),
                "expected skip warning for '{target}', got {:?}",
                spiked.warnings
            );
            let (_ev_p, rec_p) = decode_single_frame(&protected_tpl, &spiked.wire_bytes);
            let rec_p = rec_p.expect("decoded intact protected frame");
            assert_eq!(rec_p.checksum_ok, Some(true));
            assert_eq!(rec_p.plot_values, vec![1234.0]);
        }
    }
}
