//! Dual Light/Dark design system (Apple/Linear aesthetic), Windows system CJK font probing,
//! and FontAtlas garble protection guard.

use std::borrow::Cow;
use std::fmt;
use std::fs;
use std::io::{self, Read as _};
use std::path::Path;
use std::sync::Arc;

use egui::{
    Color32, CornerRadius, FontData, FontDefinitions, FontFamily, Margin, Shadow, Stroke, Vec2,
};
use serde::{Deserialize, Serialize};

/// Active visual theme mode for the BaudCraft workbench.
///
/// Defaults to [`ThemeMode::Light`] (clean Apple/Linear minimalist white).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash, Serialize, Deserialize)]
pub enum ThemeMode {
    #[default]
    Light,
    Dark,
}

impl ThemeMode {
    /// Returns the opposite theme mode for one-click toggling.
    #[must_use]
    pub const fn toggled(self) -> Self {
        match self {
            Self::Light => Self::Dark,
            Self::Dark => Self::Light,
        }
    }

    /// Returns `true` when dark theme is active.
    #[must_use]
    pub const fn is_dark(self) -> bool {
        matches!(self, Self::Dark)
    }

    /// Converts into `egui::Theme`.
    #[must_use]
    pub const fn to_egui_theme(self) -> egui::Theme {
        match self {
            Self::Light => egui::Theme::Light,
            Self::Dark => egui::Theme::Dark,
        }
    }

    /// Converts into `egui::SystemTheme` for `ViewportCommand::SetTheme`.
    #[must_use]
    pub const fn to_system_theme(self) -> egui::SystemTheme {
        match self {
            Self::Light => egui::SystemTheme::Light,
            Self::Dark => egui::SystemTheme::Dark,
        }
    }

    /// Concise top-toolbar toggle button label reflecting the active mode.
    #[must_use]
    pub const fn toggle_button_label(self) -> &'static str {
        match self {
            Self::Light => "☀ 浅色",
            Self::Dark => "🌙 深色",
        }
    }

    /// Hover tooltip explaining the one-click theme switch action.
    #[must_use]
    pub const fn toggle_hover_text(self) -> &'static str {
        match self {
            Self::Light => "当前：白色简约主题 — 点击切换为深邃暗黑",
            Self::Dark => "当前：深邃暗黑主题 — 点击切换为白色简约",
        }
    }
}

/// Complete semantic color palette for a [`ThemeMode`], including 8 high-contrast waveform channel
/// colors shared across all workbench panels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThemePalette {
    pub bg_base: Color32,
    pub bg_panel: Color32,
    pub bg_elevated: Color32,
    pub bg_hovered: Color32,
    pub border: Color32,
    pub accent: Color32,
    pub accent_fg: Color32,
    pub rx_green: Color32,
    pub tx_amber: Color32,
    pub alert_red: Color32,
    pub text_primary: Color32,
    pub text_muted: Color32,
    pub selection_bg: Color32,
    pub titlebar_bg: Color32,
    pub titlebar_text: Color32,
    pub channel_colors: [Color32; 8],
}

/// Minimalist Light palette (Apple / Linear inspired).
pub const LIGHT_PALETTE: ThemePalette = ThemePalette {
    bg_base: Color32::from_rgb(0xF6, 0xF8, 0xFA),
    bg_panel: Color32::from_rgb(0xFF, 0xFF, 0xFF),
    bg_elevated: Color32::from_rgb(0xF1, 0xF5, 0xF9),
    bg_hovered: Color32::from_rgb(0xE2, 0xE8, 0xF0),
    border: Color32::from_rgb(0xE2, 0xE8, 0xF0),
    accent: Color32::from_rgb(0x02, 0x84, 0xC7),
    accent_fg: Color32::from_rgb(0xFF, 0xFF, 0xFF),
    rx_green: Color32::from_rgb(0x16, 0xA3, 0x4A),
    tx_amber: Color32::from_rgb(0xD9, 0x77, 0x06),
    alert_red: Color32::from_rgb(0xDC, 0x26, 0x26),
    text_primary: Color32::from_rgb(0x0F, 0x17, 0x2A),
    text_muted: Color32::from_rgb(0x64, 0x74, 0x8B),
    selection_bg: Color32::from_rgb(0xDB, 0xEA, 0xFE),
    titlebar_bg: Color32::from_rgb(0xFF, 0xFF, 0xFF),
    titlebar_text: Color32::from_rgb(0x0F, 0x17, 0x2A),
    channel_colors: [
        Color32::from_rgb(0x02, 0x84, 0xC7), // Cobalt Blue
        Color32::from_rgb(0x16, 0xA3, 0x4A), // Emerald Green
        Color32::from_rgb(0xEA, 0x58, 0x0C), // Warm Orange
        Color32::from_rgb(0xDB, 0x27, 0x77), // Magenta Rose
        Color32::from_rgb(0x7C, 0x3A, 0xED), // Violet Purple
        Color32::from_rgb(0x0D, 0x94, 0x88), // Teal Cyan
        Color32::from_rgb(0xDC, 0x26, 0x26), // Brick Red
        Color32::from_rgb(0x4F, 0x46, 0xE5), // Indigo
    ],
};

/// Refined Deep Modern Dark palette (Linear / GitHub Dark inspired).
pub const DARK_PALETTE: ThemePalette = ThemePalette {
    bg_base: Color32::from_rgb(0x0F, 0x11, 0x17),
    bg_panel: Color32::from_rgb(0x16, 0x1A, 0x23),
    bg_elevated: Color32::from_rgb(0x1E, 0x24, 0x30),
    bg_hovered: Color32::from_rgb(0x28, 0x30, 0x40),
    border: Color32::from_rgb(0x2B, 0x33, 0x44),
    accent: Color32::from_rgb(0x38, 0xBD, 0xF8),
    accent_fg: Color32::from_rgb(0x08, 0x2F, 0x49),
    rx_green: Color32::from_rgb(0x22, 0xC5, 0x5E),
    tx_amber: Color32::from_rgb(0xF5, 0x9E, 0x0B),
    alert_red: Color32::from_rgb(0xF4, 0x3F, 0x5E),
    text_primary: Color32::from_rgb(0xF1, 0xF5, 0xF9),
    text_muted: Color32::from_rgb(0x94, 0xA3, 0xB8),
    selection_bg: Color32::from_rgb(0x0C, 0x4A, 0x6E),
    titlebar_bg: Color32::from_rgb(0x16, 0x1A, 0x23),
    titlebar_text: Color32::from_rgb(0xF1, 0xF5, 0xF9),
    channel_colors: [
        Color32::from_rgb(0x38, 0xBD, 0xF8), // Sky Cyan
        Color32::from_rgb(0x4A, 0xDE, 0x80), // Luminous Emerald
        Color32::from_rgb(0xFB, 0x92, 0x3C), // Warm Amber
        Color32::from_rgb(0xF4, 0x72, 0xB6), // Soft Rose
        Color32::from_rgb(0xA7, 0x8B, 0xFA), // Lavender Violet
        Color32::from_rgb(0x2D, 0xD4, 0xBF), // Aqua Teal
        Color32::from_rgb(0xFB, 0x71, 0x85), // Coral Red
        Color32::from_rgb(0x81, 0x8C, 0xF8), // Periwinkle Indigo
    ],
};

impl ThemePalette {
    /// Returns the semantic color palette for `mode`.
    #[must_use]
    pub const fn for_mode(mode: ThemeMode) -> Self {
        match mode {
            ThemeMode::Light => LIGHT_PALETTE,
            ThemeMode::Dark => DARK_PALETTE,
        }
    }

    /// Returns `true` when this palette represents a dark surface.
    #[must_use]
    pub const fn is_dark(&self) -> bool {
        self.bg_base.r() < 128
    }

    /// Surface fill for text input fields and recessed code/terminal editors.
    #[must_use]
    pub const fn input_bg(&self) -> Color32 {
        if self.is_dark() {
            self.bg_base
        } else {
            self.bg_panel
        }
    }

    /// Soft tinted surface fill for error notices and danger-outline action buttons.
    #[must_use]
    pub const fn error_surface_bg(&self) -> Color32 {
        if self.is_dark() {
            Color32::from_rgb(0x2D, 0x14, 0x1C)
        } else {
            Color32::from_rgb(0xFE, 0xF2, 0xF2)
        }
    }

    /// Soft tinted surface fill for warning notices and connecting indicators.
    #[must_use]
    pub const fn warning_surface_bg(&self) -> Color32 {
        if self.is_dark() {
            Color32::from_rgb(0x2B, 0x21, 0x12)
        } else {
            Color32::from_rgb(0xFF, 0xFB, 0xEB)
        }
    }

    /// Soft tinted surface fill for informational notices.
    #[must_use]
    pub const fn info_surface_bg(&self) -> Color32 {
        if self.is_dark() {
            Color32::from_rgb(0x13, 0x23, 0x33)
        } else {
            Color32::from_rgb(0xF0, 0xF9, 0xFF)
        }
    }

    /// Soft tinted surface fill for verified/passing badges and checksum chips.
    #[must_use]
    pub const fn success_surface_bg(&self) -> Color32 {
        if self.is_dark() {
            Color32::from_rgb(0x11, 0x2B, 0x1E)
        } else {
            Color32::from_rgb(0xF0, 0xFD, 0xF4)
        }
    }

    /// High-contrast foreground text color for amber warning/connecting surfaces.
    #[must_use]
    pub const fn warning_text_fg(&self) -> Color32 {
        if self.is_dark() {
            self.tx_amber
        } else {
            Color32::from_rgb(0x92, 0x40, 0x0E)
        }
    }
}

/// Base spatial grid unit in logical points (8pt grid system).
pub const GRID_UNIT: f32 = 8.0;
/// Refined rounded corner radius for buttons, inputs, and badges (6pt).
pub const CORNER_RADIUS: u8 = 6;
/// Elevated panel / popup / card corner radius (8pt).
pub const PANEL_CORNER_RADIUS: u8 = 8;

/// Registered font key for the runtime-probed system CJK fallback font.
pub const CJK_FALLBACK_FONT_NAME: &str = "baudcraft_cjk_fallback";
/// Defensive upper limit for a single system font file (64 MiB).
pub const MAX_FONT_FILE_BYTES: u64 = 64 * 1024 * 1024;
/// Replacement glyph used when circuit-breaking garbled or disallowed code points.
pub const GARBLE_FALLBACK_CHAR: char = '·';

/// Candidate system font file and TrueType collection face index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FontCandidate {
    pub path: &'static str,
    pub index: u32,
}

/// Ordered Windows system CJK font fallback chain (zero bundled CJK font bytes).
pub const WINDOWS_CJK_FONT_CANDIDATES: &[FontCandidate] = &[
    FontCandidate {
        path: r"C:\Windows\Fonts\msyh.ttc",
        index: 0,
    },
    FontCandidate {
        path: r"C:\Windows\Fonts\simhei.ttf",
        index: 0,
    },
    FontCandidate {
        path: r"C:\Windows\Fonts\simsun.ttc",
        index: 0,
    },
];

/// Structured failure reason when probing a single candidate font file.
#[derive(Debug)]
enum FontLoadError {
    NotFound,
    NotRegularFile,
    Empty,
    ExceedsLimit { len: u64, max: u64 },
    InvalidFontHeader(String),
    Io(io::Error),
}

impl fmt::Display for FontLoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => f.write_str("font file not found"),
            Self::NotRegularFile => f.write_str("path is not a regular file"),
            Self::Empty => f.write_str("font file is empty (0 bytes)"),
            Self::ExceedsLimit { len, max } => {
                write!(f, "font file size {len} bytes exceeds limit of {max} bytes")
            }
            Self::InvalidFontHeader(reason) => {
                write!(f, "invalid SFNT/TTC font header: {reason}")
            }
            Self::Io(err) => write!(f, "I/O error reading font file: {err}"),
        }
    }
}

impl std::error::Error for FontLoadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

/// Probes `candidates` in order and loads the first readable, non-empty, size-bounded,
/// header-valid SFNT/TTC font file.
///
/// Missing files are silently skipped as normal probe misses; directories, permission errors,
/// empty/oversized files, corrupt headers, and out-of-bounds TTC face indices log diagnostic
/// warnings to stderr and continue probing the remaining candidates without panicking.
pub fn load_first_available_cjk_font(candidates: &[FontCandidate]) -> Option<FontData> {
    load_first_available_cjk_font_with_limit(candidates, MAX_FONT_FILE_BYTES)
}

fn load_first_available_cjk_font_with_limit(
    candidates: &[FontCandidate],
    max_bytes: u64,
) -> Option<FontData> {
    load_first_available_from_iter(
        candidates.iter().map(|c| (Path::new(c.path), c.index)),
        max_bytes,
    )
}

fn load_first_available_from_iter<'a, I>(candidates: I, max_bytes: u64) -> Option<FontData>
where
    I: IntoIterator<Item = (&'a Path, u32)>,
{
    for (path, index) in candidates {
        match try_load_font_file(path, index, max_bytes) {
            Ok(font_data) => return Some(font_data),
            Err(FontLoadError::NotFound) => continue,
            Err(err) => {
                eprintln!(
                    "[baudcraft-app][theme] Skipping CJK font candidate '{}' (face index {}): {}",
                    path.display(),
                    index,
                    err
                );
            }
        }
    }
    None
}

fn classify_io_error(err: io::Error) -> FontLoadError {
    if err.kind() == io::ErrorKind::NotFound {
        FontLoadError::NotFound
    } else {
        FontLoadError::Io(err)
    }
}

fn validate_sfnt_or_ttc_header(bytes: &[u8], index: u32) -> Result<(), FontLoadError> {
    if bytes.len() < 4 {
        return Err(FontLoadError::InvalidFontHeader(format!(
            "file too short ({} bytes, need at least 4-byte SFNT/TTC tag)",
            bytes.len()
        )));
    }

    match &bytes[..4] {
        b"\x00\x01\x00\x00" | b"OTTO" | b"true" => {
            if index != 0 {
                return Err(FontLoadError::InvalidFontHeader(format!(
                    "single-face SFNT font does not support face index {index} (expected 0)"
                )));
            }
            Ok(())
        }
        b"ttcf" => {
            if bytes.len() < 12 {
                return Err(FontLoadError::InvalidFontHeader(format!(
                    "truncated TTC header ({} bytes, need at least 12)",
                    bytes.len()
                )));
            }
            let num_fonts = u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
            if index >= num_fonts {
                return Err(FontLoadError::InvalidFontHeader(format!(
                    "TTC face index {index} out of bounds (numFonts = {num_fonts})"
                )));
            }
            Ok(())
        }
        tag => Err(FontLoadError::InvalidFontHeader(format!(
            "unrecognized magic tag {tag:02X?}"
        ))),
    }
}

fn try_load_font_file(path: &Path, index: u32, max_bytes: u64) -> Result<FontData, FontLoadError> {
    let path_meta = fs::metadata(path).map_err(classify_io_error)?;
    if !path_meta.is_file() {
        return Err(FontLoadError::NotRegularFile);
    }

    let file = fs::File::open(path).map_err(classify_io_error)?;
    let metadata = file.metadata().map_err(FontLoadError::Io)?;
    if !metadata.is_file() {
        return Err(FontLoadError::NotRegularFile);
    }

    let file_len = metadata.len();
    if file_len == 0 {
        return Err(FontLoadError::Empty);
    }
    if file_len > max_bytes {
        return Err(FontLoadError::ExceedsLimit {
            len: file_len,
            max: max_bytes,
        });
    }

    let capacity = usize::try_from(file_len).map_err(|_| FontLoadError::ExceedsLimit {
        len: file_len,
        max: max_bytes,
    })?;
    let mut bytes = Vec::with_capacity(capacity);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(FontLoadError::Io)?;

    if bytes.is_empty() {
        return Err(FontLoadError::Empty);
    }
    let read_len = bytes.len() as u64;
    if read_len > max_bytes {
        return Err(FontLoadError::ExceedsLimit {
            len: read_len,
            max: max_bytes,
        });
    }

    validate_sfnt_or_ttc_header(&bytes, index)?;

    let mut font_data = FontData::from_owned(bytes);
    font_data.index = index;
    Ok(font_data)
}

/// Builds `egui::FontDefinitions` keeping built-in English monospace primary for strict Hex
/// column alignment, appending the probed system CJK font at the tail of `Monospace` and
/// `Proportional`.
pub fn build_font_definitions(candidates: &[FontCandidate]) -> FontDefinitions {
    let mut fonts = FontDefinitions::default();

    if let Some(cjk_font) = load_first_available_cjk_font(candidates) {
        fonts
            .font_data
            .insert(CJK_FALLBACK_FONT_NAME.to_owned(), Arc::new(cjk_font));

        fonts
            .families
            .entry(FontFamily::Monospace)
            .or_default()
            .push(CJK_FALLBACK_FONT_NAME.to_owned());

        fonts
            .families
            .entry(FontFamily::Proportional)
            .or_default()
            .push(CJK_FALLBACK_FONT_NAME.to_owned());
    } else {
        eprintln!(
            "[baudcraft-app][theme] No usable system CJK font found across {} candidate(s); degrading to built-in Latin fonts only.",
            candidates.len()
        );
    }

    fonts
}

/// Constructs refined [`egui::Visuals`] for the specified [`ThemeMode`].
#[must_use]
pub fn visuals_for_mode(mode: ThemeMode) -> egui::Visuals {
    let palette = ThemePalette::for_mode(mode);
    let mut visuals = if mode.is_dark() {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    };

    let control_radius = CornerRadius::same(CORNER_RADIUS);
    let panel_radius = CornerRadius::same(PANEL_CORNER_RADIUS);

    visuals.dark_mode = mode.is_dark();
    visuals.extreme_bg_color = palette.input_bg();
    visuals.faint_bg_color = palette.bg_elevated;
    visuals.panel_fill = palette.bg_panel;
    visuals.window_fill = palette.bg_panel;
    visuals.text_edit_bg_color = Some(palette.input_bg());
    visuals.weak_text_color = Some(palette.text_muted);
    visuals.window_stroke = Stroke::new(1.0, palette.border);
    visuals.window_corner_radius = panel_radius;
    visuals.menu_corner_radius = panel_radius;
    visuals.window_shadow = Shadow {
        offset: [0, 4],
        blur: 14,
        spread: 0,
        color: if mode.is_dark() {
            Color32::from_black_alpha(96)
        } else {
            Color32::from_black_alpha(18)
        },
    };
    visuals.popup_shadow = Shadow {
        offset: [0, 4],
        blur: 12,
        spread: 0,
        color: if mode.is_dark() {
            Color32::from_black_alpha(88)
        } else {
            Color32::from_black_alpha(16)
        },
    };
    visuals.hyperlink_color = palette.accent;
    visuals.warn_fg_color = palette.tx_amber;
    visuals.error_fg_color = palette.alert_red;

    visuals.selection.bg_fill = palette.selection_bg;
    visuals.selection.stroke = Stroke::new(1.0, palette.accent);
    visuals.text_cursor.stroke = Stroke::new(2.0, palette.accent);

    visuals.widgets.noninteractive.bg_fill = palette.bg_panel;
    visuals.widgets.noninteractive.weak_bg_fill = palette.bg_panel;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, palette.border);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, palette.text_primary);
    visuals.widgets.noninteractive.corner_radius = control_radius;

    visuals.widgets.inactive.bg_fill = palette.bg_elevated;
    visuals.widgets.inactive.weak_bg_fill = palette.bg_elevated;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, palette.border);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, palette.text_primary);
    visuals.widgets.inactive.corner_radius = control_radius;

    visuals.widgets.hovered.bg_fill = palette.bg_hovered;
    visuals.widgets.hovered.weak_bg_fill = palette.bg_hovered;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, palette.accent);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.25, palette.text_primary);
    visuals.widgets.hovered.corner_radius = control_radius;

    visuals.widgets.active.bg_fill = palette.selection_bg;
    visuals.widgets.active.weak_bg_fill = palette.selection_bg;
    visuals.widgets.active.bg_stroke = Stroke::new(1.0, palette.accent);
    visuals.widgets.active.fg_stroke = Stroke::new(1.25, palette.text_primary);
    visuals.widgets.active.corner_radius = control_radius;

    visuals.widgets.open.bg_fill = palette.bg_elevated;
    visuals.widgets.open.weak_bg_fill = palette.bg_elevated;
    visuals.widgets.open.bg_stroke = Stroke::new(1.0, palette.accent);
    visuals.widgets.open.fg_stroke = Stroke::new(1.0, palette.text_primary);
    visuals.widgets.open.corner_radius = control_radius;

    visuals
}

/// Constructs the [`egui::Style`] for `mode` following the airy 8pt spatial grid.
#[must_use]
pub fn style_for_mode(mode: ThemeMode) -> egui::Style {
    let mut style = egui::Style {
        visuals: visuals_for_mode(mode),
        ..egui::Style::default()
    };

    let grid_i8 = GRID_UNIT as i8;
    style.spacing.item_spacing = Vec2::splat(GRID_UNIT);
    style.spacing.window_margin = Margin::same(grid_i8);
    style.spacing.menu_margin = Margin::same(grid_i8);
    style.spacing.button_padding = Vec2::new(12.0, 6.0);
    style.spacing.indent = GRID_UNIT * 2.0;
    style.spacing.interact_size = Vec2::new(GRID_UNIT * 5.0, 28.0);
    style.spacing.icon_spacing = 6.0;
    style.spacing.combo_height = 240.0;

    style
}

/// Applies both Light and Dark styles to `ctx` and activates `mode` explicitly
/// (never deferring to `ThemePreference::System`, preventing OS/app theme mismatch).
pub fn apply_theme(ctx: &egui::Context, mode: ThemeMode) {
    ctx.set_style_of(egui::Theme::Light, style_for_mode(ThemeMode::Light));
    ctx.set_style_of(egui::Theme::Dark, style_for_mode(ThemeMode::Dark));
    ctx.options_mut(|opt| {
        opt.fallback_theme = egui::Theme::Light;
        opt.theme_preference = mode.to_egui_theme().into();
        opt.sync_window_theme = true;
    });
}

/// Installs the runtime-probed Windows CJK fallback fonts and applies `mode` into `ctx`.
pub fn install_fonts_and_theme(ctx: &egui::Context, mode: ThemeMode) {
    ctx.set_fonts(build_font_definitions(WINDOWS_CJK_FONT_CANDIDATES));
    apply_theme(ctx, mode);
}

/// Convenience entry point for `eframe::run_native` creation callbacks.
pub fn install_from_creation_context(cc: &eframe::CreationContext<'_>, mode: ThemeMode) {
    install_fonts_and_theme(&cc.egui_ctx, mode);
}

/// Constructs an [`egui_dock::Style`] aligned with `mode`'s palette, subtle hairlines, and 8pt grid.
#[must_use]
pub fn dock_style_for_mode(style: &egui::Style, mode: ThemeMode) -> egui_dock::Style {
    let palette = ThemePalette::for_mode(mode);
    let mut dock = egui_dock::Style::from_egui(style);

    dock.main_surface_border_stroke = Stroke::new(1.0, palette.border);
    dock.main_surface_border_rounding = CornerRadius::same(PANEL_CORNER_RADIUS);

    dock.separator.width = 1.0;
    dock.separator.color_idle = palette.border;
    dock.separator.color_hovered = palette.accent;
    dock.separator.color_dragged = palette.accent;

    dock.tab_bar.bg_fill = palette.bg_base;
    dock.tab_bar.hline_color = palette.border;
    dock.tab_bar.height = 32.0;
    dock.tab_bar.corner_radius = CornerRadius {
        nw: PANEL_CORNER_RADIUS,
        ne: PANEL_CORNER_RADIUS,
        sw: 0,
        se: 0,
    };

    dock.tab.active.bg_fill = palette.bg_panel;
    dock.tab.active.outline_color = palette.border;
    dock.tab.active.text_color = palette.text_primary;

    dock.tab.focused.bg_fill = palette.bg_panel;
    dock.tab.focused.outline_color = palette.accent;
    dock.tab.focused.text_color = palette.accent;

    dock.tab.inactive.bg_fill = palette.bg_base;
    dock.tab.inactive.outline_color = Color32::TRANSPARENT;
    dock.tab.inactive.text_color = palette.text_muted;

    dock.tab.hovered.bg_fill = palette.bg_hovered;
    dock.tab.hovered.outline_color = palette.border;
    dock.tab.hovered.text_color = palette.text_primary;

    dock.tab.tab_body.bg_fill = palette.bg_panel;
    dock.tab.tab_body.stroke = Stroke::new(1.0, palette.border);
    dock.tab.tab_body.corner_radius = CornerRadius {
        nw: 0,
        ne: 0,
        sw: PANEL_CORNER_RADIUS,
        se: PANEL_CORNER_RADIUS,
    };
    dock.tab.tab_body.inner_margin = Margin::same(10);

    dock
}

/// Sanitizes a single log line before rendering to protect `egui`'s GPU `FontAtlas` texture from
/// glyph exhaustion during baud-rate mismatches or binary bursts.
///
/// - **Zero-allocation fast path**: Clean ASCII and standard Chinese log lines (including common
///   CJK punctuation and `U+4E00..=U+9FA5`) return `Cow::Borrowed(line)`.
/// - **High-density replacement circuit breaker**: When `U+FFFD` strictly exceeds 20% of characters
///   (`replacement_count * 5 > total_chars`), only printable ASCII (`0x20..=0x7E`) and `\t` pass
///   through; all other characters are mapped to `'·'`.
/// - **Disallowed glyph filter**: Private-use areas, CJK compatibility / rare extension tails
///   (`> U+9FA5`), non-tab control characters, and bidi/invisible format controls are mapped to
///   `'·'` while preserving valid ASCII and common Chinese text.
pub fn sanitize_for_font_atlas(line: &str) -> Cow<'_, str> {
    let mut total_chars: usize = 0;
    let mut replacement_chars: usize = 0;
    let mut has_disallowed_char = false;

    for ch in line.chars() {
        total_chars += 1;
        if ch == '\u{FFFD}' {
            replacement_chars += 1;
        } else if !is_safe_normal_char(ch) {
            has_disallowed_char = true;
        }
    }

    let dense_replacement = replacement_chars.saturating_mul(5) > total_chars;
    if !dense_replacement && !has_disallowed_char {
        return Cow::Borrowed(line);
    }

    let mut sanitized = String::with_capacity(line.len());
    if dense_replacement {
        for ch in line.chars() {
            if is_ascii_printable_or_tab(ch) {
                sanitized.push(ch);
            } else {
                sanitized.push(GARBLE_FALLBACK_CHAR);
            }
        }
    } else {
        for ch in line.chars() {
            if is_safe_normal_char(ch) {
                sanitized.push(ch);
            } else {
                sanitized.push(GARBLE_FALLBACK_CHAR);
            }
        }
    }

    Cow::Owned(sanitized)
}

#[inline]
fn is_ascii_printable_or_tab(ch: char) -> bool {
    ch == '\t' || (' '..='~').contains(&ch)
}

#[inline]
fn is_safe_normal_char(ch: char) -> bool {
    if is_ascii_printable_or_tab(ch) {
        return true;
    }

    match ch {
        // Common CJK Unified Ideographs (excludes rare extension tail U+9FA6..=U+9FFF)
        '\u{4E00}'..='\u{9FA5}'
        // CJK Symbols and Punctuation (e.g., 。 、 《 》 【 】 「 」)
        | '\u{3000}'..='\u{303F}'
        // Fullwidth ASCII punctuation & forms (e.g., ， ： ； （ ） ！ ？ ～)
        | '\u{FF01}'..='\u{FF5E}'
        // Fullwidth currency & symbols (e.g., ￥)
        | '\u{FFE0}'..='\u{FFE5}'
        // Common general punctuation (dashes, quotes, ellipsis, bullet; excludes bidi/ZW chars)
        | '\u{2010}'..='\u{2027}'
        | '\u{2030}'..='\u{203B}'
        // Common Greek units/symbols (e.g., Ω, μ, Δ)
        | '\u{0391}'..='\u{03C9}'
        // Temperature unit symbols (℃, ℉)
        | '\u{2103}'
        | '\u{2109}'
        // Basic directional arrows
        | '\u{2190}'..='\u{2199}'
        // Single replacement glyph is safe below the 20% density threshold
        | '\u{FFFD}' => true,
        // Latin-1 printable symbols (e.g., °, ±, µ, ·, ×, ÷), excluding soft hyphen U+00AD
        '\u{00A0}'..='\u{00FF}' => ch != '\u{00AD}',
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_path(label: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "baudcraft_theme_{label}_{}_{}",
            std::process::id(),
            nanos
        ))
    }

    #[test]
    fn test_dual_theme_palettes_have_distinct_surfaces_and_accessible_contrast() {
        let light = ThemePalette::for_mode(ThemeMode::Light);
        let dark = ThemePalette::for_mode(ThemeMode::Dark);
        assert!(light.bg_base.r() > 230 && light.text_primary.r() < 40);
        assert!(dark.bg_base.r() < 30 && dark.text_primary.r() > 220);
        assert_eq!(light.channel_colors.len(), 8);
        assert_eq!(dark.channel_colors.len(), 8);
        // Verify Light default mode and toggle round-trip
        assert_eq!(ThemeMode::default(), ThemeMode::Light);
        assert_eq!(ThemeMode::Light.toggled(), ThemeMode::Dark);
        assert_eq!(ThemeMode::Dark.toggled(), ThemeMode::Light);
        // Verify distinct titlebar contrast in both themes (never white-on-white or black-on-black)
        assert!(light.titlebar_bg.r() > 240 && light.titlebar_text.r() < 40);
        assert!(dark.titlebar_bg.r() < 40 && dark.titlebar_text.r() > 220);
    }

    #[test]
    fn test_font_candidate_selection_skips_missing_files() {
        let candidates = [
            FontCandidate {
                path: r"Z:\non_existent\fake.ttf",
                index: 0,
            },
            FontCandidate {
                path: r"C:\Windows\Fonts\msyh.ttc",
                index: 0,
            },
        ];
        let loaded = load_first_available_cjk_font(&candidates);
        if Path::new(r"C:\Windows\Fonts\msyh.ttc").exists() {
            let font = loaded.expect("msyh.ttc should load on standard Windows");
            assert_eq!(font.index, 0);
            assert!(!font.bytes().is_empty());
        }
    }

    #[test]
    fn test_garbled_text_sanitizer_replaces_private_use_and_dense_replacement_runs() {
        let garbled = "\u{E001}\u{9FD5}\u{F900}OK";
        let safe = sanitize_for_font_atlas(garbled);
        assert!(!safe.contains('\u{E001}'));
        assert!(!safe.contains('\u{9FD5}'));
        assert!(!safe.contains('\u{F900}'));
        assert!(safe.ends_with("OK"));
        assert_eq!(safe.as_ref(), "···OK");
    }

    #[test]
    fn test_font_loader_handles_empty_missing_directory_and_oversized_files() {
        assert!(load_first_available_cjk_font(&[]).is_none());

        let missing_path = Path::new(r"Z:\definitely_missing\no_font.ttc");
        assert!(matches!(
            try_load_font_file(missing_path, 0, MAX_FONT_FILE_BYTES),
            Err(FontLoadError::NotFound)
        ));
        let missing = [FontCandidate {
            path: r"Z:\definitely_missing\no_font.ttc",
            index: 0,
        }];
        assert!(load_first_available_cjk_font(&missing).is_none());

        let empty_file = unique_temp_path("empty.ttf");
        let valid_ttc_file = unique_temp_path("small.ttc");
        let dir_path = unique_temp_path("font_dir");

        let ttc_payload: &[u8] = b"ttcf\x00\x01\x00\x00\x00\x00\x00\x03\x00\x00\x00\x00";

        fs::write(&empty_file, []).expect("create empty temp file");
        fs::write(&valid_ttc_file, ttc_payload).expect("create valid temp ttc file");
        fs::create_dir_all(&dir_path).expect("create temp dir");

        let empty_err = try_load_font_file(&empty_file, 0, MAX_FONT_FILE_BYTES)
            .expect_err("empty file must fail with FontLoadError::Empty");
        assert!(matches!(empty_err, FontLoadError::Empty));
        assert!(empty_err.to_string().contains("empty"));

        let dir_err = try_load_font_file(&dir_path, 0, MAX_FONT_FILE_BYTES)
            .expect_err("directory must fail with FontLoadError::NotRegularFile");
        assert!(matches!(dir_err, FontLoadError::NotRegularFile));
        assert!(dir_err.to_string().contains("regular file"));

        let limit_err = try_load_font_file(&valid_ttc_file, 2, 4)
            .expect_err("oversized file must fail with FontLoadError::ExceedsLimit");
        assert!(matches!(
            limit_err,
            FontLoadError::ExceedsLimit { len: 16, max: 4 }
        ));
        assert!(limit_err.to_string().contains("exceeds limit"));

        let loaded = try_load_font_file(&valid_ttc_file, 2, MAX_FONT_FILE_BYTES)
            .expect("valid temp TTC file should load");
        assert_eq!(loaded.index, 2);
        assert_eq!(loaded.bytes(), ttc_payload);

        let _ = fs::remove_file(&empty_file);
        let _ = fs::remove_file(&valid_ttc_file);
        let _ = fs::remove_dir(&dir_path);
    }

    #[test]
    fn test_font_loader_rejects_corrupt_header_and_oob_ttc_index_and_falls_back_to_valid_candidate()
    {
        let corrupt_file = unique_temp_path("corrupt.ttf");
        let truncated_ttc = unique_temp_path("truncated.ttc");
        let oob_ttc = unique_temp_path("oob.ttc");
        let valid_otto = unique_temp_path("valid_otto.otf");
        let valid_ttf = unique_temp_path("valid_ttf.ttf");
        let valid_true = unique_temp_path("valid_true.ttf");

        let corrupt_bytes: &[u8] = b"NOT_A_VALID_FONT_FILE";
        let truncated_ttc_bytes: &[u8] = b"ttcf\x00\x01\x00\x00";
        let oob_ttc_bytes: &[u8] = b"ttcf\x00\x01\x00\x00\x00\x00\x00\x02";
        let otto_bytes: &[u8] = b"OTTO\x00\x0C\x00\x00\x00\x00\x00\x00";
        let ttf_bytes: &[u8] = b"\x00\x01\x00\x00\x00\x0C\x00\x00\x00\x00\x00\x00";
        let true_bytes: &[u8] = b"true\x00\x0C\x00\x00\x00\x00\x00\x00";

        fs::write(&corrupt_file, corrupt_bytes).expect("write corrupt temp file");
        fs::write(&truncated_ttc, truncated_ttc_bytes).expect("write truncated ttc temp file");
        fs::write(&oob_ttc, oob_ttc_bytes).expect("write oob ttc temp file");
        fs::write(&valid_otto, otto_bytes).expect("write valid otto temp file");
        fs::write(&valid_ttf, ttf_bytes).expect("write valid ttf temp file");
        fs::write(&valid_true, true_bytes).expect("write valid true temp file");

        assert!(matches!(
            try_load_font_file(&corrupt_file, 0, MAX_FONT_FILE_BYTES),
            Err(FontLoadError::InvalidFontHeader(_))
        ));
        assert!(matches!(
            try_load_font_file(&truncated_ttc, 0, MAX_FONT_FILE_BYTES),
            Err(FontLoadError::InvalidFontHeader(_))
        ));
        assert!(matches!(
            try_load_font_file(&oob_ttc, 2, MAX_FONT_FILE_BYTES),
            Err(FontLoadError::InvalidFontHeader(_))
        ));
        assert!(matches!(
            try_load_font_file(&valid_ttf, 1, MAX_FONT_FILE_BYTES),
            Err(FontLoadError::InvalidFontHeader(_))
        ));
        assert!(try_load_font_file(&valid_ttf, 0, MAX_FONT_FILE_BYTES).is_ok());
        assert!(try_load_font_file(&valid_true, 0, MAX_FONT_FILE_BYTES).is_ok());

        let missing = Path::new(r"Z:\non_existent\missing_first.ttc");
        let chain = [
            (missing, 0),
            (corrupt_file.as_path(), 0),
            (truncated_ttc.as_path(), 0),
            (oob_ttc.as_path(), 2),
            (valid_otto.as_path(), 0),
        ];
        let fallback = load_first_available_from_iter(chain, MAX_FONT_FILE_BYTES)
            .expect("chain must fall back to subsequent valid SFNT candidate");
        assert_eq!(fallback.index, 0);
        assert_eq!(fallback.bytes(), otto_bytes);

        let _ = fs::remove_file(&corrupt_file);
        let _ = fs::remove_file(&truncated_ttc);
        let _ = fs::remove_file(&oob_ttc);
        let _ = fs::remove_file(&valid_otto);
        let _ = fs::remove_file(&valid_ttf);
        let _ = fs::remove_file(&valid_true);
    }

    #[test]
    fn test_sanitizer_zero_alloc_fast_path_for_normal_english_and_chinese_logs() {
        let samples = [
            "",
            "[RX 115200] 55 AA 01 02 03\tCRC=OK",
            "2026-12-07 [传感器] CH0=25.41 温度正常",
            "状态：正常，温度=25.4℃（±0.1°C）、电压=3.30V",
        ];

        for sample in samples {
            let result = sanitize_for_font_atlas(sample);
            assert!(
                matches!(result, Cow::Borrowed(_)),
                "expected zero-allocation Cow::Borrowed for clean log: {sample:?}"
            );
            assert_eq!(result.as_ref(), sample);
        }
    }

    #[test]
    fn test_sanitizer_dense_replacement_threshold_strictly_above_twenty_percent() {
        let exact_twenty = "abcd\u{FFFD}";
        let safe_twenty = sanitize_for_font_atlas(exact_twenty);
        assert!(matches!(safe_twenty, Cow::Borrowed(_)));
        assert_eq!(safe_twenty.as_ref(), exact_twenty);

        let twenty_five = "abc\u{FFFD}";
        let safe_twenty_five = sanitize_for_font_atlas(twenty_five);
        assert!(matches!(safe_twenty_five, Cow::Owned(_)));
        assert_eq!(safe_twenty_five.as_ref(), "abc·");

        let dense_mixed = "温度\u{FFFD}\u{FFFD}\tOK";
        let safe_mixed = sanitize_for_font_atlas(dense_mixed);
        assert!(matches!(safe_mixed, Cow::Owned(_)));
        assert_eq!(safe_mixed.as_ref(), "····\tOK");
    }

    #[test]
    fn test_sanitizer_filters_private_use_bidi_and_control_chars_preserving_valid_cjk() {
        let mixed = "传感器\u{E000}\u{F8FF}\u{F0000}\u{F900}\u{9FA6}\u{202E}\u{200F}\u{2066}\u{FEFF}\x00\x07\x1B\r\n\x7F\t正常OK";
        let safe = sanitize_for_font_atlas(mixed);
        assert!(matches!(safe, Cow::Owned(_)));
        assert_eq!(safe.as_ref(), "传感器···············\t正常OK");
    }

    #[test]
    fn test_build_font_definitions_gracefully_degrades_when_no_cjk_font_found() {
        let missing = [FontCandidate {
            path: r"Z:\non_existent\missing.ttc",
            index: 0,
        }];
        let defs = build_font_definitions(&missing);
        assert!(!defs.font_data.contains_key(CJK_FALLBACK_FONT_NAME));
        let mono = defs
            .families
            .get(&FontFamily::Monospace)
            .expect("Monospace family should exist");
        assert_eq!(mono.first().map(String::as_str), Some("Hack"));
    }

    #[test]
    fn test_install_fonts_and_dual_theme_switching_updates_visuals_spacing_and_dock_style() {
        let ctx = egui::Context::default();
        install_fonts_and_theme(&ctx, ThemeMode::Light);

        // Default startup: crisp Light mode
        assert_eq!(ctx.theme(), egui::Theme::Light);
        let light_palette = ThemePalette::for_mode(ThemeMode::Light);
        let light_style = ctx.global_style();
        assert!(!light_style.visuals.dark_mode);
        assert_eq!(light_style.visuals.panel_fill, light_palette.bg_panel);
        assert_eq!(light_style.visuals.window_fill, light_palette.bg_panel);
        assert_eq!(
            light_style.visuals.window_stroke.color,
            light_palette.border
        );
        assert_eq!(light_style.visuals.hyperlink_color, light_palette.accent);
        assert_eq!(
            light_style.visuals.selection.bg_fill,
            light_palette.selection_bg
        );
        assert_eq!(light_style.visuals.text_color(), light_palette.text_primary);
        assert_eq!(
            light_style.visuals.weak_text_color(),
            light_palette.text_muted
        );
        assert_eq!(light_style.spacing.item_spacing, Vec2::splat(GRID_UNIT));
        assert_eq!(light_style.spacing.button_padding, Vec2::new(12.0, 6.0));
        assert_eq!(
            light_style.spacing.window_margin,
            Margin::same(GRID_UNIT as i8)
        );
        assert_eq!(
            light_style.spacing.menu_margin,
            Margin::same(GRID_UNIT as i8)
        );

        let light_dock = dock_style_for_mode(light_style.as_ref(), ThemeMode::Light);
        assert_eq!(light_dock.tab_bar.bg_fill, light_palette.bg_base);
        assert_eq!(light_dock.tab.tab_body.bg_fill, light_palette.bg_panel);
        assert_eq!(light_dock.tab.focused.outline_color, light_palette.accent);
        assert_eq!(light_dock.separator.color_idle, light_palette.border);

        // Runtime switch to Dark mode
        apply_theme(&ctx, ThemeMode::Dark);
        assert_eq!(ctx.theme(), egui::Theme::Dark);
        let dark_palette = ThemePalette::for_mode(ThemeMode::Dark);
        let dark_style = ctx.global_style();
        assert!(dark_style.visuals.dark_mode);
        assert_eq!(dark_style.visuals.extreme_bg_color, dark_palette.bg_base);
        assert_eq!(dark_style.visuals.panel_fill, dark_palette.bg_panel);
        assert_eq!(dark_style.visuals.window_fill, dark_palette.bg_panel);
        assert_eq!(dark_style.visuals.window_stroke.color, dark_palette.border);
        assert_eq!(dark_style.visuals.hyperlink_color, dark_palette.accent);
        assert_eq!(
            dark_style.visuals.selection.bg_fill,
            dark_palette.selection_bg
        );
        assert_eq!(dark_style.visuals.warn_fg_color, dark_palette.tx_amber);
        assert_eq!(dark_style.visuals.error_fg_color, dark_palette.alert_red);
        assert_eq!(dark_style.visuals.text_color(), dark_palette.text_primary);
        assert_eq!(
            dark_style.visuals.weak_text_color(),
            dark_palette.text_muted
        );

        let dark_dock = dock_style_for_mode(dark_style.as_ref(), ThemeMode::Dark);
        assert_eq!(dark_dock.tab_bar.bg_fill, dark_palette.bg_base);
        assert_eq!(dark_dock.tab.tab_body.bg_fill, dark_palette.bg_panel);
        assert_eq!(dark_dock.tab.focused.outline_color, dark_palette.accent);
        assert_eq!(dark_dock.separator.color_idle, dark_palette.border);
        assert_eq!(dark_dock.separator.color_hovered, dark_palette.accent);

        // Verify monospace CJK fallback ordering remains intact
        let defs = ctx.fonts(|fonts| fonts.definitions().clone());
        let mono = defs
            .families
            .get(&FontFamily::Monospace)
            .expect("Monospace family must be configured");
        let prop = defs
            .families
            .get(&FontFamily::Proportional)
            .expect("Proportional family must be configured");
        assert_eq!(mono.first().map(String::as_str), Some("Hack"));

        let any_windows_cjk_present = WINDOWS_CJK_FONT_CANDIDATES
            .iter()
            .any(|candidate| Path::new(candidate.path).exists());

        if any_windows_cjk_present {
            assert!(defs.font_data.contains_key(CJK_FALLBACK_FONT_NAME));
            assert_eq!(
                mono.last().map(String::as_str),
                Some(CJK_FALLBACK_FONT_NAME),
                "CJK font must be appended at the tail of Monospace"
            );
            assert_eq!(
                prop.last().map(String::as_str),
                Some(CJK_FALLBACK_FONT_NAME),
                "CJK font must be appended as fallback in Proportional"
            );
        }
    }
}
