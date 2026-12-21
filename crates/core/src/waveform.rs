use std::collections::VecDeque;
use std::io;
use std::ops::Range;

use crate::types::TimeSource;

pub const DEFAULT_MAX_WAVEFORM_POINTS: usize = 100_000;
pub const MAX_WAVEFORM_CHANNELS: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FrameGap {
    pub sample_index: usize,
    pub time_s: f64,
    pub prev_seq: u64,
    pub next_seq: u64,
    pub missing_count: u64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SnappedSample {
    pub time_s: f64,
    pub value: f64,
    pub frame_id: Option<u64>,
    pub seq: Option<u64>,
    pub time_source: TimeSource,
}

#[must_use]
pub fn detect_sequence_gap(prev: u64, next: u64, modulus: Option<u64>) -> u64 {
    match modulus {
        Some(m) if m >= 2 => {
            let prev_m = u128::from(prev % m);
            let next_m = u128::from(next % m);
            let m128 = u128::from(m);
            let delta = (next_m + m128 - prev_m) % m128;
            if delta > 1 && delta <= m128 / 2 {
                (delta - 1) as u64
            } else {
                0
            }
        }
        Some(_) => 0,
        None => {
            if next > prev.saturating_add(1) {
                let diff = next - prev;
                if diff <= 10_000 { diff - 1 } else { 0 }
            } else {
                0
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SnappedPoint {
    pub time_sec: f64,
    pub value: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CursorMeasurement {
    pub cursor_a: SnappedPoint,
    pub cursor_b: SnappedPoint,
    pub delta_t_sec: f64,
    pub delta_y: f64,
    pub frequency_hz: Option<f64>,
}

impl CursorMeasurement {
    #[must_use]
    pub fn compute(cursor_a: SnappedPoint, cursor_b: SnappedPoint) -> Self {
        let delta_t_sec = cursor_b.time_sec - cursor_a.time_sec;
        let delta_y = cursor_b.value - cursor_a.value;
        let abs_dt = delta_t_sec.abs();
        let frequency_hz = if abs_dt > 1e-12 && abs_dt.is_finite() {
            Some(1.0 / abs_dt)
        } else {
            None
        };
        Self {
            cursor_a,
            cursor_b,
            delta_t_sec,
            delta_y,
            frequency_hz,
        }
    }
}

#[derive(Debug, Clone)]
pub struct WaveformStore {
    max_points: usize,
    timestamps_sec: VecDeque<f64>,
    channels: Vec<VecDeque<f64>>,
    last_finite: Vec<Option<(u64, f64)>>,
    frame_ids: VecDeque<Option<u64>>,
    seqs: VecDeque<Option<u64>>,
    gap_flags: VecDeque<bool>,
    time_source: TimeSource,
    gaps: VecDeque<FrameGap>,
    last_seq: Option<u64>,
    last_seq_modulus: Option<u64>,
    total_missing_frames: u64,
    evicted_count: u64,
}

impl Default for WaveformStore {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_WAVEFORM_POINTS)
    }
}

impl WaveformStore {
    #[must_use]
    pub fn new(max_points: usize) -> Self {
        Self {
            max_points,
            timestamps_sec: VecDeque::new(),
            channels: Vec::new(),
            last_finite: Vec::new(),
            frame_ids: VecDeque::new(),
            seqs: VecDeque::new(),
            gap_flags: VecDeque::new(),
            time_source: TimeSource::HostRx,
            gaps: VecDeque::new(),
            last_seq: None,
            last_seq_modulus: None,
            total_missing_frames: 0,
            evicted_count: 0,
        }
    }

    #[must_use]
    pub fn time_source(&self) -> TimeSource {
        self.time_source
    }

    #[must_use]
    pub fn gaps(&self) -> &VecDeque<FrameGap> {
        &self.gaps
    }

    #[must_use]
    pub fn total_missing_frames(&self) -> u64 {
        self.total_missing_frames
    }

    pub fn push_sample_with_meta(
        &mut self,
        timestamp_ns: u64,
        values: &[f64],
        time_source: TimeSource,
        seq: Option<u64>,
        seq_modulus: Option<u64>,
        frame_id: Option<u64>,
    ) {
        if self.max_points == 0 {
            return;
        }

        self.time_source = time_source;

        let raw_t = timestamp_ns as f64 / 1_000_000_000.0;
        let prev_t = self.timestamps_sec.back().copied();
        let t = match prev_t {
            Some(last_t) if raw_t < last_t => last_t,
            _ => raw_t,
        };

        if let Some(next_seq) = seq {
            let eff_mod = seq_modulus.or(self.last_seq_modulus);
            if let Some(prev_seq) = self.last_seq {
                let missing = detect_sequence_gap(prev_seq, next_seq, eff_mod);
                if missing > 0 {
                    let gap_t = match prev_t {
                        Some(pt) if pt < t => pt + (t - pt) * 0.5,
                        _ => t,
                    };
                    let sentinel_idx = self.push_slot(gap_t, None, None, None, true);
                    self.gaps.push_back(FrameGap {
                        sample_index: sentinel_idx,
                        time_s: gap_t,
                        prev_seq,
                        next_seq,
                        missing_count: missing,
                    });
                    self.total_missing_frames = self.total_missing_frames.saturating_add(missing);
                }
            }
            self.last_seq = Some(next_seq);
            self.last_seq_modulus = eff_mod;
        }

        self.push_slot(t, Some(values), frame_id, seq, false);
    }

    /// Advances protocol sequence tracking for a valid non-plotted frame (e.g., `ACK`, `READ_INFO`,
    /// or `HEARTBEAT`) without fabricating a waveform sample.
    ///
    /// If a real missing-frame gap occurred *before* this non-plotted frame, the gap and polyline
    /// break sentinel are still recorded accurately; consecutive non-plotted frames simply advance
    /// `last_seq` so the next plotted frame produces zero phantom gaps.
    pub fn observe_sequence_only(&mut self, seq: u64, seq_modulus: Option<u64>) {
        let eff_mod = seq_modulus.or(self.last_seq_modulus);
        if let Some(prev_seq) = self.last_seq {
            let missing = detect_sequence_gap(prev_seq, seq, eff_mod);
            if missing > 0 {
                if self.max_points > 0
                    && let Some(gap_t) = self.timestamps_sec.back().copied()
                {
                    let sentinel_idx = self.push_slot(gap_t, None, None, None, true);
                    self.gaps.push_back(FrameGap {
                        sample_index: sentinel_idx,
                        time_s: gap_t,
                        prev_seq,
                        next_seq: seq,
                        missing_count: missing,
                    });
                }
                self.total_missing_frames = self.total_missing_frames.saturating_add(missing);
            }
        }
        self.last_seq = Some(seq);
        self.last_seq_modulus = eff_mod;
    }

    /// Returns the plotted timestamp (seconds) associated with `frame_id`, scanning from the most
    /// recent sample backward so recent lookups are `O(1)`.
    #[must_use]
    pub fn time_for_frame_id(&self, frame_id: u64) -> Option<f64> {
        self.frame_ids
            .iter()
            .enumerate()
            .rev()
            .find_map(|(idx, &fid)| (fid == Some(frame_id)).then(|| self.timestamps_sec[idx]))
    }

    #[must_use]
    pub fn snap_nearest_with_meta(
        &self,
        channel: usize,
        target_time_s: f64,
    ) -> Option<SnappedSample> {
        let best_idx = self.find_nearest_finite_index(target_time_s, channel)?;
        Some(SnappedSample {
            time_s: self.timestamps_sec[best_idx],
            value: self.channels[channel][best_idx],
            frame_id: self.frame_ids[best_idx],
            seq: self.seqs[best_idx],
            time_source: self.time_source,
        })
    }

    fn push_slot(
        &mut self,
        t: f64,
        values: Option<&[f64]>,
        frame_id: Option<u64>,
        seq: Option<u64>,
        is_gap_break: bool,
    ) -> usize {
        if self.timestamps_sec.len() >= self.max_points {
            self.timestamps_sec.pop_front();
            for ch in &mut self.channels {
                ch.pop_front();
            }
            self.frame_ids.pop_front();
            self.seqs.pop_front();
            self.gap_flags.pop_front();
            self.evicted_count = self.evicted_count.saturating_add(1);
            for entry in &mut self.last_finite {
                if entry.is_some_and(|(abs_idx, _)| abs_idx < self.evicted_count) {
                    *entry = None;
                }
            }
            while let Some(front) = self.gaps.front() {
                if (front.sample_index as u64) < self.evicted_count {
                    self.gaps.pop_front();
                } else {
                    break;
                }
            }
        }

        if let Some(vals) = values {
            let incoming_count = vals.len().min(MAX_WAVEFORM_CHANNELS);
            if incoming_count > self.channels.len() {
                let existing_len = self.timestamps_sec.len();
                while self.channels.len() < incoming_count {
                    let mut ch = VecDeque::with_capacity(existing_len.saturating_add(1));
                    ch.resize(existing_len, f64::NAN);
                    self.channels.push(ch);
                    self.last_finite.push(None);
                }
            }
        }

        let abs_index_u64 = self
            .evicted_count
            .saturating_add(self.timestamps_sec.len() as u64);
        let abs_index = abs_index_u64 as usize;

        self.timestamps_sec.push_back(t);
        self.frame_ids.push_back(frame_id);
        self.seqs.push_back(seq);
        self.gap_flags.push_back(is_gap_break);

        for (idx, ch) in self.channels.iter_mut().enumerate() {
            let val = match values {
                Some(vals) => vals
                    .get(idx)
                    .copied()
                    .filter(|v| v.is_finite())
                    .unwrap_or(f64::NAN),
                None => f64::NAN,
            };
            if val.is_finite() {
                self.last_finite[idx] = Some((abs_index_u64, val));
            }
            ch.push_back(val);
        }

        abs_index
    }

    #[must_use]
    pub fn max_points(&self) -> usize {
        self.max_points
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.timestamps_sec.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.timestamps_sec.is_empty()
    }

    #[must_use]
    pub fn channel_count(&self) -> usize {
        self.channels.len()
    }

    #[must_use]
    pub fn latest_value(&self, channel: usize) -> Option<f64> {
        self.last_finite
            .get(channel)
            .and_then(|entry| entry.map(|(_, v)| v))
    }

    pub fn push_sample(&mut self, timestamp_ns: u64, values: &[f64]) {
        self.push_sample_with_meta(timestamp_ns, values, TimeSource::HostRx, None, None, None);
    }

    pub fn clear(&mut self) {
        self.timestamps_sec.clear();
        self.channels.clear();
        self.last_finite.clear();
        self.frame_ids.clear();
        self.seqs.clear();
        self.gap_flags.clear();
        self.gaps.clear();
        self.time_source = TimeSource::HostRx;
        self.last_seq = None;
        self.last_seq_modulus = None;
        self.total_missing_frames = 0;
        self.evicted_count = 0;
    }

    #[must_use]
    pub fn time_bounds(&self) -> Option<(f64, f64)> {
        let first = *self.timestamps_sec.front()?;
        let last = *self.timestamps_sec.back()?;
        Some((first, last))
    }

    #[must_use]
    pub fn y_bounds(
        &self,
        visible_channels: &[bool],
        x_min: f64,
        x_max: f64,
    ) -> Option<(f64, f64)> {
        let range = self.strict_index_range(x_min, x_max)?;
        let mut overall_min = f64::INFINITY;
        let mut overall_max = f64::NEG_INFINITY;
        let mut found = false;

        for (ch_idx, &is_visible) in visible_channels
            .iter()
            .enumerate()
            .take(self.channels.len())
        {
            if !is_visible {
                continue;
            }
            if let Some((c_min, c_max)) = self.range_min_max(ch_idx, range.clone()) {
                if c_min < overall_min {
                    overall_min = c_min;
                }
                if c_max > overall_max {
                    overall_max = c_max;
                }
                found = true;
            }
        }

        found.then_some((overall_min, overall_max))
    }

    #[must_use]
    pub fn channel_min_max(&self, ch: usize, x_min: f64, x_max: f64) -> Option<(f64, f64)> {
        let range = self.strict_index_range(x_min, x_max)?;
        self.range_min_max(ch, range)
    }

    /// Downsamples channel `ch` within `[x_min, x_max]` into `pixel_width` Min-Max buckets,
    /// clearing and reusing `out` without heap reallocation when `out` has sufficient capacity.
    ///
    /// # Capacity Contract (Zero-Allocation Guarantee)
    ///
    /// - When no protocol frame-loss gap sentinels lie inside `[x_min, x_max]`, because up to two
    ///   boundary anchor samples (one immediately preceding `x_min` and one immediately following
    ///   `x_max`) may be emitted outside the bucketed `[x_min, x_max]` span to keep polyline
    ///   segments unbroken at viewport edges, this method writes at most
    ///   `pixel_width.saturating_mul(2).saturating_add(2)` points (`2 * pixel_width + 2`).
    /// - When explicit protocol frame-loss gap sentinels are present, each pixel bucket emits at
    ///   most one in-bucket `[gap_time_s, f64::NAN]` break separator plus at most one deferred
    ///   cross-bucket exit `[gap_time_s, f64::NAN]` separator so `egui_plot` breaks the polyline
    ///   instead of fabricating a false straight bridge across buckets; output remains strictly
    ///   bounded by `pixel_width.saturating_mul(6).saturating_add(2)`.
    ///
    /// # Boundary Semantics
    ///
    /// - Leaves `out` empty when `pixel_width == 0`, `ch` is out of bounds, `x_min`/`x_max`/span
    ///   is non-finite, or `x_max < x_min`. Pass `pixel_width = usize::MAX` to request raw
    ///   un-downsampled finite output over a finite positive span.
    /// - When `x_max == x_min`, all samples in `lo..hi` are folded into a single Min-Max bucket
    ///   (at most 2 extrema plus up to 2 boundary anchors = 4 points when gap-free).
    pub fn downsample_minmax(
        &self,
        ch: usize,
        x_min: f64,
        x_max: f64,
        pixel_width: usize,
        out: &mut Vec<[f64; 2]>,
    ) {
        out.clear();

        if pixel_width == 0 {
            return;
        }
        let Some(channel) = self.channels.get(ch) else {
            return;
        };
        let n = self.timestamps_sec.len();
        let span = x_max - x_min;
        if n == 0 || !x_min.is_finite() || !x_max.is_finite() || !span.is_finite() || x_max < x_min
        {
            return;
        }

        let lo = self.lower_bound(x_min);
        let hi = self.upper_bound(x_max);
        if lo == hi && (lo == 0 || hi == n) {
            return;
        }

        let start = lo.saturating_sub(1);
        let end = (hi + 1).min(n);

        if span > 0.0 && (hi - lo) <= pixel_width.saturating_mul(2) {
            let mut prev_emitted_finite = false;
            for idx in start..end {
                if self.gap_flags[idx] {
                    if prev_emitted_finite {
                        out.push([self.timestamps_sec[idx], f64::NAN]);
                        prev_emitted_finite = false;
                    }
                    continue;
                }
                let v = channel[idx];
                if v.is_finite() {
                    out.push([self.timestamps_sec[idx], v]);
                    prev_emitted_finite = true;
                }
            }
            if out.last().is_some_and(|p| !p[1].is_finite()) {
                out.pop();
            }
            return;
        }

        let mut prev_emitted_finite = false;
        if start < lo && !self.gap_flags[start] {
            let v = channel[start];
            if v.is_finite() {
                out.push([self.timestamps_sec[start], v]);
                prev_emitted_finite = true;
            }
        }

        let width_f64 = pixel_width as f64;
        let last_bucket = pixel_width - 1;
        let mut current_bucket: Option<usize> = None;
        let mut last_gap_bucket: Option<usize> = None;
        let mut pending_exit_gap: Option<f64> = None;
        let mut min_idx = 0usize;
        let mut min_val = 0.0f64;
        let mut max_idx = 0usize;
        let mut max_val = 0.0f64;

        for idx in lo..hi {
            if self.gap_flags[idx] {
                let gap_t = self.timestamps_sec[idx];
                let gap_bucket = if span == 0.0 {
                    0
                } else {
                    let norm = ((gap_t - x_min) / span).clamp(0.0, 1.0);
                    ((norm * width_f64) as usize).min(last_bucket)
                };
                if last_gap_bucket == Some(gap_bucket) {
                    if current_bucket.is_some() || prev_emitted_finite {
                        pending_exit_gap = Some(gap_t);
                    }
                    continue;
                }
                if current_bucket.is_some() {
                    self.emit_bucket_extrema(out, min_idx, min_val, max_idx, max_val);
                    current_bucket = None;
                    prev_emitted_finite = true;
                }
                pending_exit_gap = None;
                if prev_emitted_finite {
                    out.push([gap_t, f64::NAN]);
                    prev_emitted_finite = false;
                    last_gap_bucket = Some(gap_bucket);
                }
                continue;
            }

            let v = channel[idx];
            if !v.is_finite() {
                continue;
            }
            let bucket = if span == 0.0 {
                0
            } else {
                let t = self.timestamps_sec[idx];
                let norm = ((t - x_min) / span).clamp(0.0, 1.0);
                ((norm * width_f64) as usize).min(last_bucket)
            };

            match current_bucket {
                Some(b) if b == bucket => {
                    pending_exit_gap = None;
                    if v < min_val {
                        min_val = v;
                        min_idx = idx;
                    }
                    if v > max_val {
                        max_val = v;
                        max_idx = idx;
                    }
                }
                Some(_) => {
                    self.emit_bucket_extrema(out, min_idx, min_val, max_idx, max_val);
                    prev_emitted_finite = true;
                    if let Some(exit_gap_t) = pending_exit_gap.take() {
                        out.push([exit_gap_t, f64::NAN]);
                        prev_emitted_finite = false;
                    }
                    current_bucket = Some(bucket);
                    min_idx = idx;
                    min_val = v;
                    max_idx = idx;
                    max_val = v;
                }
                None => {
                    if last_gap_bucket == Some(bucket) {
                        pending_exit_gap = None;
                    } else if let Some(exit_gap_t) = pending_exit_gap.take()
                        && prev_emitted_finite
                    {
                        out.push([exit_gap_t, f64::NAN]);
                        prev_emitted_finite = false;
                    }
                    current_bucket = Some(bucket);
                    min_idx = idx;
                    min_val = v;
                    max_idx = idx;
                    max_val = v;
                }
            }
        }

        if current_bucket.is_some() {
            self.emit_bucket_extrema(out, min_idx, min_val, max_idx, max_val);
            prev_emitted_finite = true;
        }
        if let Some(exit_gap_t) = pending_exit_gap.take()
            && prev_emitted_finite
        {
            out.push([exit_gap_t, f64::NAN]);
        }

        if hi < end && !self.gap_flags[hi] {
            let v = channel[hi];
            if v.is_finite() {
                out.push([self.timestamps_sec[hi], v]);
            }
        }

        if out.last().is_some_and(|p| !p[1].is_finite()) {
            out.pop();
        }
    }

    #[must_use]
    pub fn snap_nearest(&self, target_time_sec: f64, channel: usize) -> Option<SnappedPoint> {
        let best_idx = self.find_nearest_finite_index(target_time_sec, channel)?;
        Some(SnappedPoint {
            time_sec: self.timestamps_sec[best_idx],
            value: self.channels[channel][best_idx],
        })
    }

    fn find_nearest_finite_index(&self, target_time_sec: f64, channel: usize) -> Option<usize> {
        if !target_time_sec.is_finite() || self.timestamps_sec.is_empty() {
            return None;
        }
        let ch = self.channels.get(channel)?;
        let n = self.timestamps_sec.len();
        let right_start = self.lower_bound(target_time_sec);

        let left_candidate = (0..right_start).rev().find(|&idx| ch[idx].is_finite());
        let right_candidate = (right_start..n).find(|&idx| ch[idx].is_finite());

        match (left_candidate, right_candidate) {
            (Some(l), Some(r)) => {
                let dist_l = (target_time_sec - self.timestamps_sec[l]).abs();
                let dist_r = (self.timestamps_sec[r] - target_time_sec).abs();
                Some(if dist_l <= dist_r { l } else { r })
            }
            (Some(l), None) => Some(l),
            (None, Some(r)) => Some(r),
            (None, None) => None,
        }
    }

    pub fn export_csv<W: io::Write>(
        &self,
        writer: &mut W,
        channel_names: &[String],
    ) -> io::Result<usize> {
        writer.write_all(b"time_s")?;
        for ch_idx in 0..self.channels.len() {
            writer.write_all(b",")?;
            match channel_names.get(ch_idx) {
                Some(name) if !name.is_empty() => write_csv_field(writer, name)?,
                _ => write!(writer, "ch{ch_idx}")?,
            }
        }
        writer.write_all(b"\n")?;

        let mut written_rows = 0usize;
        for row_idx in 0..self.timestamps_sec.len() {
            if self.gap_flags[row_idx] {
                continue;
            }
            write!(writer, "{}", self.timestamps_sec[row_idx])?;
            for ch in &self.channels {
                writer.write_all(b",")?;
                let v = ch[row_idx];
                if v.is_finite() {
                    write!(writer, "{v}")?;
                }
            }
            writer.write_all(b"\n")?;
            written_rows += 1;
        }

        Ok(written_rows)
    }

    #[inline]
    fn lower_bound(&self, target: f64) -> usize {
        let (s1, s2) = self.timestamps_sec.as_slices();
        let Some(&last_s1) = s1.last() else {
            return 0;
        };
        if last_s1 < target {
            s1.len() + s2.partition_point(|&t| t < target)
        } else {
            s1.partition_point(|&t| t < target)
        }
    }

    #[inline]
    fn upper_bound(&self, target: f64) -> usize {
        let (s1, s2) = self.timestamps_sec.as_slices();
        let Some(&last_s1) = s1.last() else {
            return 0;
        };
        if last_s1 <= target {
            s1.len() + s2.partition_point(|&t| t <= target)
        } else {
            s1.partition_point(|&t| t <= target)
        }
    }

    #[inline]
    fn strict_index_range(&self, x_min: f64, x_max: f64) -> Option<Range<usize>> {
        if self.timestamps_sec.is_empty() || x_min.is_nan() || x_max.is_nan() || x_max < x_min {
            return None;
        }
        let lo = self.lower_bound(x_min);
        let hi = self.upper_bound(x_max);
        (lo < hi).then_some(lo..hi)
    }

    fn range_min_max(&self, ch: usize, range: Range<usize>) -> Option<(f64, f64)> {
        let channel = self.channels.get(ch)?;
        let mut min_v = f64::INFINITY;
        let mut max_v = f64::NEG_INFINITY;
        let mut found = false;
        for idx in range {
            let v = channel[idx];
            if v.is_finite() {
                if v < min_v {
                    min_v = v;
                }
                if v > max_v {
                    max_v = v;
                }
                found = true;
            }
        }
        found.then_some((min_v, max_v))
    }

    #[inline]
    fn emit_bucket_extrema(
        &self,
        out: &mut Vec<[f64; 2]>,
        min_idx: usize,
        min_val: f64,
        max_idx: usize,
        max_val: f64,
    ) {
        if min_idx == max_idx {
            out.push([self.timestamps_sec[min_idx], min_val]);
        } else if min_idx < max_idx {
            out.push([self.timestamps_sec[min_idx], min_val]);
            out.push([self.timestamps_sec[max_idx], max_val]);
        } else {
            out.push([self.timestamps_sec[max_idx], max_val]);
            out.push([self.timestamps_sec[min_idx], min_val]);
        }
    }
}

fn write_csv_field<W: io::Write>(writer: &mut W, field: &str) -> io::Result<()> {
    if field.contains([',', '"', '\n', '\r']) {
        writer.write_all(b"\"")?;
        let mut first = true;
        for part in field.split('"') {
            if !first {
                writer.write_all(b"\"\"")?;
            }
            first = false;
            writer.write_all(part.as_bytes())?;
        }
        writer.write_all(b"\"")?;
    } else {
        writer.write_all(field.as_bytes())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_waveform_store_ring_eviction_and_binary_search_cursor_snap() {
        let mut store = WaveformStore::new(4);
        store.push_sample(1_000_000, &[1.0, 10.0]);
        store.push_sample(2_000_000, &[2.0, 20.0]);
        store.push_sample(3_000_000, &[3.0, 30.0]);
        store.push_sample(4_000_000, &[4.0, 40.0]);
        store.push_sample(5_000_000, &[5.0, 50.0]);
        assert_eq!(store.len(), 4);
        assert_eq!(store.channel_count(), 2);
        // Closest timestamp to 3.4ms (0.0034s) snaps to exact raw sample at 3.0ms
        let snapped = store.snap_nearest(0.0034, 1).unwrap();
        assert!((snapped.time_sec - 0.003).abs() < 1e-9);
        assert!((snapped.value - 30.0).abs() < 1e-9);
    }

    #[test]
    fn test_minmax_preserves_spikes_chronological_order_and_skips_empty_buckets() {
        let mut store = WaveformStore::new(10_000);
        // Cluster 1 at t=0.0..0.001 with positive spike +99.0 then negative spike -88.0
        for i in 0..100 {
            let v = match i {
                20 => 99.0,
                60 => -88.0,
                _ => 0.0,
            };
            store.push_sample(i * 10_000, &[v]);
        }
        // 16ms USB-TTL gap (empty buckets) then cluster 2 at t=0.017..0.018
        for i in 0..100 {
            store.push_sample(17_000_000 + i * 10_000, &[1.0]);
        }
        let mut out = Vec::new();
        store.downsample_minmax(0, 0.0, 0.020, 20, &mut out);
        assert!(out.len() <= 40);
        assert!(out.iter().any(|p| (p[1] - 99.0).abs() < 1e-9));
        assert!(out.iter().any(|p| (p[1] + 88.0).abs() < 1e-9));
        // Chronological order strictly non-decreasing (no zig-zag backtracking)
        assert!(out.windows(2).all(|w| w[0][0] <= w[1][0]));
    }

    #[test]
    fn test_cursor_measurement_delta_and_csv_export() {
        let m = CursorMeasurement::compute(
            SnappedPoint {
                time_sec: 0.010,
                value: 1.5,
            },
            SnappedPoint {
                time_sec: 0.030,
                value: 4.5,
            },
        );
        assert!((m.delta_t_sec - 0.020).abs() < 1e-9);
        assert!((m.delta_y - 3.0).abs() < 1e-9);
        assert!((m.frequency_hz.unwrap() - 50.0).abs() < 1e-6);
    }

    #[test]
    fn test_default_capacity_and_zero_capacity_boundary() {
        let default_store = WaveformStore::default();
        assert_eq!(default_store.max_points(), DEFAULT_MAX_WAVEFORM_POINTS);
        assert_eq!(default_store.max_points(), 100_000);
        assert!(default_store.is_empty());
        assert_eq!(default_store.channel_count(), 0);
        assert_eq!(default_store.time_bounds(), None);
        assert_eq!(default_store.latest_value(0), None);

        let mut zero_store = WaveformStore::new(0);
        zero_store.push_sample(1_000_000, &[1.0, 2.0]);
        assert!(zero_store.is_empty());
        assert_eq!(zero_store.len(), 0);
        assert_eq!(zero_store.channel_count(), 0);
        assert_eq!(zero_store.time_bounds(), None);
        assert_eq!(zero_store.channel_min_max(0, 0.0, 1.0), None);
        assert_eq!(zero_store.y_bounds(&[true, true], 0.0, 1.0), None);
        assert_eq!(zero_store.snap_nearest(0.001, 0), None);

        let mut out = vec![[1.0, 2.0]];
        zero_store.downsample_minmax(0, 0.0, 1.0, 100, &mut out);
        assert!(out.is_empty());

        let mut csv = Vec::new();
        let rows = zero_store.export_csv(&mut csv, &[]).unwrap();
        assert_eq!(rows, 0);
        assert_eq!(String::from_utf8(csv).unwrap(), "time_s\n");
    }

    #[test]
    fn test_capacity_one_eviction_and_monotonic_timestamp_clamp() {
        let mut store = WaveformStore::new(1);
        store.push_sample(5_000_000, &[10.0]);
        assert_eq!(store.len(), 1);
        assert_eq!(store.time_bounds(), Some((0.005, 0.005)));
        assert_eq!(store.latest_value(0), Some(10.0));

        // Earlier timestamp must clamp to 0.005 s even when capacity is 1
        store.push_sample(2_000_000, &[20.0, 30.0]);
        assert_eq!(store.len(), 1);
        assert_eq!(store.channel_count(), 2);
        assert_eq!(store.time_bounds(), Some((0.005, 0.005)));

        let snapped = store.snap_nearest(0.004, 1).unwrap();
        assert!((snapped.time_sec - 0.005).abs() < 1e-12);
        assert!((snapped.value - 30.0).abs() < 1e-12);
    }

    #[test]
    fn test_vecdeque_wraparound_split_slices_binary_search_and_downsample() {
        let mut store = WaveformStore::new(16);
        // Push 25 samples into capacity-16 ring buffer to force wrap-around across two slices
        for i in 0..25u64 {
            let v = if i == 15 {
                50.0
            } else if i == 18 {
                -40.0
            } else {
                i as f64
            };
            store.push_sample((i + 1) * 1_000_000, &[v]);
        }
        assert_eq!(store.len(), 16);
        let (s1, s2) = store.timestamps_sec.as_slices();
        assert!(!s1.is_empty(), "expected wrapped VecDeque front slice");
        assert!(!s2.is_empty(), "expected wrapped VecDeque back slice");

        // Stored timestamps are 0.010..=0.025 (i = 9..=24)
        assert_eq!(store.time_bounds(), Some((0.010, 0.025)));

        // Snap in s1, at boundary, in s2, before start, and after end
        let p_s1 = store.snap_nearest(0.0112, 0).unwrap();
        assert!((p_s1.time_sec - 0.011).abs() < 1e-12);
        assert!((p_s1.value - 10.0).abs() < 1e-12);

        let p_s2 = store.snap_nearest(0.0238, 0).unwrap();
        assert!((p_s2.time_sec - 0.024).abs() < 1e-12);
        assert!((p_s2.value - 23.0).abs() < 1e-12);

        let p_before = store.snap_nearest(-5.0, 0).unwrap();
        assert!((p_before.time_sec - 0.010).abs() < 1e-12);
        let p_after = store.snap_nearest(99.0, 0).unwrap();
        assert!((p_after.time_sec - 0.025).abs() < 1e-12);

        // Downsample with bucket width forcing aggregation across wrapped boundary
        let mut out = Vec::new();
        store.downsample_minmax(0, 0.010, 0.025, 3, &mut out);
        assert!(out.len() <= 6);
        assert!(out.iter().any(|p| (p[1] - 50.0).abs() < 1e-9));
        assert!(out.iter().any(|p| (p[1] + 40.0).abs() < 1e-9));
        assert!(out.windows(2).all(|w| w[0][0] <= w[1][0]));
    }

    #[test]
    fn test_dynamic_channel_expansion_contraction_truncation_and_nan_isolation() {
        let mut store = WaveformStore::new(100);
        store.push_sample(1_000_000, &[1.0]);
        store.push_sample(2_000_000, &[f64::INFINITY, f64::NEG_INFINITY, 3.0]);
        store.push_sample(3_000_000, &[2.0]);
        store.push_sample(4_000_000, &[f64::NAN, 4.0, 5.0]);

        assert_eq!(store.len(), 4);
        assert_eq!(store.channel_count(), 3);
        for ch in &store.channels {
            assert_eq!(ch.len(), 4);
        }

        // Channel 0 finite values: [1.0 @ 0.001, 2.0 @ 0.003] -> latest_value retains last finite 2.0
        assert_eq!(store.channel_min_max(0, 0.0, 0.010), Some((1.0, 2.0)));
        assert_eq!(store.latest_value(0), Some(2.0));
        // Channel 1 finite values: [4.0 @ 0.004]
        assert_eq!(store.channel_min_max(1, 0.0, 0.010), Some((4.0, 4.0)));
        assert_eq!(store.latest_value(1), Some(4.0));
        // Channel 2 finite values: [3.0 @ 0.002, 5.0 @ 0.004]
        assert_eq!(store.channel_min_max(2, 0.0, 0.010), Some((3.0, 5.0)));

        // Snapping near t=0.002 on ch0 (which is NaN at 0.002) skips NaN to nearest finite
        let snapped = store.snap_nearest(0.0019, 0).unwrap();
        assert!((snapped.time_sec - 0.001).abs() < 1e-12);
        assert!((snapped.value - 1.0).abs() < 1e-12);

        let snapped_right = store.snap_nearest(0.0021, 0).unwrap();
        assert!((snapped_right.time_sec - 0.003).abs() < 1e-12);
        assert!((snapped_right.value - 2.0).abs() < 1e-12);

        // Channels exceeding MAX_WAVEFORM_CHANNELS are truncated to 64
        let oversized = vec![1.5; MAX_WAVEFORM_CHANNELS + 10];
        store.push_sample(5_000_000, &oversized);
        assert_eq!(store.channel_count(), MAX_WAVEFORM_CHANNELS);
        for ch in &store.channels {
            assert_eq!(ch.len(), 5);
        }

        // Channel with all NaNs returns None for snap_nearest and channel_min_max
        let mut nan_store = WaveformStore::new(10);
        nan_store.push_sample(1_000_000, &[f64::NAN, f64::INFINITY]);
        nan_store.push_sample(2_000_000, &[f64::NEG_INFINITY, f64::NAN]);
        assert_eq!(nan_store.snap_nearest(0.0015, 0), None);
        assert_eq!(nan_store.channel_min_max(0, 0.0, 1.0), None);
        assert_eq!(nan_store.y_bounds(&[true, true], 0.0, 1.0), None);
    }

    #[test]
    fn test_downsample_zero_allocation_reuse_anchors_and_edge_cases() {
        let mut store = WaveformStore::new(1_000);
        for i in 0..500u64 {
            let v = match i {
                120 => -50.0, // min before max in bucket
                130 => 75.0,
                250 => 80.0, // max before min in bucket
                260 => -60.0,
                _ => (i as f64) * 0.01,
            };
            store.push_sample(i * 1_000_000, &[v]); // 0.000s .. 0.499s
        }

        // Zero-allocation check: pre-allocated `out` keeps exact pointer and capacity
        let mut out = Vec::with_capacity(256);
        let initial_ptr = out.as_ptr();
        let initial_cap = out.capacity();

        for _ in 0..5 {
            store.downsample_minmax(0, 0.100, 0.300, 10, &mut out);
            assert_eq!(out.as_ptr(), initial_ptr);
            assert_eq!(out.capacity(), initial_cap);
            assert!(out.windows(2).all(|w| w[0][0] <= w[1][0]));
            // Includes left anchor at 0.099s and right anchor at 0.301s
            assert!((out.first().unwrap()[0] - 0.099).abs() < 1e-12);
            assert!((out.last().unwrap()[0] - 0.301).abs() < 1e-12);
            // Both spikes preserved in exact chronological order
            let pos_min = out.iter().position(|p| (p[1] + 50.0).abs() < 1e-9).unwrap();
            let pos_max = out.iter().position(|p| (p[1] - 75.0).abs() < 1e-9).unwrap();
            assert!(pos_min < pos_max);

            let pos_max2 = out.iter().position(|p| (p[1] - 80.0).abs() < 1e-9).unwrap();
            let pos_min2 = out.iter().position(|p| (p[1] + 60.0).abs() < 1e-9).unwrap();
            assert!(pos_max2 < pos_min2);
        }

        // Edge cases: inverted range, completely off-screen, crossing segment, pixel_width == 0, x_min == x_max
        store.downsample_minmax(0, 0.300, 0.100, 10, &mut out);
        assert!(out.is_empty());

        store.downsample_minmax(0, 1.0, 2.0, 10, &mut out);
        assert!(out.is_empty());

        store.downsample_minmax(0, -2.0, -1.0, 10, &mut out);
        assert!(out.is_empty());

        // Viewport strictly between two samples (0.0102..0.0108) emits crossing anchors 0.010 and 0.011
        store.downsample_minmax(0, 0.0102, 0.0108, 10, &mut out);
        assert_eq!(out.len(), 2);
        assert!((out[0][0] - 0.010).abs() < 1e-12);
        assert!((out[1][0] - 0.011).abs() < 1e-12);

        // pixel_width == 0 returns empty (never dumps raw points when panel is collapsed)
        store.downsample_minmax(0, 0.010, 0.012, 0, &mut out);
        assert!(out.is_empty());

        // Non-finite x_min / x_max / span returns empty
        store.downsample_minmax(0, f64::NEG_INFINITY, 1.0, 10, &mut out);
        assert!(out.is_empty());
        store.downsample_minmax(0, 0.0, f64::INFINITY, 10, &mut out);
        assert!(out.is_empty());
        store.downsample_minmax(0, f64::NEG_INFINITY, f64::INFINITY, 10, &mut out);
        assert!(out.is_empty());
        store.downsample_minmax(0, -f64::MAX, f64::MAX, 10, &mut out);
        assert!(out.is_empty());

        // Explicit full un-downsampled output via pixel_width = usize::MAX
        store.downsample_minmax(0, 0.010, 0.012, usize::MAX, &mut out);
        assert_eq!(out.len(), 5); // 0.009, 0.010, 0.011, 0.012, 0.013

        // x_min == x_max single point folds into 1 bucket plus left/right anchors
        store.downsample_minmax(0, 0.010, 0.010, 10, &mut out);
        assert_eq!(out.len(), 3); // 0.009, 0.010, 0.011

        // Invalid channel index clears `out`
        store.downsample_minmax(99, 0.0, 1.0, 10, &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn test_downsample_zero_span_massive_duplicate_timestamps_and_strict_output_cap() {
        let mut store = WaveformStore::new(12_000);
        // Preceding anchor at 0.004s
        store.push_sample(4_000_000, &[0.5]);
        // 10,000 samples clamped to the exact same timestamp 0.005s
        for i in 0..10_000u64 {
            let v = match i {
                2_500 => 123.5,
                7_500 => -98.25,
                _ => (i % 10) as f64,
            };
            store.push_sample(5_000_000, &[v]);
        }
        // Trailing anchor at 0.006s
        store.push_sample(6_000_000, &[1.5]);

        let mut out = Vec::with_capacity(4);
        let ptr = out.as_ptr();
        let cap = out.capacity();
        store.downsample_minmax(0, 0.005, 0.005, 100, &mut out);
        assert!(out.len() <= 4);
        assert_eq!(out.len(), 4); // left anchor, max (+123.5), min (-98.25), right anchor
        assert_eq!(out.as_ptr(), ptr);
        assert_eq!(out.capacity(), cap);
        assert!((out[0][0] - 0.004).abs() < 1e-12);
        assert!((out[1][1] - 123.5).abs() < 1e-12);
        assert!((out[2][1] + 98.25).abs() < 1e-12);
        assert!((out[3][0] - 0.006).abs() < 1e-12);

        // Strict output upper bound invariant: out.len() <= 2 * pixel_width + 2 across
        // both direct passthrough ((hi - lo) <= 2 * pixel_width) and bucketed paths.
        let mut wave = WaveformStore::new(500);
        for i in 0..300u64 {
            let v = if i % 2 == 0 {
                (i as f64) + 10.0
            } else {
                -(i as f64) - 10.0
            };
            wave.push_sample(i * 1_000_000, &[v]);
        }
        for pixel_width in [1usize, 2, 5, 10, 50, 100, 150] {
            let max_expected = pixel_width.saturating_mul(2).saturating_add(2);
            let mut buf = Vec::with_capacity(max_expected);
            let init_ptr = buf.as_ptr();
            let init_cap = buf.capacity();
            wave.downsample_minmax(0, 0.050, 0.250, pixel_width, &mut buf);
            assert!(
                buf.len() <= max_expected,
                "pixel_width={pixel_width}: got {} > {max_expected}",
                buf.len()
            );
            assert_eq!(buf.as_ptr(), init_ptr);
            assert_eq!(buf.capacity(), init_cap);
            assert!(buf.windows(2).all(|w| w[0][0] <= w[1][0]));
        }
    }

    #[test]
    fn test_y_bounds_and_channel_min_max_respect_visibility_and_viewport() {
        let mut store = WaveformStore::new(100);
        // t = 0.001: ch0=1000 (outside viewport), ch1=5, ch2=-999 (hidden)
        store.push_sample(1_000_000, &[1000.0, 5.0, -999.0]);
        // t = 0.002: ch0=2, ch1=10, ch2=500
        store.push_sample(2_000_000, &[2.0, 10.0, 500.0]);
        // t = 0.003: ch0=-3, ch1=8, ch2=-500
        store.push_sample(3_000_000, &[-3.0, 8.0, -500.0]);
        // t = 0.004: ch0=-1000 (outside viewport), ch1=1, ch2=999
        store.push_sample(4_000_000, &[-1000.0, 1.0, 999.0]);

        assert_eq!(store.channel_min_max(0, 0.002, 0.003), Some((-3.0, 2.0)));
        assert_eq!(store.channel_min_max(1, 0.002, 0.003), Some((8.0, 10.0)));
        assert_eq!(store.channel_min_max(9, 0.002, 0.003), None);

        // Only ch0 & ch1 visible; ch2 hidden; extra trailing bool ignored safely
        assert_eq!(
            store.y_bounds(&[true, true, false, true], 0.002, 0.003),
            Some((-3.0, 10.0))
        );
        // Shorter visibility slice treats omitted channels as hidden
        assert_eq!(
            store.y_bounds(&[false, true], 0.002, 0.003),
            Some((8.0, 10.0))
        );
        // All hidden returns None
        assert_eq!(store.y_bounds(&[false, false, false], 0.002, 0.003), None);
        // Inverted or NaN viewport returns None
        assert_eq!(store.y_bounds(&[true, true, true], 0.003, 0.002), None);
        assert_eq!(store.y_bounds(&[true, true, true], f64::NAN, 0.003), None);
    }

    #[test]
    fn test_cursor_measurement_reversed_and_coincident() {
        let rev = CursorMeasurement::compute(
            SnappedPoint {
                time_sec: 0.050,
                value: 10.0,
            },
            SnappedPoint {
                time_sec: 0.030,
                value: 4.0,
            },
        );
        assert!((rev.delta_t_sec + 0.020).abs() < 1e-12);
        assert!((rev.delta_y + 6.0).abs() < 1e-12);
        assert!((rev.frequency_hz.unwrap() - 50.0).abs() < 1e-6);

        let same = CursorMeasurement::compute(
            SnappedPoint {
                time_sec: 0.010,
                value: 1.0,
            },
            SnappedPoint {
                time_sec: 0.010,
                value: 5.0,
            },
        );
        assert_eq!(same.delta_t_sec, 0.0);
        assert!((same.delta_y - 4.0).abs() < 1e-12);
        assert_eq!(same.frequency_hz, None);
    }

    #[test]
    fn test_csv_export_rfc4180_escaping_empty_cells_and_default_names() {
        let mut store = WaveformStore::new(10);
        store.push_sample(1_000_000, &[1.5]);
        store.push_sample(2_000_000, &[f64::NAN, 2.25, -3.5]);
        store.push_sample(3_000_000, &[4.0, f64::INFINITY, 6.0]);

        let names = vec![
            "Temp, \"A\"".to_string(),
            String::new(), // falls back to ch1
            "Line1\nLine2".to_string(),
        ];
        let mut buf = Vec::new();
        let exported = store.export_csv(&mut buf, &names).unwrap();
        assert_eq!(exported, 3);

        let text = String::from_utf8(buf).unwrap();
        assert_eq!(
            text,
            "time_s,\"Temp, \"\"A\"\"\",ch1,\"Line1\nLine2\"\n0.001,1.5,,\n0.002,,2.25,-3.5\n0.003,4,,6\n"
        );
    }

    #[test]
    fn test_clear_resets_store_and_monotonic_baseline() {
        let mut store = WaveformStore::new(10);
        store.push_sample(10_000_000, &[1.0, 2.0]);
        assert_eq!(store.len(), 1);
        assert_eq!(store.channel_count(), 2);

        store.clear();
        assert!(store.is_empty());
        assert_eq!(store.len(), 0);
        assert_eq!(store.channel_count(), 0);
        assert_eq!(store.time_bounds(), None);

        // After clear, smaller timestamps start fresh without clamping to pre-clear baseline
        store.push_sample(1_000_000, &[9.0]);
        assert_eq!(store.len(), 1);
        assert_eq!(store.channel_count(), 1);
        assert_eq!(store.time_bounds(), Some((0.001, 0.001)));
    }

    #[test]
    fn test_detect_sequence_gap_modulus_and_unbounded_cases() {
        // Modulo 256 (AutoLink u8)
        assert_eq!(detect_sequence_gap(10, 11, Some(256)), 0);
        assert_eq!(detect_sequence_gap(255, 0, Some(256)), 0);
        assert_eq!(detect_sequence_gap(42, 42, Some(256)), 0);
        assert_eq!(detect_sequence_gap(42, 44, Some(256)), 1);
        assert_eq!(detect_sequence_gap(254, 1, Some(256)), 2);
        assert_eq!(detect_sequence_gap(10, 138, Some(256)), 127);
        // Out-of-order / backward frames must not trigger false gap alarms
        assert_eq!(detect_sequence_gap(10, 9, Some(256)), 0);
        assert_eq!(detect_sequence_gap(0, 255, Some(256)), 0);
        // Defensive small modulus
        assert_eq!(detect_sequence_gap(0, 1, Some(0)), 0);
        assert_eq!(detect_sequence_gap(0, 1, Some(1)), 0);

        // Unbounded (modulus = None)
        assert_eq!(detect_sequence_gap(10, 11, None), 0);
        assert_eq!(detect_sequence_gap(10, 10, None), 0);
        assert_eq!(detect_sequence_gap(10, 9, None), 0);
        assert_eq!(detect_sequence_gap(10, 13, None), 2);
        assert_eq!(detect_sequence_gap(10, 10_010, None), 9_999);
        assert_eq!(detect_sequence_gap(10, 10_011, None), 0);
        assert_eq!(detect_sequence_gap(u64::MAX, u64::MAX, None), 0);
    }

    #[test]
    fn test_waveform_gap_break_in_passthrough_and_bucketed_downsample_and_snap_meta() {
        let mut store = WaveformStore::new(1_000);
        store.push_sample_with_meta(
            1_000_000_000,
            &[24.5, 58.0],
            TimeSource::DeviceSample,
            Some(12),
            Some(256),
            Some(101),
        );
        // Jump #12 -> #14 (1 missing frame)
        store.push_sample_with_meta(
            1_300_000_000,
            &[24.7, 58.5],
            TimeSource::DeviceSample,
            Some(14),
            Some(256),
            Some(102),
        );

        assert_eq!(store.time_source(), TimeSource::DeviceSample);
        assert_eq!(store.total_missing_frames(), 1);
        assert_eq!(store.gaps().len(), 1);
        let gap = store.gaps()[0];
        assert_eq!(gap.prev_seq, 12);
        assert_eq!(gap.next_seq, 14);
        assert_eq!(gap.missing_count, 1);
        assert!((gap.time_s - 1.15).abs() < 1e-9);

        // Passthrough downsample must emit explicit [gap_t, NaN] break between the two finite points
        let mut out = Vec::new();
        store.downsample_minmax(0, 0.5, 2.0, 100, &mut out);
        assert_eq!(out.len(), 3, "expected [p1, NaN, p2], got {out:?}");
        assert!((out[0][1] - 24.5).abs() < 1e-9);
        assert!(out[1][1].is_nan(), "expected NaN break sentinel at index 1");
        assert!((out[1][0] - 1.15).abs() < 1e-9);
        assert!((out[2][1] - 24.7).abs() < 1e-9);

        // Snap near p2 returns frame_id = Some(102), seq = Some(14), DeviceSample
        let snapped = store
            .snap_nearest_with_meta(0, 1.29)
            .expect("expected snapped sample");
        assert!((snapped.time_s - 1.3).abs() < 1e-9);
        assert!((snapped.value - 24.7).abs() < 1e-9);
        assert_eq!(snapped.frame_id, Some(102));
        assert_eq!(snapped.seq, Some(14));
        assert_eq!(snapped.time_source, TimeSource::DeviceSample);

        // Bucketed downsample path (> 2 * pixel_width samples) must also preserve the NaN break
        let mut dense = WaveformStore::new(500);
        for i in 0..50u64 {
            dense.push_sample_with_meta(
                i * 10_000_000,
                &[10.0 + (i as f64) * 0.1],
                TimeSource::HostRx,
                Some(i),
                Some(256),
                Some(i + 1),
            );
        }
        // Skip seq 50 -> jump from 49 to 51
        for i in 51..100u64 {
            dense.push_sample_with_meta(
                i * 10_000_000,
                &[20.0 + (i as f64) * 0.1],
                TimeSource::HostRx,
                Some(i),
                Some(256),
                Some(i + 1),
            );
        }
        dense.downsample_minmax(0, 0.0, 1.0, 10, &mut out);
        let nan_pos = out
            .iter()
            .position(|p| p[1].is_nan())
            .expect("bucketed downsample must preserve gap NaN break");
        assert!(nan_pos > 0 && nan_pos + 1 < out.len());
        assert!(out[nan_pos - 1][1].is_finite());
        assert!(out[nan_pos + 1][1].is_finite());
        assert!(out.windows(2).all(|w| w[0][0] <= w[1][0]));
    }

    #[test]
    fn test_waveform_gap_eviction_and_clear_resets_metadata() {
        let mut store = WaveformStore::new(4);
        store.push_sample_with_meta(
            1_000_000,
            &[1.0],
            TimeSource::DeviceSample,
            Some(1),
            Some(256),
            Some(1),
        );
        // Gap between 1 and 3 -> pushes sentinel + sample (len = 3)
        store.push_sample_with_meta(
            3_000_000,
            &[3.0],
            TimeSource::DeviceSample,
            Some(3),
            Some(256),
            Some(2),
        );
        assert_eq!(store.gaps().len(), 1);
        assert_eq!(store.total_missing_frames(), 1);

        // Push enough consecutive samples to evict the gap sentinel from the 4-slot ring
        for seq in 4..=8u64 {
            store.push_sample_with_meta(
                seq * 1_000_000,
                &[seq as f64],
                TimeSource::DeviceSample,
                Some(seq),
                Some(256),
                Some(seq),
            );
        }
        assert_eq!(store.len(), 4);
        assert!(
            store.gaps().is_empty(),
            "stale gaps must be evicted once their sentinel leaves the ring buffer"
        );
        assert_eq!(store.total_missing_frames(), 1);

        store.clear();
        assert_eq!(store.time_source(), TimeSource::HostRx);
        assert_eq!(store.total_missing_frames(), 0);
        assert!(store.gaps().is_empty());
    }

    #[test]
    fn test_waveform_dense_gaps_bounded_wraparound_gap_and_single_channel_nan_distinction() {
        // 1. Wraparound gap 254 -> 1 (mod 256) records missing_count = 2
        let mut wrap_store = WaveformStore::new(100);
        wrap_store.push_sample_with_meta(
            1_000_000,
            &[1.0],
            TimeSource::HostRx,
            Some(254),
            Some(256),
            Some(1),
        );
        wrap_store.push_sample_with_meta(
            4_000_000,
            &[2.0],
            TimeSource::HostRx,
            Some(1),
            Some(256),
            Some(2),
        );
        assert_eq!(wrap_store.gaps().len(), 1);
        assert_eq!(wrap_store.gaps()[0].missing_count, 2);
        assert_eq!(wrap_store.total_missing_frames(), 2);

        // 2. Single-channel NaN (without gap sentinel) does NOT emit NaN break
        let mut nan_ch_store = WaveformStore::new(100);
        nan_ch_store.push_sample(1_000_000, &[1.0, 10.0]);
        nan_ch_store.push_sample(2_000_000, &[f64::NAN, 20.0]);
        nan_ch_store.push_sample(3_000_000, &[3.0, 30.0]);
        let mut out = Vec::new();
        nan_ch_store.downsample_minmax(0, 0.0, 0.010, 100, &mut out);
        assert_eq!(out.len(), 2);
        assert!(out.iter().all(|p| p[1].is_finite()));

        // 3. Adversarial dense gaps packed inside pixel buckets stay strictly bounded <= 5 * w + 2
        let mut adversarial = WaveformStore::new(2_000);
        for i in 0..500u64 {
            // Every sample jumps by 2 in seq -> 499 gaps in 500 samples!
            adversarial.push_sample_with_meta(
                i * 1_000_000,
                &[(i % 10) as f64],
                TimeSource::HostRx,
                Some((i * 2) % 256),
                Some(256),
                Some(i + 1),
            );
        }
        let pixel_width = 10usize;
        adversarial.downsample_minmax(0, 0.0, 0.500, pixel_width, &mut out);
        assert!(
            out.len() <= pixel_width * 6 + 2,
            "dense gaps exceeded 6*w+2 bound: {} > {}",
            out.len(),
            pixel_width * 6 + 2
        );
        assert!(!out.is_empty());
        assert!(out.first().unwrap()[1].is_finite(), "no leading NaN");
        assert!(out.last().unwrap()[1].is_finite(), "no trailing NaN");
        assert!(
            out.windows(2)
                .all(|w| !(w[0][1].is_nan() && w[1][1].is_nan())),
            "no consecutive NaNs"
        );
        assert!(
            out.windows(2).all(|w| w[0][0] <= w[1][0]),
            "timestamps must remain non-decreasing"
        );
    }

    #[test]
    fn test_export_csv_skips_internal_gap_sentinels_and_returns_real_sample_count() {
        let mut store = WaveformStore::new(100);
        store.push_sample_with_meta(
            1_000_000_000,
            &[24.5, 58.0],
            TimeSource::DeviceSample,
            Some(12),
            Some(256),
            Some(1),
        );
        // Sequence jump #12 -> #14 inserts an internal gap sentinel at midpoint 1.15s
        store.push_sample_with_meta(
            1_300_000_000,
            &[24.7, 58.5],
            TimeSource::DeviceSample,
            Some(14),
            Some(256),
            Some(2),
        );
        assert_eq!(store.gaps().len(), 1);

        let names = vec!["Temp".to_string(), "RH".to_string()];
        let mut buf = Vec::new();
        let written = store.export_csv(&mut buf, &names).unwrap();
        assert_eq!(written, 2, "must count only real samples, not gap sentinel");

        let text = String::from_utf8(buf).unwrap();
        assert_eq!(text, "time_s,Temp,RH\n1,24.5,58\n1.3,24.7,58.5\n");
    }

    #[test]
    fn test_downsample_bucketed_preserves_exit_gap_when_two_gaps_occur_in_same_bucket() {
        // Counterexample 1: two gaps inside bucket 0 (0.0..1.0) in bucketed Min-Max path
        let mut store = WaveformStore::new(200);
        store.push_sample_with_meta(
            100_000_000, // 0.1s
            &[10.0],
            TimeSource::HostRx,
            Some(1),
            Some(256),
            Some(1),
        );
        // Gap #1 at 0.25s (bucket 0), sample at 0.4s (bucket 0)
        store.push_sample_with_meta(
            400_000_000, // 0.4s
            &[20.0],
            TimeSource::HostRx,
            Some(3),
            Some(256),
            Some(2),
        );
        // Gap #2 at 0.90s (bucket 0), sample at 1.4s (bucket 1)
        store.push_sample_with_meta(
            1_400_000_000, // 1.4s
            &[80.0],
            TimeSource::HostRx,
            Some(5),
            Some(256),
            Some(3),
        );
        // Push seq 6..=30 across 1.5s..9.5s so (hi - lo) > 2 * pixel_width (forces bucketed path)
        for idx in 0..25u64 {
            let seq = 6 + idx;
            let ts_ns = 1_500_000_000 + idx * 320_000_000;
            store.push_sample_with_meta(
                ts_ns,
                &[80.0 + idx as f64],
                TimeSource::HostRx,
                Some(seq),
                Some(256),
                Some(4 + idx),
            );
        }

        let mut out = Vec::new();
        store.downsample_minmax(0, 0.0, 10.0, 10, &mut out);

        let pos_20 = out
            .iter()
            .position(|p| (p[0] - 0.4).abs() < 1e-9 && (p[1] - 20.0).abs() < 1e-9)
            .expect("expected sample [0.4, 20.0]");
        let pos_80 = out
            .iter()
            .position(|p| (p[0] - 1.4).abs() < 1e-9 && (p[1] - 80.0).abs() < 1e-9)
            .expect("expected sample [1.4, 80.0]");
        assert!(pos_20 < pos_80);
        assert!(
            out[pos_20 + 1..pos_80].iter().any(|p| p[1].is_nan()),
            "must emit NaN break between [0.4, 20.0] and [1.4, 80.0], got {out:?}"
        );
        assert!(out.windows(2).all(|w| w[0][0] <= w[1][0]));

        // Counterexample 2: left viewport anchor followed by gap at start of bucket 0 + exit gap at end of bucket 0
        let mut anchored = WaveformStore::new(200);
        anchored.push_sample_with_meta(
            500_000_000, // 0.5s (left anchor for viewport [1.0, 11.0])
            &[5.0],
            TimeSource::HostRx,
            Some(1),
            Some(256),
            Some(1),
        );
        // Gap #1 at 1.1s (bucket 0), sample at 1.7s (bucket 0)
        anchored.push_sample_with_meta(
            1_700_000_000, // 1.7s
            &[20.0],
            TimeSource::HostRx,
            Some(3),
            Some(256),
            Some(2),
        );
        // Gap #2 at 1.9s (bucket 0), sample at 2.1s (bucket 1)
        anchored.push_sample_with_meta(
            2_100_000_000, // 2.1s
            &[80.0],
            TimeSource::HostRx,
            Some(5),
            Some(256),
            Some(3),
        );
        for idx in 0..25u64 {
            let seq = 6 + idx;
            let ts_ns = 2_200_000_000 + idx * 320_000_000;
            anchored.push_sample_with_meta(
                ts_ns,
                &[80.0 + idx as f64],
                TimeSource::HostRx,
                Some(seq),
                Some(256),
                Some(4 + idx),
            );
        }

        anchored.downsample_minmax(0, 1.0, 11.0, 10, &mut out);
        let p_anchor = out
            .iter()
            .position(|p| (p[0] - 0.5).abs() < 1e-9 && (p[1] - 5.0).abs() < 1e-9)
            .expect("expected left anchor [0.5, 5.0]");
        let p_mid = out
            .iter()
            .position(|p| (p[0] - 1.7).abs() < 1e-9 && (p[1] - 20.0).abs() < 1e-9)
            .expect("expected bucket-0 sample [1.7, 20.0]");
        let p_next = out
            .iter()
            .position(|p| (p[0] - 2.1).abs() < 1e-9 && (p[1] - 80.0).abs() < 1e-9)
            .expect("expected bucket-1 sample [2.1, 80.0]");
        assert!(
            out[p_anchor + 1..p_mid].iter().any(|p| p[1].is_nan()),
            "must emit NaN break between left anchor and bucket-0 sample, got {out:?}"
        );
        assert!(
            out[p_mid + 1..p_next].iter().any(|p| p[1].is_nan()),
            "must emit NaN break between bucket-0 sample and bucket-1 sample, got {out:?}"
        );
        assert!(out.windows(2).all(|w| w[0][0] <= w[1][0]));
        assert!(
            out.windows(2)
                .all(|w| !(w[0][1].is_nan() && w[1][1].is_nan())),
            "must never emit consecutive NaNs"
        );
    }

    #[test]
    fn test_observe_sequence_only_sparse_latest_value_eviction_and_time_for_frame_id() {
        let mut store = WaveformStore::new(4);

        // 1) Consecutive non-plotted frame (#11 READ_INFO) between #10 and #12 produces ZERO phantom gaps
        store.push_sample_with_meta(
            1_000_000_000,
            &[25.5, 60.0, f64::NAN],
            TimeSource::DeviceSample,
            Some(10),
            Some(256),
            Some(100),
        );
        store.observe_sequence_only(11, Some(256));
        store.push_sample_with_meta(
            1_200_000_000,
            &[f64::NAN, f64::NAN, 3.7],
            TimeSource::DeviceSample,
            Some(12),
            Some(256),
            Some(102),
        );
        assert!(store.gaps().is_empty());
        assert_eq!(store.total_missing_frames(), 0);

        // Sparse channels retain their latest real finite value without flickering to None
        assert_eq!(store.latest_value(0), Some(25.5));
        assert_eq!(store.latest_value(1), Some(60.0));
        assert_eq!(store.latest_value(2), Some(3.7));

        // Exact frame_id -> plotted timestamp lookup
        assert_eq!(store.time_for_frame_id(100), Some(1.0));
        assert_eq!(store.time_for_frame_id(102), Some(1.2));
        assert_eq!(store.time_for_frame_id(999), None);

        // CSV export writes empty cells for sparse NaN slots (never "NaN")
        let mut csv = Vec::new();
        let rows = store
            .export_csv(
                &mut csv,
                &[
                    "温度 (°C)".to_string(),
                    "湿度 (%RH)".to_string(),
                    "电池电压 (V)".to_string(),
                ],
            )
            .unwrap();
        assert_eq!(rows, 2);
        let csv_text = String::from_utf8(csv).unwrap();
        assert_eq!(
            csv_text,
            "time_s,温度 (°C),湿度 (%RH),电池电压 (V)\n1,25.5,60,\n1.2,,,3.7\n"
        );
        assert!(!csv_text.contains("NaN"));

        // 2) Real missing frame (#13 dropped before non-plotted #14 READ_INFO) MUST still record gap
        store.observe_sequence_only(14, Some(256));
        assert_eq!(store.gaps().len(), 1);
        assert_eq!(store.gaps()[0].prev_seq, 12);
        assert_eq!(store.gaps()[0].next_seq, 14);
        assert_eq!(store.gaps()[0].missing_count, 1);
        assert_eq!(store.total_missing_frames(), 1);

        // 3) Evicting the only finite sample of channels 0 & 1 clears their latest_value back to None
        store.push_sample_with_meta(
            1_400_000_000,
            &[f64::NAN, f64::NAN, 3.8],
            TimeSource::DeviceSample,
            Some(15),
            Some(256),
            Some(105),
        );
        // Buffer now has 4 slots: [f100(25.5,60,NaN), f102(NaN,NaN,3.7), gap, f105(NaN,NaN,3.8)]
        assert_eq!(store.latest_value(0), Some(25.5));
        assert_eq!(store.time_for_frame_id(100), Some(1.0));

        // Push one more NaN-for-ch0 sample -> evicts f100 from the 4-slot ring
        store.push_sample_with_meta(
            1_600_000_000,
            &[f64::NAN, f64::NAN, 3.9],
            TimeSource::DeviceSample,
            Some(16),
            Some(256),
            Some(106),
        );
        assert_eq!(store.latest_value(0), None);
        assert_eq!(store.latest_value(1), None);
        assert_eq!(store.latest_value(2), Some(3.9));
        assert_eq!(store.time_for_frame_id(100), None);
        assert_eq!(store.time_for_frame_id(106), Some(1.6));
    }
}
