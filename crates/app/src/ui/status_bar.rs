//! Bottom status bar: 5-state transport status indicator, live RX/TX throughput & drop counters,
//! one-click reconnect on error, and direct-to-disk capture (`.bin` / `.log`) controls.

use std::path::PathBuf;

use baudcraft_core::{
    DataBits, DataSource, ParityMode, ReplayProgress, SerialConfig, StopBitsMode, TransportState,
};
use baudcraft_transports::{LogSinkConfig, SessionStatsSnapshot};
use egui::{CornerRadius, RichText, Stroke, Vec2};

use crate::theme::{self, ThemePalette};
use crate::ui::toolbar::{AppTransportMode, SimulatorToolbarView};

/// Minimum inner status bar width to keep telemetry and disk-capture controls on one clean row.
pub const STATUS_SINGLE_ROW_MIN_WIDTH: f32 = 1200.0;

/// Minimum inner status bar width for single-row layout while active disk logging shows `● 录盘中`.
pub const STATUS_SINGLE_ROW_LOGGING_MIN_WIDTH: f32 = 1240.0;

/// Minimum inner status bar width for single-row layout when an error banner or log alert is active.
pub const STATUS_SINGLE_ROW_ALERT_MIN_WIDTH: f32 = 1480.0;

/// Returns `true` when the status bar has enough horizontal space to keep telemetry and
/// disk-capture controls on a single row without pushing `开始落盘` onto an orphan second line.
#[must_use]
pub fn should_use_single_row_status(available_width: f32, snapshot: &StatusSnapshot<'_>) -> bool {
    if !available_width.is_finite() {
        return false;
    }
    let has_alert = (snapshot.app_mode == AppTransportMode::Serial
        && matches!(snapshot.transport_state, TransportState::Error(_)))
        || snapshot.log_dropped > 0
        || snapshot.log_errors > 0;
    let threshold = if has_alert {
        STATUS_SINGLE_ROW_ALERT_MIN_WIDTH
    } else if snapshot.is_logging {
        STATUS_SINGLE_ROW_LOGGING_MIN_WIDTH
    } else {
        STATUS_SINGLE_ROW_MIN_WIDTH
    };
    available_width >= threshold
}

/// Disk capture file format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DiskLogFormat {
    #[default]
    RawBinary,
    TextLog,
    StructuredRec,
}

impl DiskLogFormat {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::RawBinary => ".bin 原始",
            Self::TextLog => ".log 文本",
            Self::StructuredRec => ".bcrec 录制",
        }
    }

    #[must_use]
    pub const fn extension(self) -> &'static str {
        match self {
            Self::RawBinary => "bin",
            Self::TextLog => "log",
            Self::StructuredRec => "bcrec",
        }
    }

    #[must_use]
    pub fn build_config(self, path: PathBuf) -> LogSinkConfig {
        match self {
            Self::RawBinary => LogSinkConfig::RawBinary(path),
            Self::TextLog => LogSinkConfig::TextLog(path),
            Self::StructuredRec => LogSinkConfig::StructuredRec(path),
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
    pub app_mode: AppTransportMode,
    pub transport_state: &'a TransportState,
    pub config: &'a SerialConfig,
    pub available_port_count: usize,
    pub stats: SessionStatsSnapshot,
    pub log_dropped: u64,
    pub log_errors: u64,
    pub is_logging: bool,
    pub has_session: bool,
    pub sim_view: SimulatorToolbarView,
    pub replay_loading: bool,
    pub replay_progress: Option<ReplayProgress>,
    pub replay_data_source: Option<DataSource>,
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

fn format_replay_speed_tag(speed: f64) -> String {
    if !speed.is_finite() || speed <= 0.0 {
        return "1×".to_string();
    }
    if (speed - speed.round()).abs() < 1e-6 {
        format!("{:.0}×", speed.round())
    } else if ((speed * 10.0) - (speed * 10.0).round()).abs() < 1e-6 {
        format!("{speed:.1}×")
    } else {
        format!("{speed:.2}×")
    }
}

fn nowrap_label(ui: &mut egui::Ui, text: impl Into<egui::WidgetText>) -> egui::Response {
    ui.add(egui::Label::new(text).wrap_mode(egui::TextWrapMode::Extend))
}

#[cfg(test)]
#[derive(Default)]
struct StatusBarLayoutProbe {
    controls: Vec<(&'static str, egui::Rect)>,
    used_single_row: bool,
}

#[cfg(test)]
impl StatusBarLayoutProbe {
    fn record(&mut self, name: &'static str, rect: egui::Rect) {
        self.controls.push((name, rect));
    }

    fn rect_of(&self, target: &str) -> Option<egui::Rect> {
        self.controls
            .iter()
            .find(|(name, _)| *name == target)
            .map(|(_, rect)| *rect)
    }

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

/// Renders the bottom status bar and collects any emitted [`StatusBarAction`]s.
pub fn render_status_bar(
    ui: &mut egui::Ui,
    state: &mut StatusBarState,
    snapshot: &StatusSnapshot<'_>,
    palette: &ThemePalette,
) -> Vec<StatusBarAction> {
    render_status_bar_inner(
        ui,
        state,
        snapshot,
        palette,
        #[cfg(test)]
        None,
    )
}

fn render_telemetry_section(
    ui: &mut egui::Ui,
    snapshot: &StatusSnapshot<'_>,
    control_radius: CornerRadius,
    palette: &ThemePalette,
    actions: &mut Vec<StatusBarAction>,
    #[cfg(test)] probe: &mut Option<&mut StatusBarLayoutProbe>,
) {
    // 1. Transport state badge (covers Simulator, Offline Replay, and 5-state Serial transport;
    // Simulator & Replay modes NEVER render serial `[一键重连]`).
    if snapshot.app_mode == AppTransportMode::Simulator {
        let (text, color, hover) = if snapshot.sim_view.active && snapshot.sim_view.streaming {
            (
                "● 模拟串口运行中 · 连续仿真".to_string(),
                palette.accent,
                "内置虚拟模拟串口正在按周期自动注入协议帧，支持落盘录制与实时故障注入",
            )
        } else if snapshot.sim_view.active {
            (
                "● 模拟串口就绪".to_string(),
                palette.rx_green,
                "内置虚拟模拟串口已就绪，可单帧注入、启动连续仿真或开启落盘录制",
            )
        } else {
            (
                "○ 模拟串口未启动".to_string(),
                palette.text_muted,
                "点击顶部「启动模拟口」或在「模拟串口」面板中开启虚拟串口会话",
            )
        };
        let resp = nowrap_label(ui, RichText::new(text).strong().color(color)).on_hover_text(hover);
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.record("status_badge", resp.rect);
        }
        #[cfg(not(test))]
        drop(resp);
    } else if snapshot.app_mode == AppTransportMode::Replay || snapshot.replay_progress.is_some() {
        let (text, color, hover) = if let Some(progress) = snapshot.replay_progress {
            if progress.playing {
                (
                    format!(
                        "▶ 离线回放 · {} · {}/{} 帧",
                        format_replay_speed_tag(progress.speed),
                        progress.current_index,
                        progress.total_records
                    ),
                    palette.accent,
                    "离线回放正在按原始录制节拍播放",
                )
            } else if progress.total_records > 0 && progress.current_index >= progress.total_records
            {
                (
                    format!(
                        "■ 回放完成 · {}/{} 帧",
                        progress.current_index, progress.total_records
                    ),
                    palette.rx_green,
                    "离线回放已播放到末尾，可点击播放重播或拖动进度条复查",
                )
            } else {
                (
                    format!(
                        "⏸ 回放已暂停 · {}/{} 帧",
                        progress.current_index, progress.total_records
                    ),
                    palette.tx_amber,
                    "离线回放处于暂停状态，点击顶部播放继续或拖动进度条跳转",
                )
            }
        } else if snapshot.replay_loading {
            (
                "◐ 正在加载录制文件...".to_string(),
                palette.tx_amber,
                "正在后台解析离线录制文件，请稍候...",
            )
        } else {
            (
                "○ 离线回放待机".to_string(),
                palette.text_muted,
                "点击顶部「打开录制」加载 .bcrec / .log / .bin 离线录制文件",
            )
        };
        let resp = nowrap_label(ui, RichText::new(text).strong().color(color)).on_hover_text(hover);
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.record("status_badge", resp.rect);
        }
        #[cfg(not(test))]
        drop(resp);

        if snapshot.replay_progress.is_some()
            && let Some(src) = snapshot.replay_data_source
        {
            let (badge_text, badge_color, badge_hover) = match src {
                DataSource::Simulator => (
                    "仿真录制回放",
                    palette.tx_amber,
                    "当前回放的 .bcrec 录制文件来源于内置虚拟模拟串口（非真实硬件采集）",
                ),
                DataSource::Serial => (
                    "实测录制回放",
                    palette.rx_green,
                    "当前回放的 .bcrec 录制文件来源于真实物理串口采集",
                ),
                DataSource::Replay => (
                    "二次回放录制",
                    palette.text_muted,
                    "当前回放的 .bcrec 录制文件是在离线回放期间二次录制的",
                ),
            };
            let src_resp = nowrap_label(
                ui,
                RichText::new(format!("[{badge_text}]"))
                    .strong()
                    .color(badge_color),
            )
            .on_hover_text(badge_hover);
            #[cfg(test)]
            if let Some(p) = probe.as_deref_mut() {
                p.record("replay_source_badge", src_resp.rect);
            }
            #[cfg(not(test))]
            drop(src_resp);
        }
    } else {
        match snapshot.transport_state {
            TransportState::Connected => {
                let resp = nowrap_label(
                    ui,
                    RichText::new(format!(
                        "● 已连接 · {} · {} {}",
                        snapshot.config.port_name,
                        snapshot.config.baud_rate,
                        format_framing_tag(snapshot.config)
                    ))
                    .strong()
                    .color(palette.rx_green),
                );
                #[cfg(test)]
                if let Some(p) = probe.as_deref_mut() {
                    p.record("status_badge", resp.rect);
                }
                #[cfg(not(test))]
                drop(resp);
            }
            TransportState::Connecting => {
                let resp = nowrap_label(
                    ui,
                    RichText::new(format!("◐ 连接中 ({})...", snapshot.config.port_name))
                        .strong()
                        .color(palette.tx_amber),
                );
                #[cfg(test)]
                if let Some(p) = probe.as_deref_mut() {
                    p.record("status_badge", resp.rect);
                }
                #[cfg(not(test))]
                drop(resp);
            }
            TransportState::Error(err) => {
                let err_str = err.to_string();
                let badge_resp = nowrap_label(
                    ui,
                    RichText::new("✖ 连接异常")
                        .strong()
                        .color(palette.alert_red),
                )
                .on_hover_text(&err_str);
                #[cfg(test)]
                if let Some(p) = probe.as_deref_mut() {
                    p.record("status_badge", badge_resp.rect);
                }
                #[cfg(not(test))]
                drop(badge_resp);

                // Bound long driver error strings to 240px so they never blow out the row width;
                // the complete error message remains readable via hover tooltip.
                let err_max_w = 240.0;
                let err_resp = ui
                    .allocate_ui_with_layout(
                        Vec2::new(err_max_w, ui.spacing().interact_size.y),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.set_max_width(err_max_w);
                            ui.add(
                                egui::Label::new(RichText::new(&err_str).color(palette.alert_red))
                                    .wrap_mode(egui::TextWrapMode::Truncate),
                            )
                            .on_hover_text(&err_str)
                        },
                    )
                    .inner;
                #[cfg(test)]
                if let Some(p) = probe.as_deref_mut() {
                    p.record("error_detail", err_resp.rect);
                }
                #[cfg(not(test))]
                drop(err_resp);

                let reconnect_btn =
                    egui::Button::new(RichText::new("一键重连").strong().color(palette.accent_fg))
                        .fill(palette.alert_red)
                        .stroke(Stroke::NONE)
                        .corner_radius(control_radius);
                let reconnect_resp = ui
                    .add(reconnect_btn)
                    .on_hover_text("重新扫描串口并按 VID:PID / 序列号自动匹配重连");
                #[cfg(test)]
                if let Some(p) = probe.as_deref_mut() {
                    p.record("reconnect_btn", reconnect_resp.rect);
                }
                if reconnect_resp.clicked() {
                    actions.push(StatusBarAction::Reconnect);
                }
            }
            TransportState::Disconnected => {
                let resp = if snapshot.available_port_count == 0 {
                    nowrap_label(ui, RichText::new("○ 无可用串口").color(palette.text_muted))
                        .on_hover_text("未检测到可用串口，插入 USB 转串口设备后请点击顶部「刷新」")
                } else {
                    nowrap_label(
                        ui,
                        RichText::new(format!("○ 未连接 ({}端口)", snapshot.available_port_count))
                            .color(palette.text_muted),
                    )
                    .on_hover_text(format!(
                        "已发现 {} 个可用串口，请在顶部选择端口并点击「打开串口」",
                        snapshot.available_port_count
                    ))
                };
                #[cfg(test)]
                if let Some(p) = probe.as_deref_mut() {
                    p.record("status_badge", resp.rect);
                }
                #[cfg(not(test))]
                drop(resp);
            }
        }
    }

    ui.separator();

    // 2. Real-time RX/TX throughput & total bytes
    let rx_resp = nowrap_label(
        ui,
        RichText::new(format!(
            "RX: {} ({})",
            format_rate_bps(snapshot.stats.rx_bps),
            format_byte_count(snapshot.stats.rx_bytes)
        ))
        .monospace()
        .color(palette.rx_green),
    );
    let tx_resp = nowrap_label(
        ui,
        RichText::new(format!(
            "TX: {} ({})",
            format_rate_bps(snapshot.stats.tx_bps),
            format_byte_count(snapshot.stats.tx_bytes)
        ))
        .monospace()
        .color(palette.tx_amber),
    );
    #[cfg(test)]
    if let Some(p) = probe.as_deref_mut() {
        p.record("rx_rate", rx_resp.rect);
        p.record("tx_rate", tx_resp.rect);
    }
    #[cfg(not(test))]
    {
        drop(rx_resp);
        drop(tx_resp);
    }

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
    let rx_drop_resp = nowrap_label(
        ui,
        RichText::new(format!("RX丢包: {}", snapshot.stats.rx_dropped))
            .monospace()
            .color(rx_drop_color),
    )
    .on_hover_text("UI 接收显示通道背压丢弃帧数（不影响 Reader 侧落盘抓包）");
    let tx_drop_resp = nowrap_label(
        ui,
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
    let decode_err_resp = nowrap_label(
        ui,
        RichText::new(format!("解码错: {}", snapshot.stats.decode_errors))
            .monospace()
            .color(decode_err_color),
    )
    .on_hover_text("协议解码器解析失败、超限或异常帧计数");
    let wave_drop_resp = nowrap_label(
        ui,
        RichText::new(format!("波形丢帧: {}", snapshot.stats.waveform_dropped))
            .monospace()
            .color(waveform_drop_color),
    )
    .on_hover_text("波形 UI 消费通道满载背压丢弃帧数");
    #[cfg(test)]
    if let Some(p) = probe.as_deref_mut() {
        p.record("rx_drop", rx_drop_resp.rect);
        p.record("tx_drop", tx_drop_resp.rect);
        p.record("decode_err", decode_err_resp.rect);
        p.record("wave_drop", wave_drop_resp.rect);
    }
    #[cfg(not(test))]
    {
        drop(rx_drop_resp);
        drop(tx_drop_resp);
        drop(decode_err_resp);
        drop(wave_drop_resp);
    }

    if snapshot.log_dropped > 0 || snapshot.log_errors > 0 {
        let log_alert_resp = nowrap_label(
            ui,
            RichText::new(format!(
                "落盘异常: drop={} err={}",
                snapshot.log_dropped, snapshot.log_errors
            ))
            .monospace()
            .color(palette.alert_red),
        );
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.record("log_alert", log_alert_resp.rect);
        }
        #[cfg(not(test))]
        drop(log_alert_resp);
    }
}

#[allow(clippy::too_many_arguments)]
fn render_capture_section(
    ui: &mut egui::Ui,
    state: &mut StatusBarState,
    snapshot: &StatusSnapshot<'_>,
    control_radius: CornerRadius,
    path_max_width: f32,
    palette: &ThemePalette,
    actions: &mut Vec<StatusBarAction>,
    #[cfg(test)] probe: &mut Option<&mut StatusBarLayoutProbe>,
) {
    let label_resp = nowrap_label(ui, RichText::new("落盘抓包").color(palette.text_muted));
    #[cfg(test)]
    if let Some(p) = probe.as_deref_mut() {
        p.record("log_label", label_resp.rect);
    }
    #[cfg(not(test))]
    drop(label_resp);

    let mut selected_fmt = state.log_format;
    // 114px guarantees full visibility for ".bin 原始", ".log 文本", and ".bcrec 录制" without truncation.
    let fmt_width = 114.0;
    let fmt_resp = ui
        .allocate_ui_with_layout(
            Vec2::new(fmt_width, ui.spacing().interact_size.y),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.set_max_width(fmt_width);
                ui.add_enabled_ui(!snapshot.is_logging, |ui| {
                    egui::ComboBox::from_id_salt("status_log_format")
                        .selected_text(selected_fmt.label())
                        .width(fmt_width)
                        .truncate()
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
                            ui.selectable_value(
                                &mut selected_fmt,
                                DiskLogFormat::StructuredRec,
                                DiskLogFormat::StructuredRec.label(),
                            );
                        })
                        .response
                })
                .inner
            },
        )
        .inner;
    #[cfg(test)]
    if let Some(p) = probe.as_deref_mut() {
        p.record("log_format", fmt_resp.rect);
    }
    #[cfg(not(test))]
    drop(fmt_resp);
    if selected_fmt != state.log_format {
        state.set_log_format(selected_fmt);
    }

    // Reserve guaranteed horizontal budget for the "..." browse button + action button
    // (+ recording indicator) so `开始落盘` / `停止落盘` / `● 录盘中` never orphans onto a new line.
    let btn_reserve = if snapshot.is_logging { 164.0 } else { 112.0 };
    let path_min_width = if snapshot.is_logging { 56.0 } else { 80.0 };
    let remaining = ui.available_size_before_wrap().x;
    let path_width = (remaining - btn_reserve).clamp(path_min_width, path_max_width);

    let path_resp = ui.add_enabled(
        !snapshot.is_logging,
        egui::TextEdit::singleline(&mut state.log_path_input)
            .id_salt("status_log_path_input")
            .desired_width(path_width)
            .hint_text("抓包文件保存路径..."),
    );
    #[cfg(test)]
    if let Some(p) = probe.as_deref_mut() {
        p.record("log_path", path_resp.rect);
    }
    #[cfg(not(test))]
    drop(path_resp);

    let prev_btn_pad_x = ui.spacing().button_padding.x;
    ui.spacing_mut().button_padding.x = 6.0;
    let browse_resp = ui
        .add_enabled(
            !snapshot.is_logging,
            egui::Button::new(RichText::new("...").color(palette.text_primary))
                .fill(palette.bg_elevated)
                .stroke(Stroke::new(1.0, palette.border))
                .corner_radius(control_radius),
        )
        .on_hover_text("选择抓包文件保存路径")
        .on_disabled_hover_text("录盘进行中，请先停止落盘再更改保存路径");
    ui.spacing_mut().button_padding.x = prev_btn_pad_x;
    #[cfg(test)]
    if let Some(p) = probe.as_deref_mut() {
        p.record("log_browse_btn", browse_resp.rect);
    }
    if browse_resp.clicked() {
        let current_path = PathBuf::from(state.log_path_input.trim());
        let default_name = current_path
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| !n.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("baudcraft_capture.{}", state.log_format.extension()));
        let mut dialog = rfd::FileDialog::new()
            .set_title("选择抓包保存路径")
            .set_file_name(&default_name)
            .add_filter(state.log_format.label(), &[state.log_format.extension()]);
        if let Some(parent) = current_path.parent()
            && !parent.as_os_str().is_empty()
            && parent.exists()
        {
            dialog = dialog.set_directory(parent);
        }
        if let Some(picked) = dialog.save_file() {
            state.log_path_input = picked.to_string_lossy().into_owned();
        }
    }

    if snapshot.is_logging {
        let stop_btn =
            egui::Button::new(RichText::new("停止落盘").strong().color(palette.alert_red))
                .fill(palette.error_surface_bg())
                .stroke(Stroke::new(1.0, palette.alert_red))
                .corner_radius(control_radius);
        let stop_resp = ui
            .add(stop_btn)
            .on_hover_text("立即冲刷缓冲区并关闭抓包文件");
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.record("log_action_btn", stop_resp.rect);
        }
        if stop_resp.clicked() {
            actions.push(StatusBarAction::StopLogging);
        }
        let rec_resp = nowrap_label(ui, RichText::new("● 录盘中").color(palette.rx_green));
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.record("log_active_badge", rec_resp.rect);
        }
        #[cfg(not(test))]
        drop(rec_resp);
    } else {
        let path_non_empty = !state.log_path_input.trim().is_empty();
        let is_connected = matches!(snapshot.transport_state, TransportState::Connected);
        let can_start = is_connected && snapshot.has_session && path_non_empty;
        let start_resp = ui
            .add_enabled(
                can_start,
                egui::Button::new("开始落盘")
                    .fill(palette.bg_elevated)
                    .stroke(Stroke::new(1.0, palette.border))
                    .corner_radius(control_radius),
            )
            .on_disabled_hover_text(if !is_connected || !snapshot.has_session {
                if snapshot.app_mode == AppTransportMode::Simulator {
                    "请先启动模拟串口后再开启高速落盘抓包"
                } else {
                    "请先连接串口后再开启高速落盘抓包"
                }
            } else {
                "请先填写有效的抓包文件路径"
            });
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.record("log_action_btn", start_resp.rect);
        }
        if start_resp.clicked() {
            actions.push(StatusBarAction::StartLogging {
                path: PathBuf::from(state.log_path_input.trim()),
                format: state.log_format,
            });
        }
    }
}

fn render_status_bar_inner(
    ui: &mut egui::Ui,
    state: &mut StatusBarState,
    snapshot: &StatusSnapshot<'_>,
    palette: &ThemePalette,
    #[cfg(test)] mut probe: Option<&mut StatusBarLayoutProbe>,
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
                    nowrap_label(
                        ui,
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

    let total_width = ui.available_width();
    let single_row = should_use_single_row_status(total_width, snapshot);
    #[cfg(test)]
    if let Some(p) = probe.as_deref_mut() {
        p.used_single_row = single_row;
    }

    if single_row {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
            ui.spacing_mut().button_padding = Vec2::new(10.0, 4.0);

            render_telemetry_section(
                ui,
                snapshot,
                control_radius,
                palette,
                &mut actions,
                #[cfg(test)]
                &mut probe,
            );

            // Runtime guard: if high-throughput numbers, long COM names, or long error strings
            // leave less horizontal room than the full atomic capture group needs, wrap the entire
            // capture group cleanly onto Row 2 via `end_row()` so `开始落盘`/`停止落盘` never orphans.
            let capture_prefix_width = 190.0; // separator + `落盘抓包` + 114px format combo + spacings
            let btn_reserve = if snapshot.is_logging { 164.0 } else { 112.0 };
            let path_min_width = if snapshot.is_logging { 56.0 } else { 80.0 };
            let min_capture_width = capture_prefix_width + path_min_width + btn_reserve;
            let path_max_width = if ui.available_size_before_wrap().x >= min_capture_width {
                ui.separator();
                220.0
            } else {
                ui.end_row();
                320.0
            };

            render_capture_section(
                ui,
                state,
                snapshot,
                control_radius,
                path_max_width,
                palette,
                &mut actions,
                #[cfg(test)]
                &mut probe,
            );
        });
    } else {
        // Semantic two-row status layout for compact windows (< 1200px) or alert states:
        // Row 1: Transport badge + live RX/TX throughput + drop/error counters.
        // Row 2: Atomic disk-capture strip (`落盘抓包` + format + adaptive path + action button).
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
            ui.spacing_mut().button_padding = Vec2::new(10.0, 4.0);

            render_telemetry_section(
                ui,
                snapshot,
                control_radius,
                palette,
                &mut actions,
                #[cfg(test)]
                &mut probe,
            );
        });
        ui.add_space(3.0);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
            ui.spacing_mut().button_padding = Vec2::new(10.0, 4.0);

            render_capture_section(
                ui,
                state,
                snapshot,
                control_radius,
                320.0,
                palette,
                &mut actions,
                #[cfg(test)]
                &mut probe,
            );
        });
    }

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

        state.set_log_format(DiskLogFormat::StructuredRec);
        assert_eq!(state.log_format, DiskLogFormat::StructuredRec);
        assert_eq!(state.log_path_input, r"C:\logs\capture.bcrec");
        assert_eq!(DiskLogFormat::StructuredRec.label(), ".bcrec 录制");
        assert_eq!(
            DiskLogFormat::StructuredRec.build_config(PathBuf::from(r"C:\logs\capture.bcrec")),
            LogSinkConfig::StructuredRec(PathBuf::from(r"C:\logs\capture.bcrec"))
        );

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
                app_mode: AppTransportMode::Serial,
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
                sim_view: SimulatorToolbarView::default(),
                replay_loading: false,
                replay_progress: None,
                replay_data_source: None,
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

    #[test]
    fn test_status_bar_responsive_layout_never_orphans_log_button_across_window_sizes() {
        let scenarios = [
            (
                "narrow_900_disconnected_empty",
                900.0_f32,
                TransportState::Disconnected,
                0usize,
                false,
                2usize,
            ),
            (
                "narrow_900_connected",
                900.0_f32,
                TransportState::Connected,
                1usize,
                false,
                2usize,
            ),
            (
                "narrow_900_connected_logging",
                900.0_f32,
                TransportState::Connected,
                1usize,
                true,
                2usize,
            ),
            (
                "default_1280_disconnected_empty",
                1280.0_f32,
                TransportState::Disconnected,
                0usize,
                false,
                1usize,
            ),
            (
                "default_1280_connected",
                1280.0_f32,
                TransportState::Connected,
                1usize,
                false,
                1usize,
            ),
            (
                "default_1280_connected_logging",
                1280.0_f32,
                TransportState::Connected,
                1usize,
                true,
                1usize,
            ),
            (
                "wide_1600_connected_logging",
                1600.0_f32,
                TransportState::Connected,
                2usize,
                true,
                1usize,
            ),
            (
                "fullscreen_1920_connected",
                1920.0_f32,
                TransportState::Connected,
                2usize,
                false,
                1usize,
            ),
            (
                "default_1280_error_reconnect",
                1280.0_f32,
                TransportState::Error(baudcraft_core::TransportError::PortNotFound),
                0usize,
                false,
                2usize,
            ),
        ];

        for mode in [
            crate::theme::ThemeMode::Light,
            crate::theme::ThemeMode::Dark,
        ] {
            for (label, width, transport_state, port_count, is_logging, expected_rows) in
                scenarios.iter().cloned()
            {
                let ctx = egui::Context::default();
                theme::install_fonts_and_theme(&ctx, mode);
                let palette = ThemePalette::for_mode(mode);
                let mut state = StatusBarState::default();
                let config = SerialConfig {
                    port_name: "COM5".to_string(),
                    ..SerialConfig::default()
                };
                let snapshot = StatusSnapshot {
                    app_mode: AppTransportMode::Serial,
                    transport_state: &transport_state,
                    config: &config,
                    available_port_count: port_count,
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
                    is_logging,
                    has_session: matches!(transport_state, TransportState::Connected),
                    sim_view: SimulatorToolbarView::default(),
                    replay_loading: false,
                    replay_progress: None,
                    replay_data_source: None,
                };
                let screen_rect =
                    egui::Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::new(width, 200.0));
                let raw_input = egui::RawInput {
                    screen_rect: Some(screen_rect),
                    ..Default::default()
                };
                let mut probe = StatusBarLayoutProbe::default();
                let mut out = ctx.run_ui(raw_input, |ui| {
                    egui::Panel::bottom("test_status_responsive")
                        .frame(
                            egui::Frame::side_top_panel(ui.style())
                                .fill(palette.bg_panel)
                                .stroke(Stroke::new(1.0, palette.border))
                                .inner_margin(egui::Margin::symmetric(12, 7)),
                        )
                        .show(ui, |ui| {
                            render_status_bar_inner(
                                ui,
                                &mut state,
                                &snapshot,
                                &palette,
                                Some(&mut probe),
                            )
                        });
                });
                out.textures_delta.clear();

                // Strict bounds against fixed `screen_rect` and zero overlap checks
                for (name, rect) in &probe.controls {
                    assert!(
                        rect.left() >= screen_rect.left() - 0.5
                            && rect.right() <= screen_rect.right() + 0.5,
                        "{mode:?} {label}: control '{name}' out of horizontal screen_rect: rect={rect:?}, screen={screen_rect:?}"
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

                // Capture atomic group invariant: format, path, "..." browse, and action button stay on one row
                let fmt_y = probe.rect_of("log_format").expect("log_format").center().y;
                let path_y = probe.rect_of("log_path").expect("log_path").center().y;
                let browse_y = probe
                    .rect_of("log_browse_btn")
                    .expect("log_browse_btn")
                    .center()
                    .y;
                let btn_y = probe
                    .rect_of("log_action_btn")
                    .expect("log_action_btn")
                    .center()
                    .y;
                assert!(
                    (btn_y - path_y).abs() < 6.0
                        && (browse_y - path_y).abs() < 6.0
                        && (path_y - fmt_y).abs() < 6.0,
                    "{mode:?} {label}: disk capture controls split across rows! fmt_y={fmt_y}, path_y={path_y}, browse_y={browse_y}, btn_y={btn_y}"
                );

                assert_eq!(
                    probe.row_count(),
                    expected_rows,
                    "{mode:?} {label}: expected {expected_rows} status bar row(s), got {} (used_single_row={}, controls={:?})",
                    probe.row_count(),
                    probe.used_single_row,
                    probe.controls
                );
            }
        }
    }

    #[test]
    fn test_status_bar_high_throughput_logging_and_long_error_never_orphan_log_button() {
        let cases = [
            (
                "1280_high_throughput_long_port_logging",
                1280.0_f32,
                "COM128",
                TransportState::Connected,
                SessionStatsSnapshot {
                    rx_bytes: 9_999_999_999,
                    tx_bytes: 888_888_888,
                    rx_bps: 12_345_678.0,
                    tx_bps: 4_567_890.0,
                    rx_dropped: 12_345,
                    tx_dropped: 678,
                    waveform_dropped: 9_876,
                    decode_errors: 54_321,
                },
                true,
            ),
            (
                "1280_very_long_error_message",
                1280.0_f32,
                "COM12",
                TransportState::Error(baudcraft_core::TransportError::Io(
                    "Windows Win32 CreateFileW failed on \\\\.\\COM12: 拒绝访问 (OS Error 5) — 端口可能被其他串口助手或调试器占用".to_string(),
                )),
                SessionStatsSnapshot::default(),
                false,
            ),
            (
                "1600_very_long_error_message",
                1600.0_f32,
                "COM12",
                TransportState::Error(baudcraft_core::TransportError::Io(
                    "Windows Win32 CreateFileW failed on \\\\.\\COM12: 拒绝访问 (OS Error 5) — 端口可能被其他串口助手或调试器占用".to_string(),
                )),
                SessionStatsSnapshot::default(),
                false,
            ),
        ];

        for (label, width, port_name, transport_state, stats, is_logging) in cases {
            let ctx = egui::Context::default();
            theme::install_fonts_and_theme(&ctx, crate::theme::ThemeMode::Light);
            let palette = ThemePalette::for_mode(crate::theme::ThemeMode::Light);
            let mut state = StatusBarState::default();
            let config = SerialConfig {
                port_name: port_name.to_string(),
                baud_rate: 2_000_000,
                ..SerialConfig::default()
            };
            let snapshot = StatusSnapshot {
                app_mode: AppTransportMode::Serial,
                transport_state: &transport_state,
                config: &config,
                available_port_count: 1,
                stats,
                log_dropped: 0,
                log_errors: 0,
                is_logging,
                has_session: matches!(transport_state, TransportState::Connected),
                sim_view: SimulatorToolbarView::default(),
                replay_loading: false,
                replay_progress: None,
                replay_data_source: None,
            };
            let screen_rect =
                egui::Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::new(width, 200.0));
            let mut probe = StatusBarLayoutProbe::default();
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen_rect),
                    ..Default::default()
                },
                |ui| {
                    egui::Panel::bottom("test_status_stress")
                        .frame(
                            egui::Frame::side_top_panel(ui.style())
                                .fill(palette.bg_panel)
                                .stroke(Stroke::new(1.0, palette.border))
                                .inner_margin(egui::Margin::symmetric(12, 7)),
                        )
                        .show(ui, |ui| {
                            render_status_bar_inner(
                                ui,
                                &mut state,
                                &snapshot,
                                &palette,
                                Some(&mut probe),
                            )
                        });
                },
            );
            out.textures_delta.clear();

            for (name, rect) in &probe.controls {
                assert!(
                    rect.left() >= screen_rect.left() - 0.5
                        && rect.right() <= screen_rect.right() + 0.5,
                    "{label}: '{name}' overflowed screen_rect! rect={rect:?}, screen={screen_rect:?}"
                );
            }
            for i in 0..probe.controls.len() {
                for j in (i + 1)..probe.controls.len() {
                    let (na, ra) = probe.controls[i];
                    let (nb, rb) = probe.controls[j];
                    assert!(
                        !ra.intersects(rb),
                        "{label}: '{na}' ({ra:?}) overlaps '{nb}' ({rb:?})"
                    );
                }
            }

            let label_y = probe.rect_of("log_label").expect("log_label").center().y;
            let fmt_y = probe.rect_of("log_format").expect("log_format").center().y;
            let path_y = probe.rect_of("log_path").expect("log_path").center().y;
            let btn_y = probe
                .rect_of("log_action_btn")
                .expect("log_action_btn")
                .center()
                .y;
            assert!(
                (label_y - fmt_y).abs() < 8.0
                    && (fmt_y - path_y).abs() < 8.0
                    && (path_y - btn_y).abs() < 8.0,
                "{label}: capture group split or orphaned action button! label_y={label_y}, fmt_y={fmt_y}, path_y={path_y}, btn_y={btn_y}"
            );
            if let Some(active_rect) = probe.rect_of("log_active_badge") {
                assert!(
                    (active_rect.center().y - btn_y).abs() < 8.0,
                    "{label}: recording badge split from stop button! active={active_rect:?}, btn_y={btn_y}"
                );
            }
        }
    }

    #[test]
    fn test_status_bar_replay_mode_and_bcrec_format_zero_overlap_across_widths() {
        let replay_states = [
            (
                "playing",
                ReplayProgress {
                    current_index: 23,
                    total_records: 38,
                    elapsed_ns: 3_450_000_000,
                    total_duration_ns: 5_700_000_000,
                    playing: true,
                    speed: 1.0,
                    loop_enabled: false,
                },
            ),
            (
                "paused",
                ReplayProgress {
                    current_index: 12,
                    total_records: 38,
                    elapsed_ns: 1_800_000_000,
                    total_duration_ns: 5_700_000_000,
                    playing: false,
                    speed: 2.0,
                    loop_enabled: true,
                },
            ),
        ];

        for width in [860.0_f32, 900.0_f32, 1280.0_f32, 1600.0_f32, 1920.0_f32] {
            for (tag, progress) in replay_states {
                let ctx = egui::Context::default();
                theme::install_fonts_and_theme(&ctx, crate::theme::ThemeMode::Light);
                let palette = ThemePalette::for_mode(crate::theme::ThemeMode::Light);
                let mut state = StatusBarState::default();
                state.set_log_format(DiskLogFormat::StructuredRec);
                let config = SerialConfig::default();
                let transport_state = TransportState::Connected;
                let snapshot = StatusSnapshot {
                    app_mode: AppTransportMode::Replay,
                    transport_state: &transport_state,
                    config: &config,
                    available_port_count: 0,
                    stats: SessionStatsSnapshot {
                        rx_bytes: 760,
                        tx_bytes: 0,
                        rx_bps: 133.0,
                        tx_bps: 0.0,
                        rx_dropped: 0,
                        tx_dropped: 0,
                        waveform_dropped: 0,
                        decode_errors: 1,
                    },
                    log_dropped: 0,
                    log_errors: 0,
                    is_logging: false,
                    has_session: true,
                    sim_view: SimulatorToolbarView::default(),
                    replay_loading: false,
                    replay_progress: Some(progress),
                    replay_data_source: None,
                };
                let screen_rect =
                    egui::Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::new(width, 200.0));
                let mut probe = StatusBarLayoutProbe::default();
                let mut out = ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(screen_rect),
                        ..Default::default()
                    },
                    |ui| {
                        egui::Panel::bottom("test_status_replay")
                            .frame(
                                egui::Frame::side_top_panel(ui.style())
                                    .fill(palette.bg_panel)
                                    .stroke(Stroke::new(1.0, palette.border))
                                    .inner_margin(egui::Margin::symmetric(12, 7)),
                            )
                            .show(ui, |ui| {
                                render_status_bar_inner(
                                    ui,
                                    &mut state,
                                    &snapshot,
                                    &palette,
                                    Some(&mut probe),
                                )
                            });
                    },
                );
                out.textures_delta.clear();

                for (name, rect) in &probe.controls {
                    assert!(
                        rect.left() >= screen_rect.left() - 0.5
                            && rect.right() <= screen_rect.right() + 0.5,
                        "replay {tag} w={width}: '{name}' overflowed screen_rect: {rect:?}"
                    );
                }
                for i in 0..probe.controls.len() {
                    for j in (i + 1)..probe.controls.len() {
                        let (na, ra) = probe.controls[i];
                        let (nb, rb) = probe.controls[j];
                        assert!(
                            !ra.intersects(rb),
                            "replay {tag} w={width}: '{na}' ({ra:?}) overlaps '{nb}' ({rb:?})"
                        );
                    }
                }
                let fmt_y = probe.rect_of("log_format").expect("log_format").center().y;
                let path_y = probe.rect_of("log_path").expect("log_path").center().y;
                let btn_y = probe
                    .rect_of("log_action_btn")
                    .expect("log_action_btn")
                    .center()
                    .y;
                assert!(
                    (btn_y - path_y).abs() < 6.0 && (path_y - fmt_y).abs() < 6.0,
                    "replay {tag} w={width}: disk capture controls split across rows"
                );
            }
        }
    }

    #[test]
    fn test_status_bar_replay_loading_and_error_never_render_serial_reconnect() {
        for (replay_loading, transport_state) in [
            (true, TransportState::Disconnected),
            (
                false,
                TransportState::Error(baudcraft_core::TransportError::Io(
                    "corrupted recording".to_string(),
                )),
            ),
        ] {
            let ctx = egui::Context::default();
            theme::install_fonts_and_theme(&ctx, crate::theme::ThemeMode::Light);
            let palette = ThemePalette::for_mode(crate::theme::ThemeMode::Light);
            let mut state = StatusBarState::default();
            let config = SerialConfig::default();
            let snapshot = StatusSnapshot {
                app_mode: AppTransportMode::Replay,
                transport_state: &transport_state,
                config: &config,
                available_port_count: 1,
                stats: SessionStatsSnapshot::default(),
                log_dropped: 0,
                log_errors: 0,
                is_logging: false,
                has_session: false,
                sim_view: SimulatorToolbarView::default(),
                replay_loading,
                replay_progress: None,
                replay_data_source: None,
            };
            let screen_rect =
                egui::Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::new(1280.0, 120.0));
            let mut probe = StatusBarLayoutProbe::default();
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen_rect),
                    ..Default::default()
                },
                |ui| {
                    egui::Panel::bottom("test_replay_no_reconnect").show(ui, |ui| {
                        let actions = render_status_bar_inner(
                            ui,
                            &mut state,
                            &snapshot,
                            &palette,
                            Some(&mut probe),
                        );
                        assert!(actions.is_empty());
                    });
                },
            );
            out.textures_delta.clear();
            assert!(
                probe.rect_of("reconnect_btn").is_none(),
                "Replay mode status bar must NEVER render serial reconnect button (replay_loading={replay_loading})"
            );
            assert!(
                probe.rect_of("status_badge").is_some(),
                "Replay mode status bar must render replay status badge"
            );
        }
    }

    #[test]
    fn test_status_bar_simulator_mode_light_dark_zero_overlap_and_no_reconnect() {
        let sim_states = [
            (
                "stopped",
                SimulatorToolbarView {
                    active: false,
                    streaming: false,
                    stream_frames: 0,
                    tx_loopback: false,
                },
                TransportState::Disconnected,
                false,
            ),
            (
                "ready",
                SimulatorToolbarView {
                    active: true,
                    streaming: false,
                    stream_frames: 0,
                    tx_loopback: false,
                },
                TransportState::Connected,
                false,
            ),
            (
                "streaming_logging",
                SimulatorToolbarView {
                    active: true,
                    streaming: true,
                    stream_frames: 512,
                    tx_loopback: true,
                },
                TransportState::Connected,
                true,
            ),
        ];

        for mode in [
            crate::theme::ThemeMode::Light,
            crate::theme::ThemeMode::Dark,
        ] {
            for width in [860.0_f32, 900.0_f32, 1280.0_f32, 1600.0_f32, 1920.0_f32] {
                for (tag, sim_view, transport_state, is_logging) in sim_states.clone() {
                    let ctx = egui::Context::default();
                    theme::install_fonts_and_theme(&ctx, mode);
                    let palette = ThemePalette::for_mode(mode);
                    let mut state = StatusBarState::default();
                    state.set_log_format(DiskLogFormat::StructuredRec);
                    let config = SerialConfig::default();
                    let snapshot = StatusSnapshot {
                        app_mode: AppTransportMode::Simulator,
                        transport_state: &transport_state,
                        config: &config,
                        available_port_count: 0,
                        stats: SessionStatsSnapshot {
                            rx_bytes: 2048,
                            tx_bytes: 128,
                            rx_bps: 1500.0,
                            tx_bps: 64.0,
                            rx_dropped: 0,
                            tx_dropped: 0,
                            waveform_dropped: 0,
                            decode_errors: 1,
                        },
                        log_dropped: 0,
                        log_errors: 0,
                        is_logging,
                        has_session: sim_view.active,
                        sim_view,
                        replay_loading: false,
                        replay_progress: None,
                        replay_data_source: None,
                    };
                    let screen_rect =
                        egui::Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::new(width, 200.0));
                    let mut probe = StatusBarLayoutProbe::default();
                    let mut out = ctx.run_ui(
                        egui::RawInput {
                            screen_rect: Some(screen_rect),
                            ..Default::default()
                        },
                        |ui| {
                            egui::Panel::bottom("test_status_simulator")
                                .frame(
                                    egui::Frame::side_top_panel(ui.style())
                                        .fill(palette.bg_panel)
                                        .stroke(Stroke::new(1.0, palette.border))
                                        .inner_margin(egui::Margin::symmetric(12, 7)),
                                )
                                .show(ui, |ui| {
                                    render_status_bar_inner(
                                        ui,
                                        &mut state,
                                        &snapshot,
                                        &palette,
                                        Some(&mut probe),
                                    )
                                });
                        },
                    );
                    out.textures_delta.clear();

                    assert!(
                        probe.rect_of("reconnect_btn").is_none(),
                        "{mode:?} sim {tag} w={width}: Simulator mode must NEVER render serial reconnect button"
                    );
                    assert!(probe.rect_of("status_badge").is_some());

                    for (name, rect) in &probe.controls {
                        assert!(
                            rect.left() >= screen_rect.left() - 0.5
                                && rect.right() <= screen_rect.right() + 0.5,
                            "{mode:?} sim {tag} w={width}: '{name}' overflowed screen_rect: {rect:?}"
                        );
                    }
                    for i in 0..probe.controls.len() {
                        for j in (i + 1)..probe.controls.len() {
                            let (na, ra) = probe.controls[i];
                            let (nb, rb) = probe.controls[j];
                            assert!(
                                !ra.intersects(rb),
                                "{mode:?} sim {tag} w={width}: '{na}' ({ra:?}) overlaps '{nb}' ({rb:?})"
                            );
                        }
                    }
                    let fmt_y = probe.rect_of("log_format").expect("log_format").center().y;
                    let path_y = probe.rect_of("log_path").expect("log_path").center().y;
                    let btn_y = probe
                        .rect_of("log_action_btn")
                        .expect("log_action_btn")
                        .center()
                        .y;
                    assert!(
                        (btn_y - path_y).abs() < 6.0 && (path_y - fmt_y).abs() < 6.0,
                        "{mode:?} sim {tag} w={width}: disk capture controls split across rows"
                    );
                }
            }
        }
    }

    #[test]
    fn test_status_bar_replay_data_source_provenance_badge_light_and_dark_zero_overlap() {
        let progress = ReplayProgress {
            current_index: 15,
            total_records: 40,
            elapsed_ns: 2_250_000_000,
            total_duration_ns: 6_000_000_000,
            playing: true,
            speed: 1.0,
            loop_enabled: false,
        };

        for mode in [
            crate::theme::ThemeMode::Light,
            crate::theme::ThemeMode::Dark,
        ] {
            for width in [900.0_f32, 1280.0_f32, 1600.0_f32, 1920.0_f32] {
                for (tag, source, expected_text) in [
                    (
                        "simulator",
                        Some(DataSource::Simulator),
                        Some("仿真录制回放"),
                    ),
                    ("serial", Some(DataSource::Serial), Some("实测录制回放")),
                    ("untagged", None, None),
                ] {
                    let ctx = egui::Context::default();
                    theme::install_fonts_and_theme(&ctx, mode);
                    let palette = ThemePalette::for_mode(mode);
                    let mut state = StatusBarState::default();
                    state.set_log_format(DiskLogFormat::StructuredRec);
                    let config = SerialConfig::default();
                    let transport_state = TransportState::Connected;
                    let snapshot = StatusSnapshot {
                        app_mode: AppTransportMode::Replay,
                        transport_state: &transport_state,
                        config: &config,
                        available_port_count: 0,
                        stats: SessionStatsSnapshot {
                            rx_bytes: 1024,
                            tx_bytes: 0,
                            rx_bps: 512.0,
                            tx_bps: 0.0,
                            rx_dropped: 0,
                            tx_dropped: 0,
                            waveform_dropped: 0,
                            decode_errors: 0,
                        },
                        log_dropped: 0,
                        log_errors: 0,
                        is_logging: false,
                        has_session: true,
                        sim_view: SimulatorToolbarView::default(),
                        replay_loading: false,
                        replay_progress: Some(progress),
                        replay_data_source: source,
                    };
                    let screen_rect =
                        egui::Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::new(width, 200.0));
                    let mut probe = StatusBarLayoutProbe::default();
                    let mut out = ctx.run_ui(
                        egui::RawInput {
                            screen_rect: Some(screen_rect),
                            ..Default::default()
                        },
                        |ui| {
                            egui::Panel::bottom("test_status_replay_source")
                                .frame(
                                    egui::Frame::side_top_panel(ui.style())
                                        .fill(palette.bg_panel)
                                        .stroke(Stroke::new(1.0, palette.border))
                                        .inner_margin(egui::Margin::symmetric(12, 7)),
                                )
                                .show(ui, |ui| {
                                    render_status_bar_inner(
                                        ui,
                                        &mut state,
                                        &snapshot,
                                        &palette,
                                        Some(&mut probe),
                                    )
                                });
                        },
                    );

                    fn collect_texts(shape: &egui::Shape, out: &mut Vec<String>) {
                        match shape {
                            egui::Shape::Text(t) => out.push(t.galley.text().to_string()),
                            egui::Shape::Vec(children) => {
                                for c in children {
                                    collect_texts(c, out);
                                }
                            }
                            _ => {}
                        }
                    }
                    let mut rendered_texts = Vec::new();
                    for clipped in &out.shapes {
                        collect_texts(&clipped.shape, &mut rendered_texts);
                    }
                    out.textures_delta.clear();

                    if let Some(expected) = expected_text {
                        assert!(
                            probe.rect_of("replay_source_badge").is_some(),
                            "{mode:?} {tag} w={width}: replay_source_badge must be rendered"
                        );
                        assert!(
                            rendered_texts.iter().any(|t| t.contains(expected)),
                            "{mode:?} {tag} w={width}: expected '{expected}' in rendered status bar texts: {rendered_texts:?}"
                        );
                    } else {
                        assert!(
                            probe.rect_of("replay_source_badge").is_none(),
                            "{mode:?} {tag} w={width}: untagged replay must not render replay_source_badge"
                        );
                    }

                    for (name, rect) in &probe.controls {
                        assert!(
                            rect.left() >= screen_rect.left() - 0.5
                                && rect.right() <= screen_rect.right() + 0.5,
                            "{mode:?} {tag} w={width}: '{name}' overflowed screen_rect: {rect:?}"
                        );
                    }
                    for i in 0..probe.controls.len() {
                        for j in (i + 1)..probe.controls.len() {
                            let (na, ra) = probe.controls[i];
                            let (nb, rb) = probe.controls[j];
                            assert!(
                                !ra.intersects(rb),
                                "{mode:?} {tag} w={width}: '{na}' ({ra:?}) overlaps '{nb}' ({rb:?})"
                            );
                        }
                    }
                    let fmt_y = probe.rect_of("log_format").expect("log_format").center().y;
                    let path_y = probe.rect_of("log_path").expect("log_path").center().y;
                    let btn_y = probe
                        .rect_of("log_action_btn")
                        .expect("log_action_btn")
                        .center()
                        .y;
                    assert!(
                        (btn_y - path_y).abs() < 6.0 && (path_y - fmt_y).abs() < 6.0,
                        "{mode:?} {tag} w={width}: disk capture controls split across rows"
                    );
                }
            }
        }
    }
}
