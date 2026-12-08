//! Industrial dark theme tokens, Windows system CJK font probing, and FontAtlas garble guard.

use std::borrow::Cow;
use std::fs;
use std::io::Read as _;
use std::path::Path;
use std::sync::Arc;

use egui::{Color32, CornerRadius, FontData, FontDefinitions, FontFamily, Margin, Stroke, Vec2};

/// Primary background canvas (`#141619`).
pub const BG_BASE: Color32 = Color32::from_rgb(0x14, 0x16, 0x19);
/// Panel and window surface fill (`#1C1F24`).
pub const BG_PANEL: Color32 = Color32::from_rgb(0x1C, 0x1F, 0x24);
/// Subtle elevated control fill (`#23272F`).
pub const BG_ELEVATED: Color32 = Color32::from_rgb(0x23, 0x27, 0x2F);
/// Hovered control fill (`#2A303A`).
pub const BG_HOVERED: Color32 = Color32::from_rgb(0x2A, 0x30, 0x3A);
/// Crisp 1pt structural border (`#2B3038`).
pub const BORDER: Color32 = Color32::from_rgb(0x2B, 0x30, 0x38);
/// Oscilloscope cyan primary accent (`#00B4D8`).
pub const ACCENT_CYAN: Color32 = Color32::from_rgb(0x00, 0xB4, 0xD8);
/// Receive channel indicator green (`#38B000`).
pub const RX_GREEN: Color32 = Color32::from_rgb(0x38, 0xB0, 0x00);
/// Transmit channel indicator amber (`#FFB703`).
pub const TX_AMBER: Color32 = Color32::from_rgb(0xFF, 0xB7, 0x03);
/// Alert / error crimson (`#EF476F`).
pub const ALERT_RED: Color32 = Color32::from_rgb(0xEF, 0x47, 0x6F);
/// Primary high-contrast foreground text (`#E6EDF3`).
pub const TEXT_PRIMARY: Color32 = Color32::from_rgb(0xE6, 0xED, 0xF3);
/// Secondary muted foreground text (`#8B949E`).
pub const TEXT_MUTED: Color32 = Color32::from_rgb(0x8B, 0x94, 0x9E);
/// Cyan-tinted dark selection background (`#0C3B4A`).
pub const SELECTION_BG: Color32 = Color32::from_rgb(0x0C, 0x3B, 0x4A);

/// Base spatial grid unit in logical points (8pt grid system).
pub const GRID_UNIT: f32 = 8.0;
/// Crisp industrial corner radius (half grid unit).
pub const CORNER_RADIUS: u8 = 4;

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

/// Probes `candidates` in order and loads the first readable, non-empty, size-bounded font file.
///
/// Missing files, directories, permission errors, empty files, and files exceeding
/// [`MAX_FONT_FILE_BYTES`] are skipped gracefully without panicking.
pub fn load_first_available_cjk_font(candidates: &[FontCandidate]) -> Option<FontData> {
    load_first_available_cjk_font_with_limit(candidates, MAX_FONT_FILE_BYTES)
}

fn load_first_available_cjk_font_with_limit(
    candidates: &[FontCandidate],
    max_bytes: u64,
) -> Option<FontData> {
    for candidate in candidates {
        if let Some(font_data) =
            try_load_font_file(Path::new(candidate.path), candidate.index, max_bytes)
        {
            return Some(font_data);
        }
    }
    None
}

fn try_load_font_file(path: &Path, index: u32, max_bytes: u64) -> Option<FontData> {
    let file = fs::File::open(path).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() {
        return None;
    }

    let file_len = metadata.len();
    if file_len == 0 || file_len > max_bytes {
        return None;
    }

    let capacity = usize::try_from(file_len).ok()?;
    let mut bytes = Vec::with_capacity(capacity);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .ok()?;

    if bytes.is_empty() || (bytes.len() as u64) > max_bytes {
        return None;
    }

    let mut font_data = FontData::from_owned(bytes);
    font_data.index = index;
    Some(font_data)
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
    }

    fonts
}

/// Constructs the industrial dark [`egui::Visuals`] palette.
pub fn industrial_dark_visuals() -> egui::Visuals {
    let mut visuals = egui::Visuals::dark();
    let radius = CornerRadius::same(CORNER_RADIUS);

    visuals.dark_mode = true;
    visuals.extreme_bg_color = BG_BASE;
    visuals.faint_bg_color = BG_BASE;
    visuals.panel_fill = BG_PANEL;
    visuals.window_fill = BG_PANEL;
    visuals.text_edit_bg_color = Some(BG_BASE);
    visuals.weak_text_color = Some(TEXT_MUTED);
    visuals.window_stroke = Stroke::new(1.0, BORDER);
    visuals.window_corner_radius = radius;
    visuals.menu_corner_radius = radius;
    visuals.hyperlink_color = ACCENT_CYAN;
    visuals.warn_fg_color = TX_AMBER;
    visuals.error_fg_color = ALERT_RED;

    visuals.selection.bg_fill = SELECTION_BG;
    visuals.selection.stroke = Stroke::new(1.0, ACCENT_CYAN);
    visuals.text_cursor.stroke = Stroke::new(2.0, ACCENT_CYAN);

    visuals.widgets.noninteractive.bg_fill = BG_PANEL;
    visuals.widgets.noninteractive.weak_bg_fill = BG_PANEL;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, BORDER);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
    visuals.widgets.noninteractive.corner_radius = radius;

    visuals.widgets.inactive.bg_fill = BG_ELEVATED;
    visuals.widgets.inactive.weak_bg_fill = BG_ELEVATED;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, BORDER);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
    visuals.widgets.inactive.corner_radius = radius;

    visuals.widgets.hovered.bg_fill = BG_HOVERED;
    visuals.widgets.hovered.weak_bg_fill = BG_HOVERED;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, ACCENT_CYAN);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.5, Color32::WHITE);
    visuals.widgets.hovered.corner_radius = radius;

    visuals.widgets.active.bg_fill = SELECTION_BG;
    visuals.widgets.active.weak_bg_fill = SELECTION_BG;
    visuals.widgets.active.bg_stroke = Stroke::new(1.0, ACCENT_CYAN);
    visuals.widgets.active.fg_stroke = Stroke::new(1.5, Color32::WHITE);
    visuals.widgets.active.corner_radius = radius;

    visuals.widgets.open.bg_fill = BG_ELEVATED;
    visuals.widgets.open.weak_bg_fill = BG_ELEVATED;
    visuals.widgets.open.bg_stroke = Stroke::new(1.0, ACCENT_CYAN);
    visuals.widgets.open.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
    visuals.widgets.open.corner_radius = radius;

    visuals
}

/// Constructs the industrial dark [`egui::Style`] following the 8pt spatial grid.
pub fn industrial_dark_style() -> egui::Style {
    let mut style = egui::Style {
        visuals: industrial_dark_visuals(),
        ..egui::Style::default()
    };

    let grid_i8 = GRID_UNIT as i8;
    style.spacing.item_spacing = Vec2::splat(GRID_UNIT);
    style.spacing.window_margin = Margin::same(grid_i8);
    style.spacing.menu_margin = Margin::same(grid_i8);
    style.spacing.button_padding = Vec2::new(GRID_UNIT, GRID_UNIT * 0.5);
    style.spacing.indent = GRID_UNIT * 2.0;
    style.spacing.interact_size = Vec2::new(GRID_UNIT * 5.0, GRID_UNIT * 3.0);
    style.spacing.icon_spacing = GRID_UNIT * 0.5;

    style
}

/// Installs the runtime-probed Windows CJK fallback fonts and industrial dark theme into `ctx`.
pub fn install_fonts_and_theme(ctx: &egui::Context) {
    ctx.set_fonts(build_font_definitions(WINDOWS_CJK_FONT_CANDIDATES));
    ctx.set_style_of(egui::Theme::Dark, industrial_dark_style());
    ctx.set_theme(egui::Theme::Dark);
}

/// Convenience entry point for `eframe::run_native` creation callbacks.
pub fn install_from_creation_context(cc: &eframe::CreationContext<'_>) {
    install_fonts_and_theme(&cc.egui_ctx);
}

/// Constructs an [`egui_dock::Style`] aligned with the industrial dark palette and 8pt grid.
pub fn industrial_dark_dock_style(style: &egui::Style) -> egui_dock::Style {
    let mut dock = egui_dock::Style::from_egui(style);
    dock.main_surface_border_stroke = Stroke::new(1.0, BORDER);
    dock.main_surface_border_rounding = CornerRadius::same(CORNER_RADIUS);

    dock.separator.width = 1.0;
    dock.separator.color_idle = BORDER;
    dock.separator.color_hovered = ACCENT_CYAN;
    dock.separator.color_dragged = ACCENT_CYAN;

    dock.tab_bar.bg_fill = BG_BASE;
    dock.tab_bar.hline_color = BORDER;
    dock.tab_bar.height = GRID_UNIT * 3.5;

    dock.tab.active.bg_fill = BG_PANEL;
    dock.tab.active.outline_color = BORDER;
    dock.tab.active.text_color = TEXT_PRIMARY;

    dock.tab.focused.bg_fill = BG_PANEL;
    dock.tab.focused.outline_color = ACCENT_CYAN;
    dock.tab.focused.text_color = ACCENT_CYAN;

    dock.tab.inactive.bg_fill = BG_BASE;
    dock.tab.inactive.outline_color = BORDER;
    dock.tab.inactive.text_color = TEXT_MUTED;

    dock.tab.hovered.bg_fill = BG_HOVERED;
    dock.tab.hovered.outline_color = ACCENT_CYAN;
    dock.tab.hovered.text_color = TEXT_PRIMARY;

    dock.tab.tab_body.bg_fill = BG_PANEL;
    dock.tab.tab_body.stroke = Stroke::new(1.0, BORDER);
    dock.tab.tab_body.inner_margin = Margin::same(GRID_UNIT as i8);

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
        // 在标准 Windows 环境下命中 msyh.ttc，在无该字体环境下优雅返回 None 不 Panic
        if Path::new(r"C:\Windows\Fonts\msyh.ttc").exists() {
            let font = loaded.expect("msyh.ttc should load on standard Windows");
            assert_eq!(font.index, 0);
            assert!(!font.bytes().is_empty());
        }
    }

    #[test]
    fn test_garbled_text_sanitizer_replaces_private_use_and_dense_replacement_runs() {
        // 含大量 U+FFFD 与私有区字符的波特率错配乱码行，生僻 CJK/私有区字符应被折叠以保护 FontAtlas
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

        let missing = [FontCandidate {
            path: r"Z:\definitely_missing\no_font.ttc",
            index: 0,
        }];
        assert!(load_first_available_cjk_font(&missing).is_none());

        let empty_file = unique_temp_path("empty.ttf");
        let non_empty_file = unique_temp_path("small.ttc");
        let dir_path = unique_temp_path("font_dir");

        fs::write(&empty_file, []).expect("create empty temp file");
        fs::write(&non_empty_file, b"FAKE_FONT_PAYLOAD").expect("create small temp file");
        fs::create_dir_all(&dir_path).expect("create temp dir");

        assert!(try_load_font_file(&empty_file, 0, MAX_FONT_FILE_BYTES).is_none());
        assert!(try_load_font_file(&dir_path, 0, MAX_FONT_FILE_BYTES).is_none());
        // Exceeding size limit skips the file safely
        assert!(try_load_font_file(&non_empty_file, 2, 4).is_none());

        // Within size limit loads bytes and preserves face index
        let loaded = try_load_font_file(&non_empty_file, 2, MAX_FONT_FILE_BYTES)
            .expect("small temp font file should load");
        assert_eq!(loaded.index, 2);
        assert_eq!(loaded.bytes(), b"FAKE_FONT_PAYLOAD");

        let _ = fs::remove_file(&empty_file);
        let _ = fs::remove_file(&non_empty_file);
        let _ = fs::remove_dir(&dir_path);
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
        // Exact 20% (1 / 5): must NOT trigger dense circuit breaker
        let exact_twenty = "abcd\u{FFFD}";
        let safe_twenty = sanitize_for_font_atlas(exact_twenty);
        assert!(matches!(safe_twenty, Cow::Borrowed(_)));
        assert_eq!(safe_twenty.as_ref(), exact_twenty);

        // 25% (1 / 4 > 20%): triggers dense circuit breaker
        let twenty_five = "abc\u{FFFD}";
        let safe_twenty_five = sanitize_for_font_atlas(twenty_five);
        assert!(matches!(safe_twenty_five, Cow::Owned(_)));
        assert_eq!(safe_twenty_five.as_ref(), "abc·");

        // High-density U+FFFD mixed with CJK and tab: only printable ASCII and '\t' survive
        let dense_mixed = "温度\u{FFFD}\u{FFFD}\tOK";
        let safe_mixed = sanitize_for_font_atlas(dense_mixed);
        assert!(matches!(safe_mixed, Cow::Owned(_)));
        assert_eq!(safe_mixed.as_ref(), "····\tOK");
    }

    #[test]
    fn test_sanitizer_filters_private_use_bidi_and_control_chars_preserving_valid_cjk() {
        // Includes BMP PUA, Supplementary PUA, CJK compat, CJK tail (> U+9FA5),
        // non-tab control chars (NUL, BEL, ESC, CR, LF, DEL), and bidi/format controls.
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
    fn test_install_fonts_and_theme_configures_visuals_spacing_and_monospace_order() {
        let ctx = egui::Context::default();
        install_fonts_and_theme(&ctx);

        assert_eq!(ctx.theme(), egui::Theme::Dark);

        let style = ctx.global_style();
        let visuals = &style.visuals;
        assert!(visuals.dark_mode);
        assert_eq!(visuals.extreme_bg_color, BG_BASE);
        assert_eq!(visuals.panel_fill, BG_PANEL);
        assert_eq!(visuals.window_fill, BG_PANEL);
        assert_eq!(visuals.window_stroke.color, BORDER);
        assert_eq!(visuals.hyperlink_color, ACCENT_CYAN);
        assert_eq!(visuals.selection.bg_fill, SELECTION_BG);
        assert_eq!(visuals.selection.stroke.color, ACCENT_CYAN);
        assert_eq!(visuals.warn_fg_color, TX_AMBER);
        assert_eq!(visuals.error_fg_color, ALERT_RED);
        assert_eq!(visuals.text_color(), TEXT_PRIMARY);
        assert_eq!(visuals.weak_text_color(), TEXT_MUTED);

        assert_eq!(style.spacing.item_spacing, Vec2::splat(GRID_UNIT));
        assert_eq!(style.spacing.window_margin, Margin::same(GRID_UNIT as i8));
        assert_eq!(style.spacing.menu_margin, Margin::same(GRID_UNIT as i8));

        let defs = ctx.fonts(|fonts| fonts.definitions().clone());
        let mono = defs
            .families
            .get(&FontFamily::Monospace)
            .expect("Monospace family must be configured");
        let prop = defs
            .families
            .get(&FontFamily::Proportional)
            .expect("Proportional family must be configured");

        // English monospace must remain first so Hex view stays strictly column-aligned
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

        let dock_style = industrial_dark_dock_style(style.as_ref());
        assert_eq!(dock_style.tab_bar.bg_fill, BG_BASE);
        assert_eq!(dock_style.tab.tab_body.bg_fill, BG_PANEL);
        assert_eq!(dock_style.tab.focused.outline_color, ACCENT_CYAN);
        assert_eq!(dock_style.separator.color_idle, BORDER);
        assert_eq!(dock_style.separator.color_hovered, ACCENT_CYAN);
    }
}
