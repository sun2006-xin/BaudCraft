# BaudCraft（波特工匠）设计规格书

- **文档状态**：M1 已实现验收发布（v0.1.0）；M2/M3 规格待排期
- **日期**：2026-12-07
- **项目目录**：`e:\串口软件`
- **目标平台**：Windows（主开发与验证平台），架构保持跨平台兼容（macOS / Linux）

---

## 1. 项目目标与定位

构建名为 **BaudCraft（波特工匠）** 的纯 Rust 原生多功能硬件调试软件：
1. **首要目标（M1）**：提供稳定、高容错、交互现代的串口收发调试能力（对标并超越经典《串口助手 V1.1》的工程可靠性）。
2. **核心拓展（M2）**：在同一工作台内提供 60 FPS 实时多通道波形示波器，兼容嵌入式主流 `FireWater` 与 `JustFloat` 协议。
3. **长期演进（M3.1 / M3.2）**：基于解耦的 `Transport` 与 `ProtocolCodec` 架构，平滑扩展为支持多串口、自定义二进制帧/CRC、Modbus/AT 及 TCP/UDP/Replay 的通用上位机。

---

## 2. 技术选型与权衡

| 维度 | 选定方案 | 放弃方案及原因 |
| :--- | :--- | :--- |
| **GUI 框架** | `eframe`（`egui`）+ `egui_dock` + `egui_plot` | 放弃 `iced`（高频示波器组件需从零手写，研发周期长）与 `Slint`（需额外 DSL 桥接波形像素缓冲，且闭源商业授权受限）。 |
| **Windows 串口 I/O** | 原生 `windows-sys` `FILE_FLAG_OVERLAPPED` + `CancelIoEx` | 放弃直接使用 `serialport-rs` 同步句柄做跨线程 `try_clone()`（Windows 同步句柄内核锁会导致读写、DTR/RTS 控制与关闭相互阻塞死锁）。`serialport` 保留用于跨平台后端及设备枚举。 |
| **终端渲染** | `ScrollArea::show_rows` 固定行高虚拟列表 + 自研跨行选区 | 禁用 `TextEdit::multiline`（50,000 行全量布局耗时数十至上百毫秒，会直接击穿 60 FPS 预算）。 |
| **界面视觉** | 工业暗黑 Theme Token + Windows 系统 CJK 字体动态探测 | 不将 20MB 中文字体打入 `.exe`；正确处理 `.ttc` 索引并保护 `FontAtlas` 免受乱码光栅化污染。 |

---

## 3. 系统架构与接口边界

### 3.1 Cargo Workspace 结构
- `crates/core`（`baudcraft-core`）：`Transport` / `SerialControl` / `ProtocolCodec` / `FrameEncoder` 契约、`RingBuffer`、Min-Max 抽稀器、CRC 算法。零 GUI/驱动依赖。
- `crates/transports`（`baudcraft-transports`）：Windows Overlapped `SerialTransport`（M1），后续扩展 `TcpTransport` / `UdpTransport` / `ReplayTransport`（M3.1）。
- `crates/protocols`（`baudcraft-protocols`）：`FireWaterCodec` & `JustFloatCodec`（M2）、`CustomFrameCodec` / `ModbusRtuCodec`（M3.2）。
- `crates/app`（`baudcraft-app`）：GUI 主程序、`SessionManager`、Theme 系统、Dock 多视口布局与本地配置持久化。

### 3.2 核心数据流、通道隔离与背压规格
- **控制面与数据面隔离**：`TransportState` 变更通过独立状态通道传递，永不与可丢弃的 `RxRaw` 通道混用，保证断线状态必达。
- **Raw 旁路与独立解码线程**：终端显示与异步文件落盘直接消费 `RawChunk` 旁路；`ProtocolCodec` 运行在独立解码线程，采用批处理复用缓冲签名 `decode(&mut self, data: &[u8], ts_ns: u64, out: &mut Vec<DecodedEvent>)`。
- **通道与内存上限**：
  - `RxRaw` 有界通道容量 `4096`，`TxCmd` 容量 `256`（含 `Generation ID` 停发清理）；UI 每帧消费时间预算上限 `4 ms`。
  - 终端文本环形缓冲上限 `50,000` 行或 `10 MB`；波形通道环形缓冲每通道 `100,000` 点；所有解码器 `remainder_buf` 上限 `64 KB`。
- **异常值熔断**：`FireWater`/`JustFloat` 过滤 `NaN` / `Inf` 及超限异常浮点，防止乱码帧尾撑爆 Y 轴自适应。

---

## 4. 功能详细规格（按里程碑边界）

### 4.1 M1：串口基础调试
- **端口扫描与参数**：自动/手动刷新串口列表（端口名 + 描述/VID/PID）；波特率 `1200 ~ 3000000` 预设及 `> 0` 自定义校验；数据位（5/6/7/8）、校验位（None/Odd/Even）、停止位（1/2）、流控（None/Hardware/Software）；DTR/RTS 连接前初始电平预设及与 `Hardware` 流控互斥锁定。
- **接收终端**：`ScrollArea::show_rows` 虚拟列表 + 跨行选区 `Ctrl+C` 复制；ASCII / Hex 切换、毫秒时间戳、增量关键字过滤、清屏、保存日志（Reader 侧直出异步落盘）。
- **发送控制**：ASCII / Hex 输入框（纯词法校验红框提示，**不篡改输入字符以免破坏 Windows IME Preedit 组合态**；全局快捷键严格判断 `!ctx.wants_keyboard_input()`）、尾缀开关、发送历史、独立调度定时发送。

### 4.2 M2：实时波形与协议解析
- **多视口与布局**：`egui_dock` 预设（纯串口 / 示波器 / 全能分栏），副屏弹出窗口通过遍历 `ViewportId` 调用 `request_repaint_of` 保持刷新。
- **示波器核心**：Min-Max 像素抽稀（业务层显式调用 `set_plot_bounds` 维护 100k 点历史范围，空桶连线，关闭高开销默认 Tooltip）；支持共享 Y 轴与**每通道独立归一化缩放/偏置**；双游标 A/B（热区动态 `allow_drag(false)`，**吸附原始采样缓冲**，实时模式锚定屏幕相对位置，$\Delta Y$ 归属主选通道）；CSV 导出。

### 4.3 M3.1 / M3.2：多功能上位机扩展
- **M3.1**：多会话并行、快捷指令集（JSON/YAML 导入导出）、`TcpTransport` / `UdpTransport` / `ReplayTransport`。
- **M3.2**：CRC 工具箱、自定义二进制帧解析器、`Modbus RTU` / `AT` 模板、FFT 频谱与边沿触发捕获。

---

## 5. 错误处理与量化验收

- **禁止静默吞错**：所有端口操作、拔线错误码（Windows `AccessDenied(5)` / `GenFailure(31)` / `OperationAborted(995)` / `BadCommand(22)` 及假死句柄 `ClearCommError` 探测）、权限/占用错误均明确上报至状态栏并给出恢复路径。
- **双轨验证口径**：
  1. **真实硬件串口验收**：M1 `921600 bps` 10 分钟 `dropped_packets == 0` 且落盘字节 100% 一致；M2 8 通道 `JustFloat` @ `1 kHz` 5 分钟 `decode_errors == 0`、`dropped_packets == 0`、P99 帧耗时 `<= 16.6 ms`。
  2. **Mock Transport 极限压测**：`100k samples/s` 8 通道推流内存稳态、乱码注入后 2 帧内重同步、高频 TX 期间模拟断线重连回归测试。
