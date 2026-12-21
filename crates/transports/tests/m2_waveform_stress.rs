use std::f64::consts::PI;
use std::hint::black_box;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use baudcraft_core::{DEFAULT_MAX_WAVEFORM_POINTS, DecodedEvent, ProtocolKind, WaveformStore};
use baudcraft_protocols::{JUSTFLOAT_TAIL, create_codec};
use baudcraft_transports::{MockTransport, SessionEngine};

const STRESS_TIMEOUT: Duration = Duration::from_secs(30);
const UI_DRAIN_BUDGET: Duration = Duration::from_millis(4);

fn encode_justfloat_frame(values: &[f32], out: &mut Vec<u8>) {
    for &v in values {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out.extend_from_slice(&JUSTFLOAT_TAIL);
}

fn generate_8ch_sample(frame_idx: usize) -> [f32; 8] {
    let t = frame_idx as f64 * 0.001; // 1 kHz sample clock (1 ms/frame)
    [
        (2.0 * PI * 1.0 * t).sin() as f32,
        (2.0 * PI * 1.0 * t).cos() as f32,
        ((2.0 * PI * 2.5 * t + 0.4).sin() * 3.3) as f32,
        ((2.0 * PI * 5.0 * t + 1.1).cos() * 5.0) as f32,
        ((2.0 * PI * 10.0 * t + 0.25).sin() * 12.0) as f32,
        ((2.0 * PI * 20.0 * t + 2.0).cos() * 0.75) as f32,
        ((2.0 * PI * 0.5 * t - 0.8).sin() * 100.0) as f32,
        ((2.0 * PI * 50.0 * t + 0.7).cos() * 24.0) as f32,
    ]
}

struct WakeSignal {
    notified: Mutex<bool>,
    cvar: Condvar,
}

impl WakeSignal {
    fn new() -> Self {
        Self {
            notified: Mutex::new(false),
            cvar: Condvar::new(),
        }
    }

    fn notify(&self) {
        let mut flag = self.notified.lock().expect("wake signal mutex poisoned");
        *flag = true;
        self.cvar.notify_all();
    }

    fn wait_bounded(&self, timeout: Duration) {
        let mut flag = self.notified.lock().expect("wake signal mutex poisoned");
        if *flag {
            *flag = false;
            return;
        }
        let (mut guard, _timeout) = self
            .cvar
            .wait_timeout(flag, timeout)
            .expect("wake signal condvar wait failed");
        *guard = false;
    }
}

fn percentile_duration(sorted: &[Duration], percentile: usize) -> Duration {
    assert!(!sorted.is_empty(), "percentile requires non-empty slice");
    let rank = (sorted.len() * percentile).div_ceil(100);
    let idx = rank.saturating_sub(1).min(sorted.len() - 1);
    sorted[idx]
}

#[test]
fn test_m2_justfloat_8ch_1khz_sustained_zero_error_zero_drop() {
    const TOTAL_FRAMES: usize = 10_000;
    const CHANNELS: usize = 8;
    const BYTES_PER_FRAME: usize = CHANNELS * 4 + JUSTFLOAT_TAIL.len(); // 36 bytes
    const EXPECTED_BYTES: u64 = (TOTAL_FRAMES * BYTES_PER_FRAME) as u64;
    const MAX_IN_FLIGHT_FRAMES: usize = 1_024;

    let (parts, harness) = MockTransport::new_pair();
    let session = SessionEngine::spawn_default(parts);
    session
        .set_codec(
            ProtocolKind::JustFloat,
            create_codec(ProtocolKind::JustFloat),
        )
        .expect("switch SessionEngine to JustFloat codec");

    let ui_wake = Arc::new(WakeSignal::new());
    let ui_wake_hook = Arc::clone(&ui_wake);
    session.set_repaint_hook(Some(Arc::new(move || {
        ui_wake_hook.notify();
    })));

    // Build full 360 KB wire stream upfront so we can verify every decoded point against ground truth
    // and inject non-frame-aligned chunk sizes to exercise cross-chunk JustFloat reassembly.
    let mut wire_stream = Vec::with_capacity(TOTAL_FRAMES * BYTES_PER_FRAME);
    for frame_idx in 0..TOTAL_FRAMES {
        let values = generate_8ch_sample(frame_idx);
        encode_justfloat_frame(&values, &mut wire_stream);
    }
    assert_eq!(wire_stream.len() as u64, EXPECTED_BYTES);

    let consumed_frames = Arc::new(AtomicUsize::new(0));
    let producer_done = Arc::new(AtomicBool::new(false));
    let credit_wake = Arc::new(WakeSignal::new());

    let consumed_for_producer = Arc::clone(&consumed_frames);
    let done_for_producer = Arc::clone(&producer_done);
    let credit_for_producer = Arc::clone(&credit_wake);
    let ui_wake_for_producer = Arc::clone(&ui_wake);

    let producer = std::thread::spawn(move || {
        // Varying chunk sizes (not multiples of 36 bytes) split frames and 4-byte tails across reads.
        const CHUNK_SIZES: [usize; 4] = [512, 377, 719, 640];
        let mut offset = 0usize;
        let mut step = 0usize;
        let deadline = Instant::now() + STRESS_TIMEOUT;

        while offset < wire_stream.len() {
            let sent_frames_upper = offset.div_ceil(BYTES_PER_FRAME);
            while sent_frames_upper.saturating_sub(consumed_for_producer.load(Ordering::Acquire))
                >= MAX_IN_FLIGHT_FRAMES
            {
                assert!(
                    Instant::now() < deadline,
                    "producer timed out waiting for UI waveform consumer credit"
                );
                credit_for_producer.wait_bounded(Duration::from_millis(5));
            }

            let chunk_len = CHUNK_SIZES[step % CHUNK_SIZES.len()].min(wire_stream.len() - offset);
            harness.inject_rx(&wire_stream[offset..offset + chunk_len]);
            offset += chunk_len;
            step += 1;
        }

        done_for_producer.store(true, Ordering::Release);
        ui_wake_for_producer.notify();
    });

    let mut store = WaveformStore::new(DEFAULT_MAX_WAVEFORM_POINTS);
    let mut topology_events = Vec::new();
    let mut raw_bytes_drained = 0u64;
    let deadline = Instant::now() + STRESS_TIMEOUT;

    while !producer_done.load(Ordering::Acquire)
        || store.len() < TOTAL_FRAMES
        || session.stats().rx_bytes < EXPECTED_BYTES
        || session.has_pending_waveform()
        || session.has_pending_rx()
    {
        assert!(
            Instant::now() < deadline,
            "M2 8ch 1kHz stress loop exceeded {STRESS_TIMEOUT:?} timeout (store_len={}, rx_bytes={}/{EXPECTED_BYTES}, stats={:?})",
            store.len(),
            session.stats().rx_bytes,
            session.stats()
        );

        let wf_drained = session.drain_waveform_with_budget(UI_DRAIN_BUDGET, |event| match event {
            DecodedEvent::WaveformBatch {
                timestamp_ns,
                channels,
            }
            | DecodedEvent::WaveformBatchWithNames {
                timestamp_ns,
                channels,
                ..
            } => {
                store.push_sample(timestamp_ns, &channels);
            }
            DecodedEvent::ChannelTopologyChanged { channel_count } => {
                topology_events.push(channel_count);
            }
            DecodedEvent::CodecWarning(msg) => {
                panic!("unexpected CodecWarning during clean 8ch JustFloat stream: {msg}");
            }
            DecodedEvent::StructuredFrame(frame) => {
                panic!(
                    "unexpected StructuredFrame during clean 8ch JustFloat stream: {}",
                    frame.summary()
                );
            }
        });

        let rx_drained = session.drain_rx_with_budget(UI_DRAIN_BUDGET, |chunk| {
            raw_bytes_drained += chunk.data.len() as u64;
        });

        if wf_drained > 0 {
            consumed_frames.store(store.len(), Ordering::Release);
            credit_wake.notify();
        }

        if wf_drained == 0 && rx_drained == 0 {
            ui_wake.wait_bounded(Duration::from_millis(2));
        }
    }

    producer.join().expect("producer thread must not panic");
    session.shutdown_and_flush();

    let stats = session.stats();
    assert_eq!(stats.rx_bytes, EXPECTED_BYTES);
    assert_eq!(raw_bytes_drained, EXPECTED_BYTES);
    assert_eq!(stats.decode_errors, 0, "expected zero decode errors");
    assert_eq!(
        stats.waveform_dropped, 0,
        "expected zero dropped waveform events"
    );
    assert_eq!(stats.rx_dropped, 0, "expected zero dropped raw RX chunks");
    assert_eq!(topology_events, vec![CHANNELS]);
    assert_eq!(store.len(), TOTAL_FRAMES);
    assert_eq!(store.channel_count(), CHANNELS);

    // Extract all 10,000 raw samples per channel directly from WaveformStore and verify
    // point-by-point fidelity across all 80,000 values (< 1e-5 tolerance).
    let (t_min, t_max) = store
        .time_bounds()
        .expect("WaveformStore must have time bounds after 10,000 frames");
    let mut raw_points = Vec::with_capacity(TOTAL_FRAMES);
    let mut max_abs_err = 0.0f64;

    for ch in 0..CHANNELS {
        store.downsample_minmax(ch, t_min - 1.0, t_max + 1.0, usize::MAX, &mut raw_points);
        assert_eq!(
            raw_points.len(),
            TOTAL_FRAMES,
            "channel {ch} must retain all {TOTAL_FRAMES} finite samples without gaps"
        );
        for (frame_idx, point) in raw_points.iter().enumerate() {
            let expected = f64::from(generate_8ch_sample(frame_idx)[ch]);
            let err = (point[1] - expected).abs();
            if err > max_abs_err {
                max_abs_err = err;
            }
            assert!(
                err < 1e-5,
                "sample mismatch at frame={frame_idx}, ch={ch}: got={}, expected={expected}, err={err}",
                point[1]
            );
        }
    }

    println!(
        "[M2 Stress 1] 8ch x {TOTAL_FRAMES} frames ({EXPECTED_BYTES} B): decode_errors={}, waveform_dropped={}, rx_dropped={}, max_abs_err={max_abs_err:.3e}",
        stats.decode_errors, stats.waveform_dropped, stats.rx_dropped
    );
}

#[test]
fn test_m2_mock_100k_samples_per_sec_bounded_memory_and_fast_minmax() {
    const CAPACITY: usize = DEFAULT_MAX_WAVEFORM_POINTS; // 100_000
    const PUSH_TOTAL: usize = 110_000; // Exceed capacity by 10,000 to verify ring eviction
    const CHANNELS: usize = 8;
    const PIXEL_WIDTH: usize = 1_200;
    const BUF_CAP: usize = PIXEL_WIDTH * 2 + 2;
    const FRAMES_TO_BENCH: usize = 120;

    let mut store = WaveformStore::new(CAPACITY);
    let mut values = [0.0f64; CHANNELS];

    // Push 110,000 frames at 100 kHz (10 us spacing) with deterministic spikes inside the retained tail.
    for i in 0..PUSH_TOTAL {
        let ts_ns = (i as u64) * 10_000;
        let t = i as f64 * 1e-5;
        for (ch, slot) in values.iter_mut().enumerate() {
            let freq = 50.0 + (ch as f64) * 37.0;
            *slot = if i == 60_000 + ch * 100 {
                500.0 + ch as f64
            } else if i == 60_050 + ch * 100 {
                -500.0 - ch as f64
            } else {
                (2.0 * PI * freq * t + ch as f64 * 0.5).sin() * (10.0 + ch as f64)
            };
        }
        store.push_sample(ts_ns, &values);
    }

    assert_eq!(
        store.len(),
        CAPACITY,
        "ring buffer must cap exactly at 100,000 points"
    );
    assert_eq!(store.channel_count(), CHANNELS);

    let (t_min, t_max) = store
        .time_bounds()
        .expect("100k store must have valid time bounds");
    let full_span = t_max - t_min;
    assert!(
        full_span > 0.99 && full_span < 1.01,
        "retained span should be ~1.0s, got {full_span}"
    );

    let mut out_bufs: Vec<Vec<[f64; 2]>> =
        (0..CHANNELS).map(|_| Vec::with_capacity(BUF_CAP)).collect();
    let initial_ptrs: Vec<*const [f64; 2]> = out_bufs.iter().map(Vec::as_ptr).collect();
    let initial_caps: Vec<usize> = out_bufs.iter().map(Vec::capacity).collect();

    // Warmup 2 full-range passes before recording 120 benchmark frames.
    for _ in 0..2 {
        for (ch, buf) in out_bufs.iter_mut().enumerate() {
            store.downsample_minmax(ch, t_min, t_max, PIXEL_WIDTH, buf);
        }
    }

    let mut frame_durations = Vec::with_capacity(FRAMES_TO_BENCH);
    for frame in 0..FRAMES_TO_BENCH {
        // Alternate full 100k panorama (60 frames, worst-case scan) and local panning viewports (60 frames).
        let (view_min, view_max) = if frame % 2 == 0 {
            (t_min, t_max)
        } else {
            let pan_frac = ((frame / 2) as f64) / ((FRAMES_TO_BENCH / 2) as f64);
            let window = full_span * 0.4;
            let start = t_min + pan_frac * (full_span - window);
            (start, start + window)
        };

        let start = Instant::now();
        for (ch, buf) in out_bufs.iter_mut().enumerate() {
            store.downsample_minmax(ch, view_min, view_max, PIXEL_WIDTH, buf);
            black_box(buf.as_slice());
        }
        frame_durations.push(start.elapsed());

        // Verify zero heap reallocation, strict output cap, and monotonic timestamps every frame.
        for ch in 0..CHANNELS {
            let buf = &out_bufs[ch];
            assert_eq!(
                buf.as_ptr(),
                initial_ptrs[ch],
                "channel {ch} buffer reallocated on frame {frame}"
            );
            assert_eq!(
                buf.capacity(),
                initial_caps[ch],
                "channel {ch} buffer capacity changed on frame {frame}"
            );
            assert!(
                !buf.is_empty(),
                "channel {ch} produced empty output on frame {frame}"
            );
            assert!(
                buf.len() <= BUF_CAP,
                "channel {ch} exceeded 2*width+2 cap: {} > {BUF_CAP}",
                buf.len()
            );
            assert!(
                buf.windows(2).all(|w| w[0][0] <= w[1][0]),
                "channel {ch} output timestamps must be chronologically non-decreasing"
            );
        }

        // On full panorama frames, verify deterministic positive & negative spikes are preserved.
        if frame == 0 {
            for (ch, buf) in out_bufs.iter().enumerate() {
                let pos_spike = 500.0 + ch as f64;
                let neg_spike = -500.0 - ch as f64;
                assert!(
                    buf.iter().any(|p| (p[1] - pos_spike).abs() < 1e-9),
                    "channel {ch} lost positive spike {pos_spike}"
                );
                assert!(
                    buf.iter().any(|p| (p[1] - neg_spike).abs() < 1e-9),
                    "channel {ch} lost negative spike {neg_spike}"
                );
            }
        }
    }

    frame_durations.sort_unstable();
    let p50 = percentile_duration(&frame_durations, 50);
    let p95 = percentile_duration(&frame_durations, 95);
    let p99 = percentile_duration(&frame_durations, 99);
    let max_dur = *frame_durations.last().expect("non-empty frame_durations");

    #[cfg(not(debug_assertions))]
    let (profile, p99_budget) = ("release", Duration::from_millis(8));
    #[cfg(debug_assertions)]
    let (profile, p99_budget) = ("debug", Duration::from_millis(25));

    println!(
        "[M2 Stress 2 ({profile})] 100k pts x 8ch @ 1200px ({FRAMES_TO_BENCH} frames, 0 reallocs): P50={:.3} ms, P95={:.3} ms, P99={:.3} ms, Max={:.3} ms (budget < {} ms)",
        p50.as_secs_f64() * 1_000.0,
        p95.as_secs_f64() * 1_000.0,
        p99.as_secs_f64() * 1_000.0,
        max_dur.as_secs_f64() * 1_000.0,
        p99_budget.as_millis()
    );

    assert!(
        p99 < p99_budget,
        "8ch x 100k Min-Max downsampling P99 ({p99:?}) exceeded {p99_budget:?} {profile} budget"
    );
}

#[test]
fn test_m2_baud_garble_recovers_within_two_frames_without_y_pollution() {
    const NORMAL_FRAME: [f32; 4] = [1.0, 2.0, 3.0, 4.0];
    const NORMAL_FRAME_COUNT: usize = 5;

    let (parts, harness) = MockTransport::new_pair();
    let session = SessionEngine::spawn_default(parts);
    session
        .set_codec(
            ProtocolKind::JustFloat,
            create_codec(ProtocolKind::JustFloat),
        )
        .expect("switch SessionEngine to JustFloat codec");

    let ui_wake = Arc::new(WakeSignal::new());
    let ui_wake_hook = Arc::clone(&ui_wake);
    session.set_repaint_hook(Some(Arc::new(move || {
        ui_wake_hook.notify();
    })));

    let mut total_expected_bytes = 0u64;

    // Phase 1: 72 KiB of continuous non-tail garble (exceeds 64 KiB MAX_REMAINDER_BYTES cap).
    let garble_pattern = [0xAAu8, 0x55, 0xCC, 0x33, 0xF0, 0x0F, 0xDE, 0xAD];
    let continuous_garble: Vec<u8> = garble_pattern
        .iter()
        .copied()
        .cycle()
        .take(72 * 1024)
        .collect();
    for chunk in continuous_garble.chunks(4096) {
        harness.inject_rx(chunk);
        total_expected_bytes += chunk.len() as u64;
    }

    // Phase 2: 8 KiB+ of misaligned garble fragments terminated by JUSTFLOAT_TAIL
    // (1/2/3/5/7-byte non-4-byte-aligned payloads + empty tail + 65-channel oversized payload).
    let mut misaligned_garble = Vec::with_capacity(9 * 1024);
    let fragment_lens = [1usize, 2, 3, 5, 7, 11, 13];
    let mut frag_idx = 0usize;
    while misaligned_garble.len() < 8 * 1024 {
        let len = fragment_lens[frag_idx % fragment_lens.len()];
        misaligned_garble.resize(misaligned_garble.len() + len, 0xBB);
        misaligned_garble.extend_from_slice(&JUSTFLOAT_TAIL);
        frag_idx += 1;
    }
    // Empty frame + oversized 65-channel frame (> MAX_WAVEFORM_CHANNELS).
    misaligned_garble.extend_from_slice(&JUSTFLOAT_TAIL);
    let oversized_65ch = vec![1.25f32; 65];
    encode_justfloat_frame(&oversized_65ch, &mut misaligned_garble);
    for chunk in misaligned_garble.chunks(4096) {
        harness.inject_rx(chunk);
        total_expected_bytes += chunk.len() as u64;
    }

    // Phase 3: Explicitly crafted malicious frames with valid JUSTFLOAT_TAIL:
    // NaN, +Inf (note: +Inf LE bytes == JUSTFLOAT_TAIL, placed first so empty-frame guard rejects it),
    // -Inf, and 1e38 outlier (> DEFAULT_MAX_ABS_VALUE = 1e12).
    let mut malicious = Vec::new();
    encode_justfloat_frame(&[f32::NAN, 1.0, 2.0, 3.0], &mut malicious);
    encode_justfloat_frame(
        &[f32::INFINITY, f32::NAN, f32::NEG_INFINITY, 1e38f32],
        &mut malicious,
    );
    encode_justfloat_frame(&[f32::NEG_INFINITY, 1.0, 2.0, 3.0], &mut malicious);
    encode_justfloat_frame(&[1e38f32, -1e38f32, 1e20f32, 1.0], &mut malicious);
    // Leave 3 misaligned garble bytes trailing right before switching back to valid baud rate,
    // forcing frame #1 of the valid stream to fail alignment and proving recovery by frame #2.
    malicious.extend_from_slice(&[0xDE, 0xAD, 0xBE]);
    harness.inject_rx(&malicious);
    total_expected_bytes += malicious.len() as u64;

    // Phase 4: Switch back to valid baud rate and inject 5 normal 4-channel frames [1, 2, 3, 4].
    let mut valid_frames = Vec::with_capacity(NORMAL_FRAME_COUNT * (4 * 4 + JUSTFLOAT_TAIL.len()));
    for _ in 0..NORMAL_FRAME_COUNT {
        encode_justfloat_frame(&NORMAL_FRAME, &mut valid_frames);
    }
    harness.inject_rx(&valid_frames);
    total_expected_bytes += valid_frames.len() as u64;

    let mut store = WaveformStore::new(DEFAULT_MAX_WAVEFORM_POINTS);
    let mut raw_bytes_drained = 0u64;
    let deadline = Instant::now() + STRESS_TIMEOUT;

    // Expected recovered frames: frame #1 merges with the 3-byte misaligned residue and is dropped;
    // frames #2..=#5 (4 frames) must all decode cleanly.
    while store.len() < NORMAL_FRAME_COUNT - 1
        || session.stats().rx_bytes < total_expected_bytes
        || session.has_pending_waveform()
        || session.has_pending_rx()
    {
        assert!(
            Instant::now() < deadline,
            "garble resync test timed out (store_len={}, rx_bytes={}/{total_expected_bytes}, stats={:?})",
            store.len(),
            session.stats().rx_bytes,
            session.stats()
        );

        let wf_drained = session.drain_waveform_with_budget(UI_DRAIN_BUDGET, |event| {
            if let DecodedEvent::WaveformBatch {
                timestamp_ns,
                channels,
            } = event
            {
                store.push_sample(timestamp_ns, &channels);
            }
        });
        let rx_drained = session.drain_rx_with_budget(UI_DRAIN_BUDGET, |chunk| {
            raw_bytes_drained += chunk.data.len() as u64;
        });

        if wf_drained == 0 && rx_drained == 0 {
            ui_wake.wait_bounded(Duration::from_millis(2));
        }
    }

    session.shutdown_and_flush();

    // Drain any final events that might have raced with shutdown.
    session.drain_waveform_with_budget(UI_DRAIN_BUDGET, |event| {
        if let DecodedEvent::WaveformBatch {
            timestamp_ns,
            channels,
        } = event
        {
            store.push_sample(timestamp_ns, &channels);
        }
    });
    session.drain_rx_with_budget(UI_DRAIN_BUDGET, |chunk| {
        raw_bytes_drained += chunk.data.len() as u64;
    });

    let stats = session.stats();
    assert_eq!(stats.rx_bytes, total_expected_bytes);
    assert_eq!(raw_bytes_drained, total_expected_bytes);
    assert!(
        stats.decode_errors > 0,
        "garble + malicious frames must increment decode_errors"
    );
    assert_eq!(stats.waveform_dropped, 0);
    assert_eq!(stats.rx_dropped, 0);
    assert!(
        store.len() >= 4,
        "must recover by frame #2 (>= 4 of 5 normal frames), got {}",
        store.len()
    );
    assert!(
        store.len() <= NORMAL_FRAME_COUNT,
        "garble must never produce extra spurious frames, got {}",
        store.len()
    );
    assert_eq!(store.channel_count(), 4);

    let (t_min, t_max) = store
        .time_bounds()
        .expect("recovered WaveformStore must have time bounds");

    // Verify zero Y-axis pollution via y_bounds and per-channel min/max.
    let (y_min, y_max) = store
        .y_bounds(&[true; 4], t_min, t_max)
        .expect("recovered WaveformStore must have finite y_bounds");
    assert!(y_min.is_finite() && y_max.is_finite());
    assert!(
        y_min.abs().max(y_max.abs()) <= 10.0,
        "Y bounds polluted by garble/malicious frames: [{y_min}, {y_max}]"
    );

    let mut raw_points = Vec::with_capacity(store.len());
    for (ch, &expected_f32) in NORMAL_FRAME.iter().enumerate() {
        let (c_min, c_max) = store
            .channel_min_max(ch, t_min, t_max)
            .expect("each recovered channel must have finite min/max");
        assert!(c_min.is_finite() && c_max.is_finite());
        assert!(c_min.abs().max(c_max.abs()) <= 10.0);

        store.downsample_minmax(ch, t_min - 1.0, t_max + 1.0, usize::MAX, &mut raw_points);
        assert_eq!(
            raw_points.len(),
            store.len(),
            "channel {ch} must have no NaN holes after recovery"
        );
        let expected = f64::from(expected_f32);
        for (idx, pt) in raw_points.iter().enumerate() {
            assert!(
                (pt[1] - expected).abs() < 1e-5,
                "recovered sample mismatch at row={idx}, ch={ch}: got={}, expected={expected}",
                pt[1]
            );
        }
    }

    println!(
        "[M2 Stress 3] Garble ({total_expected_bytes} B total) resync: decode_errors={}, recovered_frames={}/{NORMAL_FRAME_COUNT}, y_bounds=[{y_min:.3}, {y_max:.3}]",
        stats.decode_errors,
        store.len()
    );
}
