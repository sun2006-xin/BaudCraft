use std::time::Duration;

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

    // 模拟 UI 60fps 主循环（单帧 4ms 消费预算）
    while !producer.is_finished()
        || session.stats().rx_bytes < expected_bytes
        || session.has_pending_rx()
    {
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
    assert_eq!(
        std::fs::metadata(&temp_log).unwrap().len() as usize,
        frame.len() * total_frames
    );
    let _ = std::fs::remove_file(&temp_log);
}

#[test]
fn test_drain_rx_with_budget_zero_budget_still_makes_progress() {
    let (parts, harness) = MockTransport::new_pair();
    let session = SessionEngine::spawn_default(parts);

    harness.inject_rx(b"CHUNK-1\n");
    harness.inject_rx(b"CHUNK-2\n");

    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while !session.has_pending_rx() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(session.has_pending_rx());

    let mut collected = Vec::new();
    let drained_first = session.drain_rx_with_budget(Duration::ZERO, |chunk| {
        collected.push(chunk.data);
    });
    assert!(
        drained_first >= 1,
        "even a zero-duration budget must drain at least one chunk to avoid starvation"
    );

    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while collected.iter().map(Vec::len).sum::<usize>() < 16 && std::time::Instant::now() < deadline
    {
        session.drain_rx_with_budget(Duration::from_millis(4), |chunk| {
            collected.push(chunk.data);
        });
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(collected.concat(), b"CHUNK-1\nCHUNK-2\n");
    session.shutdown_and_flush();
}
