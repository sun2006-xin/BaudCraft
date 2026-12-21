//! Protocol frame inspector panel: virtual-scrolled frame table, partitioned raw Hex byte chips,
//! per-field decoded inspection table, CRC verification diagnostics, and lightweight custom
//! protocol template editor with JSON import/export.

use std::path::PathBuf;

use baudcraft_core::{
    ByteEndian, ChecksumKind, DecodedFrameRecord, FieldDataType, FieldRole, FrameHistoryStore,
    FrameLengthMode, LengthFieldWidth, PROTOCOL_TEMPLATE_SCHEMA_VERSION, ProtocolTemplate,
    TemplateField, validate_and_parse_hex,
};
use egui::{Color32, CornerRadius, Pos2, Rect, RichText, Stroke, Vec2};

use crate::theme::{self, ThemePalette};

const FRAME_ROW_HEIGHT: f32 = 24.0;
const FRAME_ROW_SPACING: f32 = 2.0;

/// Controller actions emitted by the protocol frame inspector panel.
#[derive(Debug, Clone, PartialEq)]
pub enum FrameInspectorAction {
    SelectFrame(u64),
    ClearFrames,
    ApplyTemplate(ProtocolTemplate),
    ResetBuiltinDefaultTemplate,
    ImportTemplateJson(PathBuf),
    ExportTemplateJson(PathBuf),
}

/// Logical partition classification for a single byte inside a decoded protocol frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ByteSegmentKind {
    Header,
    Field { name: String },
    Checksum { ok: Option<bool> },
    Unmapped,
}

/// Classifies every byte of `record.raw_bytes` into Header, Field, Checksum, or Unmapped segments
/// with strict bounds clamping so truncated or corrupted frames never panic or index out of bounds.
#[must_use]
pub fn classify_frame_bytes(record: &DecodedFrameRecord) -> Vec<ByteSegmentKind> {
    let total_len = record.raw_bytes.len();
    let mut segments = vec![ByteSegmentKind::Unmapped; total_len];
    if total_len == 0 {
        return segments;
    }

    let header_end = record.header_len.min(total_len);
    for seg in &mut segments[..header_end] {
        *seg = ByteSegmentKind::Header;
    }

    let checksum_len = record.checksum_len.min(total_len);
    let checksum_start = total_len.saturating_sub(checksum_len);
    for seg in &mut segments[checksum_start..total_len] {
        if matches!(seg, ByteSegmentKind::Unmapped) {
            *seg = ByteSegmentKind::Checksum {
                ok: record.checksum_ok,
            };
        }
    }

    for field in &record.fields {
        let start = field.offset.min(total_len);
        let end = field.offset.saturating_add(field.byte_len).min(total_len);
        for seg in &mut segments[start..end] {
            if matches!(seg, ByteSegmentKind::Unmapped) {
                *seg = ByteSegmentKind::Field {
                    name: field.name.clone(),
                };
            }
        }
    }

    segments
}

/// Formats a byte slice as uppercase space-separated Hex (`"01"` or `"AA 55"`).
#[must_use]
pub fn format_hex_bytes(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(bytes.len().saturating_mul(3));
    for (idx, &b) in bytes.iter().enumerate() {
        if idx > 0 {
            out.push(' ');
        }
        out.push(char::from(HEX[usize::from(b >> 4)]));
        out.push(char::from(HEX[usize::from(b & 0x0F)]));
    }
    out
}

/// Formats an optional `when_byte_eq` condition as `"offset=0xVV"` (or empty string if `None`).
#[must_use]
pub fn format_when_byte_eq(cond: Option<(usize, u8)>) -> String {
    match cond {
        Some((offset, val)) => format!("{offset}=0x{val:02X}"),
        None => String::new(),
    }
}

/// Parses an optional conditional byte rule such as `"3=0x03"` or `"3=3"` without mutating input.
pub fn parse_when_byte_eq(raw: &str) -> Result<Option<(usize, u8)>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let Some((lhs, rhs)) = trimmed.split_once('=') else {
        return Err(format!(
            "条件格式 \"{trimmed}\" 无效，应为 \"偏移=字节值\"（如 3=0x03）"
        ));
    };
    let offset = lhs
        .trim()
        .parse::<usize>()
        .map_err(|_| format!("条件字节偏移 \"{}\" 不是有效的非负整数", lhs.trim()))?;
    let val_str = rhs.trim();
    let byte_val = if let Some(hex_body) = val_str
        .strip_prefix("0x")
        .or_else(|| val_str.strip_prefix("0X"))
    {
        u8::from_str_radix(hex_body, 16)
            .map_err(|_| format!("条件字节值 \"{val_str}\" 不是有效的十六进制字节 (0x00..=0xFF)"))?
    } else {
        val_str
            .parse::<u8>()
            .map_err(|_| format!("条件字节值 \"{val_str}\" 超出字节范围 (0..=255)"))?
    };
    Ok(Some((offset, byte_val)))
}

/// Editable draft representation of a single [`TemplateField`] that preserves unparsed user text.
#[derive(Debug, Clone, PartialEq)]
pub struct DraftTemplateField {
    pub name: String,
    pub offset: usize,
    pub data_type: FieldDataType,
    pub endian: ByteEndian,
    pub scale_input: String,
    pub bias_input: String,
    pub unit: String,
    pub role: FieldRole,
    pub cond_input: String,
    pub value_labels: Vec<(i64, String)>,
}

impl DraftTemplateField {
    #[must_use]
    pub fn from_field(field: &TemplateField) -> Self {
        Self {
            name: field.name.clone(),
            offset: field.offset,
            data_type: field.data_type,
            endian: field.endian,
            scale_input: format!("{}", field.scale),
            bias_input: format!("{}", field.bias),
            unit: field.unit.clone(),
            role: field.role,
            cond_input: format_when_byte_eq(field.when_byte_eq),
            value_labels: field.value_labels.clone(),
        }
    }

    #[must_use]
    pub fn new_default(index: usize) -> Self {
        Self {
            name: format!("字段{}", index + 1),
            offset: 5,
            data_type: FieldDataType::U16,
            endian: ByteEndian::Big,
            scale_input: "1".to_string(),
            bias_input: "0".to_string(),
            unit: String::new(),
            role: FieldRole::Field,
            cond_input: String::new(),
            value_labels: Vec::new(),
        }
    }

    /// Validates and converts this draft row into a [`TemplateField`].
    pub fn to_template_field(&self, row_index: usize) -> Result<TemplateField, String> {
        let scale: f64 = self.scale_input.trim().parse().map_err(|_| {
            format!(
                "字段 #{} ({}) 缩放系数 \"{}\" 不是有效数字",
                row_index + 1,
                self.name,
                self.scale_input
            )
        })?;
        if !scale.is_finite() {
            return Err(format!(
                "字段 #{} ({}) 缩放系数 \"{}\" 必须是有限数字",
                row_index + 1,
                self.name,
                self.scale_input
            ));
        }
        let bias: f64 = self.bias_input.trim().parse().map_err(|_| {
            format!(
                "字段 #{} ({}) 偏置 \"{}\" 不是有效数字",
                row_index + 1,
                self.name,
                self.bias_input
            )
        })?;
        if !bias.is_finite() {
            return Err(format!(
                "字段 #{} ({}) 偏置 \"{}\" 必须是有限数字",
                row_index + 1,
                self.name,
                self.bias_input
            ));
        }
        let when_byte_eq = parse_when_byte_eq(&self.cond_input)
            .map_err(|err| format!("字段 #{} ({}) {err}", row_index + 1, self.name))?;
        Ok(TemplateField {
            name: self.name.clone(),
            offset: self.offset,
            data_type: self.data_type,
            endian: self.endian,
            scale,
            bias,
            unit: self.unit.clone(),
            role: self.role,
            when_byte_eq,
            value_labels: self.value_labels.clone(),
        })
    }
}

/// Persistent UI state for the protocol frame inspector & lightweight template editor.
#[derive(Debug, Clone)]
pub struct FrameInspectorState {
    pub only_checksum_errors: bool,
    pub editor_open: bool,
    pub draft_name: String,
    pub draft_description: String,
    pub draft_header_hex: String,
    pub draft_length_is_fixed: bool,
    pub draft_fixed_total_bytes: usize,
    pub draft_len_offset: usize,
    pub draft_len_width: LengthFieldWidth,
    pub draft_len_endian: ByteEndian,
    pub draft_len_extra_bytes: usize,
    pub draft_len_max_payload: usize,
    pub draft_checksum: ChecksumKind,
    pub draft_seq_modulus_input: String,
    pub draft_fields: Vec<DraftTemplateField>,
    pub draft_error: Option<String>,
    last_scrolled_frame_id: Option<u64>,
    filtered_indices: Vec<usize>,
    filtered_cache_key: Option<(u64, usize, bool)>,
}

impl Default for FrameInspectorState {
    fn default() -> Self {
        Self::from_template(&ProtocolTemplate::generic_binary_example())
    }
}

impl FrameInspectorState {
    #[must_use]
    pub fn from_template(template: &ProtocolTemplate) -> Self {
        let mut state = Self {
            only_checksum_errors: false,
            editor_open: false,
            draft_name: String::new(),
            draft_description: String::new(),
            draft_header_hex: String::new(),
            draft_length_is_fixed: false,
            draft_fixed_total_bytes: 16,
            draft_len_offset: 4,
            draft_len_width: LengthFieldWidth::U8,
            draft_len_endian: ByteEndian::Big,
            draft_len_extra_bytes: 7,
            draft_len_max_payload: 247,
            draft_checksum: ChecksumKind::Crc16ModbusLe,
            draft_seq_modulus_input: "256".to_string(),
            draft_fields: Vec::new(),
            draft_error: None,
            last_scrolled_frame_id: None,
            filtered_indices: Vec::new(),
            filtered_cache_key: None,
        };
        state.sync_from_template(template);
        state
    }

    /// Synchronizes all lightweight editor draft fields from an authoritative [`ProtocolTemplate`].
    pub fn sync_from_template(&mut self, template: &ProtocolTemplate) {
        self.draft_name = template.name.clone();
        self.draft_description = template.description.clone();
        self.draft_header_hex = format_hex_bytes(&template.header);
        match template.length_mode {
            FrameLengthMode::Fixed { total_bytes } => {
                self.draft_length_is_fixed = true;
                self.draft_fixed_total_bytes = total_bytes;
            }
            FrameLengthMode::LengthField {
                offset,
                width,
                endian,
                extra_bytes,
                max_payload,
            } => {
                self.draft_length_is_fixed = false;
                self.draft_len_offset = offset;
                self.draft_len_width = width;
                self.draft_len_endian = endian;
                self.draft_len_extra_bytes = extra_bytes;
                self.draft_len_max_payload = max_payload;
            }
        }
        self.draft_checksum = template.checksum;
        self.draft_seq_modulus_input = template
            .seq_modulus
            .map(|m| m.to_string())
            .unwrap_or_default();
        self.draft_fields = template
            .fields
            .iter()
            .map(DraftTemplateField::from_field)
            .collect();
        self.draft_error = None;
    }

    /// Resets transient scroll/filter state when frame history is cleared.
    pub fn on_frames_cleared(&mut self) {
        self.last_scrolled_frame_id = None;
        self.filtered_indices.clear();
        self.filtered_cache_key = None;
    }

    /// Builds and validates a [`ProtocolTemplate`] from the current editor draft without
    /// mutating user-entered text inputs.
    pub fn build_validated_template(&mut self) -> Result<ProtocolTemplate, String> {
        let header_trimmed = self.draft_header_hex.trim();
        if header_trimmed.is_empty() {
            let msg = "帧头 Hex 不能为空（例如 01 或 AA 55）".to_string();
            self.draft_error = Some(msg.clone());
            return Err(msg);
        }
        let header = validate_and_parse_hex(header_trimmed).map_err(|err| {
            let msg = format!("帧头 Hex 无效: {err}");
            self.draft_error = Some(msg.clone());
            msg
        })?;

        let seq_mod_trimmed = self.draft_seq_modulus_input.trim();
        let seq_modulus = if seq_mod_trimmed.is_empty() {
            None
        } else {
            let parsed = seq_mod_trimmed.parse::<u64>().map_err(|_| {
                let msg =
                    format!("序号模数 \"{seq_mod_trimmed}\" 不是有效的正整数（留空表示不检测）");
                self.draft_error = Some(msg.clone());
                msg
            })?;
            Some(parsed)
        };

        let length_mode = if self.draft_length_is_fixed {
            FrameLengthMode::Fixed {
                total_bytes: self.draft_fixed_total_bytes,
            }
        } else {
            FrameLengthMode::LengthField {
                offset: self.draft_len_offset,
                width: self.draft_len_width,
                endian: self.draft_len_endian,
                extra_bytes: self.draft_len_extra_bytes,
                max_payload: self.draft_len_max_payload,
            }
        };

        let mut fields = Vec::with_capacity(self.draft_fields.len());
        for (idx, draft_field) in self.draft_fields.iter().enumerate() {
            match draft_field.to_template_field(idx) {
                Ok(field) => fields.push(field),
                Err(msg) => {
                    self.draft_error = Some(msg.clone());
                    return Err(msg);
                }
            }
        }

        let template = ProtocolTemplate {
            version: PROTOCOL_TEMPLATE_SCHEMA_VERSION,
            name: self.draft_name.trim().to_string(),
            description: self.draft_description.clone(),
            header,
            length_mode,
            checksum: self.draft_checksum,
            seq_modulus,
            fields,
        };

        if let Err(err) = template.validate() {
            let msg = format!("模板校验失败: {err}");
            self.draft_error = Some(msg.clone());
            return Err(msg);
        }

        self.draft_error = None;
        Ok(template)
    }

    /// Populates `filtered_indices` with indices of records matching the active filter, reusing
    /// the cached slice whenever `(total_frames_seen, len, only_checksum_errors)` is unchanged.
    pub fn collect_visible_indices(&mut self, store: &FrameHistoryStore) -> usize {
        let key = (
            store.total_frames_seen(),
            store.len(),
            self.only_checksum_errors,
        );
        if self.filtered_cache_key == Some(key) {
            return if self.only_checksum_errors {
                self.filtered_indices.len()
            } else {
                store.len()
            };
        }
        self.filtered_indices.clear();
        if self.only_checksum_errors {
            for (idx, rec) in store.iter().enumerate() {
                if rec.checksum_ok == Some(false) {
                    self.filtered_indices.push(idx);
                }
            }
            self.filtered_cache_key = Some(key);
            self.filtered_indices.len()
        } else {
            self.filtered_cache_key = Some(key);
            store.len()
        }
    }

    fn resolve_visible_record<'a>(
        &self,
        store: &'a FrameHistoryStore,
        visible_row: usize,
    ) -> Option<&'a DecodedFrameRecord> {
        if self.only_checksum_errors {
            let store_idx = *self.filtered_indices.get(visible_row)?;
            store.get_by_index(store_idx)
        } else {
            store.get_by_index(visible_row)
        }
    }

    fn find_visible_row_for_frame_id(
        &self,
        store: &FrameHistoryStore,
        frame_id: u64,
    ) -> Option<usize> {
        if self.only_checksum_errors {
            self.filtered_indices.iter().position(|&store_idx| {
                store
                    .get_by_index(store_idx)
                    .is_some_and(|rec| rec.frame_id == frame_id)
            })
        } else {
            store.iter().position(|rec| rec.frame_id == frame_id)
        }
    }
}

fn checksum_label(kind: ChecksumKind) -> &'static str {
    match kind {
        ChecksumKind::None => "无校验",
        ChecksumKind::Sum8 => "Sum8",
        ChecksumKind::Xor8 => "Xor8",
        ChecksumKind::Crc16ModbusLe => "CRC16-Modbus (LE)",
        ChecksumKind::Crc16ModbusBe => "CRC16-Modbus (BE)",
        ChecksumKind::Crc16CcittBe => "CRC16-CCITT (BE)",
    }
}

fn data_type_label(dt: FieldDataType) -> &'static str {
    match dt {
        FieldDataType::U8 => "U8",
        FieldDataType::I8 => "I8",
        FieldDataType::U16 => "U16",
        FieldDataType::I16 => "I16",
        FieldDataType::U32 => "U32",
        FieldDataType::I32 => "I32",
        FieldDataType::F32 => "F32",
        FieldDataType::F64 => "F64",
    }
}

fn endian_label(endian: ByteEndian) -> &'static str {
    match endian {
        ByteEndian::Big => "BE",
        ByteEndian::Little => "LE",
    }
}

fn field_role_label(role: FieldRole) -> &'static str {
    match role {
        FieldRole::NodeId => "节点ID",
        FieldRole::MsgType => "消息类型",
        FieldRole::Sequence => "序号",
        FieldRole::DeviceTimestampMs => "设备时间ms",
        FieldRole::PlotChannel => "绑波形曲线",
        FieldRole::Field => "普通字段",
    }
}

fn nowrap_label(ui: &mut egui::Ui, text: impl Into<egui::WidgetText>) -> egui::Response {
    ui.add(egui::Label::new(text).wrap_mode(egui::TextWrapMode::Extend))
}

#[allow(clippy::too_many_arguments)]
fn render_badge_pill(
    ui: &mut egui::Ui,
    text: &str,
    max_width: f32,
    fg: Color32,
    bg: Color32,
    border: Color32,
    corner_radius: CornerRadius,
    hover_text: impl Into<egui::WidgetText>,
) -> egui::Response {
    let font_id = egui::TextStyle::Small.resolve(ui.style());
    let mut display_text = text.to_owned();
    let max_text_w = (max_width - 14.0).max(32.0);
    let mut galley = ui
        .painter()
        .layout_no_wrap(display_text.clone(), font_id.clone(), fg);
    if galley.size().x > max_text_w {
        while display_text.chars().count() > 2 {
            display_text.pop();
            let candidate = format!("{display_text}…");
            let g = ui
                .painter()
                .layout_no_wrap(candidate.clone(), font_id.clone(), fg);
            if g.size().x <= max_text_w {
                galley = g;
                break;
            }
        }
    }
    let desired_size = Vec2::new(
        (galley.size().x + 12.0).min(max_width.max(44.0)),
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
        ui.painter()
            .with_clip_rect(rect.shrink2(Vec2::new(4.0, 0.0)))
            .galley(text_pos, galley, fg);
    }
    response.on_hover_text(hover_text)
}

#[cfg(test)]
#[derive(Default)]
struct InspectorLayoutProbe {
    top_controls: Vec<(&'static str, Rect)>,
    byte_chips: Vec<Rect>,
    rendered_row_range: Option<std::ops::Range<usize>>,
    err_filter_label: String,
}

#[cfg(test)]
impl InspectorLayoutProbe {
    fn record_top(&mut self, name: &'static str, rect: Rect) {
        self.top_controls.push((name, rect));
    }
}

/// Renders the protocol frame inspector panel and emits any user-triggered [`FrameInspectorAction`]s.
pub fn render_frame_inspector_panel(
    ui: &mut egui::Ui,
    state: &mut FrameInspectorState,
    store: &FrameHistoryStore,
    active_template: &ProtocolTemplate,
    selected_frame_id: Option<u64>,
    palette: &ThemePalette,
) -> Vec<FrameInspectorAction> {
    render_frame_inspector_panel_inner(
        ui,
        state,
        store,
        active_template,
        selected_frame_id,
        palette,
        #[cfg(test)]
        None,
    )
}

fn render_frame_inspector_panel_inner(
    ui: &mut egui::Ui,
    state: &mut FrameInspectorState,
    store: &FrameHistoryStore,
    active_template: &ProtocolTemplate,
    selected_frame_id: Option<u64>,
    palette: &ThemePalette,
    #[cfg(test)] mut probe: Option<&mut InspectorLayoutProbe>,
) -> Vec<FrameInspectorAction> {
    #[cfg(test)]
    if let Some(p) = probe.as_deref_mut() {
        p.top_controls.clear();
        p.byte_chips.clear();
        p.rendered_row_range = None;
        p.err_filter_label.clear();
    }
    let mut actions = Vec::new();
    let control_radius = CornerRadius::same(theme::CORNER_RADIUS);
    let panel_width = ui.available_width();

    // 1. Top compact control strip (zero nested `ui.horizontal` inside `horizontal_wrapped`)
    let total_count = store.len();
    let in_buf_err_count = store.in_buffer_checksum_error_count();
    let total_err_count = store.checksum_error_count();

    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
        ui.spacing_mut().button_padding = Vec2::new(8.0, 4.0);

        let badge_max_w = (panel_width * 0.42).clamp(110.0, 220.0);
        let tpl_hover = if active_template.description.is_empty() {
            format!("当前协议模板: {}", active_template.name)
        } else {
            format!(
                "当前协议模板: {}\n{}",
                active_template.name, active_template.description
            )
        };
        let badge_resp = render_badge_pill(
            ui,
            &active_template.name,
            badge_max_w,
            palette.accent,
            palette.info_surface_bg(),
            palette.accent,
            control_radius,
            tpl_hover,
        );
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.record_top("template_badge", badge_resp.rect);
        }
        #[cfg(not(test))]
        drop(badge_resp);

        // Filter: All (N)
        let all_active = !state.only_checksum_errors;
        let all_btn = egui::Button::new(RichText::new(format!("全部 ({total_count})")).color(
            if all_active {
                palette.accent_fg
            } else {
                palette.text_primary
            },
        ))
        .fill(if all_active {
            palette.accent
        } else {
            palette.bg_elevated
        })
        .stroke(Stroke::new(
            1.0,
            if all_active {
                palette.accent
            } else {
                palette.border
            },
        ))
        .corner_radius(control_radius);
        let all_resp = ui
            .add(all_btn)
            .on_hover_text("显示当前缓冲内的全部解码协议帧");
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.record_top("filter_all", all_resp.rect);
        }
        if all_resp.clicked() && state.only_checksum_errors {
            state.only_checksum_errors = false;
            state.last_scrolled_frame_id = None;
        }

        // Filter: Checksum Errors Only (M)
        let err_active = state.only_checksum_errors;
        let has_err = in_buf_err_count > 0;
        let err_fg = if err_active {
            if has_err {
                palette.alert_red
            } else {
                palette.accent_fg
            }
        } else if has_err {
            palette.alert_red
        } else {
            palette.text_muted
        };
        let err_fill = if err_active {
            if has_err {
                palette.error_surface_bg()
            } else {
                palette.accent
            }
        } else if has_err {
            palette.error_surface_bg()
        } else {
            palette.bg_elevated
        };
        let err_border = if err_active || has_err {
            if has_err {
                palette.alert_red
            } else {
                palette.accent
            }
        } else {
            palette.border
        };
        let err_btn_label = format!("仅校验错 ({in_buf_err_count})");
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.err_filter_label = err_btn_label.clone();
        }
        let err_btn = egui::Button::new(RichText::new(err_btn_label).color(err_fg))
            .fill(err_fill)
            .stroke(Stroke::new(1.0, err_border))
            .corner_radius(control_radius);
        let err_resp = ui.add(err_btn).on_hover_text(format!(
            "仅筛选校验失败的异常帧（当前缓冲 {in_buf_err_count} 条 / 历史累计 {total_err_count} 条）"
        ));
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.record_top("filter_err", err_resp.rect);
        }
        if err_resp.clicked() && !state.only_checksum_errors {
            state.only_checksum_errors = true;
            state.last_scrolled_frame_id = None;
        }

        // Template Editor Toggle
        let editor_btn = egui::Button::new(
            RichText::new(if state.editor_open {
                "收起模板"
            } else {
                "模板配置"
            })
            .color(if state.editor_open {
                palette.accent_fg
            } else {
                palette.text_primary
            }),
        )
        .fill(if state.editor_open {
            palette.accent
        } else {
            palette.bg_elevated
        })
        .stroke(Stroke::new(
            1.0,
            if state.editor_open {
                palette.accent
            } else {
                palette.border
            },
        ))
        .corner_radius(control_radius);
        let editor_resp = ui
            .add(editor_btn)
            .on_hover_text("展开或收起轻量自定义协议模板编辑器");
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.record_top("template_editor_toggle", editor_resp.rect);
        }
        if editor_resp.clicked() {
            state.editor_open = !state.editor_open;
            if state.editor_open {
                state.sync_from_template(active_template);
            }
        }

        // Import Template JSON
        let import_resp = ui
            .add(
                egui::Button::new(RichText::new("导入模板").color(palette.text_primary))
                    .fill(palette.bg_elevated)
                    .stroke(Stroke::new(1.0, palette.border))
                    .corner_radius(control_radius),
            )
            .on_hover_text("从 JSON 文件导入自定义协议模板并立即热切换解码器");
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.record_top("import_tpl", import_resp.rect);
        }
        if import_resp.clicked()
            && let Some(path) = rfd::FileDialog::new()
                .set_title("导入自定义协议模板 (JSON)")
                .add_filter("协议模板 JSON", &["json"])
                .pick_file()
        {
            actions.push(FrameInspectorAction::ImportTemplateJson(path));
        }

        // Export Template JSON
        let export_resp = ui
            .add(
                egui::Button::new(RichText::new("导出模板").color(palette.text_primary))
                    .fill(palette.bg_elevated)
                    .stroke(Stroke::new(1.0, palette.border))
                    .corner_radius(control_radius),
            )
            .on_hover_text("将当前协议模板导出为标准 JSON 文件以便团队共享");
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.record_top("export_tpl", export_resp.rect);
        }
        if export_resp.clicked()
            && let Some(path) = rfd::FileDialog::new()
                .set_title("导出当前协议模板 (JSON)")
                .set_file_name("baudcraft_template.json")
                .add_filter("协议模板 JSON", &["json"])
                .save_file()
        {
            actions.push(FrameInspectorAction::ExportTemplateJson(path));
        }

        // Clear frame history
        let clear_resp = ui
            .add_enabled(
                !store.is_empty(),
                egui::Button::new(RichText::new("清空").color(palette.text_primary))
                    .fill(palette.bg_elevated)
                    .stroke(Stroke::new(1.0, palette.border))
                    .corner_radius(control_radius),
            )
            .on_hover_text("清空当前协议帧历史列表");
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.record_top("clear_frames", clear_resp.rect);
        }
        if clear_resp.clicked() {
            actions.push(FrameInspectorAction::ClearFrames);
        }
    });

    ui.add_space(4.0);

    // 2. Optional inline lightweight protocol template editor
    if state.editor_open {
        let editor_max_h = (ui.available_height() * 0.56).clamp(130.0, 320.0);
        render_template_editor(
            ui,
            state,
            editor_max_h,
            control_radius,
            palette,
            &mut actions,
        );
        ui.add_space(6.0);
    }

    // 3. Middle virtual-scrolled frame list + Bottom deep diagnostic card
    let visible_count = state.collect_visible_indices(store);
    let selected_record = selected_frame_id.and_then(|fid| store.find_by_frame_id(fid));

    let remaining_h = ui.available_height().max(96.0);
    let list_height = if selected_record.is_some() {
        (remaining_h * 0.44).clamp(64.0, 220.0)
    } else {
        (remaining_h - 40.0).max(56.0)
    };

    // Determine whether an external selection change requires auto-scrolling the virtual list.
    let mut pending_scroll_offset: Option<f32> = None;
    if selected_frame_id != state.last_scrolled_frame_id {
        if let Some(fid) = selected_frame_id
            && let Some(row_idx) = state.find_visible_row_for_frame_id(store, fid)
        {
            let row_stride = FRAME_ROW_HEIGHT + FRAME_ROW_SPACING;
            #[allow(clippy::cast_precision_loss)]
            let target_y = (row_idx as f32 * row_stride - list_height * 0.35).max(0.0);
            pending_scroll_offset = Some(target_y);
        }
        state.last_scrolled_frame_id = selected_frame_id;
    }

    // Frame list container
    egui::Frame::new()
        .fill(palette.input_bg())
        .stroke(Stroke::new(1.0, palette.border))
        .corner_radius(control_radius)
        .inner_margin(egui::Margin::symmetric(6, 4))
        .show(ui, |ui| {
            ui.set_min_width((ui.available_width()).max(80.0));
            if visible_count == 0 {
                ui.allocate_ui_with_layout(
                    Vec2::new(ui.available_width().max(80.0), list_height),
                    egui::Layout::centered_and_justified(egui::Direction::TopDown),
                    |ui| {
                        let empty_msg = if store.is_empty() {
                            "暂无协议帧记录 — 切换至「自定义协议模板」并点击顶部「仿真模拟」体验无硬件协议调试与故障溯源"
                        } else {
                            "当前筛选条件下无校验错帧"
                        };
                        ui.label(RichText::new(empty_msg).small().color(palette.text_muted));
                    },
                );
            } else {
                // Set `item_spacing.y` BEFORE `show_rows` so `ScrollArea::show_rows` computes its
                // internal row stride identically to `FRAME_ROW_HEIGHT + FRAME_ROW_SPACING`.
                ui.spacing_mut().item_spacing.y = FRAME_ROW_SPACING;
                let mut scroll = egui::ScrollArea::vertical()
                    .id_salt("frame_inspector_virtual_list")
                    .max_height(list_height)
                    .min_scrolled_height(list_height.min(96.0))
                    .auto_shrink([false, false]);
                if let Some(offset) = pending_scroll_offset {
                    scroll = scroll.vertical_scroll_offset(offset);
                }

                scroll.show_rows(ui, FRAME_ROW_HEIGHT, visible_count, |ui, row_range| {
                    ui.spacing_mut().item_spacing.y = FRAME_ROW_SPACING;
                    #[cfg(test)]
                    if let Some(p) = probe.as_deref_mut() {
                        p.rendered_row_range = Some(row_range.clone());
                    }
                    let row_w = ui.available_width().max(64.0);
                    for visible_row in row_range {
                        let Some(record) = state.resolve_visible_record(store, visible_row) else {
                            continue;
                        };
                        let is_selected = selected_frame_id == Some(record.frame_id);
                        if render_virtual_frame_row(ui, record, row_w, is_selected, palette) {
                            state.last_scrolled_frame_id = Some(record.frame_id);
                            actions.push(FrameInspectorAction::SelectFrame(record.frame_id));
                        }
                    }
                });
            }
        });

    ui.add_space(6.0);

    // 4. Bottom selected-frame deep diagnostic card
    render_selected_frame_detail(
        ui,
        selected_record,
        control_radius,
        palette,
        #[cfg(test)]
        &mut probe,
    );

    actions
}

fn render_virtual_frame_row(
    ui: &mut egui::Ui,
    record: &DecodedFrameRecord,
    row_width: f32,
    is_selected: bool,
    palette: &ThemePalette,
) -> bool {
    let (rect, resp) =
        ui.allocate_exact_size(Vec2::new(row_width, FRAME_ROW_HEIGHT), egui::Sense::click());
    if ui.is_rect_visible(rect) {
        let is_bad_crc = record.checksum_ok == Some(false);
        let bg = if is_selected {
            palette.selection_bg
        } else if resp.hovered() {
            palette.bg_hovered
        } else if is_bad_crc {
            palette.error_surface_bg()
        } else {
            Color32::TRANSPARENT
        };
        let border = if is_selected {
            Stroke::new(1.0, palette.accent)
        } else if is_bad_crc {
            Stroke::new(1.0, palette.alert_red)
        } else {
            Stroke::NONE
        };
        ui.painter().rect(
            rect,
            CornerRadius::same(4),
            bg,
            border,
            egui::StrokeKind::Inside,
        );

        let painter = ui
            .painter()
            .with_clip_rect(rect.shrink2(Vec2::new(6.0, 1.0)));
        let cy = rect.center().y;
        let mut cursor_x = rect.left() + 6.0;
        let mono_font = egui::FontId::monospace(11.5);
        let small_font = egui::FontId::proportional(11.5);

        // Column 1: #seq or F#id
        let id_text = match record.seq {
            Some(seq) => format!("#{seq:<3}"),
            None => format!("F#{}", record.frame_id),
        };
        let id_color = if is_bad_crc {
            palette.alert_red
        } else {
            palette.accent
        };
        let id_galley = painter.layout_no_wrap(id_text, mono_font.clone(), id_color);
        painter.galley(
            Pos2::new(cursor_x, cy - id_galley.size().y * 0.5),
            id_galley.clone(),
            id_color,
        );
        cursor_x += id_galley.size().x.max(40.0) + 6.0;

        // Column 2: Checksum badge (`✓ CRC` / `✖ 校验错` / `—`)
        let (cs_text, cs_fg, cs_bg) = match record.checksum_ok {
            Some(true) => ("✓ CRC", palette.rx_green, palette.success_surface_bg()),
            Some(false) => ("✖ 校验错", palette.alert_red, palette.error_surface_bg()),
            None => ("—", palette.text_muted, palette.bg_elevated),
        };
        let cs_galley = painter.layout_no_wrap(cs_text.to_owned(), small_font.clone(), cs_fg);
        let badge_w = cs_galley.size().x + 8.0;
        let badge_h = (cs_galley.size().y + 2.0).min(FRAME_ROW_HEIGHT - 4.0);
        let badge_rect = Rect::from_min_size(
            Pos2::new(cursor_x, cy - badge_h * 0.5),
            Vec2::new(badge_w, badge_h),
        );
        painter.rect_filled(badge_rect, CornerRadius::same(4), cs_bg);
        painter.galley(
            Pos2::new(
                badge_rect.center().x - cs_galley.size().x * 0.5,
                badge_rect.center().y - cs_galley.size().y * 0.5,
            ),
            cs_galley,
            cs_fg,
        );
        cursor_x += badge_w + 8.0;

        // Column 3: Node, message type, and summary payload (strip duplicated leading `#seq · ` prefix)
        let summary = record.summary();
        let leading_prefix = match record.seq {
            Some(seq) => format!("#{seq} · "),
            None => format!("F#{} · ", record.frame_id),
        };
        let right_text = summary
            .strip_prefix(&leading_prefix)
            .unwrap_or(&summary)
            .to_owned();
        let avail_text_w = (rect.right() - 8.0 - cursor_x).max(0.0);
        if avail_text_w > 16.0 {
            let text_color = if is_bad_crc {
                palette.alert_red
            } else {
                palette.text_primary
            };
            let galley = painter.layout_no_wrap(right_text, mono_font, text_color);
            painter.galley(
                Pos2::new(cursor_x, cy - galley.size().y * 0.5),
                galley,
                text_color,
            );
        }
    }

    resp.clicked()
}

fn render_selected_frame_detail(
    ui: &mut egui::Ui,
    record: Option<&DecodedFrameRecord>,
    control_radius: CornerRadius,
    palette: &ThemePalette,
    #[cfg(test)] probe: &mut Option<&mut InspectorLayoutProbe>,
) {
    let Some(record) = record else {
        egui::Frame::new()
            .fill(palette.bg_elevated)
            .stroke(Stroke::new(1.0, palette.border))
            .corner_radius(control_radius)
            .inner_margin(egui::Margin::symmetric(10, 6))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width().max(80.0));
                ui.label(
                    RichText::new(
                        "点击上方帧列表或波形曲线上的任意采样点，查看原始字节分区与字段解码详情",
                    )
                    .small()
                    .color(palette.text_muted),
                );
            });
        return;
    };

    let detail_max_h = ui.available_height().max(96.0);
    egui::Frame::new()
        .fill(palette.bg_elevated)
        .stroke(Stroke::new(
            1.0,
            if record.checksum_ok == Some(false) {
                palette.alert_red
            } else {
                palette.border
            },
        ))
        .corner_radius(control_radius)
        .inner_margin(egui::Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width().max(80.0));
            egui::ScrollArea::vertical()
                .id_salt("frame_inspector_detail_scroll")
                .max_height((detail_max_h - 16.0).max(72.0))
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    // Header metadata strip
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(8.0, 3.0);
                        let title = match record.seq {
                            Some(seq) => format!("#{seq} (F#{})", record.frame_id),
                            None => format!("F#{}", record.frame_id),
                        };
                        nowrap_label(
                            ui,
                            RichText::new(title)
                                .strong()
                                .monospace()
                                .color(palette.accent),
                        );
                        if let Some(node) = record.node_id.as_deref().filter(|s| !s.is_empty()) {
                            nowrap_label(
                                ui,
                                RichText::new(format!("节点 {node}"))
                                    .small()
                                    .color(palette.text_primary),
                            );
                        }
                        if let Some(msg) = record.msg_type.as_deref().filter(|s| !s.is_empty()) {
                            nowrap_label(
                                ui,
                                RichText::new(msg)
                                    .small()
                                    .strong()
                                    .color(palette.text_primary),
                            );
                        }
                        nowrap_label(
                            ui,
                            RichText::new(format!(
                                "{} · {}B",
                                record.time_source.label(),
                                record.raw_bytes.len()
                            ))
                            .small()
                            .color(palette.text_muted),
                        );
                    });

                    // Checksum verification strip
                    if !record.checksum_detail.is_empty() || record.checksum_ok.is_some() {
                        ui.add_space(4.0);
                        let (cs_bg, cs_border, cs_fg, cs_prefix) = match record.checksum_ok {
                            Some(true) => (
                                palette.success_surface_bg(),
                                palette.rx_green,
                                palette.rx_green,
                                "✓ 校验通过",
                            ),
                            Some(false) => (
                                palette.error_surface_bg(),
                                palette.alert_red,
                                palette.alert_red,
                                "✖ 校验失败",
                            ),
                            None => (
                                palette.bg_panel,
                                palette.border,
                                palette.text_muted,
                                "无校验",
                            ),
                        };
                        egui::Frame::new()
                            .fill(cs_bg)
                            .stroke(Stroke::new(1.0, cs_border))
                            .corner_radius(CornerRadius::same(4))
                            .inner_margin(egui::Margin::symmetric(8, 3))
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width().max(64.0));
                                let text = if record.checksum_detail.is_empty() {
                                    cs_prefix.to_string()
                                } else {
                                    format!("{cs_prefix} · {}", record.checksum_detail)
                                };
                                ui.label(RichText::new(text).small().monospace().color(cs_fg));
                            });
                    }

                    // Partitioned raw Hex byte chips
                    ui.add_space(6.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(8.0, 2.0);
                        nowrap_label(
                            ui,
                            RichText::new("原始字节分区")
                                .small()
                                .strong()
                                .color(palette.text_primary),
                        );
                        nowrap_label(ui, RichText::new("■ 帧头").small().color(palette.accent));
                        nowrap_label(
                            ui,
                            RichText::new("■ 字段").small().color(palette.text_primary),
                        );
                        nowrap_label(
                            ui,
                            RichText::new("■ 校验").small().color(
                                if record.checksum_ok == Some(false) {
                                    palette.alert_red
                                } else {
                                    palette.rx_green
                                },
                            ),
                        );
                    });

                    ui.add_space(3.0);
                    let segments = classify_frame_bytes(record);
                    let chip_radius = CornerRadius::same(4);
                    let byte_font = egui::FontId::monospace(11.5);

                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(4.0, 4.0);
                        for (idx, (&byte, seg)) in
                            record.raw_bytes.iter().zip(segments.iter()).enumerate()
                        {
                            let (fill, fg, border, hover) = match seg {
                                ByteSegmentKind::Header => (
                                    palette.accent,
                                    palette.accent_fg,
                                    palette.accent,
                                    format!("偏移 +0x{idx:02X} ({idx}) · 帧头字节 (0x{byte:02X})"),
                                ),
                                ByteSegmentKind::Field { name } => (
                                    palette.info_surface_bg(),
                                    palette.text_primary,
                                    palette.accent,
                                    format!("偏移 +0x{idx:02X} ({idx}) · {name} (0x{byte:02X})"),
                                ),
                                ByteSegmentKind::Checksum { ok: Some(true) } => (
                                    palette.success_surface_bg(),
                                    palette.rx_green,
                                    palette.rx_green,
                                    format!("偏移 +0x{idx:02X} ({idx}) · 校验尾字节 (通过)"),
                                ),
                                ByteSegmentKind::Checksum { ok: Some(false) } => (
                                    palette.error_surface_bg(),
                                    palette.alert_red,
                                    palette.alert_red,
                                    format!("偏移 +0x{idx:02X} ({idx}) · 校验尾字节 (校验失败)"),
                                ),
                                ByteSegmentKind::Checksum { ok: None } => (
                                    palette.bg_panel,
                                    palette.text_muted,
                                    palette.border,
                                    format!("偏移 +0x{idx:02X} ({idx}) · 校验字节"),
                                ),
                                ByteSegmentKind::Unmapped => (
                                    palette.bg_panel,
                                    palette.text_muted,
                                    palette.border,
                                    format!(
                                        "偏移 +0x{idx:02X} ({idx}) · 未映射载荷 (0x{byte:02X})"
                                    ),
                                ),
                            };

                            let hex_text = format!("{byte:02X}");
                            let galley =
                                ui.painter().layout_no_wrap(hex_text, byte_font.clone(), fg);
                            let chip_size = Vec2::new(
                                (galley.size().x + 8.0).max(24.0),
                                (galley.size().y + 4.0).max(20.0),
                            );
                            let (chip_rect, chip_resp) =
                                ui.allocate_exact_size(chip_size, egui::Sense::hover());
                            if ui.is_rect_visible(chip_rect) {
                                ui.painter().rect(
                                    chip_rect,
                                    chip_radius,
                                    fill,
                                    Stroke::new(1.0, border),
                                    egui::StrokeKind::Inside,
                                );
                                let pos = Pos2::new(
                                    chip_rect.center().x - galley.size().x * 0.5,
                                    chip_rect.center().y - galley.size().y * 0.5,
                                );
                                ui.painter().galley(pos, galley, fg);
                            }
                            #[cfg(test)]
                            if let Some(p) = probe.as_deref_mut() {
                                p.byte_chips.push(chip_rect);
                            }
                            drop(chip_resp.on_hover_text(hover));
                        }
                    });

                    // Per-field decoded table
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new("字段解码表")
                            .small()
                            .strong()
                            .color(palette.text_primary),
                    );
                    ui.add_space(2.0);
                    if record.fields.is_empty() {
                        ui.label(
                            RichText::new("本帧无匹配解码字段（校验失败或未匹配条件字段）")
                                .small()
                                .color(palette.text_muted),
                        );
                    } else {
                        egui::Grid::new("frame_inspector_decoded_fields_grid")
                            .striped(true)
                            .spacing(Vec2::new(10.0, 3.0))
                            .show(ui, |ui| {
                                for heading in
                                    ["字段名", "偏移/字节", "原始值", "物理值", "单位", "绑曲线"]
                                {
                                    ui.label(
                                        RichText::new(heading)
                                            .small()
                                            .strong()
                                            .color(palette.text_muted),
                                    );
                                }
                                ui.end_row();

                                for field in &record.fields {
                                    ui.label(
                                        RichText::new(&field.name)
                                            .small()
                                            .color(palette.text_primary),
                                    );
                                    ui.label(
                                        RichText::new(format!(
                                            "+0x{:02X} ({}B)",
                                            field.offset, field.byte_len
                                        ))
                                        .small()
                                        .monospace()
                                        .color(palette.text_muted),
                                    );
                                    ui.label(
                                        RichText::new(&field.raw_display)
                                            .small()
                                            .monospace()
                                            .color(palette.text_muted),
                                    );
                                    ui.label(
                                        RichText::new(&field.value_display)
                                            .small()
                                            .strong()
                                            .monospace()
                                            .color(if field.plotted {
                                                palette.accent
                                            } else {
                                                palette.text_primary
                                            }),
                                    );
                                    ui.label(
                                        RichText::new(if field.unit.is_empty() {
                                            "—"
                                        } else {
                                            field.unit.as_str()
                                        })
                                        .small()
                                        .color(palette.text_muted),
                                    );
                                    ui.label(
                                        RichText::new(if field.plotted {
                                            "📈 曲线"
                                        } else {
                                            "—"
                                        })
                                        .small()
                                        .color(
                                            if field.plotted {
                                                palette.rx_green
                                            } else {
                                                palette.text_muted
                                            },
                                        ),
                                    );
                                    ui.end_row();
                                }
                            });
                    }
                });
        });
}

fn render_template_editor(
    ui: &mut egui::Ui,
    state: &mut FrameInspectorState,
    max_height: f32,
    control_radius: CornerRadius,
    palette: &ThemePalette,
    actions: &mut Vec<FrameInspectorAction>,
) {
    let header_hex_valid = !state.draft_header_hex.trim().is_empty()
        && validate_and_parse_hex(state.draft_header_hex.trim()).is_ok();

    egui::Frame::new()
        .fill(palette.bg_elevated)
        .stroke(Stroke::new(1.0, palette.accent))
        .corner_radius(control_radius)
        .inner_margin(egui::Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width().max(80.0));
            egui::ScrollArea::vertical()
                .id_salt("frame_inspector_template_editor_scroll")
                .max_height(max_height)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.label(
                        RichText::new("自定义协议模板配置")
                            .strong()
                            .color(palette.text_primary),
                    );
                    ui.add_space(4.0);

                    // Row 1: Name + Header Hex
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                        nowrap_label(ui, RichText::new("名称").small().color(palette.text_muted));
                        ui.add(
                            egui::TextEdit::singleline(&mut state.draft_name)
                                .desired_width(150.0)
                                .hint_text("模板名称"),
                        );
                        nowrap_label(
                            ui,
                            RichText::new("帧头Hex").small().color(palette.text_muted),
                        );
                        let hdr_stroke = if header_hex_valid {
                            Stroke::new(1.0, palette.border)
                        } else {
                            Stroke::new(1.5, palette.alert_red)
                        };
                        egui::Frame::new()
                            .fill(palette.input_bg())
                            .stroke(hdr_stroke)
                            .corner_radius(CornerRadius::same(4))
                            .inner_margin(egui::Margin::symmetric(6, 2))
                            .show(ui, |ui| {
                                ui.add(
                                    egui::TextEdit::singleline(&mut state.draft_header_hex)
                                        .desired_width(84.0)
                                        .frame(egui::Frame::NONE)
                                        .hint_text("01 / AA 55"),
                                );
                            });
                    });

                    ui.add_space(4.0);

                    // Row 2: Length mode + parameters
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                        nowrap_label(
                            ui,
                            RichText::new("长度模式").small().color(palette.text_muted),
                        );
                        egui::ComboBox::from_id_salt("tpl_editor_len_mode")
                            .selected_text(if state.draft_length_is_fixed {
                                "固定长度"
                            } else {
                                "动态长度字段"
                            })
                            .width(96.0)
                            .show_ui(ui, |ui| {
                                ui.selectable_value(
                                    &mut state.draft_length_is_fixed,
                                    true,
                                    "固定长度",
                                );
                                ui.selectable_value(
                                    &mut state.draft_length_is_fixed,
                                    false,
                                    "动态长度字段",
                                );
                            });

                        if state.draft_length_is_fixed {
                            nowrap_label(
                                ui,
                                RichText::new("总字节").small().color(palette.text_muted),
                            );
                            ui.add(
                                egui::DragValue::new(&mut state.draft_fixed_total_bytes)
                                    .range(1..=4096),
                            );
                        } else {
                            nowrap_label(
                                ui,
                                RichText::new("偏移").small().color(palette.text_muted),
                            );
                            ui.add(egui::DragValue::new(&mut state.draft_len_offset).range(0..=64));

                            egui::ComboBox::from_id_salt("tpl_editor_len_width")
                                .selected_text(match state.draft_len_width {
                                    LengthFieldWidth::U8 => "U8",
                                    LengthFieldWidth::U16 => "U16",
                                })
                                .width(48.0)
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(
                                        &mut state.draft_len_width,
                                        LengthFieldWidth::U8,
                                        "U8",
                                    );
                                    ui.selectable_value(
                                        &mut state.draft_len_width,
                                        LengthFieldWidth::U16,
                                        "U16",
                                    );
                                });

                            egui::ComboBox::from_id_salt("tpl_editor_len_endian")
                                .selected_text(endian_label(state.draft_len_endian))
                                .width(44.0)
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(
                                        &mut state.draft_len_endian,
                                        ByteEndian::Big,
                                        "BE",
                                    );
                                    ui.selectable_value(
                                        &mut state.draft_len_endian,
                                        ByteEndian::Little,
                                        "LE",
                                    );
                                });

                            nowrap_label(
                                ui,
                                RichText::new("附加").small().color(palette.text_muted),
                            );
                            ui.add(
                                egui::DragValue::new(&mut state.draft_len_extra_bytes)
                                    .range(1..=256),
                            );

                            nowrap_label(
                                ui,
                                RichText::new("最大载荷").small().color(palette.text_muted),
                            );
                            ui.add(
                                egui::DragValue::new(&mut state.draft_len_max_payload)
                                    .range(0..=4096),
                            );
                        }
                    });

                    ui.add_space(4.0);

                    // Row 3: Checksum + Sequence modulus
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                        nowrap_label(ui, RichText::new("校验").small().color(palette.text_muted));
                        egui::ComboBox::from_id_salt("tpl_editor_checksum")
                            .selected_text(checksum_label(state.draft_checksum))
                            .width(136.0)
                            .show_ui(ui, |ui| {
                                for kind in [
                                    ChecksumKind::None,
                                    ChecksumKind::Sum8,
                                    ChecksumKind::Xor8,
                                    ChecksumKind::Crc16ModbusLe,
                                    ChecksumKind::Crc16ModbusBe,
                                    ChecksumKind::Crc16CcittBe,
                                ] {
                                    ui.selectable_value(
                                        &mut state.draft_checksum,
                                        kind,
                                        checksum_label(kind),
                                    );
                                }
                            });

                        nowrap_label(
                            ui,
                            RichText::new("序号模数").small().color(palette.text_muted),
                        );
                        ui.add(
                            egui::TextEdit::singleline(&mut state.draft_seq_modulus_input)
                                .desired_width(60.0)
                                .hint_text("如 256"),
                        );
                    });

                    ui.add_space(6.0);

                    // Fields list header + Add button
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                        nowrap_label(
                            ui,
                            RichText::new(format!("字段列表 ({})", state.draft_fields.len()))
                                .small()
                                .strong()
                                .color(palette.text_primary),
                        );
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new("+ 添加字段").small().color(palette.accent),
                                )
                                .fill(palette.info_surface_bg())
                                .stroke(Stroke::new(1.0, palette.accent))
                                .corner_radius(CornerRadius::same(4)),
                            )
                            .clicked()
                        {
                            let next_idx = state.draft_fields.len();
                            state
                                .draft_fields
                                .push(DraftTemplateField::new_default(next_idx));
                        }
                    });

                    ui.add_space(4.0);

                    let mut remove_idx: Option<usize> = None;
                    for (idx, field) in state.draft_fields.iter_mut().enumerate() {
                        egui::Frame::new()
                            .fill(palette.bg_panel)
                            .stroke(Stroke::new(1.0, palette.border))
                            .corner_radius(CornerRadius::same(4))
                            .inner_margin(egui::Margin::symmetric(6, 4))
                            .show(ui, |ui| {
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = Vec2::new(5.0, 3.0);
                                    ui.add(
                                        egui::TextEdit::singleline(&mut field.name)
                                            .desired_width(92.0)
                                            .hint_text("字段名"),
                                    );
                                    nowrap_label(
                                        ui,
                                        RichText::new("偏").small().color(palette.text_muted),
                                    );
                                    ui.add(egui::DragValue::new(&mut field.offset).range(0..=4095));
                                    egui::ComboBox::from_id_salt(("tpl_f_dt", idx))
                                        .selected_text(data_type_label(field.data_type))
                                        .width(46.0)
                                        .show_ui(ui, |ui| {
                                            for dt in [
                                                FieldDataType::U8,
                                                FieldDataType::I8,
                                                FieldDataType::U16,
                                                FieldDataType::I16,
                                                FieldDataType::U32,
                                                FieldDataType::I32,
                                                FieldDataType::F32,
                                                FieldDataType::F64,
                                            ] {
                                                ui.selectable_value(
                                                    &mut field.data_type,
                                                    dt,
                                                    data_type_label(dt),
                                                );
                                            }
                                        });
                                    egui::ComboBox::from_id_salt(("tpl_f_end", idx))
                                        .selected_text(endian_label(field.endian))
                                        .width(42.0)
                                        .show_ui(ui, |ui| {
                                            ui.selectable_value(
                                                &mut field.endian,
                                                ByteEndian::Big,
                                                "BE",
                                            );
                                            ui.selectable_value(
                                                &mut field.endian,
                                                ByteEndian::Little,
                                                "LE",
                                            );
                                        });
                                    nowrap_label(
                                        ui,
                                        RichText::new("×").small().color(palette.text_muted),
                                    );
                                    ui.add(
                                        egui::TextEdit::singleline(&mut field.scale_input)
                                            .desired_width(44.0)
                                            .hint_text("缩放"),
                                    );
                                    nowrap_label(
                                        ui,
                                        RichText::new("+").small().color(palette.text_muted),
                                    );
                                    ui.add(
                                        egui::TextEdit::singleline(&mut field.bias_input)
                                            .desired_width(44.0)
                                            .hint_text("偏置"),
                                    )
                                    .on_hover_text(
                                        "物理量线性偏置 (+bias)，物理值 = 原始值 × 缩放 + 偏置",
                                    );
                                    ui.add(
                                        egui::TextEdit::singleline(&mut field.unit)
                                            .desired_width(40.0)
                                            .hint_text("单位"),
                                    );
                                    egui::ComboBox::from_id_salt(("tpl_f_role", idx))
                                        .selected_text(field_role_label(field.role))
                                        .width(78.0)
                                        .show_ui(ui, |ui| {
                                            for role in [
                                                FieldRole::NodeId,
                                                FieldRole::MsgType,
                                                FieldRole::Sequence,
                                                FieldRole::DeviceTimestampMs,
                                                FieldRole::PlotChannel,
                                                FieldRole::Field,
                                            ] {
                                                ui.selectable_value(
                                                    &mut field.role,
                                                    role,
                                                    field_role_label(role),
                                                );
                                            }
                                        });
                                    ui.add(
                                        egui::TextEdit::singleline(&mut field.cond_input)
                                            .desired_width(64.0)
                                            .hint_text("条件 3=0x03"),
                                    );
                                    if ui
                                        .add(
                                            egui::Button::new(
                                                RichText::new("删")
                                                    .small()
                                                    .color(palette.alert_red),
                                            )
                                            .fill(palette.error_surface_bg())
                                            .stroke(Stroke::new(1.0, palette.alert_red))
                                            .corner_radius(CornerRadius::same(4)),
                                        )
                                        .on_hover_text("删除此字段")
                                        .clicked()
                                    {
                                        remove_idx = Some(idx);
                                    }
                                });
                            });
                        ui.add_space(2.0);
                    }
                    if let Some(idx) = remove_idx {
                        state.draft_fields.remove(idx);
                    }

                    if let Some(ref err) = state.draft_error {
                        ui.add_space(4.0);
                        egui::Frame::new()
                            .fill(palette.error_surface_bg())
                            .stroke(Stroke::new(1.0, palette.alert_red))
                            .corner_radius(CornerRadius::same(4))
                            .inner_margin(egui::Margin::symmetric(8, 4))
                            .show(ui, |ui| {
                                ui.label(RichText::new(err).small().color(palette.alert_red));
                            });
                    }

                    ui.add_space(6.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new("应用模板").strong().color(palette.accent_fg),
                                )
                                .fill(palette.accent)
                                .stroke(Stroke::NONE)
                                .corner_radius(control_radius),
                            )
                            .on_hover_text("校验模板配置并立即热切换当前协议解码器")
                            .clicked()
                            && let Ok(tpl) = state.build_validated_template()
                        {
                            actions.push(FrameInspectorAction::ApplyTemplate(tpl));
                        }

                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new("恢复默认示例模板").color(palette.text_primary),
                                )
                                .fill(palette.bg_panel)
                                .stroke(Stroke::new(1.0, palette.border))
                                .corner_radius(control_radius),
                            )
                            .on_hover_text("恢复内置通用二进制帧示例协议模板")
                            .clicked()
                        {
                            actions.push(FrameInspectorAction::ResetBuiltinDefaultTemplate);
                        }
                    });
                });
        });
}

#[cfg(test)]
mod tests {
    use baudcraft_core::{DecodedEvent, DecodedField, ProtocolCodec, ReplayRecord, TimeSource};
    use baudcraft_protocols::{
        FaultInjection, TemplateCodec, TemplateEncodeInput, encode_template_frame,
    };

    use super::*;
    use crate::theme::ThemeMode;

    fn build_generic_demo_store() -> FrameHistoryStore {
        let mut store = FrameHistoryStore::default();
        let tpl = ProtocolTemplate::generic_binary_example();
        let mut codec = TemplateCodec::generic_binary_example();
        let mut events = Vec::new();
        for seq in 1u64..=38 {
            if seq == 13 {
                continue;
            }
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
            .expect("encode generic demo frame");
            let rec = ReplayRecord {
                offset_ns: (seq - 1) * 150_000_000,
                data: encoded.wire_bytes,
                source: None,
            };
            events.clear();
            codec.decode(&rec.data, rec.offset_ns, &mut events);
            for ev in events.drain(..) {
                if let DecodedEvent::StructuredFrame(frame) = ev {
                    store.push(*frame);
                }
            }
        }
        store
    }

    #[test]
    fn test_classify_frame_bytes_partitions_header_fields_checksum_and_guards_bounds() {
        let rec = DecodedFrameRecord {
            frame_id: 1,
            host_rx_ns: 0,
            device_ts_ns: None,
            time_source: TimeSource::HostRx,
            seq: Some(23),
            seq_modulus: Some(256),
            node_id: Some("0x01".to_string()),
            msg_type: Some("READ_SAMPLE".to_string()),
            checksum_ok: Some(true),
            checksum_detail: "CRC16-Modbus OK".to_string(),
            raw_bytes: vec![0x01, 0x01, 0x17, 0x03, 0x02, 0x09, 0x9C, 0xAA, 0x55],
            header_len: 1,
            checksum_len: 2,
            fields: vec![
                DecodedField {
                    name: "节点地址".to_string(),
                    offset: 1,
                    byte_len: 1,
                    raw_display: "0x01".to_string(),
                    value_display: "1".to_string(),
                    unit: String::new(),
                    numeric_value: Some(1.0),
                    plotted: false,
                },
                DecodedField {
                    name: "粮温".to_string(),
                    offset: 5,
                    byte_len: 2,
                    raw_display: "2460".to_string(),
                    value_display: "24.60".to_string(),
                    unit: "°C".to_string(),
                    numeric_value: Some(24.6),
                    plotted: true,
                },
                // Out-of-bounds field must be clamped cleanly without panic
                DecodedField {
                    name: "越界测试".to_string(),
                    offset: 50,
                    byte_len: 4,
                    raw_display: "0".to_string(),
                    value_display: "0".to_string(),
                    unit: String::new(),
                    numeric_value: None,
                    plotted: false,
                },
            ],
            plot_channel_names: vec!["粮温".to_string()],
            plot_values: vec![24.6],
        };

        let segs = classify_frame_bytes(&rec);
        assert_eq!(segs.len(), 9);
        assert_eq!(segs[0], ByteSegmentKind::Header);
        assert_eq!(
            segs[1],
            ByteSegmentKind::Field {
                name: "节点地址".to_string()
            }
        );
        assert_eq!(segs[2], ByteSegmentKind::Unmapped);
        assert_eq!(segs[3], ByteSegmentKind::Unmapped);
        assert_eq!(segs[4], ByteSegmentKind::Unmapped);
        assert_eq!(
            segs[5],
            ByteSegmentKind::Field {
                name: "粮温".to_string()
            }
        );
        assert_eq!(
            segs[6],
            ByteSegmentKind::Field {
                name: "粮温".to_string()
            }
        );
        assert_eq!(segs[7], ByteSegmentKind::Checksum { ok: Some(true) });
        assert_eq!(segs[8], ByteSegmentKind::Checksum { ok: Some(true) });

        // Empty raw_bytes & oversized header/checksum never panic
        let mut short_rec = rec;
        short_rec.raw_bytes.clear();
        short_rec.header_len = 8;
        short_rec.checksum_len = 4;
        assert!(classify_frame_bytes(&short_rec).is_empty());
    }

    #[test]
    fn test_only_checksum_errors_filter_isolates_bad_crc_frame_24() {
        let store = build_generic_demo_store();
        assert_eq!(store.len(), 37);
        assert_eq!(store.checksum_error_count(), 1);

        let mut state = FrameInspectorState::default();
        assert_eq!(state.collect_visible_indices(&store), 37);

        state.only_checksum_errors = true;
        assert_eq!(state.collect_visible_indices(&store), 1);
        let only_rec = state
            .resolve_visible_record(&store, 0)
            .expect("must return bad CRC frame #24");
        assert_eq!(only_rec.seq, Some(24));
        assert_eq!(only_rec.checksum_ok, Some(false));

        // Cache key must be populated and reused on steady-state polls without re-scanning
        assert_eq!(
            state.filtered_cache_key,
            Some((store.total_frames_seen(), store.len(), true))
        );
        let cached_ptr = state.filtered_indices.as_ptr();
        assert_eq!(state.collect_visible_indices(&store), 1);
        assert_eq!(state.filtered_indices.as_ptr(), cached_ptr);

        // Ring-buffer eviction at constant `len()` still increments `total_frames_seen()` and
        // invalidates the cached filter indices cleanly.
        let mut ring = FrameHistoryStore::new(2);
        let mut rec1 = only_rec.clone();
        rec1.frame_id = 1;
        rec1.checksum_ok = Some(false);
        let mut rec2 = only_rec.clone();
        rec2.frame_id = 2;
        rec2.checksum_ok = Some(true);
        let mut rec3 = only_rec.clone();
        rec3.frame_id = 3;
        rec3.checksum_ok = Some(false);
        ring.push(rec1);
        ring.push(rec2);

        let mut ring_state = FrameInspectorState {
            only_checksum_errors: true,
            ..FrameInspectorState::default()
        };
        assert_eq!(ring_state.collect_visible_indices(&ring), 1);
        assert_eq!(ring_state.filtered_indices, vec![0]);

        // Pushing rec3 evicts rec1 (len stays 2, total_frames_seen becomes 3); bad CRC moves to idx 1
        ring.push(rec3);
        assert_eq!(ring.len(), 2);
        assert_eq!(ring.total_frames_seen(), 3);
        assert_eq!(ring_state.collect_visible_indices(&ring), 1);
        assert_eq!(ring_state.filtered_indices, vec![1]);

        ring_state.on_frames_cleared();
        assert_eq!(ring_state.filtered_cache_key, None);
        assert!(ring_state.filtered_indices.is_empty());
    }

    #[test]
    fn test_template_editor_draft_roundtrip_and_validation_guards() {
        let builtin = ProtocolTemplate::generic_binary_example();
        let mut state = FrameInspectorState::from_template(&builtin);
        let built = state
            .build_validated_template()
            .expect("built-in generic example draft must validate cleanly");
        assert_eq!(built, builtin);

        // Invalid header hex preserves user input without mutating and reports error
        state.draft_header_hex = "ZZ".to_string();
        assert!(state.build_validated_template().is_err());
        assert_eq!(state.draft_header_hex, "ZZ");
        assert!(state.draft_error.is_some());

        // Invalid condition format reports error
        state.sync_from_template(&builtin);
        state.draft_fields[3].cond_input = "bad_cond".to_string();
        assert!(state.build_validated_template().is_err());
        assert_eq!(state.draft_fields[3].cond_input, "bad_cond");

        // Valid custom condition & scale
        assert_eq!(parse_when_byte_eq(""), Ok(None));
        assert_eq!(parse_when_byte_eq("3=0x03"), Ok(Some((3, 0x03))));
        assert_eq!(parse_when_byte_eq("4=13"), Ok(Some((4, 13))));
    }

    #[test]
    fn test_frame_inspector_dual_theme_headless_zero_overflow_across_widths() {
        let store = build_generic_demo_store();
        let tpl = ProtocolTemplate::generic_binary_example();
        let frame23_id = store
            .iter()
            .find(|r| r.seq == Some(23))
            .expect("#23")
            .frame_id;
        let frame24_id = store
            .iter()
            .find(|r| r.seq == Some(24))
            .expect("#24")
            .frame_id;

        let empty_store = FrameHistoryStore::default();
        let scenarios: &[(&str, &FrameHistoryStore, Option<u64>, bool)] = &[
            ("empty_closed", &empty_store, None, false),
            ("generic_select_23", &store, Some(frame23_id), false),
            ("generic_select_24_bad_crc", &store, Some(frame24_id), false),
            ("generic_editor_open", &store, Some(frame23_id), true),
        ];

        for mode in [ThemeMode::Light, ThemeMode::Dark] {
            for width in [430.0_f32, 640.0_f32, 1280.0_f32] {
                for &(label, active_store, selected, editor_open) in scenarios {
                    let ctx = egui::Context::default();
                    theme::install_fonts_and_theme(&ctx, mode);
                    let palette = ThemePalette::for_mode(mode);

                    let mut state = FrameInspectorState::from_template(&tpl);
                    state.editor_open = editor_open;

                    let screen_rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(width, 520.0));
                    let mut probe = InspectorLayoutProbe::default();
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
                                        .inner_margin(egui::Margin::same(10)),
                                )
                                .show(ui, |ui| {
                                    let actions = render_frame_inspector_panel_inner(
                                        ui,
                                        &mut state,
                                        active_store,
                                        &tpl,
                                        selected,
                                        &palette,
                                        Some(&mut probe),
                                    );
                                    assert!(actions.is_empty());
                                });
                        },
                    );
                    out.textures_delta.clear();

                    // All top controls must stay strictly inside screen_rect with zero overlap
                    for (name, rect) in &probe.top_controls {
                        assert!(
                            rect.left() >= screen_rect.left() - 0.5
                                && rect.right() <= screen_rect.right() + 0.5,
                            "{mode:?} w={width} {label}: top control '{name}' overflowed screen_rect: rect={rect:?}, screen={screen_rect:?}"
                        );
                    }
                    for i in 0..probe.top_controls.len() {
                        for j in (i + 1)..probe.top_controls.len() {
                            let (na, ra) = probe.top_controls[i];
                            let (nb, rb) = probe.top_controls[j];
                            assert!(
                                !ra.intersects(rb),
                                "{mode:?} w={width} {label}: top controls '{na}' ({ra:?}) and '{nb}' ({rb:?}) overlap"
                            );
                        }
                    }

                    // All byte chips (when a frame is selected) must stay inside screen_rect with zero overlap
                    if selected.is_some() {
                        assert!(
                            !probe.byte_chips.is_empty(),
                            "{mode:?} w={width} {label}: expected partitioned byte chips"
                        );
                        for (idx, rect) in probe.byte_chips.iter().enumerate() {
                            assert!(
                                rect.left() >= screen_rect.left() - 0.5
                                    && rect.right() <= screen_rect.right() + 0.5,
                                "{mode:?} w={width} {label}: byte chip #{idx} overflowed screen_rect: rect={rect:?}"
                            );
                        }
                        for i in 0..probe.byte_chips.len() {
                            for j in (i + 1)..probe.byte_chips.len() {
                                assert!(
                                    !probe.byte_chips[i].intersects(probe.byte_chips[j]),
                                    "{mode:?} w={width} {label}: byte chips {i} and {j} overlap"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn test_virtual_scroll_auto_locates_row_799_in_1200_frame_store_without_stride_drift() {
        let mut store = FrameHistoryStore::new(2_000);
        for id in 1..=1_200u64 {
            store.push(DecodedFrameRecord {
                frame_id: id,
                host_rx_ns: id * 10_000_000,
                device_ts_ns: None,
                time_source: TimeSource::HostRx,
                seq: Some(id % 256),
                seq_modulus: Some(256),
                node_id: Some("0x01".to_string()),
                msg_type: Some("READ_SAMPLE".to_string()),
                checksum_ok: Some(true),
                checksum_detail: "CRC16-Modbus OK".to_string(),
                raw_bytes: vec![0x01, 0x01, (id % 256) as u8, 0x03, 0x00, 0xAA, 0x55],
                header_len: 1,
                checksum_len: 2,
                fields: Vec::new(),
                plot_channel_names: Vec::new(),
                plot_values: Vec::new(),
            });
        }

        let tpl = ProtocolTemplate::generic_binary_example();
        let mut state = FrameInspectorState::from_template(&tpl);
        let ctx = egui::Context::default();
        theme::install_fonts_and_theme(&ctx, ThemeMode::Light);
        let palette = ThemePalette::for_mode(ThemeMode::Light);
        let screen_rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 520.0));

        let mut probe = InspectorLayoutProbe::default();
        // Run 2 frames (frame 1 applies vertical_scroll_offset; frame 2 verifies settled viewport)
        for frame_idx in 0..2 {
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen_rect),
                    time: Some(frame_idx as f64 * 0.016),
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        let _ = render_frame_inspector_panel_inner(
                            ui,
                            &mut state,
                            &store,
                            &tpl,
                            Some(800),
                            &palette,
                            Some(&mut probe),
                        );
                    });
                },
            );
            out.textures_delta.clear();
        }

        let range = probe
            .rendered_row_range
            .expect("virtual scroll must render a visible row range");
        assert!(
            range.contains(&799),
            "selecting frame_id=800 (row 799) in 1,200-frame store must scroll row 799 into view without stride drift, got visible row_range={range:?}"
        );
    }

    #[test]
    fn test_template_editor_bias_roundtrip_and_invalid_bias_validation() {
        let mut tpl = ProtocolTemplate::generic_binary_example();
        let plot_idx = tpl
            .fields
            .iter()
            .position(|f| f.role == FieldRole::PlotChannel)
            .expect("generic binary template must have a plot channel");
        tpl.fields[plot_idx].bias = -40.5;

        let mut state = FrameInspectorState::from_template(&tpl);
        assert_eq!(state.draft_fields[plot_idx].bias_input, "-40.5");

        // Update bias in draft -> validates and round-trips cleanly
        state.draft_fields[plot_idx].bias_input = "-273.15".to_string();
        let built = state
            .build_validated_template()
            .expect("valid finite bias must roundtrip");
        assert!((built.fields[plot_idx].bias - (-273.15)).abs() < 1e-12);
        assert!(state.draft_error.is_none());

        // Invalid / non-finite bias inputs must be rejected with clear Chinese errors without mutating user input
        for bad_bias in ["abc", "NaN", "inf", "-inf", ""] {
            state.draft_fields[plot_idx].bias_input = bad_bias.to_string();
            let err = state
                .build_validated_template()
                .expect_err(&format!("bias '{bad_bias}' must be rejected"));
            assert!(
                err.contains("偏置"),
                "expected Chinese bias validation error for '{bad_bias}', got: {err}"
            );
            assert_eq!(
                state.draft_fields[plot_idx].bias_input, bad_bias,
                "invalid bias input must not be mutated"
            );
        }
    }

    #[test]
    fn test_only_checksum_errors_button_tracks_in_buffer_count_after_eviction() {
        let mut store = FrameHistoryStore::new(3);
        let make_rec = |fid: u64, ok: bool| DecodedFrameRecord {
            frame_id: fid,
            host_rx_ns: fid * 10_000_000,
            device_ts_ns: None,
            time_source: TimeSource::HostRx,
            seq: Some(fid),
            seq_modulus: Some(256),
            node_id: Some("0x01".to_string()),
            msg_type: Some("SAMPLE".to_string()),
            checksum_ok: Some(ok),
            checksum_detail: if ok {
                "OK".to_string()
            } else {
                "CRC mismatch".to_string()
            },
            raw_bytes: vec![0xAA, 0x55, fid as u8],
            header_len: 2,
            checksum_len: 1,
            fields: Vec::new(),
            plot_channel_names: Vec::new(),
            plot_values: Vec::new(),
        };

        // Buffer capacity 3: push 1 bad-CRC frame (#1) + 2 good frames (#2, #3)
        store.push(make_rec(1, false));
        store.push(make_rec(2, true));
        store.push(make_rec(3, true));
        assert_eq!(store.checksum_error_count(), 1);
        assert_eq!(store.in_buffer_checksum_error_count(), 1);

        let tpl = ProtocolTemplate::generic_binary_example();
        let mut state = FrameInspectorState::from_template(&tpl);
        let ctx = egui::Context::default();
        theme::install_fonts_and_theme(&ctx, ThemeMode::Light);
        let palette = ThemePalette::for_mode(ThemeMode::Light);
        let screen_rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 420.0));

        let mut probe = InspectorLayoutProbe::default();
        let mut out1 = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen_rect),
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let _ = render_frame_inspector_panel_inner(
                        ui,
                        &mut state,
                        &store,
                        &tpl,
                        None,
                        &palette,
                        Some(&mut probe),
                    );
                });
            },
        );
        out1.textures_delta.clear();
        assert_eq!(probe.err_filter_label, "仅校验错 (1)");

        // Push 1 more good frame (#4) -> evicts bad-CRC frame #1 from the 3-slot ring
        store.push(make_rec(4, true));
        assert_eq!(store.checksum_error_count(), 1);
        assert_eq!(store.in_buffer_checksum_error_count(), 0);

        let mut out2 = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen_rect),
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let _ = render_frame_inspector_panel_inner(
                        ui,
                        &mut state,
                        &store,
                        &tpl,
                        None,
                        &palette,
                        Some(&mut probe),
                    );
                });
            },
        );
        out2.textures_delta.clear();
        assert_eq!(
            probe.err_filter_label, "仅校验错 (0)",
            "button label must show live in-buffer checksum error count after ring eviction"
        );
    }
}
