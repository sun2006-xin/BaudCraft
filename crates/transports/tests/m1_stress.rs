use std::fs::File;
use std::io::{BufReader, Read};
use std::time::{Duration, Instant};

use baudcraft_core::TerminalBuffer;
use baudcraft_transports::{LogSinkConfig, MockTransport, SessionEngine};

#[test]
fn test_m1_sustained_throughput_zero_drop_and_bounded_memory() {
    let temp_log = std::env::temp_dir().join("baudcraft_m1_stress.bin");
    let _ = std::fs::remove_file(&temp_log);
    let (parts, harness) = MockTransport::new_pair();
    let session =
        SessionEngine::spawn_with_log(parts, Some(LogSinkConfig::RawBinary(temp_log.clone())));
    let mut term = TerminalBuffer::new(50_000, 10 * 1024 * 1024);

    // 推送 20 MB 连续含换行与中文帧的数据流（等效 921600 bps 约 3.6 分钟全速流量）
    let frame = "2026-12-07 [传感器] CH0=25.41,CH1=60.12,STATUS=OK\r\n".as_bytes();
    let total_frames = 400_000usize;
    let expected_bytes = (frame.len() * total_frames) as u64;
    let producer = std::thread::spawn(move || {
        for i in 0..total_frames {
            harness.inject_rx(frame);
            if i % 64 == 0 {
                std::thread::sleep(Duration::from_micros(500));
            }
        }
    });

    // 模拟 UI 60fps 主循环（单帧 4ms 消费预算），附加 30s 最大超时守护防极端死循环
    let stress_deadline = Instant::now() + Duration::from_secs(30);
    while !producer.is_finished()
        || session.stats().rx_bytes < expected_bytes
        || session.has_pending_rx()
    {
        assert!(
            Instant::now() < stress_deadline,
            "M1 stress loop exceeded 30s timeout guard (rx_bytes={}, expected={expected_bytes})",
            session.stats().rx_bytes
        );
        session.drain_rx_with_budget(Duration::from_millis(4), |chunk| term.push_chunk(&chunk));
        std::thread::sleep(Duration::from_millis(4));
    }
    producer.join().unwrap();
    session.shutdown_and_flush();

    assert_eq!(session.stats().rx_dropped, 0);
    assert_eq!(session.log_dropped(), 0);
    assert_eq!(session.log_errors(), 0);
    assert!(term.lines().len() <= 50_000);
    assert!(term.current_bytes() <= 10 * 1024 * 1024);
    assert_eq!(std::fs::metadata(&temp_log).unwrap().len(), expected_bytes);

    // 全文件逐字节流式一致性校验（验证 20.8 MB 内容与预期帧序列 100% 字节一致）
    let mut reader =
        BufReader::new(File::open(&temp_log).expect("open stress log for verification"));
    let batch_frames = 1_000usize;
    let expected_batch = frame.repeat(batch_frames);
    let mut read_buf = vec![0u8; expected_batch.len()];
    let mut verified_frames = 0usize;
    while verified_frames < total_frames {
        let frames_this_batch = (total_frames - verified_frames).min(batch_frames);
        let bytes_this_batch = frames_this_batch * frame.len();
        reader
            .read_exact(&mut read_buf[..bytes_this_batch])
            .expect("disk log must contain all expected bytes");
        assert_eq!(
            &read_buf[..bytes_this_batch],
            &expected_batch[..bytes_this_batch],
            "disk log byte mismatch starting at frame {verified_frames}"
        );
        verified_frames += frames_this_batch;
    }
    let mut trailing = [0u8; 1];
    assert_eq!(
        reader.read(&mut trailing).expect("check EOF"),
        0,
        "disk log must not contain unexpected trailing bytes"
    );

    let _ = std::fs::remove_file(&temp_log);
}

#[test]
fn test_drain_rx_with_budget_zero_budget_still_makes_progress() {
    let (parts, harness) = MockTransport::new_pair();
    let session = SessionEngine::spawn_default(parts);

    harness.inject_rx(b"CHUNK-1\n");
    harness.inject_rx(b"CHUNK-2\n");

    // `stats().rx_bytes` uses Release/Acquire ordering published after `rx_tx.try_send`,
    // so reaching 16 bytes guarantees both chunks are already queued in `rx_rx`.
    let deadline = Instant::now() + Duration::from_secs(2);
    while session.stats().rx_bytes < 16 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(session.stats().rx_bytes, 16);
    assert!(session.has_pending_rx());

    let mut collected = Vec::new();
    let drained_first = session.drain_rx_with_budget(Duration::ZERO, |chunk| {
        collected.push(chunk.data);
    });
    assert_eq!(
        drained_first, 1,
        "zero-duration budget must drain exactly 1 chunk and stop immediately on budget exhaustion"
    );
    assert!(
        session.has_pending_rx(),
        "second queued chunk must remain pending after zero-budget cutoff"
    );

    let drained_second = session.drain_rx_with_budget(Duration::from_millis(4), |chunk| {
        collected.push(chunk.data);
    });
    assert_eq!(drained_second, 1);
    assert!(!session.has_pending_rx());
    assert_eq!(
        collected,
        vec![b"CHUNK-1\n".to_vec(), b"CHUNK-2\n".to_vec()]
    );
    session.shutdown_and_flush();
}
