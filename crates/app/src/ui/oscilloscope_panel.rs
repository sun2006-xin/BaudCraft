//! 60 FPS real-time oscilloscope panel backed by `egui_plot`, Min-Max peak-preserving
//! downsampling, normalized multi-channel overlay, dual A/B measurement cursors, and CSV export.

use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};

use baudcraft_core::{CursorMeasurement, MAX_WAVEFORM_CHANNELS, ProtocolKind, WaveformStore};
use egui::{
    Align2, Color32, CornerRadius, CursorIcon, FontId, Pos2, Rect, RichText, Stroke, Vec2, pos2,
};
use egui_plot::{
    Line, LineStyle, MarkerShape, Plot, PlotBounds, PlotMemory, PlotPoint, PlotPoints, Points,
    VLine,
};

use crate::theme::{self, ThemePalette};

/// Screen-space horizontal hit radius (in logical pixels) around cursor A / B vertical lines.
pub const CURSOR_HIT_RADIUS_PX: f32 = 8.0;

/// Fixed Y-axis bounds used when normalized overlay (`[0.0, 1.0]`) is active.
pub const NORMALIZED_Y_BOUNDS: (f64, f64) = (-0.08, 1.08);

const DEFAULT_FALLBACK_X_SPAN: f64 = 5.0;
const DEFAULT_FALLBACK_Y_BOUNDS: (f64, f64) = (-1.0, 1.0);
const MIN_VIEWPORT_SPAN: f64 = 1e-9;

/// Which vertical measurement cursor is hovered or actively dragged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ActiveCursor {
    A,
    B,
}

/// Time-axis window presets for real-time follow mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum TimeWindow {
    Sec1,
    #[default]
    Sec5,
    Sec10,
    Sec30,
    All,
}

impl TimeWindow {
    pub const ALL_OPTIONS: [Self; 5] =
        [Self::Sec1, Self::Sec5, Self::Sec10, Self::Sec30, Self::All];

    /// Window span in seconds, or `None` for the entire buffered history.
    #[must_use]
    pub const fn duration_sec(self) -> Option<f64> {
        match self {
            Self::Sec1 => Some(1.0),
            Self::Sec5 => Some(5.0),
            Self::Sec10 => Some(10.0),
            Self::Sec30 => Some(30.0),
            Self::All => None,
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Sec1 => "1s",
            Self::Sec5 => "5s",
            Self::Sec10 => "10s",
            Self::Sec30 => "30s",
            Self::All => "全部",
        }
    }
}

/// Controller actions emitted by the oscilloscope panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OscilloscopeAction {
    ClearWaveform,
    ExportCsv(PathBuf),
}

/// Persistent UI state and pre-allocated per-channel downsampling scratch buffers for the
/// real-time oscilloscope panel.
#[derive(Debug, Clone)]
pub struct OscilloscopeState {
    pub follow_latest: bool,
    pub time_window: TimeWindow,
    pub y_auto_fit: bool,
    pub normalized_overlay: bool,
    pub cursors_enabled: bool,
    /// Relative viewport ratio `[0.0..=1.0]` used to anchor Cursor A while following live data.
    pub cursor_a_ratio: f64,
    /// Relative viewport ratio `[0.0..=1.0]` used to anchor Cursor B while following live data.
    pub cursor_b_ratio: f64,
    /// Absolute timestamp (seconds) used to anchor Cursor A while paused / inspecting history.
    pub cursor_a_time: f64,
    /// Absolute timestamp (seconds) used to anchor Cursor B while paused / inspecting history.
    pub cursor_b_time: f64,
    pub dragging_cursor: Option<ActiveCursor>,
    pub primary_channel: usize,
    pub x_bounds: (f64, f64),
    pub y_bounds: (f64, f64),
    pub visible_channels: Vec<bool>,
    pub channel_names: Vec<String>,
    /// Reusable per-channel scratch buffers passed to [`WaveformStore::downsample_minmax`].
    downsample_scratch: Vec<Vec<[f64; 2]>>,
    /// Reusable per-channel `PlotPoint` scratch buffers borrowed directly by `egui_plot::Line`.
    plot_points_scratch: Vec<Vec<PlotPoint>>,
}

impl Default for OscilloscopeState {
    fn default() -> Self {
        Self::new()
    }
}

impl OscilloscopeState {
    #[must_use]
    pub fn new() -> Self {
        Self {
            follow_latest: true,
            time_window: TimeWindow::Sec5,
            y_auto_fit: true,
            normalized_overlay: false,
            cursors_enabled: false,
            cursor_a_ratio: 0.25,
            cursor_b_ratio: 0.75,
            cursor_a_time: 1.25,
            cursor_b_time: 3.75,
            dragging_cursor: None,
            primary_channel: 0,
            x_bounds: (0.0, DEFAULT_FALLBACK_X_SPAN),
            y_bounds: DEFAULT_FALLBACK_Y_BOUNDS,
            visible_channels: Vec::new(),
            channel_names: Vec::new(),
            downsample_scratch: Vec::new(),
            plot_points_scratch: Vec::new(),
        }
    }

    /// Ensures visibility flags, channel labels, and reusable scratch buffers exist for at least
    /// `count` channels (capped at [`MAX_WAVEFORM_CHANNELS`]).
    pub fn ensure_channels(&mut self, count: usize) {
        let target = count.min(MAX_WAVEFORM_CHANNELS);
        while self.visible_channels.len() < target {
            let idx = self.visible_channels.len();
            self.visible_channels.push(true);
            self.channel_names.push(format!("CH{}", idx + 1));
            self.downsample_scratch.push(Vec::new());
            self.plot_points_scratch.push(Vec::new());
        }
        if target > 0 && self.primary_channel >= target {
            self.primary_channel = 0;
        }
    }

    /// Resets transient per-capture state after the backing [`WaveformStore`] is cleared while
    /// keeping user preferences (time window, normalization, cursor enablement).
    pub fn on_waveform_cleared(&mut self) {
        self.dragging_cursor = None;
        self.follow_latest = true;
        self.y_auto_fit = true;
        self.x_bounds = (
            0.0,
            self.time_window
                .duration_sec()
                .unwrap_or(DEFAULT_FALLBACK_X_SPAN),
        );
        self.y_bounds = DEFAULT_FALLBACK_Y_BOUNDS;
        for buf in &mut self.downsample_scratch {
            buf.clear();
        }
        for buf in &mut self.plot_points_scratch {
            buf.clear();
        }
    }

    /// Smoothly toggles between live follow mode (`follow = true`) and paused history inspection
    /// (`follow = false`), preserving cursor screen positions across the mode boundary.
    pub fn set_follow_latest(&mut self, follow: bool) {
        if self.follow_latest == follow {
            return;
        }
        let (x_min, x_max) = sanitize_span(self.x_bounds, DEFAULT_FALLBACK_X_SPAN);
        let span = x_max - x_min;
        if follow {
            self.cursor_a_ratio = ((self.cursor_a_time - x_min) / span).clamp(0.0, 1.0);
            self.cursor_b_ratio = ((self.cursor_b_time - x_min) / span).clamp(0.0, 1.0);
        } else {
            self.cursor_a_time = x_min + self.cursor_a_ratio.clamp(0.0, 1.0) * span;
            self.cursor_b_time = x_min + self.cursor_b_ratio.clamp(0.0, 1.0) * span;
        }
        self.follow_latest = follow;
    }

    /// Enables or disables dual measurement cursors, anchoring them cleanly inside the current
    /// viewport when enabled in paused mode.
    pub fn set_cursors_enabled(&mut self, enabled: bool) {
        if self.cursors_enabled == enabled {
            return;
        }
        self.cursors_enabled = enabled;
        if !enabled {
            self.dragging_cursor = None;
            return;
        }
        let (x_min, x_max) = sanitize_span(self.x_bounds, DEFAULT_FALLBACK_X_SPAN);
        let span = x_max - x_min;
        if !self.follow_latest
            && (self.cursor_a_time < x_min
                || self.cursor_a_time > x_max
                || self.cursor_b_time < x_min
                || self.cursor_b_time > x_max)
        {
            self.cursor_a_time = x_min + self.cursor_a_ratio.clamp(0.0, 1.0) * span;
            self.cursor_b_time = x_min + self.cursor_b_ratio.clamp(0.0, 1.0) * span;
        }
    }

    /// Returns the effective `(cursor_a_time, cursor_b_time)` in seconds for the current viewport.
    #[must_use]
    pub fn active_cursor_times(&self, x_min: f64, x_max: f64) -> (f64, f64) {
        if self.follow_latest {
            let (lo, hi) = sanitize_span((x_min, x_max), DEFAULT_FALLBACK_X_SPAN);
            let span = hi - lo;
            (
                lo + self.cursor_a_ratio.clamp(0.0, 1.0) * span,
                lo + self.cursor_b_ratio.clamp(0.0, 1.0) * span,
            )
        } else {
            (self.cursor_a_time, self.cursor_b_time)
        }
    }

    /// Updates cursor A or B from a dragged plot-space X coordinate.
    pub fn update_cursor_position(
        &mut self,
        cursor: ActiveCursor,
        plot_x: f64,
        x_min: f64,
        x_max: f64,
    ) {
        if !plot_x.is_finite() {
            return;
        }
        if self.follow_latest {
            let (lo, hi) = sanitize_span((x_min, x_max), DEFAULT_FALLBACK_X_SPAN);
            let ratio = ((plot_x - lo) / (hi - lo)).clamp(0.0, 1.0);
            match cursor {
                ActiveCursor::A => self.cursor_a_ratio = ratio,
                ActiveCursor::B => self.cursor_b_ratio = ratio,
            }
        } else {
            match cursor {
                ActiveCursor::A => self.cursor_a_time = plot_x,
                ActiveCursor::B => self.cursor_b_time = plot_x,
            }
        }
    }

    /// Computes authoritative plot bounds for the current frame from business state and `store`.
    pub fn compute_viewport_bounds(&mut self, store: &WaveformStore) -> PlotBounds {
        let (x_min, x_max) = if self.follow_latest {
            if let Some((first, last)) = store.time_bounds() {
                let bounds = match self.time_window.duration_sec() {
                    Some(window) => {
                        if last - first >= window {
                            (last - window, last)
                        } else {
                            (first, first + window)
                        }
                    }
                    None => {
                        if last - first > 1e-6 {
                            (first, last)
                        } else {
                            (first, first + 1.0)
                        }
                    }
                };
                self.x_bounds = bounds;
                bounds
            } else {
                sanitize_span(
                    self.x_bounds,
                    self.time_window
                        .duration_sec()
                        .unwrap_or(DEFAULT_FALLBACK_X_SPAN),
                )
            }
        } else {
            sanitize_span(self.x_bounds, DEFAULT_FALLBACK_X_SPAN)
        };

        let (y_min, y_max) = if self.normalized_overlay {
            NORMALIZED_Y_BOUNDS
        } else if self.y_auto_fit {
            if let Some((raw_min, raw_max)) = store.y_bounds(&self.visible_channels, x_min, x_max) {
                let span = raw_max - raw_min;
                let padded = if !span.is_finite() || span.abs() <= 1e-12 {
                    let pad = raw_min.abs().max(1.0) * 0.1;
                    (raw_min - pad, raw_max + pad)
                } else {
                    let pad = span * 0.08;
                    (raw_min - pad, raw_max + pad)
                };
                self.y_bounds = padded;
                padded
            } else {
                sanitize_span(self.y_bounds, 2.0)
            }
        } else {
            sanitize_span(self.y_bounds, 2.0)
        };

        PlotBounds::from_min_max([x_min, y_min], [x_max, y_max])
    }

    /// Reconciles bounds returned by `egui_plot` after mouse pan/zoom interactions.
    ///
    /// When the user actively pans or zooms along X while in `follow_latest` mode, automatically
    /// transitions to paused/history inspection without losing cursor positions.
    pub fn sync_after_user_interaction(&mut self, applied: PlotBounds, actual: PlotBounds) {
        if !actual.is_valid() {
            return;
        }
        let applied_x_span = applied.width().abs().max(1.0);
        let applied_y_span = applied.height().abs().max(1.0);
        let x_eps = applied_x_span * 1e-6;
        let y_eps = applied_y_span * 1e-6;

        let x_changed = (actual.min()[0] - applied.min()[0]).abs() > x_eps
            || (actual.max()[0] - applied.max()[0]).abs() > x_eps;
        let y_changed = (actual.min()[1] - applied.min()[1]).abs() > y_eps
            || (actual.max()[1] - applied.max()[1]).abs() > y_eps;

        if x_changed {
            if self.follow_latest {
                // Anchor cursors against the pre-drag viewport so they remain pinned in time
                self.x_bounds = (applied.min()[0], applied.max()[0]);
                self.set_follow_latest(false);
            }
            self.x_bounds = (actual.min()[0], actual.max()[0]);
        }

        if y_changed && !self.normalized_overlay {
            self.y_auto_fit = false;
            self.y_bounds = (actual.min()[1], actual.max()[1]);
        }
    }

    /// Downsamples channel `ch` into its pre-allocated reusable scratch buffers (ensuring
    /// capacity `>= 2 * pixel_width + 2` for zero steady-state heap reallocation) and optionally
    /// transforms values in-place into `[0.0, 1.0]` when `normalized_overlay` is active.
    pub fn prepare_channel_points(
        &mut self,
        store: &WaveformStore,
        ch: usize,
        x_min: f64,
        x_max: f64,
        pixel_width: usize,
    ) -> &[PlotPoint] {
        if ch >= self.downsample_scratch.len() || ch >= self.plot_points_scratch.len() {
            // Channel was never registered via `ensure_channels` (or exceeds the cap): nothing to draw.
            return &[];
        }
        let required_cap = pixel_width.saturating_mul(2).saturating_add(2);
        let raw_buf = &mut self.downsample_scratch[ch];
        if raw_buf.capacity() < required_cap {
            raw_buf.reserve(required_cap - raw_buf.len());
        }
        store.downsample_minmax(ch, x_min, x_max, pixel_width, raw_buf);

        let plot_buf = &mut self.plot_points_scratch[ch];
        if plot_buf.capacity() < required_cap {
            plot_buf.reserve(required_cap - plot_buf.len());
        }
        plot_buf.clear();

        if self.normalized_overlay {
            let range = store.channel_min_max(ch, x_min, x_max).or_else(|| {
                let mut min_v = f64::INFINITY;
                let mut max_v = f64::NEG_INFINITY;
                let mut found = false;
                for &[_, v] in raw_buf.iter() {
                    if v.is_finite() {
                        min_v = min_v.min(v);
                        max_v = max_v.max(v);
                        found = true;
                    }
                }
                found.then_some((min_v, max_v))
            });
            let (min_v, max_v) = range.unwrap_or((0.0, 0.0));
            for &[t, v] in raw_buf.iter() {
                plot_buf.push(PlotPoint::new(t, normalize_value(v, min_v, max_v)));
            }
        } else {
            for &[t, v] in raw_buf.iter() {
                plot_buf.push(PlotPoint::new(t, v));
            }
        }

        plot_buf.as_slice()
    }
}

/// Maps `value` linearly from `[min, max]` into `[0.0, 1.0]`.
///
/// Constant signals (`min == max`) or non-finite inputs safely map to `0.5` instead of `NaN`.
#[must_use]
pub fn normalize_value(value: f64, min: f64, max: f64) -> f64 {
    if !value.is_finite() || !min.is_finite() || !max.is_finite() {
        return 0.5;
    }
    let span = max - min;
    if !span.is_finite() || span.abs() <= 1e-12 {
        return 0.5;
    }
    (value - min) / span
}

/// Tests whether `pointer_x` falls within `hot_zone_px` of cursor A or cursor B in screen space.
///
/// When both cursors are within `hot_zone_px`, selects the nearest cursor (ties favor `A`).
#[must_use]
pub fn detect_cursor_hit(
    pointer_x: f32,
    cursor_a_screen_x: Option<f32>,
    cursor_b_screen_x: Option<f32>,
    hot_zone_px: f32,
) -> Option<ActiveCursor> {
    if !pointer_x.is_finite() || !hot_zone_px.is_finite() || hot_zone_px < 0.0 {
        return None;
    }

    let dist_a = cursor_a_screen_x
        .filter(|x| x.is_finite())
        .map(|x| (pointer_x - x).abs())
        .filter(|&d| d <= hot_zone_px);
    let dist_b = cursor_b_screen_x
        .filter(|x| x.is_finite())
        .map(|x| (pointer_x - x).abs())
        .filter(|&d| d <= hot_zone_px);

    match (dist_a, dist_b) {
        (Some(da), Some(db)) => {
            if da <= db {
                Some(ActiveCursor::A)
            } else {
                Some(ActiveCursor::B)
            }
        }
        (Some(_), None) => Some(ActiveCursor::A),
        (None, Some(_)) => Some(ActiveCursor::B),
        (None, None) => None,
    }
}

/// Snaps cursor timestamps `cursor_a_x` and `cursor_b_x` directly against the raw high-resolution
/// [`WaveformStore`] samples of `primary_channel` and computes `ΔX`, `ΔY`, and frequency `f`.
#[must_use]
pub fn measure_cursors(
    store: &WaveformStore,
    primary_channel: usize,
    cursor_a_x: f64,
    cursor_b_x: f64,
) -> Option<CursorMeasurement> {
    let a = store.snap_nearest(cursor_a_x, primary_channel)?;
    let b = store.snap_nearest(cursor_b_x, primary_channel)?;
    Some(CursorMeasurement::compute(a, b))
}

/// Exports the full raw waveform store to a UTF-8 CSV file at `path` via buffered I/O,
/// propagating all filesystem creation, write, and flush errors explicitly.
pub fn export_waveform_csv(
    store: &WaveformStore,
    channel_names: &[String],
    path: &Path,
) -> io::Result<usize> {
    let file = File::create(path)?;
    let mut writer = BufWriter::new(file);
    let rows = store.export_csv(&mut writer, channel_names)?;
    writer.flush()?;
    Ok(rows)
}

fn sanitize_span(bounds: (f64, f64), fallback_span: f64) -> (f64, f64) {
    let (lo, hi) = bounds;
    let span = fallback_span.max(MIN_VIEWPORT_SPAN);
    if !lo.is_finite() || !hi.is_finite() {
        return (0.0, span);
    }
    if hi - lo <= MIN_VIEWPORT_SPAN {
        let mid = lo;
        (mid - span * 0.5, mid + span * 0.5)
    } else {
        (lo, hi)
    }
}

fn protocol_display_name(kind: ProtocolKind) -> &'static str {
    match kind {
        ProtocolKind::Raw => "Raw 透传",
        ProtocolKind::FireWater => "FireWater CSV",
        ProtocolKind::JustFloat => "JustFloat 二进制",
    }
}

fn format_value_compact(v: f64) -> String {
    if !v.is_finite() {
        return "—".to_string();
    }
    let abs = v.abs();
    if abs == 0.0 {
        "0.000".to_string()
    } else if !(1e-3..1e6).contains(&abs) {
        format!("{v:.3e}")
    } else if abs >= 1000.0 {
        format!("{v:.2}")
    } else {
        format!("{v:.3}")
    }
}

fn format_delta_value(v: f64) -> String {
    if !v.is_finite() {
        return "—".to_string();
    }
    let abs = v.abs();
    if abs == 0.0 {
        "+0.000".to_string()
    } else if !(1e-3..1e6).contains(&abs) {
        format!("{v:+.3e}")
    } else if abs >= 1000.0 {
        format!("{v:+.2}")
    } else {
        format!("{v:+.3}")
    }
}

fn format_delta_time(dt_sec: f64) -> String {
    if !dt_sec.is_finite() {
        return "—".to_string();
    }
    let abs = dt_sec.abs();
    if abs < 1e-3 {
        format!("{:+.1} µs", dt_sec * 1e6)
    } else if abs < 1.0 {
        format!("{:+.2} ms", dt_sec * 1e3)
    } else {
        format!("{dt_sec:+.4} s")
    }
}

fn format_frequency(freq_hz: Option<f64>) -> String {
    match freq_hz {
        Some(f) if f.is_finite() && f >= 1e6 => format!("{:.3} MHz", f / 1e6),
        Some(f) if f.is_finite() && f >= 1e3 => format!("{:.2} kHz", f / 1e3),
        Some(f) if f.is_finite() => format!("{f:.2} Hz"),
        _ => "—".to_string(),
    }
}

/// Renders the 60 FPS real-time oscilloscope panel and returns any emitted [`OscilloscopeAction`]s.
pub fn render_oscilloscope_panel(
    ui: &mut egui::Ui,
    state: &mut OscilloscopeState,
    store: &WaveformStore,
    active_protocol: ProtocolKind,
    palette: &ThemePalette,
) -> Vec<OscilloscopeAction> {
    let mut actions = Vec::new();
    let control_radius = CornerRadius::same(theme::CORNER_RADIUS);
    let channel_count = store.channel_count();
    state.ensure_channels(channel_count);

    // 1. Compact top oscilloscope control strip
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);

        // Follow latest / Pause toggle
        let follow_btn = if state.follow_latest {
            egui::Button::new(RichText::new("⏸ 暂停").strong().color(palette.accent_fg))
                .fill(palette.accent)
                .stroke(Stroke::NONE)
                .corner_radius(control_radius)
        } else {
            egui::Button::new(RichText::new("▶ 跟随最新").strong().color(palette.rx_green))
                .fill(palette.bg_elevated)
                .stroke(Stroke::new(1.0, palette.rx_green))
                .corner_radius(control_radius)
        };
        if ui
            .add(follow_btn)
            .on_hover_text(if state.follow_latest {
                "暂停实时滚动，自由拖拽缩放回看全部历史波形"
            } else {
                "恢复实时滚动并锁定时间窗右缘（双击画布亦可快速恢复）"
            })
            .clicked()
        {
            state.set_follow_latest(!state.follow_latest);
        }

        // Time window preset selector
        ui.label(RichText::new("窗宽").color(palette.text_muted));
        egui::ComboBox::from_id_salt("oscilloscope_time_window")
            .selected_text(state.time_window.label())
            .width(56.0)
            .show_ui(ui, |ui| {
                for win in TimeWindow::ALL_OPTIONS {
                    if ui
                        .selectable_value(&mut state.time_window, win, win.label())
                        .clicked()
                    {
                        state.set_follow_latest(true);
                    }
                }
            });

        // Y-axis auto-fit / lock toggle
        let y_fit_btn = egui::Button::new(
            RichText::new(if state.y_auto_fit {
                "Y自适应"
            } else {
                "Y锁定"
            })
            .color(if state.normalized_overlay {
                palette.text_muted
            } else if state.y_auto_fit {
                palette.accent
            } else {
                palette.text_primary
            }),
        )
        .fill(if state.y_auto_fit && !state.normalized_overlay {
            palette.info_surface_bg()
        } else {
            palette.bg_elevated
        })
        .stroke(Stroke::new(
            1.0,
            if state.y_auto_fit && !state.normalized_overlay {
                palette.accent
            } else {
                palette.border
            },
        ))
        .corner_radius(control_radius);
        if ui
            .add_enabled(!state.normalized_overlay, y_fit_btn)
            .on_hover_text("切换 Y 轴自动适配可视极值或保持手动缩放锁定")
            .on_disabled_hover_text("已开启归一化叠显，Y 轴固定在 [0, 1] 归一化量程")
            .clicked()
        {
            state.y_auto_fit = !state.y_auto_fit;
        }

        // Normalized Overlay toggle
        let norm_btn = egui::Button::new(RichText::new("归一化叠显").color(
            if state.normalized_overlay {
                palette.accent_fg
            } else {
                palette.text_primary
            },
        ))
        .fill(if state.normalized_overlay {
            palette.accent
        } else {
            palette.bg_elevated
        })
        .stroke(Stroke::new(
            1.0,
            if state.normalized_overlay {
                palette.accent
            } else {
                palette.border
            },
        ))
        .corner_radius(control_radius);
        if ui
            .add(norm_btn)
            .on_hover_text(
                "将各通道独立归一化到 [0, 1] 同屏对比相位与形态（游标 ΔY 仍显示真实物理量）",
            )
            .clicked()
        {
            state.normalized_overlay = !state.normalized_overlay;
        }

        // Dual Cursors A/B toggle
        let cursor_btn =
            egui::Button::new(RichText::new("双游标 A/B").color(if state.cursors_enabled {
                palette.accent_fg
            } else {
                palette.text_primary
            }))
            .fill(if state.cursors_enabled {
                palette.accent
            } else {
                palette.bg_elevated
            })
            .stroke(Stroke::new(
                1.0,
                if state.cursors_enabled {
                    palette.accent
                } else {
                    palette.border
                },
            ))
            .corner_radius(control_radius);
        if ui
            .add(cursor_btn)
            .on_hover_text("开启/关闭可拖拽测量游标 A/B，吸附原始缓冲测算 ΔX、ΔY 与频率")
            .clicked()
        {
            state.set_cursors_enabled(!state.cursors_enabled);
        }

        ui.separator();

        // Clear waveform button
        if ui
            .add_enabled(
                !store.is_empty(),
                egui::Button::new(RichText::new("清屏").color(palette.text_primary))
                    .fill(palette.bg_elevated)
                    .stroke(Stroke::new(1.0, palette.border))
                    .corner_radius(control_radius),
            )
            .on_hover_text("清空示波器历史缓冲波形")
            .clicked()
        {
            actions.push(OscilloscopeAction::ClearWaveform);
        }

        // Export CSV button
        if ui
            .add_enabled(
                !store.is_empty(),
                egui::Button::new(RichText::new("导出 CSV").color(palette.text_primary))
                    .fill(palette.bg_elevated)
                    .stroke(Stroke::new(1.0, palette.border))
                    .corner_radius(control_radius),
            )
            .on_hover_text("将当前原始高精度波形缓冲导出为标准 RFC-4180 CSV 文件")
            .on_disabled_hover_text("暂无可导出的波形数据")
            .clicked()
            && let Some(path) = rfd::FileDialog::new()
                .set_title("导出波形数据 (CSV)")
                .set_file_name("baudcraft_waveform.csv")
                .add_filter("CSV 表格文件", &["csv"])
                .save_file()
        {
            actions.push(OscilloscopeAction::ExportCsv(path));
        }

        // Compact telemetry pill
        ui.label(
            RichText::new(format!(
                "{} · {} 点 / {} 通道",
                protocol_display_name(active_protocol),
                store.len(),
                channel_count
            ))
            .small()
            .monospace()
            .color(palette.text_muted),
        );
    });

    // 2. Channel legend strip (visibility checkbox, color dot, latest readout, primary selector)
    if channel_count > 0 {
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
            for ch in 0..channel_count {
                let color = palette.channel_colors[ch % palette.channel_colors.len()];
                let is_primary = state.primary_channel == ch;
                let latest_text = store
                    .latest_value(ch)
                    .map(format_value_compact)
                    .unwrap_or_else(|| "—".to_string());
                let name = state.channel_names.get(ch).map_or("CH", String::as_str);

                egui::Frame::new()
                    .fill(if is_primary {
                        palette.selection_bg
                    } else {
                        palette.bg_elevated
                    })
                    .stroke(Stroke::new(
                        1.0,
                        if is_primary { color } else { palette.border },
                    ))
                    .corner_radius(CornerRadius::same(theme::CORNER_RADIUS))
                    .inner_margin(egui::Margin::symmetric(6, 2))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            if let Some(vis) = state.visible_channels.get_mut(ch) {
                                ui.checkbox(vis, "");
                            }
                            let (dot_rect, _) =
                                ui.allocate_exact_size(Vec2::splat(8.0), egui::Sense::hover());
                            ui.painter().circle_filled(dot_rect.center(), 4.0, color);

                            let label_text = if state.cursors_enabled && is_primary {
                                format!("★ {name}: {latest_text}")
                            } else {
                                format!("{name}: {latest_text}")
                            };
                            let resp = ui
                                .add(
                                    egui::Label::new(
                                        RichText::new(label_text)
                                            .small()
                                            .monospace()
                                            .strong()
                                            .color(
                                                if state
                                                    .visible_channels
                                                    .get(ch)
                                                    .copied()
                                                    .unwrap_or(false)
                                                {
                                                    palette.text_primary
                                                } else {
                                                    palette.text_muted
                                                },
                                            ),
                                    )
                                    .sense(egui::Sense::click()),
                                )
                                .on_hover_text("点击设为双游标 ΔY 测量主通道");
                            if resp.clicked() {
                                state.primary_channel = ch;
                            }
                        });
                    });
            }
        });
    }

    ui.add_space(6.0);

    // 3. Empty state with protocol guidance
    if store.is_empty() {
        render_empty_state(ui, active_protocol, palette);
        return actions;
    }

    // 4. Compute authoritative viewport bounds & cursor coordinates before Plot::show
    let plot_id = ui.make_persistent_id("baudcraft_oscilloscope_plot");
    let prev_mem = PlotMemory::load(ui.ctx(), plot_id);
    let prev_transform = prev_mem.as_ref().map(|m| m.transform());
    let pixel_width = prev_transform
        .as_ref()
        .map_or_else(|| ui.available_width(), |tf| tf.frame().width())
        .round()
        .clamp(64.0, 4096.0) as usize;

    let target_bounds = state.compute_viewport_bounds(store);
    let view_x_min = target_bounds.min()[0];
    let view_x_max = target_bounds.max()[0];
    let (cursor_a_x, cursor_b_x) = state.active_cursor_times(view_x_min, view_x_max);

    let (pointer_pos, primary_pressed, primary_down) = ui.ctx().input(|i| {
        (
            i.pointer.interact_pos().or_else(|| i.pointer.hover_pos()),
            i.pointer.primary_pressed(),
            i.pointer.primary_down(),
        )
    });

    let hovered_cursor = if state.cursors_enabled {
        if let (Some(prev_tf), Some(ptr)) = (prev_transform.as_ref(), pointer_pos) {
            if prev_tf.frame().contains(ptr) {
                let sx_a = prev_tf
                    .position_from_point(&PlotPoint::new(cursor_a_x, 0.0))
                    .x;
                let sx_b = prev_tf
                    .position_from_point(&PlotPoint::new(cursor_b_x, 0.0))
                    .x;
                detect_cursor_hit(ptr.x, Some(sx_a), Some(sx_b), CURSOR_HIT_RADIUS_PX)
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };

    if state.cursors_enabled {
        if state.dragging_cursor.is_none() && primary_pressed && hovered_cursor.is_some() {
            state.dragging_cursor = hovered_cursor;
        }
        if !primary_down {
            state.dragging_cursor = None;
        }
    } else {
        state.dragging_cursor = None;
    }

    let cursor_owns_drag = state.dragging_cursor.is_some() || hovered_cursor.is_some();
    let allow_canvas_drag = !cursor_owns_drag;

    // Raw-buffer cursor measurement (always displays physical units even when normalized)
    let measurement = if state.cursors_enabled {
        measure_cursors(store, state.primary_channel, cursor_a_x, cursor_b_x)
    } else {
        None
    };

    // 5. Dual cursor measurement readout strip
    if state.cursors_enabled {
        render_cursor_readout_strip(ui, state, measurement, palette);
        ui.add_space(4.0);
    }

    // 6. Zero-allocation Min-Max downsampling into pre-allocated scratch buffers
    for ch in 0..channel_count {
        if state.visible_channels.get(ch).copied().unwrap_or(false) {
            // Fills the channel's reusable scratch buffer; the slice is borrowed again inside
            // `plot.show` below, so the returned view is intentionally not retained here.
            state.prepare_channel_points(store, ch, view_x_min, view_x_max, pixel_width);
        }
    }

    // Compute marker display Y coordinates (normalized when overlay is active)
    let primary_norm_range = if state.normalized_overlay {
        store.channel_min_max(state.primary_channel, view_x_min, view_x_max)
    } else {
        None
    };

    // 7. Render egui_plot::Plot with full bounds takeover and cursor drag interception
    let allow_y_nav = !state.normalized_overlay;
    let plot = Plot::new("baudcraft_oscilloscope_plot")
        .id(plot_id)
        .auto_bounds([false, false])
        .show_x(false)
        .show_y(false)
        .show_crosshair(false)
        .allow_drag([allow_canvas_drag, allow_canvas_drag && allow_y_nav])
        .allow_zoom([true, allow_y_nav])
        .allow_scroll([true, allow_y_nav])
        .allow_boxed_zoom(allow_canvas_drag)
        .allow_double_click_reset(false)
        .grid_color(palette.border)
        .x_axis_label("时间 (s)")
        .y_axis_label(if state.normalized_overlay {
            "归一化 (0..1)"
        } else {
            "数值"
        });

    let plot_resp = plot.show(ui, |plot_ui| {
        plot_ui.set_plot_bounds(target_bounds);

        for ch in 0..channel_count {
            if !state.visible_channels.get(ch).copied().unwrap_or(false) {
                continue;
            }
            let Some(points) = state.plot_points_scratch.get(ch).map(Vec::as_slice) else {
                continue;
            };
            if points.is_empty() {
                continue;
            }
            let color = palette.channel_colors[ch % palette.channel_colors.len()];
            let name = state.channel_names.get(ch).map_or("CH", String::as_str);
            plot_ui.line(
                Line::new(name, PlotPoints::Borrowed(points))
                    .color(color)
                    .width(if state.cursors_enabled && ch == state.primary_channel {
                        2.0
                    } else {
                        1.5
                    })
                    .allow_hover(false),
            );
        }

        if state.cursors_enabled {
            let a_active = state.dragging_cursor == Some(ActiveCursor::A)
                || hovered_cursor == Some(ActiveCursor::A);
            let b_active = state.dragging_cursor == Some(ActiveCursor::B)
                || hovered_cursor == Some(ActiveCursor::B);

            plot_ui.vline(
                VLine::new("cursor_a", cursor_a_x)
                    .color(palette.accent)
                    .width(if a_active { 2.2 } else { 1.4 })
                    .style(LineStyle::dashed_dense())
                    .allow_hover(false),
            );
            plot_ui.vline(
                VLine::new("cursor_b", cursor_b_x)
                    .color(palette.tx_amber)
                    .width(if b_active { 2.2 } else { 1.4 })
                    .style(LineStyle::dashed_dense())
                    .allow_hover(false),
            );

            if let Some(m) = measurement {
                let display_y = |raw_y: f64| -> f64 {
                    if let Some((min_v, max_v)) = primary_norm_range {
                        normalize_value(raw_y, min_v, max_v)
                    } else {
                        raw_y
                    }
                };
                plot_ui.points(
                    Points::new(
                        "cursor_a_snap",
                        vec![[m.cursor_a.time_sec, display_y(m.cursor_a.value)]],
                    )
                    .color(palette.accent)
                    .radius(4.5)
                    .shape(MarkerShape::Circle)
                    .allow_hover(false),
                );
                plot_ui.points(
                    Points::new(
                        "cursor_b_snap",
                        vec![[m.cursor_b.time_sec, display_y(m.cursor_b.value)]],
                    )
                    .color(palette.tx_amber)
                    .radius(4.5)
                    .shape(MarkerShape::Diamond)
                    .allow_hover(false),
                );
            }
        }
    });

    // 8. Reconcile cursor dragging or user pan/zoom interaction
    let plot_frame = *plot_resp.transform.frame();
    if let Some(active_cursor) = state.dragging_cursor {
        ui.ctx().set_cursor_icon(CursorIcon::ResizeHorizontal);
        if primary_down
            && let Some(pos) = pointer_pos
            && plot_frame.width() > 0.0
        {
            let clamped_x = pos.x.clamp(plot_frame.left(), plot_frame.right());
            let plot_x = plot_resp
                .transform
                .value_from_position(pos2(clamped_x, pos.y))
                .x;
            let bounds = plot_resp.transform.bounds();
            state.update_cursor_position(active_cursor, plot_x, bounds.min()[0], bounds.max()[0]);
        } else if !primary_down {
            state.dragging_cursor = None;
        }
    } else {
        if hovered_cursor.is_some() {
            ui.ctx().set_cursor_icon(CursorIcon::ResizeHorizontal);
        }
        if plot_resp.response.double_clicked() {
            state.set_follow_latest(true);
            state.y_auto_fit = true;
        } else {
            state.sync_after_user_interaction(target_bounds, *plot_resp.transform.bounds());
        }
    }

    // 9. Paint crisp A/B cursor tags along the top border of the plot canvas
    if state.cursors_enabled && plot_frame.width() > 16.0 && plot_frame.height() > 24.0 {
        let final_bounds = plot_resp.transform.bounds();
        let (final_a_x, final_b_x) =
            state.active_cursor_times(final_bounds.min()[0], final_bounds.max()[0]);
        let painter = ui.painter().with_clip_rect(plot_frame);
        paint_cursor_tag(
            &painter,
            plot_frame,
            plot_resp
                .transform
                .position_from_point(&PlotPoint::new(final_a_x, 0.0))
                .x,
            "A",
            palette.accent,
            palette.accent_fg,
        );
        paint_cursor_tag(
            &painter,
            plot_frame,
            plot_resp
                .transform
                .position_from_point(&PlotPoint::new(final_b_x, 0.0))
                .x,
            "B",
            palette.tx_amber,
            palette.bg_panel,
        );
    }

    actions
}

fn paint_cursor_tag(
    painter: &egui::Painter,
    plot_frame: Rect,
    screen_x: f32,
    label: &str,
    fill: Color32,
    text_color: Color32,
) {
    if !screen_x.is_finite()
        || screen_x < plot_frame.left() - 12.0
        || screen_x > plot_frame.right() + 12.0
    {
        return;
    }
    let tag_size = Vec2::new(18.0, 16.0);
    let clamped_cx = screen_x.clamp(
        plot_frame.left() + tag_size.x * 0.5 + 2.0,
        plot_frame.right() - tag_size.x * 0.5 - 2.0,
    );
    let tag_rect = Rect::from_center_size(
        Pos2::new(clamped_cx, plot_frame.top() + tag_size.y * 0.5 + 3.0),
        tag_size,
    );
    painter.rect_filled(tag_rect, CornerRadius::same(4), fill);
    painter.text(
        tag_rect.center(),
        Align2::CENTER_CENTER,
        label,
        FontId::monospace(11.0),
        text_color,
    );
}

fn render_cursor_readout_strip(
    ui: &mut egui::Ui,
    state: &OscilloscopeState,
    measurement: Option<CursorMeasurement>,
    palette: &ThemePalette,
) {
    let primary_color =
        palette.channel_colors[state.primary_channel % palette.channel_colors.len()];
    let primary_name = state
        .channel_names
        .get(state.primary_channel)
        .map_or("CH1", String::as_str);

    egui::Frame::new()
        .fill(palette.bg_elevated)
        .stroke(Stroke::new(1.0, palette.border))
        .corner_radius(CornerRadius::same(theme::CORNER_RADIUS))
        .inner_margin(egui::Margin::symmetric(10, 5))
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(10.0, 2.0);
                ui.label(
                    RichText::new(format!("● {primary_name}"))
                        .small()
                        .strong()
                        .monospace()
                        .color(primary_color),
                );
                if let Some(m) = measurement {
                    ui.label(
                        RichText::new(format!(
                            "A: t={:.4}s  y={}",
                            m.cursor_a.time_sec,
                            format_value_compact(m.cursor_a.value)
                        ))
                        .small()
                        .monospace()
                        .color(palette.accent),
                    );
                    ui.label(
                        RichText::new(format!(
                            "B: t={:.4}s  y={}",
                            m.cursor_b.time_sec,
                            format_value_compact(m.cursor_b.value)
                        ))
                        .small()
                        .monospace()
                        .color(palette.tx_amber),
                    );
                    ui.label(
                        RichText::new(format!("ΔX: {}", format_delta_time(m.delta_t_sec)))
                            .small()
                            .monospace()
                            .strong()
                            .color(palette.text_primary),
                    );
                    let dy_suffix = if state.normalized_overlay {
                        " (物理量)"
                    } else {
                        ""
                    };
                    ui.label(
                        RichText::new(format!("ΔY: {}{dy_suffix}", format_delta_value(m.delta_y)))
                            .small()
                            .monospace()
                            .strong()
                            .color(palette.text_primary),
                    );
                    ui.label(
                        RichText::new(format!("f: {}", format_frequency(m.frequency_hz)))
                            .small()
                            .monospace()
                            .color(palette.rx_green),
                    );
                } else {
                    ui.label(
                        RichText::new("主通道暂无可吸附的有效采样点")
                            .small()
                            .color(palette.text_muted),
                    );
                }
            });
        });
}

fn render_empty_state(ui: &mut egui::Ui, active_protocol: ProtocolKind, palette: &ThemePalette) {
    let available = ui.available_size();
    egui::Frame::new()
        .fill(palette.input_bg())
        .stroke(Stroke::new(1.0, palette.border))
        .corner_radius(CornerRadius::same(theme::PANEL_CORNER_RADIUS))
        .inner_margin(egui::Margin::same(24))
        .show(ui, |ui| {
            ui.set_min_size(Vec2::new(
                (available.x - 48.0).max(120.0),
                (available.y - 48.0).max(120.0),
            ));
            ui.centered_and_justified(|ui| {
                ui.vertical_centered(|ui| {
                    ui.add_space(12.0);
                    let (title, subtitle, hint) = match active_protocol {
                        ProtocolKind::Raw => (
                            "示波器待机 — 当前为 Raw 透传模式",
                            "请在顶部工具栏将「协议」切换为 FireWater CSV 或 JustFloat 二进制，实时解析串口流并绘制波形。",
                            "示例 FireWater 帧:  ch1,ch2,ch3\\n    |    JustFloat 帧:  N × f32(LE) + 00 00 80 7F",
                        ),
                        ProtocolKind::FireWater => (
                            "等待 FireWater CSV 波形数据...",
                            "打开串口并接收逗号分隔数值行（如 1.25,3.30,-0.45\\n）后，示波器将以 60 FPS 自动绘制。",
                            "支持 100,000 点环形缓冲、Min-Max 尖峰保真降采样、归一化叠显与双游标测量。",
                        ),
                        ProtocolKind::JustFloat => (
                            "等待 JustFloat 二进制波形数据...",
                            "打开串口并接收小端 f32 数组 + 帧尾 00 00 80 7F 后，示波器将以 60 FPS 自动绘制。",
                            "支持 100,000 点环形缓冲、Min-Max 尖峰保真降采样、归一化叠显与双游标测量。",
                        ),
                    };
                    ui.label(
                        RichText::new(title)
                            .strong()
                            .size(15.0)
                            .color(palette.text_primary),
                    );
                    ui.add_space(6.0);
                    ui.label(RichText::new(subtitle).color(palette.text_muted));
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new(hint)
                            .small()
                            .monospace()
                            .color(palette.accent),
                    );
                });
            });
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::ThemeMode;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn test_oscilloscope_normalized_transform_and_cursor_hit_test() {
        let mut state = OscilloscopeState::new();
        state.ensure_channels(2);
        assert_eq!(state.visible_channels, vec![true, true]);
        assert_eq!(state.channel_names, vec!["CH1", "CH2"]);
        // Normalized overlay maps [min, max] -> [0.0, 1.0] safely including constant signal
        assert!((normalize_value(50.0, 0.0, 100.0) - 0.5).abs() < 1e-9);
        assert!((normalize_value(3.3, 3.3, 3.3) - 0.5).abs() < 1e-9);
        assert!((normalize_value(f64::NAN, 0.0, 1.0) - 0.5).abs() < 1e-9);
        // Cursor hit-test activates within 8px hot zone and misses outside
        assert_eq!(
            detect_cursor_hit(104.0, Some(100.0), Some(200.0), 8.0),
            Some(ActiveCursor::A)
        );
        assert_eq!(
            detect_cursor_hit(150.0, Some(100.0), Some(200.0), 8.0),
            None
        );
        // Boundary and tie-breaking cases
        assert_eq!(
            detect_cursor_hit(192.0, Some(100.0), Some(200.0), 8.0),
            Some(ActiveCursor::B)
        );
        assert_eq!(
            detect_cursor_hit(105.0, Some(100.0), Some(110.0), 8.0),
            Some(ActiveCursor::A)
        );
        assert_eq!(
            detect_cursor_hit(f32::NAN, Some(100.0), Some(200.0), 8.0),
            None
        );
    }

    #[test]
    fn test_cursor_anchoring_roundtrip_between_follow_and_paused_modes() {
        let mut state = OscilloscopeState::new();
        state.x_bounds = (10.0, 20.0);
        state.cursor_a_ratio = 0.2;
        state.cursor_b_ratio = 0.8;

        // Follow mode resolves cursors from viewport ratios
        let (a_follow, b_follow) = state.active_cursor_times(10.0, 20.0);
        assert!((a_follow - 12.0).abs() < 1e-9);
        assert!((b_follow - 18.0).abs() < 1e-9);

        // Switching to paused anchors cursors at exact absolute timestamps
        state.set_follow_latest(false);
        assert!(!state.follow_latest);
        assert!((state.cursor_a_time - 12.0).abs() < 1e-9);
        assert!((state.cursor_b_time - 18.0).abs() < 1e-9);

        // Panning viewport in paused mode keeps cursors pinned at absolute timestamps
        state.x_bounds = (11.0, 21.0);
        let (a_paused, b_paused) = state.active_cursor_times(11.0, 21.0);
        assert!((a_paused - 12.0).abs() < 1e-9);
        assert!((b_paused - 18.0).abs() < 1e-9);

        // Re-enabling follow converts absolute timestamps back into viewport ratios smoothly
        state.set_follow_latest(true);
        assert!(state.follow_latest);
        assert!((state.cursor_a_ratio - 0.1).abs() < 1e-9);
        assert!((state.cursor_b_ratio - 0.7).abs() < 1e-9);
    }

    #[test]
    fn test_viewport_follow_manual_pan_and_normalized_bounds_handoff() {
        let mut store = WaveformStore::new(10_000);
        for i in 0..1000u64 {
            // 0.000s .. 9.990s (step 10ms)
            store.push_sample(i * 10_000_000, &[(i as f64) * 0.1, -5.0]);
        }

        let mut state = OscilloscopeState::new();
        state.ensure_channels(2);
        state.time_window = TimeWindow::Sec5;

        // Follow mode locks right edge to latest timestamp (9.99s) with 5s span
        let applied = state.compute_viewport_bounds(&store);
        assert!((applied.max()[0] - 9.99).abs() < 1e-6);
        assert!((applied.min()[0] - 4.99).abs() < 1e-6);
        assert!(applied.min()[1] < -5.0);
        assert!(applied.max()[1] > 99.9);

        // Simulated user horizontal pan exits follow_latest and preserves manual bounds
        let panned = PlotBounds::from_min_max([2.0, applied.min()[1]], [7.0, applied.max()[1]]);
        state.sync_after_user_interaction(applied, panned);
        assert!(!state.follow_latest);
        assert!((state.x_bounds.0 - 2.0).abs() < 1e-9);
        assert!((state.x_bounds.1 - 7.0).abs() < 1e-9);

        // Subsequent compute_viewport_bounds honors paused manual X range
        let next = state.compute_viewport_bounds(&store);
        assert!((next.min()[0] - 2.0).abs() < 1e-9);
        assert!((next.max()[0] - 7.0).abs() < 1e-9);

        // Normalized overlay fixes Y bounds to NORMALIZED_Y_BOUNDS without corrupting physical y_bounds
        let physical_y = state.y_bounds;
        state.normalized_overlay = true;
        let norm_bounds = state.compute_viewport_bounds(&store);
        assert!((norm_bounds.min()[1] - NORMALIZED_Y_BOUNDS.0).abs() < 1e-9);
        assert!((norm_bounds.max()[1] - NORMALIZED_Y_BOUNDS.1).abs() < 1e-9);
        assert_eq!(state.y_bounds, physical_y);

        // Cursor measurement on raw store always yields physical delta even under normalized overlay
        let m = measure_cursors(&store, 0, 1.0, 2.0).expect("must snap raw samples");
        assert!((m.delta_t_sec - 1.0).abs() < 1e-6);
        assert!((m.delta_y - 10.0).abs() < 1e-6);
        assert!((m.frequency_hz.unwrap() - 1.0).abs() < 1e-6);
    }

    #[test]
    fn test_prepare_channel_points_reuses_buffers_without_steady_state_reallocation() {
        let mut store = WaveformStore::new(20_000);
        for i in 0..5_000u64 {
            let t_ns = i * 1_000_000;
            let v = ((i as f64) * 0.05).sin() * 100.0;
            store.push_sample(t_ns, &[v]);
        }

        let mut state = OscilloscopeState::new();
        state.ensure_channels(1);

        // Warm-up call allocates once with capacity >= 2 * pixel_width + 2
        let pixel_width = 400;
        state.prepare_channel_points(&store, 0, 0.0, 5.0, pixel_width);
        let raw_ptr = state.downsample_scratch[0].as_ptr();
        let raw_cap = state.downsample_scratch[0].capacity();
        let plot_ptr = state.plot_points_scratch[0].as_ptr();
        let plot_cap = state.plot_points_scratch[0].capacity();
        assert!(raw_cap >= 2 * pixel_width + 2);
        assert!(plot_cap >= 2 * pixel_width + 2);

        // Steady-state calls (both normal and normalized) perform zero heap reallocations
        for step in 0..5 {
            state.normalized_overlay = step % 2 == 1;
            let pts = state.prepare_channel_points(&store, 0, 0.5, 4.5, pixel_width);
            assert!(!pts.is_empty());
            assert!(pts.len() <= 2 * pixel_width + 2);
            assert_eq!(state.downsample_scratch[0].as_ptr(), raw_ptr);
            assert_eq!(state.downsample_scratch[0].capacity(), raw_cap);
            assert_eq!(state.plot_points_scratch[0].as_ptr(), plot_ptr);
            assert_eq!(state.plot_points_scratch[0].capacity(), plot_cap);
        }

        // Unregistered channel indices degrade to an empty slice instead of panicking
        assert!(
            state
                .prepare_channel_points(&store, 7, 0.0, 5.0, pixel_width)
                .is_empty()
        );
    }

    #[test]
    fn test_export_waveform_csv_writes_file_and_reports_invalid_path_error() {
        let mut store = WaveformStore::new(64);
        store.push_sample(1_000_000_000, &[1.25, -2.5]);
        store.push_sample(2_000_000_000, &[3.5, 4.0]);

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let temp_csv = std::env::temp_dir().join(format!(
            "baudcraft_scope_export_{}_{}.csv",
            std::process::id(),
            nanos
        ));

        let names = vec!["CH1".to_string(), "CH2".to_string()];
        let rows = export_waveform_csv(&store, &names, &temp_csv).expect("CSV export must succeed");
        assert_eq!(rows, 2);
        let content = std::fs::read_to_string(&temp_csv).expect("read exported CSV");
        assert_eq!(content, "time_s,CH1,CH2\n1,1.25,-2.5\n2,3.5,4\n");
        if let Err(err) = std::fs::remove_file(&temp_csv) {
            eprintln!("cleanup of {} failed: {err}", temp_csv.display());
        }

        // Exporting into a directory path must return Err (never silently swallowed)
        assert!(export_waveform_csv(&store, &names, &std::env::temp_dir()).is_err());
    }

    #[test]
    fn test_oscilloscope_headless_render_empty_populated_normalized_cursors_both_themes() {
        let mut store = WaveformStore::new(2_000);
        for mode in [ThemeMode::Light, ThemeMode::Dark] {
            let ctx = egui::Context::default();
            theme::install_fonts_and_theme(&ctx, mode);
            let palette = ThemePalette::for_mode(mode);
            let mut state = OscilloscopeState::new();

            let raw_input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 560.0))),
                ..Default::default()
            };

            // 1. Empty Raw state renders cleanly without panic
            let mut out = ctx.run_ui(raw_input.clone(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let actions = render_oscilloscope_panel(
                        ui,
                        &mut state,
                        &store,
                        ProtocolKind::Raw,
                        &palette,
                    );
                    assert!(actions.is_empty());
                });
            });
            out.textures_delta.clear();

            // 2. Populated multi-channel data with normalized overlay + dual cursors renders cleanly
            store.clear();
            for i in 0..400u64 {
                let t = i as f64 * 0.01;
                store.push_sample(i * 10_000_000, &[t.sin() * 10.0, t.cos() * 0.5 + 3.3]);
            }
            state.normalized_overlay = true;
            state.set_cursors_enabled(true);

            let mut out = ctx.run_ui(raw_input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let actions = render_oscilloscope_panel(
                        ui,
                        &mut state,
                        &store,
                        ProtocolKind::FireWater,
                        &palette,
                    );
                    assert!(actions.is_empty());
                });
            });
            out.textures_delta.clear();
            assert_eq!(state.visible_channels.len(), 2);
        }
    }
}
