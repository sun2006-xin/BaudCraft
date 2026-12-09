//! Streaming JustFloat (little-endian IEEE 754 `f32` + 4-byte tail) protocol codec.

use baudcraft_core::{DecodedEvent, MAX_WAVEFORM_CHANNELS, ProtocolCodec};

use crate::{DEFAULT_MAX_ABS_VALUE, MAX_REMAINDER_BYTES};

/// Mandatory 4-byte frame tail for the JustFloat binary protocol (LE `+inf` `f32`).
pub const JUSTFLOAT_TAIL: [u8; 4] = [0x00, 0x00, 0x80, 0x7F];

const MAX_JUSTFLOAT_PAYLOAD_BYTES: usize = MAX_WAVEFORM_CHANNELS * 4;
const TAIL_OVERLAP_BYTES: usize = JUSTFLOAT_TAIL.len() - 1;

/// Streaming decoder for the JustFloat binary protocol.
///
/// Each frame consists of `1..=MAX_WAVEFORM_CHANNELS` little-endian IEEE 754 `f32` values
/// terminated by [`JUSTFLOAT_TAIL`] (`[0x00, 0x00, 0x80, 0x7F]`).
///
/// # Framing & Safety Guarantees
/// - Scans incoming chunks in strict `O(N)` time using a cursor without per-frame buffer draining.
/// - Handles arbitrary chunk splits, including splitting [`JUSTFLOAT_TAIL`] across chunk boundaries
///   and consecutive `0x00` sequences (e.g., `0.0f32` immediately preceding the tail).
/// - Rejects empty frames, non-4-byte-aligned payloads, channel counts exceeding
///   [`MAX_WAVEFORM_CHANNELS`], non-finite floats, and values with `|v| > max_abs_value`, emitting
///   a [`DecodedEvent::CodecWarning`] without altering channel topology.
/// - Enforces [`MAX_REMAINDER_BYTES`] (64 KiB) across both single oversized chunks and accumulated
///   partial chunks, retaining only the trailing 3 bytes on overflow so a split tail at the cap
///   boundary is never missed and valid streams resynchronize within at most 2 frames.
#[derive(Debug, Clone)]
pub struct JustFloatCodec {
    remainder: Vec<u8>,
    last_channel_count: Option<usize>,
    max_abs_value: f64,
}

impl Default for JustFloatCodec {
    fn default() -> Self {
        Self::new()
    }
}

impl JustFloatCodec {
    /// Creates a new `JustFloatCodec` with [`DEFAULT_MAX_ABS_VALUE`].
    #[must_use]
    pub fn new() -> Self {
        Self::with_max_abs_value(DEFAULT_MAX_ABS_VALUE)
    }

    /// Creates a new `JustFloatCodec` with a custom outlier threshold.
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

    /// Resets the streaming remainder buffer and channel topology memory.
    pub fn reset(&mut self) {
        self.remainder.clear();
        self.last_channel_count = None;
    }
}

impl ProtocolCodec for JustFloatCodec {
    fn decode(&mut self, data: &[u8], ts_ns: u64, out: &mut Vec<DecodedEvent>) {
        if data.is_empty() {
            return;
        }

        let mut cursor = 0usize;

        // Step 1: Resolve any partial frame carried over in `self.remainder`.
        if !self.remainder.is_empty() {
            let rem_len = self.remainder.len();
            let rem_suffix_start = rem_len.saturating_sub(TAIL_OVERLAP_BYTES);
            let rem_suffix = &self.remainder[rem_suffix_start..];
            let data_prefix_len = data.len().min(TAIL_OVERLAP_BYTES);

            // Stack-allocated bridge checks whether the 4-byte tail straddles remainder | data.
            let mut bridge = [0u8; TAIL_OVERLAP_BYTES * 2];
            let bridge_len = rem_suffix.len() + data_prefix_len;
            bridge[..rem_suffix.len()].copy_from_slice(rem_suffix);
            bridge[rem_suffix.len()..bridge_len].copy_from_slice(&data[..data_prefix_len]);

            if let Some(bridge_pos) = find_justfloat_tail(&bridge[..bridge_len]) {
                let payload_end = rem_suffix_start + bridge_pos;
                let consumed_from_data = (bridge_pos + JUSTFLOAT_TAIL.len()) - rem_suffix.len();
                decode_payload(
                    &self.remainder[..payload_end],
                    ts_ns,
                    self.max_abs_value,
                    &mut self.last_channel_count,
                    out,
                );
                self.remainder.clear();
                cursor = consumed_from_data;
            } else if let Some(tail_pos) = find_justfloat_tail(data) {
                let total_payload_len = rem_len.saturating_add(tail_pos);
                if total_payload_len == 0 || !total_payload_len.is_multiple_of(4) {
                    out.push(DecodedEvent::CodecWarning(format!(
                        "JustFloat frame payload length ({total_payload_len} bytes) is empty or not 4-byte aligned; dropped"
                    )));
                } else if total_payload_len > MAX_JUSTFLOAT_PAYLOAD_BYTES {
                    let ch_count = total_payload_len / 4;
                    out.push(DecodedEvent::CodecWarning(format!(
                        "JustFloat frame exceeded maximum {MAX_WAVEFORM_CHANNELS} channels ({ch_count} channels); dropped"
                    )));
                } else {
                    self.remainder.extend_from_slice(&data[..tail_pos]);
                    decode_payload(
                        &self.remainder,
                        ts_ns,
                        self.max_abs_value,
                        &mut self.last_channel_count,
                        out,
                    );
                }
                self.remainder.clear();
                cursor = tail_pos + JUSTFLOAT_TAIL.len();
            } else {
                let total_len = rem_len.saturating_add(data.len());
                if total_len > MAX_REMAINDER_BYTES {
                    retain_tail_overlap(&mut self.remainder, data);
                    out.push(DecodedEvent::CodecWarning(format!(
                        "JustFloat remainder exceeded {MAX_REMAINDER_BYTES} bytes ({total_len} bytes) without frame tail; retained last {} bytes to resync",
                        self.remainder.len()
                    )));
                } else {
                    self.remainder.extend_from_slice(data);
                }
                return;
            }
        }

        // Step 2: Scan all remaining complete frames directly from `&data[cursor..]` in O(N) time.
        while cursor < data.len() {
            match find_justfloat_tail(&data[cursor..]) {
                Some(rel_pos) => {
                    let payload = &data[cursor..cursor + rel_pos];
                    decode_payload(
                        payload,
                        ts_ns,
                        self.max_abs_value,
                        &mut self.last_channel_count,
                        out,
                    );
                    cursor += rel_pos + JUSTFLOAT_TAIL.len();
                }
                None => {
                    let tail = &data[cursor..];
                    if tail.len() > MAX_REMAINDER_BYTES {
                        let keep_start = tail.len() - TAIL_OVERLAP_BYTES;
                        self.remainder.extend_from_slice(&tail[keep_start..]);
                        out.push(DecodedEvent::CodecWarning(format!(
                            "JustFloat remainder exceeded {MAX_REMAINDER_BYTES} bytes ({} bytes) without frame tail; retained last {} bytes to resync",
                            tail.len(),
                            self.remainder.len()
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

#[inline]
fn find_justfloat_tail(bytes: &[u8]) -> Option<usize> {
    bytes
        .windows(JUSTFLOAT_TAIL.len())
        .position(|window| window == JUSTFLOAT_TAIL)
}

fn retain_tail_overlap(remainder: &mut Vec<u8>, incoming: &[u8]) {
    if incoming.len() >= TAIL_OVERLAP_BYTES {
        remainder.clear();
        remainder.extend_from_slice(&incoming[incoming.len() - TAIL_OVERLAP_BYTES..]);
        return;
    }

    let need_from_rem = TAIL_OVERLAP_BYTES - incoming.len();
    let rem_len = remainder.len();
    let take_from_rem = need_from_rem.min(rem_len);
    let mut tail = [0u8; TAIL_OVERLAP_BYTES];
    tail[..take_from_rem].copy_from_slice(&remainder[rem_len - take_from_rem..]);
    tail[take_from_rem..take_from_rem + incoming.len()].copy_from_slice(incoming);
    remainder.clear();
    remainder.extend_from_slice(&tail[..take_from_rem + incoming.len()]);
}

fn decode_payload(
    payload: &[u8],
    ts_ns: u64,
    max_abs_value: f64,
    last_channel_count: &mut Option<usize>,
    out: &mut Vec<DecodedEvent>,
) {
    let (chunks, trailing) = payload.as_chunks::<4>();
    if chunks.is_empty() || !trailing.is_empty() {
        out.push(DecodedEvent::CodecWarning(format!(
            "JustFloat frame payload length ({} bytes) is empty or not 4-byte aligned; dropped",
            payload.len()
        )));
        return;
    }

    let channel_count = chunks.len();
    if channel_count > MAX_WAVEFORM_CHANNELS {
        out.push(DecodedEvent::CodecWarning(format!(
            "JustFloat frame exceeded maximum {MAX_WAVEFORM_CHANNELS} channels ({channel_count} channels); dropped"
        )));
        return;
    }

    let mut channels = Vec::with_capacity(channel_count);
    for &bytes in chunks {
        let value = f64::from(f32::from_le_bytes(bytes));
        if !value.is_finite() || value.abs() > max_abs_value {
            out.push(DecodedEvent::CodecWarning(format!(
                "JustFloat rejected non-finite or out-of-range sample ({value}); dropped frame"
            )));
            return;
        }
        channels.push(value);
    }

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

    fn encode_frame(values: &[f32]) -> Vec<u8> {
        let mut buf = Vec::with_capacity(values.len() * 4 + 4);
        for &v in values {
            buf.extend_from_slice(&v.to_le_bytes());
        }
        buf.extend_from_slice(&JUSTFLOAT_TAIL);
        buf
    }

    #[test]
    fn test_justfloat_split_tail_and_misaligned_prefix_resync() {
        let mut codec = JustFloatCodec::default();
        let mut out = Vec::new();
        let mut frame = Vec::new();
        // Misaligned 3-byte garbage prefix + tail -> rejected with CodecWarning
        frame.extend_from_slice(&[0xAA, 0xBB, 0xCC, 0x00, 0x00, 0x80, 0x7F]);
        // Valid 2-channel frame split right inside the 4-byte tail!
        frame.extend_from_slice(&1.5f32.to_le_bytes());
        frame.extend_from_slice(&(-2.25f32).to_le_bytes());
        frame.extend_from_slice(&[0x00, 0x00, 0x80, 0x7F]);

        let split_at = frame.len() - 2; // cuts 0x00 0x00 | 0x80 0x7F
        codec.decode(&frame[..split_at], 1_000, &mut out);
        codec.decode(&frame[split_at..], 2_000, &mut out);

        let samples: Vec<_> = out
            .iter()
            .filter_map(|e| match e {
                DecodedEvent::WaveformBatch { channels, .. } => Some(channels.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(samples, vec![vec![1.5, -2.25]]);
        assert!(
            out.iter()
                .any(|e| matches!(e, DecodedEvent::CodecWarning(_)))
        );
    }

    #[test]
    fn test_garble_then_valid_resyncs_within_two_frames_without_y_pollution() {
        let mut codec = JustFloatCodec::default();
        let mut out = Vec::new();
        // 70 KB garble > 64 KB cap + crafted huge 1e38 float with valid tail
        codec.decode(&vec![0xFF; 70 * 1024], 1_000, &mut out);
        let mut huge = Vec::new();
        huge.extend_from_slice(&1e38f32.to_le_bytes());
        huge.extend_from_slice(&[0x00, 0x00, 0x80, 0x7F]);
        codec.decode(&huge, 2_000, &mut out);
        out.clear();

        // Switch back to valid baud rate: 2 valid frames
        let mut valid = Vec::new();
        for v in [10.0f32, 20.0f32] {
            valid.extend_from_slice(&v.to_le_bytes());
            valid.extend_from_slice(&[0x00, 0x00, 0x80, 0x7F]);
        }
        codec.decode(&valid, 3_000, &mut out);
        let samples: Vec<_> = out
            .iter()
            .filter_map(|e| match e {
                DecodedEvent::WaveformBatch { channels, .. } => Some(channels[0]),
                _ => None,
            })
            .collect();
        assert!(samples.contains(&20.0));
        assert!(samples.iter().all(|v| v.is_finite() && v.abs() <= 1e12));
    }

    #[test]
    fn test_justfloat_byte_by_byte_and_zero_float_overlapping_tail() {
        // 0.0f32 is [0x00, 0x00, 0x00, 0x00], so 0.0f32 + tail has six consecutive 0x00 bytes!
        let mut stream = encode_frame(&[0.0, -0.0, 3.5]);
        stream.extend_from_slice(&encode_frame(&[0.0]));

        // Test every possible 2-way split point AND byte-by-byte feeding
        let mut byte_codec = JustFloatCodec::default();
        let mut byte_out = Vec::new();
        for &b in &stream {
            byte_codec.decode(&[b], 500, &mut byte_out);
        }
        assert_eq!(
            byte_out,
            vec![
                DecodedEvent::ChannelTopologyChanged { channel_count: 3 },
                DecodedEvent::WaveformBatch {
                    timestamp_ns: 500,
                    channels: vec![0.0, -0.0, 3.5],
                },
                DecodedEvent::ChannelTopologyChanged { channel_count: 1 },
                DecodedEvent::WaveformBatch {
                    timestamp_ns: 500,
                    channels: vec![0.0],
                },
            ]
        );
        assert_eq!(byte_codec.remainder_len(), 0);

        for split in 1..stream.len() {
            let mut codec = JustFloatCodec::default();
            let mut out = Vec::new();
            codec.decode(&stream[..split], 500, &mut out);
            codec.decode(&stream[split..], 500, &mut out);
            assert_eq!(out, byte_out, "mismatch at split index {split}");
        }
    }

    #[test]
    fn test_justfloat_rejects_empty_misaligned_nonfinite_outlier_and_channel_limit() {
        let mut codec = JustFloatCodec::with_max_abs_value(50.0);
        assert_eq!(codec.max_abs_value(), 50.0);
        assert_eq!(
            JustFloatCodec::with_max_abs_value(f64::INFINITY).max_abs_value(),
            DEFAULT_MAX_ABS_VALUE
        );

        let mut out = Vec::new();
        // Empty frame
        codec.decode(&JUSTFLOAT_TAIL, 1, &mut out);
        // Misaligned frames (1, 2, 3, 5 bytes)
        for len in [1usize, 2, 3, 5] {
            let mut bad = vec![0x11; len];
            bad.extend_from_slice(&JUSTFLOAT_TAIL);
            codec.decode(&bad, 2, &mut out);
        }
        // NaN, -inf, outlier > 50.0
        codec.decode(&encode_frame(&[1.0, f32::NAN]), 3, &mut out);
        codec.decode(&encode_frame(&[f32::NEG_INFINITY]), 4, &mut out);
        codec.decode(&encode_frame(&[-50.5]), 5, &mut out);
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

        // 64 channels accepted, 65 channels rejected
        out.clear();
        let ok_64 = vec![1.25f32; MAX_WAVEFORM_CHANNELS];
        codec.decode(&encode_frame(&ok_64), 6, &mut out);
        assert!(out.iter().any(|e| matches!(
            e,
            DecodedEvent::WaveformBatch { channels, .. } if channels.len() == MAX_WAVEFORM_CHANNELS
        )));

        out.clear();
        let bad_65 = vec![1.25f32; MAX_WAVEFORM_CHANNELS + 1];
        codec.decode(&encode_frame(&bad_65), 7, &mut out);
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
    fn test_justfloat_accumulated_64kb_cap_retains_last_3_bytes_and_reset() {
        let mut codec = JustFloatCodec::default();
        let mut out = Vec::new();

        // Feed 40 KB then 30 KB ending with partial tail [0x00, 0x00]
        codec.decode(&vec![0xAA; 40 * 1024], 100, &mut out);
        assert_eq!(codec.remainder_len(), 40 * 1024);

        let mut chunk2 = vec![0xBB; 30 * 1024];
        chunk2.extend_from_slice(&[0x00, 0x00]);
        codec.decode(&chunk2, 200, &mut out);
        assert_eq!(codec.remainder_len(), 3);
        assert!(
            out.iter()
                .any(|e| matches!(e, DecodedEvent::CodecWarning(_)))
        );

        // Next chunk completes the split tail [0x80, 0x7F] followed immediately by a valid frame!
        out.clear();
        let mut chunk3 = vec![0x80, 0x7F];
        chunk3.extend_from_slice(&encode_frame(&[42.0]));
        codec.decode(&chunk3, 300, &mut out);
        let samples: Vec<_> = out
            .iter()
            .filter_map(|e| match e {
                DecodedEvent::WaveformBatch { channels, .. } => Some(channels.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(samples, vec![vec![42.0]]);

        // Reset clears remainder and topology memory
        codec.decode(&[0x12, 0x34], 400, &mut out);
        assert_eq!(codec.remainder_len(), 2);
        codec.reset();
        assert_eq!(codec.remainder_len(), 0);
        out.clear();
        codec.decode(&encode_frame(&[42.0]), 500, &mut out);
        assert_eq!(
            out,
            vec![
                DecodedEvent::ChannelTopologyChanged { channel_count: 1 },
                DecodedEvent::WaveformBatch {
                    timestamp_ns: 500,
                    channels: vec![42.0],
                },
            ]
        );
    }

    #[test]
    fn test_justfloat_exact_64kb_boundary_split_tail_1byte_overflow() {
        let mut codec = JustFloatCodec::default();
        let mut out = Vec::new();

        // Fill exactly MAX_REMAINDER_BYTES ending with [0x00, 0x00]
        let mut exact = vec![0x55; MAX_REMAINDER_BYTES];
        exact[MAX_REMAINDER_BYTES - 2] = 0x00;
        exact[MAX_REMAINDER_BYTES - 1] = 0x00;
        codec.decode(&exact, 10, &mut out);
        assert_eq!(codec.remainder_len(), MAX_REMAINDER_BYTES);
        assert!(out.is_empty());

        // Single byte 0x80 triggers 64 KiB + 1 overflow; must retain [0x00, 0x00, 0x80]
        codec.decode(&[0x80], 20, &mut out);
        assert_eq!(codec.remainder_len(), 3);
        assert!(
            out.iter()
                .any(|e| matches!(e, DecodedEvent::CodecWarning(_)))
        );

        // Next chunk starts with 0x7F completing the tail, immediately followed by a valid frame
        out.clear();
        let mut next = vec![0x7F];
        next.extend_from_slice(&encode_frame(&[-7.5, 8.25]));
        codec.decode(&next, 30, &mut out);
        let samples: Vec<_> = out
            .iter()
            .filter_map(|e| match e {
                DecodedEvent::WaveformBatch { channels, .. } => Some(channels.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(samples, vec![vec![-7.5, 8.25]]);
    }

    #[test]
    fn test_justfloat_large_batch_linear_scan() {
        let mut codec = JustFloatCodec::default();
        let mut out = Vec::new();
        let mut payload = Vec::with_capacity(10_000 * 12);
        for i in 0..10_000u32 {
            payload.extend_from_slice(&(i as f32).to_le_bytes());
            payload.extend_from_slice(&(-(i as f32)).to_le_bytes());
            payload.extend_from_slice(&JUSTFLOAT_TAIL);
        }
        codec.decode(&payload, 7_777, &mut out);
        let batch_count = out
            .iter()
            .filter(|e| matches!(e, DecodedEvent::WaveformBatch { .. }))
            .count();
        assert_eq!(batch_count, 10_000);
        assert_eq!(codec.remainder_len(), 0);
    }
}
