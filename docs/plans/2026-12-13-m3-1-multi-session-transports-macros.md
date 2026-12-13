# M3.1 多会话工作台、快捷指令集与网络/录制回放传输实施计划

> **面向执行者**：严格遵循子代理驱动开发（SDD），每个任务必须先写失败测试（TDD RED）、再实现并通过全部测试与 `clippy -D warnings`（GREEN）、最后通过严格独立审查方可推进下一任务。

**目标**：将 BaudCraft 从单串口示波器升级为工业级多会话硬件与网络调试工作台：
1. 支持 **多会话并发**（独立会话标签页，同时运行多个串口 / TCP / UDP / 回放会话，接收、解码、落盘、波形缓冲完全隔离零串扰）。
2. 新增 **快捷指令集面板**（分组管理、ASCII/Hex、`Alt+1..9` 快捷键、一键发送、JSON/YAML 导入导出与自动持久化）。
3. 新增 **TCP Client / TCP Server / UDP** 网络传输层（纯 `std::net` 零 `tokio` 依赖，毫秒级取消退出）与 **`ReplayTransport` 录制回放传输层**（支持 `.log` / `.bin` / `.bcrec`，支持播放/暂停/倍速/Seek/循环，帧间相对时间误差 `< 2%`）。

**架构约束**：
- 严格保持单向 DAG：`baudcraft-core` 与 `baudcraft-protocols` 零 GUI/驱动依赖；`baudcraft-transports` 运行期零依赖 `baudcraft-protocols`（仅 `[dev-dependencies]` 用于测试）。
- 依赖锁：保持 `Cargo.lock` 中唯一 `egui 0.38.0`；仅引入轻量 `serde = "1"` + `serde_json = "1"` 支持结构化序列化。
- 生产代码零 `unwrap()`、零 `let _ =` 静默吞错、零无超时阻塞等待；全 UI 支持 Light Minimalist（默认）+ Dark Studio 双主题，保持 900px / 1280px / 1920px 零重叠零裁切。

---

### 任务 1：`baudcraft-core` 传输扩展契约（`ReplayControl` / 网络与回放配置）与 `MacroLibrary` 快捷指令模型

**文件**：
- 修改：`Cargo.toml`、`crates/core/Cargo.toml`、`crates/core/src/traits.rs`、`crates/core/src/types.rs`、`crates/core/src/lib.rs`
- 创建：`crates/core/src/macros.rs`

**核心要求**：
1. 在根 `Cargo.toml` 与 `crates/core/Cargo.toml` 引入 `serde = { version = "1", features = ["derive"] }`、`serde_json = "1"`。
2. `crates/core/src/traits.rs`：
   - 为 `TransportReader` 增加向后兼容默认方法 `fn last_chunk_timestamp_ns(&self) -> Option<u64> { None }`，用于区分回放采集时间戳与实时墙钟时间。
   - 新增对象安全 `pub trait ReplayControl: Send + Sync`（`play`、`pause`、`is_playing`、`set_speed`、`speed`、`seek_ratio`、`set_loop_enabled`、`progress -> ReplayProgress`）。
3. `crates/core/src/types.rs`：
   - 新增 `TransportKind { Serial, TcpClient, TcpServer, Udp, Replay }`、`TcpConfig`（含 `validate()`）、`UdpConfig`（含 `validate()`）、`ReplayConfig`（含 `validate()`）与 `ReplayProgress`。
4. `crates/core/src/macros.rs`：
   - 实现 `MacroSendMode { Ascii, Hex }`、`MacroLineEnding { None, CrLf, Lf, Cr }`、`MacroCommand`、`MacroGroup`、`MacroLibrary`（带版本号、默认入门指令组、数量与单条 64 KiB 上限校验、`build_payload()` 复用 `parse_hex_bytes`、`to_json_pretty()` / `from_json_str()` 以及完整往返验证的纯 Rust `to_yaml_string()` / `from_yaml_str()`）。
5. TDD 覆盖配置校验、Trait `Send + Sync` 边界、`MacroLibrary` JSON/YAML 往返与边界/畸形输入防御测试。

---

### 任务 2：`baudcraft-transports` 泛化 `SessionEngine` 与 `TcpClient` / `TcpServer` / `Udp` 网络传输层

**文件**：
- 创建：`crates/transports/src/network.rs`
- 修改：`crates/transports/src/session.rs`、`crates/transports/src/lib.rs`

**核心要求**：
1. `SessionEngine` 新增 `spawn_with_controls(reader, writer, serial_ctrl: Option<Arc<dyn SerialControl>>, replay_ctrl: Option<Arc<dyn ReplayControl>>, capacities)`（保持既有 `spawn` / `spawn_default` 100% 兼容）；非串口传输调用 `set_dtr/set_rts/set_baud_rate` 返回清晰 `Err(TransportError::Io(...))`；Reader 线程优先采用 `reader.last_chunk_timestamp_ns().unwrap_or_else(|| shared.now_timestamp_ns())`；暴露 `has_serial_control()` 与 `replay_control()`。
2. `crates/transports/src/network.rs`（纯 `std::net`，零 `tokio`）：
   - `open_tcp_client(&TcpConfig)`：`connect_timeout`（防无限挂起）、`set_nodelay(true)`、`15ms` 读超时 + `500ms` 写超时、`try_clone` 全双工读写、`TcpCanceller`（`AtomicBool` + `shutdown(Shutdown::Both)` 毫秒级取消）。
   - `open_tcp_server(&TcpConfig)`：绑定监听端口，非阻塞/短轮询 `accept`（无客户端接入时 `cancel()` `< 50ms` 退出），支持客户端断开后自动等待下一个客户端重连；无客户端时 `write_all` 显式报错。
   - `open_udp_transport(&UdpConfig)`：绑定本地地址、支持固定远端地址或自动回复最近对端地址、`15ms` 读超时 + `500ms` 写超时、毫秒级取消退出。
3. TDD 覆盖本地回环 `127.0.0.1:0` 全双工收发、对端断开检测、无客户端写入报错、毫秒级取消退出与非法地址校验。

---

### 任务 3：`baudcraft-transports` 高精度 `ReplayTransport` 录制回放引擎

**文件**：
- 创建：`crates/transports/src/replay.rs`
- 修改：`crates/transports/src/lib.rs`

**核心要求**：
1. 支持三种录制源解析为 `Vec<ReplayRecord { offset_ns: u64, data: Vec<u8> }>`：
   - `.bcrec` / `.jsonl`：高精度结构化录制（每行 JSON `{"ts_ns": u64, "hex": "..."}`），保留纳秒级采集时间。
   - `.log`：兼容 M1 落盘文本格式（`[HH:MM:SS.mmm] RX ...`，解析毫秒时间戳并正确处理跨午夜回绕）。
   - `.bin`：兼容 M1 原始二进制抓包文件，按 `chunk_size` 与 `bin_interval_ms` 等间隔切片回放。
2. `ReplayReader` + `ReplayControl` 协作状态机：
   - 线程安全共享控制状态（`Mutex + Condvar`），`play()` / `pause()` / `set_speed(0.1..=100.0)` / `seek_ratio(0.0..=1.0)` / `set_loop_enabled(bool)` / `cancel()` 全部即时唤醒阻塞等待。
   - 精密节拍调度：大于 2ms 的等待由 `Condvar::wait_timeout` 完成（确保任意控制指令/取消 `< 5ms` 响应），最后亚毫秒区间交由 `spin_sleep::SpinSleeper` 精修，确保帧间相对时间误差 `< 2%`。
   - `last_chunk_timestamp_ns()` 返回当前回放记录的原始 `offset_ns`（与真实播放倍速解耦，使示波器坐标轴精准再现原始采集时刻）。
   - `ReplayWriter` 显式返回 `Err(TransportError::Io("replay transport is read-only"))`。
3. TDD 覆盖 `.bcrec`/`.log`/`.bin` 解析（含空文件/畸形行防御）、1× 与 2× 播放节奏精度、暂停/继续、Seek 跳转与循环开关。

---

### 任务 4：`baudcraft-app` 多会话并发容器（`DebugSession` + 会话标签栏）与快捷指令集面板（`PanelTab::Macros`）

**文件**：
- 创建：`crates/app/src/session_tab.rs`、`crates/app/src/ui/macro_panel.rs`
- 修改：`crates/app/Cargo.toml`、`crates/app/src/app.rs`、`crates/app/src/ui/mod.rs`

**核心要求**：
1. 将原单会话字段抽离封装为独立、零串扰的 `DebugSession`（含各自 `SessionEngine`、`TerminalBuffer`、`WaveformStore`、`OscilloscopeState`、`SendPanelState`、`StatusBarState`、协议与传输配置、定时发送句柄与落盘状态）。
2. `BaudCraftApp` 管理 `sessions: Vec<DebugSession>` + `active_session_id: u64`（上限如 8 个会话防资源失控）：
   - 顶部紧凑会话标签栏：显示每个会话状态点（绿/黄/红/灰）+ 标题（如 `会话 1 · COM3` / `会话 2 · TCP`）+ 关闭 `×`（关闭前优雅 `shutdown_and_flush`）+ `+ 新建会话` 按钮。
   - 每帧按公平时间预算轮询**全部活跃会话**的 RX/Waveform/State 事件，后台标签页持续稳定采集、解码与落盘，且切换标签页零串扰。
   - 退出应用时对所有会话执行 `shutdown_and_flush`。
3. `crates/app/src/ui/macro_panel.rs`（`PanelTab::Macros`）：
   - 支持分组切换/新建/删除、指令新增/编辑/删除、一键发送（连接态发往当前活跃会话，未连接明确提示）、`Alt+1..9` 快捷触发（严格守卫 `!ctx.egui_wants_keyboard_input()`）。
   - 支持 JSON / YAML 导入导出（`rfd` 对话框，I/O 与解析错误明确回报状态栏），并自动持久化到本地配置路径。
   - 双主题 100% 消费 `ThemePalette`，支持独立弹出副屏与 `Workbench` 预设集成（将「快捷指令」作为发送区的同格标签或可切换面板，不挤压默认三栏呼吸感）。

---

### 任务 5：`baudcraft-app` 五模传输工具栏（串口 / TCP / UDP / 回放）与回放控制条

**文件**：
- 修改：`crates/app/src/ui/toolbar.rs`、`crates/app/src/ui/status_bar.rs`、`crates/app/src/app.rs`

**核心要求**：
1. 顶部工具栏新增紧凑传输模式下拉（`串口` / `TCP 客户端` / `TCP 服务端` / `UDP` / `录制回放`）：
   - `串口`：保留现有端口/波特率/8N1/流控/DTR/RTS。
   - `TCP 客户端` / `TCP 服务端`：主机/监听地址 + 端口 + 连接/监听按钮。
   - `UDP`：本地绑定地址 + 远端目标地址 + 打开/关闭按钮。
   - `录制回放`：文件路径 + 浏览按钮 + 播放/暂停 + 倍速下拉（`0.25×`~`10×`）+ 循环勾选 + 实时可拖拽进度条（Seek）。
2. 所有非串口模式在底栏展示对应传输态标识（如 `● TCP 127.0.0.1:9000` / `● UDP` / `▶ 回放 2.0× · 45%`），并在连接建立前于后台线程异步打开（防 `TcpStream::connect_timeout` 阻塞 UI 渲染！）。
3. 严守全应用双主题与响应式无重叠不变量：扩展无头布局回归测试覆盖全部 5 种传输模式在 `900px` / `1280px` / `1600px` / `1920px` 下零重叠、零溢出、零裁切。

---

### 任务 6：M3.1 量化验收压测（`m3_1_multi_session_stress`）、全分支终审与实机交付

**文件**：
- 创建：`crates/transports/tests/m3_1_multi_session_stress.rs`

**核心要求**：
1. `test_m3_1_four_concurrent_sessions_921600bps_zero_crosstalk`：4 个并发 `SessionEngine` 同时以 `921600 bps` 持续收发，分别携带独立会话标签与混合协议（Raw / FireWater / JustFloat），断言零跨会话串扰、`rx_dropped == 0`、`waveform_dropped == 0`、`decode_errors == 0`。
2. `test_m3_1_replay_transport_timing_accuracy_and_seek_control`：回放高精度 `.bcrec` `JustFloat` 波形，断言 1× 与 2× 播放的帧间相对时间误差 **`< 2%`**，且 `pause` / `play` / `seek_ratio` / `loop_enabled` 与 `WaveformStore` 采集时间戳 100% 精确。
3. `test_m3_1_tcp_client_server_and_udp_full_duplex_roundtrip`：真实回环 `127.0.0.1:0` TCP 双向 + UDP 双向传输 `FireWater` / `JustFloat` 波形与原始文本，验证零损坏、断线感知与毫秒级取消退出。
4. 全分支最终严格审查 -> 单波次修复复审 -> 全套验证 + Light/Dark 多会话实机截图核验。
