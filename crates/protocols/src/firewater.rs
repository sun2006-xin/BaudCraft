//! Streaming FireWater (ASCII CSV line) protocol codec.

use baudcraft_core::{DecodedEvent, MAX_WAVEFORM_CHANNELS, ProtocolCodec};

use crate::{DEFAULT_MAX_ABS_VALUE, MAX_REMAINDER_BYTES};

/// Streaming decoder for the FireWater text protocol (`[prefix:]v0,v1,...\r?\n`).
///
/// # Framing & Safety Guarantees
/// - Scans incoming chunks in strict `O(N)` time using a cursor without per-frame buffer draining.
/// - Handles arbitrary chunk splits (including byte-by-byte delivery and split `\r\n` endings).
/// - Strips an optional channel prefix before the first `:` character on each line.
/// - Enforces [`MAX_REMAINDER_BYTES`] (64 KiB) across both single oversized chunks and accumulated
///   partial chunks; overflowing lines are discarded until the next `\n` with a
///   [`DecodedEvent::CodecWarning`].
/// - Rejects empty frames, invalid UTF-8, channel counts exceeding [`MAX_WAVEFORM_CHANNELS`],
///   non-finite floats (`NaN`, `±inf`), and values with `|v| > max_abs_value`.
#[derive(Debug, Clone)]
pub struct FireWaterCodec {
    remainder: Vec<u8>,
    discarding_oversized_line: bool,
    last_channel_count: Option<usize>,
    max_abs_value: f64,
}

impl Default for FireWaterCodec {
    fn default() -> Self {
        Self::new()
    }
}

impl FireWaterCodec {
    /// Creates a new `FireWaterCodec` with [`DEFAULT_MAX_ABS_VALUE`].
    #[must_use]
    pub fn new() -> Self {
        Self::with_max_abs_value(DEFAULT_MAX_ABS_VALUE)
    }

    /// Creates a new `FireWaterCodec` with a custom outlier threshold.
    ///
    /// If `max_abs` is non-finite or non-positive, falls back to [`DEFAULT_MAX_ABS_VALUE`] so the
    /// outlier guard cannot be bypassed.
    #[must_use]
    pub fn with_max_abs_value(max_abs: f64) -> Self {
        let sanitized = if max_abs.is_finite() && max_abs > 0.0 {
            max_abs
        } else {
            DEFAULT_MAX_ABS_VALUE
        };
        Self {
            remainder: Vec::new(),
            discarding_oversized_line: false,
            last_channel_count: None,
            max_abs_value: sanitized,
        }
    }

    /// Returns the configured maximum accepted absolute sample value.
    #[must_use]
    pub const fn max_abs_value(&self) -> f64 {
        self.max_abs_value
    }

    /// Returns the number of buffered partial bytes currently held across chunks.
    #[must_use]
    pub fn remainder_len(&self) -> usize {
        self.remainder.len()
    }

    /// Resets the streaming remainder buffer, oversized-line discard state, and channel topology
    /// memory.
    pub fn reset(&mut self) {
        self.remainder.clear();
        self.discarding_oversized_line = false;
        self.last_channel_count = None;
    }
}

impl ProtocolCodec for FireWaterCodec {
    fn decode(&mut self, data: &[u8], ts_ns: u64, out: &mut Vec<DecodedEvent>) {
        if data.is_empty() {
            return;
        }

        let mut cursor = 0usize;

        // If a previous chunk overflowed MAX_REMAINDER_BYTES without a newline, skip bytes until
        // the terminating '\n' of that corrupted line so resynchronization starts cleanly.
        if self.discarding_oversized_line {
            match find_newline(data) {
                Some(nl_idx) => {
                    self.discarding_oversized_line = false;
                    cursor = nl_idx + 1;
                }
                None => return,
            }
        }

        // Complete any partial line carried over from previous chunks.
        if !self.remainder.is_empty() && cursor < data.len() {
            match find_newline(&data[cursor..]) {
                Some(rel_nl) => {
                    let segment = &data[cursor..cursor + rel_nl];
                    let total_len = self.remainder.len().saturating_add(segment.len());
                    if total_len > MAX_REMAINDER_BYTES {
                        self.remainder.clear();
                        out.push(DecodedEvent::CodecWarning(format!(
                            "FireWater line exceeded {MAX_REMAINDER_BYTES} bytes ({total_len} bytes); dropped to resync"
                        )));
                    } else {
                        self.remainder.extend_from_slice(segment);
                        decode_line(
                            &self.remainder,
                            ts_ns,
                            self.max_abs_value,
                            &mut self.last_channel_count,
                            out,
                        );
                        self.remainder.clear();
                    }
                    cursor += rel_nl + 1;
                }
                None => {
                    let tail = &data[cursor..];
                    let total_len = self.remainder.len().saturating_add(tail.len());
                    if total_len > MAX_REMAINDER_BYTES {
                        self.remainder.clear();
                        self.discarding_oversized_line = true;
                        out.push(DecodedEvent::CodecWarning(format!(
                            "FireWater remainder exceeded {MAX_REMAINDER_BYTES} bytes ({total_len} bytes) without newline; cleared buffer to resync"
                        )));
                    } else {
                        self.remainder.extend_from_slice(tail);
                    }
                    return;
                }
            }
        }

        // Decode all remaining complete lines directly from `data` with zero intermediate copying.
        while cursor < data.len() {
            match find_newline(&data[cursor..]) {
                Some(rel_nl) => {
                    let line = &data[cursor..cursor + rel_nl];
                    if line.len() > MAX_REMAINDER_BYTES {
                        out.push(DecodedEvent::CodecWarning(format!(
                            "FireWater line exceeded {MAX_REMAINDER_BYTES} bytes ({} bytes); dropped to resync",
                            line.len()
                        )));
                    } else {
                        decode_line(
                            line,
                            ts_ns,
                            self.max_abs_value,
                            &mut self.last_channel_count,
                            out,
                        );
                    }
                    cursor += rel_nl + 1;
                }
                None => {
                    let tail = &data[cursor..];
                    if tail.len() > MAX_REMAINDER_BYTES {
                        self.discarding_oversized_line = true;
                        out.push(DecodedEvent::CodecWarning(format!(
                            "FireWater remainder exceeded {MAX_REMAINDER_BYTES} bytes ({} bytes) without newline; cleared buffer to resync",
                            tail.len()
                        )));
                    } else {
                        self.remainder.extend_from_slice(tail);
                    }
                    break;
                }
            }
        }
    }
}

const MAX_WARNING_PREVIEW_ESCAPED_BYTES: usize = 48;

#[inline]
fn find_newline(bytes: &[u8]) -> Option<usize> {
    bytes.iter().position(|&b| b == b'\n')
}

/// Formats an untrusted token into an `O(1)` bounded, debug-escaped preview on valid UTF-8
/// character boundaries so malformed 64 KiB lines cannot amplify `CodecWarning` allocations.
fn format_token_preview(token: &str) -> String {
    let mut escaped = String::with_capacity(token.len().min(MAX_WARNING_PREVIEW_ESCAPED_BYTES));
    let mut truncated = false;

    for ch in token.chars() {
        let esc_len: usize = ch.escape_debug().map(char::len_utf8).sum();
        if escaped.len().saturating_add(esc_len) > MAX_WARNING_PREVIEW_ESCAPED_BYTES {
            truncated = true;
            break;
        }
        escaped.extend(ch.escape_debug());
    }

    if truncated {
        format!("\"{escaped}...\" ({} bytes)", token.len())
    } else {
        format!("\"{escaped}\"")
    }
}

fn decode_line(
    line: &[u8],
    ts_ns: u64,
    max_abs_value: f64,
    last_channel_count: &mut Option<usize>,
    out: &mut Vec<DecodedEvent>,
) {
    let trimmed_cr = line.strip_suffix(b"\r").unwrap_or(line);
    let Ok(text) = std::str::from_utf8(trimmed_cr) else {
        out.push(DecodedEvent::CodecWarning(
            "FireWater line contains invalid UTF-8 bytes; dropped".to_string(),
        ));
        return;
    };

    let payload = match text.split_once(':') {
        Some((_prefix, rest)) => rest,
        None => text,
    }
    .trim();

    if payload.is_empty() {
        out.push(DecodedEvent::CodecWarning(
            "FireWater line has empty payload; dropped".to_string(),
        ));
        return;
    }

    let mut channels = Vec::new();
    for token in payload.split(',') {
        if channels.len() >= MAX_WAVEFORM_CHANNELS {
            out.push(DecodedEvent::CodecWarning(format!(
                "FireWater line exceeded maximum {MAX_WAVEFORM_CHANNELS} channels; dropped"
            )));
            return;
        }
        let trimmed = token.trim();
        let Ok(value) = trimmed.parse::<f64>() else {
            let preview = format_token_preview(trimmed);
            out.push(DecodedEvent::CodecWarning(format!(
                "FireWater failed to parse float token {preview}; dropped line"
            )));
            return;
        };
        if !value.is_finite() || value.abs() > max_abs_value {
            out.push(DecodedEvent::CodecWarning(format!(
                "FireWater rejected non-finite or out-of-range sample ({value}); dropped line"
            )));
            return;
        }
        channels.push(value);
    }

    if channels.is_empty() {
        out.push(DecodedEvent::CodecWarning(
            "FireWater line produced zero channels; dropped".to_string(),
        ));
        return;
    }

    let channel_count = channels.len();
    if *last_channel_count != Some(channel_count) {
        *last_channel_count = Some(channel_count);
        out.push(DecodedEvent::ChannelTopologyChanged { channel_count });
    }
    out.push(DecodedEvent::WaveformBatch {
        timestamp_ns: ts_ns,
        channels,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_firewater_parses_split_lines_prefix_and_filters_nan_inf() {
        let mut codec = FireWaterCodec::default();
        let mut out = Vec::new();
        codec.decode(b"sensor:1.25,-2.5,", 1_000, &mut out);
        assert!(out.is_empty());
        codec.decode(b"3.75\r\nNaN,1.0,2.0\n4.0,5.0,6.0\n", 2_000, &mut out);
        let samples: Vec<_> = out
            .iter()
            .filter_map(|e| match e {
                DecodedEvent::WaveformBatch { channels, .. } => Some(channels.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(samples, vec![vec![1.25, -2.5, 3.75], vec![4.0, 5.0, 6.0]]);
        assert!(
            out.iter()
                .any(|e| matches!(e, DecodedEvent::CodecWarning(_)))
        );
    }

    #[test]
    fn test_firewater_byte_by_byte_split_crlf_and_scientific_notation() {
        let mut codec = FireWaterCodec::default();
        let mut out = Vec::new();
        let stream = b"pid: +1.5e-2, -3.25E+3, 0.0\r\n10.0, 20.0\n";
        for &byte in stream {
            codec.decode(&[byte], 42_000, &mut out);
        }
        assert_eq!(
            out,
            vec![
                DecodedEvent::ChannelTopologyChanged { channel_count: 3 },
                DecodedEvent::WaveformBatch {
                    timestamp_ns: 42_000,
                    channels: vec![0.015, -3250.0, 0.0],
                },
                DecodedEvent::ChannelTopologyChanged { channel_count: 2 },
                DecodedEvent::WaveformBatch {
                    timestamp_ns: 42_000,
                    channels: vec![10.0, 20.0],
                },
            ]
        );
        assert_eq!(codec.remainder_len(), 0);
    }

    #[test]
    fn test_firewater_topology_ordering_and_reset() {
        let mut codec = FireWaterCodec::default();
        let mut out = Vec::new();
        codec.decode(b"1.0,2.0\n3.0,4.0\nbad_line\n5.0,6.0\n", 10, &mut out);
        assert_eq!(out.len(), 5);
        assert_eq!(
            out[0],
            DecodedEvent::ChannelTopologyChanged { channel_count: 2 }
        );
        assert_eq!(
            out[1],
            DecodedEvent::WaveformBatch {
                timestamp_ns: 10,
                channels: vec![1.0, 2.0],
            }
        );
        assert_eq!(
            out[2],
            DecodedEvent::WaveformBatch {
                timestamp_ns: 10,
                channels: vec![3.0, 4.0],
            }
        );
        assert!(matches!(out[3], DecodedEvent::CodecWarning(_)));
        assert_eq!(
            out[4],
            DecodedEvent::WaveformBatch {
                timestamp_ns: 10,
                channels: vec![5.0, 6.0],
            }
        );

        // Buffer a partial line, then reset: both remainder and topology must clear
        codec.decode(b"99.0,100.0", 20, &mut out);
        assert!(codec.remainder_len() > 0);
        codec.reset();
        assert_eq!(codec.remainder_len(), 0);

        out.clear();
        codec.decode(b"7.0,8.0\n", 30, &mut out);
        assert_eq!(
            out,
            vec![
                DecodedEvent::ChannelTopologyChanged { channel_count: 2 },
                DecodedEvent::WaveformBatch {
                    timestamp_ns: 30,
                    channels: vec![7.0, 8.0],
                },
            ]
        );
    }

    #[test]
    fn test_firewater_rejects_empty_invalid_utf8_outliers_and_channel_limit() {
        let mut codec = FireWaterCodec::with_max_abs_value(100.0);
        assert_eq!(codec.max_abs_value(), 100.0);

        let fallback_codec = FireWaterCodec::with_max_abs_value(f64::NAN);
        assert_eq!(fallback_codec.max_abs_value(), DEFAULT_MAX_ABS_VALUE);
        let neg_fallback = FireWaterCodec::with_max_abs_value(-5.0);
        assert_eq!(neg_fallback.max_abs_value(), DEFAULT_MAX_ABS_VALUE);

        let mut out = Vec::new();
        // Empty lines, prefix-only, trailing comma, inf, outlier, invalid UTF-8
        codec.decode(b"\n\r\n   \nch:\n1.0,\ninf,1.0\n-100.1,1.0\n", 1, &mut out);
        codec.decode(&[0xFF, 0xFE, b'\n'], 2, &mut out);
        assert!(
            !out.iter()
                .any(|e| matches!(e, DecodedEvent::WaveformBatch { .. }))
        );
        assert_eq!(
            out.iter()
                .filter(|e| matches!(e, DecodedEvent::CodecWarning(_)))
                .count(),
            8
        );

        // Exactly MAX_WAVEFORM_CHANNELS (64) succeeds; MAX_WAVEFORM_CHANNELS + 1 (65) fails
        out.clear();
        let mut ok_line = (0..MAX_WAVEFORM_CHANNELS)
            .map(|i| format!("{i}"))
            .collect::<Vec<_>>()
            .join(",");
        ok_line.push('\n');
        codec.decode(ok_line.as_bytes(), 3, &mut out);
        assert!(out.iter().any(|e| matches!(
            e,
            DecodedEvent::WaveformBatch { channels, .. } if channels.len() == MAX_WAVEFORM_CHANNELS
        )));

        out.clear();
        let mut too_many = (0..=MAX_WAVEFORM_CHANNELS)
            .map(|i| format!("{i}"))
            .collect::<Vec<_>>()
            .join(",");
        too_many.push('\n');
        codec.decode(too_many.as_bytes(), 4, &mut out);
        assert!(
            !out.iter()
                .any(|e| matches!(e, DecodedEvent::WaveformBatch { .. }))
        );
        assert!(
            out.iter()
                .any(|e| matches!(e, DecodedEvent::CodecWarning(_)))
        );
    }

    #[test]
    fn test_firewater_64kb_cap_single_and_accumulated_resyncs_within_two_frames() {
        // Single oversized chunk (80 KB without newline)
        let mut codec = FireWaterCodec::default();
        let mut out = Vec::new();
        codec.decode(&vec![b'9'; 80 * 1024], 1_000, &mut out);
        assert!(codec.remainder_len() <= MAX_REMAINDER_BYTES);
        assert_eq!(codec.remainder_len(), 0);
        assert!(
            out.iter()
                .any(|e| matches!(e, DecodedEvent::CodecWarning(_)))
        );

        // Two valid frames arrive after garble: at most 2 frames to resync, zero Y pollution
        out.clear();
        codec.decode(b"10.0,1.0\n20.0,2.0\n", 2_000, &mut out);
        let samples: Vec<_> = out
            .iter()
            .filter_map(|e| match e {
                DecodedEvent::WaveformBatch { channels, .. } => Some(channels.clone()),
                _ => None,
            })
            .collect();
        assert!(samples.contains(&vec![20.0, 2.0]));
        assert!(
            samples
                .iter()
                .flatten()
                .all(|v| v.is_finite() && v.abs() <= DEFAULT_MAX_ABS_VALUE)
        );

        // Accumulated chunks exceeding 64 KB (40 KB + 30 KB, then newline + valid frame)
        codec.reset();
        out.clear();
        codec.decode(&vec![b'7'; 40 * 1024], 3_000, &mut out);
        assert_eq!(codec.remainder_len(), 40 * 1024);
        let mut second = vec![b'7'; 30 * 1024];
        second.extend_from_slice(b"\n5.5,6.5\n");
        codec.decode(&second, 4_000, &mut out);
        assert!(codec.remainder_len() <= MAX_REMAINDER_BYTES);
        assert!(
            out.iter()
                .any(|e| matches!(e, DecodedEvent::CodecWarning(_)))
        );
        let samples: Vec<_> = out
            .iter()
            .filter_map(|e| match e {
                DecodedEvent::WaveformBatch { channels, .. } => Some(channels.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(samples, vec![vec![5.5, 6.5]]);
    }

    #[test]
    fn test_firewater_single_chunk_sandwich_oversized_line_and_f64_overflow() {
        let mut codec = FireWaterCodec::default();
        let mut out = Vec::new();

        let mut payload = Vec::new();
        payload.extend_from_slice(b"1.0,2.0\n");
        payload.extend(std::iter::repeat_n(b'X', 70 * 1024));
        payload.extend_from_slice(b"\n1e309,1.0\n3.0,4.0\n");

        codec.decode(&payload, 555, &mut out);
        let samples: Vec<_> = out
            .iter()
            .filter_map(|e| match e {
                DecodedEvent::WaveformBatch { channels, .. } => Some(channels.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(samples, vec![vec![1.0, 2.0], vec![3.0, 4.0]]);
        assert_eq!(
            out.iter()
                .filter(|e| matches!(e, DecodedEvent::CodecWarning(_)))
                .count(),
            2
        );
        assert_eq!(codec.remainder_len(), 0);
    }

    #[test]
    fn test_firewater_parse_warning_bounds_64kb_control_chars_and_multibyte_utf8() {
        let mut codec = FireWaterCodec::default();
        let mut out = Vec::new();

        // 1) 64 KiB line of ESC (0x1B) control characters without commas:
        //    naive `{trimmed:?}` would allocate ~384 KiB (`\u{1b}` * 65536).
        let mut esc_line = vec![0x1B; MAX_REMAINDER_BYTES];
        esc_line.push(b'\n');
        codec.decode(&esc_line, 1_000, &mut out);

        assert_eq!(out.len(), 1);
        let DecodedEvent::CodecWarning(ref esc_msg) = out[0] else {
            panic!("expected CodecWarning for 64 KiB ESC control-char line");
        };
        assert!(
            esc_msg.len() <= 256,
            "ESC warning exceeded 256 bytes: {} bytes",
            esc_msg.len()
        );
        assert!(esc_msg.contains("..."));
        assert!(esc_msg.contains(&format!("({MAX_REMAINDER_BYTES} bytes)")));

        // 2) Long multibyte UTF-8 tokens (Chinese + Emoji) at different byte offsets around
        //    the 48-byte escaped cap to verify UTF-8 char-boundary safety (zero panic).
        for prefix in ["", "a", "ab", "abc"] {
            out.clear();
            let mut utf8_line = String::from(prefix);
            for _ in 0..40 {
                utf8_line.push_str("中文波形🚀");
            }
            let expected_token_bytes = utf8_line.len();
            utf8_line.push('\n');
            codec.decode(utf8_line.as_bytes(), 2_000, &mut out);

            assert_eq!(out.len(), 1);
            let DecodedEvent::CodecWarning(ref utf8_msg) = out[0] else {
                panic!("expected CodecWarning for multibyte UTF-8 token");
            };
            assert!(
                utf8_msg.len() <= 256,
                "UTF-8 warning exceeded 256 bytes: {} bytes",
                utf8_msg.len()
            );
            assert!(utf8_msg.contains("..."));
            assert!(utf8_msg.contains(&format!("({expected_token_bytes} bytes)")));
        }

        // 3) Short invalid token stays intact without truncation marker
        out.clear();
        codec.decode(b"bad_tok\n", 3_000, &mut out);
        assert_eq!(out.len(), 1);
        let DecodedEvent::CodecWarning(ref short_msg) = out[0] else {
            panic!("expected CodecWarning for short invalid token");
        };
        assert!(short_msg.contains("\"bad_tok\""));
        assert!(!short_msg.contains("..."));
    }

    #[test]
    fn test_firewater_large_batch_linear_scan() {
        let mut codec = FireWaterCodec::default();
        let mut out = Vec::new();
        let mut payload = Vec::with_capacity(10_000 * 12);
        for i in 0..10_000u32 {
            payload.extend_from_slice(format!("{i}.0,-{i}.5\n").as_bytes());
        }
        codec.decode(&payload, 9_999, &mut out);
        let batch_count = out
            .iter()
            .filter(|e| matches!(e, DecodedEvent::WaveformBatch { .. }))
            .count();
        assert_eq!(batch_count, 10_000);
        assert_eq!(codec.remainder_len(), 0);
    }
}
