//! IME-safe transmit control panel: ASCII/Hex mode, read-only Hex validation, line endings,
//! deduplicated send history, and generation-guarded periodic transmission controls.

use baudcraft_core::{HexParseError, TransportState, validate_and_parse_hex};
use egui::{CornerRadius, RichText, Stroke, Vec2};

use crate::theme::{self, ThemePalette};

/// Maximum number of deduplicated entries retained in the send history dropdown.
pub const MAX_SEND_HISTORY: usize = 50;
/// Maximum permitted periodic transmission interval in milliseconds (`24 hours` = `86_400_000 ms`).
pub const MAX_PERIODIC_INTERVAL_MS: u64 =
    baudcraft_transports::MAX_PERIODIC_TX_INTERVAL.as_millis() as u64;

/// Transmit encoding mode for the send input box.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SendMode {
    #[default]
    Ascii,
    Hex,
}

/// Optional line terminator appended after encoding the send payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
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
}

/// Actions emitted by the send panel for [`crate::app::BaudCraftApp`] to execute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendAction {
    SendOnce {
        payload: Vec<u8>,
        raw_input: String,
    },
    StartPeriodic {
        interval_ms: u64,
        payload: Vec<u8>,
        raw_input: String,
    },
    StopPeriodic,
}

/// Persistent UI state for the transmit panel.
#[derive(Debug, Clone)]
pub struct SendPanelState {
    /// Raw user text buffer. **Never mutated by Hex validation** so Windows IME Preedit
    /// composition remains intact.
    pub input: String,
    pub mode: SendMode,
    pub line_ending: LineEnding,
    pub history: Vec<String>,
    pub periodic_interval_input: String,
}

impl Default for SendPanelState {
    fn default() -> Self {
        Self {
            input: String::new(),
            mode: SendMode::Ascii,
            line_ending: LineEnding::CrLf,
            history: Vec::new(),
            periodic_interval_input: "1000".to_string(),
        }
    }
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

/// Renders the IME-safe send panel and collects any emitted [`SendAction`]s.
pub fn render_send_panel(
    ui: &mut egui::Ui,
    state: &mut SendPanelState,
    transport_state: &TransportState,
    is_periodic_running: bool,
    palette: &ThemePalette,
) -> Vec<SendAction> {
    let mut actions = Vec::new();
    let is_connected = matches!(transport_state, TransportState::Connected);
    let control_radius = CornerRadius::same(theme::CORNER_RADIUS);

    // Pure read-only validation of current input & periodic interval
    let payload_res = build_tx_payload(&state.input, state.mode, state.line_ending);
    let hex_error = if state.mode == SendMode::Hex {
        payload_res.as_ref().err().cloned()
    } else {
        None
    };
    let interval_res = parse_periodic_interval_ms(&state.periodic_interval_input);

    let editor_editable = !is_periodic_running;
    const PERIODIC_LOCK_HINT: &str = "定时发送运行中，请先停止定时发送再编辑";

    // Row 1: Encoding mode, line ending, send history dropdown (locked while periodic TX runs)
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(theme::GRID_UNIT, theme::GRID_UNIT * 0.5);

        ui.label(RichText::new("发送格式").color(palette.text_muted));
        ui.add_enabled_ui(editor_editable, |ui| {
            ui.selectable_value(&mut state.mode, SendMode::Ascii, "ASCII")
                .on_disabled_hover_text(PERIODIC_LOCK_HINT);
            ui.selectable_value(&mut state.mode, SendMode::Hex, "HEX")
                .on_disabled_hover_text(PERIODIC_LOCK_HINT);
        });

        ui.separator();

        ui.label(RichText::new("尾缀").color(palette.text_muted));
        ui.add_enabled_ui(editor_editable, |ui| {
            egui::ComboBox::from_id_salt("send_line_ending_combo")
                .selected_text(state.line_ending.label())
                .width(104.0)
                .show_ui(ui, |ui| {
                    for ending in [
                        LineEnding::None,
                        LineEnding::CrLf,
                        LineEnding::Lf,
                        LineEnding::Cr,
                    ] {
                        ui.selectable_value(&mut state.line_ending, ending, ending.label());
                    }
                })
                .response
                .on_disabled_hover_text(PERIODIC_LOCK_HINT);
        });

        ui.separator();

        ui.add_enabled_ui(editor_editable, |ui| {
            egui::ComboBox::from_id_salt("send_history_combo")
                .selected_text(format!("发送历史 ({})", state.history.len()))
                .width(150.0)
                .show_ui(ui, |ui| {
                    if state.history.is_empty() {
                        ui.label(RichText::new("暂无发送历史").color(palette.text_muted));
                    } else {
                        let mut picked: Option<String> = None;
                        for item in &state.history {
                            let preview = truncate_preview(item, 42);
                            if ui.selectable_label(false, preview).clicked() {
                                picked = Some(item.clone());
                            }
                        }
                        if let Some(selected) = picked {
                            state.input = selected;
                        }
                    }
                })
                .response
                .on_disabled_hover_text(PERIODIC_LOCK_HINT);
        });

        if let Ok(ref payload) = payload_res {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    RichText::new(format!("{} 字节", payload.len()))
                        .monospace()
                        .color(palette.text_muted),
                );
            });
        }
    });

    ui.add_space(theme::GRID_UNIT * 0.5);

    // Row 2: IME-safe input box (red border on Hex validation error; NEVER mutates `state.input`;
    // locked while periodic TX is active so displayed payload stays 100% consistent with wire TX).
    let input_stroke = if hex_error.is_some() {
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

    egui::Frame::new()
        .fill(palette.input_bg())
        .stroke(input_stroke)
        .corner_radius(control_radius)
        .inner_margin(egui::Margin::same(8))
        .show(ui, |ui| {
            let desired_height = (ui.available_height() - 56.0).clamp(48.0, 180.0);
            egui::ScrollArea::vertical()
                .id_salt("send_input_scroll")
                .max_height(desired_height)
                .show(ui, |ui| {
                    ui.add_enabled(
                        editor_editable,
                        egui::TextEdit::multiline(&mut state.input)
                            .font(egui::TextStyle::Monospace)
                            .desired_width(f32::INFINITY)
                            .desired_rows(3)
                            .frame(egui::Frame::NONE)
                            .hint_text(hint),
                    )
                    .on_disabled_hover_text(PERIODIC_LOCK_HINT);
                });
        });

    if is_periodic_running {
        ui.add_space(2.0);
        ui.label(RichText::new(PERIODIC_LOCK_HINT).color(palette.tx_amber));
    }

    // Display precise Hex validation error directly underneath without touching `state.input`
    if let Some(ref err) = hex_error {
        ui.add_space(2.0);
        ui.label(RichText::new(err).color(palette.alert_red));
    }

    ui.add_space(theme::GRID_UNIT * 0.5);

    // Row 3: Send button + Periodic TX interval & Start/Stop control
    let payload_ready = payload_res.as_ref().ok().filter(|p| !p.is_empty());
    let can_send_once = is_connected && payload_ready.is_some();

    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(theme::GRID_UNIT, theme::GRID_UNIT * 0.5);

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

        let disabled_reason = if !is_connected {
            "串口未连接，请先打开串口"
        } else if hex_error.is_some() {
            "Hex 格式存在错误，请修正后再发送"
        } else {
            "发送内容为空（可输入文本或选择非空尾缀）"
        };

        if ui
            .add_enabled(can_send_once, send_btn)
            .on_disabled_hover_text(disabled_reason)
            .clicked()
            && let Some(payload) = payload_ready
        {
            actions.push(SendAction::SendOnce {
                payload: payload.clone(),
                raw_input: state.input.clone(),
            });
        }

        ui.separator();

        // Periodic TX controls
        ui.label(RichText::new("定时周期 (ms)").color(palette.text_muted));
        let interval_stroke = if interval_res.is_err() {
            Stroke::new(1.5, palette.alert_red)
        } else {
            Stroke::new(1.0, palette.border)
        };
        let interval_resp = egui::Frame::new()
            .fill(palette.input_bg())
            .stroke(interval_stroke)
            .corner_radius(control_radius)
            .inner_margin(egui::Margin::symmetric(6, 2))
            .show(ui, |ui| {
                ui.add_enabled(
                    !is_periodic_running,
                    egui::TextEdit::singleline(&mut state.periodic_interval_input)
                        .desired_width(72.0)
                        .frame(egui::Frame::NONE)
                        .hint_text("ms >= 1"),
                )
            })
            .inner;
        if let Err(ref err) = interval_res {
            interval_resp.on_hover_text(err);
        }

        if is_periodic_running {
            let stop_btn =
                egui::Button::new(RichText::new("停止定时").strong().color(palette.alert_red))
                    .fill(palette.error_surface_bg())
                    .stroke(Stroke::new(1.0, palette.alert_red))
                    .corner_radius(control_radius);
            if ui
                .add(stop_btn)
                .on_hover_text("立即停止定时发送并推进代际丢弃队列残留帧")
                .clicked()
            {
                actions.push(SendAction::StopPeriodic);
            }
            ui.label(RichText::new("定时发送运行中").color(palette.tx_amber));
        } else {
            let can_start_periodic = can_send_once && interval_res.is_ok();
            let periodic_disabled_reason = if !is_connected {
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

            if ui
                .add_enabled(
                    can_start_periodic,
                    egui::Button::new("启动定时")
                        .fill(palette.bg_elevated)
                        .stroke(Stroke::new(1.0, palette.border))
                        .corner_radius(control_radius),
                )
                .on_disabled_hover_text(periodic_disabled_reason)
                .clicked()
                && let (Ok(interval_ms), Some(payload)) = (interval_res.as_ref(), payload_ready)
            {
                actions.push(SendAction::StartPeriodic {
                    interval_ms: *interval_ms,
                    payload: payload.clone(),
                    raw_input: state.input.clone(),
                });
            }
        }
    });

    if !is_periodic_running && let Err(ref err) = interval_res {
        ui.add_space(2.0);
        ui.label(RichText::new(err).color(palette.alert_red));
    }

    actions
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
}
