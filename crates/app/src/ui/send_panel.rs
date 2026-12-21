//! IME-safe transmit control panel: ASCII/Hex mode, read-only Hex validation, one-click Hex
//! checksum append, line endings, deduplicated send history, generation-guarded periodic
//! transmission controls, and [`MacroLibrary`] quick-send commands.

use std::collections::HashSet;
use std::path::PathBuf;

use baudcraft_core::{
    ChecksumKind, HexParseError, MAX_MACRO_COMMANDS_TOTAL, MAX_MACRO_GROUPS, MacroCommand,
    MacroGroup, MacroLibrary, MacroLineEnding, MacroSendMode, TransportState, format_hex_upper,
    validate_and_parse_hex,
};
use baudcraft_protocols::checksum::compute_checksum;
use egui::{CornerRadius, RichText, Stroke, Vec2};
use serde::{Deserialize, Serialize};

use crate::theme::{self, ThemePalette};

/// Maximum number of deduplicated entries retained in the send history dropdown.
pub const MAX_SEND_HISTORY: usize = 50;
/// Maximum permitted periodic transmission interval in milliseconds (`24 hours` = `86_400_000 ms`).
pub const MAX_PERIODIC_INTERVAL_MS: u64 =
    baudcraft_transports::MAX_PERIODIC_TX_INTERVAL.as_millis() as u64;
/// Minimum remaining horizontal width required to right-align the byte-count badge on Row 1
/// without overlapping the preceding send-history dropdown.
pub const BYTE_COUNT_RIGHT_ALIGN_MIN_WIDTH: f32 = 56.0;

/// Returns `true` when `available_width` on Row 1 is wide enough to right-align the byte count
/// label safely without overlapping `send_history_combo`.
#[must_use]
pub fn should_right_align_byte_count(available_width: f32) -> bool {
    available_width.is_finite() && available_width >= BYTE_COUNT_RIGHT_ALIGN_MIN_WIDTH
}

/// Transmit encoding mode for the send input box.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum SendMode {
    #[default]
    Ascii,
    Hex,
}

impl SendMode {
    #[must_use]
    pub const fn to_macro_mode(self) -> MacroSendMode {
        match self {
            Self::Ascii => MacroSendMode::Ascii,
            Self::Hex => MacroSendMode::Hex,
        }
    }

    #[must_use]
    pub const fn from_macro_mode(mode: MacroSendMode) -> Self {
        match mode {
            MacroSendMode::Ascii => Self::Ascii,
            MacroSendMode::Hex => Self::Hex,
        }
    }
}

/// Optional line terminator appended after encoding the send payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum LineEnding {
    None,
    #[default]
    CrLf,
    Lf,
    Cr,
}

impl LineEnding {
    #[must_use]
    pub const fn as_bytes(self) -> &'static [u8] {
        match self {
            Self::None => b"",
            Self::CrLf => b"\r\n",
            Self::Lf => b"\n",
            Self::Cr => b"\r",
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::None => "无尾缀",
            Self::CrLf => "\\r\\n (CRLF)",
            Self::Lf => "\\n (LF)",
            Self::Cr => "\\r (CR)",
        }
    }

    #[must_use]
    pub const fn to_macro_ending(self) -> MacroLineEnding {
        match self {
            Self::None => MacroLineEnding::None,
            Self::CrLf => MacroLineEnding::CrLf,
            Self::Lf => MacroLineEnding::Lf,
            Self::Cr => MacroLineEnding::Cr,
        }
    }

    #[must_use]
    pub const fn from_macro_ending(ending: MacroLineEnding) -> Self {
        match ending {
            MacroLineEnding::None => Self::None,
            MacroLineEnding::CrLf => Self::CrLf,
            MacroLineEnding::Lf => Self::Lf,
            MacroLineEnding::Cr => Self::Cr,
        }
    }
}

fn macro_line_ending_label(ending: MacroLineEnding) -> &'static str {
    LineEnding::from_macro_ending(ending).label()
}

/// Active sub-view inside the send panel (`单条发送` vs `快捷指令`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SendPanelView {
    #[default]
    Compose,
    Macros,
}

/// Supported checksum algorithms for one-click append in Hex send mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SendChecksumKind {
    Crc16ModbusLe,
    Crc16ModbusBe,
    Crc16CcittFalseBe,
    Sum8,
    Xor8,
}

impl SendChecksumKind {
    pub const ALL: [Self; 5] = [
        Self::Crc16ModbusLe,
        Self::Crc16ModbusBe,
        Self::Crc16CcittFalseBe,
        Self::Sum8,
        Self::Xor8,
    ];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Crc16ModbusLe => "CRC16-Modbus (LE)",
            Self::Crc16ModbusBe => "CRC16-Modbus (BE)",
            Self::Crc16CcittFalseBe => "CRC16-CCITT (BE)",
            Self::Sum8 => "Sum8 累加和",
            Self::Xor8 => "Xor8 异或",
        }
    }

    #[must_use]
    pub const fn to_core_kind(self) -> ChecksumKind {
        match self {
            Self::Crc16ModbusLe => ChecksumKind::Crc16ModbusLe,
            Self::Crc16ModbusBe => ChecksumKind::Crc16ModbusBe,
            Self::Crc16CcittFalseBe => ChecksumKind::Crc16CcittBe,
            Self::Sum8 => ChecksumKind::Sum8,
            Self::Xor8 => ChecksumKind::Xor8,
        }
    }
}

/// Actions emitted by the send panel for [`crate::app::BaudCraftApp`] to execute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendAction {
    SendOnce {
        payload: Vec<u8>,
        raw_input: String,
        mode: SendMode,
    },
    StartPeriodic {
        interval_ms: u64,
        payload: Vec<u8>,
        raw_input: String,
        mode: SendMode,
    },
    StopPeriodic,
    ImportMacros(PathBuf),
    ExportMacros(PathBuf),
    MacroLibraryChanged,
}

/// Persistent UI state for the transmit panel.
#[derive(Debug, Clone)]
pub struct SendPanelState {
    /// Raw user text buffer. **Never mutated by Hex validation** so Windows IME Preedit
    /// composition remains intact.
    pub input: String,
    pub mode: SendMode,
    pub line_ending: LineEnding,
    /// Last line ending selected while in [`SendMode::Ascii`], restored automatically when
    /// switching back from [`SendMode::Hex`].
    pub last_ascii_line_ending: LineEnding,
    pub history: Vec<String>,
    /// Recorded [`SendMode`] for each entry in [`Self::history`] (index-aligned; missing entries
    /// default to [`SendMode::Ascii`] for v0.5.0 settings compatibility).
    pub history_modes: Vec<SendMode>,
    pub periodic_interval_input: String,
    pub macro_library: MacroLibrary,
    pub active_view: SendPanelView,
    pub selected_macro_group: usize,
    pub new_group_name_input: String,
    pub new_macro_name_input: String,
    pub new_macro_payload_input: String,
    pub new_macro_mode: MacroSendMode,
    pub new_macro_line_ending: MacroLineEnding,
    pub macro_error: Option<String>,
    pub checksum_error: Option<String>,
}

impl Default for SendPanelState {
    fn default() -> Self {
        Self {
            input: String::new(),
            mode: SendMode::Ascii,
            line_ending: LineEnding::CrLf,
            last_ascii_line_ending: LineEnding::CrLf,
            history: Vec::new(),
            history_modes: Vec::new(),
            periodic_interval_input: "1000".to_string(),
            macro_library: MacroLibrary::default(),
            active_view: SendPanelView::Compose,
            selected_macro_group: 0,
            new_group_name_input: String::new(),
            new_macro_name_input: String::new(),
            new_macro_payload_input: String::new(),
            new_macro_mode: MacroSendMode::Ascii,
            new_macro_line_ending: MacroLineEnding::CrLf,
            macro_error: None,
            checksum_error: None,
        }
    }
}

impl SendPanelState {
    /// Switches transmit encoding mode while keeping line endings ergonomic:
    /// - `Ascii -> Hex` remembers the current ASCII ending in `last_ascii_line_ending` and sets
    ///   `line_ending = LineEnding::None` so binary Hex sends never accidentally append `0D 0A`.
    /// - `Hex -> Ascii` restores `last_ascii_line_ending`.
    pub fn set_mode(&mut self, next: SendMode) {
        if self.mode == next {
            return;
        }
        match (self.mode, next) {
            (SendMode::Ascii, SendMode::Hex) => {
                self.last_ascii_line_ending = self.line_ending;
                self.line_ending = LineEnding::None;
            }
            (SendMode::Hex, SendMode::Ascii) => {
                self.line_ending = self.last_ascii_line_ending;
            }
            _ => {}
        }
        self.mode = next;
        self.checksum_error = None;
        self.macro_error = None;
    }

    /// Selects a send-history item by index, restoring both its text and its originally recorded
    /// [`SendMode`] (along with the matching default line ending).
    pub fn select_history_entry(&mut self, index: usize) -> bool {
        let Some(selected) = self.history.get(index).cloned() else {
            return false;
        };
        let recorded_mode = self
            .history_modes
            .get(index)
            .copied()
            .unwrap_or(SendMode::Ascii);
        self.set_mode(recorded_mode);
        self.input = selected;
        self.checksum_error = None;
        true
    }
    /// Total number of quick-send commands across all macro groups.
    #[must_use]
    pub fn total_macro_count(&self) -> usize {
        self.macro_library
            .groups
            .iter()
            .map(|g| g.commands.len())
            .sum()
    }

    /// Clamps `selected_macro_group` to the valid range of `macro_library.groups`.
    pub fn clamp_selected_group(&mut self) {
        if self.macro_library.groups.is_empty() {
            self.selected_macro_group = 0;
        } else if self.selected_macro_group >= self.macro_library.groups.len() {
            self.selected_macro_group = self.macro_library.groups.len() - 1;
        }
    }

    /// Validates `self.input` in Hex mode without mutating it on failure, appends the requested
    /// checksum bytes on success, and stores any validation error in `self.checksum_error`.
    pub fn try_append_checksum(&mut self, kind: SendChecksumKind) -> Result<(), String> {
        match append_checksum_to_hex_input(&self.input, kind) {
            Ok(updated_hex) => {
                self.input = updated_hex;
                self.checksum_error = None;
                Ok(())
            }
            Err(err) => {
                self.checksum_error = Some(err.clone());
                Err(err)
            }
        }
    }

    /// Creates a new macro group and selects it.
    pub fn add_macro_group(&mut self, raw_name: &str) -> Result<usize, String> {
        let trimmed = raw_name.trim();
        if trimmed.is_empty() {
            let err = "分组名称不能为空".to_string();
            self.macro_error = Some(err.clone());
            return Err(err);
        }
        if self.macro_library.groups.len() >= MAX_MACRO_GROUPS {
            let err = format!("快捷指令分组数已达上限 ({MAX_MACRO_GROUPS})");
            self.macro_error = Some(err.clone());
            return Err(err);
        }
        if self
            .macro_library
            .groups
            .iter()
            .any(|g| g.name.eq_ignore_ascii_case(trimmed))
        {
            let err = format!("分组「{trimmed}」已存在");
            self.macro_error = Some(err.clone());
            return Err(err);
        }
        self.macro_library.groups.push(MacroGroup {
            name: trimmed.to_string(),
            commands: Vec::new(),
        });
        let idx = self.macro_library.groups.len() - 1;
        self.selected_macro_group = idx;
        self.macro_error = None;
        Ok(idx)
    }

    /// Validates and appends a new quick-send command to `group_idx` without mutating the caller's
    /// raw payload string on validation failure.
    pub fn add_macro_command(
        &mut self,
        group_idx: usize,
        raw_name: &str,
        raw_payload: &str,
        mode: MacroSendMode,
        line_ending: MacroLineEnding,
        note: &str,
    ) -> Result<String, String> {
        let name = raw_name.trim();
        if name.is_empty() {
            let err = "指令名称不能为空".to_string();
            self.macro_error = Some(err.clone());
            return Err(err);
        }
        if self.total_macro_count() >= MAX_MACRO_COMMANDS_TOTAL {
            let err = format!("快捷指令总数已达上限 ({MAX_MACRO_COMMANDS_TOTAL})");
            self.macro_error = Some(err.clone());
            return Err(err);
        }

        // Validate payload with IME-safe read-only check
        let built = build_tx_payload(
            raw_payload,
            SendMode::from_macro_mode(mode),
            LineEnding::from_macro_ending(line_ending),
        )
        .inspect_err(|err| {
            self.macro_error = Some(err.clone());
        })?;
        if built.is_empty() {
            let err = "指令内容与尾缀不能同时为空".to_string();
            self.macro_error = Some(err.clone());
            return Err(err);
        }

        let id = self.allocate_unique_macro_id();
        let command = MacroCommand {
            id: id.clone(),
            name: name.to_string(),
            payload: raw_payload.to_string(),
            mode,
            line_ending,
            shortcut: None,
            note: note.trim().to_string(),
        };

        // Transactional validation against a cloned library before committing
        let mut candidate = self.macro_library.clone();
        if candidate.groups.is_empty() {
            candidate.groups.push(MacroGroup {
                name: "常用调试".to_string(),
                commands: Vec::new(),
            });
        }
        let target_idx = group_idx.min(candidate.groups.len() - 1);
        candidate.groups[target_idx].commands.push(command);
        if let Err(err) = candidate.validate() {
            let msg = format!("保存快捷指令失败: {err}");
            self.macro_error = Some(msg.clone());
            return Err(msg);
        }

        self.macro_library = candidate;
        self.selected_macro_group = target_idx;
        self.macro_error = None;
        Ok(id)
    }

    /// Saves the current Compose input + mode + line ending as a new quick-send command in the
    /// active macro group. Never mutates `self.input`.
    pub fn save_current_compose_as_macro(&mut self) -> Result<String, String> {
        let name = if self.input.trim().is_empty() {
            format!("尾缀 {}", self.line_ending.label())
        } else {
            truncate_preview(self.input.trim(), 18)
        };
        let target_group = self.selected_macro_group;
        let payload = self.input.clone();
        let mode = self.mode.to_macro_mode();
        let ending = self.line_ending.to_macro_ending();
        self.add_macro_command(target_group, &name, &payload, mode, ending, "")
    }

    /// Removes the macro command matching `cmd_id` from `group_idx`. Returns `true` if removed.
    pub fn delete_macro_command(&mut self, group_idx: usize, cmd_id: &str) -> bool {
        let Some(group) = self.macro_library.groups.get_mut(group_idx) else {
            return false;
        };
        let before = group.commands.len();
        group.commands.retain(|c| c.id != cmd_id);
        let removed = group.commands.len() < before;
        if removed {
            self.macro_error = None;
        }
        removed
    }

    /// Loads `cmd` into the Compose editor for inspection or quick editing.
    pub fn load_macro_into_compose(&mut self, cmd: &MacroCommand) {
        self.input = cmd.payload.clone();
        self.mode = SendMode::from_macro_mode(cmd.mode);
        self.line_ending = LineEnding::from_macro_ending(cmd.line_ending);
        if self.mode == SendMode::Ascii {
            self.last_ascii_line_ending = self.line_ending;
        }
        self.checksum_error = None;
        self.macro_error = None;
        self.active_view = SendPanelView::Compose;
    }

    fn allocate_unique_macro_id(&self) -> String {
        let existing: HashSet<&str> = self
            .macro_library
            .groups
            .iter()
            .flat_map(|g| g.commands.iter().map(|c| c.id.as_str()))
            .collect();
        let mut seq = existing.len().saturating_add(1);
        loop {
            let candidate = format!("macro-{seq}");
            if !existing.contains(candidate.as_str()) {
                return candidate;
            }
            seq = seq.saturating_add(1);
        }
    }
}

/// Builds a [`SendAction::SendOnce`] from a [`MacroCommand`] using [`MacroCommand::build_payload`].
pub fn build_macro_send_action(cmd: &MacroCommand) -> Result<SendAction, String> {
    let payload = cmd.build_payload()?;
    if payload.is_empty() {
        return Err(format!("快捷指令「{}」内容为空，无法发送", cmd.name));
    }
    Ok(SendAction::SendOnce {
        payload,
        raw_input: cmd.payload.clone(),
        mode: SendMode::from_macro_mode(cmd.mode),
    })
}

/// Validates a Hex input string without mutating the caller's buffer, computes the selected
/// checksum via [`baudcraft_protocols::checksum::compute_checksum`], appends the checksum bytes,
/// and returns uppercase space-separated Hex text.
pub fn append_checksum_to_hex_input(input: &str, kind: SendChecksumKind) -> Result<String, String> {
    let mut bytes = validate_and_parse_hex(input).map_err(|err| format_hex_error(&err))?;
    if bytes.is_empty() {
        return Err("请先输入至少 1 个 Hex 字节再追加校验码".to_string());
    }
    let checksum_bytes = compute_checksum(kind.to_core_kind(), &bytes);
    bytes.extend_from_slice(&checksum_bytes);
    Ok(format_hex_upper(&bytes))
}

/// Purely validates and builds the outbound payload bytes from `input` without modifying `input`.
///
/// In [`SendMode::Hex`], delegates to [`baudcraft_core::validate_and_parse_hex`] so Windows IME
/// preedit strings are never rewritten mid-composition; returns a detailed Chinese/English error
/// pinpointing the offending character index or odd nibble count.
pub fn build_tx_payload(
    input: &str,
    mode: SendMode,
    ending: LineEnding,
) -> Result<Vec<u8>, String> {
    let mut payload = match mode {
        SendMode::Ascii => input.as_bytes().to_vec(),
        SendMode::Hex => validate_and_parse_hex(input).map_err(|err| format_hex_error(&err))?,
    };
    payload.extend_from_slice(ending.as_bytes());
    Ok(payload)
}

fn format_hex_error(err: &HexParseError) -> String {
    match err {
        HexParseError::InvalidChar { index, ch } => format!(
            "Hex 语法错误：第 {} 个字符 '{}' (U+{:04X}) 非法，仅允许 0-9 / A-F 与 ASCII 空格/制表/换行",
            index + 1,
            ch,
            *ch as u32
        ),
        HexParseError::OddNibbleCount { count } => {
            format!("Hex 长度错误：共 {count} 个十六进制半字节（奇数），请补齐为偶数位后再发送")
        }
    }
}

/// Validates a periodic transmission interval string in milliseconds (`1..=86_400_000 ms`).
pub fn parse_periodic_interval_ms(raw: &str) -> Result<u64, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("定时周期不能为空".to_string());
    }
    match trimmed.parse::<u64>() {
        Ok(0) => Err("定时周期必须 >= 1 ms".to_string()),
        Ok(ms) if ms > MAX_PERIODIC_INTERVAL_MS => Err(format!(
            "定时周期超出上限：最大允许 {MAX_PERIODIC_INTERVAL_MS} ms (24 小时)"
        )),
        Ok(ms) => Ok(ms),
        Err(_) => Err(format!(
            "无效定时周期 \"{trimmed}\"：请输入 1..={MAX_PERIODIC_INTERVAL_MS} 范围内的正整数毫秒值"
        )),
    }
}

/// Inserts `entry` at the front of `history`, deduplicating any identical older entry and
/// truncating to `max_entries`. Empty entries are ignored.
#[cfg(test)]
pub fn record_history(history: &mut Vec<String>, entry: &str, max_entries: usize) {
    if entry.is_empty() || max_entries == 0 {
        return;
    }
    history.retain(|existing| existing != entry);
    history.insert(0, entry.to_string());
    if history.len() > max_entries {
        history.truncate(max_entries);
    }
}

/// Inserts `(entry, mode)` at the front of `(history, modes)`, deduplicating any identical older
/// entry while keeping both vectors index-aligned and bounded by `max_entries`.
pub fn record_history_with_mode(
    history: &mut Vec<String>,
    modes: &mut Vec<SendMode>,
    entry: &str,
    mode: SendMode,
    max_entries: usize,
) {
    if entry.is_empty() || max_entries == 0 {
        return;
    }
    if modes.len() < history.len() {
        modes.resize(history.len(), SendMode::Ascii);
    } else if modes.len() > history.len() {
        modes.truncate(history.len());
    }
    let mut idx = 0;
    while idx < history.len() {
        if history[idx] == entry {
            history.remove(idx);
            modes.remove(idx);
        } else {
            idx += 1;
        }
    }
    history.insert(0, entry.to_string());
    modes.insert(0, mode);
    if history.len() > max_entries {
        history.truncate(max_entries);
        modes.truncate(max_entries);
    }
}

#[cfg(test)]
#[derive(Default)]
struct SendPanelLayoutProbe {
    row0_controls: Vec<(&'static str, egui::Rect)>,
    row1_controls: Vec<(&'static str, egui::Rect)>,
    row3_controls: Vec<(&'static str, egui::Rect)>,
    macro_toolbar_controls: Vec<(&'static str, egui::Rect)>,
    macro_form_controls: Vec<(&'static str, egui::Rect)>,
    macro_first_card_controls: Vec<(&'static str, egui::Rect)>,
    input_frame_rect: Option<egui::Rect>,
    input_edit_rect: Option<egui::Rect>,
    byte_count_right_aligned: bool,
}

/// Renders the IME-safe send panel and collects any emitted [`SendAction`]s.
///
/// When `is_read_only` is `true` (e.g. during offline replay), transmit and periodic TX controls
/// are disabled with explicit hover explanations so read-only replay sessions can never be disrupted.
pub fn render_send_panel(
    ui: &mut egui::Ui,
    state: &mut SendPanelState,
    transport_state: &TransportState,
    is_periodic_running: bool,
    is_read_only: bool,
    palette: &ThemePalette,
) -> Vec<SendAction> {
    render_send_panel_inner(
        ui,
        state,
        transport_state,
        is_periodic_running,
        is_read_only,
        palette,
        #[cfg(test)]
        None,
    )
}

fn render_send_panel_inner(
    ui: &mut egui::Ui,
    state: &mut SendPanelState,
    transport_state: &TransportState,
    is_periodic_running: bool,
    is_read_only: bool,
    palette: &ThemePalette,
    #[cfg(test)] mut probe: Option<&mut SendPanelLayoutProbe>,
) -> Vec<SendAction> {
    let mut actions = Vec::new();
    let is_connected = matches!(transport_state, TransportState::Connected);
    const READ_ONLY_REPLAY_HINT: &str = "离线回放模式为只读，不支持发送数据";
    const PERIODIC_LOCK_HINT: &str = "定时发送运行中，请先停止定时发送再编辑";
    let control_radius = CornerRadius::same(theme::CORNER_RADIUS);
    let panel_width = ui.available_width();
    state.clamp_selected_group();

    // Tighten vertical section rhythm so Compose (Row 0..Row 3) and Macros views stay 100%
    // visible with comfortable breathing room across compact and standard window sizes.
    ui.spacing_mut().item_spacing.y = 4.0;

    // Row 0: View switcher (`单条发送` | `快捷指令 (N)`) + quick-save button in Compose mode
    let macro_count = state.total_macro_count();
    let compact_header = panel_width < 390.0;
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(5.0, 3.0);
        ui.spacing_mut().button_padding = Vec2::new(if compact_header { 6.0 } else { 8.0 }, 2.0);

        let compose_resp = ui
            .selectable_value(&mut state.active_view, SendPanelView::Compose, "单条发送")
            .on_hover_text("编辑单条 ASCII/HEX 报文、追加校验码或启动定时发送");
        let macros_resp = ui
            .selectable_value(
                &mut state.active_view,
                SendPanelView::Macros,
                format!("快捷指令 ({macro_count})"),
            )
            .on_hover_text("管理分组快捷指令库，支持一键发送与 JSON 导入导出");
        if compose_resp.changed() || macros_resp.changed() {
            state.macro_error = None;
        }
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.row0_controls.push(("view_compose", compose_resp.rect));
            p.row0_controls.push(("view_macros", macros_resp.rect));
        }

        if state.active_view == SendPanelView::Compose {
            let save_label = if compact_header {
                "存为快捷"
            } else {
                "存为快捷指令"
            };
            let save_btn = egui::Button::new(
                RichText::new(save_label)
                    .small()
                    .color(palette.text_primary),
            )
            .fill(palette.bg_elevated)
            .stroke(Stroke::new(1.0, palette.border))
            .corner_radius(control_radius);
            let save_resp = ui
                .add(save_btn)
                .on_hover_text("将当前输入框内容、格式与尾缀保存至当前快捷指令分组");
            #[cfg(test)]
            if let Some(p) = probe.as_deref_mut() {
                p.row0_controls.push(("save_as_macro", save_resp.rect));
            }
            if save_resp.clicked() && state.save_current_compose_as_macro().is_ok() {
                actions.push(SendAction::MacroLibraryChanged);
            }
        }
    });

    if state.active_view == SendPanelView::Macros {
        render_macros_view(
            ui,
            state,
            is_connected,
            is_periodic_running,
            is_read_only,
            panel_width,
            control_radius,
            palette,
            &mut actions,
            #[cfg(test)]
            &mut probe,
        );
        return actions;
    }

    // Pure read-only validation of periodic interval
    let interval_res = parse_periodic_interval_ms(&state.periodic_interval_input);

    let editor_editable = !is_periodic_running;
    let compact_row1 = panel_width < 480.0;

    // Row 1: Encoding mode, line ending, send history dropdown (locked while periodic TX runs)
    let row1_payload_res = ui
        .horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(if compact_row1 { 4.0 } else { 6.0 }, 3.0);
            ui.spacing_mut().button_padding = Vec2::new(if compact_row1 { 6.0 } else { 8.0 }, 3.0);

            ui.add(
                egui::Label::new(
                    RichText::new(if compact_row1 {
                        "格式"
                    } else {
                        "发送格式"
                    })
                    .color(palette.text_muted),
                )
                .wrap_mode(egui::TextWrapMode::Extend),
            );
            ui.add_enabled_ui(editor_editable, |ui| {
                let mut chosen_mode = state.mode;
                let ascii_resp = ui
                    .selectable_value(&mut chosen_mode, SendMode::Ascii, "ASCII")
                    .on_disabled_hover_text(PERIODIC_LOCK_HINT);
                let hex_resp = ui
                    .selectable_value(&mut chosen_mode, SendMode::Hex, "HEX")
                    .on_disabled_hover_text(PERIODIC_LOCK_HINT);
                if chosen_mode != state.mode {
                    state.set_mode(chosen_mode);
                }
                #[cfg(test)]
                if let Some(p) = probe.as_deref_mut() {
                    p.row1_controls.push(("ascii", ascii_resp.rect));
                    p.row1_controls.push(("hex", hex_resp.rect));
                }
                #[cfg(not(test))]
                {
                    drop(ascii_resp);
                    drop(hex_resp);
                }
            });

            if !compact_row1 {
                ui.separator();
            }

            ui.add(
                egui::Label::new(RichText::new("尾缀").color(palette.text_muted))
                    .wrap_mode(egui::TextWrapMode::Extend),
            );
            let ending_width = if compact_row1 { 88.0 } else { 98.0 };
            let prev_ending = state.line_ending;
            let ending_resp = ui
                .allocate_ui_with_layout(
                    Vec2::new(ending_width, ui.spacing().interact_size.y),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.set_max_width(ending_width);
                        ui.add_enabled_ui(editor_editable, |ui| {
                            egui::ComboBox::from_id_salt("send_line_ending_combo")
                                .selected_text(state.line_ending.label())
                                .width(ending_width)
                                .truncate()
                                .show_ui(ui, |ui| {
                                    for ending in [
                                        LineEnding::None,
                                        LineEnding::CrLf,
                                        LineEnding::Lf,
                                        LineEnding::Cr,
                                    ] {
                                        ui.selectable_value(
                                            &mut state.line_ending,
                                            ending,
                                            ending.label(),
                                        );
                                    }
                                })
                                .response
                                .on_disabled_hover_text(PERIODIC_LOCK_HINT)
                        })
                        .inner
                    },
                )
                .inner;
            if state.line_ending != prev_ending && state.mode == SendMode::Ascii {
                state.last_ascii_line_ending = state.line_ending;
            }
            #[cfg(test)]
            if let Some(p) = probe.as_deref_mut() {
                p.row1_controls.push(("line_ending", ending_resp.rect));
            }
            #[cfg(not(test))]
            drop(ending_resp);

            if !compact_row1 {
                ui.separator();
            }

            let history_width = if compact_row1 { 100.0 } else { 124.0 };
            let history_resp = ui
                .allocate_ui_with_layout(
                    Vec2::new(history_width, ui.spacing().interact_size.y),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.set_max_width(history_width);
                        ui.add_enabled_ui(editor_editable, |ui| {
                            egui::ComboBox::from_id_salt("send_history_combo")
                                .selected_text(format!("发送历史 ({})", state.history.len()))
                                .width(history_width)
                                .truncate()
                                .show_ui(ui, |ui| {
                                    if state.history.is_empty() {
                                        ui.label(
                                            RichText::new("暂无发送历史").color(palette.text_muted),
                                        );
                                    } else {
                                        let mut picked_idx: Option<usize> = None;
                                        for (idx, item) in state.history.iter().enumerate() {
                                            let mode_tag = match state
                                                .history_modes
                                                .get(idx)
                                                .copied()
                                                .unwrap_or(SendMode::Ascii)
                                            {
                                                SendMode::Ascii => "[ASC]",
                                                SendMode::Hex => "[HEX]",
                                            };
                                            let preview = format!(
                                                "{mode_tag} {}",
                                                truncate_preview(item, 36)
                                            );
                                            if ui.selectable_label(false, preview).clicked() {
                                                picked_idx = Some(idx);
                                            }
                                        }
                                        if let Some(idx) = picked_idx {
                                            state.select_history_entry(idx);
                                        }
                                    }
                                })
                                .response
                                .on_disabled_hover_text(PERIODIC_LOCK_HINT)
                        })
                        .inner
                    },
                )
                .inner;
            #[cfg(test)]
            if let Some(p) = probe.as_deref_mut() {
                p.row1_controls.push(("history", history_resp.rect));
            }
            #[cfg(not(test))]
            drop(history_resp);

            let row1_payload_res = build_tx_payload(&state.input, state.mode, state.line_ending);
            if let Ok(ref payload) = row1_payload_res {
                let byte_text = format!("{} 字节", payload.len());
                let digits = payload.len().to_string().len() as f32;
                let required_right_width =
                    BYTE_COUNT_RIGHT_ALIGN_MIN_WIDTH.max(digits * 8.0 + 36.0);
                let remaining_x = ui.available_size_before_wrap().x;
                let right_align = should_right_align_byte_count(remaining_x)
                    && remaining_x >= required_right_width;
                #[cfg(test)]
                if let Some(p) = probe.as_deref_mut() {
                    p.byte_count_right_aligned = right_align;
                }
                let byte_widget = egui::Label::new(
                    RichText::new(byte_text)
                        .monospace()
                        .color(palette.text_muted),
                )
                .wrap_mode(egui::TextWrapMode::Extend);
                let byte_resp = if right_align {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.add(byte_widget)
                    })
                    .inner
                } else {
                    ui.add(byte_widget)
                };
                #[cfg(test)]
                if let Some(p) = probe.as_deref_mut() {
                    p.row1_controls.push(("byte_count", byte_resp.rect));
                }
                #[cfg(not(test))]
                drop(byte_resp);
            }
            row1_payload_res
        })
        .inner;

    // Row 2: IME-safe input box (red border on Hex/checksum error; NEVER mutates `state.input`;
    // locked while periodic TX is active so displayed payload stays 100% consistent with wire TX).
    let row1_hex_error = if state.mode == SendMode::Hex {
        row1_payload_res.as_ref().err()
    } else {
        state.checksum_error = None;
        None
    };
    let has_inline_error =
        row1_hex_error.is_some() || state.checksum_error.is_some() || state.macro_error.is_some();
    let input_stroke = if row1_hex_error.is_some() || state.checksum_error.is_some() {
        Stroke::new(1.5, palette.alert_red)
    } else if is_periodic_running {
        Stroke::new(1.0, palette.tx_amber)
    } else {
        Stroke::new(1.0, palette.border)
    };
    let hint = match state.mode {
        SendMode::Ascii => "输入待发送的 ASCII / UTF-8 文本（支持中文输入法）...",
        SendMode::Hex => "输入十六进制字节，例如: AA 55 01 0D 0A（仅允许 0-9 / A-F 与空格）...",
    };

    // Precisely reserve vertical budget for frame chrome + Row 3 actions + any active hint/error
    // rows so Row 3 (`发送 / +校验 / 定时周期 / 启动定时`) stays 100% visible with zero bottom clipping.
    let frame_v_chrome = 8.0; // inner_margin top (3) + bottom (3) + stroke (2)
    let mut footer_reserve = frame_v_chrome + 34.0; // item_spacing(4) + Row 3 (26px) + breathing room
    let row3_wraps = panel_width < 340.0
        || (state.mode == SendMode::Hex && panel_width < 410.0)
        || (is_periodic_running
            && panel_width
                < if state.mode == SendMode::Hex {
                    480.0
                } else {
                    420.0
                });
    if row3_wraps {
        footer_reserve += 30.0;
    }
    if is_periodic_running {
        footer_reserve += 18.0;
    }
    if has_inline_error {
        footer_reserve += if panel_width < 480.0 { 32.0 } else { 20.0 };
    }
    if !is_periodic_running && interval_res.is_err() {
        footer_reserve += 20.0;
    }
    let max_height = (ui.available_height() - footer_reserve).clamp(20.0, 200.0);

    let mut input_changed = false;
    let mut edit_has_focus = false;
    #[cfg(test)]
    let mut edit_rect: Option<egui::Rect> = None;
    let input_frame_resp = egui::Frame::new()
        .fill(palette.input_bg())
        .stroke(input_stroke)
        .corner_radius(control_radius)
        .inner_margin(egui::Margin::symmetric(8, 3))
        .show(ui, |ui| {
            egui::ScrollArea::vertical()
                .id_salt("send_input_scroll")
                .max_height(max_height)
                .min_scrolled_height(max_height.min(20.0))
                .show(ui, |ui| {
                    let edit_resp = ui
                        .add_enabled(
                            editor_editable,
                            egui::TextEdit::multiline(&mut state.input)
                                .id_salt("send_compose_input")
                                .font(egui::TextStyle::Monospace)
                                .desired_width(f32::INFINITY)
                                .desired_rows(1)
                                .frame(egui::Frame::NONE)
                                .hint_text(hint),
                        )
                        .on_disabled_hover_text(PERIODIC_LOCK_HINT);
                    input_changed = edit_resp.changed();
                    edit_has_focus = edit_resp.has_focus();
                    #[cfg(test)]
                    {
                        edit_rect = Some(edit_resp.rect);
                    }
                });
        });
    if input_changed {
        state.checksum_error = None;
        state.macro_error = None;
    }
    #[cfg(test)]
    if let Some(p) = probe.as_deref_mut() {
        p.input_frame_rect = Some(input_frame_resp.response.rect);
        p.input_edit_rect = edit_rect;
    }
    #[cfg(not(test))]
    drop(input_frame_resp);

    // Recompute payload from POST-edit `state.input`, `state.mode`, and `state.line_ending` so
    // Ctrl+Enter and Send buttons always transmit the latest edited bytes on the exact same frame.
    let payload_res = build_tx_payload(&state.input, state.mode, state.line_ending);
    let hex_error = if state.mode == SendMode::Hex {
        payload_res.as_ref().err().cloned()
    } else {
        state.checksum_error = None;
        None
    };

    if is_periodic_running {
        ui.label(
            RichText::new(PERIODIC_LOCK_HINT)
                .small()
                .color(palette.tx_amber),
        );
    }

    // Display precise Hex / checksum / macro error directly underneath without touching `state.input`
    let active_inline_error = hex_error
        .as_deref()
        .or(state.checksum_error.as_deref())
        .or(state.macro_error.as_deref());
    if let Some(err) = active_inline_error {
        ui.label(RichText::new(err).small().color(palette.alert_red));
    }

    // Row 3: Send button + optional Hex checksum menu + Periodic TX interval & Start/Stop control
    let payload_ready = payload_res.as_ref().ok().filter(|p| !p.is_empty());
    let can_send_once = !is_read_only && is_connected && payload_ready.is_some();

    // Support Ctrl+Enter quick send strictly when the send input box owns keyboard focus
    // (never firing when typing Ctrl+Enter in Template Editor, Simulator, or other panels).
    let ctrl_enter_send = edit_has_focus
        && can_send_once
        && ui.input(|i| {
            (i.modifiers.command && i.key_pressed(egui::Key::Enter))
                || i.events.iter().any(|ev| {
                    matches!(
                        ev,
                        egui::Event::Key {
                            key: egui::Key::Enter,
                            pressed: true,
                            modifiers,
                            ..
                        } if modifiers.command
                    )
                })
        });
    if ctrl_enter_send && let Some(payload) = payload_ready {
        actions.push(SendAction::SendOnce {
            payload: payload.clone(),
            raw_input: state.input.clone(),
            mode: state.mode,
        });
    }

    let compact_row3 = panel_width < 470.0;
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(if compact_row3 { 4.0 } else { 6.0 }, 4.0);
        ui.spacing_mut().button_padding = Vec2::new(if compact_row3 { 8.0 } else { 10.0 }, 3.0);

        let send_btn = egui::Button::new(RichText::new("发送").strong().color(if can_send_once {
            palette.accent_fg
        } else {
            palette.text_muted
        }))
        .fill(if can_send_once {
            palette.accent
        } else {
            palette.bg_elevated
        })
        .stroke(if can_send_once {
            Stroke::NONE
        } else {
            Stroke::new(1.0, palette.border)
        })
        .corner_radius(control_radius);

        let disabled_reason = if is_read_only {
            READ_ONLY_REPLAY_HINT
        } else if !is_connected {
            "串口未连接，请先打开串口"
        } else if hex_error.is_some() {
            "Hex 格式存在错误，请修正后再发送"
        } else {
            "发送内容为空（可输入文本或选择非空尾缀）"
        };

        let send_resp = ui
            .add_enabled(can_send_once, send_btn)
            .on_disabled_hover_text(disabled_reason);
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.row3_controls.push(("send_btn", send_resp.rect));
        }
        if send_resp.clicked()
            && let Some(payload) = payload_ready
        {
            actions.push(SendAction::SendOnce {
                payload: payload.clone(),
                raw_input: state.input.clone(),
                mode: state.mode,
            });
        }

        if state.mode == SendMode::Hex {
            let mut chosen_checksum: Option<SendChecksumKind> = None;
            let menu_resp = ui
                .add_enabled_ui(editor_editable, |ui| {
                    ui.menu_button("+ 校验 ▾", |ui| {
                        for kind in SendChecksumKind::ALL {
                            if ui.button(kind.label()).clicked() {
                                chosen_checksum = Some(kind);
                                ui.close();
                            }
                        }
                    })
                    .response
                    .on_hover_text(
                        "计算当前 Hex 字节序列的校验码并自动追加到末尾（不改动非法输入）",
                    )
                    .on_disabled_hover_text(PERIODIC_LOCK_HINT)
                })
                .inner;
            #[cfg(test)]
            if let Some(p) = probe.as_deref_mut() {
                p.row3_controls.push(("checksum_menu", menu_resp.rect));
            }
            #[cfg(not(test))]
            drop(menu_resp);
            if let Some(kind) = chosen_checksum
                && let Err(err) = state.try_append_checksum(kind)
            {
                state.checksum_error = Some(err);
            }
        }

        if !compact_row3 {
            ui.separator();
        }

        // Periodic TX controls
        ui.add(
            egui::Label::new(
                RichText::new(if compact_row3 {
                    "周期(ms)"
                } else {
                    "定时周期 (ms)"
                })
                .color(palette.text_muted),
            )
            .wrap_mode(egui::TextWrapMode::Extend),
        );
        let interval_stroke = if interval_res.is_err() {
            Stroke::new(1.5, palette.alert_red)
        } else {
            Stroke::new(1.0, palette.border)
        };
        let interval_w = if compact_row3 { 56.0 } else { 68.0 };
        let interval_frame_resp = egui::Frame::new()
            .fill(palette.input_bg())
            .stroke(interval_stroke)
            .corner_radius(control_radius)
            .inner_margin(egui::Margin::symmetric(6, 2))
            .show(ui, |ui| {
                ui.add_enabled(
                    !is_periodic_running,
                    egui::TextEdit::singleline(&mut state.periodic_interval_input)
                        .min_size(Vec2::new(interval_w, 20.0))
                        .desired_width(interval_w)
                        .frame(egui::Frame::NONE)
                        .hint_text("ms >= 1"),
                )
            });
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.row3_controls
                .push(("interval_input", interval_frame_resp.response.rect));
        }
        if let Err(ref err) = interval_res {
            interval_frame_resp.inner.on_hover_text(err);
        }

        if is_periodic_running && !is_read_only {
            let stop_btn =
                egui::Button::new(RichText::new("停止定时").strong().color(palette.alert_red))
                    .fill(palette.error_surface_bg())
                    .stroke(Stroke::new(1.0, palette.alert_red))
                    .corner_radius(control_radius);
            let stop_resp = ui
                .add(stop_btn)
                .on_hover_text("立即停止定时发送并推进代际丢弃队列残留帧");
            #[cfg(test)]
            if let Some(p) = probe.as_deref_mut() {
                p.row3_controls.push(("periodic_btn", stop_resp.rect));
            }
            if stop_resp.clicked() {
                actions.push(SendAction::StopPeriodic);
            }
            ui.add(
                egui::Label::new(RichText::new("定时发送运行中").color(palette.tx_amber))
                    .wrap_mode(egui::TextWrapMode::Extend),
            );
        } else {
            let can_start_periodic = !is_read_only && can_send_once && interval_res.is_ok();
            let periodic_disabled_reason = if is_read_only {
                READ_ONLY_REPLAY_HINT
            } else if !is_connected {
                "串口未连接"
            } else if hex_error.is_some() {
                "Hex 格式校验失败，无法启动定时发送"
            } else if payload_ready.is_none() {
                "定时发送内容不能为空"
            } else {
                interval_res
                    .as_ref()
                    .err()
                    .map_or("请检查定时周期", String::as_str)
            };

            let start_resp = ui
                .add_enabled(
                    can_start_periodic,
                    egui::Button::new("启动定时")
                        .fill(palette.bg_elevated)
                        .stroke(Stroke::new(1.0, palette.border))
                        .corner_radius(control_radius),
                )
                .on_disabled_hover_text(periodic_disabled_reason);
            #[cfg(test)]
            if let Some(p) = probe {
                p.row3_controls.push(("periodic_btn", start_resp.rect));
            }
            if start_resp.clicked()
                && let (Ok(interval_ms), Some(payload)) = (interval_res.as_ref(), payload_ready)
            {
                actions.push(SendAction::StartPeriodic {
                    interval_ms: *interval_ms,
                    payload: payload.clone(),
                    raw_input: state.input.clone(),
                    mode: state.mode,
                });
            }
        }
    });

    if !is_periodic_running && let Err(ref err) = interval_res {
        ui.add_space(2.0);
        ui.label(RichText::new(err).small().color(palette.alert_red));
    }

    actions
}

#[allow(clippy::too_many_arguments)]
fn render_macros_view(
    ui: &mut egui::Ui,
    state: &mut SendPanelState,
    is_connected: bool,
    is_periodic_running: bool,
    is_read_only: bool,
    panel_width: f32,
    control_radius: CornerRadius,
    palette: &ThemePalette,
    actions: &mut Vec<SendAction>,
    #[cfg(test)] probe: &mut Option<&mut SendPanelLayoutProbe>,
) {
    const READ_ONLY_REPLAY_HINT: &str = "离线回放模式为只读，不支持发送数据";
    const PERIODIC_LOCK_HINT: &str = "定时发送运行中，请先停止定时发送再编辑";
    let compact = panel_width < 430.0;

    // 1. Macro group selector + add group + import/export toolbar
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(5.0, 4.0);
        ui.spacing_mut().button_padding = Vec2::new(7.0, 3.0);

        let group_combo_w = if compact { 92.0 } else { 112.0 };
        let selected_group_name = state
            .macro_library
            .groups
            .get(state.selected_macro_group)
            .map_or("无分组", |g| g.name.as_str())
            .to_string();

        let group_resp = ui
            .allocate_ui_with_layout(
                Vec2::new(group_combo_w, ui.spacing().interact_size.y),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.set_max_width(group_combo_w);
                    egui::ComboBox::from_id_salt("send_macro_group_combo")
                        .selected_text(selected_group_name)
                        .width(group_combo_w)
                        .truncate()
                        .show_ui(ui, |ui| {
                            for (idx, group) in state.macro_library.groups.iter().enumerate() {
                                let label = format!("{} ({})", group.name, group.commands.len());
                                ui.selectable_value(&mut state.selected_macro_group, idx, label);
                            }
                        })
                        .response
                },
            )
            .inner;
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.macro_toolbar_controls
                .push(("group_combo", group_resp.rect));
        }
        #[cfg(not(test))]
        drop(group_resp);

        let new_group_w = if compact { 66.0 } else { 84.0 };
        let new_group_resp = ui.add(
            egui::TextEdit::singleline(&mut state.new_group_name_input)
                .desired_width(new_group_w)
                .hint_text("新分组名"),
        );
        if new_group_resp.changed() {
            state.macro_error = None;
        }
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.macro_toolbar_controls
                .push(("new_group_input", new_group_resp.rect));
        }

        let add_group_btn = egui::Button::new(
            RichText::new("+ 新建分组")
                .small()
                .color(palette.text_primary),
        )
        .fill(palette.bg_elevated)
        .stroke(Stroke::new(1.0, palette.border))
        .corner_radius(control_radius);
        let add_group_resp = ui.add(add_group_btn).on_hover_text("新增快捷指令分组");
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.macro_toolbar_controls
                .push(("add_group_btn", add_group_resp.rect));
        }
        if add_group_resp.clicked() {
            let name = state.new_group_name_input.clone();
            if state.add_macro_group(&name).is_ok() {
                state.new_group_name_input.clear();
                actions.push(SendAction::MacroLibraryChanged);
            }
        }

        let import_btn =
            egui::Button::new(RichText::new("导入").small().color(palette.text_primary))
                .fill(palette.bg_elevated)
                .stroke(Stroke::new(1.0, palette.border))
                .corner_radius(control_radius);
        let import_resp = ui
            .add(import_btn)
            .on_hover_text("从 JSON / YAML 文件导入快捷指令库");
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.macro_toolbar_controls
                .push(("import_macros", import_resp.rect));
        }
        if import_resp.clicked()
            && let Some(path) = rfd::FileDialog::new()
                .set_title("导入快捷指令库")
                .add_filter("快捷指令库 (JSON / YAML)", &["json", "yaml", "yml"])
                .pick_file()
        {
            actions.push(SendAction::ImportMacros(path));
        }

        let export_btn =
            egui::Button::new(RichText::new("导出").small().color(palette.text_primary))
                .fill(palette.bg_elevated)
                .stroke(Stroke::new(1.0, palette.border))
                .corner_radius(control_radius);
        let export_resp = ui
            .add(export_btn)
            .on_hover_text("将当前快捷指令库导出为 JSON 文件");
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.macro_toolbar_controls
                .push(("export_macros", export_resp.rect));
        }
        if export_resp.clicked()
            && let Some(path) = rfd::FileDialog::new()
                .set_title("导出快捷指令库 (JSON)")
                .set_file_name("baudcraft_macros.json")
                .add_filter("JSON 文件", &["json"])
                .save_file()
        {
            actions.push(SendAction::ExportMacros(path));
        }
    });

    // 2. Quick-add inline command form (Frame OUTSIDE horizontal_wrapped to honor egui 0.38 rules)
    egui::Frame::new()
        .fill(palette.bg_elevated)
        .stroke(Stroke::new(1.0, palette.border))
        .corner_radius(control_radius)
        .inner_margin(egui::Margin::symmetric(8, 5))
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(5.0, 4.0);
                ui.spacing_mut().button_padding = Vec2::new(7.0, 3.0);

                let name_w = if compact { 72.0 } else { 88.0 };
                let payload_w = (panel_width - 280.0).clamp(84.0, 190.0);

                let name_resp = ui.add(
                    egui::TextEdit::singleline(&mut state.new_macro_name_input)
                        .desired_width(name_w)
                        .hint_text("指令名称"),
                );
                let payload_resp = ui.add(
                    egui::TextEdit::singleline(&mut state.new_macro_payload_input)
                        .font(egui::TextStyle::Monospace)
                        .desired_width(payload_w)
                        .hint_text(match state.new_macro_mode {
                            MacroSendMode::Ascii => "发送内容 (ASCII)",
                            MacroSendMode::Hex => "Hex 字节 (如 01 03)",
                        }),
                );
                if name_resp.changed() || payload_resp.changed() {
                    state.macro_error = None;
                }

                let prev_macro_mode = state.new_macro_mode;
                let ascii_resp =
                    ui.selectable_value(&mut state.new_macro_mode, MacroSendMode::Ascii, "ASCII");
                let hex_resp =
                    ui.selectable_value(&mut state.new_macro_mode, MacroSendMode::Hex, "HEX");
                if state.new_macro_mode != prev_macro_mode {
                    state.new_macro_line_ending = match state.new_macro_mode {
                        MacroSendMode::Hex => MacroLineEnding::None,
                        MacroSendMode::Ascii => MacroLineEnding::CrLf,
                    };
                }

                let ending_w = 78.0;
                let ending_resp = ui
                    .allocate_ui_with_layout(
                        Vec2::new(ending_w, ui.spacing().interact_size.y),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.set_max_width(ending_w);
                            egui::ComboBox::from_id_salt("send_new_macro_ending")
                                .selected_text(macro_line_ending_label(state.new_macro_line_ending))
                                .width(ending_w)
                                .truncate()
                                .show_ui(ui, |ui| {
                                    for ending in [
                                        MacroLineEnding::None,
                                        MacroLineEnding::CrLf,
                                        MacroLineEnding::Lf,
                                        MacroLineEnding::Cr,
                                    ] {
                                        ui.selectable_value(
                                            &mut state.new_macro_line_ending,
                                            ending,
                                            macro_line_ending_label(ending),
                                        );
                                    }
                                })
                                .response
                        },
                    )
                    .inner;

                let add_btn = egui::Button::new(
                    RichText::new("+ 添加")
                        .small()
                        .strong()
                        .color(palette.accent_fg),
                )
                .fill(palette.accent)
                .stroke(Stroke::NONE)
                .corner_radius(control_radius);
                let add_resp = ui.add(add_btn).on_hover_text("添加快捷指令到当前分组");

                #[cfg(test)]
                if let Some(p) = probe.as_deref_mut() {
                    p.macro_form_controls.push(("new_name", name_resp.rect));
                    p.macro_form_controls
                        .push(("new_payload", payload_resp.rect));
                    p.macro_form_controls.push(("new_ascii", ascii_resp.rect));
                    p.macro_form_controls.push(("new_hex", hex_resp.rect));
                    p.macro_form_controls.push(("new_ending", ending_resp.rect));
                    p.macro_form_controls.push(("new_add", add_resp.rect));
                }
                #[cfg(not(test))]
                {
                    drop(ascii_resp);
                    drop(hex_resp);
                    drop(ending_resp);
                }

                if add_resp.clicked() {
                    let group_idx = state.selected_macro_group;
                    let name = state.new_macro_name_input.clone();
                    let payload = state.new_macro_payload_input.clone();
                    let mode = state.new_macro_mode;
                    let ending = state.new_macro_line_ending;
                    if state
                        .add_macro_command(group_idx, &name, &payload, mode, ending, "")
                        .is_ok()
                    {
                        state.new_macro_name_input.clear();
                        state.new_macro_payload_input.clear();
                        actions.push(SendAction::MacroLibraryChanged);
                    }
                }
            });
        });

    if let Some(ref err) = state.macro_error {
        ui.label(RichText::new(err).small().color(palette.alert_red));
    }

    // 3. Scrollable quick-send command cards
    let active_group_idx = state.selected_macro_group;
    let mut pending_load: Option<MacroCommand> = None;
    let mut pending_delete_id: Option<String> = None;
    let mut pending_send_error: Option<String> = None;

    egui::ScrollArea::vertical()
        .id_salt("send_macros_list_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            let Some(group) = state.macro_library.groups.get(active_group_idx) else {
                ui.label(
                    RichText::new("暂无快捷指令分组，请点击上方「+ 新建分组」创建。")
                        .small()
                        .color(palette.text_muted),
                );
                return;
            };

            if group.commands.is_empty() {
                ui.label(
                    RichText::new(
                        "当前分组暂无快捷指令，可在上方快速添加或从单条发送区点击「存为快捷指令」。",
                    )
                    .small()
                    .color(palette.text_muted),
                );
                return;
            }

            let can_send_macro = !is_read_only && is_connected;
            let send_disabled_hint = if is_read_only {
                READ_ONLY_REPLAY_HINT
            } else {
                "串口或模拟串口未连接，请先打开连接"
            };

            for cmd in &group.commands {
                egui::Frame::new()
                    .fill(palette.bg_elevated)
                    .stroke(Stroke::new(1.0, palette.border))
                    .corner_radius(control_radius)
                    .inner_margin(egui::Margin::symmetric(8, 4))
                    .show(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = Vec2::new(6.0, 3.0);
                            ui.spacing_mut().button_padding = Vec2::new(7.0, 2.0);

                            let send_btn = egui::Button::new(
                                RichText::new("发送")
                                    .small()
                                    .strong()
                                    .color(if can_send_macro {
                                        palette.accent_fg
                                    } else {
                                        palette.text_muted
                                    }),
                            )
                            .fill(if can_send_macro {
                                palette.accent
                            } else {
                                palette.bg_panel
                            })
                            .stroke(if can_send_macro {
                                Stroke::NONE
                            } else {
                                Stroke::new(1.0, palette.border)
                            })
                            .corner_radius(control_radius);

                            let send_resp = ui
                                .add_enabled(can_send_macro, send_btn)
                                .on_hover_text("立即发送此快捷指令")
                                .on_disabled_hover_text(send_disabled_hint);
                            if send_resp.clicked() {
                                match build_macro_send_action(cmd) {
                                    Ok(act) => actions.push(act),
                                    Err(err) => pending_send_error = Some(err),
                                }
                            }

                            let hover_detail = format_macro_hover_detail(cmd);
                            let name_display =
                                truncate_preview(&cmd.name, if compact { 16 } else { 24 });
                            let name_resp = ui
                                .add(
                                    egui::Label::new(
                                        RichText::new(name_display)
                                            .small()
                                            .strong()
                                            .color(palette.text_primary),
                                    )
                                    .wrap_mode(egui::TextWrapMode::Extend),
                                )
                                .on_hover_text(hover_detail.clone());

                            let mode_tag = match cmd.mode {
                                MacroSendMode::Ascii => "ASCII",
                                MacroSendMode::Hex => "HEX",
                            };
                            let mode_color = match cmd.mode {
                                MacroSendMode::Ascii => palette.accent,
                                MacroSendMode::Hex => palette.tx_amber,
                            };
                            let mode_resp = ui.add(
                                egui::Label::new(
                                    RichText::new(format!("[{mode_tag}]"))
                                        .small()
                                        .monospace()
                                        .color(mode_color),
                                )
                                .wrap_mode(egui::TextWrapMode::Extend),
                            );

                            let preview = truncate_preview(&cmd.payload, if compact { 18 } else { 28 });
                            let preview_resp = ui
                                .add(
                                    egui::Label::new(
                                        RichText::new(preview)
                                            .small()
                                            .monospace()
                                            .color(palette.text_muted),
                                    )
                                    .wrap_mode(egui::TextWrapMode::Extend),
                                )
                                .on_hover_text(hover_detail);

                            let load_btn = egui::Button::new(
                                RichText::new("填入").small().color(palette.text_primary),
                            )
                            .fill(palette.bg_panel)
                            .stroke(Stroke::new(1.0, palette.border))
                            .corner_radius(control_radius);
                            let load_resp = ui
                                .add_enabled(!is_periodic_running, load_btn)
                                .on_hover_text("载入到单条发送区进行编辑或定时发送")
                                .on_disabled_hover_text(PERIODIC_LOCK_HINT);
                            if load_resp.clicked() {
                                pending_load = Some(cmd.clone());
                            }

                            let del_btn = egui::Button::new(
                                RichText::new("删除").small().color(palette.alert_red),
                            )
                            .fill(palette.bg_panel)
                            .stroke(Stroke::new(1.0, palette.border))
                            .corner_radius(control_radius);
                            let del_resp = ui.add(del_btn).on_hover_text("删除该快捷指令");
                            if del_resp.clicked() {
                                pending_delete_id = Some(cmd.id.clone());
                            }

                            #[cfg(test)]
                            if let Some(p) = probe.as_deref_mut()
                                && p.macro_first_card_controls.is_empty()
                            {
                                p.macro_first_card_controls.push(("card_send", send_resp.rect));
                                p.macro_first_card_controls.push(("card_name", name_resp.rect));
                                p.macro_first_card_controls.push(("card_mode", mode_resp.rect));
                                p.macro_first_card_controls
                                    .push(("card_preview", preview_resp.rect));
                                p.macro_first_card_controls.push(("card_load", load_resp.rect));
                                p.macro_first_card_controls.push(("card_del", del_resp.rect));
                            }
                            #[cfg(not(test))]
                            {
                                drop(name_resp);
                                drop(mode_resp);
                                drop(preview_resp);
                            }
                        });
                    });
                ui.add_space(3.0);
            }
        });

    if let Some(err) = pending_send_error {
        state.macro_error = Some(err);
    }
    if let Some(cmd) = pending_load {
        state.load_macro_into_compose(&cmd);
    }
    if let Some(del_id) = pending_delete_id
        && state.delete_macro_command(active_group_idx, &del_id)
    {
        actions.push(SendAction::MacroLibraryChanged);
    }
}

fn format_macro_hover_detail(cmd: &MacroCommand) -> String {
    let mut lines = Vec::with_capacity(5);
    lines.push(format!("名称: {}", cmd.name));
    lines.push(format!("内容: {}", cmd.payload));
    lines.push(format!(
        "格式: {} · 尾缀: {}",
        cmd.mode.as_yaml_str(),
        macro_line_ending_label(cmd.line_ending)
    ));
    if let Some(ref sc) = cmd.shortcut {
        lines.push(format!("快捷键标记: {sc}"));
    }
    if !cmd.note.trim().is_empty() {
        lines.push(format!("备注: {}", cmd.note));
    }
    lines.join("\n")
}

fn truncate_preview(text: &str, max_chars: usize) -> String {
    let single_line = text.replace(['\r', '\n'], " ");
    let mut chars = single_line.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::ThemeMode;

    #[test]
    fn test_build_tx_payload_ascii_and_line_endings() {
        assert_eq!(
            build_tx_payload("AT+GMR", SendMode::Ascii, LineEnding::CrLf).unwrap(),
            b"AT+GMR\r\n"
        );
        assert_eq!(
            build_tx_payload("PING", SendMode::Ascii, LineEnding::Lf).unwrap(),
            b"PING\n"
        );
        assert_eq!(
            build_tx_payload("PING", SendMode::Ascii, LineEnding::Cr).unwrap(),
            b"PING\r"
        );
        assert_eq!(
            build_tx_payload("中文", SendMode::Ascii, LineEnding::None).unwrap(),
            "中文".as_bytes()
        );
    }

    #[test]
    fn test_build_tx_payload_hex_with_ending_and_ime_preedit_non_mutation() {
        assert_eq!(
            build_tx_payload("AA 55 01", SendMode::Hex, LineEnding::CrLf).unwrap(),
            vec![0xAA, 0x55, 0x01, b'\r', b'\n']
        );

        // Windows IME preedit buffer containing CJK / fullwidth space must NEVER be mutated
        let mut state = SendPanelState {
            input: "AA 55 你好".to_string(),
            mode: SendMode::Hex,
            ..SendPanelState::default()
        };
        let err = build_tx_payload(&state.input, state.mode, LineEnding::None)
            .expect_err("CJK in Hex must fail validation");
        assert!(err.contains("第 7 个字符"));
        assert!(err.contains('你'));
        assert_eq!(state.input, "AA 55 你好");

        // Odd nibble error pinpoints exact nibble count without mutating input
        state.input = "AA 5".to_string();
        let odd_err = build_tx_payload(&state.input, state.mode, LineEnding::None)
            .expect_err("odd nibble count must fail");
        assert!(odd_err.contains('3'));
        assert_eq!(state.input, "AA 5");
    }

    #[test]
    fn test_append_checksum_helper_supports_crc16_modbus_le_be_sum8_xor8_and_preserves_invalid_hex()
    {
        // Standard Modbus RTU read holding registers request: 01 03 00 00 00 02 -> CRC16-Modbus = 0x0BC4
        assert_eq!(
            append_checksum_to_hex_input("01 03 00 00 00 02", SendChecksumKind::Crc16ModbusLe)
                .unwrap(),
            "01 03 00 00 00 02 C4 0B"
        );
        assert_eq!(
            append_checksum_to_hex_input("01 03 00 00 00 02", SendChecksumKind::Crc16ModbusBe)
                .unwrap(),
            "01 03 00 00 00 02 0B C4"
        );
        // "123456789" in ASCII hex -> CRC16-CCITT-FALSE = 0x29B1 (BE: 29 B1)
        assert_eq!(
            append_checksum_to_hex_input(
                "31 32 33 34 35 36 37 38 39",
                SendChecksumKind::Crc16CcittFalseBe
            )
            .unwrap(),
            "31 32 33 34 35 36 37 38 39 29 B1"
        );
        assert_eq!(
            append_checksum_to_hex_input("01 02 03", SendChecksumKind::Sum8).unwrap(),
            "01 02 03 06"
        );
        assert_eq!(
            append_checksum_to_hex_input("AA 55", SendChecksumKind::Xor8).unwrap(),
            "AA 55 FF"
        );

        // Empty / whitespace-only input is rejected with actionable Chinese message
        let empty_err = append_checksum_to_hex_input("   ", SendChecksumKind::Crc16ModbusLe)
            .expect_err("empty hex input must fail checksum append");
        assert!(empty_err.contains("至少 1 个 Hex 字节"));

        // IME preedit CJK & odd nibble errors NEVER mutate state.input
        let mut state = SendPanelState {
            input: "01 03 你好".to_string(),
            mode: SendMode::Hex,
            ..SendPanelState::default()
        };
        let ime_err = state
            .try_append_checksum(SendChecksumKind::Crc16ModbusLe)
            .expect_err("IME CJK input must be rejected");
        assert!(ime_err.contains("第 7 个字符"));
        assert_eq!(state.input, "01 03 你好");
        assert_eq!(state.checksum_error.as_deref(), Some(ime_err.as_str()));

        state.input = "01 03 A".to_string();
        let odd_err = state
            .try_append_checksum(SendChecksumKind::Sum8)
            .expect_err("odd nibble must be rejected");
        assert!(odd_err.contains('5'));
        assert_eq!(state.input, "01 03 A");

        // Valid append updates state.input and clears checksum_error
        state.input = "01 03 00 00 00 02".to_string();
        state
            .try_append_checksum(SendChecksumKind::Crc16ModbusLe)
            .expect("valid hex checksum append must succeed");
        assert_eq!(state.input, "01 03 00 00 00 02 C4 0B");
        assert!(state.checksum_error.is_none());
    }

    #[test]
    fn test_macro_quick_send_emits_payload_and_crud_updates_library() {
        let mut state = SendPanelState::default();
        let initial_count = state.total_macro_count();
        assert!(initial_count >= 4, "default starter macros must be loaded");

        // 1. Add a new group
        let group_idx = state
            .add_macro_group("电机控制")
            .expect("adding valid macro group must succeed");
        assert_eq!(state.selected_macro_group, group_idx);
        assert_eq!(state.macro_library.groups[group_idx].name, "电机控制");
        assert!(
            state.add_macro_group("电机控制").is_err(),
            "duplicate group name must be rejected"
        );

        // 2. Add ASCII and HEX commands
        let ascii_id = state
            .add_macro_command(
                group_idx,
                "使能电机",
                "MOTOR EN=1",
                MacroSendMode::Ascii,
                MacroLineEnding::CrLf,
                "开启驱动使能",
            )
            .expect("adding ASCII macro must succeed");
        let hex_id = state
            .add_macro_command(
                group_idx,
                "Modbus 读寄存器",
                "01 03 00 00 00 02 C4 0B",
                MacroSendMode::Hex,
                MacroLineEnding::None,
                "",
            )
            .expect("adding HEX macro must succeed");
        assert_eq!(state.total_macro_count(), initial_count + 2);

        // Invalid HEX macro is rejected without corrupting library
        assert!(
            state
                .add_macro_command(
                    group_idx,
                    "坏指令",
                    "01 03 你好",
                    MacroSendMode::Hex,
                    MacroLineEnding::None,
                    ""
                )
                .is_err()
        );
        assert_eq!(state.total_macro_count(), initial_count + 2);

        // 3. Trigger quick-send action for both ASCII and HEX commands
        let ascii_cmd = state.macro_library.groups[group_idx]
            .commands
            .iter()
            .find(|c| c.id == ascii_id)
            .expect("ascii command present")
            .clone();
        let ascii_action = build_macro_send_action(&ascii_cmd).expect("build ascii send action");
        assert_eq!(
            ascii_action,
            SendAction::SendOnce {
                payload: b"MOTOR EN=1\r\n".to_vec(),
                raw_input: "MOTOR EN=1".to_string(),
                mode: SendMode::Ascii,
            }
        );

        let hex_cmd = state.macro_library.groups[group_idx]
            .commands
            .iter()
            .find(|c| c.id == hex_id)
            .expect("hex command present")
            .clone();
        let hex_action = build_macro_send_action(&hex_cmd).expect("build hex send action");
        assert_eq!(
            hex_action,
            SendAction::SendOnce {
                payload: vec![0x01, 0x03, 0x00, 0x00, 0x00, 0x02, 0xC4, 0x0B],
                raw_input: "01 03 00 00 00 02 C4 0B".to_string(),
                mode: SendMode::Hex,
            }
        );

        // 4. Load macro into compose editor
        state.active_view = SendPanelView::Macros;
        state.load_macro_into_compose(&hex_cmd);
        assert_eq!(state.active_view, SendPanelView::Compose);
        assert_eq!(state.mode, SendMode::Hex);
        assert_eq!(state.line_ending, LineEnding::None);
        assert_eq!(state.input, "01 03 00 00 00 02 C4 0B");

        // 5. Delete macro command
        assert!(state.delete_macro_command(group_idx, &ascii_id));
        assert!(!state.delete_macro_command(group_idx, &ascii_id));
        assert_eq!(state.total_macro_count(), initial_count + 1);
    }

    #[test]
    fn test_parse_periodic_interval_ms_bounds() {
        assert_eq!(parse_periodic_interval_ms("1"), Ok(1));
        assert_eq!(parse_periodic_interval_ms(" 250 "), Ok(250));
        assert_eq!(
            parse_periodic_interval_ms("86400000"),
            Ok(MAX_PERIODIC_INTERVAL_MS)
        );
        assert!(parse_periodic_interval_ms("0").is_err());
        assert!(parse_periodic_interval_ms("").is_err());
        assert!(parse_periodic_interval_ms("-10").is_err());
        assert!(parse_periodic_interval_ms("abc").is_err());

        let over_max = parse_periodic_interval_ms("86400001")
            .expect_err("86_400_001 ms must exceed 24-hour upper bound");
        assert!(over_max.contains("24 小时"));

        let u64_max_str = u64::MAX.to_string();
        let huge_err = parse_periodic_interval_ms(&u64_max_str)
            .expect_err("u64::MAX ms must be rejected safely");
        assert!(huge_err.contains("24 小时"));
    }

    #[test]
    fn test_record_history_deduplicates_and_caps_size() {
        let mut history = Vec::new();
        record_history(&mut history, "", 3);
        assert!(history.is_empty());

        record_history(&mut history, "AT", 3);
        record_history(&mut history, "AT+VER", 3);
        record_history(&mut history, "AT+RST", 3);
        assert_eq!(history, vec!["AT+RST", "AT+VER", "AT"]);

        // Re-sending existing entry promotes it to top without duplicating
        record_history(&mut history, "AT", 3);
        assert_eq!(history, vec!["AT", "AT+RST", "AT+VER"]);

        // Overflow evicts oldest entry
        record_history(&mut history, "AT+INFO", 3);
        assert_eq!(history, vec!["AT+INFO", "AT", "AT+RST"]);
    }

    #[test]
    fn test_send_panel_responsive_layout_zero_overlap_and_zero_bottom_clipping() {
        let scenarios = [
            // (label, pane_width, pane_height, periodic_running, hex_invalid)
            ("ultra_narrow_340_left", 340.0_f32, 200.0_f32, false, false),
            (
                "tight_395_inline_byte_count",
                395.0_f32,
                195.0_f32,
                false,
                false,
            ),
            (
                "small_920x660_left_430x195",
                430.0_f32,
                195.0_f32,
                false,
                false,
            ),
            (
                "small_920x660_left_430x205_hex_err",
                430.0_f32,
                205.0_f32,
                false,
                true,
            ),
            (
                "default_1280_right_530x360",
                530.0_f32,
                360.0_f32,
                false,
                false,
            ),
            (
                "default_1280_right_periodic",
                530.0_f32,
                360.0_f32,
                true,
                false,
            ),
            (
                "default_1280_right_hex_err",
                530.0_f32,
                360.0_f32,
                false,
                true,
            ),
            ("wide_1600_right", 670.0_f32, 400.0_f32, false, false),
            ("fullscreen_1920_right", 800.0_f32, 460.0_f32, false, false),
        ];

        let mut saw_right_aligned = false;
        let mut saw_inline_fallback = false;

        for (label, width, height, periodic, hex_invalid) in scenarios {
            let ctx = egui::Context::default();
            theme::install_fonts_and_theme(&ctx, ThemeMode::Light);
            let palette = ThemePalette::for_mode(ThemeMode::Light);
            let mut state = SendPanelState {
                input: if hex_invalid {
                    "AA 55 ZZ".to_string()
                } else {
                    "AT+GMR\nLINE2\nLINE3\nLINE4".to_string()
                },
                mode: if hex_invalid {
                    SendMode::Hex
                } else {
                    SendMode::Ascii
                },
                ..SendPanelState::default()
            };
            let mut probe = SendPanelLayoutProbe::default();
            let screen_rect =
                egui::Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::new(width, height));

            let raw_input = egui::RawInput {
                screen_rect: Some(screen_rect),
                ..Default::default()
            };
            let mut out = ctx.run_ui(raw_input, |ui| {
                egui::CentralPanel::default()
                    .frame(
                        egui::Frame::central_panel(ui.style())
                            .fill(palette.bg_panel)
                            .inner_margin(egui::Margin::same(10)),
                    )
                    .show(ui, |ui| {
                        render_send_panel_inner(
                            ui,
                            &mut state,
                            &TransportState::Connected,
                            periodic,
                            false,
                            &palette,
                            Some(&mut probe),
                        )
                    });
            });
            out.textures_delta.clear();

            // Strictly assert Row 0 and Row 1 against fixed `screen_rect`
            for (row_tag, controls) in [
                ("row0", &probe.row0_controls),
                ("row1", &probe.row1_controls),
            ] {
                for (name, rect) in controls {
                    assert!(
                        rect.left() >= screen_rect.left() - 0.5
                            && rect.right() <= screen_rect.right() + 0.5,
                        "{label}: {row_tag} '{name}' overflowed screen_rect! rect={rect:?}, screen={screen_rect:?}"
                    );
                }
                for i in 0..controls.len() {
                    for j in (i + 1)..controls.len() {
                        let (na, ra) = controls[i];
                        let (nb, rb) = controls[j];
                        assert!(
                            !ra.intersects(rb),
                            "{label}: {row_tag} '{na}' ({ra:?}) overlaps '{nb}' ({rb:?})"
                        );
                    }
                }
            }

            // Row 3 zero overlap, horizontal bounds, and ZERO vertical bottom clipping against `screen_rect`
            let expected_row3 = if hex_invalid { 4 } else { 3 };
            assert_eq!(
                probe.row3_controls.len(),
                expected_row3,
                "{label}: expected {expected_row3} Row 3 controls, got {:?}",
                probe.row3_controls
            );
            for (name, rect) in &probe.row3_controls {
                assert!(
                    rect.left() >= screen_rect.left() - 0.5
                        && rect.right() <= screen_rect.right() + 0.5,
                    "{label}: row3 '{name}' overflowed horizontally: rect={rect:?}, screen={screen_rect:?}"
                );
                assert!(
                    rect.bottom() <= screen_rect.bottom() - 1.0,
                    "{label}: row3 '{name}' clipped at screen bottom! rect={rect:?}, screen={screen_rect:?}, input_frame={:?}",
                    probe.input_frame_rect
                );
            }
            for i in 0..probe.row3_controls.len() {
                for j in (i + 1)..probe.row3_controls.len() {
                    let (na, ra) = probe.row3_controls[i];
                    let (nb, rb) = probe.row3_controls[j];
                    assert!(
                        !ra.intersects(rb),
                        "{label}: row3 '{na}' ({ra:?}) overlaps '{nb}' ({rb:?})"
                    );
                }
            }

            if !hex_invalid {
                if probe.byte_count_right_aligned {
                    saw_right_aligned = true;
                } else {
                    saw_inline_fallback = true;
                }
            }
        }

        assert!(
            saw_right_aligned && saw_inline_fallback,
            "expected send panel tests to cover both right-align ({saw_right_aligned}) and inline-fallback ({saw_inline_fallback}) byte-count paths"
        );
    }

    #[test]
    fn test_send_panel_with_macros_headless_layout_zero_overlap_light_and_dark() {
        let long_name_40 = "超长指令".repeat(10);
        assert_eq!(long_name_40.chars().count(), 40);

        let scenarios = [
            // (label, width, height, view, mode, periodic, long_macro_name)
            (
                "compact_380x360_compose_hex",
                380.0_f32,
                360.0_f32,
                SendPanelView::Compose,
                SendMode::Hex,
                false,
                false,
            ),
            (
                "compact_380x360_macros_long_name",
                380.0_f32,
                360.0_f32,
                SendPanelView::Macros,
                SendMode::Ascii,
                false,
                true,
            ),
            (
                "periodic_hex_440x215",
                440.0_f32,
                215.0_f32,
                SendPanelView::Compose,
                SendMode::Hex,
                true,
                false,
            ),
            (
                "standard_560x420_compose_hex",
                560.0_f32,
                420.0_f32,
                SendPanelView::Compose,
                SendMode::Hex,
                false,
                false,
            ),
            (
                "standard_560x420_macros_long_name",
                560.0_f32,
                420.0_f32,
                SendPanelView::Macros,
                SendMode::Ascii,
                false,
                true,
            ),
        ];

        for theme_mode in [ThemeMode::Light, ThemeMode::Dark] {
            for (label, width, height, active_view, send_mode, is_periodic, use_long_name) in
                scenarios
            {
                let ctx = egui::Context::default();
                theme::install_fonts_and_theme(&ctx, theme_mode);
                let palette = ThemePalette::for_mode(theme_mode);
                let mut state = SendPanelState {
                    input: "01 03 00 00 00 02".to_string(),
                    mode: send_mode,
                    active_view,
                    ..SendPanelState::default()
                };
                if use_long_name {
                    state.macro_library.groups[0].commands[0].name = long_name_40.clone();
                    let detail =
                        format_macro_hover_detail(&state.macro_library.groups[0].commands[0]);
                    assert!(
                        detail.contains(&format!("名称: {long_name_40}")),
                        "hover detail must include full command name: {detail}"
                    );
                }
                let mut probe = SendPanelLayoutProbe::default();
                let screen_rect =
                    egui::Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::new(width, height));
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
                                render_send_panel_inner(
                                    ui,
                                    &mut state,
                                    &TransportState::Connected,
                                    is_periodic,
                                    false,
                                    &palette,
                                    Some(&mut probe),
                                )
                            });
                    },
                );
                out.textures_delta.clear();

                let groups: [(&str, &[(&str, egui::Rect)]); 6] = [
                    ("row0", &probe.row0_controls),
                    ("row1", &probe.row1_controls),
                    ("row3", &probe.row3_controls),
                    ("macro_toolbar", &probe.macro_toolbar_controls),
                    ("macro_form", &probe.macro_form_controls),
                    ("macro_card", &probe.macro_first_card_controls),
                ];
                for (group_name, controls) in groups {
                    for (name, rect) in controls {
                        assert!(
                            rect.left() >= screen_rect.left() - 0.5
                                && rect.right() <= screen_rect.right() + 0.5
                                && rect.bottom() <= screen_rect.bottom() - 0.5,
                            "{theme_mode:?} {label} {group_name} '{name}' overflowed screen_rect: rect={rect:?}, screen={screen_rect:?}"
                        );
                    }
                    for i in 0..controls.len() {
                        for j in (i + 1)..controls.len() {
                            let (na, ra) = controls[i];
                            let (nb, rb) = controls[j];
                            assert!(
                                !ra.intersects(rb),
                                "{theme_mode:?} {label} {group_name}: '{na}' ({ra:?}) overlaps '{nb}' ({rb:?})"
                            );
                        }
                    }
                }

                if active_view == SendPanelView::Compose {
                    assert!(
                        probe
                            .row3_controls
                            .iter()
                            .any(|(n, _)| *n == "checksum_menu"),
                        "{theme_mode:?} {label}: Hex compose view must expose checksum menu"
                    );
                } else {
                    assert!(
                        probe.macro_toolbar_controls.len() >= 5,
                        "{theme_mode:?} {label}: macro toolbar controls missing"
                    );
                    assert!(
                        probe.macro_form_controls.len() >= 6,
                        "{theme_mode:?} {label}: macro quick-add form controls missing"
                    );
                    assert_eq!(
                        probe.macro_first_card_controls.len(),
                        6,
                        "{theme_mode:?} {label}: first starter macro card controls missing"
                    );
                }
            }
        }

        // Verify stale `macro_error` clears when switching views and when editing `new_group_name_input`
        let ctx = egui::Context::default();
        theme::install_fonts_and_theme(&ctx, ThemeMode::Light);
        let palette = ThemePalette::for_mode(ThemeMode::Light);
        let screen_rect =
            egui::Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::new(560.0, 420.0));
        let mut state = SendPanelState {
            active_view: SendPanelView::Compose,
            macro_error: Some("指令内容与尾缀不能同时为空".to_string()),
            ..SendPanelState::default()
        };
        let mut probe = SendPanelLayoutProbe::default();
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen_rect),
                time: Some(0.0),
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    render_send_panel_inner(
                        ui,
                        &mut state,
                        &TransportState::Connected,
                        false,
                        false,
                        &palette,
                        Some(&mut probe),
                    )
                });
            },
        );
        out.textures_delta.clear();

        let macros_tab_pos = probe
            .row0_controls
            .iter()
            .find(|(n, _)| *n == "view_macros")
            .expect("view_macros rect")
            .1
            .center();
        for (step, pressed) in [(0, true), (1, false)] {
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen_rect),
                    time: Some(0.05 + step as f64 * 0.02),
                    events: vec![
                        egui::Event::PointerMoved(macros_tab_pos),
                        egui::Event::PointerButton {
                            pos: macros_tab_pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        render_send_panel_inner(
                            ui,
                            &mut state,
                            &TransportState::Connected,
                            false,
                            false,
                            &palette,
                            Some(&mut probe),
                        )
                    });
                },
            );
            out.textures_delta.clear();
        }
        assert_eq!(state.active_view, SendPanelView::Macros);
        assert_eq!(
            state.macro_error, None,
            "switching from Compose to Macros must clear stale macro_error"
        );

        // Set a group error, click into `new_group_name_input`, and type text -> clears `macro_error`
        state.macro_error = Some("分组名称不能为空".to_string());
        let mut macros_probe = SendPanelLayoutProbe::default();
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen_rect),
                time: Some(0.15),
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    render_send_panel_inner(
                        ui,
                        &mut state,
                        &TransportState::Connected,
                        false,
                        false,
                        &palette,
                        Some(&mut macros_probe),
                    )
                });
            },
        );
        out.textures_delta.clear();
        let group_input_pos = macros_probe
            .macro_toolbar_controls
            .iter()
            .find(|(n, _)| *n == "new_group_input")
            .expect("new_group_input rect")
            .1
            .center();
        for (step, evs) in [
            (
                0,
                vec![
                    egui::Event::PointerMoved(group_input_pos),
                    egui::Event::PointerButton {
                        pos: group_input_pos,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            ),
            (
                1,
                vec![egui::Event::PointerButton {
                    pos: group_input_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                }],
            ),
            (2, vec![egui::Event::Text("新组".to_string())]),
        ] {
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen_rect),
                    time: Some(0.20 + step as f64 * 0.02),
                    events: evs,
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        render_send_panel_inner(
                            ui,
                            &mut state,
                            &TransportState::Connected,
                            false,
                            false,
                            &palette,
                            None,
                        )
                    });
                },
            );
            out.textures_delta.clear();
        }
        assert_eq!(state.new_group_name_input, "新组");
        assert_eq!(
            state.macro_error, None,
            "typing in new_group_name_input must clear stale macro_error"
        );
    }

    #[test]
    fn test_send_panel_read_only_mode_blocks_ctrl_enter_shortcut() {
        let ctx = egui::Context::default();
        theme::install_fonts_and_theme(&ctx, ThemeMode::Light);
        let palette = ThemePalette::for_mode(ThemeMode::Light);
        let mut state = SendPanelState {
            input: "PING".to_string(),
            ..SendPanelState::default()
        };
        let screen_rect =
            egui::Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::new(640.0, 240.0));

        let mut emitted_read_only = Vec::new();
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen_rect),
                events: vec![egui::Event::Key {
                    key: egui::Key::Enter,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::COMMAND,
                }],
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    emitted_read_only = render_send_panel(
                        ui,
                        &mut state,
                        &TransportState::Connected,
                        false,
                        true,
                        &palette,
                    );
                });
            },
        );
        out.textures_delta.clear();
        assert!(
            emitted_read_only.is_empty(),
            "read-only replay mode must block Ctrl+Enter transmit shortcut, got {emitted_read_only:?}"
        );
    }

    #[test]
    fn test_hex_mode_auto_switches_line_ending_to_none_and_restores_ascii_ending() {
        let mut state = SendPanelState {
            mode: SendMode::Ascii,
            line_ending: LineEnding::Lf,
            last_ascii_line_ending: LineEnding::Lf,
            ..SendPanelState::default()
        };

        // Switching Ascii -> Hex remembers Lf and auto-switches line ending to None
        state.set_mode(SendMode::Hex);
        assert_eq!(state.mode, SendMode::Hex);
        assert_eq!(state.line_ending, LineEnding::None);
        assert_eq!(state.last_ascii_line_ending, LineEnding::Lf);

        // Binary Modbus RTU payload in Hex mode must NOT append 0D 0A
        let payload = build_tx_payload("01 03 00 00 00 02 C4 0B", state.mode, state.line_ending)
            .expect("valid hex");
        assert_eq!(
            payload,
            vec![0x01, 0x03, 0x00, 0x00, 0x00, 0x02, 0xC4, 0x0B]
        );

        // Switching Hex -> Ascii restores remembered Lf
        state.set_mode(SendMode::Ascii);
        assert_eq!(state.mode, SendMode::Ascii);
        assert_eq!(state.line_ending, LineEnding::Lf);

        // Also verify clicking HEX & ASCII in the headless UI triggers the same auto-switch
        let ctx = egui::Context::default();
        theme::install_fonts_and_theme(&ctx, ThemeMode::Light);
        let palette = ThemePalette::for_mode(ThemeMode::Light);
        let screen_rect =
            egui::Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::new(640.0, 240.0));
        let mut probe = SendPanelLayoutProbe::default();
        let mut out0 = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen_rect),
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let _ = render_send_panel_inner(
                        ui,
                        &mut state,
                        &TransportState::Connected,
                        false,
                        false,
                        &palette,
                        Some(&mut probe),
                    );
                });
            },
        );
        out0.textures_delta.clear();

        let hex_center = probe
            .row1_controls
            .iter()
            .find(|(name, _)| *name == "hex")
            .expect("hex control")
            .1
            .center();
        for pressed in [true, false] {
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen_rect),
                    events: vec![egui::Event::PointerButton {
                        pos: hex_center,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    }],
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        let _ = render_send_panel(
                            ui,
                            &mut state,
                            &TransportState::Connected,
                            false,
                            false,
                            &palette,
                        );
                    });
                },
            );
            out.textures_delta.clear();
        }
        assert_eq!(state.mode, SendMode::Hex);
        assert_eq!(state.line_ending, LineEnding::None);

        // Verify New Macro form also defaults Hex -> None and Ascii -> CrLf
        state.active_view = SendPanelView::Macros;
        state.new_macro_mode = MacroSendMode::Ascii;
        state.new_macro_line_ending = MacroLineEnding::CrLf;
        let mut macro_probe = SendPanelLayoutProbe::default();
        let mut out_m = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen_rect),
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let _ = render_send_panel_inner(
                        ui,
                        &mut state,
                        &TransportState::Connected,
                        false,
                        false,
                        &palette,
                        Some(&mut macro_probe),
                    );
                });
            },
        );
        out_m.textures_delta.clear();
        let macro_hex_center = macro_probe
            .macro_form_controls
            .iter()
            .find(|(name, _)| *name == "new_hex")
            .expect("new_hex control")
            .1
            .center();
        for pressed in [true, false] {
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen_rect),
                    events: vec![egui::Event::PointerButton {
                        pos: macro_hex_center,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    }],
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        let _ = render_send_panel(
                            ui,
                            &mut state,
                            &TransportState::Connected,
                            false,
                            false,
                            &palette,
                        );
                    });
                },
            );
            out.textures_delta.clear();
        }
        assert_eq!(state.new_macro_mode, MacroSendMode::Hex);
        assert_eq!(state.new_macro_line_ending, MacroLineEnding::None);
    }

    #[test]
    fn test_ctrl_enter_does_not_fire_without_send_input_focus() {
        let ctx = egui::Context::default();
        theme::install_fonts_and_theme(&ctx, ThemeMode::Light);
        let palette = ThemePalette::for_mode(ThemeMode::Light);
        let mut state = SendPanelState {
            input: "AT".to_string(),
            mode: SendMode::Ascii,
            line_ending: LineEnding::CrLf,
            ..SendPanelState::default()
        };
        let screen_rect =
            egui::Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::new(640.0, 240.0));

        // 1. Ctrl+Enter WITHOUT send input focus (e.g., focus is elsewhere) MUST NOT fire SendOnce
        let mut probe = SendPanelLayoutProbe::default();
        let mut emitted_unfocused = Vec::new();
        let mut out1 = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen_rect),
                events: vec![egui::Event::Key {
                    key: egui::Key::Enter,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::COMMAND,
                }],
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    emitted_unfocused = render_send_panel_inner(
                        ui,
                        &mut state,
                        &TransportState::Connected,
                        false,
                        false,
                        &palette,
                        Some(&mut probe),
                    );
                });
            },
        );
        out1.textures_delta.clear();
        assert!(
            emitted_unfocused.is_empty(),
            "Ctrl+Enter without send_compose_input focus must NEVER fire serial TX, got {emitted_unfocused:?}"
        );

        // 2. Click inside the send TextEdit widget to focus it
        let input_center = probe.input_edit_rect.expect("input_edit_rect").center();
        for pressed in [true, false] {
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen_rect),
                    events: vec![egui::Event::PointerButton {
                        pos: input_center,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    }],
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        let _ = render_send_panel(
                            ui,
                            &mut state,
                            &TransportState::Connected,
                            false,
                            false,
                            &palette,
                        );
                    });
                },
            );
            out.textures_delta.clear();
        }

        // 3. Type "+VER" and press Ctrl+Enter on the same frame -> fires SendOnce with POST-edit payload!
        let mut emitted_focused = Vec::new();
        let mut out2 = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen_rect),
                events: vec![
                    egui::Event::Text("+VER".to_string()),
                    egui::Event::Key {
                        key: egui::Key::Enter,
                        physical_key: None,
                        pressed: true,
                        repeat: false,
                        modifiers: egui::Modifiers::COMMAND,
                    },
                ],
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    emitted_focused = render_send_panel(
                        ui,
                        &mut state,
                        &TransportState::Connected,
                        false,
                        false,
                        &palette,
                    );
                });
            },
        );
        out2.textures_delta.clear();
        assert_eq!(state.input, "AT+VER");
        assert_eq!(
            emitted_focused,
            vec![SendAction::SendOnce {
                payload: b"AT+VER\r\n".to_vec(),
                raw_input: "AT+VER".to_string(),
                mode: SendMode::Ascii,
            }],
            "focused Ctrl+Enter must transmit POST-edit payload"
        );
    }

    #[test]
    fn test_send_history_restores_original_send_mode() {
        let mut state = SendPanelState {
            mode: SendMode::Ascii,
            line_ending: LineEnding::Lf,
            last_ascii_line_ending: LineEnding::Lf,
            ..SendPanelState::default()
        };

        record_history_with_mode(
            &mut state.history,
            &mut state.history_modes,
            "AT+VER",
            SendMode::Ascii,
            MAX_SEND_HISTORY,
        );
        record_history_with_mode(
            &mut state.history,
            &mut state.history_modes,
            "01 03 00 00 00 02 C4 0B",
            SendMode::Hex,
            MAX_SEND_HISTORY,
        );
        assert_eq!(state.history, vec!["01 03 00 00 00 02 C4 0B", "AT+VER"]);
        assert_eq!(state.history_modes, vec![SendMode::Hex, SendMode::Ascii]);

        // Selecting index 0 (HEX entry) switches mode to Hex & line ending to None
        assert!(state.select_history_entry(0));
        assert_eq!(state.mode, SendMode::Hex);
        assert_eq!(state.line_ending, LineEnding::None);
        assert_eq!(state.input, "01 03 00 00 00 02 C4 0B");

        // Selecting index 1 (ASCII entry) restores Ascii mode & remembered Lf line ending
        assert!(state.select_history_entry(1));
        assert_eq!(state.mode, SendMode::Ascii);
        assert_eq!(state.line_ending, LineEnding::Lf);
        assert_eq!(state.input, "AT+VER");

        // Re-recording an existing entry moves it to front and updates its recorded mode
        record_history_with_mode(
            &mut state.history,
            &mut state.history_modes,
            "AT+VER",
            SendMode::Ascii,
            MAX_SEND_HISTORY,
        );
        assert_eq!(state.history, vec!["AT+VER", "01 03 00 00 00 02 C4 0B"]);
        assert_eq!(state.history_modes, vec![SendMode::Ascii, SendMode::Hex]);
    }
}
