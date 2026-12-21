//! 60 FPS real-time waveform plotter panel backed by `egui_plot`, Min-Max peak-preserving
//! downsampling, normalized multi-channel overlay, dual A/B measurement cursors, time-source &
//! frame-gap annotations, click-to-frame traceback, and CSV export.

use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};

use baudcraft_core::{
    CursorMeasurement, FrameGap, MAX_WAVEFORM_CHANNELS, ProtocolKind, SnappedPoint, SnappedSample,
    TimeSource, WaveformStore,
};
use egui::{
    Align2, Color32, CornerRadius, CursorIcon, FontId, Pos2, Rect, RichText, Stroke, Vec2, pos2,
};
use egui_plot::{
    Line, LineStyle, MarkerShape, Plot, PlotBounds, PlotMemory, PlotPoint, PlotPoints,
    PlotTransform, Points, VLine,
};

use crate::theme::{self, ThemePalette};

/// Screen-space horizontal hit radius (in logical pixels) around cursor A / B vertical lines.
pub const CURSOR_HIT_RADIUS_PX: f32 = 8.0;

/// Screen-space 2D hit radius (in logical pixels) used when picking the closest plotted sample
/// on a single canvas click.
pub const CLICK_PICK_RADIUS_PX: f32 = 36.0;

/// Maximum number of per-gap corner badges painted along the top edge of the plot canvas to
/// prevent visual clutter when many frame drops occur within a single viewport.
pub const MAX_VISIBLE_GAP_TAGS: usize = 8;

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

/// Controller actions emitted by the waveform plotter panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OscilloscopeAction {
    ClearWaveform,
    ExportCsv(PathBuf),
    SelectFrame(u64),
    OpenSimulator,
    StartSimulatorStream,
    InjectOneSimFrame,
}

/// Bidirectional frame-selection highlight context passed from the application controller into
/// the waveform plotter (enabling synced targeting from both curve clicks and the frame inspector).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HighlightedFrame {
    pub frame_id: u64,
    pub seq: Option<u64>,
    pub time_s: f64,
}

/// Persistent UI state and pre-allocated per-channel downsampling scratch buffers for the
/// real-time waveform plotter panel.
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
    /// Last plotted sample clicked by the user (`(channel_index, sample)`), retained so the
    /// target dot stays pinned on the exact clicked trace even across multi-channel views.
    pub selected_sample: Option<(usize, SnappedSample)>,
    /// Per-channel normalization ranges cached during the current frame for zero-allocation 2D
    /// click picking and target dot alignment.
    channel_norm_ranges: Vec<Option<(f64, f64)>>,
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
            selected_sample: None,
            channel_norm_ranges: Vec::new(),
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
            self.channel_norm_ranges.push(None);
            self.downsample_scratch.push(Vec::new());
            self.plot_points_scratch.push(Vec::new());
        }
        if target > 0 && self.primary_channel >= target {
            self.primary_channel = 0;
        }
    }

    /// Updates human-readable channel labels (e.g. from a decoded protocol template) while
    /// preserving default `"CHn"` fallback names for any empty entries.
    pub fn set_channel_names(&mut self, names: &[String]) {
        let target = names.len().min(MAX_WAVEFORM_CHANNELS);
        self.ensure_channels(target);
        for (idx, name) in names.iter().take(target).enumerate() {
            if !name.is_empty() && self.channel_names[idx] != *name {
                self.channel_names[idx].clone_from(name);
            }
        }
    }

    /// Resets transient per-capture state after the backing [`WaveformStore`] is cleared while
    /// keeping user preferences (time window, normalization, cursor enablement).
    pub fn on_waveform_cleared(&mut self) {
        self.dragging_cursor = None;
        self.primary_channel = 0;
        self.selected_sample = None;
        self.follow_latest = true;
        self.y_auto_fit = true;
        self.x_bounds = (
            0.0,
            self.time_window
                .duration_sec()
                .unwrap_or(DEFAULT_FALLBACK_X_SPAN),
        );
        self.y_bounds = DEFAULT_FALLBACK_Y_BOUNDS;
        for (idx, name) in self.channel_names.iter_mut().enumerate() {
            let default_name = format!("CH{}", idx + 1);
            if *name != default_name {
                *name = default_name;
            }
        }
        self.channel_norm_ranges.fill(None);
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
    /// transitions to paused/history inspection without losing cursor positions. Returns `true`
    /// when any viewport bound or tracking flag changed.
    pub fn sync_after_user_interaction(&mut self, applied: PlotBounds, actual: PlotBounds) -> bool {
        if !actual.is_valid() {
            return false;
        }
        let x_eps = applied.width().abs().max(MIN_VIEWPORT_SPAN) * 1e-6;
        let y_eps = applied.height().abs().max(MIN_VIEWPORT_SPAN) * 1e-6;

        let x_changed = (actual.min()[0] - applied.min()[0]).abs() > x_eps
            || (actual.max()[0] - applied.max()[0]).abs() > x_eps;
        let y_changed = (actual.min()[1] - applied.min()[1]).abs() > y_eps
            || (actual.max()[1] - applied.max()[1]).abs() > y_eps;

        let mut changed = false;
        if x_changed {
            if self.follow_latest {
                // Anchor cursors against the pre-drag viewport so they remain pinned in time
                self.x_bounds = (applied.min()[0], applied.max()[0]);
                self.set_follow_latest(false);
            }
            self.x_bounds = (actual.min()[0], actual.max()[0]);
            changed = true;
        }

        if y_changed && !self.normalized_overlay {
            self.y_auto_fit = false;
            self.y_bounds = (actual.min()[1], actual.max()[1]);
            changed = true;
        }

        changed
    }

    /// Downsamples channel `ch` into its pre-allocated reusable scratch buffers (ensuring
    /// capacity `>= 2 * pixel_width + 2` for zero steady-state heap reallocation) and optionally
    /// transforms values in-place into `[0.0, 1.0]` when `normalized_overlay` is active.
    ///
    /// Returns the prepared plot-point slice together with the exact `(min, max)` normalization
    /// range used (when `normalized_overlay` is enabled and at least one finite point exists in
    /// the downsampled/anchor buffer), so cursor snap markers stay aligned with rendered polylines
    /// without re-scanning the raw store.
    pub fn prepare_channel_points(
        &mut self,
        store: &WaveformStore,
        ch: usize,
        x_min: f64,
        x_max: f64,
        pixel_width: usize,
    ) -> (&[PlotPoint], Option<(f64, f64)>) {
        if ch >= self.downsample_scratch.len() || ch >= self.plot_points_scratch.len() {
            // Channel was never registered via `ensure_channels` (or exceeds the cap): nothing to draw.
            return (&[], None);
        }
        let required_cap = if store.gaps().is_empty() {
            pixel_width.saturating_mul(2).saturating_add(2)
        } else {
            pixel_width.saturating_mul(6).saturating_add(2)
        };
        let raw_buf = &mut self.downsample_scratch[ch];
        if raw_buf.capacity() < required_cap {
            raw_buf.reserve(required_cap - raw_buf.len());
        }
        store.downsample_minmax(ch, x_min, x_max, pixel_width, raw_buf);

        let plot_buf = &mut self.plot_points_scratch[ch];
        let needed_plot_cap = raw_buf.len().max(required_cap);
        if plot_buf.capacity() < needed_plot_cap {
            plot_buf.reserve(needed_plot_cap - plot_buf.len());
        }
        plot_buf.clear();

        let norm_range = if self.normalized_overlay {
            let range = normalized_range_from_points(raw_buf, x_min, x_max);
            let (min_v, max_v) = range.unwrap_or((0.0, 0.0));
            for &[t, v] in raw_buf.iter() {
                // Strictly preserve non-finite protocol frame-loss break sentinels so normalized
                // overlay never fabricates a false straight bridge across missing frames.
                let y = if !v.is_finite() {
                    f64::NAN
                } else {
                    normalize_value(v, min_v, max_v)
                };
                plot_buf.push(PlotPoint::new(t, y));
            }
            range
        } else {
            for &[t, v] in raw_buf.iter() {
                plot_buf.push(PlotPoint::new(t, v));
            }
            None
        };

        (plot_buf.as_slice(), norm_range)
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

/// Computes the normalization `(min, max)` range directly from a peak-preserving downsampled
/// buffer (which may include up to two boundary anchor points outside `[x_min, x_max]`).
///
/// Prefers the exact min/max of finite samples inside `[x_min, x_max]` and falls back to the full
/// `raw_buf` (including boundary anchors) when zoomed strictly between two adjacent samples.
fn normalized_range_from_points(
    raw_buf: &[[f64; 2]],
    x_min: f64,
    x_max: f64,
) -> Option<(f64, f64)> {
    let mut in_min = f64::INFINITY;
    let mut in_max = f64::NEG_INFINITY;
    let mut in_found = false;

    let mut all_min = f64::INFINITY;
    let mut all_max = f64::NEG_INFINITY;
    let mut all_found = false;

    for &[t, v] in raw_buf {
        if !v.is_finite() {
            continue;
        }
        all_min = all_min.min(v);
        all_max = all_max.max(v);
        all_found = true;

        if t >= x_min && t <= x_max {
            in_min = in_min.min(v);
            in_max = in_max.max(v);
            in_found = true;
        }
    }

    if in_found {
        Some((in_min, in_max))
    } else if all_found {
        Some((all_min, all_max))
    } else {
        None
    }
}

#[derive(Debug, Clone, Copy)]
struct CursorPointerContext {
    pointer_pos: Option<Pos2>,
    primary_pressed: bool,
    primary_down: bool,
    secondary_down: bool,
    middle_down: bool,
    pointer_on_plot_layer: bool,
}

/// Evaluates whether the pointer is eligible to hover or grab cursor A/B against the previous
/// frame's rendered cursor screen coordinates.
///
/// Uses `prev_transform.bounds()` (the exact bounds drawn on screen last frame) so live follow
/// shifts between frames never displace the 8px hit zone, and refuses to hijack ongoing canvas
/// drags, secondary/middle-button gestures, or clicks occluded by popups/overlays on other layers.
fn resolve_hovered_cursor(
    state: &OscilloscopeState,
    prev_transform: Option<&PlotTransform>,
    input: CursorPointerContext,
) -> Option<ActiveCursor> {
    if !state.cursors_enabled
        || state.dragging_cursor.is_some()
        || !(!input.primary_down || input.primary_pressed)
        || input.secondary_down
        || input.middle_down
        || !input.pointer_on_plot_layer
    {
        return None;
    }

    let (prev_tf, ptr) = (prev_transform?, input.pointer_pos?);
    if !prev_tf.frame().contains(ptr) {
        return None;
    }

    let pb = prev_tf.bounds();
    let (prev_a_x, prev_b_x) = state.active_cursor_times(pb.min()[0], pb.max()[0]);
    let sx_a = prev_tf.position_from_point_x(prev_a_x);
    let sx_b = prev_tf.position_from_point_x(prev_b_x);
    detect_cursor_hit(ptr.x, Some(sx_a), Some(sx_b), CURSOR_HIT_RADIUS_PX)
}

#[inline]
fn cursor_snap_display_y(raw_y: f64, norm_range: Option<(f64, f64)>) -> f64 {
    if let Some((min_v, max_v)) = norm_range {
        normalize_value(raw_y, min_v, max_v)
    } else {
        raw_y
    }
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

/// Picks the best `(channel_index, SnappedSample)` near a canvas click in 2D screen space.
///
/// For every visible channel, snaps to the nearest finite raw sample at `click_plot_x` via
/// [`WaveformStore::snap_nearest_with_meta`], projects `(sample.time_s, display_y)` into screen
/// pixels using `transform` (honoring `norm_ranges` when normalized overlay is active), and selects
/// the candidate with the smallest 2D Euclidean distance to `click_screen_pos` strictly within
/// `max_radius_px` (`CLICK_PICK_RADIUS_PX`).
///
/// Returns `None` when clicking blank canvas space farther than `max_radius_px` from every
/// visible trace so blank-area clicks and double-click resets never falsely emit `SelectFrame`.
#[must_use]
pub fn pick_clicked_sample_2d(
    store: &WaveformStore,
    visible_channels: &[bool],
    norm_ranges: &[Option<(f64, f64)>],
    transform: &PlotTransform,
    click_screen_pos: Pos2,
    max_radius_px: f32,
) -> Option<(usize, SnappedSample)> {
    if !click_screen_pos.x.is_finite()
        || !click_screen_pos.y.is_finite()
        || !max_radius_px.is_finite()
        || max_radius_px < 0.0
    {
        return None;
    }
    if !transform.frame().contains(click_screen_pos) {
        return None;
    }

    let click_plot_x = transform.value_from_position(click_screen_pos).x;
    if !click_plot_x.is_finite() {
        return None;
    }

    let mut best_in_radius: Option<(f32, usize, SnappedSample)> = None;

    for ch in 0..store.channel_count() {
        if !visible_channels.get(ch).copied().unwrap_or(false) {
            continue;
        }
        let Some(sample) = store.snap_nearest_with_meta(ch, click_plot_x) else {
            continue;
        };
        let norm_range = norm_ranges.get(ch).copied().flatten();
        let display_y = cursor_snap_display_y(sample.value, norm_range);
        let screen_pt = transform.position_from_point(&PlotPoint::new(sample.time_s, display_y));
        let dist = screen_pt.distance(click_screen_pos);
        if !dist.is_finite() {
            continue;
        }

        if dist <= max_radius_px && best_in_radius.is_none_or(|(best_d, _, _)| dist < best_d) {
            best_in_radius = Some((dist, ch, sample));
        }
    }

    best_in_radius.map(|(_, ch, sample)| (ch, sample))
}

/// Snaps cursor timestamps `cursor_a_x` and `cursor_b_x` directly against the raw high-resolution
/// [`WaveformStore`] samples of `primary_channel` and returns `(measurement, seq_a, seq_b)`.
#[must_use]
pub fn measure_cursors_with_meta(
    store: &WaveformStore,
    primary_channel: usize,
    cursor_a_x: f64,
    cursor_b_x: f64,
) -> Option<(CursorMeasurement, Option<u64>, Option<u64>)> {
    let a = store.snap_nearest_with_meta(primary_channel, cursor_a_x)?;
    let b = store.snap_nearest_with_meta(primary_channel, cursor_b_x)?;
    let measurement = CursorMeasurement::compute(
        SnappedPoint {
            time_sec: a.time_s,
            value: a.value,
        },
        SnappedPoint {
            time_sec: b.time_s,
            value: b.value,
        },
    );
    Some((measurement, a.seq, b.seq))
}

/// Snaps cursor timestamps `cursor_a_x` and `cursor_b_x` directly against the raw high-resolution
/// [`WaveformStore`] samples of `primary_channel` and computes `ΔX`, `ΔY`, and frequency `f`.
#[cfg(test)]
#[must_use]
pub fn measure_cursors(
    store: &WaveformStore,
    primary_channel: usize,
    cursor_a_x: f64,
    cursor_b_x: f64,
) -> Option<CursorMeasurement> {
    measure_cursors_with_meta(store, primary_channel, cursor_a_x, cursor_b_x).map(|(m, _, _)| m)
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
        ProtocolKind::CustomTemplate => "自定义协议模板",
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

#[cfg(test)]
#[derive(Default)]
struct OscilloscopeLayoutProbe {
    controls: Vec<(&'static str, Rect)>,
    telemetry_rect: Option<Rect>,
    empty_hint_rects: Vec<Rect>,
}

#[cfg(test)]
impl OscilloscopeLayoutProbe {
    fn record(&mut self, name: &'static str, rect: Rect) {
        self.controls.push((name, rect));
    }
}

/// Renders the 60 FPS real-time waveform plotter panel and returns any emitted
/// [`OscilloscopeAction`]s.
///
/// `highlighted_frame` accepts an optional [`HighlightedFrame`] from the application controller
/// (e.g. synced with the protocol frame inspector) to render a target vertical guide, channel dot
/// marker, and top badge.
///
/// When `in_simulator_mode` is `true`, the empty-state CTA offers direct simulator stream/frame
/// triggers instead of the redundant "打开模拟串口" prompt.
#[allow(clippy::too_many_arguments)]
pub fn render_oscilloscope_panel(
    ui: &mut egui::Ui,
    state: &mut OscilloscopeState,
    store: &WaveformStore,
    active_protocol: ProtocolKind,
    highlighted_frame: Option<HighlightedFrame>,
    in_simulator_mode: bool,
    sim_streaming: bool,
    palette: &ThemePalette,
) -> Vec<OscilloscopeAction> {
    render_oscilloscope_panel_inner(
        ui,
        state,
        store,
        active_protocol,
        highlighted_frame,
        in_simulator_mode,
        sim_streaming,
        palette,
        #[cfg(test)]
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn render_oscilloscope_panel_inner(
    ui: &mut egui::Ui,
    state: &mut OscilloscopeState,
    store: &WaveformStore,
    active_protocol: ProtocolKind,
    highlighted_frame: Option<HighlightedFrame>,
    in_simulator_mode: bool,
    sim_streaming: bool,
    palette: &ThemePalette,
    #[cfg(test)] mut probe: Option<&mut OscilloscopeLayoutProbe>,
) -> Vec<OscilloscopeAction> {
    let mut actions = Vec::new();
    let control_radius = CornerRadius::same(theme::CORNER_RADIUS);
    let channel_count = store.channel_count();
    state.ensure_channels(channel_count);

    // 1. Compact top oscilloscope control strip
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
        ui.spacing_mut().button_padding = Vec2::new(8.0, 4.0);

        // Follow latest / Pause toggle
        let follow_btn = if state.follow_latest {
            egui::Button::new(RichText::new("⏸ 暂停").strong().color(palette.accent_fg))
                .fill(palette.accent)
                .stroke(Stroke::NONE)
                .corner_radius(control_radius)
        } else {
            egui::Button::new(RichText::new("▶ 跟随").strong().color(palette.rx_green))
                .fill(palette.bg_elevated)
                .stroke(Stroke::new(1.0, palette.rx_green))
                .corner_radius(control_radius)
        };
        let follow_resp = ui.add(follow_btn).on_hover_text(if state.follow_latest {
            "暂停实时滚动，自由拖拽缩放回看全部历史波形"
        } else {
            "恢复实时滚动并锁定时间窗右缘（双击画布亦可快速恢复）"
        });
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.record("follow", follow_resp.rect);
        }
        if follow_resp.clicked() {
            state.set_follow_latest(!state.follow_latest);
        }

        // Time window preset selector (guarded by `end_row()` so label + dropdown stay paired
        // without nesting `ui.horizontal` inside `horizontal_wrapped`).
        if ui.available_size_before_wrap().x < 92.0 {
            ui.end_row();
        }
        let win_label_resp = ui.add(
            egui::Label::new(RichText::new("窗宽").color(palette.text_muted))
                .wrap_mode(egui::TextWrapMode::Extend),
        );
        let win_combo_resp = egui::ComboBox::from_id_salt("oscilloscope_time_window")
            .selected_text(state.time_window.label())
            .width(52.0)
            .show_ui(ui, |ui| {
                for win in TimeWindow::ALL_OPTIONS {
                    if ui
                        .selectable_value(&mut state.time_window, win, win.label())
                        .clicked()
                    {
                        state.set_follow_latest(true);
                    }
                }
            })
            .response;
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.record("time_window_label", win_label_resp.rect);
            p.record("time_window", win_combo_resp.rect);
        }
        #[cfg(not(test))]
        {
            drop(win_label_resp);
            drop(win_combo_resp);
        }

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
        let y_fit_resp = ui
            .add_enabled(!state.normalized_overlay, y_fit_btn)
            .on_hover_text("切换 Y 轴自动适配可视极值或保持手动缩放锁定")
            .on_disabled_hover_text("已开启归一化叠显，Y 轴固定在 [0, 1] 归一化量程");
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.record("y_auto_fit", y_fit_resp.rect);
        }
        if y_fit_resp.clicked() {
            state.y_auto_fit = !state.y_auto_fit;
        }

        // Normalized Overlay toggle
        let norm_btn =
            egui::Button::new(RichText::new("归一化").color(if state.normalized_overlay {
                palette.accent_fg
            } else {
                palette.text_primary
            }))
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
        let norm_resp = ui.add(norm_btn).on_hover_text(
            "将各通道独立归一化到 [0, 1] 同屏对比相位与形态（游标 ΔY 仍显示真实物理量）",
        );
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.record("normalize", norm_resp.rect);
        }
        if norm_resp.clicked() {
            state.normalized_overlay = !state.normalized_overlay;
        }

        // Dual Cursors A/B toggle
        let cursor_btn =
            egui::Button::new(RichText::new("双游标").color(if state.cursors_enabled {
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
        let cursor_resp = ui
            .add(cursor_btn)
            .on_hover_text("开启/关闭可拖拽测量游标 A/B，吸附原始缓冲测算 ΔX、ΔY 与频率");
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.record("cursors", cursor_resp.rect);
        }
        if cursor_resp.clicked() {
            state.set_cursors_enabled(!state.cursors_enabled);
        }

        // Clear waveform & Export CSV action buttons
        let clear_resp = ui
            .add_enabled(
                !store.is_empty(),
                egui::Button::new(RichText::new("清屏").color(palette.text_primary))
                    .fill(palette.bg_elevated)
                    .stroke(Stroke::new(1.0, palette.border))
                    .corner_radius(control_radius),
            )
            .on_hover_text("清空波形显示器历史缓冲");
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.record("clear", clear_resp.rect);
        }
        if clear_resp.clicked() {
            actions.push(OscilloscopeAction::ClearWaveform);
        }

        let export_resp = ui
            .add_enabled(
                !store.is_empty(),
                egui::Button::new(RichText::new("导出 CSV").color(palette.text_primary))
                    .fill(palette.bg_elevated)
                    .stroke(Stroke::new(1.0, palette.border))
                    .corner_radius(control_radius),
            )
            .on_hover_text("将当前原始高精度波形缓冲导出为标准 RFC-4180 CSV 文件")
            .on_disabled_hover_text("暂无可导出的波形数据");
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.record("export_csv", export_resp.rect);
        }
        if export_resp.clicked()
            && let Some(path) = rfd::FileDialog::new()
                .set_title("导出波形数据 (CSV)")
                .set_file_name("baudcraft_waveform.csv")
                .add_filter("CSV 表格文件", &["csv"])
                .save_file()
        {
            actions.push(OscilloscopeAction::ExportCsv(path));
        }

        // Compact telemetry pill: strictly non-wrapping so it moves intact to the next row
        // on narrow splits instead of splitting mid-sentence.
        let telemetry_resp = ui.add(
            egui::Label::new(
                RichText::new(format!(
                    "{} · {} 点 / {} 通道",
                    protocol_display_name(active_protocol),
                    store.len(),
                    channel_count
                ))
                .small()
                .monospace()
                .color(palette.text_muted),
            )
            .wrap_mode(egui::TextWrapMode::Extend),
        );
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.record("telemetry", telemetry_resp.rect);
            p.telemetry_rect = Some(telemetry_resp.rect);
        }
        #[cfg(not(test))]
        drop(telemetry_resp);

        // Time-source badge (DeviceSample vs HostRx): pre-measured via `render_badge_pill` so
        // `horizontal_wrapped` wraps it cleanly to the next row without right-edge overflow.
        let time_source = store.time_source();
        let (ts_text, ts_fg, ts_bg, ts_border, ts_hover) = match time_source {
            TimeSource::DeviceSample => (
                "⏱ 设备采样时间",
                palette.accent,
                palette.info_surface_bg(),
                palette.accent,
                "横轴按协议帧内设备硬件采样时间戳绘制（精确反映设备采样节拍）",
            ),
            TimeSource::HostRx => (
                "🖥 电脑接收时间",
                palette.text_muted,
                palette.bg_elevated,
                palette.border,
                "横轴按电脑串口收到字节的相对时间绘制；切换带设备时间戳的协议模板可自动切换为设备采样时间",
            ),
        };
        let ts_badge_resp =
            render_badge_pill(ui, ts_text, ts_fg, ts_bg, ts_border, control_radius, ts_hover);
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.record("time_source", ts_badge_resp.rect);
        }
        #[cfg(not(test))]
        drop(ts_badge_resp);

        // Prominent amber frame-loss badge whenever sequence gaps have been detected
        let missing_frames = store.total_missing_frames();
        if missing_frames > 0 {
            let gap_tooltip = format_gap_summary_tooltip(store);
            let gap_text = format!("⚠ 丢 {missing_frames} 帧");
            let gap_badge_resp = render_badge_pill(
                ui,
                &gap_text,
                palette.tx_amber,
                palette.warning_surface_bg(),
                palette.tx_amber,
                control_radius,
                gap_tooltip,
            );
            #[cfg(test)]
            if let Some(p) = probe.as_deref_mut() {
                p.record("gap_badge", gap_badge_resp.rect);
            }
            #[cfg(not(test))]
            drop(gap_badge_resp);
        }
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
        render_empty_state(
            ui,
            active_protocol,
            in_simulator_mode,
            sim_streaming,
            palette,
            &mut actions,
            #[cfg(test)]
            &mut probe,
        );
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

    let (pointer_pos, primary_pressed, primary_down, secondary_down, middle_down) =
        ui.ctx().input(|i| {
            (
                i.pointer.interact_pos().or_else(|| i.pointer.hover_pos()),
                i.pointer.primary_pressed(),
                i.pointer.primary_down(),
                i.pointer.secondary_down(),
                i.pointer.middle_down(),
            )
        });
    let pointer_on_plot_layer =
        pointer_pos.is_some_and(|ptr| ui.ctx().layer_id_at(ptr) == Some(ui.layer_id()));
    let pointer_ctx = CursorPointerContext {
        pointer_pos,
        primary_pressed,
        primary_down,
        secondary_down,
        middle_down,
        pointer_on_plot_layer,
    };

    let was_dragging_cursor = state.dragging_cursor.is_some();
    if !state.cursors_enabled || !pointer_ctx.primary_down {
        state.dragging_cursor = None;
    }

    let hovered_cursor = resolve_hovered_cursor(state, prev_transform.as_ref(), pointer_ctx);

    if state.cursors_enabled
        && state.dragging_cursor.is_none()
        && pointer_ctx.primary_pressed
        && pointer_ctx.primary_down
        && hovered_cursor.is_some()
    {
        state.dragging_cursor = hovered_cursor;
    }

    // Update dragged cursor position BEFORE computing readout, VLines, snap markers, and A/B tags
    // so every visual element stays aligned within the exact same frame.
    let mut pre_plot_drag_updated = false;
    if let Some(active_cursor) = state.dragging_cursor {
        ui.ctx().set_cursor_icon(CursorIcon::ResizeHorizontal);
        if pointer_ctx.primary_down
            && let (Some(prev_tf), Some(pos)) = (prev_transform.as_ref(), pointer_ctx.pointer_pos)
        {
            let prev_frame = *prev_tf.frame();
            if prev_frame.width() > 0.0 {
                let pre_transform = PlotTransform::new(prev_frame, target_bounds, [false, false]);
                let clamped_x = pos.x.clamp(prev_frame.left(), prev_frame.right());
                let plot_x = pre_transform.value_from_position(pos2(clamped_x, pos.y)).x;
                state.update_cursor_position(active_cursor, plot_x, view_x_min, view_x_max);
                pre_plot_drag_updated = true;
            }
        }
    }

    let (cursor_a_x, cursor_b_x) = state.active_cursor_times(view_x_min, view_x_max);

    let dragging_cursor = state.dragging_cursor.is_some();
    let allow_canvas_drag = !dragging_cursor && hovered_cursor.is_none();

    // Raw-buffer cursor measurement (always displays physical units even when normalized)
    let cursor_meta = if state.cursors_enabled {
        measure_cursors_with_meta(store, state.primary_channel, cursor_a_x, cursor_b_x)
    } else {
        None
    };
    let measurement = cursor_meta.map(|(m, _, _)| m);
    let cursor_a_seq = cursor_meta.and_then(|(_, sa, _)| sa);
    let cursor_b_seq = cursor_meta.and_then(|(_, _, sb)| sb);

    // 5. Dual cursor measurement readout strip
    if state.cursors_enabled {
        render_cursor_readout_strip(ui, state, measurement, cursor_a_seq, cursor_b_seq, palette);
        ui.add_space(4.0);
    }

    // 6. Zero-allocation Min-Max downsampling into pre-allocated scratch buffers
    let mut primary_norm_range = None;
    for ch in 0..channel_count {
        let is_visible = state.visible_channels.get(ch).copied().unwrap_or(false);
        let need_primary_norm =
            state.normalized_overlay && state.cursors_enabled && ch == state.primary_channel;
        if is_visible || need_primary_norm {
            // Fills the channel's reusable scratch buffer (re-borrowed inside `plot.show` below)
            // and returns the exact normalization range used for this channel.
            let (_, norm_range) =
                state.prepare_channel_points(store, ch, view_x_min, view_x_max, pixel_width);
            if let Some(slot) = state.channel_norm_ranges.get_mut(ch) {
                *slot = norm_range;
            }
            if ch == state.primary_channel {
                primary_norm_range = norm_range;
            }
        } else if let Some(slot) = state.channel_norm_ranges.get_mut(ch) {
            *slot = None;
        }
    }

    // Pre-build stack-allocated snap markers before `plot.show` so `PlotPoints::Borrowed` avoids
    // per-frame heap allocation and reuses the exact same `primary_norm_range` as the polyline.
    let cursor_snap_points = measurement.map(|m| {
        (
            [PlotPoint::new(
                m.cursor_a.time_sec,
                cursor_snap_display_y(m.cursor_a.value, primary_norm_range),
            )],
            [PlotPoint::new(
                m.cursor_b.time_sec,
                cursor_snap_display_y(m.cursor_b.value, primary_norm_range),
            )],
        )
    });

    // Resolve bidirectional highlighted-frame target (stack-allocated `[PlotPoint; 1]` dot)
    let resolved_highlight = highlighted_frame
        .map(|hl| resolve_highlight_target(state, store, channel_count, hl, palette));

    // 7. Render egui_plot::Plot with full bounds takeover and cursor drag interception
    let allow_y_nav = !state.normalized_overlay;
    let x_axis_label = format!("{} (s)", store.time_source().label());
    let plot = Plot::new("baudcraft_oscilloscope_plot")
        .id(plot_id)
        .auto_bounds([false, false])
        .show_x(false)
        .show_y(false)
        .show_crosshair(false)
        .allow_drag([allow_canvas_drag, allow_canvas_drag && allow_y_nav])
        .allow_zoom([!dragging_cursor, !dragging_cursor && allow_y_nav])
        .allow_scroll([!dragging_cursor, !dragging_cursor && allow_y_nav])
        .allow_boxed_zoom(!dragging_cursor)
        .allow_axis_zoom_drag([!dragging_cursor, !dragging_cursor && allow_y_nav])
        .allow_double_click_reset(false)
        .grid_color(palette.border)
        .x_axis_label(x_axis_label)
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
            let line_width = if state.cursors_enabled && ch == state.primary_channel {
                2.0
            } else {
                1.5
            };
            // Split on NaN frame-loss sentinels into strictly finite borrowed segments so
            // `egui_plot 0.39` / `emath 0.38` never compares NaN screen positions while keeping
            // polylines cleanly broken across missing frames. Only the first non-empty segment
            // carries `name` so subsequent segments pass `""` with zero heap `String` allocation.
            let mut is_first_segment = true;
            for segment in points.split(|p| !p.x.is_finite() || !p.y.is_finite()) {
                if segment.is_empty() {
                    continue;
                }
                let seg_name = if is_first_segment {
                    is_first_segment = false;
                    name
                } else {
                    ""
                };
                if segment.len() == 1 {
                    plot_ui.points(
                        Points::new(seg_name, PlotPoints::Borrowed(segment))
                            .color(color)
                            .radius(2.2)
                            .shape(MarkerShape::Circle)
                            .allow_hover(false),
                    );
                } else {
                    plot_ui.line(
                        Line::new(seg_name, PlotPoints::Borrowed(segment))
                            .color(color)
                            .width(line_width)
                            .allow_hover(false),
                    );
                }
            }
        }

        // Visible protocol frame-loss gap markers (amber dashed vertical lines)
        for gap in store.gaps() {
            if gap.time_s >= view_x_min && gap.time_s <= view_x_max {
                plot_ui.vline(
                    VLine::new("frame_gap", gap.time_s)
                        .color(palette.tx_amber)
                        .width(1.2)
                        .style(LineStyle::dashed_dense())
                        .allow_hover(false),
                );
            }
        }

        // Bidirectional highlighted-frame guide line + stack-allocated target dot
        if let Some(ref hl) = resolved_highlight {
            plot_ui.vline(
                VLine::new("selected_frame_vline", hl.time_s)
                    .color(palette.accent)
                    .width(1.6)
                    .style(LineStyle::dashed_loose())
                    .allow_hover(false),
            );
            if let Some((dot_color, ref dot_pts)) = hl.marker {
                plot_ui.points(
                    Points::new("selected_frame_point", PlotPoints::Borrowed(dot_pts))
                        .color(dot_color)
                        .radius(5.5)
                        .shape(MarkerShape::Circle)
                        .allow_hover(false),
                );
            }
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

            if let Some((ref snap_a, ref snap_b)) = cursor_snap_points {
                plot_ui.points(
                    Points::new("cursor_a_snap", PlotPoints::Borrowed(snap_a))
                        .color(palette.accent)
                        .radius(4.5)
                        .shape(MarkerShape::Circle)
                        .allow_hover(false),
                );
                plot_ui.points(
                    Points::new("cursor_b_snap", PlotPoints::Borrowed(snap_b))
                        .color(palette.tx_amber)
                        .radius(4.5)
                        .shape(MarkerShape::Diamond)
                        .allow_hover(false),
                );
            }
        }
    });

    // 8. Reconcile fallback cursor dragging (e.g. frame resize mid-drag), user pan/zoom, or
    //    single-click 2D sample pick for frame traceback
    let plot_frame = *plot_resp.transform.frame();
    if let Some(active_cursor) = state.dragging_cursor {
        ui.ctx().set_cursor_icon(CursorIcon::ResizeHorizontal);
        let frame_changed = prev_transform
            .as_ref()
            .is_none_or(|tf| *tf.frame() != plot_frame);
        if pointer_ctx.primary_down
            && (!pre_plot_drag_updated || frame_changed)
            && let Some(pos) = pointer_ctx.pointer_pos
            && plot_frame.width() > 0.0
        {
            let clamped_x = pos.x.clamp(plot_frame.left(), plot_frame.right());
            let plot_x = plot_resp
                .transform
                .value_from_position(pos2(clamped_x, pos.y))
                .x;
            let bounds = plot_resp.transform.bounds();
            state.update_cursor_position(active_cursor, plot_x, bounds.min()[0], bounds.max()[0]);
            ui.ctx().request_repaint();
        }
    } else {
        if hovered_cursor.is_some() {
            ui.ctx().set_cursor_icon(CursorIcon::ResizeHorizontal);
        }
        if plot_resp.response.double_clicked() {
            state.set_follow_latest(true);
            state.y_auto_fit = true;
            ui.ctx().request_repaint();
        } else if state.sync_after_user_interaction(target_bounds, *plot_resp.transform.bounds()) {
            ui.ctx().request_repaint();
        } else if !was_dragging_cursor
            && hovered_cursor.is_none()
            && plot_resp.response.clicked_by(egui::PointerButton::Primary)
            && let Some(click_pos) = plot_resp.response.interact_pointer_pos()
            && let Some((ch, snapped)) = pick_clicked_sample_2d(
                store,
                &state.visible_channels,
                &state.channel_norm_ranges,
                &plot_resp.transform,
                click_pos,
                CLICK_PICK_RADIUS_PX,
            )
            && let Some(fid) = snapped.frame_id
        {
            state.selected_sample = Some((ch, snapped));
            actions.push(OscilloscopeAction::SelectFrame(fid));
            ui.ctx().request_repaint();
        }
    }

    // 9. Paint crisp top-border badges (cursor A/B tags, highlighted frame target, and up to 8
    //    visible frame-gap corner badges) clipped to the plot canvas with zero overlap
    if plot_frame.width() > 16.0 && plot_frame.height() > 24.0 {
        let final_bounds = plot_resp.transform.bounds();
        let final_x_min = final_bounds.min()[0];
        let final_x_max = final_bounds.max()[0];
        let painter = ui.painter().with_clip_rect(plot_frame);
        let mut occupied_tags: Vec<Rect> = Vec::with_capacity(11);

        if state.cursors_enabled {
            let (final_a_x, final_b_x) = state.active_cursor_times(final_x_min, final_x_max);
            if let Some(rect_a) = paint_cursor_tag(
                &painter,
                plot_frame,
                plot_resp
                    .transform
                    .position_from_point(&PlotPoint::new(final_a_x, 0.0))
                    .x,
                "A",
                palette.accent,
                palette.accent_fg,
            ) {
                occupied_tags.push(rect_a);
            }
            if let Some(rect_b) = paint_cursor_tag(
                &painter,
                plot_frame,
                plot_resp
                    .transform
                    .position_from_point(&PlotPoint::new(final_b_x, 0.0))
                    .x,
                "B",
                palette.tx_amber,
                palette.bg_panel,
            ) {
                occupied_tags.push(rect_b);
            }
        }

        if let Some(ref hl) = resolved_highlight
            && hl.time_s >= final_x_min
            && hl.time_s <= final_x_max
        {
            let sx = plot_resp
                .transform
                .position_from_point(&PlotPoint::new(hl.time_s, 0.0))
                .x;
            let tag_label = match hl.seq {
                Some(seq) => format!("🎯 帧 #{seq}"),
                None => format!("🎯 F#{}", hl.frame_id),
            };
            if let Some(rect) = paint_canvas_badge(
                &painter,
                plot_frame,
                sx,
                &tag_label,
                palette.accent,
                Stroke::NONE,
                palette.accent_fg,
                &occupied_tags,
            ) {
                occupied_tags.push(rect);
            }
        }

        let mut painted_gaps = 0usize;
        for gap in store.gaps() {
            if painted_gaps >= MAX_VISIBLE_GAP_TAGS {
                break;
            }
            if gap.time_s < final_x_min || gap.time_s > final_x_max {
                continue;
            }
            let sx = plot_resp
                .transform
                .position_from_point(&PlotPoint::new(gap.time_s, 0.0))
                .x;
            let gap_label = format_gap_badge_label(gap);
            if let Some(rect) = paint_canvas_badge(
                &painter,
                plot_frame,
                sx,
                &gap_label,
                palette.warning_surface_bg(),
                Stroke::new(1.0, palette.tx_amber),
                palette.tx_amber,
                &occupied_tags,
            ) {
                occupied_tags.push(rect);
                painted_gaps += 1;
            }
        }
    }

    actions
}

#[allow(clippy::too_many_arguments)]
fn render_badge_pill(
    ui: &mut egui::Ui,
    text: &str,
    fg: Color32,
    bg: Color32,
    border: Color32,
    corner_radius: CornerRadius,
    hover_text: impl Into<egui::WidgetText>,
) -> egui::Response {
    let font_id = egui::TextStyle::Small.resolve(ui.style());
    let galley = ui.painter().layout_no_wrap(text.to_owned(), font_id, fg);
    let desired_size = Vec2::new(galley.size().x + 12.0, (galley.size().y + 4.0).max(20.0));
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
    response.on_hover_text(hover_text)
}

pub(crate) struct ResolvedHighlight {
    pub(crate) frame_id: u64,
    pub(crate) seq: Option<u64>,
    pub(crate) time_s: f64,
    pub(crate) marker: Option<(Color32, [PlotPoint; 1])>,
    #[cfg(test)]
    pub(crate) marker_channel: Option<usize>,
}

pub(crate) fn resolve_highlight_target(
    state: &OscilloscopeState,
    store: &WaveformStore,
    channel_count: usize,
    hl: HighlightedFrame,
    palette: &ThemePalette,
) -> ResolvedHighlight {
    let build_resolved = |ch: usize, sample: baudcraft_core::SnappedSample| {
        let color = palette.channel_colors[ch % palette.channel_colors.len()];
        let norm_range = state.channel_norm_ranges.get(ch).copied().flatten();
        let dy = cursor_snap_display_y(sample.value, norm_range);
        ResolvedHighlight {
            frame_id: hl.frame_id,
            seq: sample.seq.or(hl.seq),
            time_s: sample.time_s,
            marker: Some((color, [PlotPoint::new(sample.time_s, dy)])),
            #[cfg(test)]
            marker_channel: Some(ch),
        }
    };

    if let Some((ch, sample)) = state.selected_sample
        && sample.frame_id == Some(hl.frame_id)
        && ch < channel_count
        && state.visible_channels.get(ch).copied().unwrap_or(false)
    {
        return build_resolved(ch, sample);
    }

    let preferred_ch = if state.primary_channel < channel_count
        && state
            .visible_channels
            .get(state.primary_channel)
            .copied()
            .unwrap_or(false)
    {
        Some(state.primary_channel)
    } else {
        (0..channel_count).find(|&ch| state.visible_channels.get(ch).copied().unwrap_or(false))
    };

    if let Some(ch) = preferred_ch
        && let Some(sample) = store.snap_nearest_with_meta(ch, hl.time_s)
        && sample.frame_id == Some(hl.frame_id)
    {
        return build_resolved(ch, sample);
    }

    // Sparse conditional multi-message frames (e.g. Frame B `[NaN, NaN, Batt]`) may have NaN on
    // `preferred_ch`; scan all visible channels first, then any remaining channel, so clicking
    // such a frame always renders the exact target marker on its populated curve.
    for ch in 0..channel_count {
        if Some(ch) == preferred_ch || !state.visible_channels.get(ch).copied().unwrap_or(false) {
            continue;
        }
        if let Some(sample) = store.snap_nearest_with_meta(ch, hl.time_s)
            && sample.frame_id == Some(hl.frame_id)
        {
            return build_resolved(ch, sample);
        }
    }

    for ch in 0..channel_count {
        if Some(ch) == preferred_ch || state.visible_channels.get(ch).copied().unwrap_or(false) {
            continue;
        }
        if let Some(sample) = store.snap_nearest_with_meta(ch, hl.time_s)
            && sample.frame_id == Some(hl.frame_id)
        {
            return build_resolved(ch, sample);
        }
    }

    ResolvedHighlight {
        frame_id: hl.frame_id,
        seq: hl.seq,
        time_s: hl.time_s,
        marker: None,
        #[cfg(test)]
        marker_channel: None,
    }
}

fn format_gap_badge_label(gap: &FrameGap) -> String {
    format!(
        "⚠ -{} (#{}→#{})",
        gap.missing_count, gap.prev_seq, gap.next_seq
    )
}

fn format_gap_summary_tooltip(store: &WaveformStore) -> String {
    let total = store.total_missing_frames();
    let gaps = store.gaps();
    if gaps.is_empty() {
        return format!("检测到序列号跳变丢帧（累计丢 {total} 帧，早期丢帧记录已滑出环形缓冲）");
    }
    let mut lines = Vec::with_capacity(gaps.len().min(6) + 2);
    lines.push(format!("检测到序列号跳变丢帧（累计丢 {total} 帧）："));
    let recent_start = gaps.len().saturating_sub(5);
    for gap in gaps.iter().skip(recent_start) {
        lines.push(format!(
            "• #{} → #{}（丢 {} 帧 @ {:.3}s）",
            gap.prev_seq, gap.next_seq, gap.missing_count, gap.time_s
        ));
    }
    if recent_start > 0 {
        lines.push(format!("… 以及更早的 {recent_start} 处丢帧区间"));
    }
    lines.join("\n")
}

fn paint_cursor_tag(
    painter: &egui::Painter,
    plot_frame: Rect,
    screen_x: f32,
    label: &str,
    fill: Color32,
    text_color: Color32,
) -> Option<Rect> {
    if !screen_x.is_finite()
        || screen_x < plot_frame.left() - 12.0
        || screen_x > plot_frame.right() + 12.0
    {
        return None;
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
    Some(tag_rect)
}

#[allow(clippy::too_many_arguments)]
fn paint_canvas_badge(
    painter: &egui::Painter,
    plot_frame: Rect,
    screen_x: f32,
    label: &str,
    fill: Color32,
    stroke: Stroke,
    text_color: Color32,
    occupied: &[Rect],
) -> Option<Rect> {
    if !screen_x.is_finite()
        || screen_x < plot_frame.left() - 16.0
        || screen_x > plot_frame.right() + 16.0
    {
        return None;
    }
    let galley = painter.layout_no_wrap(label.to_owned(), FontId::monospace(10.5), text_color);
    let tag_size = Vec2::new(
        (galley.size().x + 10.0).min((plot_frame.width() - 6.0).max(24.0)),
        17.0,
    );
    let half_w = tag_size.x * 0.5;
    let min_cx = plot_frame.left() + half_w + 2.0;
    let max_cx = plot_frame.right() - half_w - 2.0;
    if min_cx > max_cx {
        return None;
    }
    let clamped_cx = screen_x.clamp(min_cx, max_cx);

    let candidate_ys = [
        plot_frame.top() + tag_size.y * 0.5 + 3.0,
        plot_frame.top() + tag_size.y * 1.5 + 6.0,
    ];
    let chosen_rect = candidate_ys.into_iter().find_map(|cy| {
        let candidate = Rect::from_center_size(Pos2::new(clamped_cx, cy), tag_size);
        let padded = candidate.expand2(Vec2::new(3.0, 1.0));
        if candidate.bottom() <= plot_frame.bottom() - 4.0
            && !occupied.iter().any(|r| r.intersects(padded))
        {
            Some(candidate)
        } else {
            None
        }
    })?;

    painter.rect(
        chosen_rect,
        CornerRadius::same(4),
        fill,
        stroke,
        egui::StrokeKind::Inside,
    );
    let text_pos = Pos2::new(
        chosen_rect.center().x - galley.size().x * 0.5,
        chosen_rect.center().y - galley.size().y * 0.5,
    );
    painter
        .with_clip_rect(chosen_rect.shrink2(Vec2::new(2.0, 0.0)))
        .galley(text_pos, galley, text_color);
    Some(chosen_rect)
}

fn render_cursor_readout_strip(
    ui: &mut egui::Ui,
    state: &OscilloscopeState,
    measurement: Option<CursorMeasurement>,
    cursor_a_seq: Option<u64>,
    cursor_b_seq: Option<u64>,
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
                ui.add(
                    egui::Label::new(
                        RichText::new(format!("● {primary_name}"))
                            .small()
                            .strong()
                            .monospace()
                            .color(primary_color),
                    )
                    .wrap_mode(egui::TextWrapMode::Extend),
                );
                if let Some(m) = measurement {
                    let a_text = match cursor_a_seq {
                        Some(seq) => format!(
                            "A: t={:.4}s (#{seq})  y={}",
                            m.cursor_a.time_sec,
                            format_value_compact(m.cursor_a.value)
                        ),
                        None => format!(
                            "A: t={:.4}s  y={}",
                            m.cursor_a.time_sec,
                            format_value_compact(m.cursor_a.value)
                        ),
                    };
                    let b_text = match cursor_b_seq {
                        Some(seq) => format!(
                            "B: t={:.4}s (#{seq})  y={}",
                            m.cursor_b.time_sec,
                            format_value_compact(m.cursor_b.value)
                        ),
                        None => format!(
                            "B: t={:.4}s  y={}",
                            m.cursor_b.time_sec,
                            format_value_compact(m.cursor_b.value)
                        ),
                    };
                    ui.add(
                        egui::Label::new(
                            RichText::new(a_text)
                                .small()
                                .monospace()
                                .color(palette.accent),
                        )
                        .wrap_mode(egui::TextWrapMode::Extend),
                    );
                    ui.add(
                        egui::Label::new(
                            RichText::new(b_text)
                                .small()
                                .monospace()
                                .color(palette.tx_amber),
                        )
                        .wrap_mode(egui::TextWrapMode::Extend),
                    );
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("ΔX: {}", format_delta_time(m.delta_t_sec)))
                                .small()
                                .monospace()
                                .strong()
                                .color(palette.text_primary),
                        )
                        .wrap_mode(egui::TextWrapMode::Extend),
                    );
                    let dy_suffix = if state.normalized_overlay {
                        " (物理量)"
                    } else {
                        ""
                    };
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!(
                                "ΔY: {}{dy_suffix}",
                                format_delta_value(m.delta_y)
                            ))
                            .small()
                            .monospace()
                            .strong()
                            .color(palette.text_primary),
                        )
                        .wrap_mode(egui::TextWrapMode::Extend),
                    );
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("f: {}", format_frequency(m.frequency_hz)))
                                .small()
                                .monospace()
                                .color(palette.rx_green),
                        )
                        .wrap_mode(egui::TextWrapMode::Extend),
                    );
                } else {
                    ui.add(
                        egui::Label::new(
                            RichText::new("主通道暂无可吸附的有效采样点")
                                .small()
                                .color(palette.text_muted),
                        )
                        .wrap_mode(egui::TextWrapMode::Extend),
                    );
                }
            });
        });
}

#[allow(clippy::too_many_arguments)]
fn render_empty_state(
    ui: &mut egui::Ui,
    active_protocol: ProtocolKind,
    in_simulator_mode: bool,
    sim_streaming: bool,
    palette: &ThemePalette,
    actions: &mut Vec<OscilloscopeAction>,
    #[cfg(test)] probe: &mut Option<&mut OscilloscopeLayoutProbe>,
) {
    let available = ui.available_size();
    let control_radius = CornerRadius::same(theme::CORNER_RADIUS);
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
                    let (title, subtitle, hints): (&str, &str, &[&str]) = if in_simulator_mode {
                        match active_protocol {
                            ProtocolKind::Raw => (
                                "虚拟模拟串口已就绪 — 当前为 Raw 透传模式",
                                "可在顶部切换协议为 FireWater CSV、JustFloat 二进制或自定义协议模板，或直接在右侧「模拟串口」面板 / 下方按钮注入仿真帧。",
                                &[
                                    "FireWater 示例:  ch1,ch2,ch3\\n",
                                    "JustFloat 示例:  N × f32(LE) + 00 00 80 7F",
                                    "自定义协议模板:  二进制帧解码 + 丢帧/溯源",
                                ],
                            ),
                            ProtocolKind::FireWater => (
                                "虚拟模拟串口已就绪 — 等待 FireWater 仿真帧",
                                "可在右侧「模拟串口」面板调节波形与周期，或直接点击下方按钮立即生成仿真波形数据。",
                                &["支持 100,000 点环形缓冲、Min-Max 尖峰保真降采样、归一化叠显与双游标测量。"],
                            ),
                            ProtocolKind::JustFloat => (
                                "虚拟模拟串口已就绪 — 等待 JustFloat 仿真帧",
                                "可在右侧「模拟串口」面板调节通道波形与周期，或直接点击下方按钮立即生成仿真波形数据。",
                                &["支持 100,000 点环形缓冲、Min-Max 尖峰保真降采样、归一化叠显与双游标测量。"],
                            ),
                            ProtocolKind::CustomTemplate => (
                                "虚拟模拟串口已就绪 — 等待协议模板仿真帧",
                                "可在右侧「模拟串口」面板调节字段信号与故障注入，或直接点击下方按钮立即开始仿真绘图。",
                                &["支持字段解码、CRC 校验核对与丢帧断线标记。"],
                            ),
                        }
                    } else {
                        match active_protocol {
                            ProtocolKind::Raw => (
                                "波形显示器待机 — 当前为 Raw 透传模式",
                                "请在顶部工具栏将「协议」切换为 FireWater CSV、JustFloat 二进制或自定义协议模板，实时解析串口流并绘制波形。",
                                &[
                                    "FireWater 示例:  ch1,ch2,ch3\\n",
                                    "JustFloat 示例:  N × f32(LE) + 00 00 80 7F",
                                    "自定义协议模板:  二进制帧解码 + 丢帧/溯源",
                                ],
                            ),
                            ProtocolKind::FireWater => (
                                "等待 FireWater CSV 波形数据...",
                                "打开串口并接收逗号分隔数值行（如 1.25,3.30,-0.45\\n）后，波形显示器将以 60 FPS 自动绘制。",
                                &["支持 100,000 点环形缓冲、Min-Max 尖峰保真降采样、归一化叠显与双游标测量。"],
                            ),
                            ProtocolKind::JustFloat => (
                                "等待 JustFloat 二进制波形数据...",
                                "打开串口并接收小端 f32 数组 + 帧尾 00 00 80 7F 后，波形显示器将以 60 FPS 自动绘制。",
                                &["支持 100,000 点环形缓冲、Min-Max 尖峰保真降采样、归一化叠显与双游标测量。"],
                            ),
                            ProtocolKind::CustomTemplate => (
                                "等待自定义协议模板数据...",
                                "打开串口或加载离线回放并按协议模板解码后，波形显示器将自动绘制并支持帧溯源。",
                                &["支持字段解码、CRC 校验核对与丢帧断线标记。"],
                            ),
                        }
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
                    for (idx, hint) in hints.iter().enumerate() {
                        if idx > 0 {
                            ui.add_space(3.0);
                        }
                        let resp = ui.label(
                            RichText::new(*hint)
                                .small()
                                .monospace()
                                .color(palette.accent),
                        );
                        #[cfg(test)]
                        if let Some(p) = probe.as_deref_mut() {
                            p.empty_hint_rects.push(resp.rect);
                        }
                        #[cfg(not(test))]
                        drop(resp);
                    }
                    ui.add_space(12.0);
                    if in_simulator_mode {
                        let gap_x = 8.0_f32;
                        let btn_padding = ui.spacing().button_padding;
                        let font_id = egui::TextStyle::Button.resolve(ui.style());
                        let stream_galley = ui.painter().layout_no_wrap(
                            "▶ 启动连续仿真".to_owned(),
                            font_id.clone(),
                            palette.accent_fg,
                        );
                        let inject_galley = ui.painter().layout_no_wrap(
                            "发送 1 帧".to_owned(),
                            font_id,
                            palette.text_primary,
                        );
                        let total_w = (stream_galley.size().x + btn_padding.x * 2.0)
                            + (inject_galley.size().x + btn_padding.x * 2.0)
                            + gap_x;
                        let avail_w = ui.available_width();
                        let can_trigger = !sim_streaming;

                        let mut render_sim_ctas = |ui: &mut egui::Ui| {
                            let stream_btn = egui::Button::new(
                                RichText::new("▶ 启动连续仿真").strong().color(if can_trigger {
                                    palette.accent_fg
                                } else {
                                    palette.text_muted
                                }),
                            )
                            .fill(if can_trigger {
                                palette.accent
                            } else {
                                palette.bg_elevated
                            })
                            .stroke(if can_trigger {
                                Stroke::NONE
                            } else {
                                Stroke::new(1.0, palette.border)
                            })
                            .corner_radius(control_radius);
                            let stream_resp = ui
                                .add_enabled(can_trigger, stream_btn)
                                .on_hover_text("立即按当前「模拟串口」配置启动连续波形仿真流")
                                .on_disabled_hover_text("连续仿真正在运行中，等待波形帧到达");
                            #[cfg(test)]
                            if let Some(p) = probe.as_deref_mut() {
                                p.record("start_sim_stream_cta", stream_resp.rect);
                            }
                            if stream_resp.clicked() {
                                actions.push(OscilloscopeAction::StartSimulatorStream);
                            }

                            let inject_btn = egui::Button::new(
                                RichText::new("发送 1 帧").color(if can_trigger {
                                    palette.text_primary
                                } else {
                                    palette.text_muted
                                }),
                            )
                            .fill(palette.bg_elevated)
                            .stroke(Stroke::new(1.0, palette.border))
                            .corner_radius(control_radius);
                            let inject_resp = ui
                                .add_enabled(can_trigger, inject_btn)
                                .on_hover_text("按当前「模拟串口」配置立即注入 1 帧数据")
                                .on_disabled_hover_text("连续仿真运行中，请先停止连续仿真再单帧发送");
                            #[cfg(test)]
                            if let Some(p) = probe.as_deref_mut() {
                                p.record("inject_one_sim_frame_cta", inject_resp.rect);
                            }
                            if inject_resp.clicked() {
                                actions.push(OscilloscopeAction::InjectOneSimFrame);
                            }
                        };

                        if avail_w > total_w {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing = Vec2::new(gap_x, 6.0);
                                ui.add_space((avail_w - total_w) * 0.5);
                                render_sim_ctas(ui);
                            });
                        } else {
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = Vec2::new(gap_x, 6.0);
                                render_sim_ctas(ui);
                            });
                        }
                    } else {
                        let sim_btn = egui::Button::new(
                            RichText::new("打开模拟串口")
                                .strong()
                                .color(palette.accent_fg),
                        )
                        .fill(palette.accent)
                        .stroke(Stroke::NONE)
                        .corner_radius(control_radius);
                        let sim_resp = ui.add(sim_btn).on_hover_text(
                            "无硬件时可使用模拟串口生成自定义协议帧、波形与故障注入",
                        );
                        #[cfg(test)]
                        if let Some(p) = probe.as_deref_mut() {
                            p.record("open_sim_cta", sim_resp.rect);
                        }
                        if sim_resp.clicked() {
                            actions.push(OscilloscopeAction::OpenSimulator);
                        }
                    }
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
            let (pts, norm_range) = state.prepare_channel_points(&store, 0, 0.5, 4.5, pixel_width);
            assert!(!pts.is_empty());
            assert!(pts.len() <= 2 * pixel_width + 2);
            assert_eq!(norm_range.is_some(), state.normalized_overlay);
            assert_eq!(state.downsample_scratch[0].as_ptr(), raw_ptr);
            assert_eq!(state.downsample_scratch[0].capacity(), raw_cap);
            assert_eq!(state.plot_points_scratch[0].as_ptr(), plot_ptr);
            assert_eq!(state.plot_points_scratch[0].capacity(), plot_cap);
        }

        // Unregistered channel indices degrade to an empty slice instead of panicking
        let (unreg_pts, unreg_range) =
            state.prepare_channel_points(&store, 7, 0.0, 5.0, pixel_width);
        assert!(unreg_pts.is_empty());
        assert_eq!(unreg_range, None);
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
                        None,
                        false,
                        false,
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
                        None,
                        false,
                        false,
                        &palette,
                    );
                    assert!(actions.is_empty());
                });
            });
            out.textures_delta.clear();
            assert_eq!(state.visible_channels.len(), 2);
        }
    }

    fn run_headless_frame(
        ctx: &egui::Context,
        raw_input: egui::RawInput,
        ui_fn: impl FnMut(&mut egui::Ui),
    ) -> egui::FullOutput {
        let mut out = ctx.run_ui(raw_input, ui_fn);
        out.textures_delta.clear();
        out
    }

    fn collect_text_shapes(shapes: &[egui::epaint::ClippedShape]) -> Vec<(Pos2, String)> {
        let mut out = Vec::new();
        fn walk(shape: &egui::Shape, out: &mut Vec<(Pos2, String)>) {
            match shape {
                egui::Shape::Text(text_shape) => {
                    out.push((text_shape.pos, text_shape.galley.text().to_string()));
                }
                egui::Shape::Vec(children) => {
                    for child in children {
                        walk(child, out);
                    }
                }
                _ => {}
            }
        }
        for clipped in shapes {
            walk(&clipped.shape, &mut out);
        }
        out
    }

    fn collect_vertical_lines_with_color(
        shapes: &[egui::epaint::ClippedShape],
        color: Color32,
    ) -> Vec<f32> {
        let mut xs = Vec::new();
        fn walk(shape: &egui::Shape, color: Color32, xs: &mut Vec<f32>) {
            match shape {
                egui::Shape::LineSegment { points, stroke } => {
                    if stroke.color == color
                        && (points[0].x - points[1].x).abs() < 0.5
                        && (points[0].y - points[1].y).abs() > 1.0
                    {
                        xs.push(points[0].x);
                    }
                }
                egui::Shape::Path(path) => {
                    if path.stroke.color == egui::epaint::ColorMode::Solid(color)
                        && path.points.len() >= 2
                    {
                        let x0 = path.points[0].x;
                        let all_same_x = path.points.iter().all(|p| (p.x - x0).abs() < 0.5);
                        if all_same_x {
                            xs.push(x0);
                        }
                    }
                }
                egui::Shape::Vec(children) => {
                    for child in children {
                        walk(child, color, xs);
                    }
                }
                _ => {}
            }
        }
        for clipped in shapes {
            walk(&clipped.shape, color, &mut xs);
        }
        xs
    }

    #[test]
    fn test_follow_mode_60fps_cursor_hit_test_uses_prev_frame_bounds() {
        let mut store = WaveformStore::new(4_000);
        // Populate 0.000s .. 1.000s (1s window)
        for i in 0..=100u64 {
            store.push_sample(i * 10_000_000, &[(i as f64 * 0.1).sin()]);
        }

        let ctx = egui::Context::default();
        theme::install_fonts_and_theme(&ctx, ThemeMode::Dark);
        let palette = ThemePalette::for_mode(ThemeMode::Dark);
        let mut state = OscilloscopeState::new();
        state.time_window = TimeWindow::Sec1;
        state.follow_latest = true;
        state.cursor_a_ratio = 0.25;
        state.cursor_b_ratio = 0.75;
        state.set_cursors_enabled(true);

        let screen_rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(1000.0, 560.0));
        let mut plot_id = None;

        // Frame 1: establish PlotMemory (prev_tf) and panel layer geometry
        let _ = run_headless_frame(
            &ctx,
            egui::RawInput {
                screen_rect: Some(screen_rect),
                time: Some(0.0),
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    plot_id = Some(ui.make_persistent_id("baudcraft_oscilloscope_plot"));
                    render_oscilloscope_panel(
                        ui,
                        &mut state,
                        &store,
                        ProtocolKind::FireWater,
                        None,
                        false,
                        false,
                        &palette,
                    );
                });
            },
        );

        let plot_id = plot_id.expect("plot id recorded");
        let prev_tf = PlotMemory::load(&ctx, plot_id)
            .expect("PlotMemory stored on frame 1")
            .transform();
        let pb = prev_tf.bounds();
        let (prev_a_x, _) = state.active_cursor_times(pb.min()[0], pb.max()[0]);
        let rendered_a_sx = prev_tf.position_from_point_x(prev_a_x);
        let click_pos = pos2(rendered_a_sx, prev_tf.frame().center().y);

        // Advance live stream by one 60 FPS frame (+16.67 ms) so the 1s follow window shifts right
        let next_t_ns = 1_000_000_000 + 16_666_667;
        store.push_sample(next_t_ns, &[0.5]);

        // Confirm the old buggy projection (new cursor X on prev_tf) would exceed the 8px hot zone
        let mut probe_state = state.clone();
        let next_bounds = probe_state.compute_viewport_bounds(&store);
        let (new_a_x, _) =
            probe_state.active_cursor_times(next_bounds.min()[0], next_bounds.max()[0]);
        let buggy_sx_a = prev_tf.position_from_point_x(new_a_x);
        assert!(
            (buggy_sx_a - rendered_a_sx).abs() > CURSOR_HIT_RADIUS_PX,
            "expected >8px drift under 1s @ 60fps to prove regression reproduction, got {:.2}px",
            (buggy_sx_a - rendered_a_sx).abs()
        );

        // Frame 2: click directly on where cursor A was rendered on Frame 1
        let _ = run_headless_frame(
            &ctx,
            egui::RawInput {
                screen_rect: Some(screen_rect),
                time: Some(1.0 / 60.0),
                events: vec![
                    egui::Event::PointerMoved(click_pos),
                    egui::Event::PointerButton {
                        pos: click_pos,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    render_oscilloscope_panel(
                        ui,
                        &mut state,
                        &store,
                        ProtocolKind::FireWater,
                        None,
                        false,
                        false,
                        &palette,
                    );
                });
            },
        );

        assert_eq!(
            state.dragging_cursor,
            Some(ActiveCursor::A),
            "clicking cursor A during 60 FPS follow-mode streaming must grab cursor A"
        );
        assert!(
            state.follow_latest,
            "grabbing cursor A must not leak into canvas pan and exit follow_latest"
        );
    }

    #[test]
    fn test_cursor_hot_zone_does_not_hijack_canvas_pan_secondary_zoom_or_popup_occlusion() {
        let mut store = WaveformStore::new(2_000);
        for i in 0..=200u64 {
            store.push_sample(i * 25_000_000, &[(i as f64 * 0.05).sin()]);
        }

        let ctx = egui::Context::default();
        theme::install_fonts_and_theme(&ctx, ThemeMode::Light);
        let palette = ThemePalette::for_mode(ThemeMode::Light);
        let mut state = OscilloscopeState::new();
        state.time_window = TimeWindow::Sec5;
        state.cursor_a_ratio = 0.25;
        state.cursor_b_ratio = 0.75;
        state.set_cursors_enabled(true);

        let screen_rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(960.0, 560.0));
        let mut plot_id = None;

        // Frame 1: warm up PlotMemory and layer rects
        let _ = run_headless_frame(
            &ctx,
            egui::RawInput {
                screen_rect: Some(screen_rect),
                time: Some(0.0),
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    plot_id = Some(ui.make_persistent_id("baudcraft_oscilloscope_plot"));
                    render_oscilloscope_panel(
                        ui,
                        &mut state,
                        &store,
                        ProtocolKind::FireWater,
                        None,
                        false,
                        false,
                        &palette,
                    );
                });
            },
        );
        let plot_id = plot_id.expect("plot id");
        let prev_tf = PlotMemory::load(&ctx, plot_id)
            .expect("PlotMemory")
            .transform();
        let pb = prev_tf.bounds();
        let (a_x, _) = state.active_cursor_times(pb.min()[0], pb.max()[0]);
        let sx_a = prev_tf.position_from_point_x(a_x);
        let mid_y = prev_tf.frame().center().y;
        let cursor_a_pos = pos2(sx_a, mid_y);

        // Direct unit verification of guard predicates
        assert_eq!(
            resolve_hovered_cursor(
                &state,
                Some(&prev_tf),
                CursorPointerContext {
                    pointer_pos: Some(cursor_a_pos),
                    primary_pressed: false,
                    primary_down: false,
                    secondary_down: false,
                    middle_down: false,
                    pointer_on_plot_layer: true,
                },
            ),
            Some(ActiveCursor::A)
        );
        // Sweeping across cursor with primary held (mid-canvas-pan) must not grab
        assert_eq!(
            resolve_hovered_cursor(
                &state,
                Some(&prev_tf),
                CursorPointerContext {
                    pointer_pos: Some(cursor_a_pos),
                    primary_pressed: false,
                    primary_down: true,
                    secondary_down: false,
                    middle_down: false,
                    pointer_on_plot_layer: true,
                },
            ),
            None
        );
        // Right-button or middle-button held must not trigger hover/grab
        assert_eq!(
            resolve_hovered_cursor(
                &state,
                Some(&prev_tf),
                CursorPointerContext {
                    pointer_pos: Some(cursor_a_pos),
                    primary_pressed: false,
                    primary_down: false,
                    secondary_down: true,
                    middle_down: false,
                    pointer_on_plot_layer: true,
                },
            ),
            None
        );
        assert_eq!(
            resolve_hovered_cursor(
                &state,
                Some(&prev_tf),
                CursorPointerContext {
                    pointer_pos: Some(cursor_a_pos),
                    primary_pressed: false,
                    primary_down: false,
                    secondary_down: false,
                    middle_down: true,
                    pointer_on_plot_layer: true,
                },
            ),
            None
        );
        // Occluded by another layer (e.g. ComboBox popup) must not trigger hover/grab
        assert_eq!(
            resolve_hovered_cursor(
                &state,
                Some(&prev_tf),
                CursorPointerContext {
                    pointer_pos: Some(cursor_a_pos),
                    primary_pressed: true,
                    primary_down: true,
                    secondary_down: false,
                    middle_down: false,
                    pointer_on_plot_layer: false,
                },
            ),
            None
        );

        // Headless test A: pan starting in empty canvas and sweeping directly over cursor A
        let pan_start = pos2(prev_tf.frame().center().x, mid_y);
        let _ = run_headless_frame(
            &ctx,
            egui::RawInput {
                screen_rect: Some(screen_rect),
                time: Some(0.05),
                events: vec![
                    egui::Event::PointerMoved(pan_start),
                    egui::Event::PointerButton {
                        pos: pan_start,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    render_oscilloscope_panel(
                        ui,
                        &mut state,
                        &store,
                        ProtocolKind::FireWater,
                        None,
                        false,
                        false,
                        &palette,
                    );
                });
            },
        );
        assert_eq!(state.dragging_cursor, None);

        let _ = run_headless_frame(
            &ctx,
            egui::RawInput {
                screen_rect: Some(screen_rect),
                time: Some(0.10),
                events: vec![egui::Event::PointerMoved(cursor_a_pos)],
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    render_oscilloscope_panel(
                        ui,
                        &mut state,
                        &store,
                        ProtocolKind::FireWater,
                        None,
                        false,
                        false,
                        &palette,
                    );
                });
            },
        );
        assert_eq!(
            state.dragging_cursor, None,
            "panning canvas across cursor A must not hijack into cursor drag"
        );
        assert!(
            !state.follow_latest,
            "canvas pan across cursor A must continue smoothly and update manual viewport"
        );

        // Release primary button
        let _ = run_headless_frame(
            &ctx,
            egui::RawInput {
                screen_rect: Some(screen_rect),
                time: Some(0.15),
                events: vec![egui::Event::PointerButton {
                    pos: cursor_a_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                }],
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    render_oscilloscope_panel(
                        ui,
                        &mut state,
                        &store,
                        ProtocolKind::FireWater,
                        None,
                        false,
                        false,
                        &palette,
                    );
                });
            },
        );

        // Headless test B: Right-click boxed zoom ending right inside Cursor B's ±8px hot zone
        // must complete cleanly because `allow_boxed_zoom` is decoupled from `hovered_cursor`.
        let prev_tf_before_box = PlotMemory::load(&ctx, plot_id)
            .expect("PlotMemory")
            .transform();
        let pre_box_span = prev_tf_before_box.bounds().width();
        let pb_box = prev_tf_before_box.bounds();
        let (_, b_x_box) = state.active_cursor_times(pb_box.min()[0], pb_box.max()[0]);
        let box_end = pos2(
            prev_tf_before_box.position_from_point_x(b_x_box),
            mid_y + 40.0,
        );
        let box_start = pos2(
            prev_tf_before_box.frame().left() + prev_tf_before_box.frame().width() * 0.2,
            mid_y - 40.0,
        );

        let _ = run_headless_frame(
            &ctx,
            egui::RawInput {
                screen_rect: Some(screen_rect),
                time: Some(0.17),
                events: vec![
                    egui::Event::PointerMoved(box_start),
                    egui::Event::PointerButton {
                        pos: box_start,
                        button: egui::PointerButton::Secondary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    render_oscilloscope_panel(
                        ui,
                        &mut state,
                        &store,
                        ProtocolKind::FireWater,
                        None,
                        false,
                        false,
                        &palette,
                    );
                });
            },
        );
        let _ = run_headless_frame(
            &ctx,
            egui::RawInput {
                screen_rect: Some(screen_rect),
                time: Some(0.175),
                events: vec![egui::Event::PointerMoved(box_start + Vec2::new(12.0, 12.0))],
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    render_oscilloscope_panel(
                        ui,
                        &mut state,
                        &store,
                        ProtocolKind::FireWater,
                        None,
                        false,
                        false,
                        &palette,
                    );
                });
            },
        );
        let _ = run_headless_frame(
            &ctx,
            egui::RawInput {
                screen_rect: Some(screen_rect),
                time: Some(0.18),
                events: vec![egui::Event::PointerMoved(box_end)],
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    render_oscilloscope_panel(
                        ui,
                        &mut state,
                        &store,
                        ProtocolKind::FireWater,
                        None,
                        false,
                        false,
                        &palette,
                    );
                });
            },
        );
        assert_eq!(state.dragging_cursor, None);
        let _ = run_headless_frame(
            &ctx,
            egui::RawInput {
                screen_rect: Some(screen_rect),
                time: Some(0.19),
                events: vec![egui::Event::PointerButton {
                    pos: box_end,
                    button: egui::PointerButton::Secondary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                }],
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    render_oscilloscope_panel(
                        ui,
                        &mut state,
                        &store,
                        ProtocolKind::FireWater,
                        None,
                        false,
                        false,
                        &palette,
                    );
                });
            },
        );
        assert_eq!(state.dragging_cursor, None);
        let post_box_span = state.x_bounds.1 - state.x_bounds.0;
        assert!(
            post_box_span < pre_box_span * 0.9,
            "secondary boxed zoom released over cursor B must complete cleanly (pre={pre_box_span}, post={post_box_span})"
        );

        // Headless test C: Foreground popup occluding cursor B blocks click-through grab
        let prev_tf_after_box = PlotMemory::load(&ctx, plot_id)
            .expect("PlotMemory")
            .transform();
        let pb2 = prev_tf_after_box.bounds();
        let (_, b_x2) = state.active_cursor_times(pb2.min()[0], pb2.max()[0]);
        let occluded_pos = pos2(prev_tf_after_box.position_from_point_x(b_x2), mid_y);

        // Frame with foreground popup rendered over `occluded_pos` so layer_id_at records popup layer
        let paint_with_popup = |raw_input: egui::RawInput, state: &mut OscilloscopeState| {
            let _ = run_headless_frame(&ctx, raw_input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    render_oscilloscope_panel(
                        ui,
                        state,
                        &store,
                        ProtocolKind::FireWater,
                        None,
                        false,
                        false,
                        &palette,
                    );
                });
                egui::Area::new(ui.make_persistent_id("mock_dropdown_popup"))
                    .order(egui::Order::Foreground)
                    .fixed_pos(occluded_pos - Vec2::splat(40.0))
                    .show(ui.ctx(), |ui| {
                        egui::Frame::popup(ui.style()).show(ui, |ui| {
                            ui.allocate_exact_size(Vec2::splat(80.0), egui::Sense::click());
                        });
                    });
            });
        };

        // Two frames so egui's Area finishes its 1-frame sizing pass (`state.interactable = false`)
        // and becomes an active Foreground layer (`state.interactable = true`), just as in live UI.
        for t in [0.20, 0.22] {
            paint_with_popup(
                egui::RawInput {
                    screen_rect: Some(screen_rect),
                    time: Some(t),
                    events: vec![egui::Event::PointerMoved(occluded_pos)],
                    ..Default::default()
                },
                &mut state,
            );
        }
        assert_ne!(
            ctx.layer_id_at(occluded_pos).map(|l| l.order),
            Some(egui::Order::Background),
            "foreground popup must be the top interactable layer at occluded_pos before clicking"
        );
        paint_with_popup(
            egui::RawInput {
                screen_rect: Some(screen_rect),
                time: Some(0.25),
                events: vec![
                    egui::Event::PointerMoved(occluded_pos),
                    egui::Event::PointerButton {
                        pos: occluded_pos,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
            &mut state,
        );
        assert_eq!(
            state.dragging_cursor, None,
            "clicking a foreground popup over cursor B must not penetrate to grab the cursor"
        );
    }

    #[test]
    fn test_sync_after_user_interaction_respects_microsecond_x_and_micro_amplitude_y_spans() {
        let mut state = OscilloscopeState::new();
        state.follow_latest = true;
        state.y_auto_fit = true;

        // 1. 50 µs X window: a 0.5 µs (5e-7 s) pan is smaller than old 1e-6 floor but 1% of span
        let applied_x = PlotBounds::from_min_max([1.0, -1.0], [1.0 + 50e-6, 1.0]);
        let nudged_x = PlotBounds::from_min_max([1.0 + 5e-7, -1.0], [1.0 + 50.5e-6, 1.0]);
        assert!(
            state.sync_after_user_interaction(applied_x, nudged_x),
            "50 µs viewport pan of 0.5 µs must be recognized"
        );
        assert!(!state.follow_latest);
        assert!((state.x_bounds.0 - (1.0 + 5e-7)).abs() < 1e-12);
        assert!((state.x_bounds.1 - (1.0 + 50.5e-6)).abs() < 1e-12);
        assert!(state.y_auto_fit);

        // 2. 1e-5 micro-amplitude Y signal: a 1e-7 Y zoom must lock Y and update y_bounds
        let applied_y = PlotBounds::from_min_max([0.0, 0.0], [5.0, 1e-5]);
        let zoomed_y = PlotBounds::from_min_max([0.0, 1e-7], [5.0, 0.99e-5]);
        assert!(
            state.sync_after_user_interaction(applied_y, zoomed_y),
            "1e-5 Y-span zoom of 1e-7 must be recognized"
        );
        assert!(!state.y_auto_fit);
        assert!((state.y_bounds.0 - 1e-7).abs() < 1e-12);
        assert!((state.y_bounds.1 - 0.99e-5).abs() < 1e-12);

        // 3. Sub-epsilon floating-point noise must still be ignored
        let mut clean_state = OscilloscopeState::new();
        clean_state.follow_latest = true;
        clean_state.y_auto_fit = true;
        let tiny_noise = PlotBounds::from_min_max([1.0 + 1e-14, 0.0], [1.0 + 50e-6, 1e-5 + 1e-14]);
        let baseline = PlotBounds::from_min_max([1.0, 0.0], [1.0 + 50e-6, 1e-5]);
        assert!(!clean_state.sync_after_user_interaction(baseline, tiny_noise));
        assert!(clean_state.follow_latest);
        assert!(clean_state.y_auto_fit);
    }

    #[test]
    fn test_cursor_drag_same_frame_alignment_and_double_click_reset_requests_repaint() {
        let mut store = WaveformStore::new(1_000);
        for i in 0..=50u64 {
            let t_sec = i as f64 * 0.1;
            store.push_sample(i * 100_000_000, &[t_sec * 10.0]);
        }

        let ctx = egui::Context::default();
        theme::install_fonts_and_theme(&ctx, ThemeMode::Dark);
        let palette = ThemePalette::for_mode(ThemeMode::Dark);
        let mut state = OscilloscopeState::new();
        state.ensure_channels(1);
        state.follow_latest = false;
        state.y_auto_fit = false;
        state.x_bounds = (0.0, 5.0);
        state.y_bounds = (-5.0, 55.0);
        state.cursor_a_time = 1.0;
        state.cursor_b_time = 4.0;
        state.set_cursors_enabled(true);

        let screen_rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(960.0, 560.0));
        let mut plot_id = None;

        // Warm up 2 frames so egui_plot converges axis label thickness in PlotMemory
        for frame_idx in 0..2 {
            let _ = run_headless_frame(
                &ctx,
                egui::RawInput {
                    screen_rect: Some(screen_rect),
                    time: Some(frame_idx as f64 * 0.016),
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        plot_id = Some(ui.make_persistent_id("baudcraft_oscilloscope_plot"));
                        render_oscilloscope_panel(
                            ui,
                            &mut state,
                            &store,
                            ProtocolKind::FireWater,
                            None,
                            false,
                            false,
                            &palette,
                        );
                    });
                },
            );
        }
        let plot_id = plot_id.expect("plot id");
        let prev_tf = PlotMemory::load(&ctx, plot_id)
            .expect("PlotMemory")
            .transform();
        let mid_y = prev_tf.frame().center().y;
        let start_pos = pos2(prev_tf.position_from_point_x(1.0), mid_y);
        let target_x = prev_tf.position_from_point_x(2.5);
        let drag_pos = pos2(target_x, mid_y);

        // Frame 2: press primary button on cursor A (t = 1.0)
        let _ = run_headless_frame(
            &ctx,
            egui::RawInput {
                screen_rect: Some(screen_rect),
                time: Some(0.05),
                events: vec![
                    egui::Event::PointerMoved(start_pos),
                    egui::Event::PointerButton {
                        pos: start_pos,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    render_oscilloscope_panel(
                        ui,
                        &mut state,
                        &store,
                        ProtocolKind::FireWater,
                        None,
                        false,
                        false,
                        &palette,
                    );
                });
            },
        );
        assert_eq!(state.dragging_cursor, Some(ActiveCursor::A));

        // Frame 3: drag cursor A to t = 2.5 and verify VLine, readout strip, and "A" tag align
        // within THIS EXACT FRAME (no 1-frame lag/tearing).
        let out_drag = run_headless_frame(
            &ctx,
            egui::RawInput {
                screen_rect: Some(screen_rect),
                time: Some(0.10),
                events: vec![egui::Event::PointerMoved(drag_pos)],
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    render_oscilloscope_panel(
                        ui,
                        &mut state,
                        &store,
                        ProtocolKind::FireWater,
                        None,
                        false,
                        false,
                        &palette,
                    );
                });
            },
        );

        assert!(
            (state.cursor_a_time - 2.5).abs() < 0.02,
            "expected cursor_a_time ~2.5, got {}",
            state.cursor_a_time
        );

        let texts = collect_text_shapes(&out_drag.shapes);
        assert!(
            texts.iter().any(|(_, s)| s.starts_with("A: t=2.5000s")),
            "readout strip must reflect updated cursor A (t=2.5000s) in the same drag frame; texts={texts:?}"
        );
        let tag_a_pos = texts
            .iter()
            .find(|(_, s)| s == "A")
            .map(|(p, _)| p.x)
            .expect("top cursor 'A' tag must be painted");
        assert!(
            (tag_a_pos - target_x).abs() < 12.0,
            "cursor 'A' tag X ({tag_a_pos:.1}) must align with dragged X ({target_x:.1}) in the same frame"
        );
        let vline_xs = collect_vertical_lines_with_color(&out_drag.shapes, palette.accent);
        assert!(
            vline_xs.iter().any(|&x| (x - target_x).abs() < 2.0),
            "cursor A VLine must be rendered at dragged X ({target_x:.1}) in the same frame; found xs={vline_xs:?}"
        );

        // Frame 4: release drag
        let _ = run_headless_frame(
            &ctx,
            egui::RawInput {
                screen_rect: Some(screen_rect),
                time: Some(0.15),
                events: vec![egui::Event::PointerButton {
                    pos: drag_pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                }],
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    render_oscilloscope_panel(
                        ui,
                        &mut state,
                        &store,
                        ProtocolKind::FireWater,
                        None,
                        false,
                        false,
                        &palette,
                    );
                });
            },
        );
        assert_eq!(state.dragging_cursor, None);

        // Frames 5-8: double-click empty plot area while paused/idle -> resets follow & y_auto_fit
        // AND requests immediate repaint (repaint_delay == ZERO).
        let empty_pos = pos2(prev_tf.position_from_point_x(0.5), mid_y);
        let mut last_out = None;
        for (idx, pressed) in [(0, true), (1, false), (2, true), (3, false)] {
            let out = run_headless_frame(
                &ctx,
                egui::RawInput {
                    screen_rect: Some(screen_rect),
                    time: Some(0.25 + idx as f64 * 0.03),
                    events: vec![
                        egui::Event::PointerMoved(empty_pos),
                        egui::Event::PointerButton {
                            pos: empty_pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        render_oscilloscope_panel(
                            ui,
                            &mut state,
                            &store,
                            ProtocolKind::FireWater,
                            None,
                            false,
                            false,
                            &palette,
                        );
                    });
                },
            );
            last_out = Some(out);
        }

        let out_dbl = last_out.expect("double click frame output");
        assert!(
            state.follow_latest,
            "double-click on plot must re-enable follow_latest"
        );
        assert!(
            state.y_auto_fit,
            "double-click on plot must re-enable y_auto_fit"
        );
        let root_vp = out_dbl
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .expect("root viewport output");
        assert_eq!(
            root_vp.repaint_delay,
            std::time::Duration::ZERO,
            "double-click reset must call request_repaint() so idle/paused UI updates immediately"
        );
    }

    #[test]
    fn test_normalized_overlay_between_samples_shares_anchor_range_with_cursor_snap() {
        let mut store = WaveformStore::new(64);
        store.push_sample(0, &[100.0]);
        store.push_sample(1_000_000_000, &[200.0]);

        // Confirm no samples lie strictly inside [0.2, 0.8] (where raw channel_min_max returns None)
        assert_eq!(store.channel_min_max(0, 0.2, 0.8), None);

        let mut state = OscilloscopeState::new();
        state.ensure_channels(1);
        state.normalized_overlay = true;
        state.follow_latest = false;
        state.x_bounds = (0.2, 0.8);
        state.cursor_a_time = 0.35;
        state.cursor_b_time = 0.65;
        state.set_cursors_enabled(true);

        let (pts, norm_range) = state.prepare_channel_points(&store, 0, 0.2, 0.8, 400);
        assert_eq!(
            norm_range,
            Some((100.0, 200.0)),
            "normalized range must fall back to boundary anchor points in raw_buf"
        );
        assert_eq!(pts.len(), 2);
        assert!((pts[0].x - 0.0).abs() < 1e-9 && (pts[0].y - 0.0).abs() < 1e-9);
        assert!((pts[1].x - 1.0).abs() < 1e-9 && (pts[1].y - 1.0).abs() < 1e-9);

        let m = measure_cursors(&store, 0, 0.35, 0.65).expect("must snap to boundary samples");
        assert!((m.delta_y - 100.0).abs() < 1e-9);

        let snap_a_y = cursor_snap_display_y(m.cursor_a.value, norm_range);
        let snap_b_y = cursor_snap_display_y(m.cursor_b.value, norm_range);
        assert!(
            (0.0..=1.0).contains(&snap_a_y) && (snap_a_y - pts[0].y).abs() < 1e-9,
            "cursor A snap marker must share polyline anchor range and lie in [0, 1], got {snap_a_y}"
        );
        assert!(
            (0.0..=1.0).contains(&snap_b_y) && (snap_b_y - pts[1].y).abs() < 1e-9,
            "cursor B snap marker must share polyline anchor range and lie in [0, 1], got {snap_b_y}"
        );

        // Also verify full headless render in this zoomed inter-sample normalized state
        let ctx = egui::Context::default();
        theme::install_fonts_and_theme(&ctx, ThemeMode::Light);
        let palette = ThemePalette::for_mode(ThemeMode::Light);
        let _ = run_headless_frame(
            &ctx,
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 500.0))),
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    render_oscilloscope_panel(
                        ui,
                        &mut state,
                        &store,
                        ProtocolKind::FireWater,
                        None,
                        false,
                        false,
                        &palette,
                    );
                });
            },
        );
    }

    #[test]
    fn test_oscilloscope_responsive_control_strip_and_empty_hints_never_break_mid_phrase() {
        let store = WaveformStore::new(64);
        // Simulate right-pane widths across 900px, 1280px, 1600px, and 1920px Workbench splits
        for (label, pane_width) in [
            ("split_900_right", 450.0_f32),
            ("split_1280_right", 640.0_f32),
            ("split_1600_right", 820.0_f32),
            ("split_1920_right", 1000.0_f32),
        ] {
            let ctx = egui::Context::default();
            theme::install_fonts_and_theme(&ctx, ThemeMode::Light);
            let palette = ThemePalette::for_mode(ThemeMode::Light);
            let mut state = OscilloscopeState::new();
            let mut probe = OscilloscopeLayoutProbe::default();
            let screen_rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(pane_width, 520.0));

            let _ = run_headless_frame(
                &ctx,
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
                            render_oscilloscope_panel_inner(
                                ui,
                                &mut state,
                                &store,
                                ProtocolKind::Raw,
                                None,
                                false,
                                false,
                                &palette,
                                Some(&mut probe),
                            );
                        });
                },
            );

            // Strictly assert against fixed `screen_rect` (never self-expanding CentralPanel rect)
            for (name, rect) in &probe.controls {
                assert!(
                    rect.left() >= screen_rect.left() - 0.5
                        && rect.right() <= screen_rect.right() + 0.5,
                    "{label}: control '{name}' overflowed screen_rect: rect={rect:?}, screen={screen_rect:?}"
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

            // Telemetry pill (`Raw 透传 · 0 点 / 0 通道`) must NEVER split across two text lines
            let tel_rect = probe.telemetry_rect.expect("telemetry rect recorded");
            assert!(
                tel_rect.height() <= 22.0,
                "{label}: telemetry label wrapped mid-phrase! rect={tel_rect:?}"
            );

            // Raw empty state must render three separate clean single-line protocol example hints
            // (FireWater, JustFloat, and CustomTemplate).
            assert_eq!(
                probe.empty_hint_rects.len(),
                3,
                "{label}: expected three separate Raw protocol example lines"
            );
            for (idx, hint_rect) in probe.empty_hint_rects.iter().enumerate() {
                assert!(
                    hint_rect.left() >= screen_rect.left() - 0.5
                        && hint_rect.right() <= screen_rect.right() + 0.5,
                    "{label}: empty hint line {idx} overflowed screen_rect! rect={hint_rect:?}, screen={screen_rect:?}"
                );
                assert!(
                    hint_rect.height() <= 22.0,
                    "{label}: empty hint line {idx} wrapped awkwardly! rect={hint_rect:?}"
                );
            }
        }
    }

    #[test]
    fn test_normalized_mode_preserves_gap_nan_break_and_ignores_nan_in_range() {
        let mut store = WaveformStore::new(128);
        store.push_sample_with_meta(
            1_000_000_000,
            &[10.0],
            baudcraft_core::TimeSource::DeviceSample,
            Some(12),
            Some(256),
            Some(12),
        );
        // Missing seq #13 -> gap break sentinel [1.15, NaN]
        store.push_sample_with_meta(
            1_300_000_000,
            &[30.0],
            baudcraft_core::TimeSource::DeviceSample,
            Some(14),
            Some(256),
            Some(14),
        );
        store.push_sample_with_meta(
            1_600_000_000,
            &[20.0],
            baudcraft_core::TimeSource::DeviceSample,
            Some(15),
            Some(256),
            Some(15),
        );

        let mut state = OscilloscopeState::new();
        state.ensure_channels(1);
        state.normalized_overlay = true;

        let (pts, norm_range) = state.prepare_channel_points(&store, 0, 0.5, 2.0, 200);
        assert_eq!(
            norm_range,
            Some((10.0, 30.0)),
            "normalized_range_from_points must ignore gap NaN sentinels"
        );
        assert_eq!(pts.len(), 4, "expected [10, NaN, 30, 20], got {pts:?}");
        assert!((pts[0].y - 0.0).abs() < 1e-9);
        assert!(
            pts[1].y.is_nan(),
            "normalized mode must preserve NaN break sentinel instead of mapping it to 0.5; got {:?}",
            pts[1]
        );
        assert!((pts[1].x - 1.15).abs() < 1e-9);
        assert!((pts[2].y - 1.0).abs() < 1e-9);
        assert!((pts[3].y - 0.5).abs() < 1e-9);
    }

    #[test]
    fn test_pick_clicked_sample_2d_selects_nearest_channel_across_multichannel_spike() {
        let mut store = WaveformStore::new(128);
        // Channel 0: nominal temperature (~24.6 °C); Channel 1: humidity (~58.5 %RH) with spike
        // to 99.0 %RH on seq #23 (frame_id = 23).
        for &(seq, temp, rh) in &[
            (21u64, 24.5, 58.4),
            (22u64, 24.5, 58.6),
            (23u64, 24.6, 99.0),
            (24u64, 24.6, 58.5),
        ] {
            let ts_ns = (seq - 20) * 150_000_000;
            store.push_sample_with_meta(
                ts_ns,
                &[temp, rh],
                TimeSource::HostRx,
                Some(seq),
                Some(256),
                Some(seq),
            );
        }

        let plot_frame = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 400.0));
        let bounds = PlotBounds::from_min_max([0.0, 0.0], [1.0, 110.0]);
        let tf = PlotTransform::new(plot_frame, bounds, [false, false]);
        let visible = [true, true];
        let no_norm = [None, None];

        // Click near (t_23 = 0.45s, 99.0 %RH) -> MUST pick channel 1 with frame_id = 23
        let spike_px = tf.position_from_point(&PlotPoint::new(0.45, 99.0)) + Vec2::new(4.0, -5.0);
        let (picked_ch, picked_sample) = pick_clicked_sample_2d(
            &store,
            &visible,
            &no_norm,
            &tf,
            spike_px,
            CLICK_PICK_RADIUS_PX,
        )
        .expect("expected 2D click pick on channel 1 spike");
        assert_eq!(picked_ch, 1);
        assert_eq!(picked_sample.frame_id, Some(23));
        assert_eq!(picked_sample.seq, Some(23));
        assert!((picked_sample.value - 99.0).abs() < 1e-9);

        // Click near (t_23 = 0.45s, 24.6 °C) -> MUST pick channel 0 with frame_id = 23
        let temp_px = tf.position_from_point(&PlotPoint::new(0.45, 24.6)) + Vec2::new(-3.0, 4.0);
        let (picked_ch0, picked_sample0) = pick_clicked_sample_2d(
            &store,
            &visible,
            &no_norm,
            &tf,
            temp_px,
            CLICK_PICK_RADIUS_PX,
        )
        .expect("expected 2D click pick on channel 0");
        assert_eq!(picked_ch0, 0);
        assert_eq!(picked_sample0.frame_id, Some(23));
        assert!((picked_sample0.value - 24.6).abs() < 1e-9);

        // Normalized mode: channel 0 in [24.5, 24.6] -> 1.0, channel 1 in [58.4, 99.0] -> 1.0 at #23,
        // while at #22 channel 0 is 0.0 and channel 1 is ~0.005; at #21 channel 0 is 0.0 and #24 ch0=1.0, ch1~0.0025.
        let norm_bounds =
            PlotBounds::from_min_max([0.0, NORMALIZED_Y_BOUNDS.0], [1.0, NORMALIZED_Y_BOUNDS.1]);
        let norm_tf = PlotTransform::new(plot_frame, norm_bounds, [false, false]);
        let norm_ranges = [Some((24.5, 24.6)), Some((58.4, 99.0))];
        // At t_24 = 0.60s: ch0 normalized = 1.0, ch1 normalized ~= 0.0025 -> click near y=0.0 picks ch1
        let norm_ch1_px = norm_tf.position_from_point(&PlotPoint::new(0.60, 0.01));
        let (norm_ch, norm_sample) = pick_clicked_sample_2d(
            &store,
            &visible,
            &norm_ranges,
            &norm_tf,
            norm_ch1_px,
            CLICK_PICK_RADIUS_PX,
        )
        .expect("expected normalized 2D click pick");
        assert_eq!(norm_ch, 1);
        assert_eq!(norm_sample.frame_id, Some(24));

        // Click outside data time range and beyond pick radius returns None
        let empty_margin_px = tf.position_from_point(&PlotPoint::new(0.95, 10.0));
        assert_eq!(
            pick_clicked_sample_2d(
                &store,
                &visible,
                &no_norm,
                &tf,
                empty_margin_px,
                CLICK_PICK_RADIUS_PX,
            ),
            None
        );
    }

    #[test]
    fn test_waveform_panel_headless_time_source_gap_markers_highlight_and_responsive_both_themes() {
        let mut store = WaveformStore::new(256);
        store.push_sample_with_meta(
            0,
            &[24.5, 58.4],
            TimeSource::DeviceSample,
            Some(12),
            Some(256),
            Some(12),
        );
        // Drop seq #13 -> gap #12 -> #14
        store.push_sample_with_meta(
            300_000_000,
            &[24.6, 99.0],
            TimeSource::DeviceSample,
            Some(14),
            Some(256),
            Some(14),
        );
        store.push_sample_with_meta(
            600_000_000,
            &[24.7, 58.8],
            TimeSource::DeviceSample,
            Some(15),
            Some(256),
            Some(15),
        );

        for mode in [ThemeMode::Light, ThemeMode::Dark] {
            let ctx = egui::Context::default();
            theme::install_fonts_and_theme(&ctx, mode);
            let palette = ThemePalette::for_mode(mode);
            let mut state = OscilloscopeState::new();
            state.set_channel_names(&["粮温".to_string(), "粮湿".to_string()]);
            state.follow_latest = false;
            state.x_bounds = (0.0, 1.0);
            state.set_cursors_enabled(true);
            state.cursor_a_time = 0.0;
            state.cursor_b_time = 0.3;

            let screen_rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 560.0));
            let hl_14 = HighlightedFrame {
                frame_id: 14,
                seq: Some(14),
                time_s: 0.3,
            };
            let out = run_headless_frame(
                &ctx,
                egui::RawInput {
                    screen_rect: Some(screen_rect),
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        let _ = render_oscilloscope_panel(
                            ui,
                            &mut state,
                            &store,
                            ProtocolKind::CustomTemplate,
                            Some(hl_14),
                            false,
                            false,
                            &palette,
                        );
                    });
                },
            );

            let texts = collect_text_shapes(&out.shapes);
            assert!(
                texts.iter().any(|(_, s)| s.contains("设备采样时间")),
                "{mode:?}: expected DeviceSample badge/axis label, got {texts:?}"
            );
            assert!(
                texts.iter().any(|(_, s)| s.contains("丢 1 帧")),
                "{mode:?}: expected frame-loss count badge, got {texts:?}"
            );
            assert!(
                texts.iter().any(|(_, s)| s.contains("🎯 帧 #14")),
                "{mode:?}: expected highlighted frame target badge, got {texts:?}"
            );
            assert!(
                texts.iter().any(|(_, s)| s.contains("⚠ -1 (#12→#14)")),
                "{mode:?}: expected top gap corner badge, got {texts:?}"
            );
            assert!(
                texts.iter().any(|(_, s)| s.contains("(#12)")),
                "{mode:?}: expected cursor A seq annotation (#12), got {texts:?}"
            );
            assert!(
                texts.iter().any(|(_, s)| s.contains("(#14)")),
                "{mode:?}: expected cursor B seq annotation (#14), got {texts:?}"
            );

            // Non-seq frame highlight (e.g. protocol without sequence field) must display `🎯 F#<id>`
            let hl_no_seq = HighlightedFrame {
                frame_id: 99,
                seq: None,
                time_s: 0.45,
            };
            let out_no_seq = run_headless_frame(
                &ctx,
                egui::RawInput {
                    screen_rect: Some(screen_rect),
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        let _ = render_oscilloscope_panel(
                            ui,
                            &mut state,
                            &store,
                            ProtocolKind::CustomTemplate,
                            Some(hl_no_seq),
                            false,
                            false,
                            &palette,
                        );
                    });
                },
            );
            let no_seq_texts = collect_text_shapes(&out_no_seq.shapes);
            assert!(
                no_seq_texts.iter().any(|(_, s)| s == "🎯 F#99"),
                "{mode:?}: frame without seq must render '🎯 F#99', got {no_seq_texts:?}"
            );

            // Responsive control strip with BOTH time-source and gap badges must stay zero-overlap
            // and strictly inside fixed screen_rect across narrow (430px) to wide (1280px) widths
            for (label, pane_width) in [
                ("narrow_430", 430.0_f32),
                ("split_580", 580.0_f32),
                ("mid_900", 900.0_f32),
                ("wide_1280", 1280.0_f32),
            ] {
                let mut probe = OscilloscopeLayoutProbe::default();
                let split_rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(pane_width, 520.0));
                let _ = run_headless_frame(
                    &ctx,
                    egui::RawInput {
                        screen_rect: Some(split_rect),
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
                                render_oscilloscope_panel_inner(
                                    ui,
                                    &mut state,
                                    &store,
                                    ProtocolKind::CustomTemplate,
                                    Some(hl_14),
                                    false,
                                    false,
                                    &palette,
                                    Some(&mut probe),
                                );
                            });
                    },
                );

                for (name, rect) in &probe.controls {
                    assert!(
                        rect.left() >= split_rect.left() - 0.5
                            && rect.right() <= split_rect.right() + 0.5,
                        "{mode:?} {label}: control '{name}' overflowed split_rect: rect={rect:?}, split={split_rect:?}"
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
            }
        }

        // Verify HostRx badge, normalized-mode rendering with gaps (zero NaN panic), and
        // MAX_VISIBLE_GAP_TAGS (8) cap when >8 gaps appear in one viewport.
        let mut dense_gaps_store = WaveformStore::new(256);
        for i in 0..13u64 {
            dense_gaps_store.push_sample_with_meta(
                i * 100_000_000,
                &[10.0 + (i as f64) * 5.0],
                TimeSource::HostRx,
                Some(i * 2 + 1), // jumps by 2 every sample -> 12 gaps of 1 frame each
                Some(256),
                Some(i + 1),
            );
        }
        assert_eq!(dense_gaps_store.total_missing_frames(), 12);

        let ctx = egui::Context::default();
        theme::install_fonts_and_theme(&ctx, ThemeMode::Light);
        let palette = ThemePalette::for_mode(ThemeMode::Light);
        let mut norm_state = OscilloscopeState::new();
        norm_state.follow_latest = false;
        norm_state.x_bounds = (0.0, 1.3);
        norm_state.normalized_overlay = true;
        let out = run_headless_frame(
            &ctx,
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1200.0, 560.0))),
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let _ = render_oscilloscope_panel(
                        ui,
                        &mut norm_state,
                        &dense_gaps_store,
                        ProtocolKind::CustomTemplate,
                        None,
                        false,
                        false,
                        &palette,
                    );
                });
            },
        );
        let texts = collect_text_shapes(&out.shapes);
        assert!(
            texts.iter().any(|(_, s)| s.contains("电脑接收时间")),
            "expected HostRx badge/axis label, got {texts:?}"
        );
        assert!(
            texts.iter().any(|(_, s)| s.contains("丢 12 帧")),
            "expected total missing count badge '丢 12 帧', got {texts:?}"
        );
        let gap_tag_count = texts
            .iter()
            .filter(|(_, s)| s.starts_with("⚠ -") && s.contains('→'))
            .count();
        assert!(
            gap_tag_count <= MAX_VISIBLE_GAP_TAGS,
            "visible gap tags must be capped at {MAX_VISIBLE_GAP_TAGS}, got {gap_tag_count}"
        );
    }

    #[test]
    fn test_blank_click_double_click_cursor_release_and_canvas_drag_never_emit_select_frame() {
        let mut store = WaveformStore::new(128);
        // Flat curve at y = 20.0 across t = 0.0..=1.0s (frame_id = 1..=11)
        for i in 0..=10u64 {
            store.push_sample_with_meta(
                i * 100_000_000,
                &[20.0],
                TimeSource::HostRx,
                Some(i + 1),
                Some(256),
                Some(i + 1),
            );
        }

        let ctx = egui::Context::default();
        theme::install_fonts_and_theme(&ctx, ThemeMode::Light);
        let palette = ThemePalette::for_mode(ThemeMode::Light);
        let mut state = OscilloscopeState::new();
        state.follow_latest = false;
        state.y_auto_fit = false;
        state.x_bounds = (0.0, 1.0);
        state.y_bounds = (0.0, 100.0);
        state.set_cursors_enabled(true);
        state.cursor_a_time = 0.3;
        state.cursor_b_time = 0.8;

        let screen_rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 560.0));
        let mut plot_id = None;

        // Warm up 2 frames so PlotMemory settles
        for idx in 0..2 {
            let _ = run_headless_frame(
                &ctx,
                egui::RawInput {
                    screen_rect: Some(screen_rect),
                    time: Some(idx as f64 * 0.016),
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        plot_id = Some(ui.make_persistent_id("baudcraft_oscilloscope_plot"));
                        let _ = render_oscilloscope_panel(
                            ui,
                            &mut state,
                            &store,
                            ProtocolKind::CustomTemplate,
                            None,
                            false,
                            false,
                            &palette,
                        );
                    });
                },
            );
        }

        let tf = PlotMemory::load(&ctx, plot_id.expect("plot id"))
            .expect("PlotMemory")
            .transform();

        // 1. Single click in blank canvas space at (t=0.5, y=85.0) — strictly inside time_bounds,
        //    but >> 36px away from the y=20.0 trace -> MUST emit 0 SelectFrame actions.
        let blank_pos = tf.position_from_point(&PlotPoint::new(0.5, 85.0));
        let curve_pos_at_05 = tf.position_from_point(&PlotPoint::new(0.5, 20.0));
        assert!(
            blank_pos.distance(curve_pos_at_05) > CLICK_PICK_RADIUS_PX * 2.0,
            "test setup must place blank click well outside 36px pick radius"
        );
        let mut actions = Vec::new();
        for (i, pressed) in [(0, true), (1, false)] {
            let _ = run_headless_frame(
                &ctx,
                egui::RawInput {
                    screen_rect: Some(screen_rect),
                    time: Some(0.10 + i as f64 * 0.02),
                    events: vec![
                        egui::Event::PointerMoved(blank_pos),
                        egui::Event::PointerButton {
                            pos: blank_pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        actions.extend(render_oscilloscope_panel(
                            ui,
                            &mut state,
                            &store,
                            ProtocolKind::CustomTemplate,
                            None,
                            false,
                            false,
                            &palette,
                        ));
                    });
                },
            );
        }
        assert!(
            actions.is_empty(),
            "single click in blank canvas area (>36px from curve) must emit 0 SelectFrame, got {actions:?}"
        );

        // 2. Click-and-release directly on Cursor A RIGHT AT the curve intersection (t=0.3, y=20.0)
        //    -> `was_dragging_cursor` guard MUST prevent SelectFrame leak-through on release!
        let cursor_a_on_curve = tf.position_from_point(&PlotPoint::new(0.3, 20.0));
        let mut cursor_actions = Vec::new();
        for (i, pressed) in [(0, true), (1, false)] {
            let _ = run_headless_frame(
                &ctx,
                egui::RawInput {
                    screen_rect: Some(screen_rect),
                    time: Some(0.30 + i as f64 * 0.02),
                    events: vec![
                        egui::Event::PointerMoved(cursor_a_on_curve),
                        egui::Event::PointerButton {
                            pos: cursor_a_on_curve,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        cursor_actions.extend(render_oscilloscope_panel(
                            ui,
                            &mut state,
                            &store,
                            ProtocolKind::CustomTemplate,
                            None,
                            false,
                            false,
                            &palette,
                        ));
                    });
                },
            );
        }
        assert!(
            cursor_actions.is_empty(),
            "cursor click/release over curve intersection must never leak SelectFrame, got {cursor_actions:?}"
        );

        // 3. Canvas pan starting on the curve at (t=0.5, y=20.0) and dragging 60px right -> 0 SelectFrame
        let drag_end = curve_pos_at_05 + Vec2::new(60.0, 0.0);
        let mut drag_actions = Vec::new();
        for (step, evs) in [
            (
                0,
                vec![
                    egui::Event::PointerMoved(curve_pos_at_05),
                    egui::Event::PointerButton {
                        pos: curve_pos_at_05,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            ),
            (1, vec![egui::Event::PointerMoved(drag_end)]),
            (
                2,
                vec![egui::Event::PointerButton {
                    pos: drag_end,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                }],
            ),
        ] {
            let _ = run_headless_frame(
                &ctx,
                egui::RawInput {
                    screen_rect: Some(screen_rect),
                    time: Some(0.50 + step as f64 * 0.02),
                    events: evs,
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        drag_actions.extend(render_oscilloscope_panel(
                            ui,
                            &mut state,
                            &store,
                            ProtocolKind::CustomTemplate,
                            None,
                            false,
                            false,
                            &palette,
                        ));
                    });
                },
            );
        }
        assert!(
            drag_actions.is_empty(),
            "canvas pan drag starting on curve must emit 0 SelectFrame, got {drag_actions:?}"
        );

        // 4. Right-click directly on curve -> 0 SelectFrame (primary button only)
        let mut rclick_actions = Vec::new();
        for (i, pressed) in [(0, true), (1, false)] {
            let _ = run_headless_frame(
                &ctx,
                egui::RawInput {
                    screen_rect: Some(screen_rect),
                    time: Some(0.70 + i as f64 * 0.02),
                    events: vec![
                        egui::Event::PointerMoved(curve_pos_at_05),
                        egui::Event::PointerButton {
                            pos: curve_pos_at_05,
                            button: egui::PointerButton::Secondary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        rclick_actions.extend(render_oscilloscope_panel(
                            ui,
                            &mut state,
                            &store,
                            ProtocolKind::CustomTemplate,
                            None,
                            false,
                            false,
                            &palette,
                        ));
                    });
                },
            );
        }
        assert!(
            rclick_actions.is_empty(),
            "secondary right-click on curve must emit 0 SelectFrame, got {rclick_actions:?}"
        );

        // 5. Double-click blank canvas to reset view -> restores follow_latest & y_auto_fit AND emits 0 SelectFrame
        let mut dbl_actions = Vec::new();
        for (i, pressed) in [(0, true), (1, false), (2, true), (3, false)] {
            let _ = run_headless_frame(
                &ctx,
                egui::RawInput {
                    screen_rect: Some(screen_rect),
                    time: Some(1.00 + i as f64 * 0.03),
                    events: vec![
                        egui::Event::PointerMoved(blank_pos),
                        egui::Event::PointerButton {
                            pos: blank_pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        dbl_actions.extend(render_oscilloscope_panel(
                            ui,
                            &mut state,
                            &store,
                            ProtocolKind::CustomTemplate,
                            None,
                            false,
                            false,
                            &palette,
                        ));
                    });
                },
            );
        }
        assert!(
            state.follow_latest,
            "double-click blank area must reset follow_latest"
        );
        assert!(
            state.y_auto_fit,
            "double-click blank area must reset y_auto_fit"
        );
        assert!(
            dbl_actions.is_empty(),
            "double-click blank area reset must emit 0 SelectFrame, got {dbl_actions:?}"
        );
    }

    #[test]
    fn test_empty_state_in_simulator_mode_renders_direct_sim_controls_in_both_themes() {
        let store = WaveformStore::new(64);
        for mode in [ThemeMode::Light, ThemeMode::Dark] {
            for pane_width in [450.0_f32, 640.0_f32, 900.0_f32] {
                let ctx = egui::Context::default();
                theme::install_fonts_and_theme(&ctx, mode);
                let palette = ThemePalette::for_mode(mode);
                let mut state = OscilloscopeState::new();
                let mut probe = OscilloscopeLayoutProbe::default();
                let screen_rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(pane_width, 460.0));

                let out = run_headless_frame(
                    &ctx,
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
                                let _ = render_oscilloscope_panel_inner(
                                    ui,
                                    &mut state,
                                    &store,
                                    ProtocolKind::CustomTemplate,
                                    None,
                                    true,
                                    false,
                                    &palette,
                                    Some(&mut probe),
                                );
                            });
                    },
                );

                let texts = collect_text_shapes(&out.shapes);
                assert!(
                    texts.iter().any(|(_, s)| s.contains("启动连续仿真")),
                    "{mode:?} w={pane_width}: expected direct start-stream CTA in simulator mode, got {texts:?}"
                );
                assert!(
                    texts.iter().any(|(_, s)| s == "发送 1 帧"),
                    "{mode:?} w={pane_width}: expected direct single-frame CTA in simulator mode, got {texts:?}"
                );
                assert!(
                    !texts.iter().any(|(_, s)| s == "打开模拟串口"),
                    "{mode:?} w={pane_width}: must NOT show redundant '打开模拟串口' while already in simulator mode, got {texts:?}"
                );

                for (name, rect) in &probe.controls {
                    assert!(
                        rect.left() >= screen_rect.left() - 0.5
                            && rect.right() <= screen_rect.right() + 0.5
                            && rect.bottom() <= screen_rect.bottom() + 0.5,
                        "{mode:?} w={pane_width}: control '{name}' overflowed screen_rect: rect={rect:?}, screen={screen_rect:?}"
                    );
                }
                for i in 0..probe.controls.len() {
                    for j in (i + 1)..probe.controls.len() {
                        let (na, ra) = probe.controls[i];
                        let (nb, rb) = probe.controls[j];
                        assert!(
                            !ra.intersects(rb),
                            "{mode:?} w={pane_width}: '{na}' ({ra:?}) overlaps '{nb}' ({rb:?})"
                        );
                    }
                }

                // Verify simulator empty-state CTA button group is horizontally centered
                let stream_rect = probe
                    .controls
                    .iter()
                    .find(|(n, _)| *n == "start_sim_stream_cta")
                    .expect("start_sim_stream_cta rect recorded")
                    .1;
                let inject_rect = probe
                    .controls
                    .iter()
                    .find(|(n, _)| *n == "inject_one_sim_frame_cta")
                    .expect("inject_one_sim_frame_cta rect recorded")
                    .1;
                let group_center_x = (stream_rect.left() + inject_rect.right()) * 0.5;
                assert!(
                    (group_center_x - screen_rect.center().x).abs() <= 16.0,
                    "{mode:?} w={pane_width}: simulator empty-state CTA buttons must be horizontally centered (group_center_x={group_center_x:.1}, screen_center_x={:.1})",
                    screen_rect.center().x
                );

                // Verify clicking the rendered buttons emits StartSimulatorStream & InjectOneSimFrame
                let stream_pos = stream_rect.center();
                let inject_pos = inject_rect.center();

                let mut click_stream_actions = Vec::new();
                for (step, pressed) in [(0, true), (1, false)] {
                    let _ = run_headless_frame(
                        &ctx,
                        egui::RawInput {
                            screen_rect: Some(screen_rect),
                            time: Some(0.10 + step as f64 * 0.02),
                            events: vec![
                                egui::Event::PointerMoved(stream_pos),
                                egui::Event::PointerButton {
                                    pos: stream_pos,
                                    button: egui::PointerButton::Primary,
                                    pressed,
                                    modifiers: egui::Modifiers::NONE,
                                },
                            ],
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
                                    click_stream_actions.extend(render_oscilloscope_panel(
                                        ui,
                                        &mut state,
                                        &store,
                                        ProtocolKind::CustomTemplate,
                                        None,
                                        true,
                                        false,
                                        &palette,
                                    ));
                                });
                        },
                    );
                }
                assert_eq!(
                    click_stream_actions,
                    vec![OscilloscopeAction::StartSimulatorStream],
                    "{mode:?} w={pane_width}: clicking ▶ 启动连续仿真 must emit StartSimulatorStream"
                );

                let mut click_inject_actions = Vec::new();
                for (step, pressed) in [(0, true), (1, false)] {
                    let _ = run_headless_frame(
                        &ctx,
                        egui::RawInput {
                            screen_rect: Some(screen_rect),
                            time: Some(0.20 + step as f64 * 0.02),
                            events: vec![
                                egui::Event::PointerMoved(inject_pos),
                                egui::Event::PointerButton {
                                    pos: inject_pos,
                                    button: egui::PointerButton::Primary,
                                    pressed,
                                    modifiers: egui::Modifiers::NONE,
                                },
                            ],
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
                                    click_inject_actions.extend(render_oscilloscope_panel(
                                        ui,
                                        &mut state,
                                        &store,
                                        ProtocolKind::CustomTemplate,
                                        None,
                                        true,
                                        false,
                                        &palette,
                                    ));
                                });
                        },
                    );
                }
                assert_eq!(
                    click_inject_actions,
                    vec![OscilloscopeAction::InjectOneSimFrame],
                    "{mode:?} w={pane_width}: clicking 发送 1 帧 must emit InjectOneSimFrame"
                );
            }
        }
    }
}
