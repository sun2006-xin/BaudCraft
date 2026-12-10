//! Bottom status bar: 5-state transport status indicator, live RX/TX throughput & drop counters,
//! one-click reconnect on error, and direct-to-disk capture (`.bin` / `.log`) controls.

use std::path::PathBuf;

use baudcraft_core::{DataBits, ParityMode, SerialConfig, StopBitsMode, TransportState};
use baudcraft_transports::{LogSinkConfig, SessionStatsSnapshot};
use egui::{Color32, CornerRadius, RichText, Stroke, Vec2};

use crate::theme::{self, ThemePalette};

/// Disk capture file format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DiskLogFormat {
    #[default]
    RawBinary,
    TextLog,
}

impl DiskLogFormat {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::RawBinary => ".bin 原始",
            Self::TextLog => ".log 文本",
        }
    }

    #[must_use]
    pub const fn extension(self) -> &'static str {
        match self {
            Self::RawBinary => "bin",
            Self::TextLog => "log",
        }
    }

    #[must_use]
    pub fn build_config(self, path: PathBuf) -> LogSinkConfig {
        match self {
            Self::RawBinary => LogSinkConfig::RawBinary(path),
            Self::TextLog => LogSinkConfig::TextLog(path),
        }
    }
}

/// Severity level for transient operational notifications displayed in the status bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeSeverity {
    Info,
    Warning,
    Error,
}

/// Explicit operational notification so errors and warnings are never silently swallowed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusNotice {
    pub message: String,
    pub severity: NoticeSeverity,
}

impl StatusNotice {
    #[must_use]
    pub fn info(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            severity: NoticeSeverity::Info,
        }
    }

    #[must_use]
    pub fn warning(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            severity: NoticeSeverity::Warning,
        }
    }

    #[must_use]
    pub fn error(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            severity: NoticeSeverity::Error,
        }
    }
}

/// User actions emitted by the bottom status bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatusBarAction {
    Reconnect,
    StartLogging {
        path: PathBuf,
        format: DiskLogFormat,
    },
    StopLogging,
    DismissNotice,
}

/// Persistent UI state for the bottom status bar and disk capture controls.
#[derive(Debug, Clone)]
pub struct StatusBarState {
    pub log_format: DiskLogFormat,
    pub log_path_input: String,
    pub notice: Option<StatusNotice>,
}

impl Default for StatusBarState {
    fn default() -> Self {
        let default_path = std::env::temp_dir()
            .join("baudcraft_capture.bin")
            .to_string_lossy()
            .into_owned();
        Self {
            log_format: DiskLogFormat::RawBinary,
            log_path_input: default_path,
            notice: None,
        }
    }
}

impl StatusBarState {
    /// Updates the file extension when toggling between `.bin` and `.log` if the path currently
    /// ends with the opposite standard extension.
    pub fn set_log_format(&mut self, next: DiskLogFormat) {
        if self.log_format == next {
            return;
        }
        let prev_ext = format!(".{}", self.log_format.extension());
        let next_ext = format!(".{}", next.extension());
        if self.log_path_input.ends_with(&prev_ext) {
            let stem_len = self.log_path_input.len() - prev_ext.len();
            self.log_path_input.truncate(stem_len);
            self.log_path_input.push_str(&next_ext);
        }
        self.log_format = next;
    }
}

/// Read-only view of session telemetry rendered by the bottom status bar.
pub struct StatusSnapshot<'a> {
    pub transport_state: &'a TransportState,
    pub config: &'a SerialConfig,
    pub available_port_count: usize,
    pub stats: SessionStatsSnapshot,
    pub log_dropped: u64,
    pub log_errors: u64,
    pub is_logging: bool,
    pub has_session: bool,
}

/// Formats a byte count using compact binary units (`B`, `KB`, `MB`, `GB`).
#[must_use]
pub fn format_byte_count(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;

    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.2} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

/// Formats a throughput rate in bytes per second (`B/s`, `KB/s`, `MB/s`).
#[must_use]
pub fn format_rate_bps(bps: f64) -> String {
    if !bps.is_finite() || bps <= 0.0 {
        return "0 B/s".to_string();
    }
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    if bps >= MB {
        format!("{:.2} MB/s", bps / MB)
    } else if bps >= KB {
        format!("{:.1} KB/s", bps / KB)
    } else {
        format!("{bps:.0} B/s")
    }
}

fn format_framing_tag(config: &SerialConfig) -> String {
    let data = match config.data_bits {
        DataBits::Five => '5',
        DataBits::Six => '6',
        DataBits::Seven => '7',
        DataBits::Eight => '8',
    };
    let parity = match config.parity {
        ParityMode::None => 'N',
        ParityMode::Odd => 'O',
        ParityMode::Even => 'E',
    };
    let stop = match config.stop_bits {
        StopBitsMode::One => '1',
        StopBitsMode::Two => '2',
    };
    format!("{data}{parity}{stop}")
}

/// Renders the bottom status bar and collects any emitted [`StatusBarAction`]s.
pub fn render_status_bar(
    ui: &mut egui::Ui,
    state: &mut StatusBarState,
    snapshot: &StatusSnapshot<'_>,
    palette: &ThemePalette,
) -> Vec<StatusBarAction> {
    let mut actions = Vec::new();
    let control_radius = CornerRadius::same(theme::CORNER_RADIUS);

    // Optional alert / operational notice strip above main status line
    if let Some(ref notice) = state.notice {
        let (bg, border, text_color, prefix) = match notice.severity {
            NoticeSeverity::Info => (
                palette.info_surface_bg(),
                palette.accent,
                palette.accent,
                "提示",
            ),
            NoticeSeverity::Warning => (
                palette.warning_surface_bg(),
                palette.tx_amber,
                palette.tx_amber,
                "警告",
            ),
            NoticeSeverity::Error => (
                palette.error_surface_bg(),
                palette.alert_red,
                palette.alert_red,
                "错误",
            ),
        };
        let mut dismissed = false;
        egui::Frame::new()
            .fill(bg)
            .stroke(Stroke::new(1.0, border))
            .corner_radius(control_radius)
            .inner_margin(egui::Margin::symmetric(10, 4))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("[{prefix}]"))
                            .strong()
                            .color(text_color),
                    );
                    ui.label(RichText::new(&notice.message).color(palette.text_primary));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("×").on_hover_text("关闭提示").clicked() {
                            dismissed = true;
                        }
                    });
                });
            });
        if dismissed {
            actions.push(StatusBarAction::DismissNotice);
        }
        ui.add_space(4.0);
    }

    // Main telemetry & disk capture row
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(theme::GRID_UNIT, theme::GRID_UNIT * 0.5);

        // 1. Transport state badge (covers Empty, Disconnected, Connecting, Connected, Error)
        match snapshot.transport_state {
            TransportState::Connected => {
                ui.label(
                    RichText::new(format!(
                        "● 已连接 · {} · {} {}",
                        snapshot.config.port_name,
                        snapshot.config.baud_rate,
                        format_framing_tag(snapshot.config)
                    ))
                    .strong()
                    .color(palette.rx_green),
                );
            }
            TransportState::Connecting => {
                ui.label(
                    RichText::new(format!("◐ 连接中 ({})...", snapshot.config.port_name))
                        .strong()
                        .color(palette.tx_amber),
                );
            }
            TransportState::Error(err) => {
                ui.label(
                    RichText::new("✖ 连接异常")
                        .strong()
                        .color(palette.alert_red),
                );
                ui.label(RichText::new(err.to_string()).color(palette.alert_red));
                let reconnect_btn =
                    egui::Button::new(RichText::new("一键重连").strong().color(Color32::WHITE))
                        .fill(palette.alert_red)
                        .stroke(Stroke::NONE)
                        .corner_radius(control_radius);
                if ui
                    .add(reconnect_btn)
                    .on_hover_text("重新扫描串口并按 VID:PID / 序列号自动匹配重连")
                    .clicked()
                {
                    actions.push(StatusBarAction::Reconnect);
                }
            }
            TransportState::Disconnected => {
                if snapshot.available_port_count == 0 {
                    ui.label(
                        RichText::new("○ 无可用串口（插入设备后请刷新）").color(palette.text_muted),
                    );
                } else {
                    ui.label(
                        RichText::new(format!(
                            "○ 未连接（发现 {} 个端口）",
                            snapshot.available_port_count
                        ))
                        .color(palette.text_muted),
                    );
                }
            }
        }

        ui.separator();

        // 2. Real-time RX/TX throughput & total bytes
        ui.label(
            RichText::new(format!(
                "RX: {} ({})",
                format_rate_bps(snapshot.stats.rx_bps),
                format_byte_count(snapshot.stats.rx_bytes)
            ))
            .monospace()
            .color(palette.rx_green),
        );
        ui.label(
            RichText::new(format!(
                "TX: {} ({})",
                format_rate_bps(snapshot.stats.tx_bps),
                format_byte_count(snapshot.stats.tx_bytes)
            ))
            .monospace()
            .color(palette.tx_amber),
        );

        ui.separator();

        // 3. Explicit backpressure drop counters (highlighted when > 0)
        let rx_drop_color = if snapshot.stats.rx_dropped > 0 {
            palette.alert_red
        } else {
            palette.text_muted
        };
        let tx_drop_color = if snapshot.stats.tx_dropped > 0 {
            palette.tx_amber
        } else {
            palette.text_muted
        };
        ui.label(
            RichText::new(format!("RX丢包: {}", snapshot.stats.rx_dropped))
                .monospace()
                .color(rx_drop_color),
        )
        .on_hover_text("UI 接收显示通道背压丢弃帧数（不影响 Reader 侧落盘抓包）");
        ui.label(
            RichText::new(format!("TX丢包: {}", snapshot.stats.tx_dropped))
                .monospace()
                .color(tx_drop_color),
        )
        .on_hover_text("发送队列满载背压丢弃帧数");

        let decode_err_color = if snapshot.stats.decode_errors > 0 {
            palette.tx_amber
        } else {
            palette.text_muted
        };
        let waveform_drop_color = if snapshot.stats.waveform_dropped > 0 {
            palette.alert_red
        } else {
            palette.text_muted
        };
        ui.label(
            RichText::new(format!("解码错: {}", snapshot.stats.decode_errors))
                .monospace()
                .color(decode_err_color),
        )
        .on_hover_text("协议解码器解析失败、超限或异常帧计数");
        ui.label(
            RichText::new(format!("波形丢帧: {}", snapshot.stats.waveform_dropped))
                .monospace()
                .color(waveform_drop_color),
        )
        .on_hover_text("波形 UI 消费通道满载背压丢弃帧数");

        if snapshot.log_dropped > 0 || snapshot.log_errors > 0 {
            ui.label(
                RichText::new(format!(
                    "落盘异常: drop={} err={}",
                    snapshot.log_dropped, snapshot.log_errors
                ))
                .monospace()
                .color(palette.alert_red),
            );
        }

        ui.separator();

        // 4. Direct-to-disk capture controls (.bin / .log)
        ui.label(RichText::new("落盘抓包").color(palette.text_muted));
        let mut selected_fmt = state.log_format;
        ui.add_enabled_ui(!snapshot.is_logging, |ui| {
            egui::ComboBox::from_id_salt("status_log_format")
                .selected_text(selected_fmt.label())
                .width(84.0)
                .show_ui(ui, |ui| {
                    ui.selectable_value(
                        &mut selected_fmt,
                        DiskLogFormat::RawBinary,
                        DiskLogFormat::RawBinary.label(),
                    );
                    ui.selectable_value(
                        &mut selected_fmt,
                        DiskLogFormat::TextLog,
                        DiskLogFormat::TextLog.label(),
                    );
                });
        });
        if selected_fmt != state.log_format {
            state.set_log_format(selected_fmt);
        }

        ui.add_enabled(
            !snapshot.is_logging,
            egui::TextEdit::singleline(&mut state.log_path_input)
                .desired_width(210.0)
                .hint_text("抓包文件保存路径..."),
        );

        if snapshot.is_logging {
            let stop_btn =
                egui::Button::new(RichText::new("停止落盘").strong().color(palette.alert_red))
                    .fill(palette.error_surface_bg())
                    .stroke(Stroke::new(1.0, palette.alert_red))
                    .corner_radius(control_radius);
            if ui
                .add(stop_btn)
                .on_hover_text("立即冲刷缓冲区并关闭抓包文件")
                .clicked()
            {
                actions.push(StatusBarAction::StopLogging);
            }
            ui.label(RichText::new("● 录盘中").color(palette.rx_green));
        } else {
            let path_non_empty = !state.log_path_input.trim().is_empty();
            let is_connected = matches!(snapshot.transport_state, TransportState::Connected);
            let can_start = is_connected && snapshot.has_session && path_non_empty;
            if ui
                .add_enabled(
                    can_start,
                    egui::Button::new("开始落盘")
                        .fill(palette.bg_elevated)
                        .stroke(Stroke::new(1.0, palette.border))
                        .corner_radius(control_radius),
                )
                .on_disabled_hover_text(if !is_connected || !snapshot.has_session {
                    "请先连接串口后再开启高速落盘抓包"
                } else {
                    "请先填写有效的抓包文件路径"
                })
                .clicked()
            {
                actions.push(StatusBarAction::StartLogging {
                    path: PathBuf::from(state.log_path_input.trim()),
                    format: state.log_format,
                });
            }
        }
    });

    actions
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format_byte_count_and_rate_units() {
        assert_eq!(format_byte_count(0), "0 B");
        assert_eq!(format_byte_count(512), "512 B");
        assert_eq!(format_byte_count(2048), "2.0 KB");
        assert_eq!(format_byte_count(5 * 1024 * 1024), "5.00 MB");

        assert_eq!(format_rate_bps(0.0), "0 B/s");
        assert_eq!(format_rate_bps(-5.0), "0 B/s");
        assert_eq!(format_rate_bps(f64::NAN), "0 B/s");
        assert_eq!(format_rate_bps(500.0), "500 B/s");
        assert_eq!(format_rate_bps(92_160.0), "90.0 KB/s");
        assert_eq!(format_rate_bps(2.5 * 1024.0 * 1024.0), "2.50 MB/s");
    }

    #[test]
    fn test_disk_log_format_extension_toggle() {
        let mut state = StatusBarState {
            log_format: DiskLogFormat::RawBinary,
            log_path_input: r"C:\logs\capture.bin".to_string(),
            notice: None,
        };
        state.set_log_format(DiskLogFormat::TextLog);
        assert_eq!(state.log_format, DiskLogFormat::TextLog);
        assert_eq!(state.log_path_input, r"C:\logs\capture.log");

        state.set_log_format(DiskLogFormat::RawBinary);
        assert_eq!(state.log_path_input, r"C:\logs\capture.bin");
    }

    #[test]
    fn test_status_bar_headless_render_with_decode_errors_and_waveform_drops() {
        for mode in [
            crate::theme::ThemeMode::Light,
            crate::theme::ThemeMode::Dark,
        ] {
            let ctx = egui::Context::default();
            theme::install_fonts_and_theme(&ctx, mode);
            let palette = ThemePalette::for_mode(mode);
            let mut state = StatusBarState::default();
            let config = SerialConfig {
                port_name: "COM5".to_string(),
                ..SerialConfig::default()
            };
            let transport_state = TransportState::Connected;
            let snapshot = StatusSnapshot {
                transport_state: &transport_state,
                config: &config,
                available_port_count: 1,
                stats: SessionStatsSnapshot {
                    rx_bytes: 12_345,
                    tx_bytes: 678,
                    rx_bps: 4096.0,
                    tx_bps: 128.0,
                    rx_dropped: 0,
                    tx_dropped: 0,
                    waveform_dropped: 3,
                    decode_errors: 7,
                },
                log_dropped: 0,
                log_errors: 0,
                is_logging: false,
                has_session: true,
            };
            let raw_input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::Vec2::new(1280.0, 200.0),
                )),
                ..Default::default()
            };
            let mut out = ctx.run_ui(raw_input, |ui| {
                egui::Panel::bottom("test_status_panel").show(ui, |ui| {
                    let actions = render_status_bar(ui, &mut state, &snapshot, &palette);
                    assert!(actions.is_empty());
                });
            });
            out.textures_delta.clear();
        }
    }
}
