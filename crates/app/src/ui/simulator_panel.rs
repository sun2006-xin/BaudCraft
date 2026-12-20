//! Interactive protocol simulator panel (`模拟串口`): progressive-disclosure control workbench
//! featuring manual Text/CSV + HEX RX injection, live wire Hex & checksum preview, deterministic
//! seeded 8-waveform signal synthesis, single-frame & mid-stream fault injection (including sticky
//! packets, duplicate frames, CRC-valid data spikes, and simulated disconnect), event-driven
//! bidirectional TX→RX responder rules, and `.bcsim.json` scenario import/export.

use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use baudcraft_core::{
    FieldRole, FrameLengthMode, MAX_WAVEFORM_CHANNELS, ProtocolKind, ProtocolTemplate,
    format_hex_upper, validate_and_parse_hex,
};
use baudcraft_protocols::{
    EncodedFramePreview, FaultInjection, MAX_COALESCE_STICKY_COUNT, MIN_COALESCE_STICKY_COUNT,
    SignalWaveformKind, TemplateEncodeInput, encode_firewater_line, encode_justfloat_frame,
    encode_template_frame, evaluate_signal,
};
use baudcraft_transports::{
    MAX_SIM_REPLY_DELAY, SimDynamicReplyFn, SimMatchPattern, SimReplyPayload, SimResponderRule,
};
use egui::{Color32, CornerRadius, Pos2, RichText, Stroke, Vec2};
use serde::{Deserialize, Serialize};

use crate::theme::{self, ThemePalette};
use crate::ui::send_panel::LineEnding;

/// Minimum allowed periodic simulation interval in milliseconds.
pub const MIN_SIM_INTERVAL_MS: u64 = 20;
/// Maximum allowed periodic simulation interval in milliseconds.
pub const MAX_SIM_INTERVAL_MS: u64 = 5_000;
/// Default periodic simulation interval in milliseconds (`10 Hz`).
pub const DEFAULT_SIM_INTERVAL_MS: u64 = 100;
/// Default fixed deterministic PRNG seed for reproducible simulated noise.
pub const DEFAULT_SIM_PRNG_SEED: u64 = 42;
/// Maximum payload size accepted by manual RX injection (`64 KiB`).
pub const MAX_MANUAL_RX_BYTES: usize = 64 * 1024;
/// Maximum number of bidirectional TX→RX responder rules permitted in one scenario.
pub const MAX_SIM_RESPONDER_RULES: usize = 32;
/// Maximum per-rule responder delay in milliseconds (`10 s`).
pub const MAX_SIM_RESPONDER_DELAY_MS: u64 = 10_000;
/// Current `.bcsim.json` scenario schema version.
pub const SIM_SCENARIO_SCHEMA_VERSION: u32 = 1;
/// Maximum allowed `.bcsim.json` scenario file size (`2 MiB`).
pub const MAX_SIM_SCENARIO_BYTES: u64 = 2 * 1024 * 1024;

/// Waveform synthesis mode for a simulated numeric field or stream channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SimSignalMode {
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

impl SimSignalMode {
    pub const ALL: [Self; 8] = [
        Self::Fixed,
        Self::Sine,
        Self::Square,
        Self::Triangle,
        Self::Sawtooth,
        Self::Step,
        Self::Ramp,
        Self::Noise,
    ];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Fixed => "固定值",
            Self::Sine => "正弦波",
            Self::Square => "方波",
            Self::Triangle => "三角波",
            Self::Sawtooth => "锯齿波",
            Self::Step => "阶跃",
            Self::Ramp => "斜坡",
            Self::Noise => "随机噪声",
        }
    }

    #[must_use]
    pub const fn to_waveform_kind(self) -> SignalWaveformKind {
        match self {
            Self::Fixed => SignalWaveformKind::Fixed,
            Self::Sine => SignalWaveformKind::Sine,
            Self::Square => SignalWaveformKind::Square,
            Self::Triangle => SignalWaveformKind::Triangle,
            Self::Sawtooth => SignalWaveformKind::Sawtooth,
            Self::Step => SignalWaveformKind::Step,
            Self::Ramp => SignalWaveformKind::Ramp,
            Self::Noise => SignalWaveformKind::Noise,
        }
    }
}

/// Signal generator configuration for a single template field or generic numeric channel.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SimFieldConfig {
    pub field_name: String,
    pub mode: SimSignalMode,
    pub base: f64,
    pub amplitude: f64,
    pub period_frames: u32,
    #[serde(default)]
    pub phase_deg: f64,
}

impl SimFieldConfig {
    /// Evaluates the deterministic physical signal value at discrete frame `tick` with explicit
    /// PRNG `seed` and `channel_id`, delegating directly to [`evaluate_signal`].
    #[must_use]
    pub fn evaluate_with_context(&self, tick: u64, seed: u64, channel_id: u64) -> f64 {
        evaluate_signal(
            self.mode.to_waveform_kind(),
            self.base,
            self.amplitude,
            self.period_frames,
            self.phase_deg,
            seed,
            channel_id,
            tick,
        )
    }

    /// Convenience wrapper evaluating with the default deterministic seed (`42`) and channel `0`.
    #[cfg_attr(not(test), allow(dead_code))]
    #[must_use]
    pub fn evaluate(&self, tick: u64) -> f64 {
        self.evaluate_with_context(tick, DEFAULT_SIM_PRNG_SEED, 0)
    }
}

/// Manual RX injection encoding mode (`文本/CSV` or `HEX`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SimManualInputMode {
    #[default]
    Text,
    Hex,
}

impl SimManualInputMode {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Text => "文本/CSV",
            Self::Hex => "HEX",
        }
    }
}

/// Pure, IME-safe manual RX payload encoder supporting both `Text` (UTF-8 / CSV) and `Hex`
/// inputs with optional line endings and a strict [`MAX_MANUAL_RX_BYTES`] cap.
///
/// Never mutates `input` on error.
pub fn build_manual_rx_payload(
    input: &str,
    mode: SimManualInputMode,
    ending: LineEnding,
) -> Result<Vec<u8>, String> {
    let mut bytes = match mode {
        SimManualInputMode::Text => {
            if input.is_empty() {
                return Err("手动注入文本不能为空".to_string());
            }
            input.as_bytes().to_vec()
        }
        SimManualInputMode::Hex => {
            if input.trim().is_empty() {
                return Err("请输入十六进制字节".to_string());
            }
            validate_and_parse_hex(input).map_err(|err| format!("Hex 校验失败: {err}"))?
        }
    };

    bytes.extend_from_slice(ending.as_bytes());
    if bytes.is_empty() {
        return Err("手动注入字节为空".to_string());
    }
    if bytes.len() > MAX_MANUAL_RX_BYTES {
        return Err(format!(
            "手动注入负载长度 {} 字节超过上限 ({MAX_MANUAL_RX_BYTES} 字节)",
            bytes.len()
        ));
    }
    Ok(bytes)
}

/// Fault injection mode selectable in the simulator UI for preview and frame synthesis.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SimFaultSelection {
    #[default]
    None,
    SkipSequence,
    CorruptChecksum,
    PrependNoise,
    TruncateTail,
    CoalesceSticky,
    DuplicateFrame,
    DataSpike,
}

impl SimFaultSelection {
    pub const ALL: [Self; 8] = [
        Self::None,
        Self::SkipSequence,
        Self::CorruptChecksum,
        Self::PrependNoise,
        Self::TruncateTail,
        Self::CoalesceSticky,
        Self::DuplicateFrame,
        Self::DataSpike,
    ];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::None => "正常帧",
            Self::SkipSequence => "跳序号",
            Self::CorruptChecksum => "破坏校验",
            Self::PrependNoise => "前置噪声",
            Self::TruncateTail => "截断残帧",
            Self::CoalesceSticky => "粘包",
            Self::DuplicateFrame => "重复帧",
            Self::DataSpike => "合法CRC突跳",
        }
    }
}

/// One-shot fault queued mid-stream so the next periodic simulator tick injects an exact anomaly
/// without interrupting continuous streaming.
#[derive(Debug, Clone, PartialEq)]
pub enum SimOneShotFault {
    SkipSequence(u64),
    CorruptChecksum,
    PrependNoise,
    SplitHalf,
    CoalesceSticky(usize),
    DuplicateFrame,
    DataSpike {
        field_name: String,
        override_value: f64,
    },
}

/// Serializable TX match mode for a virtual-slave responder rule draft.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SimMatchModeDraft {
    #[default]
    TextContains,
    TextExact,
    HexPrefix,
}

impl SimMatchModeDraft {
    pub const ALL: [Self; 3] = [Self::TextContains, Self::TextExact, Self::HexPrefix];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::TextContains => "文本包含",
            Self::TextExact => "文本精确",
            Self::HexPrefix => "Hex前缀",
        }
    }
}

/// Serializable RX reply payload kind for a virtual-slave responder rule draft.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SimReplyKindDraft {
    #[default]
    StaticText,
    StaticHex,
    CurrentTemplateFrame,
}

impl SimReplyKindDraft {
    pub const ALL: [Self; 3] = [
        Self::StaticText,
        Self::StaticHex,
        Self::CurrentTemplateFrame,
    ];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::StaticText => "固定文本",
            Self::StaticHex => "固定Hex",
            Self::CurrentTemplateFrame => "当前模板帧",
        }
    }
}

/// Serializable UI draft for one event-driven TX→RX virtual-slave responder rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SimResponderRuleDraft {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub match_mode: SimMatchModeDraft,
    pub pattern: String,
    pub delay_ms: u64,
    pub reply_kind: SimReplyKindDraft,
    pub reply_payload: String,
}

/// Decodes common inline escape sequences (`\r`, `\n`, `\t`, `\\`) in static text responder
/// payloads while passing raw UTF-8 and actual CR/LF bytes through unchanged.
#[must_use]
pub fn unescape_responder_text(raw: &str) -> Vec<u8> {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('r') => out.push('\r'),
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out.into_bytes()
}

fn validate_single_responder_rule(
    idx: usize,
    rule: &SimResponderRuleDraft,
    check_disabled_hex: bool,
) -> Result<(), String> {
    let label = if rule.name.trim().is_empty() {
        format!("规则 #{}", idx + 1)
    } else {
        format!("规则「{}」", rule.name.trim())
    };
    if rule.delay_ms > MAX_SIM_RESPONDER_DELAY_MS {
        return Err(format!(
            "{label} 延迟 {} ms 超过上限 ({MAX_SIM_RESPONDER_DELAY_MS} ms)",
            rule.delay_ms
        ));
    }

    if rule.enabled {
        match rule.match_mode {
            SimMatchModeDraft::TextContains | SimMatchModeDraft::TextExact => {
                if rule.pattern.is_empty() {
                    return Err(format!("{label} 已启用但匹配内容为空"));
                }
            }
            SimMatchModeDraft::HexPrefix => {
                if rule.pattern.trim().is_empty() {
                    return Err(format!("{label} 已启用但 Hex 前缀为空"));
                }
                let prefix = validate_and_parse_hex(&rule.pattern)
                    .map_err(|err| format!("{label} 匹配 Hex 前缀无效: {err}"))?;
                if prefix.is_empty() {
                    return Err(format!("{label} 匹配 Hex 前缀解析为空"));
                }
            }
        }

        match rule.reply_kind {
            SimReplyKindDraft::StaticText => {
                if unescape_responder_text(&rule.reply_payload).is_empty() {
                    return Err(format!("{label} 已启用但固定文本回复内容为空"));
                }
            }
            SimReplyKindDraft::StaticHex => {
                if rule.reply_payload.trim().is_empty() {
                    return Err(format!("{label} 已启用但固定 Hex 回复内容为空"));
                }
                let bytes = validate_and_parse_hex(&rule.reply_payload)
                    .map_err(|err| format!("{label} 回复 Hex 无效: {err}"))?;
                if bytes.is_empty() {
                    return Err(format!("{label} 回复 Hex 解析为空"));
                }
            }
            SimReplyKindDraft::CurrentTemplateFrame => {}
        }
    } else if check_disabled_hex {
        if rule.match_mode == SimMatchModeDraft::HexPrefix && !rule.pattern.trim().is_empty() {
            validate_and_parse_hex(&rule.pattern)
                .map_err(|err| format!("{label} 匹配 Hex 前缀无效: {err}"))?;
        }
        if rule.reply_kind == SimReplyKindDraft::StaticHex && !rule.reply_payload.trim().is_empty()
        {
            validate_and_parse_hex(&rule.reply_payload)
                .map_err(|err| format!("{label} 回复 Hex 无效: {err}"))?;
        }
    }

    Ok(())
}

/// Validates a slice of [`SimResponderRuleDraft`] entries for scenario persistence or UI feedback.
pub fn validate_responder_rule_drafts(rules: &[SimResponderRuleDraft]) -> Result<(), String> {
    if rules.len() > MAX_SIM_RESPONDER_RULES {
        return Err(format!(
            "双向应答规则数量 {} 超过上限 ({MAX_SIM_RESPONDER_RULES})",
            rules.len()
        ));
    }
    for (idx, rule) in rules.iter().enumerate() {
        validate_single_responder_rule(idx, rule, true)?;
    }
    Ok(())
}

/// Validates and compiles UI [`SimResponderRuleDraft`] entries into transport-level
/// [`SimResponderRule`] instances without mutating any user input strings.
pub fn compile_responder_rules(
    rules: &[SimResponderRuleDraft],
    current_frame_builder: SimDynamicReplyFn,
) -> Result<Vec<SimResponderRule>, String> {
    if rules.len() > MAX_SIM_RESPONDER_RULES {
        return Err(format!(
            "双向应答规则数量 {} 超过上限 ({MAX_SIM_RESPONDER_RULES})",
            rules.len()
        ));
    }

    let mut compiled = Vec::with_capacity(rules.len());
    for (idx, rule) in rules.iter().enumerate() {
        validate_single_responder_rule(idx, rule, false)?;
        if !rule.enabled {
            continue;
        }

        let pattern = match rule.match_mode {
            SimMatchModeDraft::TextContains => SimMatchPattern::TextContains(rule.pattern.clone()),
            SimMatchModeDraft::TextExact => SimMatchPattern::TextExact(rule.pattern.clone()),
            SimMatchModeDraft::HexPrefix => {
                let bytes = validate_and_parse_hex(&rule.pattern)
                    .map_err(|err| format!("规则 #{} Hex 前缀无效: {err}", idx + 1))?;
                SimMatchPattern::HexPrefix(bytes)
            }
        };

        let reply = match rule.reply_kind {
            SimReplyKindDraft::StaticText => {
                SimReplyPayload::StaticBytes(unescape_responder_text(&rule.reply_payload))
            }
            SimReplyKindDraft::StaticHex => {
                let bytes = validate_and_parse_hex(&rule.reply_payload)
                    .map_err(|err| format!("规则 #{} 回复 Hex 无效: {err}", idx + 1))?;
                SimReplyPayload::StaticBytes(bytes)
            }
            SimReplyKindDraft::CurrentTemplateFrame => {
                SimReplyPayload::Dynamic(std::sync::Arc::clone(&current_frame_builder))
            }
        };

        let delay = Duration::from_millis(rule.delay_ms.min(MAX_SIM_RESPONDER_DELAY_MS))
            .min(MAX_SIM_REPLY_DELAY);

        compiled.push(SimResponderRule {
            id: rule.id.clone(),
            name: rule.name.clone(),
            enabled: true,
            pattern,
            delay,
            reply,
        });
    }

    Ok(compiled)
}

const fn default_prng_seed() -> u64 {
    DEFAULT_SIM_PRNG_SEED
}

const fn default_sim_interval_ms() -> u64 {
    DEFAULT_SIM_INTERVAL_MS
}

const fn default_manual_line_ending() -> LineEnding {
    LineEnding::Lf
}

const fn default_stream_channel_count() -> usize {
    2
}

const fn default_skip_seq_delta() -> u64 {
    2
}

const fn default_truncate_tail_bytes() -> usize {
    3
}

const fn default_coalesce_count() -> usize {
    3
}

const fn default_spike_value() -> f64 {
    99.0
}

const fn default_split_at_byte() -> usize {
    4
}

/// Complete portable `.bcsim.json` simulation scenario capturing protocol, template, deterministic
/// seed, waveforms, fault settings, manual RX preset, and virtual-slave responder rules.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SimulatorScenario {
    pub schema_version: u32,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub protocol_kind: ProtocolKind,
    #[serde(default)]
    pub template: Option<ProtocolTemplate>,
    #[serde(default = "default_prng_seed")]
    pub prng_seed: u64,
    #[serde(default = "default_sim_interval_ms")]
    pub interval_ms: u64,
    #[serde(default)]
    pub max_stream_frames: u64,
    #[serde(default)]
    pub tx_loopback: bool,
    #[serde(default)]
    pub manual_mode: SimManualInputMode,
    #[serde(default)]
    pub manual_input: String,
    #[serde(default = "default_manual_line_ending")]
    pub manual_line_ending: LineEnding,
    #[serde(default)]
    pub field_configs: Vec<SimFieldConfig>,
    #[serde(default = "default_stream_channel_count")]
    pub stream_channel_count: usize,
    #[serde(default)]
    pub generic_channels: Vec<SimFieldConfig>,
    #[serde(default)]
    pub firewater_prefix: String,
    #[serde(default)]
    pub raw_overrides_input: String,
    #[serde(default)]
    pub fault_selection: SimFaultSelection,
    #[serde(default = "default_skip_seq_delta")]
    pub skip_seq_delta: u64,
    #[serde(default = "default_truncate_tail_bytes")]
    pub truncate_tail_bytes: usize,
    #[serde(default = "default_coalesce_count")]
    pub coalesce_count: usize,
    #[serde(default)]
    pub spike_field_name: String,
    #[serde(default = "default_spike_value")]
    pub spike_value: f64,
    #[serde(default)]
    pub split_frame_enabled: bool,
    #[serde(default = "default_split_at_byte")]
    pub split_at_byte: usize,
    #[serde(default)]
    pub responder_rules: Vec<SimResponderRuleDraft>,
}

impl SimulatorScenario {
    /// Validates every structural, numeric, template, Hex, and responder invariant of this
    /// scenario before activation or serialization.
    pub fn validate(&self) -> Result<(), String> {
        if self.schema_version != SIM_SCENARIO_SCHEMA_VERSION {
            return Err(format!(
                "不支持的仿真场景版本 {}（当前支持版本 {SIM_SCENARIO_SCHEMA_VERSION}）",
                self.schema_version
            ));
        }
        if self.name.trim().is_empty() {
            return Err("仿真场景名称不能为空".to_string());
        }
        if !(MIN_SIM_INTERVAL_MS..=MAX_SIM_INTERVAL_MS).contains(&self.interval_ms) {
            return Err(format!(
                "仿真间隔 {} ms 超出允许范围 ({MIN_SIM_INTERVAL_MS}..={MAX_SIM_INTERVAL_MS} ms)",
                self.interval_ms
            ));
        }
        if !(1..=MAX_WAVEFORM_CHANNELS).contains(&self.stream_channel_count) {
            return Err(format!(
                "波形通道数 {} 超出允许范围 (1..={MAX_WAVEFORM_CHANNELS})",
                self.stream_channel_count
            ));
        }
        if let Some(ref tpl) = self.template {
            tpl.validate()
                .map_err(|err| format!("场景模板无效: {err}"))?;
        } else if self.protocol_kind == ProtocolKind::CustomTemplate {
            return Err("CustomTemplate 协议仿真场景必须提供有效的协议模板".to_string());
        }

        for (label, list) in [
            ("模板字段", &self.field_configs),
            ("通用通道", &self.generic_channels),
        ] {
            for cfg in list {
                if cfg.field_name.trim().is_empty() {
                    return Err(format!("{label}配置存在空字段名"));
                }
                if !cfg.base.is_finite() || !cfg.amplitude.is_finite() || !cfg.phase_deg.is_finite()
                {
                    return Err(format!(
                        "{label}「{}」存在非有限浮点参数 (NaN/Inf)",
                        cfg.field_name
                    ));
                }
                if cfg.period_frames == 0 {
                    return Err(format!("{label}「{}」周期帧数不能为 0", cfg.field_name));
                }
            }
        }

        parse_raw_byte_overrides(&self.raw_overrides_input)?;

        if !self.manual_input.trim().is_empty() {
            build_manual_rx_payload(
                &self.manual_input,
                self.manual_mode,
                self.manual_line_ending,
            )
            .map_err(|err| format!("场景手动注入内容无效: {err}"))?;
        }

        if self.skip_seq_delta == 0 {
            return Err("跳序号步长至少为 1".to_string());
        }
        if self.truncate_tail_bytes == 0 {
            return Err("截断尾字节数至少为 1".to_string());
        }
        if !(MIN_COALESCE_STICKY_COUNT..=MAX_COALESCE_STICKY_COUNT).contains(&self.coalesce_count) {
            return Err(format!(
                "粘包合并帧数 {} 超出允许范围 ({MIN_COALESCE_STICKY_COUNT}..={MAX_COALESCE_STICKY_COUNT})",
                self.coalesce_count
            ));
        }
        if !self.spike_value.is_finite() {
            return Err("合法校验突跳目标值必须为有限数值".to_string());
        }
        if self.split_at_byte == 0 {
            return Err("拆包位置至少为 1 字节".to_string());
        }

        validate_responder_rule_drafts(&self.responder_rules)?;
        Ok(())
    }

    /// Serializes a validated scenario into pretty-printed `.bcsim.json` text.
    pub fn to_json_pretty(&self) -> Result<String, String> {
        self.validate()?;
        serde_json::to_string_pretty(self).map_err(|err| format!("序列化仿真场景 JSON 失败: {err}"))
    }

    /// Parses and validates a `.bcsim.json` string with a strict [`MAX_SIM_SCENARIO_BYTES`] guard.
    pub fn from_json_str(raw: &str) -> Result<Self, String> {
        if (raw.len() as u64) > MAX_SIM_SCENARIO_BYTES {
            return Err(format!(
                "仿真场景 JSON 大小 ({} 字节) 超出最大限制 ({MAX_SIM_SCENARIO_BYTES} 字节)",
                raw.len()
            ));
        }
        let scenario: Self =
            serde_json::from_str(raw).map_err(|err| format!("解析仿真场景 JSON 失败: {err}"))?;
        scenario.validate()?;
        Ok(scenario)
    }
}

/// Read-only live simulator status passed from `BaudCraftApp` into [`render_simulator_panel`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SimulatorPanelView {
    pub active: bool,
    pub streaming: bool,
    pub injected_frames: u64,
    pub dropped_frames: u64,
    pub responder_hits: u64,
    pub responder_dropped: u64,
}

/// Controller actions emitted by [`render_simulator_panel`].
#[derive(Debug, Clone, PartialEq)]
pub enum SimulatorAction {
    StartSimulator,
    StopSimulator,
    InjectCurrentFrame,
    StartStream,
    StopStream,
    SyncLiveStreamConfig,
    SetNextSequence(u64),
    TriggerOneShotFault(SimOneShotFault),
    TriggerDisconnect,
    SetTxLoopback(bool),
    InjectManualRx {
        bytes: Vec<u8>,
        split: bool,
        mode: SimManualInputMode,
    },
    SyncResponderRules,
    ImportScenario(PathBuf),
    ExportScenario(PathBuf),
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

/// Atomically claims the current sequence number and advances `shared_seq` by `step` under
/// `modulus`, guaranteeing race-free monotonic sequences across concurrent stream & responder
/// worker threads.
#[must_use]
pub fn fetch_advance_sequence(shared_seq: &AtomicU64, step: u64, modulus: Option<u64>) -> u64 {
    let mut prev = shared_seq.load(Ordering::Acquire);
    loop {
        let next = advance_sequence(prev, step, modulus);
        match shared_seq.compare_exchange_weak(prev, next, Ordering::AcqRel, Ordering::Acquire) {
            Ok(old) => return old,
            Err(actual) => prev = actual,
        }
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
/// `SimHandle::start_chunk_stream` and responder threads via a short-lived lock per tick.
#[derive(Debug, Clone)]
pub struct SimStreamConfig {
    pub protocol_kind: ProtocolKind,
    pub template: ProtocolTemplate,
    pub prng_seed: u64,
    pub max_stream_frames: u64,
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
    pub raw_manual_bytes: Vec<u8>,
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
            Some(SimOneShotFault::CoalesceSticky(count)) => (
                FaultInjection::CoalesceSticky {
                    count: count.clamp(MIN_COALESCE_STICKY_COUNT, MAX_COALESCE_STICKY_COUNT),
                },
                false,
            ),
            Some(SimOneShotFault::DuplicateFrame) => (FaultInjection::DuplicateFrame, false),
            Some(SimOneShotFault::DataSpike {
                field_name,
                override_value,
            }) => (
                FaultInjection::DataSpike {
                    field_name,
                    override_value,
                },
                false,
            ),
            None => (self.default_fault.clone(), false),
        };

        let seq_step = match fault {
            FaultInjection::SkipSequence(delta) => delta.saturating_add(1),
            FaultInjection::CoalesceSticky { count } => {
                count.clamp(MIN_COALESCE_STICKY_COUNT, MAX_COALESCE_STICKY_COUNT) as u64
            }
            _ => 1,
        };

        let seq = if self.auto_increment_seq && self.protocol_kind == ProtocolKind::CustomTemplate {
            fetch_advance_sequence(shared_seq, seq_step, self.template.seq_modulus)
        } else {
            shared_seq.load(Ordering::Acquire)
        };
        let ts_ms = if self.auto_timestamp_ms {
            elapsed_ms
        } else {
            self.manual_timestamp_ms
        };

        let preview = match build_preview_from_parts(
            self.protocol_kind,
            &self.template,
            self.prng_seed,
            &self.field_configs,
            &self.raw_byte_overrides,
            &self.firewater_prefix,
            self.stream_channel_count,
            &self.generic_channels,
            &self.raw_manual_bytes,
            tick,
            seq,
            ts_ms,
            &fault,
        ) {
            Ok(p) => p,
            Err(_) => return Vec::new(),
        };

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

    /// Synthesizes a single clean live frame for [`SimReplyKindDraft::CurrentTemplateFrame`]
    /// virtual-slave responder rules, advancing `shared_seq` atomically without racing the
    /// periodic stream worker.
    #[must_use]
    pub fn generate_dynamic_reply_frame(
        &self,
        tick: u64,
        shared_seq: &AtomicU64,
        elapsed_ms: u64,
    ) -> Vec<u8> {
        let target_protocol = if self.protocol_kind == ProtocolKind::Raw {
            ProtocolKind::CustomTemplate
        } else {
            self.protocol_kind
        };
        let seq = if self.auto_increment_seq && target_protocol == ProtocolKind::CustomTemplate {
            fetch_advance_sequence(shared_seq, 1, self.template.seq_modulus)
        } else {
            shared_seq.load(Ordering::Acquire)
        };
        let ts_ms = if self.auto_timestamp_ms {
            elapsed_ms
        } else {
            self.manual_timestamp_ms
        };

        build_preview_from_parts(
            target_protocol,
            &self.template,
            self.prng_seed,
            &self.field_configs,
            &self.raw_byte_overrides,
            &self.firewater_prefix,
            self.stream_channel_count,
            &self.generic_channels,
            &self.raw_manual_bytes,
            tick,
            seq,
            ts_ms,
            &FaultInjection::None,
        )
        .map(|p| p.wire_bytes)
        .unwrap_or_default()
    }
}

/// Persistent UI state for the interactive protocol simulator panel.
#[derive(Debug, Clone)]
pub struct SimulatorPanelState {
    pub template_fingerprint: Option<u64>,
    pub scenario_name: String,
    pub scenario_description: String,
    pub prng_seed: u64,
    pub max_stream_frames: u64,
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
    pub coalesce_count: usize,
    pub spike_field_name: String,
    pub spike_value: f64,
    pub noise_prefix: Vec<u8>,
    pub split_frame_enabled: bool,
    pub split_at_byte: usize,
    pub interval_ms: u64,
    pub tx_loopback: bool,
    pub manual_mode: SimManualInputMode,
    pub manual_input: String,
    pub manual_line_ending: LineEnding,
    pub manual_input_error: Option<String>,
    pub responder_rules: Vec<SimResponderRuleDraft>,
    pub responder_error: Option<String>,
    pub next_responder_rule_seq: u64,
    pub fault_section_default_open: bool,
    pub signal_section_default_open: bool,
    pub responder_section_default_open: bool,
    pub last_error: Option<String>,
    pub manual_tick: u64,
    pub manual_injected_frames: u64,
}

impl Default for SimulatorPanelState {
    fn default() -> Self {
        Self::from_template(&ProtocolTemplate::generic_binary_example())
    }
}

fn default_generic_channels() -> Vec<SimFieldConfig> {
    let mut channels = Vec::with_capacity(MAX_WAVEFORM_CHANNELS);
    for idx in 0..MAX_WAVEFORM_CHANNELS {
        let (base, amp, period) = match idx {
            0 => (25.0, 5.0, 40),
            1 => (60.0, 10.0, 60),
            _ => (10.0 * (idx + 1) as f64, 4.0, 50),
        };
        channels.push(SimFieldConfig {
            field_name: format!("CH{}", idx + 1),
            mode: SimSignalMode::Sine,
            base,
            amplitude: amp,
            period_frames: period,
            phase_deg: 0.0,
        });
    }
    channels
}

fn default_spike_field_for_template(template: &ProtocolTemplate) -> String {
    if let Some(plot) = template
        .fields
        .iter()
        .find(|f| f.role == FieldRole::PlotChannel)
    {
        return plot.name.clone();
    }
    template
        .fields
        .iter()
        .find(|f| !matches!(f.role, FieldRole::Sequence | FieldRole::DeviceTimestampMs))
        .map(|f| f.name.clone())
        .unwrap_or_default()
}

impl SimulatorPanelState {
    #[must_use]
    pub fn from_template(template: &ProtocolTemplate) -> Self {
        let mut state = Self {
            template_fingerprint: None,
            scenario_name: "默认仿真场景".to_string(),
            scenario_description: String::new(),
            prng_seed: DEFAULT_SIM_PRNG_SEED,
            max_stream_frames: 0,
            auto_increment_seq: true,
            next_sequence: 0,
            auto_timestamp_ms: true,
            manual_timestamp_ms: 0,
            sim_start_instant: Instant::now(),
            field_configs: Vec::new(),
            raw_overrides_input: String::new(),
            firewater_prefix: String::new(),
            stream_channel_count: 2,
            generic_channels: default_generic_channels(),
            fault_selection: SimFaultSelection::None,
            skip_seq_delta: 2,
            truncate_tail_bytes: 3,
            coalesce_count: 3,
            spike_field_name: String::new(),
            spike_value: 99.0,
            noise_prefix: vec![0xFF, 0x00, 0x13, 0x37],
            split_frame_enabled: false,
            split_at_byte: 4,
            interval_ms: DEFAULT_SIM_INTERVAL_MS,
            tx_loopback: false,
            manual_mode: SimManualInputMode::Text,
            manual_input: String::new(),
            manual_line_ending: LineEnding::Lf,
            manual_input_error: None,
            responder_rules: Vec::new(),
            responder_error: None,
            next_responder_rule_seq: 1,
            fault_section_default_open: false,
            signal_section_default_open: false,
            responder_section_default_open: false,
            last_error: None,
            manual_tick: 0,
            manual_injected_frames: 0,
        };
        state.sync_with_template(template);
        state
    }

    /// Synchronizes `field_configs` and default `spike_field_name` whenever `template` changes,
    /// preserving user edits for fields whose names remain unchanged.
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
                        phase_deg: 0.0,
                    }
                }
                FieldRole::NodeId => SimFieldConfig {
                    field_name: field.name.clone(),
                    mode: SimSignalMode::Fixed,
                    base: 1.0,
                    amplitude: 0.0,
                    period_frames: 40,
                    phase_deg: 0.0,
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
                        phase_deg: 0.0,
                    }
                }
                FieldRole::Sequence | FieldRole::DeviceTimestampMs => continue,
            };
            self.field_configs.push(config);
        }

        let spike_valid = !self.spike_field_name.is_empty()
            && self
                .field_configs
                .iter()
                .any(|c| c.field_name == self.spike_field_name);
        if !spike_valid {
            self.spike_field_name = default_spike_field_for_template(template);
        }

        self.template_fingerprint = Some(fp);
    }

    /// Exports the current simulator state and active protocol/template into a portable
    /// [`SimulatorScenario`].
    #[must_use]
    pub fn to_scenario(
        &self,
        protocol_kind: ProtocolKind,
        active_template: &ProtocolTemplate,
    ) -> SimulatorScenario {
        let name = if self.scenario_name.trim().is_empty() {
            format!("{} 仿真场景", active_template.name)
        } else {
            self.scenario_name.clone()
        };
        let ch_count = self.stream_channel_count.clamp(1, MAX_WAVEFORM_CHANNELS);
        let generic_channels = self
            .generic_channels
            .iter()
            .take(ch_count)
            .cloned()
            .collect();

        SimulatorScenario {
            schema_version: SIM_SCENARIO_SCHEMA_VERSION,
            name,
            description: self.scenario_description.clone(),
            protocol_kind,
            template: if protocol_kind == ProtocolKind::CustomTemplate {
                Some(active_template.clone())
            } else {
                None
            },
            prng_seed: self.prng_seed,
            interval_ms: self
                .interval_ms
                .clamp(MIN_SIM_INTERVAL_MS, MAX_SIM_INTERVAL_MS),
            max_stream_frames: self.max_stream_frames,
            tx_loopback: self.tx_loopback,
            manual_mode: self.manual_mode,
            manual_input: self.manual_input.clone(),
            manual_line_ending: self.manual_line_ending,
            field_configs: self.field_configs.clone(),
            stream_channel_count: ch_count,
            generic_channels,
            firewater_prefix: self.firewater_prefix.clone(),
            raw_overrides_input: self.raw_overrides_input.clone(),
            fault_selection: self.fault_selection,
            skip_seq_delta: self.skip_seq_delta.max(1),
            truncate_tail_bytes: self.truncate_tail_bytes.max(1),
            coalesce_count: self
                .coalesce_count
                .clamp(MIN_COALESCE_STICKY_COUNT, MAX_COALESCE_STICKY_COUNT),
            spike_field_name: self.spike_field_name.clone(),
            spike_value: if self.spike_value.is_finite() {
                self.spike_value
            } else {
                99.0
            },
            split_frame_enabled: self.split_frame_enabled,
            split_at_byte: self.split_at_byte.max(1),
            responder_rules: self.responder_rules.clone(),
        }
    }

    /// Applies a validated [`SimulatorScenario`] into this panel state.
    pub fn apply_scenario(
        &mut self,
        scenario: &SimulatorScenario,
        active_template: &ProtocolTemplate,
    ) {
        self.scenario_name = scenario.name.clone();
        self.scenario_description = scenario.description.clone();
        self.prng_seed = scenario.prng_seed;
        self.interval_ms = scenario
            .interval_ms
            .clamp(MIN_SIM_INTERVAL_MS, MAX_SIM_INTERVAL_MS);
        self.max_stream_frames = scenario.max_stream_frames;
        self.tx_loopback = scenario.tx_loopback;
        self.manual_mode = scenario.manual_mode;
        self.manual_input = scenario.manual_input.clone();
        self.manual_line_ending = scenario.manual_line_ending;
        self.manual_input_error = None;
        self.field_configs = scenario.field_configs.clone();
        self.stream_channel_count = scenario
            .stream_channel_count
            .clamp(1, MAX_WAVEFORM_CHANNELS);

        let mut padded_channels = default_generic_channels();
        for (idx, cfg) in scenario
            .generic_channels
            .iter()
            .take(MAX_WAVEFORM_CHANNELS)
            .enumerate()
        {
            padded_channels[idx] = cfg.clone();
        }
        self.generic_channels = padded_channels;

        self.firewater_prefix = scenario.firewater_prefix.clone();
        self.raw_overrides_input = scenario.raw_overrides_input.clone();
        self.fault_selection = scenario.fault_selection;
        self.skip_seq_delta = scenario.skip_seq_delta.max(1);
        self.truncate_tail_bytes = scenario.truncate_tail_bytes.max(1);
        self.coalesce_count = scenario
            .coalesce_count
            .clamp(MIN_COALESCE_STICKY_COUNT, MAX_COALESCE_STICKY_COUNT);
        self.spike_field_name = scenario.spike_field_name.clone();
        self.spike_value = if scenario.spike_value.is_finite() {
            scenario.spike_value
        } else {
            99.0
        };
        self.split_frame_enabled = scenario.split_frame_enabled;
        self.split_at_byte = scenario.split_at_byte.max(1);
        self.responder_rules = scenario.responder_rules.clone();
        self.responder_error = None;
        self.next_responder_rule_seq = (self.responder_rules.len() as u64).saturating_add(1);
        self.last_error = None;
        self.manual_tick = 0;

        // Force re-sync so template-specific fields and spike defaults reconcile cleanly while
        // keeping matching `field_configs` supplied by the scenario.
        self.template_fingerprint = None;
        self.sync_with_template(active_template);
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
            SimFaultSelection::CoalesceSticky => FaultInjection::CoalesceSticky {
                count: self
                    .coalesce_count
                    .clamp(MIN_COALESCE_STICKY_COUNT, MAX_COALESCE_STICKY_COUNT),
            },
            SimFaultSelection::DuplicateFrame => FaultInjection::DuplicateFrame,
            SimFaultSelection::DataSpike => FaultInjection::DataSpike {
                field_name: self.spike_field_name.clone(),
                override_value: self.spike_value,
            },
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
        let raw_manual_bytes = if protocol_kind == ProtocolKind::Raw {
            if self.manual_input.trim().is_empty() {
                Vec::new()
            } else {
                build_manual_rx_payload(
                    &self.manual_input,
                    self.manual_mode,
                    self.manual_line_ending,
                )?
            }
        } else {
            Vec::new()
        };
        let fault = fault_override.unwrap_or_else(|| self.active_fault_injection());

        build_preview_from_parts(
            protocol_kind,
            template,
            self.prng_seed,
            &self.field_configs,
            &overrides,
            &self.firewater_prefix,
            self.stream_channel_count,
            &self.generic_channels,
            &raw_manual_bytes,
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
        let raw_manual_bytes = if protocol_kind == ProtocolKind::Raw {
            if self.manual_input.trim().is_empty() {
                return Err(
                    "Raw 透传模式下启动连续仿真前，请先在下方输入手动注入文本/Hex 或切换为协议模板"
                        .to_string(),
                );
            }
            build_manual_rx_payload(
                &self.manual_input,
                self.manual_mode,
                self.manual_line_ending,
            )?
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
            prng_seed: self.prng_seed,
            max_stream_frames: self.max_stream_frames,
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
            raw_manual_bytes,
        })
    }

    /// Creates a lenient snapshot for dynamic `CurrentTemplateFrame` responder rules even when
    /// `protocol_kind == Raw` or `raw_overrides_input` is mid-edit.
    #[must_use]
    pub fn create_responder_snapshot(
        &self,
        protocol_kind: ProtocolKind,
        template: &ProtocolTemplate,
    ) -> SimStreamConfig {
        let raw_byte_overrides =
            parse_raw_byte_overrides(&self.raw_overrides_input).unwrap_or_default();
        let raw_manual_bytes = build_manual_rx_payload(
            &self.manual_input,
            self.manual_mode,
            self.manual_line_ending,
        )
        .unwrap_or_default();

        SimStreamConfig {
            protocol_kind,
            template: template.clone(),
            prng_seed: self.prng_seed,
            max_stream_frames: self.max_stream_frames,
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
            split_frame_enabled: false,
            split_at_byte: self.split_at_byte.max(1),
            default_fault: FaultInjection::None,
            noise_prefix: self.noise_prefix.clone(),
            raw_manual_bytes,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn build_preview_from_parts(
    protocol_kind: ProtocolKind,
    template: &ProtocolTemplate,
    prng_seed: u64,
    field_configs: &[SimFieldConfig],
    raw_byte_overrides: &[(usize, u8)],
    firewater_prefix: &str,
    stream_channel_count: usize,
    generic_channels: &[SimFieldConfig],
    raw_manual_bytes: &[u8],
    tick: u64,
    sequence: u64,
    timestamp_ms: u64,
    fault: &FaultInjection,
) -> Result<EncodedFramePreview, String> {
    match protocol_kind {
        ProtocolKind::CustomTemplate => {
            let field_values: Vec<(String, f64)> = field_configs
                .iter()
                .enumerate()
                .map(|(idx, cfg)| {
                    (
                        cfg.field_name.clone(),
                        cfg.evaluate_with_context(tick, prng_seed, idx as u64),
                    )
                })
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
                .enumerate()
                .map(|(idx, c)| c.evaluate_with_context(tick, prng_seed, idx as u64))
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
                .enumerate()
                .map(|(idx, c)| c.evaluate_with_context(tick, prng_seed, idx as u64))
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
            if raw_manual_bytes.is_empty() {
                return Ok(EncodedFramePreview {
                    wire_bytes: Vec::new(),
                    clean_bytes: Vec::new(),
                    checksum_detail: "Raw 透传（请在上方输入手动注入内容或切换协议）".to_string(),
                    warnings: Vec::new(),
                });
            }
            Ok(apply_non_template_fault(
                raw_manual_bytes.to_vec(),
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
            let effective_count =
                (*count).clamp(MIN_COALESCE_STICKY_COUNT, MAX_COALESCE_STICKY_COUNT);
            if *count != effective_count {
                warnings.push(format!(
                    "粘包合并帧数 {count} 超出支持范围 ({MIN_COALESCE_STICKY_COUNT}..={MAX_COALESCE_STICKY_COUNT})，已钳位至 {effective_count}"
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
    let mut responder_changed = false;
    let control_radius = CornerRadius::same(theme::CORNER_RADIUS);

    egui::ScrollArea::vertical()
        .id_salt("baudcraft_simulator_panel_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
            ui.spacing_mut().button_padding = Vec2::new(8.0, 4.0);

            // -----------------------------------------------------------------
            // Card 1: Top Compact Control Card
            // -----------------------------------------------------------------
            section_card_frame(palette).show(ui, |ui| {
                ui.set_width(ui.available_width());

                // Row 1: Status badge + counters
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                    let streaming_badge = format!("● 连续仿真中 · {} 帧", view.injected_frames);
                    let (status_text, fg, bg, border, hover) = if view.active && view.streaming {
                        (
                            streaming_badge.as_str(),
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
                            "虚拟串口已启动，可手动注入、单帧发送或启动连续仿真",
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
                    let pill =
                        render_badge_pill(ui, status_text, fg, bg, border, control_radius, hover);
                    #[cfg(test)]
                    if let Some(p) = probe.as_deref_mut() {
                        p.record("status_pill", pill.rect);
                    }
                    #[cfg(not(test))]
                    drop(pill);

                    if !view.streaming {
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
                    }

                    if view.responder_hits > 0 {
                        let hit_text = format!("应答命中: {}", view.responder_hits);
                        let hit_resp = render_badge_pill(
                            ui,
                            &hit_text,
                            palette.rx_green,
                            palette.success_surface_bg(),
                            palette.rx_green,
                            control_radius,
                            "双向应答规则成功响应上位机 TX 的累计次数",
                        );
                        #[cfg(test)]
                        if let Some(p) = probe.as_deref_mut() {
                            p.record("responder_hits_pill", hit_resp.rect);
                        }
                        #[cfg(not(test))]
                        drop(hit_resp);
                    }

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

                // Row 2: Lifecycle + Scenario Save/Load buttons
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(5.0, 4.0);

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
                        .on_hover_text("按下方周期与帧数上限自动连续生成协议帧流");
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

                    let import_btn = egui::Button::new(
                        RichText::new("导入场景").small().color(palette.text_primary),
                    )
                    .fill(palette.bg_panel)
                    .stroke(Stroke::new(1.0, palette.border))
                    .corner_radius(control_radius);
                    let import_resp = ui
                        .add(import_btn)
                        .on_hover_text("导入 .bcsim.json 仿真场景（含协议、波形、故障与应答规则）");
                    #[cfg(test)]
                    if let Some(p) = probe.as_deref_mut() {
                        p.record("import_scenario", import_resp.rect);
                    }
                    if import_resp.clicked()
                        && let Some(path) = rfd::FileDialog::new()
                            .set_title("导入仿真场景 (.bcsim.json)")
                            .add_filter("BaudCraft 仿真场景", &["bcsim.json", "json"])
                            .pick_file()
                    {
                        actions.push(SimulatorAction::ImportScenario(path));
                    }

                    let export_btn = egui::Button::new(
                        RichText::new("导出场景").small().color(palette.text_primary),
                    )
                    .fill(palette.bg_panel)
                    .stroke(Stroke::new(1.0, palette.border))
                    .corner_radius(control_radius);
                    let export_resp = ui
                        .add(export_btn)
                        .on_hover_text("将当前模拟串口配置、信号、故障与应答规则导出为 .bcsim.json");
                    #[cfg(test)]
                    if let Some(p) = probe.as_deref_mut() {
                        p.record("export_scenario", export_resp.rect);
                    }
                    if export_resp.clicked()
                        && let Some(path) = rfd::FileDialog::new()
                            .set_title("导出仿真场景 (.bcsim.json)")
                            .set_file_name("scenario.bcsim.json")
                            .add_filter("BaudCraft 仿真场景", &["bcsim.json", "json"])
                            .save_file()
                    {
                        actions.push(SimulatorAction::ExportScenario(path));
                    }
                });

                ui.add_space(4.0);

                // Row 3: Interval, Max Frames, Deterministic Seed, TX→RX Loopback
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);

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

                    nowrap_label(
                        ui,
                        RichText::new("帧数上限").small().color(palette.text_muted),
                    );
                    let limit_resp = ui
                        .add_enabled(
                            !view.streaming,
                            egui::DragValue::new(&mut state.max_stream_frames)
                                .range(0..=1_000_000)
                                .speed(1.0)
                                .suffix(" 帧"),
                        )
                        .on_hover_text("连续仿真帧数上限（0 = 无限连续，>0 = 达到指定帧数后自动停止）");
                    #[cfg(test)]
                    if let Some(p) = probe.as_deref_mut() {
                        p.record("max_stream_frames", limit_resp.rect);
                    }
                    #[cfg(not(test))]
                    drop(limit_resp);

                    nowrap_label(ui, RichText::new("种子").small().color(palette.text_muted));
                    let seed_resp = ui
                        .add(egui::DragValue::new(&mut state.prng_seed).speed(1.0))
                        .on_hover_text("固定确定性 PRNG 种子：相同种子与配置跨次运行噪声逐样本完全一致");
                    if seed_resp.changed() {
                        config_changed = true;
                    }
                    #[cfg(test)]
                    if let Some(p) = probe.as_deref_mut() {
                        p.record("prng_seed", seed_resp.rect);
                    }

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
                            ui.set_width(ui.available_width());
                            ui.add(
                                egui::Label::new(
                                    RichText::new(err).small().color(palette.alert_red),
                                )
                                .wrap(),
                            );
                        });
                }
            });

            // -----------------------------------------------------------------
            // Card 2: Basic Card (Always Open) — Manual Text/CSV + HEX RX Inject & Live Preview
            // -----------------------------------------------------------------
            section_card_frame(palette).show(ui, |ui| {
                ui.set_width(ui.available_width());

                // 2a. Manual RX Injection
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(5.0, 4.0);
                    nowrap_label(
                        ui,
                        RichText::new("手动模拟下位机注入 (RX)")
                            .strong()
                            .color(palette.text_primary),
                    );

                    for mode in [SimManualInputMode::Text, SimManualInputMode::Hex] {
                        let selected = state.manual_mode == mode;
                        let btn = egui::Button::new(RichText::new(mode.label()).small().color(
                            if selected {
                                palette.accent_fg
                            } else {
                                palette.text_primary
                            },
                        ))
                        .fill(if selected {
                            palette.accent
                        } else {
                            palette.bg_panel
                        })
                        .stroke(Stroke::new(
                            1.0,
                            if selected {
                                palette.accent
                            } else {
                                palette.border
                            },
                        ))
                        .corner_radius(control_radius);
                        let r = ui.add(btn);
                        #[cfg(test)]
                        if let Some(p) = probe.as_deref_mut() {
                            p.record(format!("manual_mode_{mode:?}"), r.rect);
                        }
                        if r.clicked() && state.manual_mode != mode {
                            state.manual_mode = mode;
                            state.manual_line_ending = match mode {
                                SimManualInputMode::Text => LineEnding::Lf,
                                SimManualInputMode::Hex => LineEnding::None,
                            };
                            if protocol_kind == ProtocolKind::Raw {
                                config_changed = true;
                            }
                        }
                    }

                    let ending_resp = egui::ComboBox::from_id_salt("sim_manual_line_ending")
                        .selected_text(state.manual_line_ending.label())
                        .width(96.0)
                        .show_ui(ui, |ui| {
                            for ending in [
                                LineEnding::None,
                                LineEnding::Lf,
                                LineEnding::CrLf,
                                LineEnding::Cr,
                            ] {
                                if ui
                                    .selectable_value(
                                        &mut state.manual_line_ending,
                                        ending,
                                        ending.label(),
                                    )
                                    .changed()
                                    && protocol_kind == ProtocolKind::Raw
                                {
                                    config_changed = true;
                                }
                            }
                        })
                        .response;
                    #[cfg(test)]
                    if let Some(p) = probe.as_deref_mut() {
                        p.record("manual_line_ending", ending_resp.rect);
                    }
                    #[cfg(not(test))]
                    drop(ending_resp);
                });

                ui.add_space(3.0);
                let hint = match state.manual_mode {
                    SimManualInputMode::Text => {
                        "输入文本或 FireWater CSV，如: 25.6,68.2 或 d:12.3,45.6"
                    }
                    SimManualInputMode::Hex => {
                        "粘贴十六进制字节，如: AA 55 01 01 08 00 00 03 E8 09 C4 19 64"
                    }
                };
                let manual_edit_resp = ui.add(
                    egui::TextEdit::multiline(&mut state.manual_input)
                        .id_salt("sim_manual_rx_input")
                        .desired_rows(2)
                        .desired_width(ui.available_width())
                        .code_editor()
                        .hint_text(hint),
                );
                if manual_edit_resp.changed() && protocol_kind == ProtocolKind::Raw {
                    config_changed = true;
                }
                #[cfg(test)]
                if let Some(p) = probe.as_deref_mut() {
                    p.record("manual_rx_input", manual_edit_resp.rect);
                }

                let parsed_manual = if state.manual_input.trim().is_empty() {
                    state.manual_input_error = None;
                    Err(String::new())
                } else {
                    match build_manual_rx_payload(
                        &state.manual_input,
                        state.manual_mode,
                        state.manual_line_ending,
                    ) {
                        Ok(bytes) => {
                            state.manual_input_error = None;
                            Ok(bytes)
                        }
                        Err(err) => {
                            state.manual_input_error = Some(err.clone());
                            Err(err)
                        }
                    }
                };

                if let Some(ref err) = state.manual_input_error {
                    ui.add(
                        egui::Label::new(RichText::new(err).small().color(palette.alert_red))
                            .wrap(),
                    );
                }

                ui.add_space(3.0);
                let can_inject_manual =
                    view.active && parsed_manual.as_ref().is_ok_and(|b| !b.is_empty());
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                    let inject_rx_btn = egui::Button::new(
                        RichText::new("注入 RX").color(if can_inject_manual {
                            palette.text_primary
                        } else {
                            palette.text_muted
                        }),
                    )
                    .fill(palette.bg_panel)
                    .stroke(Stroke::new(1.0, palette.border))
                    .corner_radius(control_radius);
                    let r1 = ui
                        .add_enabled(can_inject_manual, inject_rx_btn)
                        .on_hover_text("将上方内容按所选编码与尾缀立即注入模拟串口 RX");
                    #[cfg(test)]
                    if let Some(p) = probe.as_deref_mut() {
                        p.record("inject_manual_rx", r1.rect);
                    }
                    if r1.clicked()
                        && let Ok(ref bytes) = parsed_manual
                    {
                        actions.push(SimulatorAction::InjectManualRx {
                            bytes: bytes.clone(),
                            split: false,
                            mode: state.manual_mode,
                        });
                    }

                    let split_rx_btn = egui::Button::new(
                        RichText::new("拆包注入").color(if can_inject_manual {
                            palette.text_primary
                        } else {
                            palette.text_muted
                        }),
                    )
                    .fill(palette.bg_panel)
                    .stroke(Stroke::new(1.0, palette.border))
                    .corner_radius(control_radius);
                    let r2 = ui
                        .add_enabled(can_inject_manual, split_rx_btn)
                        .on_hover_text("将上方负载按拆包位置分为两段依次注入模拟串口 RX");
                    #[cfg(test)]
                    if let Some(p) = probe.as_deref_mut() {
                        p.record("inject_manual_split", r2.rect);
                    }
                    if r2.clicked()
                        && let Ok(ref bytes) = parsed_manual
                    {
                        actions.push(SimulatorAction::InjectManualRx {
                            bytes: bytes.clone(),
                            split: true,
                            mode: state.manual_mode,
                        });
                    }
                });

                ui.add_space(4.0);
                ui.separator();
                ui.add_space(4.0);

                // 2b. Live Wire Hex & Checksum Preview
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
            // Advanced Collapsible 1: ⚡ 实时故障注入
            // -----------------------------------------------------------------
            section_card_frame(palette).show(ui, |ui| {
                ui.set_width(ui.available_width());
                let fault_header = format!("⚡ 实时故障注入 · {}", state.fault_selection.label());
                let fault_title_color = if state.fault_selection == SimFaultSelection::None {
                    palette.text_primary
                } else {
                    palette.warning_text_fg()
                };
                egui::CollapsingHeader::new(
                    RichText::new(fault_header).strong().color(fault_title_color),
                )
                .id_salt("sim_section_faults")
                .default_open(state.fault_section_default_open)
                .show(ui, |ui| {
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
                            let btn = egui::Button::new(
                                RichText::new(mode.label()).small().color(fg),
                            )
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

                    ui.add_space(3.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                        match state.fault_selection {
                            SimFaultSelection::SkipSequence => {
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
                            SimFaultSelection::TruncateTail => {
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
                            SimFaultSelection::CoalesceSticky => {
                                nowrap_label(
                                    ui,
                                    RichText::new("粘包帧数").small().color(palette.text_muted),
                                );
                                let r = ui.add(
                                    egui::DragValue::new(&mut state.coalesce_count)
                                        .range(MIN_COALESCE_STICKY_COUNT..=MAX_COALESCE_STICKY_COUNT)
                                        .suffix(" 帧"),
                                );
                                if r.changed() {
                                    config_changed = true;
                                }
                                #[cfg(test)]
                                if let Some(p) = probe.as_deref_mut() {
                                    p.record("coalesce_count", r.rect);
                                }
                            }
                            SimFaultSelection::DataSpike => {
                                nowrap_label(
                                    ui,
                                    RichText::new("突跳字段").small().color(palette.text_muted),
                                );
                                let selected_spike = if state.spike_field_name.is_empty() {
                                    "（无可用字段）"
                                } else {
                                    state.spike_field_name.as_str()
                                };
                                let spike_field_resp = egui::ComboBox::from_id_salt("sim_spike_field")
                                    .selected_text(selected_spike)
                                    .width(96.0)
                                    .truncate()
                                    .show_ui(ui, |ui| {
                                        for cfg in &state.field_configs {
                                            if ui
                                                .selectable_value(
                                                    &mut state.spike_field_name,
                                                    cfg.field_name.clone(),
                                                    &cfg.field_name,
                                                )
                                                .changed()
                                            {
                                                config_changed = true;
                                            }
                                        }
                                    })
                                    .response;
                                #[cfg(test)]
                                if let Some(p) = probe.as_deref_mut() {
                                    p.record("spike_field", spike_field_resp.rect);
                                }
                                #[cfg(not(test))]
                                drop(spike_field_resp);

                                let val_resp = ui
                                    .add(
                                        egui::DragValue::new(&mut state.spike_value)
                                            .speed(0.5)
                                            .prefix("目标值:"),
                                    )
                                    .on_hover_text("在计算 CRC 前写入该异常值，确保 CRC 100% 合法");
                                if val_resp.changed() {
                                    config_changed = true;
                                }
                                #[cfg(test)]
                                if let Some(p) = probe.as_deref_mut() {
                                    p.record("spike_value", val_resp.rect);
                                }
                            }
                            _ => {}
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

                        let disc_btn = egui::Button::new(
                            RichText::new("⚡ 模拟断线").small().color(if view.active {
                                palette.alert_red
                            } else {
                                palette.text_muted
                            }),
                        )
                        .fill(if view.active {
                            palette.error_surface_bg()
                        } else {
                            palette.bg_panel
                        })
                        .stroke(Stroke::new(
                            1.0,
                            if view.active {
                                palette.alert_red
                            } else {
                                palette.border
                            },
                        ))
                        .corner_radius(control_radius);
                        let disc_resp = ui
                            .add_enabled(view.active, disc_btn)
                            .on_hover_text("立即触发模拟串口物理断线故障，验证断线告警与会话回收链路");
                        #[cfg(test)]
                        if let Some(p) = probe.as_deref_mut() {
                            p.record("trigger_disconnect", disc_resp.rect);
                        }
                        if disc_resp.clicked() {
                            actions.push(SimulatorAction::TriggerDisconnect);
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
                            let has_spike_field =
                                is_custom_template && !state.spike_field_name.is_empty();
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
                                (
                                    "+1 粘包",
                                    SimOneShotFault::CoalesceSticky(
                                        state
                                            .coalesce_count
                                            .clamp(MIN_COALESCE_STICKY_COUNT, MAX_COALESCE_STICKY_COUNT),
                                    ),
                                    "oneshot_sticky",
                                    "下一次注入连续合并多帧粘包以测试流式拆帧",
                                    true,
                                    None,
                                ),
                                (
                                    "+1 重复帧",
                                    SimOneShotFault::DuplicateFrame,
                                    "oneshot_dup",
                                    "下一次连续发出两份相同序号的合法帧",
                                    true,
                                    None,
                                ),
                                (
                                    "+1 合法突跳",
                                    SimOneShotFault::DataSpike {
                                        field_name: state.spike_field_name.clone(),
                                        override_value: state.spike_value,
                                    },
                                    "oneshot_spike",
                                    "下一帧在计算校验前写入异常突跳值（CRC 100% 合法）",
                                    has_spike_field,
                                    Some("合法突跳仅在包含可配置字段的自定义模板下生效"),
                                ),
                            ];

                            for (label, fault_kind, _key, hover, enabled, disabled_hover) in
                                one_shots
                            {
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
            });

            // -----------------------------------------------------------------
            // Advanced Collapsible 2: 🎛 字段与信号发生器
            // -----------------------------------------------------------------
            section_card_frame(palette).show(ui, |ui| {
                ui.set_width(ui.available_width());
                let proto_summary = match protocol_kind {
                    ProtocolKind::CustomTemplate => "自定义模板",
                    ProtocolKind::FireWater => "FireWater",
                    ProtocolKind::JustFloat => "JustFloat",
                    ProtocolKind::Raw => "Raw 透传",
                };
                let sig_header = format!("🎛 字段与信号发生器 · {proto_summary}");
                egui::CollapsingHeader::new(
                    RichText::new(sig_header)
                        .strong()
                        .color(palette.text_primary),
                )
                .id_salt("sim_section_signals")
                .default_open(state.signal_section_default_open)
                .show(ui, |ui| match protocol_kind {
                    ProtocolKind::CustomTemplate => {
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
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
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                            let seq_chk =
                                ui.checkbox(&mut state.auto_increment_seq, "自动递增序号");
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
                                actions.push(SimulatorAction::SetNextSequence(state.next_sequence));
                                config_changed = true;
                            }
                            #[cfg(test)]
                            if let Some(p) = probe.as_deref_mut() {
                                p.record("seq_value", seq_drag.rect);
                            }

                            let ts_chk =
                                ui.checkbox(&mut state.auto_timestamp_ms, "自动设备时间");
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
                        let overrides_err =
                            parse_raw_byte_overrides(&state.raw_overrides_input).err();
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                            nowrap_label(
                                ui,
                                RichText::new("字节覆盖")
                                    .small()
                                    .color(palette.text_muted),
                            );
                            let avail = ui.available_size_before_wrap().x;
                            let edit_w = (avail - 8.0).clamp(110.0, 240.0);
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
                            "FireWater CSV 通道"
                        } else {
                            "JustFloat 通道"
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
                                        .desired_width(80.0)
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
                        ui.add(
                            egui::Label::new(
                                RichText::new(
                                    "当前处于 Raw 透传模式：可直接使用上方「手动模拟下位机注入 (RX)」，或一键切换协议启用波形与帧检视：",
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
                });
            });

            // -----------------------------------------------------------------
            // Advanced Collapsible 3: 🔁 双向应答规则（虚拟下位机）
            // -----------------------------------------------------------------
            section_card_frame(palette).show(ui, |ui| {
                ui.set_width(ui.available_width());
                let enabled_rules = state.responder_rules.iter().filter(|r| r.enabled).count();
                let total_rules = state.responder_rules.len();
                let resp_header = format!(
                    "🔁 双向应答规则 ({enabled_rules}/{total_rules}) · 命中 {}",
                    view.responder_hits
                );
                egui::CollapsingHeader::new(
                    RichText::new(resp_header)
                        .strong()
                        .color(palette.text_primary),
                )
                .id_salt("sim_section_responder")
                .default_open(state.responder_section_default_open)
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                        let can_add = state.responder_rules.len() < MAX_SIM_RESPONDER_RULES;
                        let add_btn = egui::Button::new(
                            RichText::new("+ 添加规则").small().color(if can_add {
                                palette.accent
                            } else {
                                palette.text_muted
                            }),
                        )
                        .fill(if can_add {
                            palette.info_surface_bg()
                        } else {
                            palette.bg_panel
                        })
                        .stroke(Stroke::new(
                            1.0,
                            if can_add {
                                palette.accent
                            } else {
                                palette.border
                            },
                        ))
                        .corner_radius(control_radius);
                        let add_resp = ui
                            .add_enabled(can_add, add_btn)
                            .on_hover_text("新增一条 TX 匹配 → 延迟自动回复 RX 的虚拟下位机规则");
                        #[cfg(test)]
                        if let Some(p) = probe.as_deref_mut() {
                            p.record("responder_add", add_resp.rect);
                        }
                        if add_resp.clicked() {
                            let seq = state.next_responder_rule_seq;
                            state.next_responder_rule_seq = seq.saturating_add(1);
                            state.responder_rules.push(SimResponderRuleDraft {
                                id: format!("rule-{seq}"),
                                name: format!("应答规则 {seq}"),
                                enabled: true,
                                match_mode: SimMatchModeDraft::TextExact,
                                pattern: "PING".to_string(),
                                delay_ms: 10,
                                reply_kind: SimReplyKindDraft::StaticText,
                                reply_payload: r"PONG\r\n".to_string(),
                            });
                            responder_changed = true;
                        }

                        if view.responder_dropped > 0 {
                            let drop_text = format!("应答丢弃: {}", view.responder_dropped);
                            let drop_pill = render_badge_pill(
                                ui,
                                &drop_text,
                                palette.warning_text_fg(),
                                palette.warning_surface_bg(),
                                palette.tx_amber,
                                control_radius,
                                "延迟应答队列满载时被保护性丢弃的应答次数",
                            );
                            #[cfg(test)]
                            if let Some(p) = probe.as_deref_mut() {
                                p.record("responder_dropped_pill", drop_pill.rect);
                            }
                            #[cfg(not(test))]
                            drop(drop_pill);
                        }
                    });

                    if let Some(ref err) = state.responder_error {
                        ui.add_space(3.0);
                        ui.add(
                            egui::Label::new(RichText::new(err).small().color(palette.alert_red))
                                .wrap(),
                        );
                    }

                    if state.responder_rules.is_empty() {
                        ui.add_space(3.0);
                        ui.add(
                            egui::Label::new(
                                RichText::new(
                                    "尚未配置应答规则。点击「+ 添加规则」可将模拟串口作为虚拟下位机自动响应上位机 TX 指令。",
                                )
                                .small()
                                .color(palette.text_muted),
                            )
                            .wrap(),
                        );
                    } else {
                        let mut remove_idx: Option<usize> = None;
                        for (idx, rule) in state.responder_rules.iter_mut().enumerate() {
                            ui.add_space(4.0);
                            egui::Frame::new()
                                .fill(palette.bg_panel)
                                .stroke(Stroke::new(1.0, palette.border))
                                .corner_radius(control_radius)
                                .inner_margin(egui::Margin::same(6))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());

                                    // Rule Row 1: enabled + name + delete
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing = Vec2::new(5.0, 3.0);
                                        let en = ui.checkbox(&mut rule.enabled, "启用");
                                        if en.changed() {
                                            responder_changed = true;
                                        }
                                        #[cfg(test)]
                                        if let Some(p) = probe.as_deref_mut() {
                                            p.record(format!("resp_{idx}_enabled"), en.rect);
                                        }

                                        let name_w =
                                            (ui.available_size_before_wrap().x - 64.0).clamp(72.0, 140.0);
                                        let name_r = ui.add(
                                            egui::TextEdit::singleline(&mut rule.name)
                                                .id_salt(("sim_resp_name", idx))
                                                .desired_width(name_w)
                                                .hint_text("规则名称"),
                                        );
                                        if name_r.changed() {
                                            responder_changed = true;
                                        }
                                        #[cfg(test)]
                                        if let Some(p) = probe.as_deref_mut() {
                                            p.record(format!("resp_{idx}_name"), name_r.rect);
                                        }

                                        let del_btn = egui::Button::new(
                                            RichText::new("删除").small().color(palette.alert_red),
                                        )
                                        .fill(palette.error_surface_bg())
                                        .stroke(Stroke::new(1.0, palette.alert_red))
                                        .corner_radius(control_radius);
                                        let del_r = ui.add(del_btn);
                                        #[cfg(test)]
                                        if let Some(p) = probe.as_deref_mut() {
                                            p.record(format!("resp_{idx}_del"), del_r.rect);
                                        }
                                        if del_r.clicked() {
                                            remove_idx = Some(idx);
                                        }
                                    });

                                    // Rule Row 2: match mode + pattern + delay
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing = Vec2::new(5.0, 3.0);
                                        let match_r = egui::ComboBox::from_id_salt(("sim_resp_match", idx))
                                            .selected_text(rule.match_mode.label())
                                            .width(74.0)
                                            .show_ui(ui, |ui| {
                                                for m in SimMatchModeDraft::ALL {
                                                    if ui
                                                        .selectable_value(
                                                            &mut rule.match_mode,
                                                            m,
                                                            m.label(),
                                                        )
                                                        .changed()
                                                    {
                                                        responder_changed = true;
                                                    }
                                                }
                                            })
                                            .response;
                                        #[cfg(test)]
                                        if let Some(p) = probe.as_deref_mut() {
                                            p.record(format!("resp_{idx}_match"), match_r.rect);
                                        }
                                        #[cfg(not(test))]
                                        drop(match_r);

                                        let pat_hint = match rule.match_mode {
                                            SimMatchModeDraft::HexPrefix => "如: 01 03",
                                            SimMatchModeDraft::TextContains
                                            | SimMatchModeDraft::TextExact => "如: PING",
                                        };
                                        let pat_w =
                                            (ui.available_size_before_wrap().x - 86.0).clamp(68.0, 148.0);
                                        let pat_r = ui.add(
                                            egui::TextEdit::singleline(&mut rule.pattern)
                                                .id_salt(("sim_resp_pat", idx))
                                                .desired_width(pat_w)
                                                .hint_text(pat_hint),
                                        );
                                        if pat_r.changed() {
                                            responder_changed = true;
                                        }
                                        #[cfg(test)]
                                        if let Some(p) = probe.as_deref_mut() {
                                            p.record(format!("resp_{idx}_pat"), pat_r.rect);
                                        }

                                        let delay_r = ui
                                            .add(
                                                egui::DragValue::new(&mut rule.delay_ms)
                                                    .range(0..=MAX_SIM_RESPONDER_DELAY_MS)
                                                    .speed(5.0)
                                                    .suffix(" ms"),
                                            )
                                            .on_hover_text("收到匹配 TX 后的应答延迟（0 ~ 10000 ms）");
                                        if delay_r.changed() {
                                            responder_changed = true;
                                        }
                                        #[cfg(test)]
                                        if let Some(p) = probe.as_deref_mut() {
                                            p.record(format!("resp_{idx}_delay"), delay_r.rect);
                                        }
                                    });

                                    // Rule Row 3: reply kind + payload
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing = Vec2::new(5.0, 3.0);
                                        let kind_r = egui::ComboBox::from_id_salt(("sim_resp_kind", idx))
                                            .selected_text(rule.reply_kind.label())
                                            .width(86.0)
                                            .show_ui(ui, |ui| {
                                                for k in SimReplyKindDraft::ALL {
                                                    if ui
                                                        .selectable_value(
                                                            &mut rule.reply_kind,
                                                            k,
                                                            k.label(),
                                                        )
                                                        .changed()
                                                    {
                                                        responder_changed = true;
                                                    }
                                                }
                                            })
                                            .response;
                                        #[cfg(test)]
                                        if let Some(p) = probe.as_deref_mut() {
                                            p.record(format!("resp_{idx}_kind"), kind_r.rect);
                                        }
                                        #[cfg(not(test))]
                                        drop(kind_r);

                                        if rule.reply_kind == SimReplyKindDraft::CurrentTemplateFrame
                                        {
                                            let dyn_resp = nowrap_label(
                                                ui,
                                                RichText::new("实时编码当前协议帧")
                                                    .small()
                                                    .color(palette.accent),
                                            );
                                            #[cfg(test)]
                                            if let Some(p) = probe.as_deref_mut() {
                                                p.record(format!("resp_{idx}_dyn"), dyn_resp.rect);
                                            }
                                            #[cfg(not(test))]
                                            drop(dyn_resp);
                                        } else {
                                            let pay_hint = match rule.reply_kind {
                                                SimReplyKindDraft::StaticText => r"如: PONG\r\n",
                                                SimReplyKindDraft::StaticHex => "如: 01 03 02 00 64",
                                                SimReplyKindDraft::CurrentTemplateFrame => "",
                                            };
                                            let pay_w = (ui.available_size_before_wrap().x - 8.0)
                                                .clamp(72.0, 180.0);
                                            let pay_r = ui.add(
                                                egui::TextEdit::singleline(&mut rule.reply_payload)
                                                    .id_salt(("sim_resp_pay", idx))
                                                    .desired_width(pay_w)
                                                    .hint_text(pay_hint),
                                            );
                                            if pay_r.changed() {
                                                responder_changed = true;
                                            }
                                            #[cfg(test)]
                                            if let Some(p) = probe.as_deref_mut() {
                                                p.record(format!("resp_{idx}_pay"), pay_r.rect);
                                            }
                                        }
                                    });
                                });
                        }
                        if let Some(idx) = remove_idx {
                            state.responder_rules.remove(idx);
                            responder_changed = true;
                        }
                    }
                });
            });
        });

    if config_changed && view.active {
        actions.push(SimulatorAction::SyncLiveStreamConfig);
    }
    if responder_changed {
        actions.push(SimulatorAction::SyncResponderRules);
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
                .width(96.0)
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
            .width(72.0)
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
                .on_hover_text("波形幅值 / 阶跃或噪声幅度");
            if amp_resp.changed() {
                changed = true;
            }
            #[cfg(test)]
            if let Some(p) = probe.as_deref_mut() {
                p.record(format!("{salt_prefix}_{idx}_amp"), amp_resp.rect);
            }

            if cfg.mode != SimSignalMode::Noise {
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

            if matches!(
                cfg.mode,
                SimSignalMode::Sine
                    | SimSignalMode::Square
                    | SimSignalMode::Triangle
                    | SimSignalMode::Sawtooth
            ) {
                let phase_resp = ui
                    .add(
                        egui::DragValue::new(&mut cfg.phase_deg)
                            .range(-360.0..=360.0)
                            .speed(5.0)
                            .prefix("相:")
                            .suffix("°"),
                    )
                    .on_hover_text("初始相位偏移（度）");
                if phase_resp.changed() {
                    changed = true;
                }
                #[cfg(test)]
                if let Some(p) = probe.as_deref_mut() {
                    p.record(format!("{salt_prefix}_{idx}_phase"), phase_resp.rect);
                }
            }
        }
    });
    changed
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::theme::ThemeMode;
    use baudcraft_core::{DecodedEvent, ProtocolCodec};
    use baudcraft_protocols::{FireWaterCodec, JustFloatCodec, TemplateCodec};

    #[test]
    fn test_sim_field_config_evaluate_all_modes_and_guards() {
        let fixed = SimFieldConfig {
            field_name: "node".to_string(),
            mode: SimSignalMode::Fixed,
            base: 42.5,
            amplitude: 10.0,
            period_frames: 40,
            phase_deg: 0.0,
        };
        assert_eq!(fixed.evaluate(0), 42.5);
        assert_eq!(fixed.evaluate(99), 42.5);

        let sine = SimFieldConfig {
            field_name: "ch1".to_string(),
            mode: SimSignalMode::Sine,
            base: 20.0,
            amplitude: 5.0,
            period_frames: 4,
            phase_deg: 0.0,
        };
        assert!((sine.evaluate(0) - 20.0).abs() < 1e-9);
        assert!((sine.evaluate(1) - 25.0).abs() < 1e-9);
        assert!((sine.evaluate(2) - 20.0).abs() < 1e-9);
        assert!((sine.evaluate(3) - 15.0).abs() < 1e-9);
        assert!((sine.evaluate(4) - 20.0).abs() < 1e-9);

        let square = SimFieldConfig {
            field_name: "ch2".to_string(),
            mode: SimSignalMode::Square,
            base: 10.0,
            amplitude: 3.0,
            period_frames: 4,
            phase_deg: 0.0,
        };
        assert_eq!(square.evaluate(0), 13.0);
        assert_eq!(square.evaluate(1), 13.0);
        assert_eq!(square.evaluate(2), 7.0);
        assert_eq!(square.evaluate(3), 7.0);

        let triangle = SimFieldConfig {
            field_name: "tri".to_string(),
            mode: SimSignalMode::Triangle,
            base: 10.0,
            amplitude: 4.0,
            period_frames: 4,
            phase_deg: 0.0,
        };
        assert!((triangle.evaluate(0) - 10.0).abs() < 1e-9);
        assert!((triangle.evaluate(1) - 14.0).abs() < 1e-9);
        assert!((triangle.evaluate(2) - 10.0).abs() < 1e-9);
        assert!((triangle.evaluate(3) - 6.0).abs() < 1e-9);

        let sawtooth = SimFieldConfig {
            field_name: "saw".to_string(),
            mode: SimSignalMode::Sawtooth,
            base: 0.0,
            amplitude: 10.0,
            period_frames: 4,
            phase_deg: 0.0,
        };
        assert!((sawtooth.evaluate(0) - (-10.0)).abs() < 1e-9);
        assert!((sawtooth.evaluate(2) - 0.0).abs() < 1e-9);

        let ramp = SimFieldConfig {
            field_name: "ramp".to_string(),
            mode: SimSignalMode::Ramp,
            base: 1.0,
            amplitude: 2.0,
            period_frames: 4,
            phase_deg: 0.0,
        };
        assert!((ramp.evaluate(0) - 1.0).abs() < 1e-9);
        assert!((ramp.evaluate(4) - 3.0).abs() < 1e-9);

        let noise = SimFieldConfig {
            field_name: "noise".to_string(),
            mode: SimSignalMode::Noise,
            base: 50.0,
            amplitude: 2.0,
            period_frames: 10,
            phase_deg: 0.0,
        };
        assert_eq!(
            noise.evaluate_with_context(7, 1337, 1),
            noise.evaluate_with_context(7, 1337, 1)
        );
        assert_ne!(
            noise.evaluate_with_context(7, 1337, 1),
            noise.evaluate_with_context(7, 9999, 1)
        );

        let step = SimFieldConfig {
            field_name: "ch3".to_string(),
            mode: SimSignalMode::Step,
            base: 50.0,
            amplitude: 25.0,
            period_frames: 4,
            phase_deg: 0.0,
        };
        assert_eq!(step.evaluate(0), 50.0);
        assert_eq!(step.evaluate(1), 50.0);
        assert_eq!(step.evaluate(2), 75.0);
        assert_eq!(step.evaluate(3), 75.0);

        let zero_period = SimFieldConfig {
            field_name: "guard".to_string(),
            mode: SimSignalMode::Sine,
            base: 12.0,
            amplitude: 5.0,
            period_frames: 0,
            phase_deg: 0.0,
        };
        assert!(zero_period.evaluate(7).is_finite());

        let nan_cfg = SimFieldConfig {
            field_name: "nan".to_string(),
            mode: SimSignalMode::Square,
            base: f64::NAN,
            amplitude: f64::INFINITY,
            period_frames: 0,
            phase_deg: f64::NAN,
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
    fn test_manual_rx_inject_text_csv_and_hex_modes() {
        // 1. Text/CSV mode -> FireWaterCodec
        let csv_bytes =
            build_manual_rx_payload("25.6,68.2", SimManualInputMode::Text, LineEnding::Lf)
                .expect("text CSV payload");
        assert_eq!(csv_bytes, b"25.6,68.2\n");
        let mut fw_codec = FireWaterCodec::default();
        let mut events = Vec::new();
        fw_codec.decode(&csv_bytes, 1_000, &mut events);
        assert!(events.iter().any(|e| matches!(
            e,
            DecodedEvent::WaveformBatch { channels, .. }
                if channels.len() == 2
                    && (channels[0] - 25.6).abs() < 1e-6
                    && (channels[1] - 68.2).abs() < 1e-6
        )));

        // 2. Hex mode -> TemplateCodec
        let tpl = ProtocolTemplate::generic_binary_example();
        let state = SimulatorPanelState::from_template(&tpl);
        let sample = state
            .build_preview(ProtocolKind::CustomTemplate, &tpl, 0, 7, 500, None)
            .expect("encode sample frame");
        let hex_text = format_hex_upper(&sample.wire_bytes);
        let hex_bytes =
            build_manual_rx_payload(&hex_text, SimManualInputMode::Hex, LineEnding::None)
                .expect("hex payload");
        assert_eq!(hex_bytes, sample.wire_bytes);
        let mut tpl_codec = TemplateCodec::new(tpl).expect("template codec");
        events.clear();
        tpl_codec.decode(&hex_bytes, 2_000, &mut events);
        assert!(events.iter().any(|e| matches!(
            e,
            DecodedEvent::StructuredFrame(f) if f.seq == Some(7) && f.checksum_ok == Some(true)
        )));

        // 3. Invalid Hex (odd nibble / IME text) errors cleanly WITHOUT mutating original string
        let raw_bad = "AA 5G 中文".to_string();
        let before = raw_bad.clone();
        let err = build_manual_rx_payload(&raw_bad, SimManualInputMode::Hex, LineEnding::None)
            .expect_err("invalid hex must fail");
        assert!(err.contains("Hex 校验失败"));
        assert_eq!(raw_bad, before);

        // 4. Oversized guard (> MAX_MANUAL_RX_BYTES)
        let huge = "A".repeat(MAX_MANUAL_RX_BYTES + 1);
        assert!(
            build_manual_rx_payload(&huge, SimManualInputMode::Text, LineEnding::None).is_err()
        );
    }

    #[test]
    fn test_sim_scenario_json_roundtrip_and_invalid_size_guard() {
        let tpl = ProtocolTemplate::generic_binary_example();
        let mut state = SimulatorPanelState::from_template(&tpl);
        state.scenario_name = "双通道故障压测场景".to_string();
        state.scenario_description = "验证完整往返与参数持久化".to_string();
        state.prng_seed = 2026;
        state.interval_ms = 50;
        state.max_stream_frames = 120;
        state.tx_loopback = true;
        state.manual_mode = SimManualInputMode::Hex;
        state.manual_input = "AA 55 01".to_string();
        state.manual_line_ending = LineEnding::None;
        state.fault_selection = SimFaultSelection::DataSpike;
        state.coalesce_count = 4;
        state.spike_field_name = "通道 2".to_string();
        state.spike_value = 99.5;
        state.split_frame_enabled = true;
        state.split_at_byte = 5;
        state.responder_rules = vec![
            SimResponderRuleDraft {
                id: "r1".to_string(),
                name: "Ping应答".to_string(),
                enabled: true,
                match_mode: SimMatchModeDraft::TextExact,
                pattern: "PING".to_string(),
                delay_ms: 15,
                reply_kind: SimReplyKindDraft::StaticText,
                reply_payload: "PONG\r\n".to_string(),
            },
            SimResponderRuleDraft {
                id: "r2".to_string(),
                name: "Modbus读帧".to_string(),
                enabled: true,
                match_mode: SimMatchModeDraft::HexPrefix,
                pattern: "01 03".to_string(),
                delay_ms: 20,
                reply_kind: SimReplyKindDraft::CurrentTemplateFrame,
                reply_payload: String::new(),
            },
        ];

        let scenario = state.to_scenario(ProtocolKind::CustomTemplate, &tpl);
        let json = scenario.to_json_pretty().expect("serialize scenario");
        let parsed = SimulatorScenario::from_json_str(&json).expect("deserialize scenario");
        assert_eq!(parsed, scenario);

        // Invalid schema version rejected
        let mut bad_ver = scenario.clone();
        bad_ver.schema_version = 999;
        assert!(bad_ver.validate().is_err());

        // Invalid responder hex rejected
        let mut bad_hex = scenario.clone();
        bad_hex.responder_rules[1].pattern = "01 ZZ".to_string();
        assert!(bad_hex.validate().is_err());

        // Oversized JSON rejected
        let oversized = " ".repeat((MAX_SIM_SCENARIO_BYTES as usize) + 8);
        let err = SimulatorScenario::from_json_str(&oversized)
            .expect_err("oversized scenario JSON must fail");
        assert!(err.contains("超出最大限制"));
    }

    #[test]
    fn test_external_example_scenarios_parse_and_validate() {
        let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("workspace root");
        let examples_dir = workspace_root.join("examples");

        // 1. Existing GrainSilo template JSON remains intact and valid
        let tpl_path = examples_dir.join("autolink-v2.2-grainsilo.template.json");
        let tpl_raw = std::fs::read_to_string(&tpl_path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", tpl_path.display()));
        let tpl = ProtocolTemplate::from_json_str(&tpl_raw)
            .unwrap_or_else(|e| panic!("invalid example template {}: {e}", tpl_path.display()));
        assert!(!tpl.fields.is_empty());

        // 2. firewater-pid.bcsim.json
        let fw_path = examples_dir.join("firewater-pid.bcsim.json");
        let fw_raw = std::fs::read_to_string(&fw_path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", fw_path.display()));
        let fw_scenario = SimulatorScenario::from_json_str(&fw_raw)
            .unwrap_or_else(|e| panic!("invalid scenario {}: {e}", fw_path.display()));
        assert_eq!(fw_scenario.protocol_kind, ProtocolKind::FireWater);
        assert_eq!(fw_scenario.stream_channel_count, 3);
        assert_eq!(fw_scenario.prng_seed, 2026);
        assert_eq!(fw_scenario.interval_ms, 50);
        assert!(!fw_scenario.responder_rules.is_empty());
        assert!(
            !fw_scenario.responder_rules[0].reply_payload.contains('\r')
                && !fw_scenario.responder_rules[0].reply_payload.contains('\n'),
            "example reply_payload must use printable \\r\\n escape for singleline TextEdit"
        );
        assert_eq!(
            unescape_responder_text(&fw_scenario.responder_rules[0].reply_payload),
            b"PONG\r\n"
        );

        // 3. generic-sensor-faults.bcsim.json
        let sensor_path = examples_dir.join("generic-sensor-faults.bcsim.json");
        let sensor_raw = std::fs::read_to_string(&sensor_path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", sensor_path.display()));
        let sensor_scenario = SimulatorScenario::from_json_str(&sensor_raw)
            .unwrap_or_else(|e| panic!("invalid scenario {}: {e}", sensor_path.display()));
        assert_eq!(sensor_scenario.protocol_kind, ProtocolKind::CustomTemplate);
        assert_eq!(sensor_scenario.prng_seed, 1337);
        assert_eq!(sensor_scenario.interval_ms, 100);
        assert_eq!(
            sensor_scenario.fault_selection,
            SimFaultSelection::DataSpike
        );
        assert!((sensor_scenario.spike_value - 99.0).abs() < 1e-9);
        assert!(sensor_scenario.template.is_some());
        assert!(
            sensor_scenario
                .responder_rules
                .iter()
                .any(|r| r.match_mode == SimMatchModeDraft::HexPrefix
                    && r.reply_kind == SimReplyKindDraft::CurrentTemplateFrame)
        );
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

        // 6. CoalesceSticky
        state.fault_selection = SimFaultSelection::CoalesceSticky;
        state.coalesce_count = 3;
        let sticky = state
            .build_preview(ProtocolKind::CustomTemplate, &tpl, 0, 10, 1000, None)
            .expect("sticky preview");
        assert_eq!(sticky.wire_bytes.len(), sticky.clean_bytes.len() * 3);

        // 7. DuplicateFrame
        state.fault_selection = SimFaultSelection::DuplicateFrame;
        let dup = state
            .build_preview(ProtocolKind::CustomTemplate, &tpl, 0, 11, 1000, None)
            .expect("dup preview");
        assert_eq!(dup.wire_bytes.len(), dup.clean_bytes.len() * 2);

        // 8. DataSpike (valid CRC + exact anomaly value)
        state.fault_selection = SimFaultSelection::DataSpike;
        state.spike_field_name = "通道 2".to_string();
        state.spike_value = 99.0;
        let spike = state
            .build_preview(ProtocolKind::CustomTemplate, &tpl, 0, 12, 1000, None)
            .expect("spike preview");
        events.clear();
        codec.decode(&spike.wire_bytes, 3_500_000, &mut events);
        let spike_frame = events
            .iter()
            .find_map(|e| match e {
                DecodedEvent::StructuredFrame(f) => Some(f.as_ref()),
                _ => None,
            })
            .expect("decoded spike frame");
        assert_eq!(spike_frame.checksum_ok, Some(true));
        assert!(
            spike_frame
                .plot_values
                .get(1)
                .is_some_and(|v| (*v - 99.0).abs() < 0.05)
        );

        // 9. FireWater round-trip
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

        // 10. JustFloat round-trip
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

        // 11. Raw mode valid & invalid Hex
        state.manual_mode = SimManualInputMode::Hex;
        state.manual_line_ending = LineEnding::None;
        state.manual_input = "AA 55 01".to_string();
        let raw_ok = state
            .build_preview(ProtocolKind::Raw, &tpl, 0, 0, 0, None)
            .expect("raw hex preview");
        assert_eq!(raw_ok.wire_bytes, vec![0xAA, 0x55, 0x01]);

        state.manual_input = "AA ZZ".to_string();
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
            ("standard_560x620", 560.0_f32, 620.0_f32),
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
                    for expanded in [false, true] {
                        for streaming in [false, true] {
                            let ctx = egui::Context::default();
                            theme::install_fonts_and_theme(&ctx, mode);
                            let palette = ThemePalette::for_mode(mode);
                            let mut state = SimulatorPanelState::from_template(&tpl);
                            state.fault_section_default_open = expanded;
                            state.signal_section_default_open = expanded;
                            state.responder_section_default_open = expanded;
                            state.split_frame_enabled = streaming;
                            state.fault_selection = if streaming {
                                SimFaultSelection::DataSpike
                            } else {
                                SimFaultSelection::SkipSequence
                            };
                            if expanded {
                                state.responder_rules.push(SimResponderRuleDraft {
                                    id: "r1".to_string(),
                                    name: "Ping".to_string(),
                                    enabled: true,
                                    match_mode: SimMatchModeDraft::TextExact,
                                    pattern: "PING".to_string(),
                                    delay_ms: 15,
                                    reply_kind: SimReplyKindDraft::StaticText,
                                    reply_payload: r"PONG\r\n".to_string(),
                                });
                                state.responder_rules.push(SimResponderRuleDraft {
                                    id: "r2".to_string(),
                                    name: "Slave".to_string(),
                                    enabled: true,
                                    match_mode: SimMatchModeDraft::HexPrefix,
                                    pattern: "01 03".to_string(),
                                    delay_ms: 20,
                                    reply_kind: SimReplyKindDraft::CurrentTemplateFrame,
                                    reply_payload: String::new(),
                                });
                            }
                            let view = SimulatorPanelView {
                                active: true,
                                streaming,
                                injected_frames: 42,
                                dropped_frames: u64::from(streaming),
                                responder_hits: if expanded { 7 } else { 0 },
                                responder_dropped: u64::from(expanded && streaming),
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

                            let min_controls = if expanded { 25 } else { 10 };
                            assert!(
                                probe.controls.len() >= min_controls,
                                "{mode:?} {size_label} {proto:?} expanded={expanded}: expected >= {min_controls} controls, got {}",
                                probe.controls.len()
                            );
                            for (name, rect) in &probe.controls {
                                assert!(
                                    rect.left() >= screen_rect.left() - 0.5
                                        && rect.right() <= screen_rect.right() + 0.5,
                                    "{mode:?} {size_label} {proto:?} expanded={expanded} streaming={streaming}: control '{name}' clipped horizontally! rect={rect:?}, screen={screen_rect:?}"
                                );
                            }
                            for i in 0..probe.controls.len() {
                                for j in (i + 1)..probe.controls.len() {
                                    let (na, ra) = &probe.controls[i];
                                    let (nb, rb) = &probe.controls[j];
                                    assert!(
                                        !ra.intersects(*rb),
                                        "{mode:?} {size_label} {proto:?} expanded={expanded} streaming={streaming}: '{na}' ({ra:?}) overlaps '{nb}' ({rb:?})"
                                    );
                                }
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

        state.sync_with_template(&zero_tpl);
        assert_eq!(state.template_fingerprint, Some(fp_zero));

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
                    state.fault_section_default_open = true;
                    state.signal_section_default_open = true;
                    state.fault_selection = SimFaultSelection::CorruptChecksum;
                    state.split_frame_enabled = streaming;
                    let view = SimulatorPanelView {
                        active: true,
                        streaming,
                        injected_frames: 128,
                        dropped_frames: 2,
                        responder_hits: 3,
                        responder_dropped: 0,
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
                        probe.controls.len() >= 15,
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
