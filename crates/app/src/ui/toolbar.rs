//! Top serial configuration toolbar: port discovery, VID:PID reconnect matching,
//! preset + custom baud rate validation, framing parameters, and live DTR/RTS control.

use baudcraft_core::{
    DataBits, FlowControlMode, PRESET_BAUD_RATES, ParityMode, PortInfo, ProtocolKind, SerialConfig,
    StopBitsMode, TransportState,
};
use egui::{CornerRadius, RichText, Stroke, Vec2};

use crate::app::WorkspacePreset;
use crate::theme::{self, ThemeMode, ThemePalette};

/// Minimum remaining horizontal width required to right-align the utility controls
/// (`重置布局` + theme toggle) on the current toolbar row without overlapping preceding widgets.
pub const RIGHT_CONTROLS_MIN_WIDTH: f32 = 188.0;

/// Returns `true` when `available_width` on the current toolbar row is wide enough to safely
/// right-align the utility controls; otherwise callers must emit them inline so
/// `horizontal_wrapped` wraps cleanly without overlap.
#[must_use]
pub fn should_right_align_utility_controls(available_width: f32) -> bool {
    available_width.is_finite() && available_width >= RIGHT_CONTROLS_MIN_WIDTH
}

/// User-triggered actions emitted by the top toolbar for the application controller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolbarAction {
    RefreshPorts,
    Connect,
    Disconnect,
    SetDtr(bool),
    SetRts(bool),
    ApplyBaudRate(u32),
    SetProtocol(ProtocolKind),
    SetWorkspacePreset(WorkspacePreset),
    ResetLayout,
    ToggleTheme,
}

/// Persistent UI state for the top serial configuration bar.
#[derive(Debug, Clone)]
pub struct ToolbarState {
    pub ports: Vec<PortInfo>,
    pub last_connected_identity: Option<PortInfo>,
    pub baud_input: String,
    pub baud_error: Option<String>,
    pub custom_baud_mode: bool,
    pub dtr_active: bool,
    pub rts_active: bool,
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

fn parity_label(parity: ParityMode) -> &'static str {
    match parity {
        ParityMode::None => "None",
        ParityMode::Odd => "Odd",
        ParityMode::Even => "Even",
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
    }
}

fn protocol_menu_label(kind: ProtocolKind) -> &'static str {
    match kind {
        ProtocolKind::Raw => "Raw 透传",
        ProtocolKind::FireWater => "FireWater CSV",
        ProtocolKind::JustFloat => "JustFloat 二进制",
    }
}

/// Renders the top serial parameter & control bar and collects any emitted [`ToolbarAction`]s.
#[allow(clippy::too_many_arguments)]
pub fn render_toolbar(
    ui: &mut egui::Ui,
    state: &mut ToolbarState,
    config: &mut SerialConfig,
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
    used_right_align: bool,
}

#[cfg(test)]
impl ToolbarLayoutProbe {
    fn record(&mut self, name: &'static str, rect: egui::Rect) {
        self.controls.push((name, rect));
    }
}

#[allow(clippy::too_many_arguments)]
fn render_toolbar_inner(
    ui: &mut egui::Ui,
    state: &mut ToolbarState,
    config: &mut SerialConfig,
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
    let params_editable = !is_connected && !is_connecting;
    let control_radius = CornerRadius::same(theme::CORNER_RADIUS);

    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(theme::GRID_UNIT, theme::GRID_UNIT * 0.75);

        // Brand wordmark
        ui.label(
            RichText::new("BaudCraft")
                .strong()
                .size(15.0)
                .color(palette.accent),
        );
        ui.separator();

        // Port selector
        ui.label(RichText::new("端口").color(palette.text_muted));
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

        ui.add_enabled_ui(params_editable, |ui| {
            egui::ComboBox::from_id_salt("toolbar_port_combo")
                .selected_text(selected_label)
                .width(186.0)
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
                });
        });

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

        ui.separator();

        // Streamlined baud rate selector: single dropdown with presets + "自定义..." (expands
        // inline numeric input only when custom mode is chosen or an error is active)
        ui.label(RichText::new("波特率").color(palette.text_muted));
        let show_custom_input = state.custom_baud_mode || state.baud_error.is_some();
        let baud_combo_label = if show_custom_input {
            if state.baud_error.is_none() {
                format!("自定义 ({})", config.baud_rate)
            } else {
                "自定义".to_string()
            }
        } else {
            config.baud_rate.to_string()
        };

        ui.add_enabled_ui(!is_connecting, |ui| {
            egui::ComboBox::from_id_salt("toolbar_baud_preset")
                .selected_text(baud_combo_label)
                .width(92.0)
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
                });
        });

        if show_custom_input {
            let parsed_baud = parse_custom_baud_rate(&state.baud_input);
            state.baud_error = parsed_baud.as_ref().err().cloned();
            let baud_stroke = if state.baud_error.is_some() {
                Stroke::new(1.5, palette.alert_red)
            } else {
                Stroke::new(1.0, palette.border)
            };

            let baud_edit_resp = egui::Frame::new()
                .fill(palette.input_bg())
                .stroke(baud_stroke)
                .corner_radius(control_radius)
                .inner_margin(egui::Margin::symmetric(6, 2))
                .show(ui, |ui| {
                    ui.add_enabled(
                        !is_connecting,
                        egui::TextEdit::singleline(&mut state.baud_input)
                            .desired_width(82.0)
                            .frame(egui::Frame::NONE)
                            .hint_text("自定义 bps"),
                    )
                })
                .inner;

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
                if ui
                    .add_enabled(
                        can_apply_baud,
                        egui::Button::new("应用")
                            .fill(palette.bg_elevated)
                            .stroke(Stroke::new(1.0, palette.border))
                            .corner_radius(control_radius),
                    )
                    .on_hover_text("在线热更新串口波特率")
                    .clicked()
                    && let Ok(rate) = parsed_baud
                {
                    actions.push(ToolbarAction::ApplyBaudRate(rate));
                }
            }
        }

        ui.separator();

        // DataBits / Parity / StopBits / FlowControl (locked while connected or connecting)
        ui.add_enabled_ui(params_editable, |ui| {
            egui::ComboBox::from_id_salt("toolbar_databits")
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
                });

            egui::ComboBox::from_id_salt("toolbar_parity")
                .selected_text(parity_label(config.parity))
                .width(54.0)
                .show_ui(ui, |ui| {
                    for parity in [ParityMode::None, ParityMode::Even, ParityMode::Odd] {
                        ui.selectable_value(&mut config.parity, parity, parity_label(parity));
                    }
                });

            egui::ComboBox::from_id_salt("toolbar_stopbits")
                .selected_text(format!("{}停", stop_bits_label(config.stop_bits)))
                .width(44.0)
                .show_ui(ui, |ui| {
                    for stop in [StopBitsMode::One, StopBitsMode::Two] {
                        ui.selectable_value(&mut config.stop_bits, stop, stop_bits_label(stop));
                    }
                });

            egui::ComboBox::from_id_salt("toolbar_flow")
                .selected_text(flow_control_label(config.flow_control))
                .width(96.0)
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
                });
        });

        ui.separator();

        // DTR / RTS controls (configure initial level when disconnected; live toggle when connected)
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

        ui.separator();

        // Primary Connect / Disconnect CTA button (distinct visual hierarchy)
        if is_connected {
            let btn =
                egui::Button::new(RichText::new("关闭串口").strong().color(palette.alert_red))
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
            let connecting_fg = if palette.is_dark() {
                palette.tx_amber
            } else {
                // Deep amber-800 delivers >= 7:1 contrast on the Light warning surface without
                // `add_enabled(false)` dimming.
                egui::Color32::from_rgb(0x92, 0x40, 0x0E)
            };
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

        ui.separator();

        // Protocol hot-switch dropdown (Raw / FireWater CSV / JustFloat binary)
        let mut selected_protocol = active_protocol;
        let proto_combo_resp = ui
            .add_enabled_ui(!is_connecting, |ui| {
                egui::ComboBox::from_id_salt("toolbar_protocol_combo")
                    .selected_text(protocol_short_label(active_protocol))
                    .width(96.0)
                    .show_ui(ui, |ui| {
                        for kind in [
                            ProtocolKind::Raw,
                            ProtocolKind::FireWater,
                            ProtocolKind::JustFloat,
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
                        "切换波形解码协议（连接态即时热切换，未连接态将在打开串口后自动生效）",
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

        // Workspace layout preset switcher (SerialOnly / Oscilloscope / Workbench)
        let mut selected_preset = active_preset;
        let preset_combo_resp = egui::ComboBox::from_id_salt("toolbar_workspace_preset")
            .selected_text(active_preset.label())
            .width(82.0)
            .show_ui(ui, |ui| {
                for preset in WorkspacePreset::ALL {
                    ui.selectable_value(&mut selected_preset, preset, preset.label());
                }
            })
            .response
            .on_hover_text("一键切换工作台视图预设（纯串口 / 示波器 / 全能分栏）");
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.record("preset_combo", preset_combo_resp.rect);
        }
        #[cfg(not(test))]
        drop(preset_combo_resp);
        if selected_preset != active_preset {
            actions.push(ToolbarAction::SetWorkspacePreset(selected_preset));
        }

        // Utility controls: right-align only when remaining width is guaranteed not to overlap
        // preceding widgets; otherwise emit inline so `horizontal_wrapped` wraps cleanly.
        let render_reset_btn =
            |ui: &mut egui::Ui,
             actions: &mut Vec<ToolbarAction>,
             #[cfg(test)] probe: &mut Option<&mut ToolbarLayoutProbe>| {
                let reset_btn =
                    egui::Button::new(RichText::new("重置布局").color(palette.text_muted))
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
                    &mut actions,
                    #[cfg(test)]
                    &mut probe,
                );
                render_reset_btn(
                    ui,
                    &mut actions,
                    #[cfg(test)]
                    &mut probe,
                );
            });
        } else {
            render_reset_btn(
                ui,
                &mut actions,
                #[cfg(test)]
                &mut probe,
            );
            render_theme_btn(
                ui,
                &mut actions,
                #[cfg(test)]
                &mut probe,
            );
        }
    });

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
                "narrow_900_preset",
                900.0_f32,
                false,
                TransportState::Disconnected,
            ),
            (
                "narrow_900_custom_connected",
                900.0_f32,
                true,
                TransportState::Connected,
            ),
            (
                "default_1280_preset",
                1280.0_f32,
                false,
                TransportState::Disconnected,
            ),
            (
                "default_1280_connecting",
                1280.0_f32,
                false,
                TransportState::Connecting,
            ),
            (
                "default_1280_custom_disconnected",
                1280.0_f32,
                true,
                TransportState::Disconnected,
            ),
            (
                "default_1280_custom_connected",
                1280.0_f32,
                true,
                TransportState::Connected,
            ),
            (
                "wide_1440_preset",
                1440.0_f32,
                false,
                TransportState::Disconnected,
            ),
            (
                "wide_1520_preset",
                1520.0_f32,
                false,
                TransportState::Disconnected,
            ),
            (
                "wide_1600_preset",
                1600.0_f32,
                false,
                TransportState::Disconnected,
            ),
            (
                "wide_1600_custom_connected",
                1600.0_f32,
                true,
                TransportState::Connected,
            ),
            (
                "ultrawide_1800_preset",
                1800.0_f32,
                false,
                TransportState::Disconnected,
            ),
        ];

        let mut saw_right_aligned = false;
        let mut saw_inline_fallback = false;

        for (label, viewport_width, custom_baud, transport_state) in scenarios {
            let ctx = egui::Context::default();
            theme::install_fonts_and_theme(&ctx, ThemeMode::Light);
            let palette = ThemePalette::for_mode(ThemeMode::Light);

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
                            &transport_state,
                            ProtocolKind::FireWater,
                            WorkspacePreset::Workbench,
                            ThemeMode::Light,
                            &palette,
                            Some(&mut probe),
                        )
                    });
                panel_rect = panel_resp.response.rect;
            });
            output.textures_delta.clear();

            assert!(
                probe.controls.len() >= 6,
                "{label}: expected all toolbar control rects (including protocol & preset) to be recorded"
            );

            // Every control must stay strictly inside the horizontal panel bounds
            for (name, rect) in &probe.controls {
                assert!(
                    rect.left() >= panel_rect.left() - 0.5,
                    "{label}: control '{name}' overflowed left bound: rect={rect:?}, panel={panel_rect:?}"
                );
                assert!(
                    rect.right() <= panel_rect.right() + 0.5,
                    "{label}: control '{name}' overflowed right bound: rect={rect:?}, panel={panel_rect:?}"
                );
            }

            // Every pair of recorded controls must have zero overlap
            for i in 0..probe.controls.len() {
                for j in (i + 1)..probe.controls.len() {
                    let (name_a, rect_a) = probe.controls[i];
                    let (name_b, rect_b) = probe.controls[j];
                    assert!(
                        !rect_a.intersects(rect_b),
                        "{label}: controls '{name_a}' ({rect_a:?}) and '{name_b}' ({rect_b:?}) overlap! (used_right_align={})",
                        probe.used_right_align
                    );
                }
            }

            if probe.used_right_align {
                saw_right_aligned = true;
            } else {
                saw_inline_fallback = true;
            }

            if label == "ultrawide_1800_preset" {
                assert!(
                    probe.used_right_align,
                    "{label}: expected right-aligned utility controls on wide viewport"
                );
            }
        }

        assert!(
            saw_right_aligned && saw_inline_fallback,
            "expected layout scenarios to exercise both right-align ({saw_right_aligned}) and inline-wrap fallback ({saw_inline_fallback}) branches"
        );
    }
}
