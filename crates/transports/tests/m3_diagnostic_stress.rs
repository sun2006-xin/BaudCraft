use std::f64::consts::PI;
use std::fs::File;
use std::hint::black_box;
use std::io::{BufWriter, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use baudcraft_core::{
    DEFAULT_MAX_FRAME_HISTORY, DEFAULT_MAX_WAVEFORM_POINTS, DecodedEvent, DecodedFrameRecord,
    FrameHistoryStore, ProtocolCodec, ProtocolKind, ProtocolTemplate, ReplayConfig, ReplayRecord,
    TimeSource, TransportState, WaveformStore,
};
use baudcraft_protocols::{
    FaultInjection, TemplateCodec, TemplateEncodeInput, encode_template_frame,
};
use baudcraft_transports::{
    LogSinkConfig, MockTransport, SessionCapacities, SessionEngine, open_replay_from_records,
    open_replay_transport,
};

const STRESS_TIMEOUT: Duration = Duration::from_secs(30);
const UI_DRAIN_BUDGET: Duration = Duration::from_millis(4);
const GENERIC_FRAME_BYTES: usize = 15;

static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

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

struct TempFileGuard {
    path: PathBuf,
    cleaned: bool,
}

impl TempFileGuard {
    fn new(label: &str, ext: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "baudcraft_m3_{label}_{}_{nanos}_{seq}.{ext}",
            std::process::id()
        ));
        remove_temp_file(&path);
        Self {
            path,
            cleaned: false,
        }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn cleanup(mut self) {
        remove_temp_file(&self.path);
        self.cleaned = true;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if !self.cleaned {
            match std::fs::remove_file(&self.path) {
                Ok(()) => {}
                Err(err) if err.kind() == ErrorKind::NotFound => {}
                Err(err) => {
                    if !std::thread::panicking() {
                        panic!(
                            "failed to remove temporary file '{}' on drop: {err}",
                            self.path.display()
                        );
                    }
                }
            }
            self.cleaned = true;
        }
    }
}

fn remove_temp_file(path: &Path) {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => panic!(
            "failed to remove temporary file '{}': {err}",
            path.display()
        ),
    }
}

fn percentile_duration(sorted: &[Duration], percentile: usize) -> Duration {
    assert!(!sorted.is_empty(), "percentile requires non-empty slice");
    let rank = (sorted.len() * percentile).div_ceil(100);
    let idx = rank.saturating_sub(1).min(sorted.len() - 1);
    sorted[idx]
}

fn build_generic_sample_frame(
    tpl: &ProtocolTemplate,
    addr: u8,
    seq: u64,
    device_ts_ms: u64,
    ch1: f64,
    ch2: f64,
    fault: FaultInjection,
) -> Vec<u8> {
    encode_template_frame(
        tpl,
        &TemplateEncodeInput {
            field_values: vec![
                ("节点地址".to_string(), f64::from(addr)),
                ("通道 1".to_string(), ch1),
                ("通道 2".to_string(), ch2),
            ],
            seq: Some(seq),
            device_ts_ms: Some(device_ts_ms),
            fault,
            ..TemplateEncodeInput::default()
        },
    )
    .expect("encode generic binary example frame")
    .wire_bytes
}

fn build_generic_diagnostic_records() -> Vec<ReplayRecord> {
    const INTERVAL_MS: u64 = 150;
    const INTERVAL_NS: u64 = INTERVAL_MS * 1_000_000;
    let tpl = ProtocolTemplate::generic_binary_example();
    let ch1_offsets: [f64; 12] = [
        0.00, 0.03, 0.06, 0.08, 0.09, 0.07, 0.04, 0.00, -0.04, -0.07, -0.06, -0.03,
    ];
    let ch2_offsets: [f64; 12] = [
        0.00, 0.18, 0.35, 0.52, 0.70, 0.88, 0.95, 0.82, 0.64, 0.45, 0.28, 0.12,
    ];

    let mut records = Vec::with_capacity(37);
    for seq in 1u64..=38 {
        if seq == 13 {
            continue;
        }
        let offset_ns = (seq - 1) * INTERVAL_NS;
        let device_ts_ms = (seq - 1) * INTERVAL_MS;
        let idx = ((seq - 1) as usize) % ch1_offsets.len();
        let ch1 = if seq == 23 {
            24.60
        } else {
            24.50 + ch1_offsets[idx]
        };
        let ch2 = if seq == 23 {
            99.00
        } else {
            58.40 + ch2_offsets[idx]
        };
        let fault = if seq == 24 {
            FaultInjection::CorruptChecksum
        } else {
            FaultInjection::None
        };
        let data = build_generic_sample_frame(&tpl, 0x01, seq, device_ts_ms, ch1, ch2, fault);
        records.push(ReplayRecord {
            offset_ns,
            data,
            source: None,
        });
    }
    records
}

fn write_compact_hex_upper(writer: &mut impl Write, data: &[u8]) -> std::io::Result<()> {
    const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";
    let mut hex_buf = [0u8; 256];
    for slice in data.chunks(hex_buf.len() / 2) {
        for (i, &byte) in slice.iter().enumerate() {
            hex_buf[i * 2] = HEX_UPPER[(byte >> 4) as usize];
            hex_buf[i * 2 + 1] = HEX_UPPER[(byte & 0x0F) as usize];
        }
        writer.write_all(&hex_buf[..slice.len() * 2])?;
    }
    Ok(())
}

fn write_bcrec_rx_frames(path: &Path, base_ts_ns: u64, records: &[(u64, &[u8])]) {
    let file = File::create(path).expect("create temporary .bcrec recording");
    let mut writer = BufWriter::new(file);
    for &(offset_ns, data) in records {
        let ts_ns = base_ts_ns.saturating_add(offset_ns);
        write!(writer, "{{\"ts_ns\":{ts_ns},\"dir\":\"Rx\",\"hex\":\"").expect("write .bcrec head");
        write_compact_hex_upper(&mut writer, data).expect("write .bcrec hex");
        writer.write_all(b"\"}\n").expect("write .bcrec tail");
    }
    writer.flush().expect("flush temporary .bcrec recording");
}

fn push_structured_frame(
    frame: DecodedFrameRecord,
    history: &mut FrameHistoryStore,
    waveform: &mut WaveformStore,
) {
    if !frame.plot_values.is_empty() {
        waveform.push_sample_with_meta(
            frame.effective_timestamp_ns(),
            &frame.plot_values,
            frame.time_source,
            frame.seq,
            frame.seq_modulus,
            Some(frame.frame_id),
        );
    }
    history.push(frame);
}

fn assert_no_transport_errors(session: &SessionEngine, context: &str) {
    let mut states = Vec::new();
    while let Some(state) = session.try_recv_state() {
        if let TransportState::Error(err) = state {
            panic!("{context}: unexpected TransportState::Error({err})");
        }
        states.push(state);
    }
    assert!(
        states.contains(&TransportState::Connected),
        "{context}: expected Connected state in state_rx, observed {states:?}"
    );
}

struct DiagnosticPassOutput {
    history: FrameHistoryStore,
    waveform: WaveformStore,
    topology_events: Vec<usize>,
    raw_bytes_drained: u64,
}

fn run_generic_replay_pass(
    session: &SessionEngine,
    expected_frames: usize,
    expected_bytes: u64,
    label: &str,
) -> DiagnosticPassOutput {
    session
        .set_codec(
            ProtocolKind::CustomTemplate,
            Some(Box::new(TemplateCodec::generic_binary_example())),
        )
        .expect("switch SessionEngine to generic binary TemplateCodec");

    let ui_wake = Arc::new(WakeSignal::new());
    let ui_wake_hook = Arc::clone(&ui_wake);
    session.set_repaint_hook(Some(Arc::new(move || {
        ui_wake_hook.notify();
    })));

    let replay_ctrl = session
        .replay_control()
        .expect("replay session must expose ReplayControl");
    assert!(
        !replay_ctrl.is_playing(),
        "{label}: replay transport must start paused before play()"
    );
    replay_ctrl.play();

    let mut history = FrameHistoryStore::new(DEFAULT_MAX_FRAME_HISTORY);
    let mut waveform = WaveformStore::new(DEFAULT_MAX_WAVEFORM_POINTS);
    let mut topology_events = Vec::new();
    let mut raw_bytes_drained = 0u64;
    let deadline = Instant::now() + STRESS_TIMEOUT;

    while history.len() < expected_frames
        || session.stats().rx_bytes < expected_bytes
        || session.has_pending_waveform()
        || session.has_pending_rx()
    {
        assert!(
            Instant::now() < deadline,
            "{label}: timed out waiting for replay completion (frames={}/{expected_frames}, rx_bytes={}/{expected_bytes}, stats={:?})",
            history.len(),
            session.stats().rx_bytes,
            session.stats()
        );

        let wf_drained = session.drain_waveform_with_budget(UI_DRAIN_BUDGET, |event| match event {
            DecodedEvent::StructuredFrame(frame) => {
                push_structured_frame(*frame, &mut history, &mut waveform);
            }
            DecodedEvent::ChannelTopologyChanged { channel_count } => {
                topology_events.push(channel_count);
            }
            DecodedEvent::WaveformBatch { .. } | DecodedEvent::WaveformBatchWithNames { .. } => {
                panic!("{label}: unexpected WaveformBatch while running TemplateCodec");
            }
            DecodedEvent::CodecWarning(msg) => {
                panic!("{label}: CodecWarning should be counted in decode_errors, got {msg}");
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

    // Drain any final events racing with shutdown.
    session.drain_waveform_with_budget(UI_DRAIN_BUDGET, |event| match event {
        DecodedEvent::StructuredFrame(frame) => {
            push_structured_frame(*frame, &mut history, &mut waveform);
        }
        DecodedEvent::ChannelTopologyChanged { channel_count } => {
            topology_events.push(channel_count);
        }
        DecodedEvent::WaveformBatch { .. }
        | DecodedEvent::WaveformBatchWithNames { .. }
        | DecodedEvent::CodecWarning(_) => {
            panic!("{label}: unexpected trailing decoded event");
        }
    });
    session.drain_rx_with_budget(UI_DRAIN_BUDGET, |chunk| {
        raw_bytes_drained += chunk.data.len() as u64;
    });

    let stats = session.stats();
    assert_eq!(stats.rx_bytes, expected_bytes, "{label}: rx_bytes mismatch");
    assert_eq!(
        raw_bytes_drained, expected_bytes,
        "{label}: drained raw RX bytes mismatch"
    );
    assert_eq!(
        stats.decode_errors, 1,
        "{label}: expected exactly 1 decode error (CRC mismatch on #24)"
    );
    assert_eq!(
        stats.waveform_dropped, 0,
        "{label}: expected zero dropped waveform events"
    );
    assert_eq!(
        stats.rx_dropped, 0,
        "{label}: expected zero dropped raw RX chunks"
    );
    assert_no_transport_errors(session, label);

    DiagnosticPassOutput {
        history,
        waveform,
        topology_events,
        raw_bytes_drained,
    }
}

fn verify_generic_diagnostic_stores(output: &DiagnosticPassOutput, label: &str) {
    assert_eq!(
        output.topology_events,
        vec![2],
        "{label}: expected 2ch topology"
    );
    assert_eq!(
        output.history.len(),
        37,
        "{label}: expected 37 decoded frames"
    );
    assert_eq!(
        output.history.checksum_error_count(),
        1,
        "{label}: expected exactly 1 CRC error (#24)"
    );

    let bad_frame = output
        .history
        .iter()
        .find(|rec| rec.seq == Some(24))
        .expect("frame #24 must be retained in FrameHistoryStore");
    assert_eq!(bad_frame.checksum_ok, Some(false));
    assert_eq!(bad_frame.raw_bytes.len(), GENERIC_FRAME_BYTES);
    assert!(
        bad_frame.plot_values.is_empty(),
        "{label}: bad CRC frame #24 must not carry plot values"
    );

    assert_eq!(
        output.waveform.channel_count(),
        2,
        "{label}: WaveformStore must contain 2 channels"
    );
    assert_eq!(
        output.waveform.total_missing_frames(),
        2,
        "{label}: expected 2 total missing frames (#12->#14 and #23->#25)"
    );
    assert_eq!(
        output.waveform.gaps().len(),
        2,
        "{label}: expected 2 FrameGap entries"
    );
    let gap0 = output.waveform.gaps()[0];
    let gap1 = output.waveform.gaps()[1];
    assert_eq!(
        (gap0.prev_seq, gap0.next_seq, gap0.missing_count),
        (12, 14, 1),
        "{label}: first gap must be #12->#14"
    );
    assert_eq!(
        (gap1.prev_seq, gap1.next_seq, gap1.missing_count),
        (23, 25, 1),
        "{label}: second gap must be #23->#25 (excluding corrupted #24)"
    );

    // 36 valid frames + 2 NaN gap sentinels = 38 slots (#24 excluded).
    assert_eq!(
        output.waveform.len(),
        38,
        "{label}: WaveformStore must hold 36 valid samples + 2 gap sentinels"
    );
    let (t_min, t_max) = output
        .waveform
        .time_bounds()
        .expect("WaveformStore must have time bounds");
    let mut raw_ch2 = Vec::new();
    output
        .waveform
        .downsample_minmax(1, t_min - 1.0, t_max + 1.0, usize::MAX, &mut raw_ch2);
    let finite_ch2_count = raw_ch2.iter().filter(|p| p[1].is_finite()).count();
    let nan_ch2_count = raw_ch2.iter().filter(|p| p[1].is_nan()).count();
    assert_eq!(
        finite_ch2_count, 36,
        "{label}: expected 36 finite CH2 samples (corrupted #24 excluded)"
    );
    assert_eq!(
        nan_ch2_count, 2,
        "{label}: expected 2 NaN gap break sentinels in CH2"
    );

    // Verify snapping around #24's slot (3.450 s) never returns #24.
    let near_24 = output
        .waveform
        .snap_nearest_with_meta(1, 3.450)
        .expect("snap near #24 must find a valid neighbor");
    assert_ne!(
        near_24.seq,
        Some(24),
        "{label}: corrupted frame #24 must be excluded from WaveformStore"
    );
    assert_ne!(
        near_24.frame_id,
        Some(bad_frame.frame_id),
        "{label}: corrupted frame #24 frame_id must not appear in WaveformStore"
    );

    // Snap #23 (99.00 spike at offset 22 * 150ms = 3.300s) and cross-link back to FrameHistoryStore.
    let snapped_23 = output
        .waveform
        .snap_nearest_with_meta(1, 3.305)
        .expect("snap_nearest_with_meta must hit #23 spike");
    assert!(
        (snapped_23.time_s - 3.300).abs() < 1e-6,
        "{label}: expected #23 timestamp 3.300s, got {}",
        snapped_23.time_s
    );
    assert!(
        (snapped_23.value - 99.00).abs() < 1e-9,
        "{label}: expected #23 CH2 99.00, got {}",
        snapped_23.value
    );
    assert_eq!(snapped_23.seq, Some(23));
    let frame_23_id = snapped_23
        .frame_id
        .expect("snapped #23 sample must carry frame_id");

    let rec_23 = output
        .history
        .find_by_frame_id(frame_23_id)
        .expect("FrameHistoryStore must locate #23 by frame_id");
    assert_eq!(rec_23.frame_id, frame_23_id);
    assert_eq!(rec_23.seq, Some(23));
    assert_eq!(rec_23.raw_bytes.len(), GENERIC_FRAME_BYTES);
    assert_eq!(rec_23.checksum_ok, Some(true));
    assert_eq!(
        rec_23.plot_channel_names,
        vec!["通道 1".to_string(), "通道 2".to_string()]
    );

    let ch1_field = rec_23
        .fields
        .iter()
        .find(|f| f.name == "通道 1")
        .expect("frame #23 must contain 通道 1 field");
    assert_eq!(ch1_field.value_display, "24.60");
    assert!(
        (ch1_field.numeric_value.expect("ch1 numeric") - 24.60).abs() < 1e-9,
        "{label}: frame #23 CH1 mismatch"
    );

    let ch2_field = rec_23
        .fields
        .iter()
        .find(|f| f.name == "通道 2")
        .expect("frame #23 must contain 通道 2 field");
    assert_eq!(ch2_field.value_display, "99.00");
    assert!(
        (ch2_field.numeric_value.expect("ch2 numeric") - 99.00).abs() < 1e-9,
        "{label}: frame #23 CH2 mismatch"
    );
}

#[test]
fn test_m3_generic_binary_full_diagnostic_loop() {
    let demo_records = build_generic_diagnostic_records();
    assert_eq!(demo_records.len(), 37);
    let expected_bytes: u64 = demo_records.iter().map(|r| r.data.len() as u64).sum();

    let temp_bcrec = TempFileGuard::new("generic_roundtrip", "bcrec");

    // Pass 1: Replay 37-frame generic binary recording at 50x while recording .bcrec.
    let pass1_cfg = ReplayConfig {
        speed: 50.0,
        loop_enabled: false,
        ..ReplayConfig::default()
    };
    let pass1_parts = open_replay_from_records(demo_records.clone(), &pass1_cfg)
        .expect("open in-memory generic replay transport");
    let pass1_session = SessionEngine::spawn_with_controls_and_log(
        pass1_parts,
        SessionCapacities::default(),
        Some(LogSinkConfig::StructuredRec(
            temp_bcrec.path().to_path_buf(),
        )),
    );
    let pass1 = run_generic_replay_pass(
        &pass1_session,
        demo_records.len(),
        expected_bytes,
        "M3 Pass 1 (in-memory generic -> .bcrec)",
    );
    assert_eq!(
        pass1_session.log_errors(),
        0,
        "Pass 1 must have zero log errors"
    );
    assert_eq!(
        pass1_session.log_dropped(),
        0,
        "Pass 1 must have zero dropped log chunks"
    );

    // Pass 2: Reload the freshly recorded .bcrec file via open_replay_transport at 50x and replay.
    let pass2_cfg = ReplayConfig {
        path: temp_bcrec.path().to_string_lossy().into_owned(),
        speed: 50.0,
        loop_enabled: false,
        ..ReplayConfig::default()
    };
    let pass2_parts = open_replay_transport(&pass2_cfg)
        .expect("reload recorded .bcrec via open_replay_transport");
    let pass2_session = SessionEngine::spawn_with_controls_default(pass2_parts);
    let pass2 = run_generic_replay_pass(
        &pass2_session,
        demo_records.len(),
        expected_bytes,
        "M3 Pass 2 (reloaded .bcrec)",
    );

    verify_generic_diagnostic_stores(&pass1, "M3 Pass 1");
    verify_generic_diagnostic_stores(&pass2, "M3 Pass 2");

    // Byte-for-byte and decoded-record identity between Pass 1 and Pass 2.
    assert_eq!(pass1.raw_bytes_drained, pass2.raw_bytes_drained);
    assert_eq!(pass1.waveform.time_bounds(), pass2.waveform.time_bounds());
    assert_eq!(pass1.waveform.gaps(), pass2.waveform.gaps());
    assert_eq!(pass1.history.len(), pass2.history.len());
    for (idx, (r1, r2)) in pass1.history.iter().zip(pass2.history.iter()).enumerate() {
        assert_eq!(
            r1.raw_bytes, r2.raw_bytes,
            "frame index {idx} raw bytes differed between Pass 1 and Pass 2"
        );
        assert_eq!(
            r1, r2,
            "frame index {idx} DecodedFrameRecord differed between Pass 1 and Pass 2"
        );
    }

    temp_bcrec.cleanup();

    println!(
        "[M3 Stress 1] Generic binary 2-pass .bcrec roundtrip: frames={}/37, crc_err={}, gaps={}, #23 snap=99.00, 100% byte-identical",
        pass2.history.len(),
        pass2.history.checksum_error_count(),
        pass2.waveform.total_missing_frames(),
    );
}

#[test]
fn test_m3_external_autolink_v22_template_json_encode_decode_roundtrip() {
    let example_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/autolink-v2.2-grainsilo.template.json");
    let json = std::fs::read_to_string(&example_path).unwrap_or_else(|err| {
        panic!(
            "failed to read external example template '{}': {err}",
            example_path.display()
        )
    });
    let tpl = ProtocolTemplate::from_json_str(&json)
        .expect("external AutoLink v2.2.0 template JSON must parse and validate");

    // Encode realistic AutoLink v2.2.0 frames using the generic symmetric encoder:
    // #1 nominal SHT31 READ_SAMPLE, #23 spike + SENSOR_ERR, #24 corrupted CRC, #39 0x04 READ_INFO
    let f1 = encode_template_frame(
        &tpl,
        &TemplateEncodeInput {
            field_values: vec![
                ("节点地址".to_string(), 1.0),
                ("传感器类型".to_string(), 1.0),
                ("粮温 (SHT31)".to_string(), 24.50),
                ("粮湿 (SHT31)".to_string(), 58.40),
                ("状态标志".to_string(), 0.0),
            ],
            seq: Some(1),
            ..TemplateEncodeInput::default()
        },
    )
    .expect("encode AutoLink #1");
    let f23 = encode_template_frame(
        &tpl,
        &TemplateEncodeInput {
            field_values: vec![
                ("节点地址".to_string(), 1.0),
                ("传感器类型".to_string(), 1.0),
                ("粮温 (SHT31)".to_string(), 24.60),
                ("粮湿 (SHT31)".to_string(), 99.00),
                ("状态标志".to_string(), 1.0),
            ],
            seq: Some(23),
            ..TemplateEncodeInput::default()
        },
    )
    .expect("encode AutoLink #23");
    let f24 = encode_template_frame(
        &tpl,
        &TemplateEncodeInput {
            field_values: vec![
                ("节点地址".to_string(), 1.0),
                ("传感器类型".to_string(), 1.0),
                ("粮温 (SHT31)".to_string(), 24.55),
                ("粮湿 (SHT31)".to_string(), 59.00),
                ("状态标志".to_string(), 0.0),
            ],
            seq: Some(24),
            fault: FaultInjection::CorruptChecksum,
            ..TemplateEncodeInput::default()
        },
    )
    .expect("encode AutoLink #24 bad CRC");
    let info_bytes = b"GS-SHT31-v2.2.0";
    let f39 = encode_template_frame(
        &tpl,
        &TemplateEncodeInput {
            field_values: vec![("节点地址".to_string(), 1.0), ("功能码".to_string(), 4.0)],
            raw_byte_overrides: info_bytes
                .iter()
                .enumerate()
                .map(|(i, &b)| (5 + i, b))
                .collect(),
            seq: Some(39),
            ..TemplateEncodeInput::default()
        },
    )
    .expect("encode AutoLink #39 READ_INFO");

    let mut stream = Vec::new();
    stream.extend_from_slice(&f1.wire_bytes);
    stream.extend_from_slice(&f23.wire_bytes);
    stream.extend_from_slice(&f24.wire_bytes);
    stream.extend_from_slice(&f39.wire_bytes);

    let mut codec = TemplateCodec::new(tpl).expect("build TemplateCodec from external JSON");
    let mut events = Vec::new();
    for &b in &stream {
        codec.decode(&[b], 1_000_000, &mut events);
    }
    assert_eq!(codec.remainder_len(), 0);

    let frames: Vec<&DecodedFrameRecord> = events
        .iter()
        .filter_map(|e| match e {
            DecodedEvent::StructuredFrame(rec) => Some(rec.as_ref()),
            _ => None,
        })
        .collect();
    assert_eq!(frames.len(), 4);

    assert_eq!(frames[0].checksum_ok, Some(true));
    assert_eq!(frames[0].seq, Some(1));
    assert_eq!(frames[0].plot_values, vec![24.50, 58.40]);

    assert_eq!(frames[1].checksum_ok, Some(true));
    assert_eq!(frames[1].seq, Some(23));
    assert_eq!(frames[1].plot_values, vec![24.60, 99.00]);
    assert_eq!(
        frames[1]
            .fields
            .iter()
            .find(|f| f.name == "状态标志")
            .expect("status field")
            .value_display,
        "SENSOR_ERR (1)"
    );

    assert_eq!(frames[2].checksum_ok, Some(false));
    assert_eq!(frames[2].seq, Some(24));
    assert!(frames[2].plot_values.is_empty());

    assert_eq!(frames[3].checksum_ok, Some(true));
    assert_eq!(frames[3].seq, Some(39));
    assert_eq!(frames[3].msg_type.as_deref(), Some("0x04 READ_INFO"));
    assert!(frames[3].plot_values.is_empty());
}

struct PacingPassResult {
    elapsed: Duration,
    waveform: WaveformStore,
    frame_count: usize,
}

fn run_pacing_pass(bcrec_path: &Path, speed: f64, expected_frames: usize) -> PacingPassResult {
    let cfg = ReplayConfig {
        path: bcrec_path.to_string_lossy().into_owned(),
        speed,
        loop_enabled: false,
        ..ReplayConfig::default()
    };
    let parts = open_replay_transport(&cfg).expect("open pacing .bcrec replay transport");
    let session = SessionEngine::spawn_with_controls_default(parts);
    session
        .set_codec(
            ProtocolKind::CustomTemplate,
            Some(Box::new(TemplateCodec::generic_binary_example())),
        )
        .expect("attach generic binary TemplateCodec for pacing test");

    let ui_wake = Arc::new(WakeSignal::new());
    let ui_wake_hook = Arc::clone(&ui_wake);
    session.set_repaint_hook(Some(Arc::new(move || {
        ui_wake_hook.notify();
    })));

    let ctrl = session
        .replay_control()
        .expect("pacing replay session must expose ReplayControl");
    ctrl.play();

    let mut waveform = WaveformStore::new(DEFAULT_MAX_WAVEFORM_POINTS);
    let mut frame_count = 0usize;
    let mut first_frame_at: Option<Instant> = None;
    let mut last_frame_at: Option<Instant> = None;
    let deadline = Instant::now() + STRESS_TIMEOUT;

    while frame_count < expected_frames {
        assert!(
            Instant::now() < deadline,
            "pacing pass ({speed}x) timed out at {frame_count}/{expected_frames} frames"
        );

        let wf_drained = session.drain_waveform_with_budget(UI_DRAIN_BUDGET, |event| {
            if let DecodedEvent::StructuredFrame(frame) = event {
                let now = Instant::now();
                frame_count += 1;
                if frame_count == 1 {
                    first_frame_at = Some(now);
                }
                if frame_count == expected_frames {
                    last_frame_at = Some(now);
                }
                if !frame.plot_values.is_empty() {
                    waveform.push_sample_with_meta(
                        frame.effective_timestamp_ns(),
                        &frame.plot_values,
                        frame.time_source,
                        frame.seq,
                        frame.seq_modulus,
                        Some(frame.frame_id),
                    );
                }
            }
        });
        let rx_drained = session.drain_rx_with_budget(UI_DRAIN_BUDGET, |_chunk| {});

        if wf_drained == 0 && rx_drained == 0 && frame_count < expected_frames {
            ui_wake.wait_bounded(Duration::from_millis(2));
        }
    }

    session.shutdown_and_flush();
    let stats = session.stats();
    assert_eq!(
        stats.decode_errors, 0,
        "pacing pass ({speed}x) decode_errors"
    );
    assert_eq!(
        stats.waveform_dropped, 0,
        "pacing pass ({speed}x) waveform_dropped"
    );
    assert_eq!(stats.rx_dropped, 0, "pacing pass ({speed}x) rx_dropped");
    assert_no_transport_errors(&session, &format!("M3 Pacing ({speed}x)"));

    let elapsed = last_frame_at
        .expect("last frame arrival timestamp")
        .saturating_duration_since(first_frame_at.expect("first frame arrival timestamp"));

    PacingPassResult {
        elapsed,
        waveform,
        frame_count,
    }
}

#[test]
fn test_m3_replay_transport_pacing_under_two_percent_error_and_controls() {
    const FRAME_COUNT: usize = 25;
    const INTERVAL_MS: u64 = 40;
    const INTERVAL_NS: u64 = INTERVAL_MS * 1_000_000;
    const BASE_TS_NS: u64 = 1_700_000_000_000_000_000;
    const TARGET_1X_SEC: f64 = 0.960;
    const TARGET_2X_SEC: f64 = 0.480;
    const MAX_REL_ERROR: f64 = 0.02;

    // Construct 25 generic binary example frames spaced strictly 40 ms apart (0 ms .. 960 ms).
    let tpl = ProtocolTemplate::generic_binary_example();
    let frames: Vec<Vec<u8>> = (0..FRAME_COUNT)
        .map(|i| {
            let seq = (i as u64) + 1;
            let ch1 = 24.50 + (i as f64) * 0.02;
            let ch2 = 58.00 + (i as f64) * 0.05;
            build_generic_sample_frame(
                &tpl,
                0x01,
                seq,
                (i as u64) * INTERVAL_MS,
                ch1,
                ch2,
                FaultInjection::None,
            )
        })
        .collect();
    let record_refs: Vec<(u64, &[u8])> = frames
        .iter()
        .enumerate()
        .map(|(i, f)| ((i as u64) * INTERVAL_NS, f.as_slice()))
        .collect();

    let temp_bcrec = TempFileGuard::new("pacing_25frames", "bcrec");
    write_bcrec_rx_frames(temp_bcrec.path(), BASE_TS_NS, &record_refs);

    // 1. Replay at 1.0x and verify wall-clock pacing error < 2.0% vs 960 ms.
    let pass_1x = run_pacing_pass(temp_bcrec.path(), 1.0, FRAME_COUNT);
    assert_eq!(pass_1x.frame_count, FRAME_COUNT);
    let err_1x = (pass_1x.elapsed.as_secs_f64() - TARGET_1X_SEC).abs() / TARGET_1X_SEC;
    assert!(
        err_1x < MAX_REL_ERROR,
        "1.0x replay pacing relative error {:.3}% exceeded 2.0% budget (elapsed={:.3} ms, target=960.000 ms)",
        err_1x * 100.0,
        pass_1x.elapsed.as_secs_f64() * 1_000.0
    );

    // 2. Replay at 2.0x, verify wall-clock pacing error < 2.0% vs 480 ms, AND verify WaveformStore
    // retains exact original recording timestamps (0.000s .. 0.960s, decoupled from 2.0x speed).
    let pass_2x = run_pacing_pass(temp_bcrec.path(), 2.0, FRAME_COUNT);
    assert_eq!(pass_2x.frame_count, FRAME_COUNT);
    let err_2x = (pass_2x.elapsed.as_secs_f64() - TARGET_2X_SEC).abs() / TARGET_2X_SEC;
    assert!(
        err_2x < MAX_REL_ERROR,
        "2.0x replay pacing relative error {:.3}% exceeded 2.0% budget (elapsed={:.3} ms, target=480.000 ms)",
        err_2x * 100.0,
        pass_2x.elapsed.as_secs_f64() * 1_000.0
    );

    assert_eq!(pass_2x.waveform.len(), FRAME_COUNT);
    assert_eq!(pass_2x.waveform.channel_count(), 2);
    let (t_min, t_max) = pass_2x
        .waveform
        .time_bounds()
        .expect("2.0x WaveformStore must have time bounds");
    assert!(
        (t_min - 0.0).abs() < 1e-6,
        "frame 0 timestamp must be 0.000s (decoupled from 2.0x speed), got {t_min}"
    );
    assert!(
        (t_max - TARGET_1X_SEC).abs() < 1e-6,
        "frame 24 timestamp must be 0.960s (decoupled from 2.0x speed), got {t_max}"
    );
    for idx in 0..FRAME_COUNT {
        let expected_t = (idx as f64) * 0.040;
        let snapped = pass_2x
            .waveform
            .snap_nearest_with_meta(0, expected_t)
            .expect("each frame timestamp must snap cleanly");
        assert!(
            (snapped.time_s - expected_t).abs() < 1e-6,
            "frame {idx} timestamp mismatch: got {}, expected {expected_t}",
            snapped.time_s
        );
        assert_eq!(snapped.seq, Some((idx as u64) + 1));
    }

    // 3. Verify pause(), play(), seek_ratio(0.5), and set_loop_enabled(true) without deadlock.
    let ctrl_cfg = ReplayConfig {
        path: temp_bcrec.path().to_string_lossy().into_owned(),
        speed: 2.0,
        loop_enabled: false,
        ..ReplayConfig::default()
    };
    let ctrl_parts = open_replay_transport(&ctrl_cfg).expect("open replay transport for controls");
    let ctrl_session = SessionEngine::spawn_with_controls_default(ctrl_parts);
    ctrl_session
        .set_codec(
            ProtocolKind::CustomTemplate,
            Some(Box::new(TemplateCodec::generic_binary_example())),
        )
        .expect("attach TemplateCodec for controls test");

    let ctrl_wake = Arc::new(WakeSignal::new());
    let ctrl_wake_hook = Arc::clone(&ctrl_wake);
    ctrl_session.set_repaint_hook(Some(Arc::new(move || {
        ctrl_wake_hook.notify();
    })));

    let ctrl = ctrl_session
        .replay_control()
        .expect("controls session must expose ReplayControl");
    assert!(!ctrl.is_playing(), "replay must start paused");

    // Start playing and wait deterministically for at least 3 frames.
    ctrl.play();
    assert!(ctrl.is_playing());
    let mut initial_seqs = Vec::new();
    let deadline = Instant::now() + STRESS_TIMEOUT;
    while initial_seqs.len() < 3 {
        assert!(
            Instant::now() < deadline,
            "controls test timed out waiting for initial 3 frames"
        );
        let wf_drained = ctrl_session.drain_waveform_with_budget(UI_DRAIN_BUDGET, |event| {
            if let DecodedEvent::StructuredFrame(frame) = event
                && let Some(seq) = frame.seq
            {
                initial_seqs.push(seq);
            }
        });
        let rx_drained = ctrl_session.drain_rx_with_budget(UI_DRAIN_BUDGET, |_c| {});
        if wf_drained == 0 && rx_drained == 0 {
            ctrl_wake.wait_bounded(Duration::from_millis(2));
        }
    }

    // Pause and verify delivery halts cleanly and progress stays frozen.
    ctrl.pause();
    assert!(!ctrl.is_playing());
    // Drain any single frame that was already in-flight on decoder/waveform channels at pause time.
    let settle_deadline = Instant::now() + Duration::from_secs(2);
    loop {
        assert!(
            Instant::now() < settle_deadline,
            "replay failed to settle after pause()"
        );
        let wf = ctrl_session.drain_waveform_with_budget(UI_DRAIN_BUDGET, |_e| {});
        let rx = ctrl_session.drain_rx_with_budget(UI_DRAIN_BUDGET, |_c| {});
        if wf == 0 && rx == 0 {
            ctrl_wake.wait_bounded(Duration::from_millis(15));
            let wf2 = ctrl_session.drain_waveform_with_budget(UI_DRAIN_BUDGET, |_e| {});
            let rx2 = ctrl_session.drain_rx_with_budget(UI_DRAIN_BUDGET, |_c| {});
            if wf2 == 0 && rx2 == 0 {
                break;
            }
        }
    }
    let paused_progress = ctrl.progress();
    let quiet_window = Duration::from_millis(60);
    let quiet_start = Instant::now();
    let mut leaked_while_paused = 0usize;
    while let Some(remaining) = quiet_window.checked_sub(quiet_start.elapsed()) {
        if remaining.is_zero() {
            break;
        }
        ctrl_wake.wait_bounded(remaining);
        ctrl_session.drain_waveform_with_budget(UI_DRAIN_BUDGET, |event| {
            if matches!(event, DecodedEvent::StructuredFrame(_)) {
                leaked_while_paused += 1;
            }
        });
    }
    assert_eq!(
        leaked_while_paused, 0,
        "no frames may be emitted while replay is paused"
    );
    assert_eq!(
        ctrl.progress().current_index,
        paused_progress.current_index,
        "current_index must stay frozen while paused"
    );

    // Seek to 50% (index 12 => seq #13) and enable looping at 20x speed.
    ctrl.seek_ratio(0.5).expect("seek_ratio(0.5) must succeed");
    assert_eq!(
        ctrl.progress().current_index,
        12,
        "seek_ratio(0.5) on 25-frame uniform recording must land on index 12 (seq #13)"
    );
    ctrl.set_loop_enabled(true);
    ctrl.set_speed(20.0).expect("set_speed(20.0) must succeed");
    assert!(ctrl.progress().loop_enabled);

    ctrl.play();
    assert!(ctrl.is_playing());

    // Expect seq #13..=#25 (13 frames) followed by loop wrap to seq #1..=#5 (at least 18 frames).
    let mut post_seek_frames: Vec<(u64, u64)> = Vec::new();
    let loop_deadline = Instant::now() + STRESS_TIMEOUT;
    while post_seek_frames.len() < 18 {
        assert!(
            Instant::now() < loop_deadline,
            "controls test timed out waiting for seek + loop wraparound (got {} frames: {:?})",
            post_seek_frames.len(),
            post_seek_frames
        );
        let wf_drained = ctrl_session.drain_waveform_with_budget(UI_DRAIN_BUDGET, |event| {
            if let DecodedEvent::StructuredFrame(frame) = event
                && let Some(seq) = frame.seq
            {
                post_seek_frames.push((seq, frame.host_rx_ns));
            }
        });
        let rx_drained = ctrl_session.drain_rx_with_budget(UI_DRAIN_BUDGET, |_c| {});
        if wf_drained == 0 && rx_drained == 0 {
            ctrl_wake.wait_bounded(Duration::from_millis(2));
        }
    }

    assert_eq!(
        post_seek_frames[0].0, 13,
        "first frame after seek_ratio(0.5) must be seq #13"
    );
    assert_eq!(
        post_seek_frames[12].0, 25,
        "13th frame after seek_ratio(0.5) must reach seq #25"
    );
    assert_eq!(
        post_seek_frames[13].0, 1,
        "loop_enabled=true must wrap seamlessly from seq #25 back to seq #1"
    );
    assert!(
        post_seek_frames[13].1 > post_seek_frames[12].1,
        "wrapped loop cycle timestamp ({}) must be strictly greater than prior cycle tail ({})",
        post_seek_frames[13].1,
        post_seek_frames[12].1
    );

    ctrl.pause();
    ctrl_session.shutdown_and_flush();
    assert_no_transport_errors(&ctrl_session, "M3 Replay Controls");
    temp_bcrec.cleanup();

    println!(
        "[M3 Stress 2] Replay pacing (25 frames x 40ms): 1.0x={:.3} ms (err {:.3}%), 2.0x={:.3} ms (err {:.3}%), waveform bounds=[{t_min:.3}s, {t_max:.3}s], pause/play/seek(0.5)/loop OK",
        pass_1x.elapsed.as_secs_f64() * 1_000.0,
        err_1x * 100.0,
        pass_2x.elapsed.as_secs_f64() * 1_000.0,
        err_2x * 100.0,
    );
}

#[test]
fn test_m3_10k_custom_template_frames_and_100k_gapped_minmax_performance() {
    // =========================================================================
    // Part A: 10,000 valid 15B generic binary frames (150 KB) with non-aligned
    // cross-frame chunk splits and 20 intentional sequence jumps (every 500 frames).
    // =========================================================================
    const TOTAL_FRAMES: usize = 10_000;
    const EXPECTED_BYTES: u64 = (TOTAL_FRAMES * GENERIC_FRAME_BYTES) as u64;
    const EXPECTED_GAPS: u64 = 20;
    const MAX_IN_FLIGHT_FRAMES: usize = 1_024;

    let (parts, harness) = MockTransport::new_pair();
    let session = SessionEngine::spawn_default(parts);
    session
        .set_codec(
            ProtocolKind::CustomTemplate,
            Some(Box::new(TemplateCodec::generic_binary_example())),
        )
        .expect("switch SessionEngine to generic binary TemplateCodec");

    let ui_wake = Arc::new(WakeSignal::new());
    let ui_wake_hook = Arc::clone(&ui_wake);
    session.set_repaint_hook(Some(Arc::new(move || {
        ui_wake_hook.notify();
    })));

    // Build 150 KB wire stream upfront; skip 1 sequence number at i = 250, 750, ..., 9750
    // (exactly 20 gaps spaced 500 frames apart, exercising u8 mod-256 wraparound).
    let tpl = ProtocolTemplate::generic_binary_example();
    let mut wire_stream = Vec::with_capacity(TOTAL_FRAMES * GENERIC_FRAME_BYTES);
    let mut seq: u64 = 0;
    for i in 0..TOTAL_FRAMES {
        if i % 500 == 250 {
            seq = (seq + 1) % 256;
        }
        let ch1 = 24.00 + ((i % 200) as f64 - 100.0) * 0.01;
        let ch2 = 55.00 + ((i % 300) as f64) * 0.01;
        let frame = build_generic_sample_frame(
            &tpl,
            0x01,
            seq,
            (i as u64) * 10,
            ch1,
            ch2,
            FaultInjection::None,
        );
        wire_stream.extend_from_slice(&frame);
        seq = (seq + 1) % 256;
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
        // Non-15B-aligned chunk sizes split headers, length fields, payloads, and CRCs across chunks.
        const CHUNK_SIZES: [usize; 4] = [317, 523, 731, 419];
        let mut offset = 0usize;
        let mut step = 0usize;
        let deadline = Instant::now() + STRESS_TIMEOUT;

        while offset < wire_stream.len() {
            let sent_frames_upper = offset.div_ceil(GENERIC_FRAME_BYTES);
            while sent_frames_upper.saturating_sub(consumed_for_producer.load(Ordering::Acquire))
                >= MAX_IN_FLIGHT_FRAMES
            {
                assert!(
                    Instant::now() < deadline,
                    "Part A producer timed out waiting for consumer flow-control credit"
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

    let mut frame_history = FrameHistoryStore::new(TOTAL_FRAMES);
    let mut waveform_store = WaveformStore::new(DEFAULT_MAX_WAVEFORM_POINTS);
    let mut topology_events = Vec::new();
    let mut raw_bytes_drained = 0u64;
    let deadline = Instant::now() + STRESS_TIMEOUT;

    while !producer_done.load(Ordering::Acquire)
        || frame_history.len() < TOTAL_FRAMES
        || session.stats().rx_bytes < EXPECTED_BYTES
        || session.has_pending_waveform()
        || session.has_pending_rx()
    {
        assert!(
            Instant::now() < deadline,
            "Part A 10k generic binary stress timed out (frames={}/{TOTAL_FRAMES}, rx_bytes={}/{EXPECTED_BYTES}, stats={:?})",
            frame_history.len(),
            session.stats().rx_bytes,
            session.stats()
        );

        let wf_drained = session.drain_waveform_with_budget(UI_DRAIN_BUDGET, |event| match event {
            DecodedEvent::StructuredFrame(frame) => {
                push_structured_frame(*frame, &mut frame_history, &mut waveform_store);
            }
            DecodedEvent::ChannelTopologyChanged { channel_count } => {
                topology_events.push(channel_count);
            }
            DecodedEvent::WaveformBatch { .. } | DecodedEvent::WaveformBatchWithNames { .. } => {
                panic!("Part A: unexpected WaveformBatch during CustomTemplate stream");
            }
            DecodedEvent::CodecWarning(msg) => {
                panic!("Part A: unexpected CodecWarning during clean generic binary stream: {msg}");
            }
        });

        let rx_drained = session.drain_rx_with_budget(UI_DRAIN_BUDGET, |chunk| {
            raw_bytes_drained += chunk.data.len() as u64;
        });

        if wf_drained > 0 {
            consumed_frames.store(frame_history.len(), Ordering::Release);
            credit_wake.notify();
        }

        if wf_drained == 0 && rx_drained == 0 {
            ui_wake.wait_bounded(Duration::from_millis(2));
        }
    }

    producer
        .join()
        .expect("Part A producer thread must not panic");
    session.shutdown_and_flush();

    let stats = session.stats();
    assert_eq!(stats.rx_bytes, EXPECTED_BYTES);
    assert_eq!(raw_bytes_drained, EXPECTED_BYTES);
    assert_eq!(
        stats.decode_errors, 0,
        "Part A: expected zero decode_errors"
    );
    assert_eq!(
        stats.waveform_dropped, 0,
        "Part A: expected zero waveform_dropped"
    );
    assert_eq!(stats.rx_dropped, 0, "Part A: expected zero rx_dropped");
    assert_eq!(topology_events, vec![2]);
    assert_eq!(frame_history.len(), TOTAL_FRAMES);
    assert_eq!(frame_history.checksum_error_count(), 0);
    assert_eq!(waveform_store.channel_count(), 2);
    assert_eq!(waveform_store.total_missing_frames(), EXPECTED_GAPS);
    assert_eq!(waveform_store.gaps().len(), EXPECTED_GAPS as usize);
    assert_no_transport_errors(&session, "M3 Part A (10k generic binary)");

    println!(
        "[M3 Stress 3A] 10,000 generic binary frames ({EXPECTED_BYTES} B, non-aligned chunks): decode_errors={}, waveform_dropped={}, rx_dropped={}, history={}, missing_frames={}",
        stats.decode_errors,
        stats.waveform_dropped,
        stats.rx_dropped,
        frame_history.len(),
        waveform_store.total_missing_frames(),
    );

    // =========================================================================
    // Part B: 100,000 2-channel samples with 50 evenly distributed FrameGaps;
    // 120 consecutive full-panorama downsample_minmax passes @ 1200 px viewport.
    // =========================================================================
    const CAPACITY: usize = DEFAULT_MAX_WAVEFORM_POINTS; // 100_000
    const SAMPLE_COUNT: usize = 100_000;
    const GAP_COUNT: usize = 50;
    const CHANNELS: usize = 2;
    const PIXEL_WIDTH: usize = 1_200;
    const MAX_GAPPED_OUT_LEN: usize = PIXEL_WIDTH * 6 + 2; // 7_202
    const FRAMES_TO_BENCH: usize = 120;

    let mut gapped_store = WaveformStore::new(CAPACITY);
    let mut seq_counter: u64 = 0;

    // Place 50 FrameGaps evenly at i = 1_000, 3_000, ..., 99_000 (every 2,000 samples).
    // With 100,000 samples + 50 gap sentinels = 100,050 slots in a 100,000-slot ring,
    // only the oldest 50 non-gap samples evict while all 50 FrameGaps remain retained.
    for i in 0..SAMPLE_COUNT {
        if i >= 1_000 && (i - 1_000) % 2_000 == 0 {
            seq_counter += 1;
        }
        let ts_ns = (i as u64) * 100_000; // 10 kHz (100 us/sample -> 10.0s span)
        let t = (i as f64) * 1e-4;
        let temp = 24.5 + (2.0 * PI * 0.5 * t).sin() * 2.5;
        let rh = 58.0 + (2.0 * PI * 1.2 * t).cos() * 12.0;
        gapped_store.push_sample_with_meta(
            ts_ns,
            &[temp, rh],
            TimeSource::HostRx,
            Some(seq_counter % 256),
            Some(256),
            Some((i as u64) + 1),
        );
        seq_counter += 1;
    }

    assert_eq!(gapped_store.len(), CAPACITY);
    assert_eq!(gapped_store.channel_count(), CHANNELS);
    assert_eq!(gapped_store.gaps().len(), GAP_COUNT);
    assert_eq!(gapped_store.total_missing_frames(), GAP_COUNT as u64);

    let (t_min, t_max) = gapped_store
        .time_bounds()
        .expect("100k gapped WaveformStore must have time bounds");

    let mut out_bufs: Vec<Vec<[f64; 2]>> = (0..CHANNELS)
        .map(|_| Vec::with_capacity(MAX_GAPPED_OUT_LEN))
        .collect();
    let initial_ptrs: Vec<*const [f64; 2]> = out_bufs.iter().map(Vec::as_ptr).collect();
    let initial_caps: Vec<usize> = out_bufs.iter().map(Vec::capacity).collect();

    // Warmup 2 passes before measuring 120 full-panorama frames.
    for _ in 0..2 {
        for (ch, buf) in out_bufs.iter_mut().enumerate() {
            gapped_store.downsample_minmax(ch, t_min, t_max, PIXEL_WIDTH, buf);
        }
    }

    let mut frame_durations = Vec::with_capacity(FRAMES_TO_BENCH);
    for frame in 0..FRAMES_TO_BENCH {
        let start = Instant::now();
        for (ch, buf) in out_bufs.iter_mut().enumerate() {
            gapped_store.downsample_minmax(ch, t_min, t_max, PIXEL_WIDTH, buf);
            black_box(buf.as_slice());
        }
        frame_durations.push(start.elapsed());

        for (ch, buf) in out_bufs.iter().enumerate() {
            assert_eq!(
                buf.as_ptr(),
                initial_ptrs[ch],
                "Part B: channel {ch} buffer reallocated on frame {frame}"
            );
            assert_eq!(
                buf.capacity(),
                initial_caps[ch],
                "Part B: channel {ch} buffer capacity changed on frame {frame}"
            );
            assert!(
                buf.len() <= MAX_GAPPED_OUT_LEN,
                "Part B: channel {ch} output length {} exceeded 6*1200+2 ({MAX_GAPPED_OUT_LEN})",
                buf.len()
            );
            assert!(
                buf.windows(2).all(|w| w[0][0] <= w[1][0]),
                "Part B: channel {ch} output timestamps must be chronologically non-decreasing"
            );
            let nan_count = buf.iter().filter(|p| p[1].is_nan()).count();
            assert_eq!(
                nan_count, GAP_COUNT,
                "Part B: channel {ch} must preserve all {GAP_COUNT} NaN gap sentinels"
            );
            if frame == 0 {
                let nan_times: Vec<f64> =
                    buf.iter().filter(|p| p[1].is_nan()).map(|p| p[0]).collect();
                for (gap_idx, (&nan_t, gap)) in
                    nan_times.iter().zip(gapped_store.gaps().iter()).enumerate()
                {
                    assert!(
                        (nan_t - gap.time_s).abs() < 1e-12,
                        "Part B: channel {ch} gap #{gap_idx} NaN sentinel timestamp {nan_t} != FrameGap.time_s {}",
                        gap.time_s
                    );
                }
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
        "[M3 Stress 3B ({profile})] 100k pts x 2ch + 50 FrameGaps @ 1200px ({FRAMES_TO_BENCH} full-panorama frames, 0 reallocs): P50={:.3} ms, P95={:.3} ms, P99={:.3} ms, Max={:.3} ms (budget < {} ms)",
        p50.as_secs_f64() * 1_000.0,
        p95.as_secs_f64() * 1_000.0,
        p99.as_secs_f64() * 1_000.0,
        max_dur.as_secs_f64() * 1_000.0,
        p99_budget.as_millis()
    );

    assert!(
        p99 < p99_budget,
        "Part B 100k gapped Min-Max downsampling P99 ({p99:?}) exceeded {p99_budget:?} {profile} budget"
    );
}
