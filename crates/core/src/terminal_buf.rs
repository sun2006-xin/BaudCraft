use std::borrow::Cow;
use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

use crate::hex::format_hex_upper;
use crate::types::{Direction, RawChunk};

pub const DEFAULT_MAX_LINES: usize = 50_000;
pub const DEFAULT_MAX_BYTES: usize = 10 * 1024 * 1024;
pub const MAX_LINE_BYTES: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum DisplayMode {
    #[default]
    Ascii,
    Hex,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TextCursor {
    pub line_id: u64,
    pub char_col: usize,
}

#[must_use]
pub fn format_timestamp_prefix(timestamp_ns: u64) -> String {
    let total_ms = timestamp_ns / 1_000_000;
    let millis = total_ms % 1_000;
    let total_secs = total_ms / 1_000;
    let secs = total_secs % 60;
    let mins = (total_secs / 60) % 60;
    let hours = (total_secs / 3_600) % 24;
    format!("[{hours:02}:{mins:02}:{secs:02}.{millis:03}] ")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalLine {
    pub id: u64,
    pub timestamp_ns: u64,
    pub direction: Direction,
    raw: Vec<u8>,
    ascii_cache: String,
}

impl TerminalLine {
    fn new(id: u64, timestamp_ns: u64, direction: Direction) -> Self {
        Self {
            id,
            timestamp_ns,
            direction,
            raw: Vec::new(),
            ascii_cache: String::new(),
        }
    }

    #[must_use]
    pub fn as_ascii_text(&self) -> &str {
        &self.ascii_cache
    }

    #[must_use]
    pub fn raw_bytes(&self) -> &[u8] {
        &self.raw
    }

    #[must_use]
    pub fn format_hex(&self) -> String {
        format_hex_upper(&self.raw)
    }

    #[must_use]
    pub fn format_line(&self, mode: DisplayMode, show_timestamp: bool) -> String {
        self.display_cow(mode, show_timestamp).into_owned()
    }

    fn display_cow(&self, mode: DisplayMode, show_timestamp: bool) -> Cow<'_, str> {
        if !show_timestamp {
            return match mode {
                DisplayMode::Ascii => Cow::Borrowed(&self.ascii_cache),
                DisplayMode::Hex => Cow::Owned(self.format_hex()),
            };
        }

        let mut rendered = format_timestamp_prefix(self.timestamp_ns);
        match mode {
            DisplayMode::Ascii => rendered.push_str(&self.ascii_cache),
            DisplayMode::Hex => rendered.push_str(&self.format_hex()),
        }
        Cow::Owned(rendered)
    }
}

#[derive(Debug)]
pub struct TerminalBuffer {
    max_lines: usize,
    max_bytes: usize,
    stored_bytes: usize,
    base_line_id: u64,
    next_line_id: u64,
    lines: VecDeque<TerminalLine>,
    /// Whether bytes have been emitted on the current logical line since the last delimiter.
    in_logical_line: bool,
    /// Whether `self.lines.back()` is currently open for appending bytes.
    tail_line_open: bool,
    /// Whether the current physical segment exceeded capacity (`max_lines == 0` or `> max_bytes`)
    /// and was evicted, suppressing trailing fragment creation until the segment ends or wraps.
    tail_segment_dropped: bool,
    /// Raw byte count accumulated in the current `MAX_LINE_BYTES` physical segment.
    segment_bytes: usize,
    active_direction: Option<Direction>,
    pending_cr: bool,
    pending_cr_line_id: Option<u64>,
    pending_utf8: [u8; 4],
    pending_utf8_len: usize,
    pending_utf8_ts: u64,
    filter: String,
    filter_mode: DisplayMode,
    normalized_hex_filter: String,
    filtered_indices: VecDeque<u64>,
}

impl Default for TerminalBuffer {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_LINES, DEFAULT_MAX_BYTES)
    }
}

impl TerminalBuffer {
    #[must_use]
    pub fn new(max_lines: usize, max_bytes: usize) -> Self {
        Self {
            max_lines,
            max_bytes,
            stored_bytes: 0,
            base_line_id: 0,
            next_line_id: 0,
            lines: VecDeque::new(),
            in_logical_line: false,
            tail_line_open: false,
            tail_segment_dropped: false,
            segment_bytes: 0,
            active_direction: None,
            pending_cr: false,
            pending_cr_line_id: None,
            pending_utf8: [0; 4],
            pending_utf8_len: 0,
            pending_utf8_ts: 0,
            filter: String::new(),
            filter_mode: DisplayMode::Ascii,
            normalized_hex_filter: String::new(),
            filtered_indices: VecDeque::new(),
        }
    }

    #[must_use]
    pub fn max_lines(&self) -> usize {
        self.max_lines
    }

    #[must_use]
    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    #[must_use]
    pub fn current_bytes(&self) -> usize {
        self.stored_bytes
    }

    #[must_use]
    pub fn base_line_id(&self) -> u64 {
        self.base_line_id
    }

    #[must_use]
    pub fn lines(&self) -> &VecDeque<TerminalLine> {
        &self.lines
    }

    #[must_use]
    pub fn line_by_id(&self, line_id: u64) -> Option<&TerminalLine> {
        let offset = line_id.checked_sub(self.base_line_id)?;
        let idx = usize::try_from(offset).ok()?;
        self.lines.get(idx)
    }

    #[must_use]
    pub fn filter(&self) -> &str {
        &self.filter
    }

    #[must_use]
    pub fn filter_mode(&self) -> DisplayMode {
        self.filter_mode
    }

    pub fn clear(&mut self) {
        self.lines.clear();
        self.filtered_indices.clear();
        self.stored_bytes = 0;
        self.base_line_id = self.next_line_id;
        self.in_logical_line = false;
        self.tail_line_open = false;
        self.tail_segment_dropped = false;
        self.segment_bytes = 0;
        self.active_direction = None;
        self.pending_cr = false;
        self.pending_cr_line_id = None;
        self.pending_utf8_len = 0;
        self.pending_utf8_ts = 0;
    }

    pub fn set_filter(&mut self, filter: &str) {
        self.set_filter_with_mode(filter, self.filter_mode);
    }

    pub fn set_filter_with_mode(&mut self, filter: &str, mode: DisplayMode) {
        if self.filter == filter && self.filter_mode == mode {
            return;
        }
        self.filter.clear();
        self.filter.push_str(filter);
        self.filter_mode = mode;
        self.normalized_hex_filter = if mode == DisplayMode::Hex && !filter.is_empty() {
            normalize_hex_query(filter)
        } else {
            String::new()
        };
        self.rebuild_filter_index();
    }

    fn rebuild_filter_index(&mut self) {
        self.filtered_indices.clear();

        if self.filter.is_empty() {
            return;
        }

        for line in &self.lines {
            if line_matches_filter(
                line,
                &self.filter,
                &self.normalized_hex_filter,
                self.filter_mode,
            ) {
                self.filtered_indices.push_back(line.id);
            }
        }
    }

    #[must_use]
    pub fn visible_len(&self) -> usize {
        if self.filter.is_empty() {
            self.lines.len()
        } else {
            self.filtered_indices.len()
        }
    }

    #[must_use]
    pub fn visible_line(&self, visible_row: usize) -> Option<&TerminalLine> {
        if self.filter.is_empty() {
            self.lines.get(visible_row)
        } else {
            let line_id = *self.filtered_indices.get(visible_row)?;
            self.line_by_id(line_id)
        }
    }

    #[must_use]
    pub fn filtered_line_indices(&self) -> Vec<usize> {
        if self.filter.is_empty() {
            return (0..self.lines.len()).collect();
        }
        self.filtered_indices
            .iter()
            .filter_map(|&id| {
                let offset = id.checked_sub(self.base_line_id)?;
                let idx = usize::try_from(offset).ok()?;
                (idx < self.lines.len()).then_some(idx)
            })
            .collect()
    }

    pub fn push_chunk(&mut self, chunk: &RawChunk) {
        if chunk.data.is_empty() {
            return;
        }

        if let Some(prev_dir) = self.active_direction
            && prev_dir != chunk.direction
        {
            self.flush_pending_utf8(prev_dir);
            self.pending_cr = false;
            self.pending_cr_line_id = None;
            self.close_logical_line();
        }
        self.active_direction = Some(chunk.direction);

        for &byte in &chunk.data {
            if self.pending_cr {
                self.pending_cr = false;
                let cr_line_id = self.pending_cr_line_id.take();
                if byte == b'\n' {
                    if let Some(target_id) = cr_line_id {
                        self.append_lf_to_closed_cr_line(target_id);
                    }
                    continue;
                }
            }

            match byte {
                b'\r' => {
                    self.flush_pending_utf8(chunk.direction);
                    if !self.in_logical_line {
                        self.push_empty_line(chunk.timestamp_ns, chunk.direction);
                    }
                    let closed_id = self.append_delimiter_byte(b'\r');
                    self.close_logical_line();
                    self.pending_cr = true;
                    self.pending_cr_line_id = closed_id;
                }
                b'\n' => {
                    self.flush_pending_utf8(chunk.direction);
                    if !self.in_logical_line {
                        self.push_empty_line(chunk.timestamp_ns, chunk.direction);
                    }
                    self.append_delimiter_byte(b'\n');
                    self.close_logical_line();
                }
                _ => {
                    self.feed_content_byte(byte, chunk.timestamp_ns, chunk.direction);
                }
            }
        }

        if self.tail_line_open {
            self.index_tail_line_if_matching();
            self.evict_if_needed();
        }
    }

    #[must_use]
    pub fn extract_selection(
        &self,
        start: TextCursor,
        end: TextCursor,
        mode: DisplayMode,
        show_timestamp: bool,
    ) -> String {
        if self.lines.is_empty() {
            return String::new();
        }

        let (norm_start, norm_end) = if end < start {
            (end, start)
        } else {
            (start, end)
        };

        let first_id = self.base_line_id;
        let last_id = self.base_line_id + (self.lines.len() as u64) - 1;

        if norm_end.line_id < first_id || norm_start.line_id > last_id {
            return String::new();
        }

        let clamped_start = if norm_start.line_id < first_id {
            TextCursor {
                line_id: first_id,
                char_col: 0,
            }
        } else {
            norm_start
        };

        let clamped_end = if norm_end.line_id > last_id {
            TextCursor {
                line_id: last_id,
                char_col: usize::MAX,
            }
        } else {
            norm_end
        };

        let start_idx = (clamped_start.line_id - first_id) as usize;
        let end_idx = (clamped_end.line_id - first_id) as usize;

        if start_idx == end_idx {
            let Some(line) = self.lines.get(start_idx) else {
                return String::new();
            };
            let rendered = line.display_cow(mode, show_timestamp);
            let start_byte = char_col_to_byte_offset(&rendered, clamped_start.char_col);
            let end_byte = char_col_to_byte_offset(&rendered, clamped_end.char_col);
            if start_byte >= end_byte {
                return String::new();
            }
            return rendered[start_byte..end_byte].to_owned();
        }

        let mut out = String::new();
        for idx in start_idx..=end_idx {
            let Some(line) = self.lines.get(idx) else {
                break;
            };
            if idx > start_idx {
                out.push('\n');
            }
            let rendered = line.display_cow(mode, show_timestamp);
            if idx == start_idx {
                let start_byte = char_col_to_byte_offset(&rendered, clamped_start.char_col);
                out.push_str(&rendered[start_byte..]);
            } else if idx == end_idx {
                let end_byte = char_col_to_byte_offset(&rendered, clamped_end.char_col);
                out.push_str(&rendered[..end_byte]);
            } else {
                out.push_str(&rendered);
            }
        }
        out
    }

    /// Extracts selected text across **currently visible** lines only.
    ///
    /// When no keyword filter is active, this behaves identically to [`Self::extract_selection`].
    /// When a filter is active, intermediate lines hidden by the filter are skipped so cross-row
    /// clipboard copy matches exactly what is displayed in the filtered virtual list.
    #[must_use]
    pub fn extract_visible_selection(
        &self,
        start: TextCursor,
        end: TextCursor,
        mode: DisplayMode,
        show_timestamp: bool,
    ) -> String {
        if self.filter.is_empty() {
            return self.extract_selection(start, end, mode, show_timestamp);
        }
        if self.lines.is_empty() || self.filtered_indices.is_empty() {
            return String::new();
        }

        let (norm_start, norm_end) = if end < start {
            (end, start)
        } else {
            (start, end)
        };

        let first_id = self.base_line_id;
        let last_id = self.base_line_id + (self.lines.len() as u64) - 1;

        if norm_end.line_id < first_id || norm_start.line_id > last_id {
            return String::new();
        }

        let clamped_start = if norm_start.line_id < first_id {
            TextCursor {
                line_id: first_id,
                char_col: 0,
            }
        } else {
            norm_start
        };

        let clamped_end = if norm_end.line_id > last_id {
            TextCursor {
                line_id: last_id,
                char_col: usize::MAX,
            }
        } else {
            norm_end
        };

        let start_pos = self
            .filtered_indices
            .binary_search(&clamped_start.line_id)
            .unwrap_or_else(|idx| idx);

        let mut out = String::new();
        let mut emitted = false;

        for pos in start_pos..self.filtered_indices.len() {
            let id = self.filtered_indices[pos];
            if id > clamped_end.line_id {
                break;
            }
            let Some(line) = self.line_by_id(id) else {
                continue;
            };
            let rendered = line.display_cow(mode, show_timestamp);

            if clamped_start.line_id == clamped_end.line_id {
                let start_byte = char_col_to_byte_offset(&rendered, clamped_start.char_col);
                let end_byte = char_col_to_byte_offset(&rendered, clamped_end.char_col);
                if start_byte < end_byte {
                    out.push_str(&rendered[start_byte..end_byte]);
                }
                break;
            }

            if emitted {
                out.push('\n');
            }
            emitted = true;

            if id == clamped_start.line_id {
                let start_byte = char_col_to_byte_offset(&rendered, clamped_start.char_col);
                out.push_str(&rendered[start_byte..]);
            } else if id == clamped_end.line_id {
                let end_byte = char_col_to_byte_offset(&rendered, clamped_end.char_col);
                out.push_str(&rendered[..end_byte]);
            } else {
                out.push_str(&rendered);
            }
        }

        out
    }

    fn feed_content_byte(&mut self, byte: u8, ts_ns: u64, dir: Direction) {
        if self.pending_utf8_len == 0 && byte.is_ascii() {
            let buf = [byte];
            if let Ok(ascii_str) = std::str::from_utf8(&buf) {
                self.append_decoded_unit(&buf, ascii_str, ts_ns, dir);
            }
            return;
        }

        if self.pending_utf8_len == 0 {
            self.pending_utf8_ts = ts_ns;
        }
        self.pending_utf8[self.pending_utf8_len] = byte;
        self.pending_utf8_len += 1;

        while self.pending_utf8_len > 0 {
            match std::str::from_utf8(&self.pending_utf8[..self.pending_utf8_len]) {
                Ok(_) => {
                    let raw_copy = self.pending_utf8;
                    let len = self.pending_utf8_len;
                    let unit_ts = self.pending_utf8_ts;
                    self.pending_utf8_len = 0;
                    if let Ok(valid_str) = std::str::from_utf8(&raw_copy[..len]) {
                        self.append_decoded_unit(&raw_copy[..len], valid_str, unit_ts, dir);
                    }
                    break;
                }
                Err(err) => {
                    if err.valid_up_to() > 0 {
                        let valid_len = err.valid_up_to();
                        let raw_copy = self.pending_utf8;
                        let unit_ts = self.pending_utf8_ts;
                        self.consume_pending_prefix(valid_len, ts_ns);
                        if let Ok(valid_str) = std::str::from_utf8(&raw_copy[..valid_len]) {
                            self.append_decoded_unit(
                                &raw_copy[..valid_len],
                                valid_str,
                                unit_ts,
                                dir,
                            );
                        }
                        continue;
                    }

                    match err.error_len() {
                        None => {
                            // Valid incomplete UTF-8 prefix (1..=3 bytes); await continuation bytes.
                            break;
                        }
                        Some(err_len) => {
                            let raw_copy = self.pending_utf8;
                            let unit_ts = self.pending_utf8_ts;
                            self.consume_pending_prefix(err_len, ts_ns);
                            self.append_decoded_unit(
                                &raw_copy[..err_len],
                                "\u{FFFD}",
                                unit_ts,
                                dir,
                            );
                        }
                    }
                }
            }
        }
    }

    fn consume_pending_prefix(&mut self, count: usize, fallback_ts_ns: u64) {
        let remaining = self.pending_utf8_len.saturating_sub(count);
        if remaining > 0 {
            self.pending_utf8
                .copy_within(count..self.pending_utf8_len, 0);
            self.pending_utf8_ts = fallback_ts_ns;
        }
        self.pending_utf8_len = remaining;
    }

    fn flush_pending_utf8(&mut self, dir: Direction) {
        if self.pending_utf8_len == 0 {
            return;
        }
        let raw_copy = self.pending_utf8;
        let len = self.pending_utf8_len;
        let unit_ts = self.pending_utf8_ts;
        self.pending_utf8_len = 0;
        self.append_decoded_unit(&raw_copy[..len], "\u{FFFD}", unit_ts, dir);
    }

    fn append_decoded_unit(
        &mut self,
        unit_raw: &[u8],
        unit_text: &str,
        ts_ns: u64,
        dir: Direction,
    ) {
        self.in_logical_line = true;

        if self.segment_bytes + unit_raw.len() > MAX_LINE_BYTES {
            self.close_tail_line();
        }

        if self.tail_segment_dropped {
            self.segment_bytes += unit_raw.len();
            return;
        }

        if !self.tail_line_open {
            let id = self.next_line_id;
            self.next_line_id += 1;
            self.lines.push_back(TerminalLine::new(id, ts_ns, dir));
            self.tail_line_open = true;
            self.segment_bytes = 0;
        }

        self.segment_bytes += unit_raw.len();
        if let Some(tail) = self.lines.back_mut() {
            tail.raw.extend_from_slice(unit_raw);
            tail.ascii_cache.push_str(unit_text);
            self.stored_bytes += unit_raw.len();
        }

        self.evict_if_needed();
    }

    fn append_delimiter_byte(&mut self, byte: u8) -> Option<u64> {
        if self.tail_segment_dropped || !self.tail_line_open {
            return None;
        }
        let tail = self.lines.back_mut()?;
        tail.raw.push(byte);
        let id = tail.id;
        self.segment_bytes = self.segment_bytes.saturating_add(1);
        self.stored_bytes = self.stored_bytes.saturating_add(1);
        Some(id)
    }

    fn append_lf_to_closed_cr_line(&mut self, expected_line_id: u64) {
        let Some(tail) = self.lines.back_mut() else {
            return;
        };
        if tail.id != expected_line_id {
            return;
        }
        tail.raw.push(b'\n');
        self.stored_bytes = self.stored_bytes.saturating_add(1);
        self.index_tail_line_if_matching();
        self.evict_if_needed();
    }

    fn push_empty_line(&mut self, ts_ns: u64, dir: Direction) {
        let id = self.next_line_id;
        self.next_line_id += 1;
        self.lines.push_back(TerminalLine::new(id, ts_ns, dir));
        self.in_logical_line = true;
        self.tail_line_open = true;
        self.tail_segment_dropped = false;
        self.segment_bytes = 0;
    }

    fn close_tail_line(&mut self) {
        if self.tail_line_open {
            self.index_tail_line_if_matching();
            self.tail_line_open = false;
            self.evict_if_needed();
        }
        self.tail_segment_dropped = false;
        self.segment_bytes = 0;
    }

    fn close_logical_line(&mut self) {
        self.close_tail_line();
        self.in_logical_line = false;
    }

    fn index_tail_line_if_matching(&mut self) {
        if self.filter.is_empty() {
            return;
        }
        let Some(tail) = self.lines.back() else {
            return;
        };
        if self.filtered_indices.back().copied() != Some(tail.id)
            && line_matches_filter(
                tail,
                &self.filter,
                &self.normalized_hex_filter,
                self.filter_mode,
            )
        {
            self.filtered_indices.push_back(tail.id);
        }
    }

    fn evict_if_needed(&mut self) {
        while !self.lines.is_empty()
            && (self.lines.len() > self.max_lines || self.stored_bytes > self.max_bytes)
        {
            if let Some(evicted) = self.lines.pop_front() {
                self.stored_bytes = self.stored_bytes.saturating_sub(evicted.raw.len());
                self.base_line_id = evicted.id + 1;
            }
        }

        if self.lines.is_empty() {
            if self.tail_line_open {
                self.tail_line_open = false;
                self.tail_segment_dropped = true;
            }
            self.base_line_id = self.next_line_id;
        }

        while let Some(&front_id) = self.filtered_indices.front() {
            if front_id < self.base_line_id {
                self.filtered_indices.pop_front();
            } else {
                break;
            }
        }
    }
}

fn normalize_hex_query(query: &str) -> String {
    let mut out = String::with_capacity(query.len().saturating_add(query.len() / 2));
    for (idx, token) in query.split_whitespace().enumerate() {
        if idx > 0 {
            out.push(' ');
        }
        if token.len() > 2 && token.bytes().all(|b| b.is_ascii_hexdigit()) {
            for (chunk_idx, pair) in token.as_bytes().chunks(2).enumerate() {
                if chunk_idx > 0 {
                    out.push(' ');
                }
                for &b in pair {
                    out.push(char::from(b.to_ascii_uppercase()));
                }
            }
        } else {
            for ch in token.chars() {
                out.push(ch.to_ascii_uppercase());
            }
        }
    }
    out
}

fn line_matches_filter(
    line: &TerminalLine,
    raw_filter: &str,
    normalized_hex_filter: &str,
    mode: DisplayMode,
) -> bool {
    match mode {
        DisplayMode::Ascii => line.ascii_cache.contains(raw_filter),
        DisplayMode::Hex => {
            let hex = line.format_hex();
            if normalized_hex_filter.is_empty() {
                hex.contains(raw_filter)
            } else {
                hex.contains(normalized_hex_filter)
            }
        }
    }
}

fn char_col_to_byte_offset(text: &str, char_col: usize) -> usize {
    if char_col == 0 {
        return 0;
    }
    text.char_indices()
        .nth(char_col)
        .map_or(text.len(), |(byte_idx, _)| byte_idx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_utf8_multibyte_split_across_chunks() {
        let mut buf = TerminalBuffer::new(100, 1024 * 1024);
        let bytes = "波特工匠\n".as_bytes(); // '波' = 3 bytes
        buf.push_chunk(&RawChunk {
            timestamp_ns: 1_000,
            direction: Direction::Rx,
            data: bytes[..2].to_vec(),
        });
        buf.push_chunk(&RawChunk {
            timestamp_ns: 2_000,
            direction: Direction::Rx,
            data: bytes[2..].to_vec(),
        });
        assert_eq!(buf.lines().len(), 1);
        assert_eq!(buf.lines()[0].as_ascii_text(), "波特工匠");
    }

    #[test]
    fn test_crlf_split_across_chunks_single_line() {
        let mut buf = TerminalBuffer::new(100, 1024 * 1024);
        buf.push_chunk(&RawChunk {
            timestamp_ns: 1_000,
            direction: Direction::Rx,
            data: b"OK\r".to_vec(),
        });
        buf.push_chunk(&RawChunk {
            timestamp_ns: 2_000,
            direction: Direction::Rx,
            data: b"\nNEXT\r\n".to_vec(),
        });
        assert_eq!(buf.lines().len(), 2);
        assert_eq!(buf.lines()[0].as_ascii_text(), "OK");
        assert_eq!(buf.lines()[1].as_ascii_text(), "NEXT");
    }

    #[test]
    fn test_terminal_ring_evicts_by_lines_and_bytes_and_updates_filter() {
        let mut buf = TerminalBuffer::new(3, 1024);
        buf.set_filter("ERR");
        for line in ["INFO 1\n", "ERR 1\n", "INFO 2\n", "INFO 3\n", "ERR 2\n"] {
            buf.push_chunk(&RawChunk {
                timestamp_ns: 0,
                direction: Direction::Rx,
                data: line.as_bytes().to_vec(),
            });
        }
        assert_eq!(buf.lines().len(), 3);
        assert_eq!(buf.filtered_line_indices().len(), 1);
        assert_eq!(
            buf.lines()[buf.filtered_line_indices()[0]].as_ascii_text(),
            "ERR 2"
        );
    }

    #[test]
    fn test_extract_cross_row_selection() {
        let mut buf = TerminalBuffer::new(10, 1024);
        buf.push_chunk(&RawChunk {
            timestamp_ns: 0,
            direction: Direction::Rx,
            data: b"HELLO\nWORLD\nRUST\n".to_vec(),
        });
        let text = buf.extract_selection(
            TextCursor {
                line_id: 0,
                char_col: 2,
            },
            TextCursor {
                line_id: 2,
                char_col: 2,
            },
            DisplayMode::Ascii,
            false,
        );
        assert_eq!(text, "LLO\nWORLD\nRU");
    }

    #[test]
    fn test_utf8_4byte_emoji_split_into_single_byte_chunks() {
        let mut buf = TerminalBuffer::default();
        assert_eq!(buf.max_lines(), DEFAULT_MAX_LINES);
        assert_eq!(buf.max_bytes(), DEFAULT_MAX_BYTES);

        let rocket = "🚀!\n".as_bytes(); // '🚀' = [0xF0, 0x9F, 0x9A, 0x80]
        assert_eq!(rocket.len(), 6);

        for (i, &b) in rocket.iter().enumerate() {
            buf.push_chunk(&RawChunk {
                timestamp_ns: 1_000 + (i as u64) * 100,
                direction: Direction::Rx,
                data: vec![b],
            });
        }

        assert_eq!(buf.lines().len(), 1);
        assert_eq!(buf.lines()[0].as_ascii_text(), "🚀!");
        assert_eq!(buf.lines()[0].raw_bytes(), rocket);
        assert_eq!(buf.lines()[0].timestamp_ns, 1_000);
    }

    #[test]
    fn test_invalid_utf8_emits_replacement_without_swallowing_following_bytes() {
        let mut buf = TerminalBuffer::new(100, 1024);

        // 1) 2-byte prefix of '波' [0xE6, 0xB3] followed by ASCII 'A' in next chunk
        buf.push_chunk(&RawChunk {
            timestamp_ns: 100,
            direction: Direction::Rx,
            data: vec![0xE6, 0xB3],
        });
        buf.push_chunk(&RawChunk {
            timestamp_ns: 200,
            direction: Direction::Rx,
            data: b"A\n".to_vec(),
        });

        // 2) 3-byte prefix of '🚀' [0xF0, 0x9F, 0x9A] followed immediately by valid CJK '特'
        let mut second = vec![0xF0, 0x9F, 0x9A];
        second.extend_from_slice("特\n".as_bytes());
        buf.push_chunk(&RawChunk {
            timestamp_ns: 300,
            direction: Direction::Rx,
            data: second,
        });

        // 3) Truncated 2-byte lead [0xC2] directly before '\n'
        buf.push_chunk(&RawChunk {
            timestamp_ns: 400,
            direction: Direction::Rx,
            data: vec![0xC2, b'\n'],
        });

        assert_eq!(buf.lines().len(), 3);
        assert_eq!(buf.lines()[0].as_ascii_text(), "\u{FFFD}A");
        assert_eq!(buf.lines()[0].raw_bytes(), &[0xE6, 0xB3, b'A', b'\n']);
        assert_eq!(buf.lines()[1].as_ascii_text(), "\u{FFFD}特");
        assert_eq!(buf.lines()[2].as_ascii_text(), "\u{FFFD}");
    }

    #[test]
    fn test_unterminated_prompt_immediately_visible_and_indexed_incrementally() {
        let mut buf = TerminalBuffer::new(100, 1024);
        buf.set_filter("login");

        buf.push_chunk(&RawChunk {
            timestamp_ns: 500,
            direction: Direction::Rx,
            data: b"log".to_vec(),
        });
        assert_eq!(buf.lines().len(), 1);
        assert_eq!(buf.lines()[0].as_ascii_text(), "log");
        assert!(buf.filtered_line_indices().is_empty());

        buf.push_chunk(&RawChunk {
            timestamp_ns: 600,
            direction: Direction::Rx,
            data: b"in: ".to_vec(),
        });
        assert_eq!(buf.lines().len(), 1);
        assert_eq!(buf.lines()[0].as_ascii_text(), "login: ");
        assert_eq!(buf.filtered_line_indices(), vec![0]);

        // Appending more characters and closing the line must not duplicate the filter entry
        buf.push_chunk(&RawChunk {
            timestamp_ns: 700,
            direction: Direction::Rx,
            data: b"root\n".to_vec(),
        });
        assert_eq!(buf.lines().len(), 1);
        assert_eq!(buf.lines()[0].as_ascii_text(), "login: root");
        assert_eq!(buf.filtered_line_indices(), vec![0]);
    }

    #[test]
    fn test_standalone_cr_and_consecutive_blank_lines() {
        let mut buf = TerminalBuffer::new(100, 1024);
        // Standalone CR followed by ordinary byte
        buf.push_chunk(&RawChunk {
            timestamp_ns: 100,
            direction: Direction::Rx,
            data: b"STEP1\r".to_vec(),
        });
        buf.push_chunk(&RawChunk {
            timestamp_ns: 200,
            direction: Direction::Rx,
            data: b"STEP2\n\nSTEP3\r\n\r\nSTEP4\r\r".to_vec(),
        });

        let texts: Vec<&str> = buf
            .lines()
            .iter()
            .map(TerminalLine::as_ascii_text)
            .collect();
        assert_eq!(texts, vec!["STEP1", "STEP2", "", "STEP3", "", "STEP4", ""]);
    }

    #[test]
    fn test_max_line_bytes_soft_wrap_preserves_multibyte_utf8_boundary() {
        let mut buf = TerminalBuffer::new(100, 64 * 1024);

        // Push 4095 'A' bytes + first byte of '波' (3 bytes: E6 B3 A2)
        let mut chunk1 = vec![b'A'; MAX_LINE_BYTES - 1];
        let bo_bytes = "波".as_bytes();
        chunk1.push(bo_bytes[0]);

        buf.push_chunk(&RawChunk {
            timestamp_ns: 1_000,
            direction: Direction::Rx,
            data: chunk1,
        });

        // Remaining 2 bytes of '波' arrive in next chunk; '波' (3 bytes) cannot fit in the
        // 1 remaining byte of line 0, so line 0 closes cleanly at 4095 bytes and '波' starts line 1.
        buf.push_chunk(&RawChunk {
            timestamp_ns: 2_000,
            direction: Direction::Rx,
            data: bo_bytes[1..].to_vec(),
        });

        assert_eq!(buf.lines().len(), 2);
        assert_eq!(buf.lines()[0].raw_bytes().len(), MAX_LINE_BYTES - 1);
        assert!(buf.lines()[0].as_ascii_text().chars().all(|c| c == 'A'));
        assert_eq!(buf.lines()[1].as_ascii_text(), "波");
        assert_eq!(buf.lines()[1].raw_bytes(), bo_bytes);

        // Also verify exact 4096-byte boundary followed by '\n' produces 1 line, not 2
        buf.clear();
        let mut exact_line = vec![b'X'; MAX_LINE_BYTES];
        exact_line.push(b'\n');
        buf.push_chunk(&RawChunk {
            timestamp_ns: 3_000,
            direction: Direction::Rx,
            data: exact_line,
        });
        assert_eq!(buf.lines().len(), 1);
        assert_eq!(buf.lines()[0].raw_bytes().len(), MAX_LINE_BYTES + 1);
        assert_eq!(buf.lines()[0].as_ascii_text().len(), MAX_LINE_BYTES);
    }

    #[test]
    fn test_ring_buffer_evicts_by_max_bytes_and_handles_oversize_line() {
        // High max_lines (100), tight max_bytes (12 bytes)
        let mut buf = TerminalBuffer::new(100, 12);
        buf.set_filter("ERR");

        // 3 lines of 5 payload bytes each ("ERR_1", "OK__2", "ERR_3") -> 15 bytes > 12 -> evicts "ERR_1"
        for s in ["ERR_1\n", "OK__2\n", "ERR_3\n"] {
            buf.push_chunk(&RawChunk {
                timestamp_ns: 0,
                direction: Direction::Rx,
                data: s.as_bytes().to_vec(),
            });
        }

        assert_eq!(buf.lines().len(), 2);
        assert_eq!(buf.base_line_id(), 1);
        assert!(buf.line_by_id(0).is_none());
        assert_eq!(buf.line_by_id(1).unwrap().as_ascii_text(), "OK__2");
        assert_eq!(buf.line_by_id(2).unwrap().as_ascii_text(), "ERR_3");
        assert_eq!(buf.filtered_line_indices(), vec![1]);

        // Oversize single line (20 bytes > max_bytes = 12) must evict cleanly without phantom blank line on '\n'
        buf.push_chunk(&RawChunk {
            timestamp_ns: 0,
            direction: Direction::Rx,
            data: b"0123456789ABCDEFGHIJ\n".to_vec(),
        });
        assert!(buf.lines().is_empty());
        assert!(buf.filtered_line_indices().is_empty());

        // Subsequent normal line within budget is accepted cleanly
        buf.push_chunk(&RawChunk {
            timestamp_ns: 0,
            direction: Direction::Rx,
            data: b"ERR_OK\n".to_vec(),
        });
        assert_eq!(buf.lines().len(), 1);
        assert_eq!(buf.lines()[0].as_ascii_text(), "ERR_OK");
        assert_eq!(buf.filtered_line_indices(), vec![0]);
    }

    #[test]
    fn test_direction_switch_flushes_pending_utf8_and_isolates_crlf() {
        let mut buf = TerminalBuffer::new(100, 1024);

        // Rx sends unterminated prompt + partial UTF-8 lead byte
        buf.push_chunk(&RawChunk {
            timestamp_ns: 1_000,
            direction: Direction::Rx,
            data: vec![b'>', b' ', 0xE6],
        });

        // Tx sends command ending with '\r'
        buf.push_chunk(&RawChunk {
            timestamp_ns: 2_000,
            direction: Direction::Tx,
            data: b"AT\r".to_vec(),
        });

        // Rx starts with '\n' (must NOT be swallowed by Tx's trailing '\r'!)
        buf.push_chunk(&RawChunk {
            timestamp_ns: 3_000,
            direction: Direction::Rx,
            data: b"\nOK\r\n".to_vec(),
        });

        assert_eq!(buf.lines().len(), 4);
        assert_eq!(buf.lines()[0].direction, Direction::Rx);
        assert_eq!(buf.lines()[0].as_ascii_text(), "> \u{FFFD}");
        assert_eq!(buf.lines()[1].direction, Direction::Tx);
        assert_eq!(buf.lines()[1].as_ascii_text(), "AT");
        assert_eq!(buf.lines()[2].direction, Direction::Rx);
        assert_eq!(buf.lines()[2].as_ascii_text(), "");
        assert_eq!(buf.lines()[3].direction, Direction::Rx);
        assert_eq!(buf.lines()[3].as_ascii_text(), "OK");
    }

    #[test]
    fn test_extract_selection_reverse_evicted_clamping_hex_and_timestamps() {
        let mut buf = TerminalBuffer::new(3, 1024);
        // Push 4 lines so line_id 0 ("EVICTED") is evicted; live line_ids are 1, 2, 3
        let inputs = [
            (1_000_000_000, "EVICTED\n"),
            (3_723_004_000_000, "波特AB\n"), // 01:02:03.004
            (3_723_005_000_000, "CD\n"),     // 01:02:03.005
            (3_723_006_000_000, "EFGH\n"),   // 01:02:03.006
        ];
        for (ts, text) in inputs {
            buf.push_chunk(&RawChunk {
                timestamp_ns: ts,
                direction: Direction::Rx,
                data: text.as_bytes().to_vec(),
            });
        }
        assert_eq!(buf.base_line_id(), 1);

        // 1) Reverse drag (end < start) with multi-byte CJK char_col + evicted start line_id 0!
        // Start is (3, 2) -> "EF", End is (0, 5) -> swapped to (0, 5)..(3, 2) -> clamped to (1, 0)..(3, 2)
        let reverse_clamped = buf.extract_selection(
            TextCursor {
                line_id: 3,
                char_col: 2,
            },
            TextCursor {
                line_id: 0,
                char_col: 5,
            },
            DisplayMode::Ascii,
            false,
        );
        assert_eq!(reverse_clamped, "波特AB\nCD\nEF");

        // 2) Single-line reverse drag across multi-byte CJK characters ("波特AB", cols 1..3 -> "特A")
        let single_reverse = buf.extract_selection(
            TextCursor {
                line_id: 1,
                char_col: 3,
            },
            TextCursor {
                line_id: 1,
                char_col: 1,
            },
            DisplayMode::Ascii,
            false,
        );
        assert_eq!(single_reverse, "特A");

        // 3) Completely evicted range returns empty string without panic
        assert_eq!(
            buf.extract_selection(
                TextCursor {
                    line_id: 0,
                    char_col: 0
                },
                TextCursor {
                    line_id: 0,
                    char_col: 4
                },
                DisplayMode::Ascii,
                false,
            ),
            ""
        );

        // 4) Hex mode selection across lines 2 ("CD\n" -> "43 44 0A") and 3 ("EFGH\n" -> "45 46 47 48 0A")
        let hex_sel = buf.extract_selection(
            TextCursor {
                line_id: 2,
                char_col: 0,
            },
            TextCursor {
                line_id: 3,
                char_col: 5,
            },
            DisplayMode::Hex,
            false,
        );
        assert_eq!(hex_sel, "43 44 0A\n45 46");

        // 5) Timestamp prefix formatting in Ascii & Hex modes
        let ts_sel = buf.extract_selection(
            TextCursor {
                line_id: 2,
                char_col: 0,
            },
            TextCursor {
                line_id: 99,
                char_col: 999,
            },
            DisplayMode::Ascii,
            true,
        );
        assert_eq!(ts_sel, "[01:02:03.005] CD\n[01:02:03.006] EFGH");
    }

    #[test]
    fn test_current_bytes_tracks_push_eviction_and_clear() {
        let mut buf = TerminalBuffer::new(10, 12);
        assert_eq!(buf.current_bytes(), 0);

        buf.push_chunk(&RawChunk {
            timestamp_ns: 0,
            direction: Direction::Rx,
            data: b"12345\n67890\n".to_vec(),
        });
        assert_eq!(buf.current_bytes(), 12);
        assert_eq!(buf.lines().len(), 2);

        // Pushing another 6-byte line triggers byte-cap eviction (18 > 12 -> evicts first 6 bytes)
        buf.push_chunk(&RawChunk {
            timestamp_ns: 0,
            direction: Direction::Rx,
            data: b"ABCDE\n".to_vec(),
        });
        assert_eq!(buf.current_bytes(), 12);
        assert_eq!(buf.lines().len(), 2);
        assert_eq!(buf.lines()[0].as_ascii_text(), "67890");
        assert_eq!(buf.lines()[1].as_ascii_text(), "ABCDE");

        buf.clear();
        assert_eq!(buf.current_bytes(), 0);
    }

    #[test]
    fn test_visible_len_and_visible_line_zero_alloc_o1_access() {
        let mut buf = TerminalBuffer::new(4, 1024);
        buf.push_chunk(&RawChunk {
            timestamp_ns: 0,
            direction: Direction::Rx,
            data: b"INFO 1\nERR A\nINFO 2\nERR B\n".to_vec(),
        });

        // Unfiltered: all 4 lines visible in O(1)
        assert_eq!(buf.visible_len(), 4);
        assert_eq!(buf.visible_line(0).unwrap().as_ascii_text(), "INFO 1");
        assert_eq!(buf.visible_line(3).unwrap().as_ascii_text(), "ERR B");
        assert!(buf.visible_line(4).is_none());

        // Filtered: only matching lines visible
        buf.set_filter("ERR");
        assert_eq!(buf.visible_len(), 2);
        assert_eq!(buf.visible_line(0).unwrap().as_ascii_text(), "ERR A");
        assert_eq!(buf.visible_line(1).unwrap().as_ascii_text(), "ERR B");
        assert!(buf.visible_line(2).is_none());

        // Ring eviction removes older lines including "ERR A"
        buf.push_chunk(&RawChunk {
            timestamp_ns: 0,
            direction: Direction::Rx,
            data: b"INFO 3\nERR C\n".to_vec(),
        });
        assert_eq!(buf.visible_len(), 2);
        assert_eq!(buf.visible_line(0).unwrap().as_ascii_text(), "ERR B");
        assert_eq!(buf.visible_line(1).unwrap().as_ascii_text(), "ERR C");

        buf.clear();
        assert_eq!(buf.visible_len(), 0);
        assert!(buf.visible_line(0).is_none());
    }

    #[test]
    fn test_extract_visible_selection_excludes_hidden_filtered_lines() {
        let mut buf = TerminalBuffer::new(100, 4096);
        buf.push_chunk(&RawChunk {
            timestamp_ns: 0,
            direction: Direction::Rx,
            data: b"ERR first_hit\nDEBUG secret_hidden_1\nINFO secret_hidden_2\nERR middle_hit\nDEBUG secret_hidden_3\nERR last_hit\n".to_vec(),
        });

        buf.set_filter("ERR");
        assert_eq!(buf.visible_len(), 3);

        let first_id = buf.visible_line(0).unwrap().id;
        let last_id = buf.visible_line(2).unwrap().id;

        // Forward cross-row selection from "ERR first_hit" col 4 to "ERR last_hit" col 8
        let copied = buf.extract_visible_selection(
            TextCursor {
                line_id: first_id,
                char_col: 4,
            },
            TextCursor {
                line_id: last_id,
                char_col: 8,
            },
            DisplayMode::Ascii,
            false,
        );
        assert_eq!(copied, "first_hit\nERR middle_hit\nERR last");
        assert!(!copied.contains("secret_hidden"));

        // Reverse drag yields identical result without leaking hidden rows
        let reversed = buf.extract_visible_selection(
            TextCursor {
                line_id: last_id,
                char_col: 8,
            },
            TextCursor {
                line_id: first_id,
                char_col: 4,
            },
            DisplayMode::Ascii,
            false,
        );
        assert_eq!(reversed, copied);

        // Single-line filtered selection
        let single = buf.extract_visible_selection(
            TextCursor {
                line_id: first_id,
                char_col: 0,
            },
            TextCursor {
                line_id: first_id,
                char_col: 9,
            },
            DisplayMode::Ascii,
            false,
        );
        assert_eq!(single, "ERR first");

        // Clearing filter restores full cross-row extraction
        buf.set_filter("");
        let unfiltered = buf.extract_visible_selection(
            TextCursor {
                line_id: first_id,
                char_col: 0,
            },
            TextCursor {
                line_id: first_id + 1,
                char_col: 5,
            },
            DisplayMode::Ascii,
            false,
        );
        assert_eq!(unfiltered, "ERR first_hit\nDEBUG");
    }

    #[test]
    fn test_terminal_hex_preserves_0d_0a_bytes_and_hex_filter_matches() {
        let mut buf = TerminalBuffer::new(100, 64 * 1024);

        // 1) Modbus RTU frame containing 0x0A byte must remain 100% lossless across lines
        let modbus_wire = vec![0x01, 0x03, 0x00, 0x0A, 0x00, 0x01, 0xA4, 0x08];
        buf.push_chunk(&RawChunk {
            timestamp_ns: 1_000,
            direction: Direction::Rx,
            data: modbus_wire.clone(),
        });
        let reconstructed: Vec<u8> = buf
            .lines()
            .iter()
            .flat_map(|line| line.raw_bytes().iter().copied())
            .collect();
        assert_eq!(reconstructed, modbus_wire);
        assert_eq!(buf.lines()[0].format_hex(), "01 03 00 0A");
        assert_eq!(buf.lines()[1].format_hex(), "00 01 A4 08");
        assert_eq!(buf.current_bytes(), modbus_wire.len());

        // 2) Split CRLF across chunks preserves 0D 0A in raw/HEX while keeping ASCII clean
        buf.clear();
        buf.push_chunk(&RawChunk {
            timestamp_ns: 2_000,
            direction: Direction::Rx,
            data: b"OK\r".to_vec(),
        });
        buf.push_chunk(&RawChunk {
            timestamp_ns: 3_000,
            direction: Direction::Rx,
            data: b"\nAA\x55\x0D\x0A".to_vec(),
        });
        assert_eq!(buf.lines().len(), 2);
        assert_eq!(buf.lines()[0].as_ascii_text(), "OK");
        assert_eq!(buf.lines()[0].raw_bytes(), b"OK\r\n");
        assert_eq!(buf.lines()[0].format_hex(), "4F 4B 0D 0A");
        assert_eq!(buf.lines()[1].as_ascii_text(), "AAU");
        assert_eq!(buf.lines()[1].raw_bytes(), &[0x41, 0x41, 0x55, 0x0D, 0x0A]);
        assert_eq!(buf.lines()[1].format_hex(), "41 41 55 0D 0A");
        assert_eq!(buf.current_bytes(), 9);

        // 3) HEX-mode filtering matches case-insensitively with whitespace normalization,
        //    including 0D 0A delimiters and newly arriving incremental chunks
        buf.clear();
        buf.push_chunk(&RawChunk {
            timestamp_ns: 10_000,
            direction: Direction::Rx,
            data: vec![0xAA, 0x55, 0x01, 0x0D, 0x0A],
        });
        buf.push_chunk(&RawChunk {
            timestamp_ns: 20_000,
            direction: Direction::Rx,
            data: vec![0x01, 0x03, 0x00, 0x0A],
        });
        // Unaligned bytes "0A A5 50" contain nibble-shifted A-A-5-5 across byte boundaries;
        // contiguous "AA55" MUST NOT falsely match this line!
        buf.push_chunk(&RawChunk {
            timestamp_ns: 25_000,
            direction: Direction::Rx,
            data: vec![0x0A, 0xA5, 0x50, 0x0A],
        });

        for query in ["aa   55", "AA55", "aa55", "aa5501", "AA5"] {
            buf.set_filter_with_mode(query, DisplayMode::Hex);
            assert_eq!(buf.filter_mode(), DisplayMode::Hex);
            assert_eq!(
                buf.visible_len(),
                1,
                "HEX query {query:?} should match only aligned AA 55 frame"
            );
            assert_eq!(buf.visible_line(0).unwrap().format_hex(), "AA 55 01 0D 0A");
        }

        for query in ["0d 0a", "0d0a"] {
            buf.set_filter_with_mode(query, DisplayMode::Hex);
            assert_eq!(
                buf.visible_len(),
                1,
                "HEX query {query:?} should match 0D 0A delimiter"
            );
            assert_eq!(buf.visible_line(0).unwrap().format_hex(), "AA 55 01 0D 0A");
        }

        // Incremental split CRLF match in HEX mode: "0D" arrives first, then "0A" completes "0D 0A"
        buf.push_chunk(&RawChunk {
            timestamp_ns: 30_000,
            direction: Direction::Rx,
            data: b"HIT\r".to_vec(),
        });
        assert_eq!(buf.visible_len(), 1);
        buf.push_chunk(&RawChunk {
            timestamp_ns: 40_000,
            direction: Direction::Rx,
            data: b"\n".to_vec(),
        });
        assert_eq!(buf.visible_len(), 2);
        assert_eq!(buf.visible_line(1).unwrap().format_hex(), "48 49 54 0D 0A");
        assert_eq!(buf.visible_line(1).unwrap().as_ascii_text(), "HIT");

        // Switching to ASCII mode re-indexes against ascii_cache
        buf.set_filter_with_mode("HIT", DisplayMode::Ascii);
        assert_eq!(buf.filter_mode(), DisplayMode::Ascii);
        assert_eq!(buf.visible_len(), 1);
        assert_eq!(buf.visible_line(0).unwrap().as_ascii_text(), "HIT");
    }
}
