# BaudCraft M1（串口基石）实现计划

> **面向 AI 代理的工作者：** 必需子技能：使用 subagent-driven-development（推荐）或 executing-plans 逐任务实现此计划。步骤使用复选框（`- [ ]`）语法来跟踪进度。

**目标：** 从零搭建 `BaudCraft` Cargo Workspace 与 GitHub 私有仓库，交付满足 M1 量化验收标准的纯 Rust Windows 高可靠串口调试工具。

**架构：** 采用 4-Crate 单向依赖分层（`core` / `transports` / `protocols` / `app`）。Windows 串口底层基于 `windows-sys` `FILE_FLAG_OVERLAPPED` + `CancelIoEx` 实现零锁并发读写；控制面状态通道与有界数据通道严格隔离，原始落盘从 Reader 直出；UI 基于 `eframe` + `egui_dock` 虚拟列表渲染，每帧 4ms 消费预算，保障 60 FPS 与恒定内存上限。

**技术栈：** Rust (2024 Edition)、`eframe` / `egui`、`egui_dock`、`windows-sys`、`serialport`（设备枚举与非 Windows 回退）、`crossbeam-channel`、`spin_sleep`。

**规格：** `docs/specs/2026-12-07-baudcraft-design.md`（辅参：`docs/ARCHITECTURE.md`、`docs/ROADMAP.md`）

---

## 全局约束

- 语言与平台：Rust `2024` Edition；Windows 为主验证平台（`x86_64-pc-windows-msvc`），非 Windows 代码路径通过 `#[cfg]` 保持可编译。
- 禁止静默吞错：严禁 `let _ = ...` 或空 `Err(_)` 吞掉 I/O、线程通信、文件写入或解析错误；所有错误必须携带操作上下文上报状态机或计数器。
- 通道与缓冲硬上限：`RxRaw` 有界通道容量 `4096`；`TxCmd` 有界通道容量 `256`；UI 单帧消费时间预算 `4 ms`；终端环形缓冲上限 `50,000` 行或 `10 MB`（`10 * 1024 * 1024` 字节）；流式残余缓冲上限 `64 KB`。
- 终端渲染红线：接收区严禁使用 `egui::TextEdit::multiline`，必须使用 `ScrollArea::show_rows` 固定行高虚拟列表 + 自研跨行选区复制。
- Windows 串口红线：Windows 下严禁对同步 `serialport` 句柄跨线程 `try_clone()` 并发读写，必须走 `FILE_FLAG_OVERLAPPED` + `CancelIoEx`。
- 字体与 IME 红线：严禁将大体积中文字体（`> 1 MB`）静态打包进二进制，运行时动态探测 Windows 系统 CJK 字体；Hex 输入框禁止在输入时篡改字符串，全局快捷键必须以 `!ctx.wants_keyboard_input()` 为前提。

## 审查重点（Review Focus）

1. **跨 `RawChunk` 拆分的 UTF-8 多字节字符（如中文日志被串口 FIFO 从 3 字节中间截断）**：正常人期待拼接后完整显示中文，而不是每逢分包就裂成 `` 乱码（已钉入任务 2 测试 `test_utf8_multibyte_split_across_chunks`）。
2. **跨 `RawChunk` 拆分的 `\r\n` 换行符（前一包末尾为 `\r`，后一包开头为 `\n`）**：正常人期待只换一行，而不是多出一行空白行或漏换行（已钉入任务 2 测试 `test_crlf_split_across_chunks_single_line`）。
3. **Hex 发送框包含奇数个十六进制字符、`0x` 前缀、全角空格或中文输入法未上屏字符**：正常人期待红框精准指出非法字符位置并禁用发送按钮，绝不静默丢弃半字节发错指令，也不清空/改写用户正在输入的文本（已钉入任务 1 测试 `test_hex_parser_rejects_odd_nibbles_and_fullwidth_spaces`）。
4. **高频定时发送期间点击“停止”或“关闭端口”时 `TxCmd` 队列积压残余帧**：正常人期待硬件立即停发，而不是继续往外冒几十帧旧数据误触发外设动作（已钉入任务 4 测试 `test_stale_generation_tx_commands_discarded`）。
5. **Windows `COM10` 及以上大号端口名与已连接态拔线返回 `ERROR_ACCESS_DENIED (5)`**：正常人期待 `COM10`~`COM256` 正常打开，且拔掉 USB-TTL 时提示“设备已断开”而非误报“权限不足”（已钉入任务 3 测试 `test_windows_com_device_path_normalization_and_disconnect_codes`）。

---

## 文件结构

```text
e:\串口软件\
├── .gitignore                                 # Rust / IDE / 日志抓包忽略规则
├── Cargo.toml                                 # Workspace 根配置与共享依赖版本
├── crates/
│   ├── core/
│   │   ├── Cargo.toml
│   │   └── src/
│   │       ├── lib.rs                         # 导出核心契约与模块
│   │       ├── types.rs                       # SerialConfig, PortInfo, TransportState, TransportError, RawChunk
│   │       ├── traits.rs                      # Transport, TransportReader, TransportWriter, SerialControl, ProtocolCodec
│   │       ├── hex.rs                         # 无副作用 Hex 校验解析与格式化
│   │       └── terminal_buf.rs                # 50k行/10MB 环形终端缓冲、跨块 UTF-8/CRLF 组装、增量过滤与跨行选区提取
│   ├── transports/
│   │   ├── Cargo.toml
│   │   └── src/
│   │       ├── lib.rs                         # 平台路由与端口枚举导出
│   │       ├── enumerate.rs                   # 串口列表扫描（端口名、芯片描述、VID/PID）
│   │       ├── win_serial.rs                  # Windows FILE_FLAG_OVERLAPPED + CancelIoEx + ClearCommError 原生实现
│   │       ├── mock.rs                        # 确定性 MockTransport（支持并发读写、注入断线与限速压测）
│   │       └── session.rs                     # 多线程会话引擎（控制面隔离、Reader 直出落盘、Generation ID 定时发送）
│   ├── protocols/
│   │   ├── Cargo.toml
│   │   └── src/
│   │       └── lib.rs                         # M1 预留空壳与 ProtocolCodec 基础导出（供 M2 扩展 FireWater/JustFloat）
│   └── app/
│       ├── Cargo.toml
│       └── src/
│           ├── main.rs                        # eframe 启动入口与窗口/多视口配置
│           ├── app.rs                         # BaudCraftApp 状态编排、快捷键(!wants_keyboard_input)与多视口唤醒
│           ├── theme.rs                       # 工业暗黑 Theme Token、Windows CJK .ttc 探测链与乱码光栅化熔断
│           └── ui/
│               ├── mod.rs
│               ├── toolbar.rs                 # 顶部串口参数栏（1200~3M+自定义、DTR/RTS 与硬件流控互斥）
│               ├── terminal_panel.rs          # ScrollArea::show_rows 虚拟列表接收区 + 鼠标拖选跨行 Ctrl+C
│               ├── send_panel.rs              # ASCII/Hex 发送区（IME 安全红框校验）、尾缀、历史与定时发送控制
│               └── status_bar.rs              # 状态徽章、RX/TX 实时速率与计数、Dropped 告警、落盘开关
```

---

### 任务 1：工具链与私有仓库初始化 + `baudcraft-core` 基础契约与 Hex 校验器

**文件：**
- 创建：`.gitignore`、`Cargo.toml`
- 创建：`crates/core/Cargo.toml`、`crates/core/src/lib.rs`、`crates/core/src/types.rs`、`crates/core/src/traits.rs`、`crates/core/src/hex.rs`
- 创建：`crates/transports/Cargo.toml`、`crates/transports/src/lib.rs`、`crates/protocols/Cargo.toml`、`crates/protocols/src/lib.rs`、`crates/app/Cargo.toml`、`crates/app/src/main.rs`（最小可编译占位）

- [ ] **步骤 1：验证/安装 Rust MSVC 工具链并初始化 Git 与 GitHub 私有仓库**

确认 `rustc --version` 与 `cargo --version` 可用（若未安装，通过 `winget install Rustlang.Rustup` 或 `rustup-init.exe -y --default-toolchain stable-x86_64-pc-windows-msvc` 安装并刷新 PATH）。在 `e:\串口软件` 执行 `git init -b main`，创建 `.gitignore`（忽略 `/target`、`*.log`、`*.bin`），并执行 `gh repo create sun2006-xin/BaudCraft --private --source=. --remote=origin`（暂不 push 空提交，待本任务测试通过后一并提交推送）。

- [ ] **步骤 2：搭建 4-Crate Workspace 骨架并编写失败的单元测试**

在 `crates/core/src/types.rs` 与 `crates/core/src/hex.rs` 的 `#[cfg(test)]` 中编写以下测试（此时函数返回 `todo!()`）：

```rust
#[test]
fn test_serial_config_flow_control_rts_mutex() {
    let mut cfg = SerialConfig::default();
    cfg.initial_rts = true;
    cfg.set_flow_control(FlowControlMode::HardwareRtsCts);
    assert!(!cfg.can_manual_toggle_rts());
}

#[test]
fn test_hex_parser_valid_bytes_and_separators() {
    assert_eq!(validate_and_parse_hex("AA 55\t0d\n0A").unwrap(), vec![0xAA, 0x55, 0x0D, 0x0A]);
    assert_eq!(validate_and_parse_hex("aa55").unwrap(), vec![0xAA, 0x55]);
}

#[test]
fn test_hex_parser_rejects_odd_nibbles_and_fullwidth_spaces() {
    assert_eq!(validate_and_parse_hex("AA 5"), Err(HexParseError::OddNibbleCount { count: 3 }));
    assert_eq!(validate_and_parse_hex("0xAA"), Err(HexParseError::InvalidChar { index: 1, ch: 'x' }));
    assert_eq!(validate_and_parse_hex("AA\u{3000}55"), Err(HexParseError::InvalidChar { index: 2, ch: '\u{3000}' }));
}
```

- [ ] **步骤 3：运行测试验证失败**

运行：`cargo test -p baudcraft-core`
预期：FAIL（`not yet implemented`）

- [ ] **步骤 4：实现核心类型、Trait 契约与纯函数 Hex 校验器**

在 `types.rs` 定义：
- `SerialConfig`（含 `port_name: String`, `baud_rate: u32` 默认 `115_200` 且校验 `> 0`, `data_bits: DataBits`, `parity: ParityMode`, `stop_bits: StopBitsMode`, `flow_control: FlowControlMode`, `initial_dtr: bool` 默认 `false`, `initial_rts: bool` 默认 `false`；预设波特率常量表 `PRESET_BAUD_RATES: &[u32] = &[1200, 2400, 4800, 9600, 19200, 38400, 57600, 115200, 230400, 460800, 921600, 1000000, 1500000, 2000000, 3000000]`）。
- `PortInfo { port_name: String, description: String, vid_pid: Option<(u16, u16)>, serial_number: Option<String> }`。
- `TransportState`（`Disconnected`, `Connecting`, `Connected`, `Error(TransportError)`）与 `TransportError`（`PortBusy`, `PortNotFound`, `PermissionDenied`, `UnsupportedBaudRate(u32)`, `Disconnected(String)`, `Io(String)`）。
- `RawChunk { pub timestamp_ns: u64, pub direction: Direction, pub data: Vec<u8> }`。

在 `traits.rs` 定义：
- `TransportReader: Send`（`fn read_chunk(&mut self, buf: &mut [u8]) -> Result<usize, TransportError>; fn cancel(&self);`）
- `TransportWriter: Send`（`fn write_all(&mut self, data: &[u8]) -> Result<(), TransportError>;`）
- `SerialControl: Send + Sync`（`fn set_dtr(&self, level: bool) -> Result<(), TransportError>; fn set_rts(&self, level: bool) -> Result<(), TransportError>; fn set_baud_rate(&self, baud: u32) -> Result<(), TransportError>;`）
- `ProtocolCodec: Send`（`fn decode(&mut self, data: &[u8], ts_ns: u64, out: &mut Vec<DecodedEvent>);`）

在 `hex.rs` 实现 `validate_and_parse_hex(input: &str) -> Result<Vec<u8>, HexParseError>`（仅允许 ASCII 空白符 `' ' | '\t' | '\r' | '\n'` 与 ASCII hex 数字）和 `format_hex_upper(bytes: &[u8]) -> String`。

- [ ] **步骤 5：运行测试确认通过并 Commit + Push 到私有仓库**

运行：`cargo test --workspace`
预期：PASS（所有测试绿灯，零编译错误）

```bash
git add .
git commit -m "feat(core): bootstrap workspace, core contracts, and IME-safe hex validator"
git push -u origin main
```

---

### 任务 2：终端环形缓冲、跨块 UTF-8 / CRLF 组装器与增量过滤索引（`baudcraft-core`）

**文件：**
- 创建：`crates/core/src/terminal_buf.rs`
- 修改：`crates/core/src/lib.rs`（导出 `terminal_buf`）

- [ ] **步骤 1：编写失败的环形覆盖、跨块 UTF-8、跨块 CRLF 与跨行复制测试**

```rust
#[test]
fn test_utf8_multibyte_split_across_chunks() {
    let mut buf = TerminalBuffer::new(100, 1024 * 1024);
    let bytes = "波特工匠\n".as_bytes(); // '波' = 3 bytes
    buf.push_chunk(&RawChunk { timestamp_ns: 1_000, direction: Direction::Rx, data: bytes[..2].to_vec() });
    buf.push_chunk(&RawChunk { timestamp_ns: 2_000, direction: Direction::Rx, data: bytes[2..].to_vec() });
    assert_eq!(buf.lines().len(), 1);
    assert_eq!(buf.lines()[0].as_ascii_text(), "波特工匠");
}

#[test]
fn test_crlf_split_across_chunks_single_line() {
    let mut buf = TerminalBuffer::new(100, 1024 * 1024);
    buf.push_chunk(&RawChunk { timestamp_ns: 1_000, direction: Direction::Rx, data: b"OK\r".to_vec() });
    buf.push_chunk(&RawChunk { timestamp_ns: 2_000, direction: Direction::Rx, data: b"\nNEXT\r\n".to_vec() });
    assert_eq!(buf.lines().len(), 2);
    assert_eq!(buf.lines()[0].as_ascii_text(), "OK");
    assert_eq!(buf.lines()[1].as_ascii_text(), "NEXT");
}

#[test]
fn test_terminal_ring_evicts_by_lines_and_bytes_and_updates_filter() {
    let mut buf = TerminalBuffer::new(3, 1024);
    buf.set_filter("ERR");
    for line in ["INFO 1\n", "ERR 1\n", "INFO 2\n", "INFO 3\n", "ERR 2\n"] {
        buf.push_chunk(&RawChunk { timestamp_ns: 0, direction: Direction::Rx, data: line.as_bytes().to_vec() });
    }
    assert_eq!(buf.lines().len(), 3);
    assert_eq!(buf.filtered_line_indices().len(), 1);
    assert_eq!(buf.lines()[buf.filtered_line_indices()[0]].as_ascii_text(), "ERR 2");
}

#[test]
fn test_extract_cross_row_selection() {
    let mut buf = TerminalBuffer::new(10, 1024);
    buf.push_chunk(&RawChunk { timestamp_ns: 0, direction: Direction::Rx, data: b"HELLO\nWORLD\nRUST\n".to_vec() });
    let text = buf.extract_selection(TextCursor { line_id: 0, char_col: 2 }, TextCursor { line_id: 2, char_col: 2 }, DisplayMode::Ascii, false);
    assert_eq!(text, "LLO\nWORLD\nRU");
}
```

- [ ] **步骤 2：运行测试验证失败**

运行：`cargo test -p baudcraft-core terminal_buf`
预期：FAIL

- [ ] **步骤 3：实现 `TerminalBuffer`**

在 `crates/core/src/terminal_buf.rs` 实现：
- 默认容量常量：`DEFAULT_MAX_LINES: usize = 50_000`、`DEFAULT_MAX_BYTES: usize = 10 * 1024 * 1024`、单行最大软折行字节数 `MAX_LINE_BYTES: usize = 4096`（防无换行连续字节流撑爆单行）。
- `TerminalLine { pub id: u64, pub timestamp_ns: u64, pub direction: Direction, raw: Vec<u8>, ascii_cache: String }`。
- 流式 UTF-8 尾部残余（最多保留 3 个未闭合 UTF-8 起始字节，与下一块同一 `Direction` 字节流拼接；方向切换或换行时立即用 `U+FFFD` 刷新残余）与跨块 `pending_cr: bool` 状态机。
- 增量过滤索引 `filtered_indices: VecDeque<u64>`（按单调递增 `line.id` 索引，头部淘汰时 O(1) 弹出过期 ID，仅在 `set_filter` 修改关键字时重扫一次）。
- `extract_selection(start: TextCursor, end: TextCursor, mode: DisplayMode, show_timestamp: bool) -> String`（自动归一化正反向拖选坐标）。

- [ ] **步骤 4：运行测试确认通过并 Commit**

运行：`cargo test -p baudcraft-core`
预期：PASS

```bash
git add crates/core
git commit -m "feat(core): add bounded terminal ring buffer with streaming UTF-8/CRLF and incremental filter"
```

---

### 任务 3：Windows 原生 Overlapped 串口传输层、设备枚举与 `MockTransport`（`baudcraft-transports`）

**文件：**
- 创建：`crates/transports/src/enumerate.rs`、`crates/transports/src/win_serial.rs`、`crates/transports/src/mock.rs`
- 修改：`crates/transports/Cargo.toml`、`crates/transports/src/lib.rs`

- [ ] **步骤 1：编写失败的设备路径规范化、Windows 拔线错误码归类与 `MockTransport` 并发读写测试**

```rust
#[test]
fn test_windows_com_device_path_normalization_and_disconnect_codes() {
    assert_eq!(normalize_com_path("COM3"), r"\\.\COM3");
    assert_eq!(normalize_com_path("COM15"), r"\\.\COM15");
    assert_eq!(normalize_com_path(r"\\.\COM15"), r"\\.\COM15");

    // 未连接打开阶段 AccessDenied(5) -> 端口被占用/权限不足
    assert!(matches!(classify_win32_serial_error(false, 5), TransportError::PortBusy));
    // 已连接通信阶段 AccessDenied(5) / OperationAborted(995) / GenFailure(31) / BadCommand(22) -> 物理断线
    for code in [5u32, 22, 31, 995, 1167] {
        assert!(matches!(classify_win32_serial_error(true, code), TransportError::Disconnected(_)));
    }
    assert!(matches!(classify_win32_serial_error(false, 87), TransportError::UnsupportedBaudRate(_)));
}

#[test]
fn test_mock_transport_split_concurrent_rw_and_disconnect() {
    let (transport, harness) = MockTransport::new_pair();
    let (mut reader, mut writer, _ctrl) = transport;
    harness.inject_rx(b"PING");
    let mut buf = [0u8; 16];
    let n = reader.read_chunk(&mut buf).unwrap();
    assert_eq!(&buf[..n], b"PING");
    writer.write_all(b"PONG").unwrap();
    assert_eq!(harness.take_tx(), b"PONG");
    harness.trigger_disconnect();
    assert!(matches!(reader.read_chunk(&mut buf), Err(TransportError::Disconnected(_))));
}
```

- [ ] **步骤 2：运行测试验证失败**

运行：`cargo test -p baudcraft-transports`
预期：FAIL

- [ ] **步骤 3：实现 Windows `FILE_FLAG_OVERLAPPED` 串口、设备枚举与 `MockTransport`**

- 在 `win_serial.rs`（`#[cfg(windows)]`）：
  - 使用 `windows-sys`（启用 `Win32_Foundation`, `Win32_Storage_FileSystem`, `Win32_System_IO`, `Win32_Devices_Communication`, `Win32_System_Threading`）：
  - `CreateFileW` 传入 `FILE_FLAG_OVERLAPPED`，打开后在 `DCB` 中根据 `SerialConfig.initial_dtr` / `initial_rts`（及 `FlowControlMode`）一次性写入 `fDtrControl` / `fRtsControl` 再调 `SetCommState`，抑制默认拉高引起的开发板误复位毛刺。
  - 独立配置 `COMMTIMEOUTS`：`ReadIntervalTimeout = u32::MAX`, `ReadTotalTimeoutMultiplier = u32::MAX`, `ReadTotalTimeoutConstant = 15`（有数据立即返回，无数据最多等 15ms）；`WriteTotalTimeoutMultiplier = 10`, `WriteTotalTimeoutConstant = 500`（防止 1200/9600 低波特率发大包误超时）。
  - `WinSerialReader` 与 `WinSerialWriter` 各自持有独立手动重置 `Event` 句柄与 `OVERLAPPED` 结构，并发调用 `ReadFile` / `WriteFile` + `GetOverlappedResult` 零内核串行锁；关闭或退出时调用 `CancelIoEx(handle, null())` 毫秒级唤醒阻塞读。
  - 连续 30 次读超时（约 450ms 空闲）时执行一次 `ClearCommError` 探测驱动句柄有效性，防范假死句柄。
- 在 `enumerate.rs`：封装 `serialport::available_ports()` 映射为 `Vec<PortInfo>`（提取 USB `vid`/`pid`、产品描述与序列号，供断线重连自动匹配新 COM 号）。
- 在 `mock.rs`：实现线程安全 `MockTransport` + `MockHarness`。

- [ ] **步骤 4：运行测试确认通过并 Commit**

运行：`cargo test -p baudcraft-transports`
预期：PASS

```bash
git add crates/transports
git commit -m "feat(transports): implement Win32 overlapped serial port, device enumerator, and mock transport"
```

---

### 任务 4：多线程会话引擎、通道隔离、Reader 直出落盘与代际定时发送（`baudcraft-transports`）

**文件：**
- 创建：`crates/transports/src/session.rs`
- 修改：`crates/transports/src/lib.rs`（导出 `session`）

- [ ] **步骤 1：编写失败的控制面防丢、直出落盘完整性与代际定时发送清理测试**

```rust
#[test]
fn test_control_disconnect_delivered_when_rx_channel_full() {
    let (parts, harness) = MockTransport::new_pair();
    // 缩小测试用 rx_capacity 为 4，故意不消费 UI 数据通道使其塞满
    let session = SessionEngine::spawn_with_capacities(parts, SessionCapacities { rx_cap: 4, tx_cap: 16, log_cap: 16 }, None);
    for _ in 0..20 {
        harness.inject_rx(&[0x55; 64]);
    }
    harness.trigger_disconnect();
    // 即使 RxRaw 已满且触发 rx_dropped > 0，控制通道也必须在 200ms 内收到 Disconnected 状态
    let state = session.wait_for_error_timeout(Duration::from_millis(200));
    assert!(matches!(state, Some(TransportState::Error(TransportError::Disconnected(_)))));
    assert!(session.stats().rx_dropped > 0);
}

#[test]
fn test_disk_logger_receives_100_percent_bytes_under_ui_backpressure() {
    let temp_log = std::env::temp_dir().join("baudcraft_test_capture.bin");
    let _ = std::fs::remove_file(&temp_log);
    let (parts, harness) = MockTransport::new_pair();
    let session = SessionEngine::spawn_with_capacities(
        parts,
        SessionCapacities { rx_cap: 2, tx_cap: 16, log_cap: 4096 },
        Some(LogSinkConfig::RawBinary(temp_log.clone())),
    );
    let expected: Vec<u8> = (0..10_000u32).map(|i| (i & 0xFF) as u8).collect();
    for chunk in expected.chunks(128) {
        harness.inject_rx(chunk);
    }
    session.shutdown_and_flush();
    assert_eq!(std::fs::read(&temp_log).unwrap(), expected);
    let _ = std::fs::remove_file(&temp_log);
}

#[test]
fn test_stale_generation_tx_commands_discarded() {
    let (parts, harness) = MockTransport::new_pair();
    harness.pause_tx_drain(true);
    let session = SessionEngine::spawn_default(parts);
    let gen1 = session.current_tx_generation();
    for _ in 0..20 {
        session.enqueue_tx(b"OLD".to_vec(), gen1);
    }
    // 用户点击停止定时发送，递增 Generation ID
    let gen2 = session.bump_tx_generation();
    session.enqueue_tx(b"NEW".to_vec(), gen2);
    harness.pause_tx_drain(false);
    std::thread::sleep(Duration::from_millis(50));
    let sent = harness.take_tx();
    // 最多只有已被 Writer pop 出的第 1 帧在途，其余 19 帧 OLD 必须全部被丢弃，且 NEW 成功发出
    assert!(sent.ends_with(b"NEW"));
    assert!(sent.len() <= 6);
}
```

- [ ] **步骤 2：运行测试验证失败**

运行：`cargo test -p baudcraft-transports session`
预期：FAIL

- [ ] **步骤 3：实现 `SessionEngine`**

在 `crates/transports/src/session.rs` 实现：
- 构造函数：`spawn_default(parts)`、`spawn_with_log(parts, log_sink: Option<LogSinkConfig>)` 与 `spawn_with_capacities(parts, caps: SessionCapacities, log_sink: Option<LogSinkConfig>)`。
- 默认容量常量：`DEFAULT_RX_CAP: usize = 4096`, `DEFAULT_TX_CAP: usize = 256`, `DEFAULT_LOG_CAP: usize = 4096`。
- 独立通道：
  - `state_tx / state_rx`: `crossbeam_channel::unbounded::<TransportState>()`（状态机事件低频且严禁丢弃）。
  - `rx_tx / rx_rx`: `bounded::<RawChunk>(rx_cap)`（Reader 使用 `try_send`，满时递增 `AtomicU64` `rx_dropped`）。
  - `log_tx / log_rx`: `bounded::<RawChunk>(log_cap)`（独立异步落盘线程写入 `BufWriter<File>`，支持运行时动态开启/关闭 `.bin` 或带时间戳 `.log`）。
  - `tx_cmd_tx / tx_cmd_rx`: `bounded::<TxEnvelope>(tx_cap)`，其中 `TxEnvelope { generation: u64, payload: Vec<u8> }`；Writer 线程出队时校验 `envelope.generation == active_gen.load(Ordering::Acquire)`，不匹配则直接跳过；队列满时递增 `tx_dropped`。
- 独立 `TxTimerHandle`：使用 `spin_sleep::SpinSleeper` 按配置周期（`>= 1 ms`）推送当前 `generation` 的周期帧；提供唤醒回调 `repaint_hook: Option<Arc<dyn Fn() + Send + Sync>>` 供 UI 注册 `request_repaint`。
- 滑动窗口速率统计器：`SessionStatsSnapshot { rx_bytes, tx_bytes, rx_bps, tx_bps, rx_dropped, tx_dropped }`。

- [ ] **步骤 4：运行测试确认通过并 Commit**

运行：`cargo test -p baudcraft-transports`
预期：PASS

```bash
git add crates/transports
git commit -m "feat(transports): add multi-threaded session engine with isolated control channel and generation-guarded TX"
```

---

### 任务 5：工业暗黑主题、Windows 系统 CJK 字体探测与乱码光栅化熔断（`baudcraft-app`）

**文件：**
- 创建：`crates/app/src/theme.rs`
- 修改：`crates/app/Cargo.toml`、`crates/app/src/main.rs`

- [ ] **步骤 1：编写失败的字体回退探测与乱码生僻字熔断测试**

```rust
#[test]
fn test_font_candidate_selection_skips_missing_files() {
    let candidates = [
        FontCandidate { path: r"Z:\non_existent\fake.ttf", index: 0 },
        FontCandidate { path: r"C:\Windows\Fonts\msyh.ttc", index: 0 },
    ];
    let loaded = load_first_available_cjk_font(&candidates);
    // 在标准 Windows 环境下命中 msyh.ttc，在无该字体环境下优雅返回 None 不 Panic
    if std::path::Path::new(r"C:\Windows\Fonts\msyh.ttc").exists() {
        assert!(loaded.is_some());
    }
}

#[test]
fn test_garbled_text_sanitizer_replaces_private_use_and_dense_replacement_runs() {
    // 含大量 U+FFFD 与私有区字符的波特率错配乱码行，生僻 CJK/私有区字符应被折叠为 ASCII '?' 以保护 FontAtlas
    let garbled = "\u{E001}\u{9FD5}\u{F900}OK";
    let safe = sanitize_for_font_atlas(garbled);
    assert!(!safe.contains('\u{E001}'));
    assert!(safe.ends_with("OK"));
}
```

- [ ] **步骤 2：运行测试验证失败**

运行：`cargo test -p baudcraft-app theme`
预期：FAIL

- [ ] **步骤 3：实现 `theme.rs` 视觉 Token、字体探测链与乱码熔断器**

- 工业暗黑配色与 8pt 栅格：背景底色 `#141619`、面板色 `#1C1F24`、边框 `#2B3038`、主强调色 `#00B4D8`（示波青）、RX 色 `#38B000`、TX 色 `#FFB703`、告警红 `#EF476F`。
- Windows CJK 字体探测回退链：`msyh.ttc` (index 0) → `simhei.ttf` (index 0) → `simsun.ttc` (index 0)；`Monospace` 族优先绑定英文等宽字体再追加 CJK Fallback，确保 Hex 视图严格列对齐。
- `sanitize_for_font_atlas(line: &str) -> Cow<'_, str>`：当单行 `U+FFFD` 占比 `> 20%` 或检测到 Unicode 私有区/控制字符时，仅放行 ASCII 可打印字符与常用基础区，其余统一映射为 `'·'`，彻底杜绝乱码雪崩撑爆 `egui` `FontAtlas` GPU 纹理。

- [ ] **步骤 4：运行测试确认通过并 Commit**

运行：`cargo test -p baudcraft-app`
预期：PASS

```bash
git add crates/app
git commit -m "feat(app): add industrial dark theme, Windows CJK font probing, and FontAtlas garble guard"
```

---

### 任务 6：`egui_dock` 工作台组装、虚拟列表终端、IME 安全发送区与 M1 端到端压测验收（`baudcraft-app`）

**文件：**
- 创建：`crates/app/src/app.rs`、`crates/app/src/ui/mod.rs`、`crates/app/src/ui/toolbar.rs`、`crates/app/src/ui/terminal_panel.rs`、`crates/app/src/ui/send_panel.rs`、`crates/app/src/ui/status_bar.rs`
- 创建：`crates/transports/tests/m1_stress.rs`（端到端吞吐与零丢包压测）
- 修改：`crates/app/src/main.rs`

- [ ] **步骤 1：编写失败的 M1 高吞吐零丢包与落盘一致性集成压测**

在 `crates/transports/tests/m1_stress.rs` 编写模拟 `921600 bps`（`~92.16 KB/s`）及 `10x` 加速（`~1 MB/s`）连续推流与模拟 60 FPS（每 16ms 预算 `4 ms` 批量消费入 `TerminalBuffer`）的集成压测：

```rust
#[test]
fn test_m1_sustained_throughput_zero_drop_and_bounded_memory() {
    let temp_log = std::env::temp_dir().join("baudcraft_m1_stress.bin");
    let _ = std::fs::remove_file(&temp_log);
    let (parts, harness) = MockTransport::new_pair();
    let session = SessionEngine::spawn_with_log(parts, Some(LogSinkConfig::RawBinary(temp_log.clone())));
    let mut term = TerminalBuffer::new(50_000, 10 * 1024 * 1024);

    // 推送 20 MB 连续含换行与中文帧的数据流（等效 921600 bps 约 3.6 分钟全速流量）
    let frame = "2026-12-07 [传感器] CH0=25.41,CH1=60.12,STATUS=OK\r\n".as_bytes();
    let total_frames = 400_000usize;
    let producer = std::thread::spawn(move || {
        for i in 0..total_frames {
            harness.inject_rx(frame);
            if i % 64 == 0 {
                std::thread::sleep(Duration::from_micros(500));
            }
        }
    });

    // 模拟 UI 60fps 主循环（单帧 4ms 消费预算）
    while !producer.is_finished() || session.has_pending_rx() {
        session.drain_rx_with_budget(Duration::from_millis(4), |chunk| term.push_chunk(&chunk));
        std::thread::sleep(Duration::from_millis(4));
    }
    producer.join().unwrap();
    session.shutdown_and_flush();

    assert_eq!(session.stats().rx_dropped, 0);
    assert!(term.lines().len() <= 50_000);
    assert!(term.current_bytes() <= 10 * 1024 * 1024);
    assert_eq!(std::fs::metadata(&temp_log).unwrap().len() as usize, frame.len() * total_frames);
    let _ = std::fs::remove_file(&temp_log);
}
```

- [ ] **步骤 2：运行压测验证失败（缺少 `drain_rx_with_budget` / `current_bytes` 辅助接口）**

运行：`cargo test -p baudcraft-transports --test m1_stress`
预期：FAIL

- [ ] **步骤 3：补齐 `drain_rx_with_budget` 并完成 `baudcraft-app` 全部 M1 UI 面板组装**

- 在 `SessionEngine` 实现 `drain_rx_with_budget(&self, budget: Duration, mut on_chunk: impl FnMut(RawChunk))`（每帧在 `4 ms` 预算内循环 `try_recv`）；在 `TerminalBuffer` 暴露 `current_bytes(&self) -> usize`。
- 实现 `ui/toolbar.rs`：端口下拉列表（含自动刷新按钮与按 `VID:PID` 重连匹配）、波特率预设下拉 + 自定义数值输入框（`<= 0` 红框禁连）、数据位/校验/停止位/流控、连接前/连接中 `DTR`/`RTS` 开关（当 `flow_control == HardwareRtsCts` 时 `ui.add_enabled(false, ...)` 锁定 RTS 并悬浮提示原因）。
- 实现 `ui/terminal_panel.rs`：严格使用 `egui::ScrollArea::vertical().show_rows(ui, row_height, total_rows, ...)` 渲染；处理鼠标 `drag_started` / `dragged` / `drag_stopped` 计算 `(line_id, char_col)` 高亮背景，并在 `!ctx.wants_keyboard_input()` 且按下 `Ctrl+C` 时调用 `extract_selection` 写入系统剪贴板；支持 ASCII/Hex 切换、毫秒时间戳、自动滚屏、关键字增量过滤与清屏。
- 实现 `ui/send_panel.rs`：ASCII/Hex 切换（Hex 模式调用 `validate_and_parse_hex` 纯校验，错误时描红边框并在下方显示具体字符位置提示，绝不修改输入 `String` 以保护 Windows IME Preedit）、尾缀选择（None / `\r\n` / `\n` / `\r`）、发送历史下拉、定时发送周期（ms）与启停开关（停止时调用 `bump_tx_generation()`）。
- 实现 `ui/status_bar.rs` 与 `app.rs`：覆盖五种 UI 状态（未检测到串口空态提示、连接中态、已连接活跃态、断线/占用错误态含一键重连按钮、控件互斥禁用态）；`egui_dock::DockArea` 承载面板，后台唤醒钩子遍历所有活跃 `ViewportId` 调用 `ctx.request_repaint_of(id)`。

- [ ] **步骤 4：运行全量测试、压测、Clippy 静态检查与 Release 构建验证**

运行：`cargo test --workspace -- --nocapture && cargo clippy --workspace --all-targets -- -D warnings && cargo build --release -p baudcraft-app`
预期：全部单元测试与 20MB 压测 PASS，`clippy` 零警告，成功产出 `target/release/baudcraft-app.exe`。

- [ ] **步骤 5：Commit 并推送到 GitHub 私有仓库**

```bash
git add .
git commit -m "feat(app): complete M1 serial workbench UI with virtual terminal, dock layout, and stress verification"
git push
```
