//! High-throughput virtual-list serial terminal panel.
//!
//! Strictly uses [`egui::ScrollArea::show_rows`] with fixed monospace row height (never
//! `TextEdit::multiline`), sanitizes ASCII lines via [`crate::theme::sanitize_for_font_atlas`]
//! before layout, and implements a custom cross-row mouse selection state machine backed by
//! [`TerminalBuffer::extract_selection`].

use std::borrow::Cow;

use baudcraft_core::{
    Direction, DisplayMode, TerminalBuffer, TerminalLine, TextCursor, TransportState,
    format_timestamp_prefix,
};
use egui::text::CCursor;
use egui::{
    CornerRadius, CursorIcon, FontId, PointerButton, Pos2, Rect, RichText, Sense, Stroke, Vec2,
};

use crate::theme::{self, ThemePalette};

const TERMINAL_FONT_SIZE: f32 = 13.0;
const GUTTER_WIDTH: f32 = 4.0;
const GUTTER_GAP: f32 = 6.0;

/// Actions emitted by the terminal panel that need controller-level handling or status feedback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalAction {
    ClearBuffer,
    CopiedToClipboard { char_count: usize },
}

/// Custom cross-row mouse selection state machine keyed by stable `TerminalLine::id`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TerminalSelection {
    pub anchor: Option<TextCursor>,
    pub head: Option<TextCursor>,
    pub dragging: bool,
}

impl TerminalSelection {
    pub fn clear(&mut self) {
        self.anchor = None;
        self.head = None;
        self.dragging = false;
    }

    /// Returns the ordered `(start, end)` selection bounds if a non-empty span is selected.
    #[must_use]
    pub fn ordered(&self) -> Option<(TextCursor, TextCursor)> {
        let anchor = self.anchor?;
        let head = self.head?;
        if anchor == head {
            return None;
        }
        if head < anchor {
            Some((head, anchor))
        } else {
            Some((anchor, head))
        }
    }

    #[must_use]
    pub fn has_selection(&self) -> bool {
        self.ordered().is_some()
    }

    /// Auto-clears the selection when not actively dragging if `buffer` has no visible rows
    /// or ring-buffer eviction has advanced `base_line_id()` past the selection's end line.
    pub fn prune_expired(&mut self, buffer: &TerminalBuffer) {
        if self.dragging {
            return;
        }
        let Some((_start, end)) = self.ordered() else {
            return;
        };
        if buffer.visible_len() == 0 || end.line_id < buffer.base_line_id() {
            self.clear();
        }
    }
}

/// Persistent UI state for the terminal panel.
#[derive(Debug, Clone)]
pub struct TerminalPanelState {
    pub display_mode: DisplayMode,
    pub show_timestamp: bool,
    pub auto_scroll: bool,
    pub filter_input: String,
    pub selection: TerminalSelection,
}

impl Default for TerminalPanelState {
    fn default() -> Self {
        Self {
            display_mode: DisplayMode::Ascii,
            show_timestamp: true,
            auto_scroll: true,
            filter_input: String::new(),
            selection: TerminalSelection::default(),
        }
    }
}

/// Maps a vertical pointer coordinate `pointer_y` to a clamped visible row index in `0..total_rows`.
///
/// Returns `None` if `total_rows == 0`, `row_stride <= 0.0`, or inputs are non-finite.
#[must_use]
pub fn pointer_to_row_index(
    pointer_y: f32,
    list_top_y: f32,
    row_stride: f32,
    total_rows: usize,
) -> Option<usize> {
    if total_rows == 0 || !row_stride.is_finite() || row_stride <= 0.0 || !pointer_y.is_finite() {
        return None;
    }
    let rel_y = pointer_y - list_top_y;
    if rel_y <= 0.0 {
        return Some(0);
    }
    let raw_idx = (rel_y / row_stride).floor() as usize;
    Some(raw_idx.min(total_rows - 1))
}

/// Maps a horizontal pointer coordinate `pointer_x` to a character column clamped to
/// `0..=line_char_len` using monospace cell width `char_width`.
#[must_use]
pub fn pointer_x_to_char_col(
    pointer_x: f32,
    text_left_x: f32,
    char_width: f32,
    line_char_len: usize,
) -> usize {
    if line_char_len == 0 || !char_width.is_finite() || char_width <= 0.0 || !pointer_x.is_finite()
    {
        return 0;
    }
    let rel_x = pointer_x - text_left_x;
    if rel_x <= 0.0 {
        return 0;
    }
    let col = (rel_x / char_width).round() as usize;
    col.min(line_char_len)
}

/// Computes the highlighted `(start_col, end_col)` character column span on `line_id` for a
/// selection between `anchor` and `head`, clamped to `line_char_len`.
///
/// Returns `None` if `line_id` is outside the selection or the resulting span on this line is empty.
#[must_use]
pub fn selection_col_range_for_line(
    anchor: TextCursor,
    head: TextCursor,
    line_id: u64,
    line_char_len: usize,
) -> Option<(usize, usize)> {
    let (start, end) = if head < anchor {
        (head, anchor)
    } else {
        (anchor, head)
    };

    if start == end || line_id < start.line_id || line_id > end.line_id {
        return None;
    }

    let col_start = if line_id == start.line_id {
        start.char_col.min(line_char_len)
    } else {
        0
    };
    let col_end = if line_id == end.line_id {
        end.char_col.min(line_char_len)
    } else {
        line_char_len
    };

    if col_start < col_end {
        Some((col_start, col_end))
    } else {
        None
    }
}

/// Formats a single [`TerminalLine`] for display, applying [`theme::sanitize_for_font_atlas`]
/// in ASCII mode while preserving 1:1 `char` index correspondence with
/// [`TerminalBuffer::extract_visible_selection`].
fn format_sanitized_display_line(
    line: &TerminalLine,
    mode: DisplayMode,
    show_timestamp: bool,
) -> Cow<'_, str> {
    match mode {
        DisplayMode::Ascii => {
            let safe_ascii = theme::sanitize_for_font_atlas(line.as_ascii_text());
            if !show_timestamp {
                safe_ascii
            } else {
                let mut out = format_timestamp_prefix(line.timestamp_ns);
                out.push_str(&safe_ascii);
                Cow::Owned(out)
            }
        }
        DisplayMode::Hex => {
            let hex = line.format_hex();
            if !show_timestamp {
                Cow::Owned(hex)
            } else {
                let mut out = format_timestamp_prefix(line.timestamp_ns);
                out.push_str(&hex);
                Cow::Owned(out)
            }
        }
    }
}

#[cfg(test)]
#[derive(Default)]
struct TerminalLayoutProbe {
    controls: Vec<(&'static str, Rect)>,
    empty_hint_rect: Option<Rect>,
}

#[cfg(test)]
impl TerminalLayoutProbe {
    fn record(&mut self, name: &'static str, rect: Rect) {
        self.controls.push((name, rect));
    }

    fn rect_of(&self, target: &str) -> Option<Rect> {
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

/// Renders the virtualized terminal panel and returns any emitted [`TerminalAction`]s.
pub fn render_terminal_panel(
    ui: &mut egui::Ui,
    state: &mut TerminalPanelState,
    buffer: &mut TerminalBuffer,
    transport_state: &TransportState,
    available_port_count: usize,
    palette: &ThemePalette,
) -> Vec<TerminalAction> {
    render_terminal_panel_inner(
        ui,
        state,
        buffer,
        transport_state,
        available_port_count,
        palette,
        #[cfg(test)]
        None,
    )
}

fn render_terminal_panel_inner(
    ui: &mut egui::Ui,
    state: &mut TerminalPanelState,
    buffer: &mut TerminalBuffer,
    transport_state: &TransportState,
    available_port_count: usize,
    palette: &ThemePalette,
    #[cfg(test)] mut probe: Option<&mut TerminalLayoutProbe>,
) -> Vec<TerminalAction> {
    let mut actions = Vec::new();
    let ctx = ui.ctx().clone();

    // Keep TerminalBuffer's filter mode synchronized with the active DisplayMode on every frame
    // (O(1) no-op when unchanged) so HEX-mode byte filters such as "AA 55" always match live rows.
    buffer.set_filter_with_mode(&state.filter_input, state.display_mode);

    // Auto-clear expired selection before rendering toolbar buttons or checking Ctrl+C so
    // "复制选中" is never shown enabled when all selected lines have been evicted.
    state.selection.prune_expired(buffer);

    let panel_inner_width = ui.available_width();

    // Controls header bar: explicit single-row vs semantic two-row decision via `end_row()`,
    // strictly avoiding nested `ui.horizontal` inside `horizontal_wrapped` (which disables wrapping
    // in egui 0.38 and causes right-edge overflow on narrow panes).
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
        ui.spacing_mut().button_padding = Vec2::new(8.0, 4.0);

        // Group 1: Display mode + terminal behavior checkboxes
        let ascii_resp = ui
            .selectable_label(state.display_mode == DisplayMode::Ascii, "ASCII")
            .on_hover_text("以 UTF-8 文本模式显示（已启用 FontAtlas 乱码熔断保护）");
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.record("ascii", ascii_resp.rect);
        }
        if ascii_resp.clicked() && state.display_mode != DisplayMode::Ascii {
            state.display_mode = DisplayMode::Ascii;
            buffer.set_filter_with_mode(&state.filter_input, state.display_mode);
            state.selection.clear();
        }

        let hex_resp = ui
            .selectable_label(state.display_mode == DisplayMode::Hex, "HEX")
            .on_hover_text("以十六进制等宽列显示原始字节");
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.record("hex", hex_resp.rect);
        }
        if hex_resp.clicked() && state.display_mode != DisplayMode::Hex {
            state.display_mode = DisplayMode::Hex;
            buffer.set_filter_with_mode(&state.filter_input, state.display_mode);
            state.selection.clear();
        }

        ui.separator();

        let ts_resp = ui.checkbox(&mut state.show_timestamp, "时间戳");
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.record("timestamp", ts_resp.rect);
        }
        if ts_resp.changed() {
            state.selection.clear();
        }
        let auto_resp = ui.checkbox(&mut state.auto_scroll, "自动滚屏");
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.record("auto_scroll", auto_resp.rect);
        }
        #[cfg(not(test))]
        drop(auto_resp);

        // Compute adaptive filter width that reserves room for `复制选中` + `清屏` (plus active
        // filter clear/count badges). When the current row cannot fit the filter + action buttons
        // cleanly, break onto a dedicated Row 2 via `end_row()` so nothing overflows the right edge.
        let matched = buffer.visible_len();
        let total = buffer.lines().len();
        let count_text = if state.filter_input.is_empty() {
            String::new()
        } else {
            format!("{matched}/{total}")
        };
        let action_reserve = 142.0; // `复制选中` + `清屏` + spacing + safety margin
        let filter_chrome = if state.filter_input.is_empty() {
            42.0 // `过滤` + spacing
        } else {
            42.0 + 28.0 + (count_text.len() as f32 * 8.5 + 14.0) // `过滤` + `×` + count badge
        };
        let remaining = ui.available_size_before_wrap().x;
        let fits_current_row = remaining >= filter_chrome + 96.0 + action_reserve;
        let filter_width = if fits_current_row {
            (remaining - filter_chrome - action_reserve).clamp(96.0, 180.0)
        } else {
            ui.end_row();
            let row2_avail = ui.available_size_before_wrap().x.min(panel_inner_width);
            (row2_avail - filter_chrome - action_reserve).clamp(72.0, 180.0)
        };

        // Group 2: Incremental keyword filter (`过滤` + adaptive input + optional clear/count)
        let filter_label_resp = ui.add(
            egui::Label::new(RichText::new("过滤").color(palette.text_muted))
                .wrap_mode(egui::TextWrapMode::Extend),
        );
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.record("filter_label", filter_label_resp.rect);
        }
        #[cfg(not(test))]
        drop(filter_label_resp);

        let filter_resp = ui
            .add(
                egui::TextEdit::singleline(&mut state.filter_input)
                    .id_salt("terminal_filter_input")
                    .desired_width(filter_width)
                    .hint_text(if state.display_mode == DisplayMode::Hex {
                        "Hex 过滤 (如 AA 55)..."
                    } else {
                        "关键字过滤..."
                    }),
            )
            .on_hover_text("ASCII 模式按文本过滤；HEX 模式按十六进制字节序列过滤（如 AA 55）");
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.record("filter_input", filter_resp.rect);
        }
        if filter_resp.changed() {
            buffer.set_filter_with_mode(&state.filter_input, state.display_mode);
            state.selection.clear();
        }
        if !state.filter_input.is_empty() {
            let clear_filter_resp = ui.small_button("×").on_hover_text("清除过滤条件");
            #[cfg(test)]
            if let Some(p) = probe.as_deref_mut() {
                p.record("filter_clear", clear_filter_resp.rect);
            }
            if clear_filter_resp.clicked() {
                state.filter_input.clear();
                buffer.set_filter_with_mode("", state.display_mode);
                state.selection.clear();
            }
            let count_resp = ui.add(
                egui::Label::new(RichText::new(count_text).monospace().color(palette.accent))
                    .wrap_mode(egui::TextWrapMode::Extend),
            );
            #[cfg(test)]
            if let Some(p) = probe.as_deref_mut() {
                p.record("filter_count", count_resp.rect);
            }
            #[cfg(not(test))]
            drop(count_resp);
        }

        // Group 3: Action buttons (`复制选中` + `清屏`)
        let control_radius = CornerRadius::same(theme::CORNER_RADIUS);
        let has_sel = state.selection.has_selection();
        let copy_resp = ui
            .add_enabled(
                has_sel,
                egui::Button::new("复制选中")
                    .fill(palette.bg_elevated)
                    .stroke(Stroke::new(1.0, palette.border))
                    .corner_radius(control_radius),
            )
            .on_hover_text("复制选中的跨行文本 (Ctrl+C)");
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.record("copy_btn", copy_resp.rect);
        }
        if copy_resp.clicked()
            && let Some(action) = copy_active_selection(&ctx, state, buffer)
        {
            actions.push(action);
        }

        let clear_resp = ui
            .add(
                egui::Button::new("清屏")
                    .fill(palette.bg_elevated)
                    .stroke(Stroke::new(1.0, palette.border))
                    .corner_radius(control_radius),
            )
            .on_hover_text("清空接收缓冲并重置选区 (Ctrl+L)");
        #[cfg(test)]
        if let Some(p) = probe.as_deref_mut() {
            p.record("clear_btn", clear_resp.rect);
        }
        if clear_resp.clicked() {
            state.selection.clear();
            actions.push(TerminalAction::ClearBuffer);
        }
    });

    ui.separator();

    // Keyboard Copy shortcut strictly guarded by `!ctx.egui_wants_keyboard_input()`
    if !ctx.egui_wants_keyboard_input() && state.selection.has_selection() {
        let copy_triggered = ctx.input(|i| {
            i.events.iter().any(|e| matches!(e, egui::Event::Copy))
                || (i.modifiers.command && i.key_pressed(egui::Key::C))
        });
        if copy_triggered && let Some(action) = copy_active_selection(&ctx, state, buffer) {
            actions.push(action);
        }
    }

    // Main terminal surface container
    egui::Frame::new()
        .fill(palette.input_bg())
        .stroke(Stroke::new(1.0, palette.border))
        .corner_radius(CornerRadius::same(theme::PANEL_CORNER_RADIUS))
        .inner_margin(egui::Margin::same(theme::GRID_UNIT as i8))
        .show(ui, |ui| {
            let total_rows = buffer.visible_len();

            if total_rows == 0 {
                render_empty_or_state_placeholder(
                    ui,
                    buffer,
                    transport_state,
                    available_port_count,
                    palette,
                    #[cfg(test)]
                    &mut probe,
                );
                return;
            }

            let font_id = FontId::monospace(TERMINAL_FONT_SIZE);
            let (row_height, mono_char_width) = ui.fonts_mut(|fonts| {
                let h = fonts.row_height(&font_id).max(16.0);
                let w = fonts.glyph_width(&font_id, '0').max(7.0);
                (h, w)
            });

            let viewport_rect = ui.available_rect_before_wrap();
            let text_left_x = viewport_rect.left() + GUTTER_WIDTH + GUTTER_GAP;

            // Set compact vertical row spacing BEFORE `show_rows` so `ScrollArea`'s virtual row
            // stride calculation matches the inner row allocation 1:1.
            ui.spacing_mut().item_spacing.y = 2.0;
            let row_stride = row_height + ui.spacing().item_spacing.y;

            // Render virtual list via ScrollArea::both + show_rows so long HEX frames and
            // ESP-IDF/JSON logs can scroll horizontally without clipping while preserving O(1)
            // vertical row lookup and drag-to-select (drag_to_scroll disabled).
            let scroll_output = egui::ScrollArea::both()
                .id_salt("baudcraft_terminal_virtual_scroll")
                .auto_shrink([false, false])
                .scroll_source(egui::scroll_area::ScrollSource {
                    drag: egui::scroll_area::DragScroll::Never,
                    ..egui::scroll_area::ScrollSource::ALL
                })
                .stick_to_bottom(state.auto_scroll && !state.selection.dragging)
                .show_rows(ui, row_height, total_rows, |ui, row_range| {
                    let first_row_top_y = ui.cursor().top();
                    let list_top_y = first_row_top_y - (row_range.start as f32) * row_stride;

                    let mut visible_galleys: Vec<(usize, u64, std::sync::Arc<egui::Galley>, f32)> =
                        Vec::with_capacity(row_range.len());
                    let mut drag_started_cursor: Option<TextCursor> = None;
                    let mut clicked_cursor: Option<TextCursor> = None;
                    let mut any_drag_stopped = false;

                    for visible_row in row_range.clone() {
                        let Some(line) = buffer.visible_line(visible_row) else {
                            continue;
                        };

                        let display_text = format_sanitized_display_line(
                            line,
                            state.display_mode,
                            state.show_timestamp,
                        );
                        let text_color = match line.direction {
                            Direction::Rx => palette.text_primary,
                            Direction::Tx => palette.tx_amber,
                        };
                        let gutter_color = match line.direction {
                            Direction::Rx => palette.rx_green,
                            Direction::Tx => palette.tx_amber,
                        };

                        let galley = ui.fonts_mut(|fonts| {
                            fonts.layout_no_wrap(
                                display_text.into_owned(),
                                font_id.clone(),
                                text_color,
                            )
                        });

                        let content_width = GUTTER_WIDTH + GUTTER_GAP + galley.size().x + 8.0;
                        let row_width = ui.available_width().max(content_width).max(1.0);
                        let (row_rect, row_resp) = ui.allocate_exact_size(
                            Vec2::new(row_width, row_height),
                            Sense::click_and_drag(),
                        );

                        let line_text_left = row_rect.left() + GUTTER_WIDTH + GUTTER_GAP;
                        let painter = ui.painter();

                        // Direction indicator bar on the left gutter (does not shift char_col)
                        let gutter_rect = Rect::from_min_max(
                            Pos2::new(row_rect.left(), row_rect.top() + 2.0),
                            Pos2::new(row_rect.left() + GUTTER_WIDTH, row_rect.bottom() - 2.0),
                        );
                        painter.rect_filled(gutter_rect, 1.0, gutter_color);

                        // Highlight selected character span if this line falls within selection
                        if let (Some(anchor), Some(head)) =
                            (state.selection.anchor, state.selection.head)
                        {
                            let line_char_len = galley.text().chars().count();
                            if let Some((start_col, end_col)) =
                                selection_col_range_for_line(anchor, head, line.id, line_char_len)
                            {
                                let start_x = line_text_left
                                    + galley.pos_from_cursor(CCursor::new(start_col)).min.x;
                                let end_x = line_text_left
                                    + galley.pos_from_cursor(CCursor::new(end_col)).min.x;
                                let sel_rect = Rect::from_min_max(
                                    Pos2::new(start_x, row_rect.top()),
                                    Pos2::new(end_x.max(start_x + 2.0), row_rect.bottom()),
                                );
                                painter.rect_filled(sel_rect, 2.0, palette.selection_bg);
                            }
                        }

                        painter.galley(
                            Pos2::new(line_text_left, row_rect.top()),
                            std::sync::Arc::clone(&galley),
                            text_color,
                        );

                        // Use egui's top-layer hit-tested `row_resp` so clicks on popups,
                        // context menus, and the scrollbar never penetrate into selection state.
                        if row_resp.hovered() {
                            ui.ctx().set_cursor_icon(CursorIcon::Text);
                        }
                        if row_resp.drag_started_by(PointerButton::Primary)
                            && let Some(pos) = row_resp.interact_pointer_pos()
                        {
                            let local_x = (pos.x - line_text_left).max(0.0);
                            let char_col: usize = galley
                                .cursor_from_pos(Vec2::new(local_x, row_height * 0.5))
                                .index
                                .into();
                            drag_started_cursor = Some(TextCursor {
                                line_id: line.id,
                                char_col,
                            });
                        } else if row_resp.clicked_by(PointerButton::Primary)
                            && let Some(pos) = row_resp.interact_pointer_pos()
                        {
                            let local_x = (pos.x - line_text_left).max(0.0);
                            let char_col: usize = galley
                                .cursor_from_pos(Vec2::new(local_x, row_height * 0.5))
                                .index
                                .into();
                            clicked_cursor = Some(TextCursor {
                                line_id: line.id,
                                char_col,
                            });
                        }
                        if row_resp.drag_stopped_by(PointerButton::Primary) {
                            any_drag_stopped = true;
                        }

                        visible_galleys.push((visible_row, line.id, galley, line_text_left));
                    }

                    (
                        list_top_y,
                        row_stride,
                        visible_galleys,
                        drag_started_cursor,
                        clicked_cursor,
                        any_drag_stopped,
                    )
                });

            let (
                list_top_y,
                row_stride,
                visible_galleys,
                drag_started_cursor,
                clicked_cursor,
                any_drag_stopped,
            ) = scroll_output.inner;
            let scrolled_text_left_x = visible_galleys.first().map_or(
                text_left_x - scroll_output.state.clamped_offset().x,
                |(_, _, _, x)| *x,
            );

            // Selection transitions are initiated strictly by hit-tested row responses (never
            // raw global `primary_pressed` over popups or scrollbars).
            if let Some(cursor) = drag_started_cursor {
                state.selection.anchor = Some(cursor);
                state.selection.head = Some(cursor);
                state.selection.dragging = true;
                ctx.memory_mut(|m| {
                    if let Some(focused) = m.focused() {
                        m.surrender_focus(focused);
                    }
                });
            } else if let Some(cursor) = clicked_cursor {
                state.selection.anchor = Some(cursor);
                state.selection.head = Some(cursor);
                state.selection.dragging = false;
                ctx.memory_mut(|m| {
                    if let Some(focused) = m.focused() {
                        m.surrender_focus(focused);
                    }
                });
            }

            if state.selection.dragging {
                let (primary_down, interact_pos) =
                    ctx.input(|i| (i.pointer.primary_down(), i.pointer.interact_pos()));

                if any_drag_stopped || !primary_down {
                    state.selection.dragging = false;
                } else if let Some(pos) = interact_pos
                    && let Some(row_idx) =
                        pointer_to_row_index(pos.y, list_top_y, row_stride, total_rows)
                {
                    let head_cursor = if let Some((_, line_id, galley, line_text_left)) =
                        visible_galleys.iter().find(|(r, _, _, _)| *r == row_idx)
                    {
                        let local_x = (pos.x - *line_text_left).max(0.0);
                        let char_col: usize = galley
                            .cursor_from_pos(Vec2::new(local_x, row_height * 0.5))
                            .index
                            .into();
                        Some(TextCursor {
                            line_id: *line_id,
                            char_col,
                        })
                    } else {
                        buffer.visible_line(row_idx).map(|line| {
                            let text = format_sanitized_display_line(
                                line,
                                state.display_mode,
                                state.show_timestamp,
                            );
                            let char_len = text.chars().count();
                            let char_col = pointer_x_to_char_col(
                                pos.x,
                                scrolled_text_left_x,
                                mono_char_width,
                                char_len,
                            );
                            TextCursor {
                                line_id: line.id,
                                char_col,
                            }
                        })
                    };
                    if let Some(cursor) = head_cursor {
                        state.selection.head = Some(cursor);
                    }
                }
            }
        });

    actions
}

fn copy_active_selection(
    ctx: &egui::Context,
    state: &TerminalPanelState,
    buffer: &TerminalBuffer,
) -> Option<TerminalAction> {
    let (start, end) = state.selection.ordered()?;
    let extracted =
        buffer.extract_visible_selection(start, end, state.display_mode, state.show_timestamp);
    if extracted.is_empty() {
        return None;
    }
    let char_count = extracted.chars().count();
    ctx.copy_text(extracted);
    Some(TerminalAction::CopiedToClipboard { char_count })
}

fn render_empty_or_state_placeholder(
    ui: &mut egui::Ui,
    buffer: &TerminalBuffer,
    transport_state: &TransportState,
    available_port_count: usize,
    palette: &ThemePalette,
    #[cfg(test)] probe: &mut Option<&mut TerminalLayoutProbe>,
) {
    let wrap_width = (ui.available_width() - 16.0).max(160.0);
    ui.centered_and_justified(|ui| {
        ui.vertical_centered(|ui| {
            ui.set_max_width(wrap_width);
            if !buffer.filter().is_empty() && !buffer.lines().is_empty() {
                ui.add(
                    egui::Label::new(
                        RichText::new(format!("没有匹配关键字 \"{}\" 的日志行", buffer.filter()))
                            .color(palette.text_muted),
                    )
                    .wrap(),
                );
                return;
            }

            match transport_state {
                TransportState::Connecting => {
                    ui.add(
                        egui::Label::new(
                            RichText::new("正在打开串口并启动后台全双工 I/O 线程...")
                                .strong()
                                .color(palette.tx_amber),
                        )
                        .wrap(),
                    );
                }
                TransportState::Connected => {
                    ui.add(
                        egui::Label::new(
                            RichText::new("串口已连接 — 等待接收数据...").color(palette.rx_green),
                        )
                        .wrap(),
                    );
                }
                TransportState::Error(err) => {
                    ui.label(
                        RichText::new("串口通信异常")
                            .strong()
                            .color(palette.alert_red),
                    );
                    ui.add_space(theme::GRID_UNIT * 0.5);
                    ui.add(
                        egui::Label::new(RichText::new(err.to_string()).color(palette.text_muted))
                            .wrap(),
                    );
                }
                TransportState::Disconnected => {
                    if available_port_count == 0 {
                        ui.label(
                            RichText::new("未检测到可用串口设备")
                                .strong()
                                .color(palette.text_primary),
                        );
                        ui.add_space(theme::GRID_UNIT * 0.5);
                        let hint_resp = ui.add(
                            egui::Label::new(
                                RichText::new(
                                    "请插入 USB 转串口适配器 (CH340 / CP2102 / FT232) 后点击顶部「刷新」",
                                )
                                .color(palette.text_muted),
                            )
                            .wrap(),
                        );
                        #[cfg(test)]
                        if let Some(p) = probe.as_deref_mut() {
                            p.empty_hint_rect = Some(hint_resp.rect);
                        }
                        #[cfg(not(test))]
                        drop(hint_resp);
                    } else {
                        let hint_resp = ui.add(
                            egui::Label::new(
                                RichText::new(format!(
                                    "已发现 {available_port_count} 个串口设备 — 请在顶部选择参数并点击「打开串口」"
                                ))
                                .color(palette.text_muted),
                            )
                            .wrap(),
                        );
                        #[cfg(test)]
                        if let Some(p) = probe.as_deref_mut() {
                            p.empty_hint_rect = Some(hint_resp.rect);
                        }
                        #[cfg(not(test))]
                        drop(hint_resp);
                    }
                }
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use baudcraft_core::RawChunk;

    use super::*;

    #[test]
    fn test_pointer_to_row_index_mapping_and_clamping() {
        assert_eq!(pointer_to_row_index(100.0, 50.0, 20.0, 0), None);
        assert_eq!(pointer_to_row_index(100.0, 50.0, 0.0, 10), None);
        assert_eq!(pointer_to_row_index(100.0, 50.0, -5.0, 10), None);
        assert_eq!(pointer_to_row_index(f32::NAN, 50.0, 20.0, 10), None);

        // Above list top clamps to row 0
        assert_eq!(pointer_to_row_index(10.0, 50.0, 20.0, 5), Some(0));
        // Inside rows
        assert_eq!(pointer_to_row_index(50.0, 50.0, 20.0, 5), Some(0));
        assert_eq!(pointer_to_row_index(75.0, 50.0, 20.0, 5), Some(1));
        assert_eq!(pointer_to_row_index(130.0, 50.0, 20.0, 5), Some(4));
        // Below list bottom clamps to last row
        assert_eq!(pointer_to_row_index(999.0, 50.0, 20.0, 5), Some(4));
    }

    #[test]
    fn test_pointer_x_to_char_col_clamping_and_edge_cases() {
        assert_eq!(pointer_x_to_char_col(50.0, 20.0, 8.0, 0), 0);
        assert_eq!(pointer_x_to_char_col(50.0, 20.0, 0.0, 10), 0);
        assert_eq!(pointer_x_to_char_col(10.0, 20.0, 8.0, 10), 0);
        assert_eq!(pointer_x_to_char_col(20.0, 20.0, 8.0, 10), 0);
        assert_eq!(pointer_x_to_char_col(28.0, 20.0, 8.0, 10), 1);
        assert_eq!(pointer_x_to_char_col(44.0, 20.0, 8.0, 10), 3);
        assert_eq!(pointer_x_to_char_col(500.0, 20.0, 8.0, 10), 10);
    }

    #[test]
    fn test_selection_col_range_forward_reverse_and_cross_row_extract() {
        let mut buf = TerminalBuffer::new(100, 1024 * 1024);
        buf.push_chunk(&RawChunk {
            timestamp_ns: 0,
            direction: Direction::Rx,
            data: b"ALPHA\nBETA_LINE\nGAMMA\n".to_vec(),
        });

        // Reverse drag from line 2 col 3 up to line 0 col 2
        let anchor = TextCursor {
            line_id: 2,
            char_col: 3,
        };
        let head = TextCursor {
            line_id: 0,
            char_col: 2,
        };

        assert_eq!(
            selection_col_range_for_line(anchor, head, 0, 5),
            Some((2, 5))
        );
        assert_eq!(
            selection_col_range_for_line(anchor, head, 1, 9),
            Some((0, 9))
        );
        assert_eq!(
            selection_col_range_for_line(anchor, head, 2, 5),
            Some((0, 3))
        );
        assert_eq!(selection_col_range_for_line(anchor, head, 3, 5), None);

        let mut sel = TerminalSelection {
            anchor: Some(anchor),
            head: Some(head),
            dragging: false,
        };
        let (start, end) = sel.ordered().expect("non-empty selection");
        assert_eq!(
            buf.extract_selection(start, end, DisplayMode::Ascii, false),
            "PHA\nBETA_LINE\nGAM"
        );

        sel.clear();
        assert!(!sel.has_selection());
    }

    #[test]
    fn test_sanitized_display_preserves_char_length_for_selection_alignment() {
        let mut buf = TerminalBuffer::new(10, 4096);
        buf.push_chunk(&RawChunk {
            timestamp_ns: 0,
            direction: Direction::Rx,
            data: "A\u{E001}B测试\n".as_bytes().to_vec(),
        });
        let line = &buf.lines()[0];
        let rendered = format_sanitized_display_line(line, DisplayMode::Ascii, false);
        assert_eq!(rendered.as_ref(), "A·B测试");
        assert_eq!(
            rendered.chars().count(),
            line.as_ascii_text().chars().count()
        );
    }

    #[test]
    fn test_prune_expired_selection_clears_after_ring_buffer_eviction_or_empty_view() {
        let mut buf = TerminalBuffer::new(3, 1024 * 1024);
        buf.push_chunk(&RawChunk {
            timestamp_ns: 0,
            direction: Direction::Rx,
            data: b"L0\nL1\nL2\n".to_vec(),
        });
        assert_eq!(buf.base_line_id(), 0);

        let mut sel = TerminalSelection {
            anchor: Some(TextCursor {
                line_id: 0,
                char_col: 0,
            }),
            head: Some(TextCursor {
                line_id: 1,
                char_col: 2,
            }),
            dragging: false,
        };

        // Partial eviction: line 0 evicted (base_line_id == 1), line 1 still present -> keep selection.
        buf.push_chunk(&RawChunk {
            timestamp_ns: 1,
            direction: Direction::Rx,
            data: b"L3\n".to_vec(),
        });
        assert_eq!(buf.base_line_id(), 1);
        sel.prune_expired(&buf);
        assert!(sel.has_selection());

        // Full eviction while dragging: must NOT clear mid-drag.
        sel.dragging = true;
        buf.push_chunk(&RawChunk {
            timestamp_ns: 2,
            direction: Direction::Rx,
            data: b"L4\nL5\n".to_vec(),
        });
        assert_eq!(buf.base_line_id(), 3);
        sel.prune_expired(&buf);
        assert!(sel.has_selection());

        // Once dragging stops, end.line_id (1) < base_line_id (3) -> auto-cleared!
        sel.dragging = false;
        sel.prune_expired(&buf);
        assert!(!sel.has_selection());
        assert_eq!(sel.anchor, None);
        assert_eq!(sel.head, None);

        // Selection on surviving lines cleared if visible_len becomes 0 (e.g. non-matching filter).
        sel.anchor = Some(TextCursor {
            line_id: 3,
            char_col: 0,
        });
        sel.head = Some(TextCursor {
            line_id: 4,
            char_col: 2,
        });
        buf.set_filter("NO_SUCH_KEYWORD");
        assert_eq!(buf.visible_len(), 0);
        sel.prune_expired(&buf);
        assert!(!sel.has_selection());
    }

    #[test]
    fn test_terminal_header_responsive_layout_keeps_actions_single_row_at_1280_split() {
        let scenarios = [
            // (label, pane_width, filter_text, expect_rows)
            ("split_920_left_empty", 430.0_f32, "", 2usize),
            ("split_920_left_filtered", 430.0_f32, "ERR", 2usize),
            ("split_1280_left_empty", 580.0_f32, "", 1usize),
            ("split_1280_left_filtered", 580.0_f32, "ERR", 2usize),
            ("split_1600_left_empty", 720.0_f32, "", 1usize),
            ("split_1600_left_filtered", 720.0_f32, "ERR", 1usize),
            ("split_1920_left_filtered", 880.0_f32, "ERR", 1usize),
        ];

        for (label, pane_width, filter_text, expected_rows) in scenarios {
            let ctx = egui::Context::default();
            theme::install_fonts_and_theme(&ctx, crate::theme::ThemeMode::Light);
            let palette = ThemePalette::for_mode(crate::theme::ThemeMode::Light);
            let mut state = TerminalPanelState {
                filter_input: filter_text.to_string(),
                ..TerminalPanelState::default()
            };
            let mut buffer = TerminalBuffer::new(128, 64 * 1024);
            if !filter_text.is_empty() {
                buffer.push_chunk(&RawChunk {
                    timestamp_ns: 0,
                    direction: Direction::Rx,
                    data: b"OK 1\nERR timeout\nOK 2\n".to_vec(),
                });
                buffer.set_filter(filter_text);
            }
            let mut probe = TerminalLayoutProbe::default();
            let screen_rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(pane_width, 400.0));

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
                        render_terminal_panel_inner(
                            ui,
                            &mut state,
                            &mut buffer,
                            &TransportState::Disconnected,
                            0,
                            &palette,
                            Some(&mut probe),
                        )
                    });
            });
            out.textures_delta.clear();

            // Strictly assert against fixed `screen_rect` (never self-expanding CentralPanel rect)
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

            // Copy & Clear must always stay paired on the same row as the filter box
            let filter_y = probe
                .rect_of("filter_input")
                .expect("filter_input")
                .center()
                .y;
            let copy_y = probe.rect_of("copy_btn").expect("copy_btn").center().y;
            let clear_y = probe.rect_of("clear_btn").expect("clear_btn").center().y;
            assert!(
                (copy_y - filter_y).abs() < 6.0 && (clear_y - copy_y).abs() < 6.0,
                "{label}: filter ({filter_y}), copy ({copy_y}), and clear ({clear_y}) split across rows!"
            );

            assert_eq!(
                probe.row_count(),
                expected_rows,
                "{label}: expected {expected_rows} terminal header row(s), got {} (controls={:?})",
                probe.row_count(),
                probe.controls
            );

            // Empty-state guidance text must wrap inside `screen_rect` with zero right clipping
            if let Some(hint_rect) = probe.empty_hint_rect {
                assert!(
                    hint_rect.left() >= screen_rect.left() - 0.5
                        && hint_rect.right() <= screen_rect.right() + 0.5,
                    "{label}: empty-state hint overflowed right edge! hint_rect={hint_rect:?}, screen={screen_rect:?}"
                );
            }
        }
    }

    #[test]
    fn test_terminal_panel_hex_mode_filter_syncs_display_mode_and_matches_hex_bytes() {
        for mode in [
            crate::theme::ThemeMode::Light,
            crate::theme::ThemeMode::Dark,
        ] {
            let ctx = egui::Context::default();
            theme::install_fonts_and_theme(&ctx, mode);
            let palette = ThemePalette::for_mode(mode);

            let mut buffer = TerminalBuffer::new(128, 64 * 1024);
            // Push binary frame matching "AA 55", non-matching frame, and a long 96-byte frame
            // to exercise horizontal scrolling inside `ScrollArea::both()`.
            buffer.push_chunk(&RawChunk {
                timestamp_ns: 1_000_000,
                direction: Direction::Rx,
                data: vec![0xAA, 0x55, 0x01, 0x02, b'\n'],
            });
            buffer.push_chunk(&RawChunk {
                timestamp_ns: 2_000_000,
                direction: Direction::Rx,
                data: vec![0xDE, 0xAD, 0xBE, 0xEF, b'\n'],
            });
            let mut long_frame = vec![0xAA, 0x55];
            long_frame.extend((0u8..96u8).map(|b| b.wrapping_mul(3)));
            long_frame.push(b'\n');
            buffer.push_chunk(&RawChunk {
                timestamp_ns: 3_000_000,
                direction: Direction::Rx,
                data: long_frame,
            });

            // Initially in ASCII mode with filter "aa 55" -> 0 matches
            let mut state = TerminalPanelState {
                display_mode: DisplayMode::Ascii,
                filter_input: "aa 55".to_string(),
                ..TerminalPanelState::default()
            };
            let screen_rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(430.0, 320.0));
            let mut probe = TerminalLayoutProbe::default();

            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen_rect),
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        render_terminal_panel_inner(
                            ui,
                            &mut state,
                            &mut buffer,
                            &TransportState::Connected,
                            1,
                            &palette,
                            Some(&mut probe),
                        )
                    });
                },
            );
            out.textures_delta.clear();
            assert_eq!(buffer.filter_mode(), DisplayMode::Ascii);
            assert_eq!(buffer.visible_len(), 0);

            // Switch to HEX mode -> render syncs buffer filter mode to Hex and matches both AA 55 frames
            state.display_mode = DisplayMode::Hex;
            probe = TerminalLayoutProbe::default();
            let mut out2 = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen_rect),
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        render_terminal_panel_inner(
                            ui,
                            &mut state,
                            &mut buffer,
                            &TransportState::Connected,
                            1,
                            &palette,
                            Some(&mut probe),
                        )
                    });
                },
            );
            out2.textures_delta.clear();

            assert_eq!(buffer.filter_mode(), DisplayMode::Hex);
            assert_eq!(
                buffer.visible_len(),
                2,
                "{mode:?}: HEX-mode filter 'aa 55' must match both binary frames containing AA 55"
            );
            let first = buffer.visible_line(0).expect("first matched HEX line");
            assert_eq!(&first.raw_bytes()[..4], &[0xAA, 0x55, 0x01, 0x02]);

            for (name, rect) in &probe.controls {
                assert!(
                    rect.left() >= screen_rect.left() - 0.5
                        && rect.right() <= screen_rect.right() + 0.5,
                    "{mode:?}: header control '{name}' overflowed screen_rect: {rect:?}"
                );
            }
        }
    }
}
