//! Interactive protocol simulator panel (`模拟串口`): dynamic field/signal generator, live wire
//! Hex & checksum preview, deterministic single-frame and mid-stream fault injection, TX→RX
//! loopback toggle, and direct raw Hex injection.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use baudcraft_core::{
    FieldRole, FrameLengthMode, MAX_WAVEFORM_CHANNELS, ProtocolKind, ProtocolTemplate,
    format_hex_upper, validate_and_parse_hex,
};
use baudcraft_protocols::{
    EncodedFramePreview, FaultInjection, TemplateEncodeInput, encode_firewater_line,
    encode_justfloat_frame, encode_template_frame,
};
use egui::{Color32, CornerRadius, Pos2, RichText, Stroke, Vec2};

use crate::theme::{self, ThemePalette};

/// Minimum allowed periodic simulation interval in milliseconds.
pub const MIN_SIM_INTERVAL_MS: u64 = 20;
/// Maximum allowed periodic simulation interval in milliseconds.
pub const MAX_SIM_INTERVAL_MS: u64 = 5_000;
/// Default periodic simulation interval in milliseconds (`10 Hz`).
pub const DEFAULT_SIM_INTERVAL_MS: u64 = 100;

/// Waveform synthesis mode for a simulated numeric field or stream channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SimSignalMode {
    #[default]
    Fixed,
    Sine,
    Square,
    Step,
}

impl SimSignalMode {
    pub const ALL: [Self; 4] = [Self::Fixed, Self::Sine, Self::Square, Self::Step];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Fixed => "固定值",
            Self::Sine => "正弦波",
            Self::Square => "方波",
            Self::Step => "阶跃突跳",
        }
    }
}

/// Signal generator configuration for a single template field or generic numeric channel.
#[derive(Debug, Clone, PartialEq)]
pub struct SimFieldConfig {
    pub field_name: String,
    pub mode: SimSignalMode,
    pub base: f64,
    pub amplitude: f64,
    pub period_frames: u32,
}

impl SimFieldConfig {
    /// Evaluates the deterministic physical signal value at discrete frame `tick`.
    ///
    /// Non-finite `base` or `amplitude` safely degrade to `0.0`, and `period_frames == 0` is
    /// clamped to `1` so division by zero or `NaN` can never occur.
    #[must_use]
    pub fn evaluate(&self, tick: u64) -> f64 {
        let base = if self.base.is_finite() {
            self.base
        } else {
            0.0
        };
        let amp = if self.amplitude.is_finite() {
            self.amplitude
        } else {
            0.0
        };
        let period = u64::from(self.period_frames.max(1));

        match self.mode {
            SimSignalMode::Fixed => base,
            SimSignalMode::Sine => {
                #[allow(clippy::cast_precision_loss)]
                let phase = ((tick % period) as f64) / (period as f64) * std::f64::consts::TAU;
                base + amp * phase.sin()
            }
            SimSignalMode::Square => {
                let pos = tick % period;
                if period <= 1 || pos < period / 2 {
                    base + amp
                } else {
                    base - amp
                }
            }
            SimSignalMode::Step => {
                if period <= 1 {
                    if tick == 0 { base } else { base + amp }
                } else if (tick % period) < period / 2 {
                    base
                } else {
                    base + amp
                }
            }
        }
    }
}

/// Fault injection mode selectable in the simulator UI for preview and frame synthesis.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SimFaultSelection {
    #[default]
    None,
    SkipSequence,
    CorruptChecksum,
    PrependNoise,
    TruncateTail,
}

impl SimFaultSelection {
    pub const ALL: [Self; 5] = [
        Self::None,
        Self::SkipSequence,
        Self::CorruptChecksum,
        Self::PrependNoise,
        Self::TruncateTail,
    ];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::None => "正常帧",
            Self::SkipSequence => "跳序号",
            Self::CorruptChecksum => "破坏校验",
            Self::PrependNoise => "前置噪声",
            Self::TruncateTail => "截断残帧",
        }
    }
}

/// One-shot fault queued mid-stream so the next periodic simulator tick injects an exact anomaly
/// without interrupting continuous streaming.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SimOneShotFault {
    SkipSequence(u64),
    CorruptChecksum,
    PrependNoise,
    SplitHalf,
}

/// Read-only live simulator status passed from `BaudCraftApp` into [`render_simulator_panel`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SimulatorPanelView {
    pub active: bool,
    pub streaming: bool,
    pub injected_frames: u64,
    pub dropped_frames: u64,
}

/// Controller actions emitted by [`render_simulator_panel`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SimulatorAction {
    StartSimulator,
    StopSimulator,
    InjectCurrentFrame,
    StartStream,
    StopStream,
    SyncLiveStreamConfig,
    TriggerOneShotFault(SimOneShotFault),
    SetTxLoopback(bool),
    InjectRawHex { bytes: Vec<u8>, split: bool },
    SwitchProtocol(ProtocolKind),
    CopyPreviewHex(String),
}

/// Advances a frame sequence number by `delta` with overflow-safe modular wrap when `modulus` is
/// configured (`>= 2`).
#[must_use]
#[allow(clippy::cast_possible_truncation)]
pub fn advance_sequence(seq: u64, delta: u64, modulus: Option<u64>) -> u64 {
    match modulus {
        Some(m) if m >= 2 => {
            let m128 = u128::from(m);
            let sum = u128::from(seq % m) + u128::from(delta % m);
            (sum % m128) as u64
        }
        _ => seq.wrapping_add(delta),
    }
}

/// Parses optional comma-separated raw byte overrides such as `"2=01, 5=FF"` or `"2=0x01, 5=0xFF"`.
pub fn parse_raw_byte_overrides(raw: &str) -> Result<Vec<(usize, u8)>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }

    let mut overrides = Vec::new();
    for (idx, part) in trimmed.split(',').enumerate() {
        let entry = part.trim();
        if entry.is_empty() {
            return Err(format!(
                "原始字节覆盖第 {} 项为空（请移除多余逗号，格式：偏移=十六进制字节，如 2=01, 5=FF）",
                idx + 1
            ));
        }
        let Some((lhs, rhs)) = entry.split_once('=') else {
            return Err(format!(
                "原始字节覆盖 \"{entry}\" 缺少 '='（正确格式：offset=HH，例如 2=01）"
            ));
        };
        let offset = lhs
            .trim()
            .parse::<usize>()
            .map_err(|_| format!("原始字节覆盖偏移 \"{}\" 不是有效的非负整数", lhs.trim()))?;
        let hex_raw = rhs.trim();
        let hex_digits = hex_raw
            .strip_prefix("0x")
            .or_else(|| hex_raw.strip_prefix("0X"))
            .unwrap_or(hex_raw);
        if hex_digits.is_empty() || hex_digits.len() > 2 {
            return Err(format!(
                "原始字节覆盖字节值 \"{hex_raw}\" 须为 1~2 位十六进制 (00..FF)"
            ));
        }
        let byte_val = u8::from_str_radix(hex_digits, 16).map_err(|_| {
            format!("原始字节覆盖字节值 \"{hex_raw}\" 不是有效的十六进制字节 (00..FF)")
        })?;
        overrides.push((offset, byte_val));
    }

    Ok(overrides)
}

/// Computes a deterministic 64-bit FNV-1a fingerprint of a [`ProtocolTemplate`] so the simulator
/// detects template edits/imports without relying on randomized `HashMap` seeds.
#[must_use]
pub fn template_fingerprint(template: &ProtocolTemplate) -> u64 {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0100_0000_01b3;

    let mut h = OFFSET_BASIS;
    let mut mix_bytes = |bytes: &[u8]| {
        for &b in bytes {
            h ^= u64::from(b);
            h = h.wrapping_mul(PRIME);
        }
        h ^= 0xFF;
        h = h.wrapping_mul(PRIME);
    };

    mix_bytes(template.name.as_bytes());
    mix_bytes(&template.header);
    match template.length_mode {
        FrameLengthMode::Fixed { total_bytes } => {
            mix_bytes(&[0]);
            mix_bytes(&(total_bytes as u64).to_le_bytes());
        }
        FrameLengthMode::LengthField {
            offset,
            width,
            endian,
            extra_bytes,
            max_payload,
        } => {
            mix_bytes(&[1, width as u8, endian as u8]);
            mix_bytes(&(offset as u64).to_le_bytes());
            mix_bytes(&(extra_bytes as u64).to_le_bytes());
            mix_bytes(&(max_payload as u64).to_le_bytes());
        }
    }
    mix_bytes(&[template.checksum as u8]);
    match template.seq_modulus {
        Some(m) => {
            mix_bytes(&[1]);
            mix_bytes(&m.to_le_bytes());
        }
        None => mix_bytes(&[0]),
    }
    for field in &template.fields {
        mix_bytes(field.name.as_bytes());
        mix_bytes(&(field.offset as u64).to_le_bytes());
        mix_bytes(&[field.data_type as u8, field.endian as u8, field.role as u8]);
        mix_bytes(&field.scale.to_bits().to_le_bytes());
        mix_bytes(&field.bias.to_bits().to_le_bytes());
        mix_bytes(field.unit.as_bytes());
        match field.when_byte_eq {
            Some((offset, val)) => {
                mix_bytes(&[1, val]);
                mix_bytes(&(offset as u64).to_le_bytes());
            }
            None => mix_bytes(&[0]),
        }
        for (val, label) in &field.value_labels {
            mix_bytes(&val.to_le_bytes());
            mix_bytes(label.as_bytes());
        }
    }
    h
}

/// Live-updatable stream configuration snapshot shared with the background
/// `SimHandle::start_chunk_stream` worker thread via a short-lived lock per tick.
#[derive(Debug, Clone)]
pub struct SimStreamConfig {
    pub protocol_kind: ProtocolKind,
    pub template: ProtocolTemplate,
    pub field_configs: Vec<SimFieldConfig>,
    pub raw_byte_overrides: Vec<(usize, u8)>,
    pub firewater_prefix: String,
    pub stream_channel_count: usize,
    pub generic_channels: Vec<SimFieldConfig>,
    pub auto_increment_seq: bool,
    pub auto_timestamp_ms: bool,
    pub manual_timestamp_ms: u64,
    pub interval_ms: u64,
    pub split_frame_enabled: bool,
    pub split_at_byte: usize,
    pub default_fault: FaultInjection,
    pub noise_prefix: Vec<u8>,
    pub raw_hex_bytes: Vec<u8>,
}

impl SimStreamConfig {
    /// Generates one or more discrete RX wire chunks for periodic stream `tick`, consuming at most
    /// one queued [`SimOneShotFault`] and advancing `shared_seq` atomically when enabled.
    #[must_use]
    pub fn generate_tick_chunks(
        &self,
        tick: u64,
        shared_seq: &AtomicU64,
        pending_one_shot: &Mutex<Option<SimOneShotFault>>,
        elapsed_ms: u64,
    ) -> Vec<Vec<u8>> {
        let one_shot = pending_one_shot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();

        let (fault, force_split_half) = match one_shot {
            Some(SimOneShotFault::SkipSequence(delta)) => {
                (FaultInjection::SkipSequence(delta.max(1)), false)
            }
            Some(SimOneShotFault::CorruptChecksum) => (FaultInjection::CorruptChecksum, false),
            Some(SimOneShotFault::PrependNoise) => (
                FaultInjection::PrependNoise(self.noise_prefix.clone()),
                false,
            ),
            Some(SimOneShotFault::SplitHalf) => (FaultInjection::None, true),
            None => (self.default_fault.clone(), false),
        };

        let seq = shared_seq.load(Ordering::Acquire);
        let ts_ms = if self.auto_timestamp_ms {
            elapsed_ms
        } else {
            self.manual_timestamp_ms
        };

        let preview = match build_preview_from_parts(
            self.protocol_kind,
            &self.template,
            &self.field_configs,
            &self.raw_byte_overrides,
            &self.firewater_prefix,
            self.stream_channel_count,
            &self.generic_channels,
            &self.raw_hex_bytes,
            tick,
            seq,
            ts_ms,
            &fault,
        ) {
            Ok(p) => p,
            Err(_) => return Vec::new(),
        };

        if self.auto_increment_seq && self.protocol_kind == ProtocolKind::CustomTemplate {
            let step = match fault {
                FaultInjection::SkipSequence(delta) => delta.saturating_add(1),
                FaultInjection::CoalesceSticky { count } => count.clamp(
                    baudcraft_protocols::MIN_COALESCE_STICKY_COUNT,
                    baudcraft_protocols::MAX_COALESCE_STICKY_COUNT,
                ) as u64,
                _ => 1,
            };
            let next_seq = advance_sequence(seq, step, self.template.seq_modulus);
            shared_seq.store(next_seq, Ordering::Release);
        }

        if preview.wire_bytes.is_empty() {
            return Vec::new();
        }

        let wire = preview.wire_bytes;
        if (force_split_half || self.split_frame_enabled) && wire.len() >= 2 {
            let split_at = if force_split_half {
                (wire.len() / 2).clamp(1, wire.len() - 1)
            } else {
                self.split_at_byte.clamp(1, wire.len() - 1)
            };
            vec![wire[..split_at].to_vec(), wire[split_at..].to_vec()]
        } else {
            vec![wire]
        }
    }
}

/// Persistent UI state for the interactive protocol simulator panel.
#[derive(Debug, Clone)]
pub struct SimulatorPanelState {
    pub template_fingerprint: Option<u64>,
    pub auto_increment_seq: bool,
    pub next_sequence: u64,
    pub auto_timestamp_ms: bool,
    pub manual_timestamp_ms: u64,
    pub sim_start_instant: Instant,
    pub field_configs: Vec<SimFieldConfig>,
    pub raw_overrides_input: String,
    pub firewater_prefix: String,
    pub stream_channel_count: usize,
    pub generic_channels: Vec<SimFieldConfig>,
    pub fault_selection: SimFaultSelection,
    pub skip_seq_delta: u64,
    pub truncate_tail_bytes: usize,
    pub noise_prefix: Vec<u8>,
    pub split_frame_enabled: bool,
    pub split_at_byte: usize,
    pub interval_ms: u64,
    pub tx_loopback: bool,
    pub raw_hex_input: String,
    pub raw_hex_error: Option<String>,
    pub last_error: Option<String>,
    pub manual_tick: u64,
    pub manual_injected_frames: u64,
}

impl Default for SimulatorPanelState {
    fn default() -> Self {
        Self::from_template(&ProtocolTemplate::generic_binary_example())
    }
}

impl SimulatorPanelState {
    #[must_use]
    pub fn from_template(template: &ProtocolTemplate) -> Self {
        let mut generic_channels = Vec::with_capacity(MAX_WAVEFORM_CHANNELS);
        for idx in 0..MAX_WAVEFORM_CHANNELS {
            let (base, amp, period) = match idx {
                0 => (25.0, 5.0, 40),
                1 => (60.0, 10.0, 60),
                _ => (10.0 * (idx + 1) as f64, 4.0, 50),
            };
            generic_channels.push(SimFieldConfig {
                field_name: format!("CH{}", idx + 1),
                mode: SimSignalMode::Sine,
                base,
                amplitude: amp,
                period_frames: period,
            });
        }

        let mut state = Self {
            template_fingerprint: None,
            auto_increment_seq: true,
            next_sequence: 0,
            auto_timestamp_ms: true,
            manual_timestamp_ms: 0,
            sim_start_instant: Instant::now(),
            field_configs: Vec::new(),
            raw_overrides_input: String::new(),
            firewater_prefix: String::new(),
            stream_channel_count: 2,
            generic_channels,
            fault_selection: SimFaultSelection::None,
            skip_seq_delta: 2,
            truncate_tail_bytes: 3,
            noise_prefix: vec![0xFF, 0x00, 0x13, 0x37],
            split_frame_enabled: false,
            split_at_byte: 4,
            interval_ms: DEFAULT_SIM_INTERVAL_MS,
            tx_loopback: false,
            raw_hex_input: String::new(),
            raw_hex_error: None,
            last_error: None,
            manual_tick: 0,
            manual_injected_frames: 0,
        };
        state.sync_with_template(template);
        state
    }

    /// Synchronizes `field_configs` whenever `template` changes, preserving user edits for
    /// fields whose names remain unchanged and seeding informative defaults for new fields.
    pub fn sync_with_template(&mut self, template: &ProtocolTemplate) {
        let fp = template_fingerprint(template);
        if self.template_fingerprint == Some(fp) {
            return;
        }

        let previous = std::mem::take(&mut self.field_configs);
        let mut plot_idx = 0usize;

        for field in &template.fields {
            if matches!(
                field.role,
                FieldRole::Sequence | FieldRole::DeviceTimestampMs
            ) {
                continue;
            }
            if let Some(existing) = previous.iter().find(|c| c.field_name == field.name) {
                self.field_configs.push(existing.clone());
                if field.role == FieldRole::PlotChannel {
                    plot_idx += 1;
                }
                continue;
            }

            let config = match field.role {
                FieldRole::PlotChannel => {
                    let (base, amplitude, period_frames) = match plot_idx {
                        0 => (25.0, 5.0, 40),
                        1 => (60.0, 10.0, 60),
                        _ => (10.0 * (plot_idx + 1) as f64, 5.0, 50),
                    };
                    plot_idx += 1;
                    SimFieldConfig {
                        field_name: field.name.clone(),
                        mode: SimSignalMode::Sine,
                        base,
                        amplitude,
                        period_frames,
                    }
                }
                FieldRole::NodeId => SimFieldConfig {
                    field_name: field.name.clone(),
                    mode: SimSignalMode::Fixed,
                    base: 1.0,
                    amplitude: 0.0,
                    period_frames: 40,
                },
                FieldRole::MsgType | FieldRole::Field => {
                    #[allow(clippy::cast_precision_loss)]
                    let default_base = field.value_labels.first().map_or(
                        if field.role == FieldRole::MsgType {
                            1.0
                        } else {
                            0.0
                        },
                        |(v, _)| *v as f64,
                    );
                    SimFieldConfig {
                        field_name: field.name.clone(),
                        mode: SimSignalMode::Fixed,
                        base: default_base,
                        amplitude: 0.0,
                        period_frames: 40,
                    }
                }
                FieldRole::Sequence | FieldRole::DeviceTimestampMs => continue,
            };
            self.field_configs.push(config);
        }

        self.template_fingerprint = Some(fp);
    }

    /// Returns the effective device timestamp (in ms) for the current frame.
    #[must_use]
    pub fn effective_timestamp_ms(&self) -> u64 {
        if self.auto_timestamp_ms {
            #[allow(clippy::cast_possible_truncation)]
            let ms = self.sim_start_instant.elapsed().as_millis() as u64;
            ms
        } else {
            self.manual_timestamp_ms
        }
    }

    /// Maps the current UI fault selection into a [`FaultInjection`] descriptor.
    #[must_use]
    pub fn active_fault_injection(&self) -> FaultInjection {
        match self.fault_selection {
            SimFaultSelection::None => FaultInjection::None,
            SimFaultSelection::SkipSequence => {
                FaultInjection::SkipSequence(self.skip_seq_delta.max(1))
            }
            SimFaultSelection::CorruptChecksum => FaultInjection::CorruptChecksum,
            SimFaultSelection::PrependNoise => {
                FaultInjection::PrependNoise(self.noise_prefix.clone())
            }
            SimFaultSelection::TruncateTail => {
                FaultInjection::TruncateTail(self.truncate_tail_bytes.max(1))
            }
        }
    }

    /// Pure deterministic frame synthesis & preview builder for all supported [`ProtocolKind`]s.
    pub fn build_preview(
        &self,
        protocol_kind: ProtocolKind,
        template: &ProtocolTemplate,
        tick: u64,
        sequence: u64,
        timestamp_ms: u64,
        fault_override: Option<FaultInjection>,
    ) -> Result<EncodedFramePreview, String> {
        let overrides = if protocol_kind == ProtocolKind::CustomTemplate {
            parse_raw_byte_overrides(&self.raw_overrides_input)?
        } else {
            Vec::new()
        };
        let raw_hex_bytes = if protocol_kind == ProtocolKind::Raw {
            if self.raw_hex_input.trim().is_empty() {
                Vec::new()
            } else {
                validate_and_parse_hex(&self.raw_hex_input)
                    .map_err(|err| format!("原始 Hex 格式错误: {err}"))?
            }
        } else {
            Vec::new()
        };
        let fault = fault_override.unwrap_or_else(|| self.active_fault_injection());

        build_preview_from_parts(
            protocol_kind,
            template,
            &self.field_configs,
            &overrides,
            &self.firewater_prefix,
            self.stream_channel_count,
            &self.generic_channels,
            &raw_hex_bytes,
            tick,
            sequence,
            timestamp_ms,
            &fault,
        )
    }

    /// Validates current settings and snapshots them into an immutable [`SimStreamConfig`] for
    /// background periodic streaming.
    pub fn create_stream_snapshot(
        &self,
        protocol_kind: ProtocolKind,
        template: &ProtocolTemplate,
    ) -> Result<SimStreamConfig, String> {
        let raw_byte_overrides = if protocol_kind == ProtocolKind::CustomTemplate {
            template.validate()?;
            parse_raw_byte_overrides(&self.raw_overrides_input)?
        } else {
            Vec::new()
        };
        let raw_hex_bytes = if protocol_kind == ProtocolKind::Raw {
            let parsed = validate_and_parse_hex(&self.raw_hex_input)
                .map_err(|err| format!("原始 Hex 格式错误: {err}"))?;
            if parsed.is_empty() {
                return Err(
                    "Raw 透传模式下启动连续仿真前，请先在下方输入原始 Hex 字节或切换为协议模板"
                        .to_string(),
                );
            }
            parsed
        } else {
            Vec::new()
        };

        // Pre-validate FireWater / JustFloat configuration before starting worker thread.
        if matches!(
            protocol_kind,
            ProtocolKind::FireWater | ProtocolKind::JustFloat
        ) {
            let preview = self.build_preview(
                protocol_kind,
                template,
                0,
                self.next_sequence,
                self.manual_timestamp_ms,
                Some(FaultInjection::None),
            )?;
            if preview.wire_bytes.is_empty() {
                return Err("当前协议帧配置生成为空，无法启动连续仿真".to_string());
            }
        }

        Ok(SimStreamConfig {
            protocol_kind,
            template: template.clone(),
            field_configs: self.field_configs.clone(),
            raw_byte_overrides,
            firewater_prefix: self.firewater_prefix.clone(),
            stream_channel_count: self.stream_channel_count.clamp(1, MAX_WAVEFORM_CHANNELS),
            generic_channels: self.generic_channels.clone(),
            auto_increment_seq: self.auto_increment_seq,
            auto_timestamp_ms: self.auto_timestamp_ms,
            manual_timestamp_ms: self.manual_timestamp_ms,
            interval_ms: self
                .interval_ms
                .clamp(MIN_SIM_INTERVAL_MS, MAX_SIM_INTERVAL_MS),
            split_frame_enabled: self.split_frame_enabled,
            split_at_byte: self.split_at_byte.max(1),
            default_fault: self.active_fault_injection(),
            noise_prefix: self.noise_prefix.clone(),
            raw_hex_bytes,
        })
    }
}

#[allow(clippy::too_many_arguments)]
fn build_preview_from_parts(
    protocol_kind: ProtocolKind,
    template: &ProtocolTemplate,
    field_configs: &[SimFieldConfig],
    raw_byte_overrides: &[(usize, u8)],
    firewater_prefix: &str,
    stream_channel_count: usize,
    generic_channels: &[SimFieldConfig],
    raw_hex_bytes: &[u8],
    tick: u64,
    sequence: u64,
    timestamp_ms: u64,
    fault: &FaultInjection,
) -> Result<EncodedFramePreview, String> {
    match protocol_kind {
        ProtocolKind::CustomTemplate => {
            let field_values: Vec<(String, f64)> = field_configs
                .iter()
                .map(|cfg| (cfg.field_name.clone(), cfg.evaluate(tick)))
                .collect();
            let input = TemplateEncodeInput {
                field_values,
                raw_byte_overrides: raw_byte_overrides.to_vec(),
                seq: Some(sequence),
                device_ts_ms: Some(timestamp_ms),
                fault: fault.clone(),
            };
            encode_template_frame(template, &input)
        }
        ProtocolKind::FireWater => {
            let count = stream_channel_count
                .clamp(1, MAX_WAVEFORM_CHANNELS)
                .min(generic_channels.len());
            let values: Vec<f64> = generic_channels[..count]
                .iter()
                .map(|c| c.evaluate(tick))
                .collect();
            let prefix = (!firewater_prefix.trim().is_empty()).then_some(firewater_prefix);
            let clean_bytes = encode_firewater_line(&values, prefix)?;
            Ok(apply_non_template_fault(
                clean_bytes,
                "FireWater CSV (无校验)",
                fault,
                true,
            ))
        }
        ProtocolKind::JustFloat => {
            let count = stream_channel_count
                .clamp(1, MAX_WAVEFORM_CHANNELS)
                .min(generic_channels.len());
            let values: Vec<f64> = generic_channels[..count]
                .iter()
                .map(|c| c.evaluate(tick))
                .collect();
            let clean_bytes = encode_justfloat_frame(&values)?;
            Ok(apply_non_template_fault(
                clean_bytes,
                "JustFloat Tail = 00 00 80 7F",
                fault,
                false,
            ))
        }
        ProtocolKind::Raw => {
            if raw_hex_bytes.is_empty() {
                return Ok(EncodedFramePreview {
                    wire_bytes: Vec::new(),
                    clean_bytes: Vec::new(),
                    checksum_detail: "Raw 透传（请在下方输入 Hex 或切换协议）".to_string(),
                    warnings: Vec::new(),
                });
            }
            Ok(apply_non_template_fault(
                raw_hex_bytes.to_vec(),
                "Raw 透传",
                fault,
                false,
            ))
        }
    }
}

fn apply_non_template_fault(
    clean_bytes: Vec<u8>,
    base_detail: &str,
    fault: &FaultInjection,
    is_ascii_line: bool,
) -> EncodedFramePreview {
    let mut warnings = Vec::new();
    let mut checksum_detail = base_detail.to_string();

    let wire_bytes = match fault {
        FaultInjection::None => clean_bytes.clone(),
        FaultInjection::SkipSequence(_) => {
            warnings.push("当前协议不含帧序号字段，跳序号故障仅在自定义模板下生效".to_string());
            clean_bytes.clone()
        }
        FaultInjection::CorruptChecksum => {
            let mut corrupted = clean_bytes.clone();
            if is_ascii_line {
                // Corrupt payload before trailing `\n` so FireWater parser rejects the line.
                let target_idx = if corrupted.last() == Some(&b'\n') && corrupted.len() >= 2 {
                    corrupted.len() - 2
                } else {
                    corrupted.len().saturating_sub(1)
                };
                if let Some(slot) = corrupted.get_mut(target_idx) {
                    *slot = b'?';
                }
                checksum_detail.push_str(" (已破坏行载荷)");
            } else {
                if let Some(last) = corrupted.last_mut() {
                    *last ^= 0xFF;
                }
                checksum_detail.push_str(" (已破坏尾字节)");
            }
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
        FaultInjection::CoalesceSticky { count } => {
            let effective_count = (*count).clamp(
                baudcraft_protocols::MIN_COALESCE_STICKY_COUNT,
                baudcraft_protocols::MAX_COALESCE_STICKY_COUNT,
            );
            if *count != effective_count {
                warnings.push(format!(
                    "粘包合并帧数 {count} 超出支持范围 (2..=5)，已钳位至 {effective_count}"
                ));
            }
            let mut sticky = Vec::with_capacity(clean_bytes.len().saturating_mul(effective_count));
            for _ in 0..effective_count {
                sticky.extend_from_slice(&clean_bytes);
            }
            checksum_detail = format!(
                "粘包合并 {effective_count} 帧 ({} B) · {base_detail}",
                sticky.len()
            );
            sticky
        }
        FaultInjection::DuplicateFrame => {
            let mut dup = Vec::with_capacity(clean_bytes.len().saturating_mul(2));
            dup.extend_from_slice(&clean_bytes);
            dup.extend_from_slice(&clean_bytes);
            checksum_detail = format!("重复帧 ×2 · {base_detail}");
            dup
        }
        FaultInjection::DataSpike { .. } => {
            warnings.push("合法校验突跳故障仅在自定义模板下生效".to_string());
            clean_bytes.clone()
        }
    };

    EncodedFramePreview {
        wire_bytes,
        clean_bytes,
        checksum_detail,
        warnings,
    }
}

#[cfg(test)]
#[derive(Default)]
struct SimulatorLayoutProbe {
    controls: Vec<(String, egui::Rect)>,
}

#[cfg(test)]
impl SimulatorLayoutProbe {
    fn record(&mut self, name: impl Into<String>, rect: egui::Rect) {
        self.controls.push((name.into(), rect));
    }
}

fn nowrap_label(ui: &mut egui::Ui, text: impl Into<egui::WidgetText>) -> egui::Response {
    ui.add(egui::Label::new(text).wrap_mode(egui::TextWrapMode::Extend))
}

/// Measures `text` with `font_id` and, when its natural width exceeds `max_text_width`,
/// truncates cleanly on a UTF-8 character boundary with a trailing `"…"` ellipsis so badge pills
/// never overflow narrow dock panes.
fn layout_clamped_badge_galley(
    painter: &egui::Painter,
    text: &str,
    font_id: &egui::FontId,
    fg: Color32,
    max_text_width: f32,
) -> (std::sync::Arc<egui::Galley>, bool) {
    let full = painter.layout_no_wrap(text.to_owned(), font_id.clone(), fg);
    if !max_text_width.is_finite() || full.size().x <= max_text_width {
        return (full, false);
    }

    let char_ends: Vec<usize> = text.char_indices().map(|(i, c)| i + c.len_utf8()).collect();
    let mut lo = 0usize;
    let mut hi = char_ends.len();
    let mut best = painter.layout_no_wrap("…".to_string(), font_id.clone(), fg);

    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        let prefix = &text[..char_ends[mid - 1]];
        let candidate = format!("{prefix}…");
        let galley = painter.layout_no_wrap(candidate, font_id.clone(), fg);
        if galley.size().x <= max_text_width {
            best = galley;
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }

    (best, true)
}

#[allow(clippy::too_many_arguments)]
fn render_badge_pill(
    ui: &mut egui::Ui,
    text: &str,
    fg: Color32,
    bg: Color32,
    border: Color32,
    corner_radius: CornerRadius,
    hover_text: &str,
) -> egui::Response {
    let font_id = egui::TextStyle::Small.resolve(ui.style());
    let max_pill_width = (ui.max_rect().width() - 2.0).max(48.0);
    let max_text_width = (max_pill_width - 12.0).max(16.0);
    let (galley, was_truncated) =
        layout_clamped_badge_galley(ui.painter(), text, &font_id, fg, max_text_width);
    let desired_size = Vec2::new(
        (galley.size().x + 12.0).min(max_pill_width),
        (galley.size().y + 4.0).max(20.0),
    );
    let (rect, response) = ui.allocate_exact_size(desired_size, egui::Sense::hover());
    if ui.is_rect_visible(rect) {
        ui.painter().rect(
            rect,
            corner_radius,
            bg,
            Stroke::new(1.0, border),
            egui::StrokeKind::Inside,
        );
        let text_pos = Pos2::new(
            rect.center().x - galley.size().x * 0.5,
            rect.center().y - galley.size().y * 0.5,
        );
        ui.painter().galley(text_pos, galley, fg);
    }
    if was_truncated {
        if hover_text.is_empty() {
            response.on_hover_text(text)
        } else {
            response.on_hover_text(format!("{text}\n{hover_text}"))
        }
    } else {
        response.on_hover_text(hover_text)
    }
}

fn section_card_frame(palette: &ThemePalette) -> egui::Frame {
    egui::Frame::new()
        .fill(palette.bg_elevated)
        .stroke(Stroke::new(1.0, palette.border))
        .corner_radius(CornerRadius::same(theme::PANEL_CORNER_RADIUS))
        .inner_margin(egui::Margin::same(8))
}

/// Renders the interactive `模拟串口` dock panel and returns any emitted [`SimulatorAction`]s.
pub fn render_simulator_panel(
    ui: &mut egui::Ui,
    state: &mut SimulatorPanelState,
    view: SimulatorPanelView,
    protocol_kind: ProtocolKind,
    active_template: &ProtocolTemplate,
    palette: &ThemePalette,
) -> Vec<SimulatorAction> {
    render_simulator_panel_inner(
        ui,
        state,
        view,
        protocol_kind,
        active_template,
        palette,
        #[cfg(test)]
        None,
    )
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn render_simulator_panel_inner(
    ui: &mut egui::Ui,
    state: &mut SimulatorPanelState,
    view: SimulatorPanelView,
    protocol_kind: ProtocolKind,
    active_template: &ProtocolTemplate,
    palette: &ThemePalette,
    #[cfg(test)] mut probe: Option<&mut SimulatorLayoutProbe>,
) -> Vec<SimulatorAction> {
    state.sync_with_template(active_template);

    let mut actions = Vec::new();
    let mut config_changed = false;
    let control_radius = CornerRadius::same(theme::CORNER_RADIUS);

    egui::ScrollArea::vertical()
        .id_salt("baudcraft_simulator_panel_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
            ui.spacing_mut().button_padding = Vec2::new(8.0, 4.0);

            // -----------------------------------------------------------------
            // Section 1: 运行控制栏
            // -----------------------------------------------------------------
            section_card_frame(palette).show(ui, |ui| {
                ui.set_width(ui.available_width());

                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                    let (status_text, fg, bg, border, hover) = if view.active && view.streaming {
                        (
                            "● 连续仿真中",
                            palette.accent,
                            palette.info_surface_bg(),
                            palette.accent,
                            "虚拟串口正在按周期自动注入协议帧",
                        )
                    } else if view.active {
                        (
                            "● 模拟串口就绪",
                            palette.rx_green,
                            palette.success_surface_bg(),
                            palette.rx_green,
                            "虚拟串口已启动，可单帧注入或启动连续仿真",
                        )
                    } else {
                        (
                            "○ 未启动",
                            palette.text_muted,
                            palette.bg_panel,
                            palette.border,
                            "点击下方「启动模拟串口」即可无硬件调试协议与波形",
                        )
                    };
                    let pill = render_badge_pill(ui, status_text, fg, bg, border, control_radius, hover);
                    #[cfg(test)]
                    if let Some(p) = probe.as_deref_mut() {
                        p.record("status_pill", pill.rect);
                    }
                    #[cfg(not(test))]
                    drop(pill);

                    let count_text = format!("已注入: {} 帧", view.injected_frames);
                    let count_resp = nowrap_label(
                        ui,
                        RichText::new(count_text)
                            .small()
                            .monospace()
                            .color(palette.text_muted),
                    );
                    #[cfg(test)]
                    if let Some(p) = probe.as_deref_mut() {
                        p.record("injected_count", count_resp.rect);
                    }
                    #[cfg(not(test))]
                    drop(count_resp);

                    if view.dropped_frames > 0 {
                        let drop_text = format!("背压丢弃: {}", view.dropped_frames);
                        let drop_resp = render_badge_pill(
                            ui,
                            &drop_text,
                            palette.warning_text_fg(),
                            palette.warning_surface_bg(),
                            palette.tx_amber,
                            control_radius,
                            "模拟串口接收缓冲满载时丢弃的连续仿真帧数",
                        );
                        #[cfg(test)]
                        if let Some(p) = probe.as_deref_mut() {
                            p.record("dropped_pill", drop_resp.rect);
                        }
                        #[cfg(not(test))]
                        drop(drop_resp);
                    }
                });

                ui.add_space(4.0);

                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);

                    if view.active {
                        let stop_btn = egui::Button::new(
                            RichText::new("停止模拟口").strong().color(palette.alert_red),
                        )
                        .fill(palette.error_surface_bg())
                        .stroke(Stroke::new(1.0, palette.alert_red))
                        .corner_radius(control_radius);
                        let resp = ui
                            .add(stop_btn)
                            .on_hover_text("关闭虚拟模拟串口并停止全部后台仿真线程");
                        #[cfg(test)]
                        if let Some(p) = probe.as_deref_mut() {
                            p.record("sim_start_stop", resp.rect);
                        }
                        if resp.clicked() {
                            actions.push(SimulatorAction::StopSimulator);
                        }
                    } else {
                        let start_btn = egui::Button::new(
                            RichText::new("启动模拟串口")
                                .strong()
                                .color(palette.accent_fg),
                        )
                        .fill(palette.accent)
                        .stroke(Stroke::NONE)
                        .corner_radius(control_radius);
                        let resp = ui
                            .add(start_btn)
                            .on_hover_text("开启内置虚拟模拟串口，直接驱动终端、波形显示器与帧检视器");
                        #[cfg(test)]
                        if let Some(p) = probe.as_deref_mut() {
                            p.record("sim_start_stop", resp.rect);
                        }
                        if resp.clicked() {
                            actions.push(SimulatorAction::StartSimulator);
                        }
                    }

                    let can_inject_once = view.active && !view.streaming;
                    let inject_btn = egui::Button::new(
                        RichText::new("发送 1 帧").color(if can_inject_once {
                            palette.text_primary
                        } else {
                            palette.text_muted
                        }),
                    )
                    .fill(palette.bg_panel)
                    .stroke(Stroke::new(1.0, palette.border))
                    .corner_radius(control_radius);
                    let inject_resp = ui
                        .add_enabled(can_inject_once, inject_btn)
                        .on_hover_text("按当前字段与故障配置立即向模拟串口 RX 注入 1 帧")
                        .on_disabled_hover_text(if view.streaming {
                            "连续仿真运行中，请使用「流中瞬时注入」或先停止连续仿真"
                        } else {
                            "请先启动模拟串口后再发送单帧"
                        });
                    #[cfg(test)]
                    if let Some(p) = probe.as_deref_mut() {
                        p.record("inject_once", inject_resp.rect);
                    }
                    if inject_resp.clicked() {
                        actions.push(SimulatorAction::InjectCurrentFrame);
                    }

                    let stream_btn = if view.streaming {
                        egui::Button::new(
                            RichText::new("停止连续仿真")
                                .strong()
                                .color(palette.warning_text_fg()),
                        )
                        .fill(palette.warning_surface_bg())
                        .stroke(Stroke::new(1.0, palette.tx_amber))
                        .corner_radius(control_radius)
                    } else {
                        egui::Button::new(
                            RichText::new("启动连续仿真").strong().color(if view.active {
                                palette.rx_green
                            } else {
                                palette.text_muted
                            }),
                        )
                        .fill(if view.active {
                            palette.success_surface_bg()
                        } else {
                            palette.bg_panel
                        })
                        .stroke(Stroke::new(
                            1.0,
                            if view.active {
                                palette.rx_green
                            } else {
                                palette.border
                            },
                        ))
                        .corner_radius(control_radius)
                    };
                    let stream_resp = ui
                        .add_enabled(view.active, stream_btn)
                        .on_hover_text("按下方周期自动连续生成协议帧流");
                    #[cfg(test)]
                    if let Some(p) = probe.as_deref_mut() {
                        p.record("stream_toggle", stream_resp.rect);
                    }
                    if stream_resp.clicked() {
                        if view.streaming {
                            actions.push(SimulatorAction::StopStream);
                        } else {
                            actions.push(SimulatorAction::StartStream);
                        }
                    }

                    nowrap_label(ui, RichText::new("间隔").small().color(palette.text_muted));
                    let interval_resp = ui
                        .add_enabled(
                            !view.streaming,
                            egui::DragValue::new(&mut state.interval_ms)
                                .range(MIN_SIM_INTERVAL_MS..=MAX_SIM_INTERVAL_MS)
                                .speed(5.0)
                                .suffix(" ms"),
                        )
                        .on_hover_text("连续仿真帧间隔（20 ~ 5000 ms，停止流后可调）");
                    #[cfg(test)]
                    if let Some(p) = probe.as_deref_mut() {
                        p.record("interval_ms", interval_resp.rect);
                    }
                    #[cfg(not(test))]
                    drop(interval_resp);

                    let mut loopback = state.tx_loopback;
                    let lb_resp = ui
                        .add(egui::Checkbox::new(&mut loopback, "TX→RX 环回"))
                        .on_hover_text("开启后，在「发送控制」发出的任意字节将直接环回至 RX 接收流");
                    #[cfg(test)]
                    if let Some(p) = probe.as_deref_mut() {
                        p.record("tx_loopback", lb_resp.rect);
                    }
                    if lb_resp.changed() {
                        state.tx_loopback = loopback;
                        actions.push(SimulatorAction::SetTxLoopback(loopback));
                    }
                });

                if let Some(ref err) = state.last_error {
                    ui.add_space(4.0);
                    egui::Frame::new()
                        .fill(palette.error_surface_bg())
                        .stroke(Stroke::new(1.0, palette.alert_red))
                        .corner_radius(control_radius)
                        .inner_margin(egui::Margin::symmetric(8, 4))
                        .show(ui, |ui| {
                            ui.label(RichText::new(err).small().color(palette.alert_red));
                        });
                }
            });

            // -----------------------------------------------------------------
            // Section 2: 实时故障注入
            // -----------------------------------------------------------------
            section_card_frame(palette).show(ui, |ui| {
                ui.set_width(ui.available_width());

                nowrap_label(
                    ui,
                    RichText::new("实时故障注入")
                        .strong()
                        .color(palette.text_primary),
                );
                ui.add_space(2.0);

                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(5.0, 4.0);
                    for mode in SimFaultSelection::ALL {
                        let selected = state.fault_selection == mode;
                        let is_fault = mode != SimFaultSelection::None;
                        let (fg, bg, border) = if selected {
                            if is_fault {
                                (
                                    palette.warning_text_fg(),
                                    palette.warning_surface_bg(),
                                    palette.tx_amber,
                                )
                            } else {
                                (palette.accent_fg, palette.accent, palette.accent)
                            }
                        } else {
                            (palette.text_primary, palette.bg_panel, palette.border)
                        };
                        let btn = egui::Button::new(RichText::new(mode.label()).small().color(fg))
                            .fill(bg)
                            .stroke(Stroke::new(1.0, border))
                            .corner_radius(control_radius);
                        let resp = ui.add(btn);
                        #[cfg(test)]
                        if let Some(p) = probe.as_deref_mut() {
                            p.record(format!("fault_{mode:?}"), resp.rect);
                        }
                        if resp.clicked() && state.fault_selection != mode {
                            state.fault_selection = mode;
                            config_changed = true;
                        }
                    }
                });

                ui.add_space(2.0);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                    if state.fault_selection == SimFaultSelection::SkipSequence {
                        nowrap_label(
                            ui,
                            RichText::new("跳过帧数").small().color(palette.text_muted),
                        );
                        let r = ui.add(
                            egui::DragValue::new(&mut state.skip_seq_delta)
                                .range(1..=1000)
                                .prefix("+"),
                        );
                        if r.changed() {
                            config_changed = true;
                        }
                        #[cfg(test)]
                        if let Some(p) = probe.as_deref_mut() {
                            p.record("skip_delta", r.rect);
                        }
                    }
                    if state.fault_selection == SimFaultSelection::TruncateTail {
                        nowrap_label(
                            ui,
                            RichText::new("截断尾字节")
                                .small()
                                .color(palette.text_muted),
                        );
                        let r = ui.add(
                            egui::DragValue::new(&mut state.truncate_tail_bytes)
                                .range(1..=64)
                                .suffix(" B"),
                        );
                        if r.changed() {
                            config_changed = true;
                        }
                        #[cfg(test)]
                        if let Some(p) = probe.as_deref_mut() {
                            p.record("truncate_bytes", r.rect);
                        }
                    }

                    let split_resp = ui
                        .checkbox(&mut state.split_frame_enabled, "拆包半包发送")
                        .on_hover_text("将单帧拆分为两段独立 RX 块注入，验证协议流式拼帧能力");
                    if split_resp.changed() {
                        config_changed = true;
                    }
                    #[cfg(test)]
                    if let Some(p) = probe.as_deref_mut() {
                        p.record("split_toggle", split_resp.rect);
                    }

                    if state.split_frame_enabled {
                        nowrap_label(
                            ui,
                            RichText::new("拆包位置").small().color(palette.text_muted),
                        );
                        let r = ui.add(
                            egui::DragValue::new(&mut state.split_at_byte)
                                .range(1..=64)
                                .suffix(" B"),
                        );
                        if r.changed() {
                            config_changed = true;
                        }
                        #[cfg(test)]
                        if let Some(p) = probe.as_deref_mut() {
                            p.record("split_at", r.rect);
                        }
                    }
                });

                if view.streaming {
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(5.0, 4.0);
                        nowrap_label(
                            ui,
                            RichText::new("流中瞬时注入:")
                                .small()
                                .strong()
                                .color(palette.warning_text_fg()),
                        );

                        let is_custom_template = protocol_kind == ProtocolKind::CustomTemplate;
                        let one_shots = [
                            (
                                "+1 跳帧",
                                SimOneShotFault::SkipSequence(state.skip_seq_delta.max(1)),
                                "oneshot_skip",
                                "下一帧跳过序号以触发波形断线与丢帧告警",
                                is_custom_template,
                                Some("跳序号仅在自定义模板协议下生效"),
                            ),
                            (
                                "+1 坏校验",
                                SimOneShotFault::CorruptChecksum,
                                "oneshot_crc",
                                "下一帧翻转尾校验字节以测试 CRC 错误拦截",
                                true,
                                None,
                            ),
                            (
                                "+1 噪声帧",
                                SimOneShotFault::PrependNoise,
                                "oneshot_noise",
                                "下一帧前置随机噪声字节以测试帧头重同步",
                                true,
                                None,
                            ),
                            (
                                "+1 拆包",
                                SimOneShotFault::SplitHalf,
                                "oneshot_split",
                                "下一帧按中点拆成两段独立分片发送",
                                true,
                                None,
                            ),
                        ];

                        for (label, fault_kind, _key, hover, enabled, disabled_hover) in one_shots {
                            let (fg, bg, border) = if enabled {
                                (
                                    palette.warning_text_fg(),
                                    palette.warning_surface_bg(),
                                    palette.tx_amber,
                                )
                            } else {
                                (palette.text_muted, palette.bg_panel, palette.border)
                            };
                            let btn = egui::Button::new(RichText::new(label).small().color(fg))
                                .fill(bg)
                                .stroke(Stroke::new(1.0, border))
                                .corner_radius(control_radius);
                            let mut resp = ui.add_enabled(enabled, btn).on_hover_text(hover);
                            if let Some(reason) = disabled_hover {
                                resp = resp.on_disabled_hover_text(reason);
                            }
                            #[cfg(test)]
                            if let Some(p) = probe.as_deref_mut() {
                                p.record(_key, resp.rect);
                            }
                            if resp.clicked() {
                                actions.push(SimulatorAction::TriggerOneShotFault(fault_kind));
                            }
                        }
                    });
                }
            });

            // -----------------------------------------------------------------
            // Section 3: 线缆字节 & 校验实时预览
            // -----------------------------------------------------------------
            let preview_ts_ms = if state.auto_timestamp_ms {
                state.effective_timestamp_ms()
            } else {
                state.manual_timestamp_ms
            };
            let preview_res = state.build_preview(
                protocol_kind,
                active_template,
                state.manual_tick,
                state.next_sequence,
                preview_ts_ms,
                None,
            );

            section_card_frame(palette).show(ui, |ui| {
                ui.set_width(ui.available_width());

                match preview_res {
                    Ok(preview) => {
                        let hex_str = format_hex_upper(&preview.wire_bytes);
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                            nowrap_label(
                                ui,
                                RichText::new("线缆字节 & 校验预览")
                                    .strong()
                                    .color(palette.text_primary),
                            );
                            let len_text = format!("{} B", preview.wire_bytes.len());
                            let len_resp = render_badge_pill(
                                ui,
                                &len_text,
                                palette.accent,
                                palette.info_surface_bg(),
                                palette.accent,
                                control_radius,
                                "实际注入模拟串口的线缆字节总长度",
                            );
                            #[cfg(test)]
                            if let Some(p) = probe.as_deref_mut() {
                                p.record("preview_len", len_resp.rect);
                            }
                            #[cfg(not(test))]
                            drop(len_resp);

                            let is_corrupted =
                                matches!(state.fault_selection, SimFaultSelection::CorruptChecksum);
                            let chk_resp = render_badge_pill(
                                ui,
                                &preview.checksum_detail,
                                if is_corrupted {
                                    palette.alert_red
                                } else {
                                    palette.rx_green
                                },
                                if is_corrupted {
                                    palette.error_surface_bg()
                                } else {
                                    palette.success_surface_bg()
                                },
                                if is_corrupted {
                                    palette.alert_red
                                } else {
                                    palette.rx_green
                                },
                                control_radius,
                                "根据当前帧体实时计算的校验结果",
                            );
                            #[cfg(test)]
                            if let Some(p) = probe.as_deref_mut() {
                                p.record("preview_checksum", chk_resp.rect);
                            }
                            #[cfg(not(test))]
                            drop(chk_resp);

                            let copy_btn = egui::Button::new(
                                RichText::new("复制 Hex").small().color(palette.text_primary),
                            )
                            .fill(palette.bg_panel)
                            .stroke(Stroke::new(1.0, palette.border))
                            .corner_radius(control_radius);
                            let copy_resp = ui
                                .add_enabled(!hex_str.is_empty(), copy_btn)
                                .on_hover_text("将当前预览线缆 Hex 复制到剪贴板");
                            #[cfg(test)]
                            if let Some(p) = probe.as_deref_mut() {
                                p.record("copy_preview_hex", copy_resp.rect);
                            }
                            if copy_resp.clicked() {
                                actions.push(SimulatorAction::CopyPreviewHex(hex_str.clone()));
                            }
                        });

                        ui.add_space(4.0);
                        egui::Frame::new()
                            .fill(palette.input_bg())
                            .stroke(Stroke::new(1.0, palette.border))
                            .corner_radius(control_radius)
                            .inner_margin(egui::Margin::symmetric(8, 6))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                let display_hex = if hex_str.is_empty() {
                                    "（空帧）".to_string()
                                } else {
                                    hex_str
                                };
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(display_hex)
                                            .monospace()
                                            .small()
                                            .color(palette.text_primary),
                                    )
                                    .wrap(),
                                );
                            });

                        for warning in &preview.warnings {
                            ui.add_space(2.0);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(format!("⚠ {warning}"))
                                        .small()
                                        .color(palette.warning_text_fg()),
                                )
                                .wrap(),
                            );
                        }
                    }
                    Err(err) => {
                        nowrap_label(
                            ui,
                            RichText::new("线缆字节 & 校验预览")
                                .strong()
                                .color(palette.text_primary),
                        );
                        ui.add_space(2.0);
                        egui::Frame::new()
                            .fill(palette.error_surface_bg())
                            .stroke(Stroke::new(1.0, palette.alert_red))
                            .corner_radius(control_radius)
                            .inner_margin(egui::Margin::symmetric(8, 5))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(format!("编码预览错误: {err}"))
                                            .small()
                                            .color(palette.alert_red),
                                    )
                                    .wrap(),
                                );
                            });
                    }
                }
            });

            // -----------------------------------------------------------------
            // Section 4: 帧格式与字段生成器
            // -----------------------------------------------------------------
            section_card_frame(palette).show(ui, |ui| {
                ui.set_width(ui.available_width());

                match protocol_kind {
                    ProtocolKind::CustomTemplate => {
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                            nowrap_label(
                                ui,
                                RichText::new("字段生成器")
                                    .strong()
                                    .color(palette.text_primary),
                            );
                            let tpl_badge = format!("模板: {}", active_template.name);
                            let resp = render_badge_pill(
                                ui,
                                &tpl_badge,
                                palette.accent,
                                palette.info_surface_bg(),
                                palette.accent,
                                control_radius,
                                "当前激活的自定义协议模板（在「协议帧检视」中可编辑或导入 JSON）",
                            );
                            #[cfg(test)]
                            if let Some(p) = probe.as_deref_mut() {
                                p.record("tpl_badge", resp.rect);
                            }
                            #[cfg(not(test))]
                            drop(resp);
                        });

                        ui.add_space(4.0);
                        // Sequence & device timestamp controls
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                            let seq_chk = ui.checkbox(&mut state.auto_increment_seq, "自动递增序号");
                            if seq_chk.changed() {
                                config_changed = true;
                            }
                            #[cfg(test)]
                            if let Some(p) = probe.as_deref_mut() {
                                p.record("seq_auto", seq_chk.rect);
                            }

                            nowrap_label(
                                ui,
                                RichText::new("序号").small().color(palette.text_muted),
                            );
                            let seq_drag = ui.add_enabled(
                                !view.streaming,
                                egui::DragValue::new(&mut state.next_sequence).speed(1.0),
                            );
                            if seq_drag.changed() {
                                config_changed = true;
                            }
                            #[cfg(test)]
                            if let Some(p) = probe.as_deref_mut() {
                                p.record("seq_value", seq_drag.rect);
                            }

                            let ts_chk = ui.checkbox(&mut state.auto_timestamp_ms, "自动设备时间");
                            if ts_chk.changed() {
                                config_changed = true;
                            }
                            #[cfg(test)]
                            if let Some(p) = probe.as_deref_mut() {
                                p.record("ts_auto", ts_chk.rect);
                            }

                            if !state.auto_timestamp_ms {
                                let ts_drag = ui.add(
                                    egui::DragValue::new(&mut state.manual_timestamp_ms)
                                        .speed(10.0)
                                        .suffix(" ms"),
                                );
                                if ts_drag.changed() {
                                    config_changed = true;
                                }
                                #[cfg(test)]
                                if let Some(p) = probe.as_deref_mut() {
                                    p.record("ts_manual", ts_drag.rect);
                                }
                            }
                        });

                        ui.add_space(4.0);
                        // Per-field dynamic signal controls
                        for (idx, cfg) in state.field_configs.iter_mut().enumerate() {
                            let template_field = active_template
                                .fields
                                .iter()
                                .find(|f| f.name == cfg.field_name);
                            let value_labels =
                                template_field.map_or(&[][..], |f| f.value_labels.as_slice());
                            let unit = template_field.map_or("", |f| f.unit.as_str());

                            if render_field_config_row(
                                ui,
                                idx,
                                cfg,
                                value_labels,
                                unit,
                                "tpl_field",
                                palette,
                                #[cfg(test)]
                                &mut probe,
                            ) {
                                config_changed = true;
                            }
                        }

                        ui.add_space(4.0);
                        let overrides_err = parse_raw_byte_overrides(&state.raw_overrides_input).err();
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                            nowrap_label(
                                ui,
                                RichText::new("字节覆盖")
                                    .small()
                                    .color(palette.text_muted),
                            );
                            let avail = ui.available_size_before_wrap().x;
                            let edit_w = (avail - 8.0).clamp(120.0, 260.0);
                            let resp = ui
                                .add(
                                    egui::TextEdit::singleline(&mut state.raw_overrides_input)
                                        .id_salt("sim_raw_overrides_input")
                                        .desired_width(edit_w)
                                        .hint_text("可选 offset=HH，如 2=01, 5=FF"),
                                )
                                .on_hover_text("在非帧头、非长度、非校验区域按偏移覆盖原始字节");
                            if resp.changed() {
                                config_changed = true;
                            }
                            #[cfg(test)]
                            if let Some(p) = probe.as_deref_mut() {
                                p.record("raw_overrides", resp.rect);
                            }
                        });
                        if let Some(err) = overrides_err {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(err).small().color(palette.alert_red),
                                )
                                .wrap(),
                            );
                        }
                    }
                    ProtocolKind::FireWater | ProtocolKind::JustFloat => {
                        let proto_title = if protocol_kind == ProtocolKind::FireWater {
                            "FireWater CSV 通道生成器"
                        } else {
                            "JustFloat 二进制通道生成器"
                        };
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                            nowrap_label(
                                ui,
                                RichText::new(proto_title)
                                    .strong()
                                    .color(palette.text_primary),
                            );
                            nowrap_label(
                                ui,
                                RichText::new("通道数").small().color(palette.text_muted),
                            );
                            let ch_resp = ui.add(
                                egui::DragValue::new(&mut state.stream_channel_count)
                                    .range(1..=MAX_WAVEFORM_CHANNELS),
                            );
                            if ch_resp.changed() {
                                config_changed = true;
                            }
                            #[cfg(test)]
                            if let Some(p) = probe.as_deref_mut() {
                                p.record("stream_ch_count", ch_resp.rect);
                            }

                            if protocol_kind == ProtocolKind::FireWater {
                                nowrap_label(
                                    ui,
                                    RichText::new("前缀").small().color(palette.text_muted),
                                );
                                let pfx_resp = ui.add(
                                    egui::TextEdit::singleline(&mut state.firewater_prefix)
                                        .id_salt("sim_firewater_prefix")
                                        .desired_width(88.0)
                                        .hint_text("可选, 如 d"),
                                );
                                if pfx_resp.changed() {
                                    config_changed = true;
                                }
                                #[cfg(test)]
                                if let Some(p) = probe.as_deref_mut() {
                                    p.record("fw_prefix", pfx_resp.rect);
                                }
                            }
                        });

                        ui.add_space(4.0);
                        let count = state
                            .stream_channel_count
                            .clamp(1, MAX_WAVEFORM_CHANNELS)
                            .min(state.generic_channels.len());
                        for (idx, cfg) in state.generic_channels[..count].iter_mut().enumerate() {
                            if render_field_config_row(
                                ui,
                                idx,
                                cfg,
                                &[],
                                "",
                                "generic_ch",
                                palette,
                                #[cfg(test)]
                                &mut probe,
                            ) {
                                config_changed = true;
                            }
                        }
                    }
                    ProtocolKind::Raw => {
                        nowrap_label(
                            ui,
                            RichText::new("当前处于 Raw 透传模式")
                                .strong()
                                .color(palette.text_primary),
                        );
                        ui.add(
                            egui::Label::new(
                                RichText::new(
                                    "可直接使用下方「原始 Hex 直接注入」，或一键切换协议启用波形与帧检视：",
                                )
                                .small()
                                .color(palette.text_muted),
                            )
                            .wrap(),
                        );
                        ui.add_space(4.0);
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                            for (label, target, _key) in [
                                ("切换自定义模板", ProtocolKind::CustomTemplate, "switch_tpl"),
                                ("切换 FireWater", ProtocolKind::FireWater, "switch_fw"),
                                ("切换 JustFloat", ProtocolKind::JustFloat, "switch_jf"),
                            ] {
                                let btn = egui::Button::new(
                                    RichText::new(label).small().color(palette.accent),
                                )
                                .fill(palette.info_surface_bg())
                                .stroke(Stroke::new(1.0, palette.accent))
                                .corner_radius(control_radius);
                                let resp = ui.add(btn);
                                #[cfg(test)]
                                if let Some(p) = probe.as_deref_mut() {
                                    p.record(_key, resp.rect);
                                }
                                if resp.clicked() {
                                    actions.push(SimulatorAction::SwitchProtocol(target));
                                }
                            }
                        });
                    }
                }
            });

            // -----------------------------------------------------------------
            // Section 5: 原始 Hex 直接注入
            // -----------------------------------------------------------------
            section_card_frame(palette).show(ui, |ui| {
                ui.set_width(ui.available_width());

                nowrap_label(
                    ui,
                    RichText::new("原始 Hex 直接注入")
                        .strong()
                        .color(palette.text_primary),
                );
                ui.add_space(2.0);

                let hex_edit_resp = ui.add(
                    egui::TextEdit::multiline(&mut state.raw_hex_input)
                        .id_salt("sim_raw_hex_direct_input")
                        .desired_rows(2)
                        .desired_width(ui.available_width())
                        .code_editor()
                        .hint_text("粘贴十六进制字节，如: AA 55 01 01 08 00 00 03 E8 09 C4 19 64"),
                );
                if hex_edit_resp.changed() && protocol_kind == ProtocolKind::Raw {
                    config_changed = true;
                }
                #[cfg(test)]
                if let Some(p) = probe.as_deref_mut() {
                    p.record("raw_hex_input", hex_edit_resp.rect);
                }

                let parsed_raw = if state.raw_hex_input.trim().is_empty() {
                    state.raw_hex_error = None;
                    Ok(Vec::new())
                } else {
                    match validate_and_parse_hex(&state.raw_hex_input) {
                        Ok(bytes) => {
                            state.raw_hex_error = None;
                            Ok(bytes)
                        }
                        Err(err) => {
                            let msg = format!("Hex 校验失败: {err}");
                            state.raw_hex_error = Some(msg.clone());
                            Err(msg)
                        }
                    }
                };

                if let Some(ref err) = state.raw_hex_error {
                    ui.add(
                        egui::Label::new(RichText::new(err).small().color(palette.alert_red)).wrap(),
                    );
                }

                ui.add_space(4.0);
                let can_inject_raw =
                    view.active && parsed_raw.as_ref().is_ok_and(|b| !b.is_empty());
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                    let inject_raw_btn = egui::Button::new(
                        RichText::new("注入原始 Hex").color(if can_inject_raw {
                            palette.text_primary
                        } else {
                            palette.text_muted
                        }),
                    )
                    .fill(palette.bg_panel)
                    .stroke(Stroke::new(1.0, palette.border))
                    .corner_radius(control_radius);
                    let r1 = ui
                        .add_enabled(can_inject_raw, inject_raw_btn)
                        .on_hover_text("将上方原始 Hex 字节作为单个完整分片注入模拟串口 RX");
                    #[cfg(test)]
                    if let Some(p) = probe.as_deref_mut() {
                        p.record("inject_raw_hex", r1.rect);
                    }
                    if r1.clicked()
                        && let Ok(ref bytes) = parsed_raw
                    {
                        actions.push(SimulatorAction::InjectRawHex {
                            bytes: bytes.clone(),
                            split: false,
                        });
                    }

                    let split_raw_btn = egui::Button::new(
                        RichText::new("拆包注入").color(if can_inject_raw {
                            palette.text_primary
                        } else {
                            palette.text_muted
                        }),
                    )
                    .fill(palette.bg_panel)
                    .stroke(Stroke::new(1.0, palette.border))
                    .corner_radius(control_radius);
                    let r2 = ui
                        .add_enabled(can_inject_raw, split_raw_btn)
                        .on_hover_text("将上方原始 Hex 按设定拆包位置分为两段依次注入模拟串口 RX");
                    #[cfg(test)]
                    if let Some(p) = probe {
                        p.record("inject_raw_split", r2.rect);
                    }
                    if r2.clicked()
                        && let Ok(ref bytes) = parsed_raw
                    {
                        actions.push(SimulatorAction::InjectRawHex {
                            bytes: bytes.clone(),
                            split: true,
                        });
                    }
                });
            });
        });

    if view.streaming && config_changed {
        actions.push(SimulatorAction::SyncLiveStreamConfig);
    }

    actions
}

#[allow(clippy::too_many_arguments)]
fn render_field_config_row(
    ui: &mut egui::Ui,
    idx: usize,
    cfg: &mut SimFieldConfig,
    value_labels: &[(i64, String)],
    unit: &str,
    salt_prefix: &str,
    palette: &ThemePalette,
    #[cfg(test)] probe: &mut Option<&mut SimulatorLayoutProbe>,
) -> bool {
    let mut changed = false;
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(5.0, 3.0);

        let name_text = if unit.is_empty() {
            cfg.field_name.clone()
        } else {
            format!("{} ({unit})", cfg.field_name)
        };
        let name_resp = nowrap_label(
            ui,
            RichText::new(name_text)
                .small()
                .strong()
                .color(palette.text_primary),
        );
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.record(format!("{salt_prefix}_{idx}_name"), name_resp.rect);
        }
        #[cfg(not(test))]
        drop(name_resp);

        if !value_labels.is_empty() {
            #[allow(clippy::cast_possible_truncation)]
            let current_i64 = cfg.base.round() as i64;
            let selected_label = value_labels
                .iter()
                .find(|(v, _)| *v == current_i64)
                .map_or_else(
                    || format!("{current_i64}"),
                    |(v, lbl)| format!("{lbl} ({v})"),
                );
            let enum_resp = egui::ComboBox::from_id_salt((salt_prefix, "enum", idx))
                .selected_text(selected_label)
                .width(104.0)
                .truncate()
                .show_ui(ui, |ui| {
                    for (val, lbl) in value_labels {
                        #[allow(clippy::cast_precision_loss)]
                        let val_f64 = *val as f64;
                        if ui
                            .selectable_label(current_i64 == *val, format!("{lbl} ({val})"))
                            .clicked()
                        {
                            cfg.base = val_f64;
                            cfg.mode = SimSignalMode::Fixed;
                            changed = true;
                        }
                    }
                })
                .response;
            #[cfg(test)]
            if let Some(p) = probe.as_deref_mut() {
                p.record(format!("{salt_prefix}_{idx}_enum"), enum_resp.rect);
            }
            #[cfg(not(test))]
            drop(enum_resp);
        }

        let mode_resp = egui::ComboBox::from_id_salt((salt_prefix, "mode", idx))
            .selected_text(cfg.mode.label())
            .width(68.0)
            .show_ui(ui, |ui| {
                for mode in SimSignalMode::ALL {
                    if ui
                        .selectable_value(&mut cfg.mode, mode, mode.label())
                        .changed()
                    {
                        changed = true;
                    }
                }
            })
            .response;
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.record(format!("{salt_prefix}_{idx}_mode"), mode_resp.rect);
        }
        #[cfg(not(test))]
        drop(mode_resp);

        let base_resp = ui
            .add(egui::DragValue::new(&mut cfg.base).speed(0.5).prefix("值:"))
            .on_hover_text("基准值 / 固定值");
        if base_resp.changed() {
            changed = true;
        }
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.record(format!("{salt_prefix}_{idx}_base"), base_resp.rect);
        }

        if cfg.mode != SimSignalMode::Fixed {
            let amp_resp = ui
                .add(
                    egui::DragValue::new(&mut cfg.amplitude)
                        .speed(0.25)
                        .prefix("幅:"),
                )
                .on_hover_text("波形幅值 / 阶跃增量");
            if amp_resp.changed() {
                changed = true;
            }
            #[cfg(test)]
            if let Some(p) = probe.as_deref_mut() {
                p.record(format!("{salt_prefix}_{idx}_amp"), amp_resp.rect);
            }

            let period_resp = ui
                .add(
                    egui::DragValue::new(&mut cfg.period_frames)
                        .range(1..=10_000)
                        .prefix("周期:")
                        .suffix("帧"),
                )
                .on_hover_text("波形周期（帧数）");
            if period_resp.changed() {
                changed = true;
            }
            #[cfg(test)]
            if let Some(p) = probe.as_deref_mut() {
                p.record(format!("{salt_prefix}_{idx}_period"), period_resp.rect);
            }
        }
    });
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::ThemeMode;
    use baudcraft_core::{DecodedEvent, ProtocolCodec};
    use baudcraft_protocols::{FireWaterCodec, JustFloatCodec, TemplateCodec};

    #[test]
    fn test_sim_field_config_evaluate_all_modes_and_guards() {
        // Fixed mode
        let fixed = SimFieldConfig {
            field_name: "node".to_string(),
            mode: SimSignalMode::Fixed,
            base: 42.5,
            amplitude: 10.0,
            period_frames: 40,
        };
        assert_eq!(fixed.evaluate(0), 42.5);
        assert_eq!(fixed.evaluate(99), 42.5);

        // Sine mode (period 4 -> sin(0)=0, sin(pi/2)=1, sin(pi)=0, sin(3pi/2)=-1)
        let sine = SimFieldConfig {
            field_name: "ch1".to_string(),
            mode: SimSignalMode::Sine,
            base: 20.0,
            amplitude: 5.0,
            period_frames: 4,
        };
        assert!((sine.evaluate(0) - 20.0).abs() < 1e-9);
        assert!((sine.evaluate(1) - 25.0).abs() < 1e-9);
        assert!((sine.evaluate(2) - 20.0).abs() < 1e-9);
        assert!((sine.evaluate(3) - 15.0).abs() < 1e-9);
        assert!((sine.evaluate(4) - 20.0).abs() < 1e-9);

        // Square mode (period 4 -> +amp on 0,1; -amp on 2,3)
        let square = SimFieldConfig {
            field_name: "ch2".to_string(),
            mode: SimSignalMode::Square,
            base: 10.0,
            amplitude: 3.0,
            period_frames: 4,
        };
        assert_eq!(square.evaluate(0), 13.0);
        assert_eq!(square.evaluate(1), 13.0);
        assert_eq!(square.evaluate(2), 7.0);
        assert_eq!(square.evaluate(3), 7.0);

        // Step mode (period 4 -> base on 0,1; base+amp on 2,3)
        let step = SimFieldConfig {
            field_name: "ch3".to_string(),
            mode: SimSignalMode::Step,
            base: 50.0,
            amplitude: 25.0,
            period_frames: 4,
        };
        assert_eq!(step.evaluate(0), 50.0);
        assert_eq!(step.evaluate(1), 50.0);
        assert_eq!(step.evaluate(2), 75.0);
        assert_eq!(step.evaluate(3), 75.0);

        // Zero-period & NaN/Inf guards must never panic or return NaN
        let zero_period = SimFieldConfig {
            field_name: "guard".to_string(),
            mode: SimSignalMode::Sine,
            base: 12.0,
            amplitude: 5.0,
            period_frames: 0,
        };
        assert!(zero_period.evaluate(7).is_finite());

        let nan_cfg = SimFieldConfig {
            field_name: "nan".to_string(),
            mode: SimSignalMode::Square,
            base: f64::NAN,
            amplitude: f64::INFINITY,
            period_frames: 0,
        };
        assert_eq!(nan_cfg.evaluate(0), 0.0);
    }

    #[test]
    fn test_parse_raw_byte_overrides_valid_and_malformed() {
        assert_eq!(parse_raw_byte_overrides(""), Ok(Vec::new()));
        assert_eq!(parse_raw_byte_overrides("   "), Ok(Vec::new()));
        assert_eq!(
            parse_raw_byte_overrides("2=01, 5=FF, 8=0x0A"),
            Ok(vec![(2, 0x01), (5, 0xFF), (8, 0x0A)])
        );

        assert!(parse_raw_byte_overrides("2").is_err());
        assert!(parse_raw_byte_overrides("abc=01").is_err());
        assert!(parse_raw_byte_overrides("2=ZZ").is_err());
        assert!(parse_raw_byte_overrides("2=100").is_err());
        assert!(parse_raw_byte_overrides("2=01,").is_err());
    }

    #[test]
    fn test_build_preview_covers_all_protocols_and_fault_modes() {
        let tpl = ProtocolTemplate::generic_binary_example();
        let mut state = SimulatorPanelState::from_template(&tpl);

        // 1. CustomTemplate normal round-trip through TemplateCodec
        let normal = state
            .build_preview(ProtocolKind::CustomTemplate, &tpl, 0, 5, 1000, None)
            .expect("normal template preview");
        assert!(!normal.wire_bytes.is_empty());
        assert_eq!(normal.wire_bytes, normal.clean_bytes);
        let mut codec = TemplateCodec::new(tpl.clone()).expect("template codec");
        let mut events = Vec::new();
        codec.decode(&normal.wire_bytes, 1_000_000, &mut events);
        let frame = events.iter().find_map(|e| match e {
            DecodedEvent::StructuredFrame(f) => Some(f.as_ref()),
            _ => None,
        });
        let frame = frame.expect("decoded structured frame");
        assert_eq!(frame.seq, Some(5));
        assert_eq!(frame.checksum_ok, Some(true));

        // 2. SkipSequence
        state.fault_selection = SimFaultSelection::SkipSequence;
        state.skip_seq_delta = 3;
        let skipped = state
            .build_preview(ProtocolKind::CustomTemplate, &tpl, 0, 5, 1000, None)
            .expect("skip seq preview");
        events.clear();
        codec.decode(&skipped.wire_bytes, 2_000_000, &mut events);
        let skipped_frame = events
            .iter()
            .find_map(|e| match e {
                DecodedEvent::StructuredFrame(f) => Some(f.as_ref()),
                _ => None,
            })
            .expect("decoded skipped frame");
        assert_eq!(skipped_frame.seq, Some(8));

        // 3. CorruptChecksum
        state.fault_selection = SimFaultSelection::CorruptChecksum;
        let corrupted = state
            .build_preview(ProtocolKind::CustomTemplate, &tpl, 0, 6, 1000, None)
            .expect("corrupt preview");
        assert_ne!(corrupted.wire_bytes, corrupted.clean_bytes);
        events.clear();
        codec.decode(&corrupted.wire_bytes, 3_000_000, &mut events);
        let bad_frame = events
            .iter()
            .find_map(|e| match e {
                DecodedEvent::StructuredFrame(f) => Some(f.as_ref()),
                _ => None,
            })
            .expect("bad crc frame");
        assert_eq!(bad_frame.checksum_ok, Some(false));

        // 4. PrependNoise
        state.fault_selection = SimFaultSelection::PrependNoise;
        let noisy = state
            .build_preview(ProtocolKind::CustomTemplate, &tpl, 0, 7, 1000, None)
            .expect("noisy preview");
        assert_eq!(
            noisy.wire_bytes.len(),
            noisy.clean_bytes.len() + state.noise_prefix.len()
        );

        // 5. TruncateTail
        state.fault_selection = SimFaultSelection::TruncateTail;
        state.truncate_tail_bytes = 3;
        let trunc = state
            .build_preview(ProtocolKind::CustomTemplate, &tpl, 0, 8, 1000, None)
            .expect("truncate preview");
        assert_eq!(trunc.wire_bytes.len(), trunc.clean_bytes.len() - 3);

        // 6. FireWater round-trip
        state.fault_selection = SimFaultSelection::None;
        state.firewater_prefix = "sim".to_string();
        let fw = state
            .build_preview(ProtocolKind::FireWater, &tpl, 1, 0, 0, None)
            .expect("firewater preview");
        let mut fw_codec = FireWaterCodec::default();
        events.clear();
        fw_codec.decode(&fw.wire_bytes, 4_000_000, &mut events);
        assert!(events.iter().any(|e| matches!(
            e,
            DecodedEvent::WaveformBatch { channels, .. } if channels.len() == 2
        )));

        // 7. JustFloat round-trip
        let jf = state
            .build_preview(ProtocolKind::JustFloat, &tpl, 1, 0, 0, None)
            .expect("justfloat preview");
        let mut jf_codec = JustFloatCodec::default();
        events.clear();
        jf_codec.decode(&jf.wire_bytes, 5_000_000, &mut events);
        assert!(events.iter().any(|e| matches!(
            e,
            DecodedEvent::WaveformBatch { channels, .. } if channels.len() == 2
        )));

        // 8. Raw mode valid & invalid Hex
        state.raw_hex_input = "AA 55 01".to_string();
        let raw_ok = state
            .build_preview(ProtocolKind::Raw, &tpl, 0, 0, 0, None)
            .expect("raw hex preview");
        assert_eq!(raw_ok.wire_bytes, vec![0xAA, 0x55, 0x01]);

        state.raw_hex_input = "AA ZZ".to_string();
        assert!(
            state
                .build_preview(ProtocolKind::Raw, &tpl, 0, 0, 0, None)
                .is_err()
        );
    }

    #[test]
    fn test_simulator_panel_headless_layout_zero_clipping_and_zero_overlap() {
        let tpl = ProtocolTemplate::generic_binary_example();
        let sizes = [
            ("compact_380x420", 380.0_f32, 420.0_f32),
            ("standard_560x600", 560.0_f32, 600.0_f32),
        ];
        let protocols = [
            ProtocolKind::CustomTemplate,
            ProtocolKind::FireWater,
            ProtocolKind::JustFloat,
            ProtocolKind::Raw,
        ];

        for mode in [ThemeMode::Light, ThemeMode::Dark] {
            for (size_label, w, h) in sizes {
                for proto in protocols {
                    for streaming in [false, true] {
                        let ctx = egui::Context::default();
                        theme::install_fonts_and_theme(&ctx, mode);
                        let palette = ThemePalette::for_mode(mode);
                        let mut state = SimulatorPanelState::from_template(&tpl);
                        state.split_frame_enabled = streaming;
                        state.fault_selection = if streaming {
                            SimFaultSelection::SkipSequence
                        } else {
                            SimFaultSelection::None
                        };
                        let view = SimulatorPanelView {
                            active: true,
                            streaming,
                            injected_frames: 42,
                            dropped_frames: usize::from(streaming) as u64,
                        };
                        let screen_rect =
                            egui::Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::new(w, h));
                        let mut probe = SimulatorLayoutProbe::default();
                        let mut out = ctx.run_ui(
                            egui::RawInput {
                                screen_rect: Some(screen_rect),
                                ..Default::default()
                            },
                            |ui| {
                                egui::CentralPanel::default()
                                    .frame(
                                        egui::Frame::central_panel(ui.style())
                                            .fill(palette.bg_panel)
                                            .inner_margin(egui::Margin::same(8)),
                                    )
                                    .show(ui, |ui| {
                                        let actions = render_simulator_panel_inner(
                                            ui,
                                            &mut state,
                                            view,
                                            proto,
                                            &tpl,
                                            &palette,
                                            Some(&mut probe),
                                        );
                                        assert!(actions.is_empty());
                                    });
                            },
                        );
                        out.textures_delta.clear();

                        assert!(
                            probe.controls.len() >= 10,
                            "{mode:?} {size_label} {proto:?}: expected recorded controls, got {}",
                            probe.controls.len()
                        );
                        for (name, rect) in &probe.controls {
                            assert!(
                                rect.left() >= screen_rect.left() - 0.5
                                    && rect.right() <= screen_rect.right() + 0.5,
                                "{mode:?} {size_label} {proto:?} streaming={streaming}: control '{name}' clipped horizontally! rect={rect:?}, screen={screen_rect:?}"
                            );
                        }
                        for i in 0..probe.controls.len() {
                            for j in (i + 1)..probe.controls.len() {
                                let (na, ra) = &probe.controls[i];
                                let (nb, rb) = &probe.controls[j];
                                assert!(
                                    !ra.intersects(*rb),
                                    "{mode:?} {size_label} {proto:?} streaming={streaming}: '{na}' ({ra:?}) overlaps '{nb}' ({rb:?})"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn test_template_fingerprint_zero_field_cache_and_attribute_sensitivity() {
        let mut zero_tpl = ProtocolTemplate::generic_binary_example();
        zero_tpl.fields.clear();
        let mut state = SimulatorPanelState::from_template(&zero_tpl);
        let fp_zero = template_fingerprint(&zero_tpl);
        assert_eq!(state.template_fingerprint, Some(fp_zero));
        assert!(state.field_configs.is_empty());

        // Subsequent sync on the same 0-field template must hit cache (fingerprint unchanged)
        state.sync_with_template(&zero_tpl);
        assert_eq!(state.template_fingerprint, Some(fp_zero));

        // Changing length_mode, field.unit, or field.when_byte_eq must alter the fingerprint
        let base = ProtocolTemplate::generic_binary_example();
        let fp_base = template_fingerprint(&base);

        let mut diff_len = base.clone();
        diff_len.length_mode = FrameLengthMode::Fixed { total_bytes: 16 };
        assert_ne!(template_fingerprint(&diff_len), fp_base);

        let mut diff_unit = base.clone();
        diff_unit.fields[0].unit = "mV".to_string();
        assert_ne!(template_fingerprint(&diff_unit), fp_base);

        let mut diff_cond = base.clone();
        diff_cond.fields[0].when_byte_eq = Some((2, 0x01));
        assert_ne!(template_fingerprint(&diff_cond), fp_base);
    }

    #[test]
    fn test_simulator_panel_headless_layout_corrupt_checksum_and_zero_field_long_name() {
        let mut zero_field_long_tpl = ProtocolTemplate::generic_binary_example();
        zero_field_long_tpl.name =
            "超长导入协议模板名称_CustomIndustrialTelemetryFrame_Protocol_V2_60Chars".to_string();
        assert!(zero_field_long_tpl.name.chars().count() >= 55);
        zero_field_long_tpl.fields.clear();

        let standard_tpl = ProtocolTemplate::generic_binary_example();
        let scenarios = [
            ("corrupt_checksum_standard", &standard_tpl),
            (
                "corrupt_checksum_zero_field_long_name",
                &zero_field_long_tpl,
            ),
        ];

        for mode in [ThemeMode::Light, ThemeMode::Dark] {
            for (scenario_label, tpl) in scenarios {
                for streaming in [false, true] {
                    let ctx = egui::Context::default();
                    theme::install_fonts_and_theme(&ctx, mode);
                    let palette = ThemePalette::for_mode(mode);
                    let mut state = SimulatorPanelState::from_template(tpl);
                    state.fault_selection = SimFaultSelection::CorruptChecksum;
                    state.split_frame_enabled = streaming;
                    let view = SimulatorPanelView {
                        active: true,
                        streaming,
                        injected_frames: 128,
                        dropped_frames: 2,
                    };
                    let screen_rect =
                        egui::Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::new(380.0, 420.0));
                    let mut probe = SimulatorLayoutProbe::default();
                    let mut out = ctx.run_ui(
                        egui::RawInput {
                            screen_rect: Some(screen_rect),
                            ..Default::default()
                        },
                        |ui| {
                            egui::CentralPanel::default()
                                .frame(
                                    egui::Frame::central_panel(ui.style())
                                        .fill(palette.bg_panel)
                                        .inner_margin(egui::Margin::same(8)),
                                )
                                .show(ui, |ui| {
                                    let actions = render_simulator_panel_inner(
                                        ui,
                                        &mut state,
                                        view,
                                        ProtocolKind::CustomTemplate,
                                        tpl,
                                        &palette,
                                        Some(&mut probe),
                                    );
                                    assert!(actions.is_empty());
                                });
                        },
                    );
                    out.textures_delta.clear();

                    assert!(
                        probe.controls.len() >= 10,
                        "{mode:?} {scenario_label}: expected recorded controls, got {}",
                        probe.controls.len()
                    );
                    for (name, rect) in &probe.controls {
                        assert!(
                            rect.left() >= screen_rect.left() - 0.5
                                && rect.right() <= screen_rect.right() + 0.5,
                            "{mode:?} {scenario_label} streaming={streaming}: control '{name}' clipped horizontally! rect={rect:?}, screen={screen_rect:?}"
                        );
                    }
                    for i in 0..probe.controls.len() {
                        for j in (i + 1)..probe.controls.len() {
                            let (na, ra) = &probe.controls[i];
                            let (nb, rb) = &probe.controls[j];
                            assert!(
                                !ra.intersects(*rb),
                                "{mode:?} {scenario_label} streaming={streaming}: '{na}' ({ra:?}) overlaps '{nb}' ({rb:?})"
                            );
                        }
                    }
                }
            }
        }
    }
}
