//! Top workbench toolbar: Serial / Simulator / Offline Replay 3-mode switcher, port discovery,
//! VID:PID reconnect matching, preset + custom baud rate validation, framing parameters, live
//! DTR/RTS control, virtual simulator controls, and offline recording playback bar.

use std::path::PathBuf;

use baudcraft_core::{
    DataBits, FlowControlMode, PRESET_BAUD_RATES, ParityMode, PortInfo, ProtocolKind,
    ReplayProgress, SerialConfig, StopBitsMode, TransportState,
};
use egui::{CornerRadius, RichText, Stroke, Vec2};

use crate::app::WorkspacePreset;
use crate::theme::{self, ThemeMode, ThemePalette};

/// Active top-level transport operating mode in the workbench toolbar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum AppTransportMode {
    #[default]
    Serial,
    Simulator,
    Replay,
}

/// Read-only virtual simulator state passed to [`render_toolbar`] and the bottom status bar.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SimulatorToolbarView {
    pub active: bool,
    pub streaming: bool,
    pub stream_frames: u64,
    pub tx_loopback: bool,
}

/// Supported playback speed multipliers in the offline replay toolbar.
pub const REPLAY_SPEED_OPTIONS: &[f64] = &[0.25, 0.5, 1.0, 2.0, 5.0, 10.0];

/// Read-only replay session state passed to [`render_toolbar`].
#[derive(Debug, Clone, Copy, Default)]
pub struct ReplayToolbarView<'a> {
    pub active: bool,
    pub loading: bool,
    pub source_label: Option<&'a str>,
    pub progress: Option<ReplayProgress>,
}

/// Minimum remaining horizontal width required to right-align the utility controls
/// (`重置布局` + theme toggle) on the current toolbar row without overlapping preceding widgets.
pub const RIGHT_CONTROLS_MIN_WIDTH: f32 = 188.0;

/// Minimum toolbar inner width required to fit all Serial-mode controls cleanly on a single row
/// when using a preset baud rate.
pub const SINGLE_ROW_MIN_WIDTH: f32 = 1500.0;

/// Minimum toolbar inner width required to fit all Serial-mode controls cleanly on a single row
/// when the inline custom baud input is expanded (disconnected).
pub const SINGLE_ROW_CUSTOM_MIN_WIDTH: f32 = 1600.0;

/// Minimum toolbar inner width required to fit all Serial-mode controls cleanly on a single row
/// when both the inline custom baud input and the live "应用" button are visible.
pub const SINGLE_ROW_CUSTOM_CONNECTED_MIN_WIDTH: f32 = 1650.0;

/// Minimum toolbar inner width required to fit Simulator-mode controls cleanly on a single row.
pub const SIMULATOR_SINGLE_ROW_MIN_WIDTH: f32 = 1320.0;

/// Returns `true` when Simulator mode has enough horizontal room for a single crisp toolbar row.
#[must_use]
pub fn should_use_single_row_simulator_toolbar(available_width: f32) -> bool {
    available_width.is_finite() && available_width >= SIMULATOR_SINGLE_ROW_MIN_WIDTH
}

/// Minimum toolbar inner width required to fit Replay-mode controls on one row while idle.
pub const REPLAY_IDLE_SINGLE_ROW_MIN_WIDTH: f32 = 1040.0;

/// Minimum toolbar inner width required to fit Replay-mode controls on one row while a recording
/// is actively loaded (including playback controls and interactive seek slider).
pub const REPLAY_ACTIVE_SINGLE_ROW_MIN_WIDTH: f32 = 1480.0;

/// Returns `true` when Replay mode has enough horizontal room for a single crisp toolbar row.
#[must_use]
pub fn should_use_single_row_replay_toolbar(available_width: f32, replay_active: bool) -> bool {
    if !available_width.is_finite() {
        return false;
    }
    let threshold = if replay_active {
        REPLAY_ACTIVE_SINGLE_ROW_MIN_WIDTH
    } else {
        REPLAY_IDLE_SINGLE_ROW_MIN_WIDTH
    };
    available_width >= threshold
}

/// Returns `true` when `available_width` on the current toolbar row is wide enough to safely
/// right-align the utility controls; otherwise callers must emit them inline so
/// `horizontal_wrapped` wraps cleanly without overlap.
#[must_use]
pub fn should_right_align_utility_controls(available_width: f32) -> bool {
    available_width.is_finite() && available_width >= RIGHT_CONTROLS_MIN_WIDTH
}

/// Returns `true` when the toolbar has enough width to render all controls on one crisp row
/// without wrapping or crowding; below this threshold the toolbar switches deterministically
/// to its balanced semantic two-row layout.
#[must_use]
pub fn should_use_single_row_toolbar(
    available_width: f32,
    show_custom_input: bool,
    is_connected: bool,
) -> bool {
    if !available_width.is_finite() {
        return false;
    }
    let threshold = if show_custom_input {
        if is_connected {
            SINGLE_ROW_CUSTOM_CONNECTED_MIN_WIDTH
        } else {
            SINGLE_ROW_CUSTOM_MIN_WIDTH
        }
    } else {
        SINGLE_ROW_MIN_WIDTH
    };
    available_width >= threshold
}

/// User-triggered actions emitted by the top toolbar for the application controller.
#[derive(Debug, Clone, PartialEq)]
pub enum ToolbarAction {
    SetTransportMode(AppTransportMode),
    RefreshPorts,
    Connect,
    Disconnect,
    SetDtr(bool),
    SetRts(bool),
    ApplyBaudRate(u32),
    SetProtocol(ProtocolKind),
    SetWorkspacePreset(WorkspacePreset),
    SimStart,
    SimStop,
    SimInjectOnce,
    SimToggleStream,
    OpenReplayFile(PathBuf),
    ReplayPlay,
    ReplayPause,
    ReplaySetSpeed(f64),
    ReplaySetLoop(bool),
    ReplaySeekRatio(f64),
    CloseReplay,
    ResetLayout,
    ToggleTheme,
}

/// Persistent UI state for the top serial & offline replay bar.
#[derive(Debug, Clone)]
pub struct ToolbarState {
    pub ports: Vec<PortInfo>,
    pub last_connected_identity: Option<PortInfo>,
    pub baud_input: String,
    pub baud_error: Option<String>,
    pub custom_baud_mode: bool,
    pub dtr_active: bool,
    pub rts_active: bool,
    pub replay_seek_draft: Option<f64>,
}

impl Default for ToolbarState {
    fn default() -> Self {
        let default_cfg = SerialConfig::default();
        Self {
            ports: Vec::new(),
            last_connected_identity: None,
            baud_input: default_cfg.baud_rate.to_string(),
            baud_error: None,
            custom_baud_mode: !PRESET_BAUD_RATES.contains(&default_cfg.baud_rate),
            dtr_active: default_cfg.initial_dtr,
            rts_active: default_cfg.initial_rts,
            replay_seek_draft: None,
        }
    }
}

impl ToolbarState {
    /// Synchronizes `baud_input`, clears any validation error, and reflects whether `baud_rate`
    /// is outside the preset table.
    pub fn sync_baud_from_config(&mut self, baud_rate: u32) {
        self.baud_input = baud_rate.to_string();
        self.baud_error = None;
        self.custom_baud_mode = !PRESET_BAUD_RATES.contains(&baud_rate);
    }

    /// Selects a standard preset baud rate and collapses the inline custom input box.
    pub fn select_preset_baud(&mut self, baud_rate: u32) {
        self.baud_input = baud_rate.to_string();
        self.baud_error = None;
        self.custom_baud_mode = false;
    }

    /// Expands the inline custom numeric baud input box.
    pub fn enter_custom_baud_mode(&mut self) {
        self.custom_baud_mode = true;
    }

    /// Re-validates `baud_input` and updates `config.baud_rate` when valid (and disconnected).
    pub fn validate_baud_input(&mut self) -> Result<u32, String> {
        match parse_custom_baud_rate(&self.baud_input) {
            Ok(rate) => {
                self.baud_error = None;
                Ok(rate)
            }
            Err(err) => {
                self.baud_error = Some(err.clone());
                Err(err)
            }
        }
    }

    /// Updates the discovered port list during normal refresh, tracking hardware identity
    /// (`VID:PID` / serial number / description) even if the old `COMx` number was reassigned
    /// or taken over by a different adapter.
    pub fn apply_discovered_ports(
        &mut self,
        ports: Vec<PortInfo>,
        config: &mut SerialConfig,
    ) -> Option<String> {
        self.ports = ports;

        // First honor known hardware identity if present so a USB adapter that moved COM numbers
        // (even while another chip occupied the old COM name) is tracked accurately.
        if let Some(ref target) = self.last_connected_identity
            && let Some(matched) = match_reconnect_port(target, &self.ports)
        {
            let previous_name = config.port_name.clone();
            config.port_name = matched.port_name.clone();
            self.last_connected_identity = Some(matched.clone());
            if !previous_name.is_empty() && previous_name != matched.port_name {
                return Some(format!(
                    "已按设备标识自动匹配重连端口: {} -> {}",
                    previous_name, matched.port_name
                ));
            }
            return None;
        }

        // If no hardware identity matched, keep the currently selected port if it still exists
        // and no conflicting USB VID:PID identity was expected.
        if self
            .last_connected_identity
            .as_ref()
            .is_none_or(|id| id.vid_pid.is_none())
            && !config.port_name.is_empty()
            && self.ports.iter().any(|p| p.port_name == config.port_name)
        {
            return None;
        }

        // Fall back to the first enumerated port for manual selection convenience, else clear.
        if let Some(first) = self.ports.first() {
            config.port_name = first.port_name.clone();
        } else {
            config.port_name.clear();
        }
        None
    }

    /// Strictly resolves the target port for one-click reconnect after an error/disconnect.
    ///
    /// - Prioritizes [`match_reconnect_port`] against `last_connected_identity` (`VID:PID`, serial
    ///   number, description) even when the old `COMx` name is now occupied by a different chip.
    /// - **Never** falls back to an unrelated `ports.first()` device when the original hardware is
    ///   absent; returns `Err` so the app stays safely in error state without opening the wrong port.
    /// - When no USB hardware fingerprint existed (legacy/PCI/virtual port), matches strictly by
    ///   exact `port_name`.
    pub fn resolve_reconnect_target(
        &mut self,
        discovered: Vec<PortInfo>,
        config: &mut SerialConfig,
    ) -> Result<(String, Option<String>), String> {
        self.ports = discovered;

        if let Some(target) = self.last_connected_identity.clone() {
            if let Some(matched) = match_reconnect_port(&target, &self.ports).cloned() {
                let previous_name = if config.port_name.is_empty() {
                    target.port_name.clone()
                } else {
                    config.port_name.clone()
                };
                config.port_name = matched.port_name.clone();
                self.last_connected_identity = Some(matched.clone());
                let migration_notice =
                    if !previous_name.is_empty() && previous_name != matched.port_name {
                        Some(format!(
                            "已按硬件标识匹配到新端口: {} -> {}",
                            previous_name, matched.port_name
                        ))
                    } else {
                        None
                    };
                return Ok((matched.port_name, migration_notice));
            }

            let target_desc = match target.vid_pid {
                Some((vid, pid)) => format!("{} ({:04X}:{:04X})", target.port_name, vid, pid),
                None => target.port_name.clone(),
            };
            return Err(format!(
                "未检测到原设备 {target_desc}，请检查插接后重试（为防误连已拒绝连接其他串口）"
            ));
        }

        // No prior hardware identity: only reconnect if exact configured port_name is present
        let configured = config.port_name.trim();
        if !configured.is_empty()
            && let Some(found) = self
                .ports
                .iter()
                .find(|p| p.port_name == configured)
                .cloned()
        {
            self.last_connected_identity = Some(found.clone());
            return Ok((found.port_name, None));
        }

        Err("未检测到原设备，请检查插接后重试".to_string())
    }

    /// Records the hardware identity of the port currently selected in `config` before connecting.
    pub fn capture_identity_for_port(&mut self, port_name: &str) {
        if let Some(found) = self.ports.iter().find(|p| p.port_name == port_name) {
            self.last_connected_identity = Some(found.clone());
        } else if !port_name.trim().is_empty() {
            self.last_connected_identity = Some(PortInfo {
                port_name: port_name.trim().to_string(),
                description: String::new(),
                vid_pid: None,
                serial_number: None,
            });
        }
    }
}

/// Validates a user-entered custom baud rate string without mutating the caller's buffer.
///
/// Rejects empty strings, non-ASCII-digit characters, integer overflow, and zero (`<= 0`).
pub fn parse_custom_baud_rate(raw: &str) -> Result<u32, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("波特率不能为空，请输入正整数 (如 115200)".to_string());
    }
    if trimmed.starts_with('-') {
        return Err("波特率必须大于 0，不能为负数".to_string());
    }
    match trimmed.parse::<u32>() {
        Ok(0) => Err("波特率必须大于 0 bps".to_string()),
        Ok(rate) => Ok(rate),
        Err(_) => Err(format!(
            "无效波特率 \"{trimmed}\"：请输入 1..={} 范围内的整数",
            u32::MAX
        )),
    }
}

/// Formats a human-readable dropdown label combining port name, device description, and `VID:PID`.
#[must_use]
pub fn format_port_label(port: &PortInfo) -> String {
    match port.vid_pid {
        Some((vid, pid)) => {
            if port.description.is_empty() {
                format!("{} ({:04X}:{:04X})", port.port_name, vid, pid)
            } else {
                format!(
                    "{} — {} ({:04X}:{:04X})",
                    port.port_name, port.description, vid, pid
                )
            }
        }
        None => {
            if port.description.is_empty() {
                port.port_name.clone()
            } else {
                format!("{} — {}", port.port_name, port.description)
            }
        }
    }
}

/// Matches a previously connected port against a freshly enumerated list of ports after
/// hot-plug disconnect/reconnect, tracking USB adapters even if Windows reassigns `COMx`.
///
/// Priority order:
/// 1. Same `vid_pid` + same non-empty `serial_number` (unique hardware identity).
/// 2. Same `port_name` + same `vid_pid` (same physical port & adapter when serial number is absent
///    or non-conflicting).
/// 3. Unique compatible candidate with matching `vid_pid` (adapter moved to a new `COMx` number).
/// 4. Multiple compatible candidates sharing `vid_pid`: unique exact `description` match.
/// 5. Exact `port_name` match (for PCI/Bluetooth/virtual ports without `vid_pid`).
///
/// Safety guard: whenever `target.serial_number` is non-empty, Steps 2–4 strictly exclude any
/// candidate carrying a different non-empty `serial_number` so unplugging one adapter can never
/// reconnect to a different physical device sharing the same `VID:PID`.
#[must_use]
pub fn match_reconnect_port<'a>(
    target: &PortInfo,
    candidates: &'a [PortInfo],
) -> Option<&'a PortInfo> {
    if candidates.is_empty() {
        return None;
    }

    if let Some(target_vp) = target.vid_pid {
        let target_sn = target.serial_number.as_deref().filter(|s| !s.is_empty());
        let serial_compatible = |c: &PortInfo| -> bool {
            match (
                target_sn,
                c.serial_number.as_deref().filter(|s| !s.is_empty()),
            ) {
                (Some(expected), Some(actual)) => actual == expected,
                _ => true,
            }
        };

        // 1. Exact VID:PID + non-empty Serial Number match
        if let Some(expected_sn) = target_sn
            && let Some(found) = candidates.iter().find(|c| {
                c.vid_pid == Some(target_vp) && c.serial_number.as_deref() == Some(expected_sn)
            })
        {
            return Some(found);
        }

        // 2. Exact COM port name + VID:PID match (strictly excluding conflicting serial numbers)
        if let Some(found) = candidates.iter().find(|c| {
            c.port_name == target.port_name && c.vid_pid == Some(target_vp) && serial_compatible(c)
        }) {
            return Some(found);
        }

        // 3. Unique VID:PID match across non-conflicting candidates (handles changed COMx after replug)
        let vp_matches: Vec<&PortInfo> = candidates
            .iter()
            .filter(|c| c.vid_pid == Some(target_vp) && serial_compatible(c))
            .collect();
        if vp_matches.len() == 1 {
            return Some(vp_matches[0]);
        }

        // 4. Disambiguate multiple same-VID:PID non-conflicting adapters by unique description
        if vp_matches.len() > 1 && !target.description.is_empty() {
            let desc_matches: Vec<&PortInfo> = vp_matches
                .into_iter()
                .filter(|c| c.description == target.description)
                .collect();
            if desc_matches.len() == 1 {
                return Some(desc_matches[0]);
            }
        }

        // Known USB hardware identity was NOT found among candidates; never fall back to a
        // different chip or a different serial-numbered device sharing the same VID:PID.
        return None;
    }

    // 5. Legacy/non-USB port without VID:PID: exact port_name match only (never unrelated ports)
    if !target.port_name.is_empty()
        && let Some(found) = candidates.iter().find(|c| c.port_name == target.port_name)
    {
        return Some(found);
    }

    None
}

fn data_bits_label(bits: DataBits) -> &'static str {
    match bits {
        DataBits::Five => "5",
        DataBits::Six => "6",
        DataBits::Seven => "7",
        DataBits::Eight => "8",
    }
}

/// Returns the localized Chinese label for a serial parity mode.
#[must_use]
pub fn parity_label(parity: ParityMode) -> &'static str {
    match parity {
        ParityMode::None => "无校验",
        ParityMode::Odd => "奇校验",
        ParityMode::Even => "偶校验",
    }
}

fn stop_bits_label(stop: StopBitsMode) -> &'static str {
    match stop {
        StopBitsMode::One => "1",
        StopBitsMode::Two => "2",
    }
}

fn flow_control_label(flow: FlowControlMode) -> &'static str {
    match flow {
        FlowControlMode::None => "无流控",
        FlowControlMode::HardwareRtsCts => "硬件 RTS/CTS",
        FlowControlMode::SoftwareXonXoff => "软件 XON/XOFF",
    }
}

fn protocol_short_label(kind: ProtocolKind) -> &'static str {
    match kind {
        ProtocolKind::Raw => "Raw 透传",
        ProtocolKind::FireWater => "FireWater",
        ProtocolKind::JustFloat => "JustFloat",
        ProtocolKind::CustomTemplate => "自定义模板",
    }
}

fn protocol_menu_label(kind: ProtocolKind) -> &'static str {
    match kind {
        ProtocolKind::Raw => "Raw 透传",
        ProtocolKind::FireWater => "FireWater CSV",
        ProtocolKind::JustFloat => "JustFloat 二进制",
        ProtocolKind::CustomTemplate => "自定义协议模板",
    }
}

/// Renders the top workbench toolbar (Serial, Simulator, or Offline Replay mode) and collects
/// any emitted [`ToolbarAction`]s.
#[allow(clippy::too_many_arguments)]
pub fn render_toolbar(
    ui: &mut egui::Ui,
    state: &mut ToolbarState,
    config: &mut SerialConfig,
    app_mode: AppTransportMode,
    sim_view: SimulatorToolbarView,
    replay_view: ReplayToolbarView<'_>,
    transport_state: &TransportState,
    active_protocol: ProtocolKind,
    active_preset: WorkspacePreset,
    theme_mode: ThemeMode,
    palette: &ThemePalette,
) -> Vec<ToolbarAction> {
    render_toolbar_inner(
        ui,
        state,
        config,
        app_mode,
        sim_view,
        replay_view,
        transport_state,
        active_protocol,
        active_preset,
        theme_mode,
        palette,
        #[cfg(test)]
        None,
    )
}

#[cfg(test)]
#[derive(Default)]
struct ToolbarLayoutProbe {
    controls: Vec<(&'static str, egui::Rect)>,
    used_single_row: bool,
    used_right_align: bool,
}

#[cfg(test)]
impl ToolbarLayoutProbe {
    fn record(&mut self, name: &'static str, rect: egui::Rect) {
        self.controls.push((name, rect));
    }

    fn rect_of(&self, target: &str) -> Option<egui::Rect> {
        self.controls
            .iter()
            .find(|(name, _)| *name == target)
            .map(|(_, rect)| *rect)
    }

    /// Counts distinct horizontal rows by clustering widget vertical centers within `8.0` px.
    fn row_count(&self) -> usize {
        let mut row_centers: Vec<f32> = Vec::new();
        for (_, rect) in &self.controls {
            let cy = rect.center().y;
            if !row_centers
                .iter()
                .any(|&existing| (existing - cy).abs() < 8.0)
            {
                row_centers.push(cy);
            }
        }
        row_centers.len()
    }
}

fn nowrap_label(ui: &mut egui::Ui, text: impl Into<egui::WidgetText>) -> egui::Response {
    ui.add(egui::Label::new(text).wrap_mode(egui::TextWrapMode::Extend))
}

#[allow(clippy::too_many_arguments)]
fn render_brand(
    ui: &mut egui::Ui,
    palette: &ThemePalette,
    #[cfg(test)] probe: &mut Option<&mut ToolbarLayoutProbe>,
) {
    let resp = nowrap_label(
        ui,
        RichText::new("BaudCraft")
            .strong()
            .size(15.0)
            .color(palette.accent),
    );
    #[cfg(test)]
    if let Some(p) = probe.as_deref_mut() {
        p.record("brand", resp.rect);
    }
    #[cfg(not(test))]
    drop(resp);
}

#[allow(clippy::too_many_arguments)]
fn render_mode_toggle(
    ui: &mut egui::Ui,
    app_mode: AppTransportMode,
    disabled: bool,
    control_radius: CornerRadius,
    palette: &ThemePalette,
    actions: &mut Vec<ToolbarAction>,
    #[cfg(test)] probe: &mut Option<&mut ToolbarLayoutProbe>,
) {
    let modes = [
        (
            AppTransportMode::Serial,
            "串口实时",
            "mode_serial",
            "实时连接物理串口收发与在线诊断",
        ),
        (
            AppTransportMode::Simulator,
            "仿真模拟",
            "mode_simulator",
            "内置虚拟模拟串口：实时生成自定义协议帧、波形与故障注入（无需硬件）",
        ),
        (
            AppTransportMode::Replay,
            "离线回放",
            "mode_replay",
            "加载 .bcrec / .log / .bin 录制文件进行离线回放复查",
        ),
    ];

    for (target_mode, label, _probe_key, hover) in modes {
        let is_active = app_mode == target_mode;
        let btn = egui::Button::new(RichText::new(label).small().color(if is_active {
            palette.accent_fg
        } else {
            palette.text_primary
        }))
        .fill(if is_active {
            palette.accent
        } else {
            palette.bg_elevated
        })
        .stroke(Stroke::new(
            1.0,
            if is_active {
                palette.accent
            } else {
                palette.border
            },
        ))
        .corner_radius(control_radius);
        let resp = ui.add_enabled(!disabled, btn).on_hover_text(hover);
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.record(_probe_key, resp.rect);
        }
        if resp.clicked() && !is_active {
            actions.push(ToolbarAction::SetTransportMode(target_mode));
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_simulator_status_and_cta(
    ui: &mut egui::Ui,
    sim_view: SimulatorToolbarView,
    control_radius: CornerRadius,
    palette: &ThemePalette,
    actions: &mut Vec<ToolbarAction>,
    #[cfg(test)] probe: &mut Option<&mut ToolbarLayoutProbe>,
) {
    let (status_text, status_color, status_hover) = if sim_view.active && sim_view.streaming {
        (
            format!("● 连续仿真中 · {} 帧", sim_view.stream_frames),
            palette.accent,
            "模拟串口正在按设定周期持续注入协议帧",
        )
    } else if sim_view.active {
        (
            "● 模拟串口就绪".to_string(),
            palette.rx_green,
            "虚拟模拟串口已启动，可单帧注入或启动连续仿真",
        )
    } else {
        (
            "○ 未启动".to_string(),
            palette.text_muted,
            "点击「启动模拟口」开启内置虚拟串口",
        )
    };
    let status_resp = nowrap_label(ui, RichText::new(status_text).strong().color(status_color))
        .on_hover_text(status_hover);
    #[cfg(test)]
    if let Some(p) = probe.as_deref_mut() {
        p.record("sim_status", status_resp.rect);
    }
    #[cfg(not(test))]
    drop(status_resp);

    if sim_view.active {
        let stop_btn = egui::Button::new(
            RichText::new("停止模拟口")
                .strong()
                .color(palette.alert_red),
        )
        .fill(palette.error_surface_bg())
        .stroke(Stroke::new(1.0, palette.alert_red))
        .corner_radius(control_radius);
        let resp = ui
            .add(stop_btn)
            .on_hover_text("关闭当前虚拟模拟串口会话并停止后台仿真流");
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.record("sim_primary_cta", resp.rect);
        }
        if resp.clicked() {
            actions.push(ToolbarAction::SimStop);
        }
    } else {
        let start_btn = egui::Button::new(
            RichText::new("启动模拟口")
                .strong()
                .color(palette.accent_fg),
        )
        .fill(palette.accent)
        .stroke(Stroke::NONE)
        .corner_radius(control_radius);
        let resp = ui
            .add(start_btn)
            .on_hover_text("开启内置虚拟模拟串口，无需物理硬件即可调试协议与波形");
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.record("sim_primary_cta", resp.rect);
        }
        if resp.clicked() {
            actions.push(ToolbarAction::SimStart);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_simulator_quick_actions(
    ui: &mut egui::Ui,
    sim_view: SimulatorToolbarView,
    control_radius: CornerRadius,
    palette: &ThemePalette,
    actions: &mut Vec<ToolbarAction>,
    #[cfg(test)] probe: &mut Option<&mut ToolbarLayoutProbe>,
) {
    let can_inject_once = sim_view.active && !sim_view.streaming;
    let inject_btn = egui::Button::new(RichText::new("发送 1 帧").color(if can_inject_once {
        palette.text_primary
    } else {
        palette.text_muted
    }))
    .fill(palette.bg_elevated)
    .stroke(Stroke::new(1.0, palette.border))
    .corner_radius(control_radius);
    let inject_resp = ui
        .add_enabled(can_inject_once, inject_btn)
        .on_hover_text("按「模拟串口」面板当前配置立即注入 1 帧")
        .on_disabled_hover_text(if sim_view.streaming {
            "连续仿真运行中，请使用「流中瞬时注入」或先停止连续仿真"
        } else {
            "请先启动模拟串口后再发送单帧"
        });
    #[cfg(test)]
    if let Some(p) = probe.as_deref_mut() {
        p.record("sim_inject_once", inject_resp.rect);
    }
    if inject_resp.clicked() {
        actions.push(ToolbarAction::SimInjectOnce);
    }

    let stream_btn = if sim_view.streaming {
        egui::Button::new(
            RichText::new("停止仿真")
                .strong()
                .color(palette.warning_text_fg()),
        )
        .fill(palette.warning_surface_bg())
        .stroke(Stroke::new(1.0, palette.tx_amber))
        .corner_radius(control_radius)
    } else {
        egui::Button::new(
            RichText::new("连续仿真")
                .strong()
                .color(if sim_view.active {
                    palette.rx_green
                } else {
                    palette.text_muted
                }),
        )
        .fill(if sim_view.active {
            palette.success_surface_bg()
        } else {
            palette.bg_elevated
        })
        .stroke(Stroke::new(
            1.0,
            if sim_view.active {
                palette.rx_green
            } else {
                palette.border
            },
        ))
        .corner_radius(control_radius)
    };
    let stream_resp =
        ui.add_enabled(sim_view.active, stream_btn)
            .on_hover_text(if sim_view.streaming {
                "停止连续仿真周期帧流"
            } else {
                "启动连续仿真周期帧流"
            });
    #[cfg(test)]
    if let Some(p) = probe.as_deref_mut() {
        p.record("sim_stream_toggle", stream_resp.rect);
    }
    if stream_resp.clicked() {
        actions.push(ToolbarAction::SimToggleStream);
    }
}

fn format_speed_label(speed: f64) -> String {
    if (speed - speed.round()).abs() < 1e-6 {
        format!("{:.0}×", speed.round())
    } else if ((speed * 10.0) - (speed * 10.0).round()).abs() < 1e-6 {
        format!("{speed:.1}×")
    } else {
        format!("{speed:.2}×")
    }
}

fn format_duration_short(ns: u64) -> String {
    #[allow(clippy::cast_precision_loss)]
    let secs = (ns as f64) / 1_000_000_000.0;
    if secs >= 60.0 {
        let mins = (secs / 60.0).floor();
        let rem = secs - mins * 60.0;
        format!("{mins:.0}m{rem:04.1}s")
    } else {
        format!("{secs:.1}s")
    }
}

fn format_replay_progress_text(
    progress: ReplayProgress,
    slider_ratio: f64,
    is_seeking: bool,
) -> String {
    let clamped_ratio = slider_ratio.clamp(0.0, 1.0);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let pct = (clamped_ratio * 100.0).round() as u32;
    if is_seeking {
        if progress.total_duration_ns > 0 {
            #[allow(
                clippy::cast_precision_loss,
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss
            )]
            let preview_ns = (clamped_ratio * (progress.total_duration_ns as f64))
                .round()
                .clamp(0.0, progress.total_duration_ns as f64) as u64;
            format!(
                "跳转 {pct}% · {}/{}",
                format_duration_short(preview_ns),
                format_duration_short(progress.total_duration_ns)
            )
        } else {
            format!("跳转 {pct}%")
        }
    } else if progress.total_duration_ns > 0 {
        format!(
            "{}/{} ({pct}% · {}/{})",
            progress.current_index,
            progress.total_records,
            format_duration_short(progress.elapsed_ns),
            format_duration_short(progress.total_duration_ns)
        )
    } else {
        format!(
            "{}/{} ({pct}%)",
            progress.current_index, progress.total_records
        )
    }
}

#[allow(clippy::too_many_arguments)]
fn render_replay_source_buttons(
    ui: &mut egui::Ui,
    replay_view: ReplayToolbarView<'_>,
    control_radius: CornerRadius,
    palette: &ThemePalette,
    actions: &mut Vec<ToolbarAction>,
    #[cfg(test)] probe: &mut Option<&mut ToolbarLayoutProbe>,
) {
    let open_label = if replay_view.loading {
        "加载中..."
    } else {
        "打开录制"
    };
    let open_btn = egui::Button::new(RichText::new(open_label).color(palette.text_primary))
        .fill(palette.bg_elevated)
        .stroke(Stroke::new(1.0, palette.border))
        .corner_radius(control_radius);
    let open_hover = match replay_view.source_label {
        Some(src) => format!("选择 .bcrec / .log / .bin 离线录制文件（当前：{src}）"),
        None => "选择 .bcrec / .log / .bin 离线录制文件进行回放复查".to_string(),
    };
    let open_resp = ui
        .add_enabled(!replay_view.loading, open_btn)
        .on_hover_text(open_hover);
    #[cfg(test)]
    if let Some(p) = probe.as_deref_mut() {
        p.record("replay_open", open_resp.rect);
    }
    if open_resp.clicked()
        && let Some(path) = rfd::FileDialog::new()
            .set_title("打开离线录制文件")
            .add_filter("BaudCraft 录制/抓包", &["bcrec", "jsonl", "log", "bin"])
            .pick_file()
    {
        actions.push(ToolbarAction::OpenReplayFile(path));
    }
}

#[allow(clippy::too_many_arguments)]
fn render_replay_close_button(
    ui: &mut egui::Ui,
    control_radius: CornerRadius,
    palette: &ThemePalette,
    actions: &mut Vec<ToolbarAction>,
    #[cfg(test)] probe: &mut Option<&mut ToolbarLayoutProbe>,
) {
    let close_btn = egui::Button::new(RichText::new("关闭回放").strong().color(palette.alert_red))
        .fill(palette.error_surface_bg())
        .stroke(Stroke::new(1.0, palette.alert_red))
        .corner_radius(control_radius);
    let close_resp = ui
        .add(close_btn)
        .on_hover_text("停止当前离线回放并释放回放会话");
    #[cfg(test)]
    if let Some(p) = probe.as_deref_mut() {
        p.record("replay_close", close_resp.rect);
    }
    if close_resp.clicked() {
        actions.push(ToolbarAction::CloseReplay);
    }
}

#[allow(clippy::too_many_arguments)]
fn render_replay_transport_controls(
    ui: &mut egui::Ui,
    state: &mut ToolbarState,
    progress: ReplayProgress,
    slider_width: f32,
    control_radius: CornerRadius,
    palette: &ThemePalette,
    actions: &mut Vec<ToolbarAction>,
    #[cfg(test)] probe: &mut Option<&mut ToolbarLayoutProbe>,
) {
    let play_btn = if progress.playing {
        egui::Button::new(
            RichText::new("⏸ 暂停")
                .strong()
                .color(palette.warning_text_fg()),
        )
        .fill(palette.warning_surface_bg())
        .stroke(Stroke::new(1.0, palette.tx_amber))
        .corner_radius(control_radius)
    } else {
        egui::Button::new(RichText::new("▶ 播放").strong().color(palette.rx_green))
            .fill(palette.success_surface_bg())
            .stroke(Stroke::new(1.0, palette.rx_green))
            .corner_radius(control_radius)
    };
    let play_resp = ui.add(play_btn).on_hover_text(if progress.playing {
        "暂停离线回放"
    } else {
        "开始或继续离线回放"
    });
    #[cfg(test)]
    if let Some(p) = probe.as_deref_mut() {
        p.record("replay_play_pause", play_resp.rect);
    }
    if play_resp.clicked() {
        if progress.playing {
            actions.push(ToolbarAction::ReplayPause);
        } else {
            actions.push(ToolbarAction::ReplayPlay);
        }
    }

    let mut chosen_speed = progress.speed;
    let speed_resp = egui::ComboBox::from_id_salt("toolbar_replay_speed")
        .selected_text(format_speed_label(progress.speed))
        .width(56.0)
        .show_ui(ui, |ui| {
            for &spd in REPLAY_SPEED_OPTIONS {
                let is_curr = (progress.speed - spd).abs() < 1e-6;
                if ui
                    .selectable_label(is_curr, format_speed_label(spd))
                    .clicked()
                {
                    chosen_speed = spd;
                }
            }
        })
        .response
        .on_hover_text("调节离线回放倍速 (0.25× ~ 10×)");
    #[cfg(test)]
    if let Some(p) = probe.as_deref_mut() {
        p.record("replay_speed", speed_resp.rect);
    }
    #[cfg(not(test))]
    drop(speed_resp);
    if (chosen_speed - progress.speed).abs() > 1e-6 {
        actions.push(ToolbarAction::ReplaySetSpeed(chosen_speed));
    }

    let mut loop_val = progress.loop_enabled;
    let loop_resp = ui
        .add(egui::Checkbox::new(&mut loop_val, "循环"))
        .on_hover_text("播放到录制末尾后自动循环重播");
    #[cfg(test)]
    if let Some(p) = probe.as_deref_mut() {
        p.record("replay_loop", loop_resp.rect);
    }
    if loop_resp.changed() {
        actions.push(ToolbarAction::ReplaySetLoop(loop_val));
    }

    let mut slider_ratio = state
        .replay_seek_draft
        .unwrap_or_else(|| progress.ratio())
        .clamp(0.0, 1.0);
    let slider_resp = ui
        .scope(|ui| {
            ui.spacing_mut().slider_width = slider_width;
            ui.add(
                egui::Slider::new(&mut slider_ratio, 0.0..=1.0)
                    .show_value(false)
                    .trailing_fill(true),
            )
        })
        .inner
        .on_hover_text("拖动跳转到录制任意位置（跳转时自动清空旧波形并重置解码器状态）");
    #[cfg(test)]
    if let Some(p) = probe.as_deref_mut() {
        p.record("replay_slider", slider_resp.rect);
    }
    if slider_resp.dragged() {
        state.replay_seek_draft = Some(slider_ratio);
    } else if slider_resp.drag_stopped() {
        let target = state.replay_seek_draft.take().unwrap_or(slider_ratio);
        actions.push(ToolbarAction::ReplaySeekRatio(target.clamp(0.0, 1.0)));
    } else if slider_resp.changed() {
        state.replay_seek_draft = None;
        actions.push(ToolbarAction::ReplaySeekRatio(slider_ratio.clamp(0.0, 1.0)));
    }

    let progress_text =
        format_replay_progress_text(progress, slider_ratio, state.replay_seek_draft.is_some());
    let prog_resp = nowrap_label(
        ui,
        RichText::new(progress_text)
            .small()
            .monospace()
            .color(palette.text_muted),
    );
    #[cfg(test)]
    if let Some(p) = probe.as_deref_mut() {
        p.record("replay_progress", prog_resp.rect);
    }
    #[cfg(not(test))]
    drop(prog_resp);
}

#[allow(clippy::too_many_arguments)]
fn render_port_group(
    ui: &mut egui::Ui,
    state: &mut ToolbarState,
    config: &mut SerialConfig,
    params_editable: bool,
    is_connecting: bool,
    port_combo_width: f32,
    control_radius: CornerRadius,
    palette: &ThemePalette,
    actions: &mut Vec<ToolbarAction>,
    #[cfg(test)] probe: &mut Option<&mut ToolbarLayoutProbe>,
) {
    nowrap_label(ui, RichText::new("端口").color(palette.text_muted));
    let selected_label = state
        .ports
        .iter()
        .find(|p| p.port_name == config.port_name)
        .map(format_port_label)
        .unwrap_or_else(|| {
            if config.port_name.is_empty() {
                "无可用串口".to_string()
            } else {
                config.port_name.clone()
            }
        });

    let port_combo_resp = ui
        .allocate_ui_with_layout(
            Vec2::new(port_combo_width, ui.spacing().interact_size.y),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.set_max_width(port_combo_width);
                ui.add_enabled_ui(params_editable, |ui| {
                    egui::ComboBox::from_id_salt("toolbar_port_combo")
                        .selected_text(selected_label.clone())
                        .width(port_combo_width)
                        .truncate()
                        .show_ui(ui, |ui| {
                            if state.ports.is_empty() {
                                ui.label(
                                    RichText::new("未检测到串口设备，请点击「刷新」")
                                        .color(palette.text_muted),
                                );
                            } else {
                                for port in &state.ports {
                                    let label = format_port_label(port);
                                    if ui
                                        .selectable_value(
                                            &mut config.port_name,
                                            port.port_name.clone(),
                                            label,
                                        )
                                        .clicked()
                                    {
                                        state.last_connected_identity = Some(port.clone());
                                    }
                                }
                            }
                        })
                        .response
                        .on_hover_text(selected_label)
                })
                .inner
            },
        )
        .inner;
    #[cfg(test)]
    if let Some(p) = probe.as_deref_mut() {
        p.record("port_combo", port_combo_resp.rect);
    }
    #[cfg(not(test))]
    drop(port_combo_resp);

    let refresh_btn = ui
        .add_enabled(
            !is_connecting,
            egui::Button::new(RichText::new("刷新").color(palette.text_primary))
                .fill(palette.bg_elevated)
                .stroke(Stroke::new(1.0, palette.border))
                .corner_radius(control_radius),
        )
        .on_hover_text("重新扫描系统串口列表 (F5)");
    #[cfg(test)]
    if let Some(p) = probe.as_deref_mut() {
        p.record("refresh", refresh_btn.rect);
    }
    if refresh_btn.clicked() {
        actions.push(ToolbarAction::RefreshPorts);
    }
}

#[allow(clippy::too_many_arguments)]
fn render_baud_group(
    ui: &mut egui::Ui,
    state: &mut ToolbarState,
    config: &mut SerialConfig,
    is_connected: bool,
    is_connecting: bool,
    show_custom_input: bool,
    control_radius: CornerRadius,
    palette: &ThemePalette,
    actions: &mut Vec<ToolbarAction>,
    #[cfg(test)] probe: &mut Option<&mut ToolbarLayoutProbe>,
) {
    nowrap_label(ui, RichText::new("波特率").color(palette.text_muted));
    let baud_combo_label = if show_custom_input {
        "自定义".to_string()
    } else {
        config.baud_rate.to_string()
    };

    let baud_combo_resp = ui
        .add_enabled_ui(!is_connecting, |ui| {
            egui::ComboBox::from_id_salt("toolbar_baud_preset")
                .selected_text(baud_combo_label)
                .width(if show_custom_input { 66.0 } else { 84.0 })
                .show_ui(ui, |ui| {
                    for &rate in PRESET_BAUD_RATES {
                        let selected = !state.custom_baud_mode
                            && config.baud_rate == rate
                            && state.baud_error.is_none();
                        if ui.selectable_label(selected, rate.to_string()).clicked() {
                            state.select_preset_baud(rate);
                            if is_connected {
                                actions.push(ToolbarAction::ApplyBaudRate(rate));
                            } else {
                                config.baud_rate = rate;
                            }
                        }
                    }
                    ui.separator();
                    if ui
                        .selectable_label(state.custom_baud_mode, "自定义...")
                        .clicked()
                    {
                        state.enter_custom_baud_mode();
                    }
                })
                .response
        })
        .inner;
    #[cfg(test)]
    if let Some(p) = probe.as_deref_mut() {
        p.record("baud_combo", baud_combo_resp.rect);
    }
    #[cfg(not(test))]
    drop(baud_combo_resp);

    if show_custom_input {
        let parsed_baud = parse_custom_baud_rate(&state.baud_input);
        state.baud_error = parsed_baud.as_ref().err().cloned();
        let baud_stroke = if state.baud_error.is_some() {
            Stroke::new(1.5, palette.alert_red)
        } else {
            Stroke::new(1.0, palette.border)
        };

        let frame_resp = egui::Frame::new()
            .fill(palette.input_bg())
            .stroke(baud_stroke)
            .corner_radius(control_radius)
            .inner_margin(egui::Margin::symmetric(6, 2))
            .show(ui, |ui| {
                ui.add_enabled(
                    !is_connecting,
                    egui::TextEdit::singleline(&mut state.baud_input)
                        .desired_width(64.0)
                        .frame(egui::Frame::NONE)
                        .hint_text("自定义 bps"),
                )
            });
        let baud_edit_resp = frame_resp.inner;
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.record("baud_custom_input", frame_resp.response.rect);
        }

        if let Some(ref err) = state.baud_error {
            baud_edit_resp.clone().on_hover_text(err);
        } else if let Ok(valid_rate) = parsed_baud {
            if !is_connected {
                config.baud_rate = valid_rate;
            } else if baud_edit_resp.lost_focus()
                && ui.input(|i| i.key_pressed(egui::Key::Enter))
                && valid_rate != config.baud_rate
            {
                actions.push(ToolbarAction::ApplyBaudRate(valid_rate));
            }
        }

        if is_connected {
            let can_apply_baud = parsed_baud
                .as_ref()
                .ok()
                .is_some_and(|&r| r != config.baud_rate);
            let apply_resp = ui
                .add_enabled(
                    can_apply_baud,
                    egui::Button::new("应用")
                        .fill(palette.bg_elevated)
                        .stroke(Stroke::new(1.0, palette.border))
                        .corner_radius(control_radius),
                )
                .on_hover_text("在线热更新串口波特率");
            #[cfg(test)]
            if let Some(p) = probe.as_deref_mut() {
                p.record("baud_apply", apply_resp.rect);
            }
            if apply_resp.clicked()
                && let Ok(rate) = parsed_baud
            {
                actions.push(ToolbarAction::ApplyBaudRate(rate));
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_framing_group(
    ui: &mut egui::Ui,
    config: &mut SerialConfig,
    params_editable: bool,
    show_label: bool,
    palette: &ThemePalette,
    #[cfg(test)] probe: &mut Option<&mut ToolbarLayoutProbe>,
) {
    if show_label {
        nowrap_label(ui, RichText::new("帧参数").color(palette.text_muted));
    }
    ui.add_enabled_ui(params_editable, |ui| {
        let db_resp = egui::ComboBox::from_id_salt("toolbar_databits")
            .selected_text(format!("{}位", data_bits_label(config.data_bits)))
            .width(44.0)
            .show_ui(ui, |ui| {
                for bits in [
                    DataBits::Eight,
                    DataBits::Seven,
                    DataBits::Six,
                    DataBits::Five,
                ] {
                    ui.selectable_value(&mut config.data_bits, bits, data_bits_label(bits));
                }
            })
            .response;
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.record("databits", db_resp.rect);
        }
        #[cfg(not(test))]
        drop(db_resp);

        let parity_width = 68.0;
        let parity_resp = ui
            .allocate_ui_with_layout(
                Vec2::new(parity_width, ui.spacing().interact_size.y),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.set_max_width(parity_width);
                    egui::ComboBox::from_id_salt("toolbar_parity")
                        .selected_text(parity_label(config.parity))
                        .width(parity_width)
                        .truncate()
                        .show_ui(ui, |ui| {
                            for parity in [ParityMode::None, ParityMode::Even, ParityMode::Odd] {
                                ui.selectable_value(
                                    &mut config.parity,
                                    parity,
                                    parity_label(parity),
                                );
                            }
                        })
                        .response
                        .on_hover_text("校验位 (Parity)：8N1 协议通常选择「无校验」")
                },
            )
            .inner;
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.record("parity", parity_resp.rect);
        }
        #[cfg(not(test))]
        drop(parity_resp);

        let stop_resp = egui::ComboBox::from_id_salt("toolbar_stopbits")
            .selected_text(format!("{}停", stop_bits_label(config.stop_bits)))
            .width(44.0)
            .show_ui(ui, |ui| {
                for stop in [StopBitsMode::One, StopBitsMode::Two] {
                    ui.selectable_value(&mut config.stop_bits, stop, stop_bits_label(stop));
                }
            })
            .response;
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.record("stopbits", stop_resp.rect);
        }
        #[cfg(not(test))]
        drop(stop_resp);

        let flow_label = flow_control_label(config.flow_control);
        let flow_width = 92.0;
        let flow_resp = ui
            .allocate_ui_with_layout(
                Vec2::new(flow_width, ui.spacing().interact_size.y),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.set_max_width(flow_width);
                    egui::ComboBox::from_id_salt("toolbar_flow")
                        .selected_text(flow_label)
                        .width(flow_width)
                        .truncate()
                        .show_ui(ui, |ui| {
                            for flow in [
                                FlowControlMode::None,
                                FlowControlMode::HardwareRtsCts,
                                FlowControlMode::SoftwareXonXoff,
                            ] {
                                ui.selectable_value(
                                    &mut config.flow_control,
                                    flow,
                                    flow_control_label(flow),
                                );
                            }
                        })
                        .response
                        .on_hover_text(flow_label)
                },
            )
            .inner;
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.record("flow", flow_resp.rect);
        }
        #[cfg(not(test))]
        drop(flow_resp);
    });
}

#[allow(clippy::too_many_arguments)]
fn render_dtr_rts_group(
    ui: &mut egui::Ui,
    state: &mut ToolbarState,
    config: &mut SerialConfig,
    is_connected: bool,
    is_connecting: bool,
    actions: &mut Vec<ToolbarAction>,
    #[cfg(test)] probe: &mut Option<&mut ToolbarLayoutProbe>,
) {
    let mut dtr_val = if is_connected {
        state.dtr_active
    } else {
        config.initial_dtr
    };
    let dtr_resp = ui
        .add_enabled(!is_connecting, egui::Checkbox::new(&mut dtr_val, "DTR"))
        .on_hover_text(if is_connected {
            "实时控制 DTR 电平"
        } else {
            "打开串口时的初始 DTR 电平（防误触发 MCU 复位）"
        });
    #[cfg(test)]
    if let Some(p) = probe.as_deref_mut() {
        p.record("dtr", dtr_resp.rect);
    }
    if dtr_resp.changed() {
        if is_connected {
            actions.push(ToolbarAction::SetDtr(dtr_val));
        } else {
            config.initial_dtr = dtr_val;
            state.dtr_active = dtr_val;
        }
    }

    let rts_allowed = config.can_manual_toggle_rts() && !is_connecting;
    let mut rts_val = if is_connected {
        state.rts_active
    } else {
        config.initial_rts
    };
    let rts_resp = ui
        .add_enabled(rts_allowed, egui::Checkbox::new(&mut rts_val, "RTS"))
        .on_hover_text(if is_connected {
            "实时控制 RTS 电平"
        } else {
            "打开串口时的初始 RTS 电平"
        })
        .on_disabled_hover_text(if !config.can_manual_toggle_rts() {
            "已启用硬件流控 (RTS/CTS)：RTS 引脚由硬件自动接管，禁止手动控制"
        } else {
            "连接建立中，暂不可修改 RTS"
        });
    #[cfg(test)]
    if let Some(p) = probe.as_deref_mut() {
        p.record("rts", rts_resp.rect);
    }
    if rts_resp.changed() && rts_allowed {
        if is_connected {
            actions.push(ToolbarAction::SetRts(rts_val));
        } else {
            config.initial_rts = rts_val;
            state.rts_active = rts_val;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_primary_cta(
    ui: &mut egui::Ui,
    state: &ToolbarState,
    config: &SerialConfig,
    is_connected: bool,
    is_connecting: bool,
    control_radius: CornerRadius,
    palette: &ThemePalette,
    actions: &mut Vec<ToolbarAction>,
    #[cfg(test)] probe: &mut Option<&mut ToolbarLayoutProbe>,
) {
    if is_connected {
        let btn = egui::Button::new(RichText::new("关闭串口").strong().color(palette.alert_red))
            .fill(palette.error_surface_bg())
            .stroke(Stroke::new(1.0, palette.alert_red))
            .corner_radius(control_radius);
        let resp = ui.add(btn).on_hover_text("断开当前串口会话并释放系统句柄");
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.record("primary_cta", resp.rect);
        }
        if resp.clicked() {
            actions.push(ToolbarAction::Disconnect);
        }
    } else if is_connecting {
        let connecting_fg = palette.warning_text_fg();
        let resp = ui
            .add(
                egui::Button::new(RichText::new("连接中...").strong().color(connecting_fg))
                    .fill(palette.warning_surface_bg())
                    .stroke(Stroke::new(1.0, palette.tx_amber))
                    .corner_radius(control_radius)
                    .sense(egui::Sense::hover()),
            )
            .on_hover_text("正在打开串口连接，请稍候...");
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.record("primary_cta", resp.rect);
        }
        #[cfg(not(test))]
        drop(resp);
    } else {
        let can_connect = !config.port_name.trim().is_empty() && state.baud_error.is_none();
        let btn = egui::Button::new(RichText::new("打开串口").strong().color(if can_connect {
            palette.accent_fg
        } else {
            palette.text_muted
        }))
        .fill(if can_connect {
            palette.accent
        } else {
            palette.bg_elevated
        })
        .stroke(if can_connect {
            Stroke::NONE
        } else {
            Stroke::new(1.0, palette.border)
        })
        .corner_radius(control_radius);

        let resp = ui.add_enabled(can_connect, btn).on_disabled_hover_text(
            if config.port_name.trim().is_empty() {
                "请先选择可用串口（若无设备请插入后点击刷新）"
            } else {
                state
                    .baud_error
                    .as_deref()
                    .unwrap_or("请修正波特率后再打开串口")
            },
        );
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.record("primary_cta", resp.rect);
        }
        if resp.clicked() {
            actions.push(ToolbarAction::Connect);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_protocol_and_preset_group(
    ui: &mut egui::Ui,
    active_protocol: ProtocolKind,
    active_preset: WorkspacePreset,
    is_connecting: bool,
    show_labels: bool,
    palette: &ThemePalette,
    actions: &mut Vec<ToolbarAction>,
    #[cfg(test)] probe: &mut Option<&mut ToolbarLayoutProbe>,
) {
    if show_labels {
        nowrap_label(ui, RichText::new("协议").color(palette.text_muted));
    }
    let mut selected_protocol = active_protocol;
    let proto_combo_resp = ui
        .add_enabled_ui(!is_connecting, |ui| {
            egui::ComboBox::from_id_salt("toolbar_protocol_combo")
                .selected_text(protocol_short_label(active_protocol))
                .width(86.0)
                .show_ui(ui, |ui| {
                    for kind in [
                        ProtocolKind::Raw,
                        ProtocolKind::FireWater,
                        ProtocolKind::JustFloat,
                        ProtocolKind::CustomTemplate,
                    ] {
                        ui.selectable_value(
                            &mut selected_protocol,
                            kind,
                            protocol_menu_label(kind),
                        );
                    }
                })
                .response
                .on_hover_text(
                    "切换波形解码协议（连接态即时热切换，未连接态将在打开串口或回放后自动生效）",
                )
        })
        .inner;
    #[cfg(test)]
    if let Some(p) = probe.as_deref_mut() {
        p.record("protocol_combo", proto_combo_resp.rect);
    }
    #[cfg(not(test))]
    drop(proto_combo_resp);
    if selected_protocol != active_protocol {
        actions.push(ToolbarAction::SetProtocol(selected_protocol));
    }

    if show_labels {
        ui.separator();
        nowrap_label(ui, RichText::new("视图").color(palette.text_muted));
    }
    let mut selected_preset = active_preset;
    let preset_combo_resp = egui::ComboBox::from_id_salt("toolbar_workspace_preset")
        .selected_text(active_preset.label())
        .width(76.0)
        .show_ui(ui, |ui| {
            for preset in WorkspacePreset::ALL {
                ui.selectable_value(&mut selected_preset, preset, preset.label());
            }
        })
        .response
        .on_hover_text("一键切换工作台视图预设（纯串口 / 波形显示 / 全能分栏）");
    #[cfg(test)]
    if let Some(p) = probe.as_deref_mut() {
        p.record("preset_combo", preset_combo_resp.rect);
    }
    #[cfg(not(test))]
    drop(preset_combo_resp);
    if selected_preset != active_preset {
        actions.push(ToolbarAction::SetWorkspacePreset(selected_preset));
    }
}

#[allow(clippy::too_many_arguments)]
fn render_utility_buttons(
    ui: &mut egui::Ui,
    theme_mode: ThemeMode,
    control_radius: CornerRadius,
    palette: &ThemePalette,
    actions: &mut Vec<ToolbarAction>,
    #[cfg(test)] probe: &mut Option<&mut ToolbarLayoutProbe>,
) {
    let render_reset_btn =
        |ui: &mut egui::Ui,
         actions: &mut Vec<ToolbarAction>,
         #[cfg(test)] probe: &mut Option<&mut ToolbarLayoutProbe>| {
            let reset_btn = egui::Button::new(RichText::new("重置布局").color(palette.text_muted))
                .fill(palette.bg_elevated)
                .stroke(Stroke::new(1.0, palette.border))
                .corner_radius(control_radius);
            let resp = ui
                .add(reset_btn)
                .on_hover_text("恢复默认停靠布局并收回独立窗口");
            #[cfg(test)]
            if let Some(p) = probe.as_deref_mut() {
                p.record("reset_layout", resp.rect);
            }
            if resp.clicked() {
                actions.push(ToolbarAction::ResetLayout);
            }
        };
    let render_theme_btn =
        |ui: &mut egui::Ui,
         actions: &mut Vec<ToolbarAction>,
         #[cfg(test)] probe: &mut Option<&mut ToolbarLayoutProbe>| {
            let theme_btn = egui::Button::new(
                RichText::new(theme_mode.toggle_button_label())
                    .strong()
                    .color(palette.text_primary),
            )
            .fill(palette.bg_elevated)
            .stroke(Stroke::new(1.0, palette.border))
            .corner_radius(control_radius);
            let resp = ui
                .add(theme_btn)
                .on_hover_text(theme_mode.toggle_hover_text());
            #[cfg(test)]
            if let Some(p) = probe.as_deref_mut() {
                p.record("theme_toggle", resp.rect);
            }
            if resp.clicked() {
                actions.push(ToolbarAction::ToggleTheme);
            }
        };

    let right_align = should_right_align_utility_controls(ui.available_size_before_wrap().x);
    #[cfg(test)]
    if let Some(p) = probe.as_deref_mut() {
        p.used_right_align = right_align;
    }
    if right_align {
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            render_theme_btn(
                ui,
                actions,
                #[cfg(test)]
                probe,
            );
            render_reset_btn(
                ui,
                actions,
                #[cfg(test)]
                probe,
            );
        });
    } else {
        render_reset_btn(
            ui,
            actions,
            #[cfg(test)]
            probe,
        );
        render_theme_btn(
            ui,
            actions,
            #[cfg(test)]
            probe,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn render_toolbar_inner(
    ui: &mut egui::Ui,
    state: &mut ToolbarState,
    config: &mut SerialConfig,
    app_mode: AppTransportMode,
    sim_view: SimulatorToolbarView,
    replay_view: ReplayToolbarView<'_>,
    transport_state: &TransportState,
    active_protocol: ProtocolKind,
    active_preset: WorkspacePreset,
    theme_mode: ThemeMode,
    palette: &ThemePalette,
    #[cfg(test)] mut probe: Option<&mut ToolbarLayoutProbe>,
) -> Vec<ToolbarAction> {
    let mut actions = Vec::new();
    let is_connected = matches!(transport_state, TransportState::Connected);
    let is_connecting = matches!(transport_state, TransportState::Connecting);
    let control_radius = CornerRadius::same(theme::CORNER_RADIUS);
    let total_width = ui.available_width();

    if app_mode == AppTransportMode::Simulator {
        let single_row = should_use_single_row_simulator_toolbar(total_width);
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.used_single_row = single_row;
        }

        if single_row {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(5.0, 4.0);
                ui.spacing_mut().button_padding = Vec2::new(8.0, 4.0);

                render_brand(
                    ui,
                    palette,
                    #[cfg(test)]
                    &mut probe,
                );
                ui.separator();
                render_mode_toggle(
                    ui,
                    app_mode,
                    false,
                    control_radius,
                    palette,
                    &mut actions,
                    #[cfg(test)]
                    &mut probe,
                );
                ui.separator();
                render_simulator_status_and_cta(
                    ui,
                    sim_view,
                    control_radius,
                    palette,
                    &mut actions,
                    #[cfg(test)]
                    &mut probe,
                );
                ui.separator();
                render_simulator_quick_actions(
                    ui,
                    sim_view,
                    control_radius,
                    palette,
                    &mut actions,
                    #[cfg(test)]
                    &mut probe,
                );
                ui.separator();
                render_protocol_and_preset_group(
                    ui,
                    active_protocol,
                    active_preset,
                    false,
                    false,
                    palette,
                    &mut actions,
                    #[cfg(test)]
                    &mut probe,
                );
                render_utility_buttons(
                    ui,
                    theme_mode,
                    control_radius,
                    palette,
                    &mut actions,
                    #[cfg(test)]
                    &mut probe,
                );
            });
        } else {
            // Balanced two-row Simulator layout for standard (1280px) & compact (860..900px) windows
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(5.0, 4.0);
                ui.spacing_mut().button_padding = Vec2::new(8.0, 4.0);

                render_brand(
                    ui,
                    palette,
                    #[cfg(test)]
                    &mut probe,
                );
                ui.separator();
                render_mode_toggle(
                    ui,
                    app_mode,
                    false,
                    control_radius,
                    palette,
                    &mut actions,
                    #[cfg(test)]
                    &mut probe,
                );
                ui.separator();
                render_simulator_status_and_cta(
                    ui,
                    sim_view,
                    control_radius,
                    palette,
                    &mut actions,
                    #[cfg(test)]
                    &mut probe,
                );
                render_utility_buttons(
                    ui,
                    theme_mode,
                    control_radius,
                    palette,
                    &mut actions,
                    #[cfg(test)]
                    &mut probe,
                );
            });

            ui.add_space(4.0);

            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                ui.spacing_mut().button_padding = Vec2::new(8.0, 4.0);

                render_simulator_quick_actions(
                    ui,
                    sim_view,
                    control_radius,
                    palette,
                    &mut actions,
                    #[cfg(test)]
                    &mut probe,
                );
                ui.separator();
                render_protocol_and_preset_group(
                    ui,
                    active_protocol,
                    active_preset,
                    false,
                    true,
                    palette,
                    &mut actions,
                    #[cfg(test)]
                    &mut probe,
                );
            });
        }

        return actions;
    }

    if app_mode == AppTransportMode::Replay {
        let single_row = should_use_single_row_replay_toolbar(total_width, replay_view.active);
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.used_single_row = single_row;
        }

        if single_row {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(5.0, 4.0);
                ui.spacing_mut().button_padding = Vec2::new(8.0, 4.0);

                render_brand(
                    ui,
                    palette,
                    #[cfg(test)]
                    &mut probe,
                );
                ui.separator();
                render_mode_toggle(
                    ui,
                    app_mode,
                    replay_view.loading,
                    control_radius,
                    palette,
                    &mut actions,
                    #[cfg(test)]
                    &mut probe,
                );
                ui.separator();
                render_replay_source_buttons(
                    ui,
                    replay_view,
                    control_radius,
                    palette,
                    &mut actions,
                    #[cfg(test)]
                    &mut probe,
                );
                if replay_view.active
                    && let Some(progress) = replay_view.progress
                {
                    ui.separator();
                    let slider_w = (total_width * 0.08).clamp(84.0, 140.0);
                    render_replay_transport_controls(
                        ui,
                        state,
                        progress,
                        slider_w,
                        control_radius,
                        palette,
                        &mut actions,
                        #[cfg(test)]
                        &mut probe,
                    );
                    render_replay_close_button(
                        ui,
                        control_radius,
                        palette,
                        &mut actions,
                        #[cfg(test)]
                        &mut probe,
                    );
                }
                ui.separator();
                render_protocol_and_preset_group(
                    ui,
                    active_protocol,
                    active_preset,
                    replay_view.loading,
                    false,
                    palette,
                    &mut actions,
                    #[cfg(test)]
                    &mut probe,
                );
                render_utility_buttons(
                    ui,
                    theme_mode,
                    control_radius,
                    palette,
                    &mut actions,
                    #[cfg(test)]
                    &mut probe,
                );
            });
        } else {
            // Balanced two-row Replay layout for standard (1280px) & compact (860..900px) windows
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                ui.spacing_mut().button_padding = Vec2::new(8.0, 4.0);

                render_brand(
                    ui,
                    palette,
                    #[cfg(test)]
                    &mut probe,
                );
                ui.separator();
                render_mode_toggle(
                    ui,
                    app_mode,
                    replay_view.loading,
                    control_radius,
                    palette,
                    &mut actions,
                    #[cfg(test)]
                    &mut probe,
                );
                ui.separator();
                render_replay_source_buttons(
                    ui,
                    replay_view,
                    control_radius,
                    palette,
                    &mut actions,
                    #[cfg(test)]
                    &mut probe,
                );
                if replay_view.active {
                    render_replay_close_button(
                        ui,
                        control_radius,
                        palette,
                        &mut actions,
                        #[cfg(test)]
                        &mut probe,
                    );
                }
                render_utility_buttons(
                    ui,
                    theme_mode,
                    control_radius,
                    palette,
                    &mut actions,
                    #[cfg(test)]
                    &mut probe,
                );
            });

            ui.add_space(4.0);

            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                ui.spacing_mut().button_padding = Vec2::new(8.0, 4.0);

                if replay_view.active
                    && let Some(progress) = replay_view.progress
                {
                    let slider_w = (total_width * 0.14).clamp(90.0, 180.0);
                    render_replay_transport_controls(
                        ui,
                        state,
                        progress,
                        slider_w,
                        control_radius,
                        palette,
                        &mut actions,
                        #[cfg(test)]
                        &mut probe,
                    );
                    ui.separator();
                }
                render_protocol_and_preset_group(
                    ui,
                    active_protocol,
                    active_preset,
                    replay_view.loading,
                    true,
                    palette,
                    &mut actions,
                    #[cfg(test)]
                    &mut probe,
                );
            });
        }

        return actions;
    }

    let params_editable = !is_connected && !is_connecting;
    let show_custom_input = state.custom_baud_mode || state.baud_error.is_some();
    let single_row = should_use_single_row_toolbar(total_width, show_custom_input, is_connected);
    #[cfg(test)]
    if let Some(p) = probe.as_deref_mut() {
        p.used_single_row = single_row;
    }

    if single_row {
        let port_combo_width = if show_custom_input {
            (total_width * 0.07).clamp(96.0, 140.0)
        } else {
            (total_width * 0.09).clamp(112.0, 160.0)
        };
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(5.0, 4.0);
            ui.spacing_mut().button_padding = Vec2::new(8.0, 4.0);

            render_brand(
                ui,
                palette,
                #[cfg(test)]
                &mut probe,
            );
            ui.separator();
            render_mode_toggle(
                ui,
                app_mode,
                is_connecting,
                control_radius,
                palette,
                &mut actions,
                #[cfg(test)]
                &mut probe,
            );
            ui.separator();
            render_port_group(
                ui,
                state,
                config,
                params_editable,
                is_connecting,
                port_combo_width,
                control_radius,
                palette,
                &mut actions,
                #[cfg(test)]
                &mut probe,
            );
            ui.separator();
            render_baud_group(
                ui,
                state,
                config,
                is_connected,
                is_connecting,
                show_custom_input,
                control_radius,
                palette,
                &mut actions,
                #[cfg(test)]
                &mut probe,
            );
            ui.separator();
            render_framing_group(
                ui,
                config,
                params_editable,
                false,
                palette,
                #[cfg(test)]
                &mut probe,
            );
            ui.separator();
            render_dtr_rts_group(
                ui,
                state,
                config,
                is_connected,
                is_connecting,
                &mut actions,
                #[cfg(test)]
                &mut probe,
            );
            ui.separator();
            render_primary_cta(
                ui,
                state,
                config,
                is_connected,
                is_connecting,
                control_radius,
                palette,
                &mut actions,
                #[cfg(test)]
                &mut probe,
            );
            ui.separator();
            render_protocol_and_preset_group(
                ui,
                active_protocol,
                active_preset,
                is_connecting,
                false,
                palette,
                &mut actions,
                #[cfg(test)]
                &mut probe,
            );
            render_utility_buttons(
                ui,
                theme_mode,
                control_radius,
                palette,
                &mut actions,
                #[cfg(test)]
                &mut probe,
            );
        });
    } else {
        // Balanced semantic two-row layout for standard (1280px) & compact (<= 1024px) windows:
        // Row 1: Brand + mode switcher + core connection controls + right-aligned utility actions.
        // Row 2: Serial framing parameters, DTR/RTS lines, protocol decoder, and workspace preset.
        let port_combo_width = if show_custom_input {
            (total_width * 0.11).clamp(100.0, 148.0)
        } else {
            (total_width * 0.125).clamp(108.0, 168.0)
        };
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(5.0, 4.0);
            ui.spacing_mut().button_padding = Vec2::new(8.0, 4.0);

            render_brand(
                ui,
                palette,
                #[cfg(test)]
                &mut probe,
            );
            ui.separator();
            render_mode_toggle(
                ui,
                app_mode,
                is_connecting,
                control_radius,
                palette,
                &mut actions,
                #[cfg(test)]
                &mut probe,
            );
            ui.separator();
            render_port_group(
                ui,
                state,
                config,
                params_editable,
                is_connecting,
                port_combo_width,
                control_radius,
                palette,
                &mut actions,
                #[cfg(test)]
                &mut probe,
            );
            ui.separator();
            render_baud_group(
                ui,
                state,
                config,
                is_connected,
                is_connecting,
                show_custom_input,
                control_radius,
                palette,
                &mut actions,
                #[cfg(test)]
                &mut probe,
            );
            ui.separator();
            render_primary_cta(
                ui,
                state,
                config,
                is_connected,
                is_connecting,
                control_radius,
                palette,
                &mut actions,
                #[cfg(test)]
                &mut probe,
            );
            render_utility_buttons(
                ui,
                theme_mode,
                control_radius,
                palette,
                &mut actions,
                #[cfg(test)]
                &mut probe,
            );
        });

        ui.add_space(4.0);

        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
            ui.spacing_mut().button_padding = Vec2::new(8.0, 4.0);

            render_framing_group(
                ui,
                config,
                params_editable,
                true,
                palette,
                #[cfg(test)]
                &mut probe,
            );
            ui.separator();
            render_dtr_rts_group(
                ui,
                state,
                config,
                is_connected,
                is_connecting,
                &mut actions,
                #[cfg(test)]
                &mut probe,
            );
            ui.separator();
            render_protocol_and_preset_group(
                ui,
                active_protocol,
                active_preset,
                is_connecting,
                true,
                palette,
                &mut actions,
                #[cfg(test)]
                &mut probe,
            );
        });
    }

    // Inline error hint row whenever custom baud rate validation fails
    if let Some(ref err) = state.baud_error {
        ui.add_space(4.0);
        ui.label(RichText::new(format!("波特率校验失败: {err}")).color(palette.alert_red));
    }

    actions
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usb_port(name: &str, desc: &str, vid: u16, pid: u16, sn: Option<&str>) -> PortInfo {
        PortInfo {
            port_name: name.to_string(),
            description: desc.to_string(),
            vid_pid: Some((vid, pid)),
            serial_number: sn.map(ToString::to_string),
        }
    }

    #[test]
    fn test_parse_custom_baud_rate_validation() {
        assert_eq!(parse_custom_baud_rate("115200"), Ok(115_200));
        assert_eq!(parse_custom_baud_rate("  921600 "), Ok(921_600));
        assert_eq!(parse_custom_baud_rate("250000"), Ok(250_000));
        assert_eq!(parse_custom_baud_rate("1"), Ok(1));

        assert!(parse_custom_baud_rate("").is_err());
        assert!(parse_custom_baud_rate("   ").is_err());
        assert!(parse_custom_baud_rate("0").is_err());
        assert!(parse_custom_baud_rate("-9600").is_err());
        assert!(parse_custom_baud_rate("115200abc").is_err());
        assert!(parse_custom_baud_rate("99999999999999").is_err());
    }

    #[test]
    fn test_match_reconnect_port_tracks_reassigned_com_by_vid_pid_and_serial() {
        let original = usb_port("COM3", "CP2102 USB to UART", 0x10C4, 0xEA60, Some("SN-001"));
        let candidates = vec![
            usb_port("COM4", "CP2102 USB to UART", 0x10C4, 0xEA60, Some("SN-002")),
            usb_port("COM9", "CP2102 USB to UART", 0x10C4, 0xEA60, Some("SN-001")),
            usb_port("COM3", "CH340", 0x1A86, 0x7523, None),
        ];

        // Must prioritize exact VID:PID + serial number over stale COM3 occupied by a different chip
        let matched = match_reconnect_port(&original, &candidates).expect("should match SN-001");
        assert_eq!(matched.port_name, "COM9");
    }

    #[test]
    fn test_match_reconnect_port_unique_vid_pid_without_serial_follows_new_com() {
        let original = usb_port("COM5", "USB-SERIAL CH340", 0x1A86, 0x7523, None);
        let candidates = vec![
            usb_port("COM1", "PCI Serial", 0x0403, 0x6001, Some("FT-1")),
            usb_port("COM12", "USB-SERIAL CH340", 0x1A86, 0x7523, None),
        ];

        let matched = match_reconnect_port(&original, &candidates).expect("should follow CH340");
        assert_eq!(matched.port_name, "COM12");
    }

    #[test]
    fn test_match_reconnect_port_ambiguous_vid_pid_uses_description_or_port_name() {
        let original = usb_port("COM6", "Adapter-B", 0x1A86, 0x7523, None);
        let candidates = vec![
            usb_port("COM8", "Adapter-A", 0x1A86, 0x7523, None),
            usb_port("COM11", "Adapter-B", 0x1A86, 0x7523, None),
        ];

        let matched =
            match_reconnect_port(&original, &candidates).expect("should disambiguate by desc");
        assert_eq!(matched.port_name, "COM11");

        // Fallback for non-USB port without VID:PID
        let pci = PortInfo {
            port_name: "COM2".to_string(),
            description: "PCI Serial Port".to_string(),
            vid_pid: None,
            serial_number: None,
        };
        let pci_candidates = vec![PortInfo {
            port_name: "COM2".to_string(),
            description: "PCI Serial Port".to_string(),
            vid_pid: None,
            serial_number: None,
        }];
        assert_eq!(
            match_reconnect_port(&pci, &pci_candidates).map(|p| p.port_name.as_str()),
            Some("COM2")
        );
    }

    #[test]
    fn test_apply_discovered_ports_updates_selected_port_and_reports_migration() {
        let mut state = ToolbarState::default();
        let mut cfg = SerialConfig {
            port_name: "COM3".to_string(),
            ..SerialConfig::default()
        };
        state.last_connected_identity =
            Some(usb_port("COM3", "USB-SERIAL CH340", 0x1A86, 0x7523, None));

        let notice = state.apply_discovered_ports(
            vec![usb_port("COM7", "USB-SERIAL CH340", 0x1A86, 0x7523, None)],
            &mut cfg,
        );
        assert_eq!(cfg.port_name, "COM7");
        assert!(notice.is_some());
        assert!(notice.unwrap().contains("COM3 -> COM7"));
    }

    #[test]
    fn test_reconnect_refuses_unrelated_port_when_original_device_missing() {
        let mut state = ToolbarState::default();
        let mut cfg = SerialConfig {
            port_name: "COM3".to_string(),
            ..SerialConfig::default()
        };
        state.last_connected_identity = Some(usb_port(
            "COM3",
            "CP2102 USB to UART",
            0x10C4,
            0xEA60,
            Some("SN-100"),
        ));

        // Original CP2102 is unplugged; another unrelated CH340 occupies COM3 and FTDI is on COM8
        let unrelated_ports = vec![
            usb_port("COM3", "USB-SERIAL CH340", 0x1A86, 0x7523, None),
            usb_port("COM8", "FT232R USB UART", 0x0403, 0x6001, Some("FT-99")),
        ];

        let err = state
            .resolve_reconnect_target(unrelated_ports, &mut cfg)
            .expect_err(
                "must refuse to connect to unrelated COM ports when original device is absent",
            );
        assert!(err.contains("未检测到原设备"));
        // Must NOT silently switch config.port_name to COM8 or accept the unrelated CH340 on COM3
        assert_eq!(cfg.port_name, "COM3");
    }

    #[test]
    fn test_reconnect_tracks_moved_device_when_old_com_occupied_by_other_chip() {
        let mut state = ToolbarState::default();
        let mut cfg = SerialConfig {
            port_name: "COM3".to_string(),
            ..SerialConfig::default()
        };
        state.last_connected_identity = Some(usb_port(
            "COM3",
            "CP2102 USB to UART",
            0x10C4,
            0xEA60,
            Some("SN-200"),
        ));

        // Another chip took COM3 while our CP2102 moved to COM9
        let ports = vec![
            usb_port("COM3", "USB-SERIAL CH340", 0x1A86, 0x7523, None),
            usb_port("COM9", "CP2102 USB to UART", 0x10C4, 0xEA60, Some("SN-200")),
        ];

        let (resolved, notice) = state
            .resolve_reconnect_target(ports, &mut cfg)
            .expect("must track CP2102 moved from COM3 to COM9");
        assert_eq!(resolved, "COM9");
        assert_eq!(cfg.port_name, "COM9");
        assert!(notice.unwrap().contains("COM3 -> COM9"));
    }

    #[test]
    fn test_reconnect_non_usb_port_matches_exact_name_without_unrelated_fallback() {
        let mut state = ToolbarState::default();
        let mut cfg = SerialConfig {
            port_name: "COM2".to_string(),
            ..SerialConfig::default()
        };
        state.last_connected_identity = Some(PortInfo {
            port_name: "COM2".to_string(),
            description: "PCI Serial Port".to_string(),
            vid_pid: None,
            serial_number: None,
        });

        // Missing COM2 with another port COM5 present must fail rather than connecting COM5
        let missing = vec![PortInfo {
            port_name: "COM5".to_string(),
            description: "PCI Serial Port".to_string(),
            vid_pid: None,
            serial_number: None,
        }];
        assert!(state.resolve_reconnect_target(missing, &mut cfg).is_err());

        // Present COM2 reconnects cleanly
        let present = vec![PortInfo {
            port_name: "COM2".to_string(),
            description: "PCI Serial Port".to_string(),
            vid_pid: None,
            serial_number: None,
        }];
        let (resolved, notice) = state
            .resolve_reconnect_target(present, &mut cfg)
            .expect("exact non-USB port name should reconnect");
        assert_eq!(resolved, "COM2");
        assert!(notice.is_none());
    }

    #[test]
    fn test_reconnect_refuses_same_vid_pid_device_with_conflicting_serial_number() {
        // Two identical CP2102 adapters with distinct serial numbers (SN-001 vs SN-002).
        let target = usb_port("COM3", "CP2102 USB to UART", 0x10C4, 0xEA60, Some("SN-001"));

        // Case A: SN-001 unplugged, only SN-002 remains on COM4.
        let only_sn002_other_com = vec![usb_port(
            "COM4",
            "CP2102 USB to UART",
            0x10C4,
            0xEA60,
            Some("SN-002"),
        )];
        assert!(
            match_reconnect_port(&target, &only_sn002_other_com).is_none(),
            "must never match SN-002 when target serial is SN-001"
        );

        let mut state = ToolbarState::default();
        let mut cfg = SerialConfig {
            port_name: "COM3".to_string(),
            ..SerialConfig::default()
        };
        state.last_connected_identity = Some(target.clone());
        let err = state
            .resolve_reconnect_target(only_sn002_other_com, &mut cfg)
            .expect_err("resolve_reconnect_target must refuse SN-002 when SN-001 is unplugged");
        assert!(err.contains("未检测到原设备"));
        assert_eq!(cfg.port_name, "COM3");

        // Case B: SN-001 unplugged and SN-002 even happens to occupy the same COM3 name.
        let sn002_same_com = vec![usb_port(
            "COM3",
            "CP2102 USB to UART",
            0x10C4,
            0xEA60,
            Some("SN-002"),
        )];
        assert!(
            match_reconnect_port(&target, &sn002_same_com).is_none(),
            "must refuse SN-002 even when it occupies the same COM3 port name"
        );
        assert!(
            state
                .resolve_reconnect_target(sn002_same_com, &mut cfg)
                .is_err()
        );
        assert_eq!(cfg.port_name, "COM3");
    }

    #[test]
    fn test_custom_baud_mode_toggle_and_preset_sync() {
        let mut state = ToolbarState::default();
        // Default 115200 is a preset -> inline custom input stays collapsed
        assert!(!state.custom_baud_mode);
        assert_eq!(state.baud_input, "115200");

        // Entering custom mode reveals inline input
        state.enter_custom_baud_mode();
        assert!(state.custom_baud_mode);

        // Syncing a non-preset baud rate keeps custom mode expanded
        state.sync_baud_from_config(250_000);
        assert!(state.custom_baud_mode);
        assert_eq!(state.baud_input, "250000");
        assert!(state.baud_error.is_none());

        // Selecting a preset collapses custom mode and updates buffer cleanly
        state.select_preset_baud(921_600);
        assert!(!state.custom_baud_mode);
        assert_eq!(state.baud_input, "921600");
        assert!(state.baud_error.is_none());
    }

    #[test]
    fn test_should_right_align_utility_controls_guards_against_overlap() {
        assert!(!should_right_align_utility_controls(0.0));
        assert!(!should_right_align_utility_controls(-12.0));
        assert!(!should_right_align_utility_controls(f32::NAN));
        assert!(!should_right_align_utility_controls(f32::INFINITY));
        assert!(!should_right_align_utility_controls(
            RIGHT_CONTROLS_MIN_WIDTH - 0.1
        ));
        assert!(should_right_align_utility_controls(
            RIGHT_CONTROLS_MIN_WIDTH
        ));
        assert!(should_right_align_utility_controls(320.0));
    }

    #[test]
    fn test_toolbar_headless_layout_has_zero_overlap_at_narrow_default_and_custom_baud_widths() {
        let scenarios = [
            (
                "compact_860_preset",
                860.0_f32,
                false,
                TransportState::Disconnected,
                Some(2usize),
            ),
            (
                "compact_860_custom_connected",
                860.0_f32,
                true,
                TransportState::Connected,
                None,
            ),
            (
                "narrow_900_preset",
                900.0_f32,
                false,
                TransportState::Disconnected,
                Some(2usize),
            ),
            (
                "narrow_900_custom_connected",
                900.0_f32,
                true,
                TransportState::Connected,
                None,
            ),
            (
                "default_1280_preset",
                1280.0_f32,
                false,
                TransportState::Disconnected,
                Some(2usize),
            ),
            (
                "default_1280_connecting",
                1280.0_f32,
                false,
                TransportState::Connecting,
                Some(2usize),
            ),
            (
                "default_1280_custom_disconnected",
                1280.0_f32,
                true,
                TransportState::Disconnected,
                Some(2usize),
            ),
            (
                "default_1280_custom_connected",
                1280.0_f32,
                true,
                TransportState::Connected,
                Some(2usize),
            ),
            (
                "threshold_edge_preset",
                SINGLE_ROW_MIN_WIDTH + 26.0,
                false,
                TransportState::Disconnected,
                Some(1usize),
            ),
            (
                "threshold_edge_custom_connected",
                SINGLE_ROW_CUSTOM_CONNECTED_MIN_WIDTH + 26.0,
                true,
                TransportState::Connected,
                Some(1usize),
            ),
            (
                "wide_1440_preset",
                1440.0_f32,
                false,
                TransportState::Disconnected,
                Some(2usize),
            ),
            (
                "wide_1440_custom_connected",
                1440.0_f32,
                true,
                TransportState::Connected,
                Some(2usize),
            ),
            (
                "wide_1600_preset",
                1600.0_f32,
                false,
                TransportState::Disconnected,
                Some(1usize),
            ),
            (
                "wide_1600_connecting",
                1600.0_f32,
                false,
                TransportState::Connecting,
                Some(1usize),
            ),
            (
                "wide_1600_custom_connected",
                1600.0_f32,
                true,
                TransportState::Connected,
                Some(2usize),
            ),
            (
                "fullscreen_1920_preset",
                1920.0_f32,
                false,
                TransportState::Disconnected,
                Some(1usize),
            ),
            (
                "fullscreen_1920_custom_connected",
                1920.0_f32,
                true,
                TransportState::Connected,
                Some(1usize),
            ),
        ];

        let mut saw_right_aligned = false;
        let mut saw_inline_fallback = false;

        for theme_mode in [ThemeMode::Light, ThemeMode::Dark] {
            for (label, viewport_width, custom_baud, transport_state, expected_rows) in &scenarios {
                let viewport_width = *viewport_width;
                let custom_baud = *custom_baud;
                let expected_rows = *expected_rows;
                let ctx = egui::Context::default();
                theme::install_fonts_and_theme(&ctx, theme_mode);
                let palette = ThemePalette::for_mode(theme_mode);

                let mut state = ToolbarState {
                    ports: vec![usb_port(
                        "COM3",
                        "CP2102 USB to UART",
                        0x10C4,
                        0xEA60,
                        Some("SN-1"),
                    )],
                    ..ToolbarState::default()
                };
                let mut config = SerialConfig {
                    port_name: "COM3".to_string(),
                    ..SerialConfig::default()
                };
                if custom_baud {
                    state.enter_custom_baud_mode();
                    state.baud_input = "250000".to_string();
                    config.baud_rate = 250_000;
                }

                let raw_input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::Vec2::new(viewport_width, 820.0),
                    )),
                    ..Default::default()
                };

                let mut probe = ToolbarLayoutProbe::default();
                let mut panel_rect = egui::Rect::NOTHING;

                let mut output = ctx.run_ui(raw_input, |ui| {
                    let panel_resp = egui::Panel::top("test_toolbar_panel")
                        .frame(
                            egui::Frame::side_top_panel(ui.style())
                                .fill(palette.bg_panel)
                                .stroke(Stroke::new(1.0, palette.border))
                                .inner_margin(egui::Margin::symmetric(12, 8)),
                        )
                        .show(ui, |ui| {
                            render_toolbar_inner(
                                ui,
                                &mut state,
                                &mut config,
                                AppTransportMode::Serial,
                                SimulatorToolbarView::default(),
                                ReplayToolbarView::default(),
                                transport_state,
                                ProtocolKind::FireWater,
                                WorkspacePreset::Workbench,
                                theme_mode,
                                &palette,
                                Some(&mut probe),
                            )
                        });
                    panel_rect = panel_resp.response.rect;
                });
                output.textures_delta.clear();

                assert!(
                    probe.controls.len() >= 14,
                    "{theme_mode:?} {label}: expected all toolbar control rects to be recorded, got {}",
                    probe.controls.len()
                );

                // Every control must stay strictly inside the horizontal panel bounds
                for (name, rect) in &probe.controls {
                    assert!(
                        rect.left() >= panel_rect.left() - 0.5,
                        "{theme_mode:?} {label}: control '{name}' overflowed left bound: rect={rect:?}, panel={panel_rect:?}"
                    );
                    assert!(
                        rect.right() <= panel_rect.right() + 0.5,
                        "{theme_mode:?} {label}: control '{name}' overflowed right bound: rect={rect:?}, panel={panel_rect:?}"
                    );
                }

                // Every pair of recorded controls must have zero overlap
                for i in 0..probe.controls.len() {
                    for j in (i + 1)..probe.controls.len() {
                        let (name_a, rect_a) = probe.controls[i];
                        let (name_b, rect_b) = probe.controls[j];
                        assert!(
                            !rect_a.intersects(rect_b),
                            "{theme_mode:?} {label}: controls '{name_a}' ({rect_a:?}) and '{name_b}' ({rect_b:?}) overlap! (used_single_row={}, used_right_align={})",
                            probe.used_single_row,
                            probe.used_right_align
                        );
                    }
                }

                let actual_rows = probe.row_count();
                if let Some(expected) = expected_rows {
                    assert_eq!(
                        actual_rows, expected,
                        "{theme_mode:?} {label}: expected {expected} toolbar row(s), got {actual_rows} (used_single_row={}, controls={:?})",
                        probe.used_single_row, probe.controls
                    );
                }

                // At 1280px, verify balanced semantic 2-row layout with utility buttons anchored on Row 1
                if (viewport_width - 1280.0).abs() < f32::EPSILON {
                    assert!(
                        !probe.used_single_row,
                        "{theme_mode:?} {label}: 1280px must use semantic two-row mode"
                    );
                    assert!(
                        probe.used_right_align,
                        "{theme_mode:?} {label}: 1280px row 1 must right-align utility buttons without dropping them"
                    );
                    let brand_y = probe.rect_of("brand").expect("brand").center().y;
                    let reset_y = probe
                        .rect_of("reset_layout")
                        .expect("reset_layout")
                        .center()
                        .y;
                    let theme_y = probe
                        .rect_of("theme_toggle")
                        .expect("theme_toggle")
                        .center()
                        .y;
                    let preset_y = probe
                        .rect_of("preset_combo")
                        .expect("preset_combo")
                        .center()
                        .y;
                    let databits_y = probe.rect_of("databits").expect("databits").center().y;
                    assert!(
                        (reset_y - brand_y).abs() < 6.0 && (theme_y - brand_y).abs() < 6.0,
                        "{theme_mode:?} {label}: utility buttons must sit on Row 1 alongside brand/CTA (brand_y={brand_y}, reset_y={reset_y}, theme_y={theme_y})"
                    );
                    assert!(
                        (preset_y - databits_y).abs() < 6.0 && preset_y > brand_y + 12.0,
                        "{theme_mode:?} {label}: preset_combo must sit cleanly on Row 2 with framing controls (databits_y={databits_y}, preset_y={preset_y})"
                    );
                }

                // At 1600px (preset) and 1920px, verify strict single-row layout with right-aligned utilities
                if viewport_width >= 1920.0 || (viewport_width >= 1600.0 && !custom_baud) {
                    assert!(
                        probe.used_single_row,
                        "{theme_mode:?} {label}: wide/fullscreen viewport must use single-row toolbar mode"
                    );
                    assert!(
                        probe.used_right_align,
                        "{theme_mode:?} {label}: wide/fullscreen viewport must right-align utility buttons"
                    );
                }

                if probe.used_right_align {
                    saw_right_aligned = true;
                } else {
                    saw_inline_fallback = true;
                }
            }
        }

        assert!(
            saw_right_aligned && saw_inline_fallback,
            "expected layout scenarios to exercise both right-align ({saw_right_aligned}) and inline-wrap fallback ({saw_inline_fallback}) branches"
        );
    }

    #[test]
    fn test_toolbar_replay_mode_headless_zero_overlap_across_window_sizes() {
        let active_progress = ReplayProgress {
            current_index: 23,
            total_records: 38,
            elapsed_ns: 3_450_000_000,
            total_duration_ns: 5_700_000_000,
            playing: true,
            speed: 1.0,
            loop_enabled: false,
        };
        let scenarios = [
            ("replay_idle_860", 860.0_f32, false),
            ("replay_active_860", 860.0_f32, true),
            ("replay_idle_900", 900.0_f32, false),
            ("replay_active_900", 900.0_f32, true),
            ("replay_idle_1280", 1280.0_f32, false),
            ("replay_active_1280", 1280.0_f32, true),
            ("replay_active_1600", 1600.0_f32, true),
            ("replay_active_1920", 1920.0_f32, true),
        ];

        for mode in [ThemeMode::Light, ThemeMode::Dark] {
            for (label, viewport_width, is_active) in scenarios {
                let ctx = egui::Context::default();
                theme::install_fonts_and_theme(&ctx, mode);
                let palette = ThemePalette::for_mode(mode);
                let mut state = ToolbarState::default();
                let mut config = SerialConfig::default();
                let replay_view = ReplayToolbarView {
                    active: is_active,
                    loading: false,
                    source_label: is_active.then_some("通用二进制帧演示"),
                    progress: is_active.then_some(active_progress),
                };

                let screen_rect = egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::Vec2::new(viewport_width, 820.0),
                );
                let mut probe = ToolbarLayoutProbe::default();
                let mut panel_rect = egui::Rect::NOTHING;
                let mut out = ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(screen_rect),
                        ..Default::default()
                    },
                    |ui| {
                        let resp = egui::Panel::top("test_replay_toolbar")
                            .frame(
                                egui::Frame::side_top_panel(ui.style())
                                    .fill(palette.bg_panel)
                                    .stroke(Stroke::new(1.0, palette.border))
                                    .inner_margin(egui::Margin::symmetric(12, 8)),
                            )
                            .show(ui, |ui| {
                                render_toolbar_inner(
                                    ui,
                                    &mut state,
                                    &mut config,
                                    AppTransportMode::Replay,
                                    SimulatorToolbarView::default(),
                                    replay_view,
                                    &TransportState::Disconnected,
                                    ProtocolKind::CustomTemplate,
                                    WorkspacePreset::Workbench,
                                    mode,
                                    &palette,
                                    Some(&mut probe),
                                )
                            });
                        panel_rect = resp.response.rect;
                    },
                );
                out.textures_delta.clear();

                for (name, rect) in &probe.controls {
                    assert!(
                        rect.left() >= panel_rect.left() - 0.5
                            && rect.right() <= panel_rect.right() + 0.5,
                        "{mode:?} {label}: control '{name}' overflowed panel: rect={rect:?}, panel={panel_rect:?}"
                    );
                }
                for i in 0..probe.controls.len() {
                    for j in (i + 1)..probe.controls.len() {
                        let (na, ra) = probe.controls[i];
                        let (nb, rb) = probe.controls[j];
                        assert!(
                            !ra.intersects(rb),
                            "{mode:?} {label}: '{na}' ({ra:?}) overlaps '{nb}' ({rb:?})"
                        );
                    }
                }
                if viewport_width >= 1600.0 {
                    assert_eq!(
                        probe.row_count(),
                        1,
                        "{mode:?} {label}: wide replay toolbar must stay single-row, got {} rows ({:?})",
                        probe.row_count(),
                        probe.controls
                    );
                } else if is_active && viewport_width >= 900.0 {
                    assert_eq!(
                        probe.row_count(),
                        2,
                        "{mode:?} {label}: active replay toolbar at {viewport_width}px must be balanced 2-row, got {} rows ({:?})",
                        probe.row_count(),
                        probe.controls
                    );
                }
            }
        }
    }

    #[test]
    fn test_replay_progress_text_previews_target_timestamp_while_dragging() {
        let progress = ReplayProgress {
            current_index: 5,
            total_records: 38,
            elapsed_ns: 750_000_000,
            total_duration_ns: 5_600_000_000,
            playing: true,
            speed: 1.0,
            loop_enabled: false,
        };
        assert_eq!(
            format_replay_progress_text(progress, 0.5, true),
            "跳转 50% · 2.8s/5.6s"
        );
        assert_eq!(
            format_replay_progress_text(progress, progress.ratio(), false),
            "5/38 (13% · 0.8s/5.6s)"
        );

        let zero_dur = ReplayProgress {
            total_duration_ns: 0,
            ..progress
        };
        assert_eq!(
            format_replay_progress_text(zero_dur, 0.75, true),
            "跳转 75%"
        );
    }

    #[test]
    fn test_toolbar_simulator_mode_headless_zero_overlap_across_window_sizes() {
        let sim_states = [
            (
                "stopped",
                SimulatorToolbarView {
                    active: false,
                    streaming: false,
                    stream_frames: 0,
                    tx_loopback: false,
                },
            ),
            (
                "ready",
                SimulatorToolbarView {
                    active: true,
                    streaming: false,
                    stream_frames: 0,
                    tx_loopback: false,
                },
            ),
            (
                "streaming",
                SimulatorToolbarView {
                    active: true,
                    streaming: true,
                    stream_frames: 12_345,
                    tx_loopback: true,
                },
            ),
        ];

        for mode in [ThemeMode::Light, ThemeMode::Dark] {
            for viewport_width in [860.0_f32, 900.0_f32, 1280.0_f32, 1600.0_f32, 1920.0_f32] {
                for (tag, sim_view) in sim_states {
                    let ctx = egui::Context::default();
                    theme::install_fonts_and_theme(&ctx, mode);
                    let palette = ThemePalette::for_mode(mode);
                    let mut state = ToolbarState::default();
                    let mut config = SerialConfig::default();

                    let screen_rect = egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::Vec2::new(viewport_width, 820.0),
                    );
                    let mut probe = ToolbarLayoutProbe::default();
                    let mut panel_rect = egui::Rect::NOTHING;
                    let mut out = ctx.run_ui(
                        egui::RawInput {
                            screen_rect: Some(screen_rect),
                            ..Default::default()
                        },
                        |ui| {
                            let resp = egui::Panel::top("test_sim_toolbar")
                                .frame(
                                    egui::Frame::side_top_panel(ui.style())
                                        .fill(palette.bg_panel)
                                        .stroke(Stroke::new(1.0, palette.border))
                                        .inner_margin(egui::Margin::symmetric(12, 8)),
                                )
                                .show(ui, |ui| {
                                    render_toolbar_inner(
                                        ui,
                                        &mut state,
                                        &mut config,
                                        AppTransportMode::Simulator,
                                        sim_view,
                                        ReplayToolbarView::default(),
                                        &TransportState::Connected,
                                        ProtocolKind::CustomTemplate,
                                        WorkspacePreset::Workbench,
                                        mode,
                                        &palette,
                                        Some(&mut probe),
                                    )
                                });
                            panel_rect = resp.response.rect;
                        },
                    );
                    out.textures_delta.clear();

                    for (name, rect) in &probe.controls {
                        assert!(
                            rect.left() >= panel_rect.left() - 0.5
                                && rect.right() <= panel_rect.right() + 0.5,
                            "{mode:?} sim {tag} w={viewport_width}: '{name}' overflowed panel: rect={rect:?}, panel={panel_rect:?}"
                        );
                    }
                    for i in 0..probe.controls.len() {
                        for j in (i + 1)..probe.controls.len() {
                            let (na, ra) = probe.controls[i];
                            let (nb, rb) = probe.controls[j];
                            assert!(
                                !ra.intersects(rb),
                                "{mode:?} sim {tag} w={viewport_width}: '{na}' ({ra:?}) overlaps '{nb}' ({rb:?})"
                            );
                        }
                    }

                    if viewport_width >= 1600.0 {
                        assert_eq!(
                            probe.row_count(),
                            1,
                            "{mode:?} sim {tag} w={viewport_width}: wide simulator toolbar must stay single-row, got {} rows ({:?})",
                            probe.row_count(),
                            probe.controls
                        );
                    } else if viewport_width >= 900.0 {
                        assert_eq!(
                            probe.row_count(),
                            2,
                            "{mode:?} sim {tag} w={viewport_width}: standard/narrow simulator toolbar must be balanced 2-row, got {} rows ({:?})",
                            probe.row_count(),
                            probe.controls
                        );
                    }
                }
            }
        }
    }

    fn collect_toolbar_texts(shapes: &[egui::epaint::ClippedShape]) -> Vec<String> {
        fn visit(shape: &egui::Shape, out: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(text) => out.push(text.galley.text().to_owned()),
                egui::Shape::Vec(children) => {
                    for child in children {
                        visit(child, out);
                    }
                }
                _ => {}
            }
        }
        let mut texts = Vec::new();
        for clipped in shapes {
            visit(&clipped.shape, &mut texts);
        }
        texts
    }

    #[test]
    fn test_parity_labels_localized_in_chinese_and_rendered_without_english_none() {
        assert_eq!(parity_label(ParityMode::None), "无校验");
        assert_eq!(parity_label(ParityMode::Odd), "奇校验");
        assert_eq!(parity_label(ParityMode::Even), "偶校验");

        for (parity, expected_label) in [
            (ParityMode::None, "无校验"),
            (ParityMode::Odd, "奇校验"),
            (ParityMode::Even, "偶校验"),
        ] {
            let ctx = egui::Context::default();
            theme::install_fonts_and_theme(&ctx, ThemeMode::Light);
            let palette = ThemePalette::for_mode(ThemeMode::Light);
            let mut state = ToolbarState::default();
            let mut config = SerialConfig {
                parity,
                ..SerialConfig::default()
            };
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::Vec2::new(1280.0, 820.0),
                    )),
                    ..Default::default()
                },
                |ui| {
                    egui::Panel::top("test_parity_toolbar").show(ui, |ui| {
                        render_toolbar(
                            ui,
                            &mut state,
                            &mut config,
                            AppTransportMode::Serial,
                            SimulatorToolbarView::default(),
                            ReplayToolbarView::default(),
                            &TransportState::Disconnected,
                            ProtocolKind::FireWater,
                            WorkspacePreset::Workbench,
                            ThemeMode::Light,
                            &palette,
                        );
                    });
                },
            );
            output.textures_delta.clear();

            let texts = collect_toolbar_texts(&output.shapes);
            assert!(
                texts.iter().any(|t| t == expected_label),
                "expected localized parity label '{expected_label}' in toolbar, got {texts:?}"
            );
            assert!(
                !texts
                    .iter()
                    .any(|t| t == "None" || t == "Odd" || t == "Even"),
                "toolbar must not render raw English parity labels (None/Odd/Even), got {texts:?}"
            );
        }
    }
}
