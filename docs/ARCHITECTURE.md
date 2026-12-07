# BaudCraft（波特工匠）系统架构与技术文档

## 1. Cargo Workspace 分层结构

```text
baudcraft/
├── Cargo.toml                 # Workspace 根配置与统一依赖版本管理
├── crates/
│   ├── core/                  # baudcraft-core: 纯领域模型、Trait 契约、环形缓冲、抽稀算法（零 GUI 依赖）
│   ├── transports/            # baudcraft-transports: 物理/网络传输实现（Windows Overlapped Serial、TCP/UDP、Replay）
│   ├── protocols/             # baudcraft-protocols: 流式编解码器（FireWater、JustFloat、CRC/自定义帧、Modbus）
│   └── app/                   # baudcraft-app: 基于 eframe + egui_dock + egui_plot 的桌面 GUI 与会话编排
└── docs/                      # 规划、架构与设计规格文档
```

### 分层原则
- **`core` 不依赖任何 GUI 或具体驱动 crate**：确保所有协议状态机、环形缓冲与抽稀算法都可以通过 `cargo test` 独立进行高频单元测试与边界压测。
- **单向依赖**：`app` → (`core`, `transports`, `protocols`)；`transports` → `core`；`protocols` → `core`。`transports` 与 `protocols` 之间互不依赖。

---

## 2. 核心抽象契约（`baudcraft-core`）

### 2.1 传输层抽象（`Transport` 与扩展能力）
所有通信管道只负责“字节流收发与状态通知”，不混入特定硬件语义：
- **核心接口**：`open()`、`close()`、`split() -> (Box<dyn TransportReader>, Box<dyn TransportWriter>)`，支持真正的读写并发与立即取消阻塞读（Windows 下通过 `CancelIoEx`）。
- **扩展能力分离**：
  - `SerialControl`（串口专属）：波特率热更新、DTR/RTS 控制、流控配置、端口硬件枚举（VID/PID/描述）。
  - `ReplayControl`（M3 回放专属）：播放/暂停、倍速、Seek，区分**数据采集时间戳**与**回放调度时间戳**。
- **状态机**：`Disconnected` → `Connecting` → `Connected` ↔ `Error(TransportError)`。

### 2.2 Raw 旁路与协议编解码（`ProtocolCodec` / `FrameEncoder`）
- **Raw 旁路解耦**：终端 ASCII/Hex 显示与 `.bin/.log` 原始落盘直接消费 `RawChunk { timestamp_ns: u64, data: Vec<u8> }`，不经过 `ProtocolCodec`。因此无论开启何种波形或自定义协议，用户始终能同屏查看原始收发字节流。
- **零高频分配的流式解码**：
  - `decode(&mut self, data: &[u8], ts_ns: u64, out: &mut Vec<DecodedEvent>)`：复用调用方传入的 `out` 缓冲，避免 100k samples/s 下每秒十万次小 `Vec` 堆分配。
  - 产出事件：`WaveformBatch`（扁平化多通道采样点）、`ChannelTopologyChanged`（通道数变化重同步）、`StructuredFrame`（M3 协议字段表）、`CodecWarning`（超长截断/校验失败）。
  - **异常数值熔断**：`FireWater`/`JustFloat` 解码器强制过滤 `NaN`、`Inf` 及超出有效范围的异常浮点，防止乱码字节流凑出合法帧尾后把示波器 Y 轴永久撑爆。
- **对称编码（M3 预留）**：`FrameEncoder` 负责将结构化参数或 Modbus 请求编码为待发送字节流（含自动 CRC 计算）。

---

## 3. 线程模型、通道隔离与背压策略

```text
                       +--> [Control/State Channel (Unbounded/Blocking, 永不丢弃)] --+
                       |                                                              |
+-------------------+  |    Bounded RxRaw (Cap: 4096)     +-----------------------+   |
|  Serial Reader    | -+--------------------------------> |  Decoder & Dispatcher |   |
| (Win32 Overlapped |  |                                  |  (ProtocolCodec 线程) |   |
|  + CancelIoEx)    |  |    Bounded Log (Cap: 4096)       +-----------+-----------+   |
+-------------------+  |                                              |               |
                       +--> [Async Disk Logger (.log/.bin)]           |               |
                                                                      v               v
+-------------------+       Bounded TxCmd (Cap: 256)      +---------------------------+
|  Serial Writer    | <---------------------------------- |     UI Render Thread      |
| + Tx Timer Thread |       (含 Generation ID 防残余)     |   (eframe 60fps + Wakeup) |
+-------------------+                                     | - 虚拟列表终端 + 跨行选区 |
                                                          | - 波形环形缓冲 + Min-Max  |
                                                          +---------------------------+
```

### 关键工程决策
1. **为什么 Windows 串口必须采用原生 `FILE_FLAG_OVERLAPPED` 而非 `serialport-rs` 默认同步句柄？**
   - `serialport-rs` 在 Windows 下打开 COM 口未使用 `FILE_FLAG_OVERLAPPED`（纯同步句柄）。对其调用 `try_clone()` 后若分别在 Read/Write 线程并发读写，Windows 内核态串行锁会导致 `WriteFile`、`SetCommState`（DTR/RTS/波特率）和 `CloseHandle` 全部挂起死等 `ReadFile` 返回；且 `set_timeout()` 会同时覆写读写超时，导致低波特率发大包误报超时。
   - 因此，**`baudcraft-transports` 在 Windows 平台使用 `windows-sys` 封装 `FILE_FLAG_OVERLAPPED` + `WaitForMultipleObjects` + `CancelIoEx`**，实现真正的零锁并发读写、独立读写超时与毫秒级退出响应；`serialport` 仅用于跨平台后端及辅助枚举设备信息。
2. **控制面与数据面通道彻底隔离**
   - `TransportState` 变更（尤其是 `Error("设备已断开")`）通过独立控制通道传递，**严禁复用可 `try_send` 丢弃的 `RxRaw` 通道**，保证高负载满通道下断线状态永不丢失。
   - 原始字节落盘线程直接从 Reader 侧分流，即使 UI 端因极端负载触发背压丢帧，磁盘 `.bin/.log` 抓包依然 100% 完整。
3. **TX 定时发送与背压清理**
   - 定时发送由独立 `Tx Timer` 调度，不阻塞 `Read`；每次停止定时发送时递增 `Generation ID`，Writer 线程自动丢弃旧代际残余指令，防止停止后继续连发；队列满或物理带宽超限时累加 `tx_dropped` 计数并在 UI 告警。
4. **后台唤醒与多视口重绘**
   - 后台线程向 UI 入队数据后，通过 `egui::Context::request_repaint()` 主动唤醒渲染；当 `egui_dock` 存在独立弹出副屏时，遍历所有活跃 `ViewportId` 调用 `request_repaint_of(id)`，防止副屏无鼠标悬停时波形冻结。

---

## 4. `egui` 高性能渲染与 Windows 工程规范

### 4.1 实时波形降采样与 `egui_plot` 边界接管
- **坐标系边界接管**：业务层维护完整 100k 点历史时间范围，每帧显式调用 `plot_ui.set_plot_bounds(...)` 控制视口范围，**禁用 `auto_bounds` 对抽稀子集的自动锁死**，确保随时可滚轮缩小查看完整历史。
- **Min-Max 桶抽稀与零分配复用**：当视口点数 $N > 2W$（$W$ 为像素宽度）时，按视口时间均分 $W$ 个桶输出 `(t_min, v_min)` 与 `(t_max, v_max)`，复用每通道预分配的 `Vec<PlotPoint>`；USB-TTL 16ms 合包导致的空桶直接连线保持波形连续；关闭默认的全点 `find_closest` Tooltip 遍历以降低 CPU 开销。
- **双游标（A/B）与多通道 Y 轴**：
  - 指针靠近游标热区时动态切换 `allow_drag(false)` 拦截画布平移，实现游标拖拽；游标读数**直接二分查找吸附原始采样缓冲**（非抽稀点）；实时跟随模式下游标锚定屏幕相对位置，$\Delta Y$ 归属当前选中的主通道。
  - M2 默认共享 Y 轴，并提供**每通道独立缩放/偏置归一化（Normalized Overlay）**开关，解决高低量程信号（如 `3.3V` 与 `50000` 计数）同屏无法观察的问题。

### 4.2 50,000 行终端渲染、中文字体与 IME
- **严禁使用 `TextEdit::multiline` 渲染接收区**：强制采用 `ScrollArea::show_rows` 固定行高虚拟列表（入队时按视图模式预折行）+ 增量关键字过滤索引 + **自定义跨行文本选区与 `Ctrl+C` 复制状态机**。
- **Windows 字体探测与乱码保护**：内置轻量英文等宽字体，运行时按回退链探测系统 CJK 字体（正确指定 `.ttc` 字体索引，不将 20MB 字体打包进 `.exe`）；检测到高密度乱码时替换或限制生僻 Unicode 光栅化，防止 `FontAtlas` 纹理频繁扩容。
- **IME 保护**：所有全局快捷键必须以 `!ctx.wants_keyboard_input()` 为前提；Hex 发送框采用“允许输入 + 纯词法校验红框提示并禁用发送按钮”，绝不在输入过程中篡改字符串打断 Windows 中文输入法 Preedit 组合态。

---

## 5. 真实硬件边界与容错清单

| 异常场景 | 处理策略 |
| :--- | :--- |
| **USB-TTL 热拔插断线** | `Connected` 状态下将 Windows 错误码 `AccessDenied(5)`、`GenFailure(31)`、`OperationAborted(995)`、`BadCommand(22)` 统一识别为物理断线；针对部分老旧驱动拔线后无限返回 0 字节超时的“假死句柄”，辅以 `ClearCommError` 探测与 `WM_DEVICECHANGE` 监听；重连支持按 VID/PID + 描述符自动匹配新 COM 号。 |
| **DTR/RTS 上电复位毛刺** | 配置模型支持连接前预设初始电平及硬件流控互斥逻辑：选择 `Hardware (RTS/CTS)` 时在 UI 层锁定禁用手动 RTS 控制。 |
| **波特率边界与非法输入** | 预设覆盖 `1200 ~ 3000000`；自定义输入强校验 `> 0`，捕获驱动 `InvalidInput / ERROR_INVALID_PARAMETER` 并提示硬件不支持。 |
| **波特率错误导致连续乱码** | 终端采用 `String::from_utf8_lossy` 安全渲染；协议解码器内部 `remainder_buf` 设有 **64KB 最大帧长保护**，超限强制清空重同步。 |
| **USB-TTL 默认 16ms 合包延迟** | 属于 Windows 驱动层（Latency Timer）物理特性，软件层如实记录到达时间戳，不伪造均匀采样间隔；文档提供驱动调优建议。 |
