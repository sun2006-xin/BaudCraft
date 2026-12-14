<div align="center">

![BaudCraft Hero Banner](docs/assets/baudcraft-hero.jpg)

<p align="center">
  <img src="docs/assets/baudcraft-logo.png" alt="BaudCraft Logo" width="92" />
</p>

# BaudCraft（波特工匠）

**纯 Rust 打造的工业级高性能串口与 60 FPS 多通道实时示波器调试工作台**

![Rust](https://img.shields.io/badge/Rust-2024%20Edition-orange?logo=rust)
![Platform](https://img.shields.io/badge/Platform-Windows%20x64-0078D6?logo=windows)
![Version](https://img.shields.io/badge/Release-v0.2.0%20(M2)-00B4D8)
![Tests](https://img.shields.io/badge/Tests-181%20Passed-38B000)
![Clippy](https://img.shields.io/badge/Clippy-0%20Warnings-38B000)

</div>

---

## 简介

**BaudCraft（波特工匠）** 是一款从零用 **Rust** 编写、无浏览器内核套壳、单文件分发的原生 GPU 加速硬件与信号调试桌面工作台。

项目坚持**不自欺、不吹牛的工业工程原则**：以稳定压倒一切的 **Win32 原生异步串口基石（M1）** 为底座，采用严格单向无环的 4-Crate 分层架构（`core` / `transports` / `protocols` / `app`），现已正式交付 **M2：极简浅色 / 深邃暗色双主题 + Win11 原生 DWM 标题栏同步 + 60 FPS 多通道实时波形示波器 + `FireWater` / `JustFloat` 运行期协议热切换**，下一步将平滑演进至多会话协同与自定义协议帧分析（M3）。

---

## 界面预览（v0.2.0 实机双主题截屏）

### 极简浅色模式（默认）
![BaudCraft v0.2.0 Light Minimalist UI](docs/assets/baudcraft-m2-light.png)

### 深邃工作室模式（一键热切换）
![BaudCraft v0.2.0 Dark Studio UI](docs/assets/baudcraft-m2-dark.png)

> 支持 **Light Minimalist（默认）** 与 **Dark Studio** 双主题一键同帧热切换，Win32 `DwmSetWindowAttribute` 原生同步主窗口及全部独立分离视口的标题栏颜色与边框（彻底根治 Win11 白底白字错色）；自适应响应式排版覆盖 900px 小窗、1280px（150% DPI）至 4K 全屏，零重叠零裁切；运行时动态探测 Windows 系统 CJK 字体，支持 `egui_dock` 自由拖拽分栏、3 套视图预设（`纯串口` / `示波器` / `全能分栏`）与独立副屏弹出。

---

## 核心特性（v0.2.0 · M1 + M2 全量交付）

### 1. 60 FPS 多通道实时示波器与双游标测量（M2）
- **100k 点环形波形引擎 + 零重分配 Min-Max 降采样**：每通道最高保留 `100,000` 个高精度采样点（最多 64 通道），按像素列执行保尖峰 Min-Max 抽稀（预分配 `2 * pixel_width + 2` 缓冲零每帧堆重分配），1200px 视口 8 通道 × 100k 点 Release 实测 **P99 = 3.38 ms**（远低于 16.6 ms 60 FPS 红线）。
- **完整视口接管与流畅历史回看**：禁用 `egui_plot` 默认自动缩放，支持「跟随最新」自动锁右缘（`1s / 5s / 10s / 30s / 全部`）与自由拖拽 / 滚轮缩放回看全部 100k 历史点，双击画布瞬时复位；独立相对时间原点归零保留完整亚毫秒级精度。
- **归一化叠显与原始物理量双游标 A/B**：一键将多量纲通道独立归一化至 `[0, 1]` 同屏比对相位；双游标 A/B 在 `8 px` 热区内自动拦截画布拖拽，直接吸附**原始采样缓冲**读出精确 `A / B / ΔX / ΔY（真实物理量）/ 频率 f`。
- **标准 RFC-4180 CSV 导出**：一键导出完整原始高精度波形缓冲，并附带显式状态栏成功/错误反馈。

### 2. 独立解码线程与运行期协议热切换（M2）
- **`Raw` 旁路零耦合**：`Raw` 模式下串口 Reader 零克隆、零通道开销；终端显示与波形解码完全解耦。
- **双主流流式协议内置**：
  - **`FireWaterCodec`**：兼容逗号分隔文本帧（支持可选 `prefix:`、跨包 `\r\n` 拆分），内置 `64 KiB` 残余上限、`NaN/Inf/|v|>1e12` 熔断与有界告警截断。
  - **`JustFloatCodec`**：兼容小端 IEEE-754 `f32` 数组 + 帧尾 `0x00 0x00 0x80 0x7F`（支持跨包任意位置拆分帧尾与 `0.0f32` 连续零字节重叠），乱码后 **2 帧内自动重同步且零 Y 轴污染**。
- **不断开串口即时热切换**：工具栏随时在 `Raw 透传` / `FireWater CSV` / `JustFloat 二进制` 间热切，底层代际过滤彻底杜绝旧协议积压帧回灌，并在底栏实时高亮监控 `解码错` 与 `波形丢帧`。

### 3. Windows 原生 `FILE_FLAG_OVERLAPPED` 零锁串口与直出落盘（M1）
- **零锁全双工并发读写**：Windows 底层基于 `windows-sys` 封装 `FILE_FLAG_OVERLAPPED` + `WaitForMultipleObjects` + `CancelIoEx`，毫秒级取消退出，覆盖 `COM10`~`COM256`（`\\.\COMx`）路径规范化、拔线错误识别及 `ClearCommError` 假死句柄探测。
- **硬件防误复位与指纹安全重连**：打开端口时一次性将 `initial_dtr` / `initial_rts` 写入 `DCB`；开启 `RTS/CTS` 硬件流控时自动锁定手动 RTS；一键重连按 `VID:PID + 序列号` 追踪迁移端口，绝不误连无关设备。
- **控制面/数据面隔离与直出落盘**：控制面状态永不丢弃；原始 `.bin` 与带时间戳 `.log` 直接从 Reader 侧分流异步写盘，不受 UI 背压影响；代际防残余定时发送（`1 ms ~ 24h`）停发即清。
- **50,000 行虚拟列表终端与 IME 安全输入**：`ScrollArea::show_rows` 虚拟滚动、跨块 UTF-8/CRLF 无损拼接、O(1) 增量关键字过滤、跨行拖选复制；Hex 发送框纯只读校验绝不破坏中文输入法 Preedit；内置 `FontAtlas` 乱码光栅化熔断保护。

---

## 工程验证指标（v0.2.0 实测）

| 验证项 | 结果 |
| :--- | :--- |
| **自动化测试套件（`cargo test --workspace`）** | **181 passed, 0 failed**（`app` 70 / `core` 41 / `protocols` 16 / `transports` 49 / `m1_stress` 2 / `m2_waveform_stress` 3） |
| **M2 8ch × 10k 帧 JustFloat 压测** | 360 KB 非对齐跨包切分，**`decode_errors == 0`、`waveform_dropped == 0`、`rx_dropped == 0`**，80,000 点逐点最大误差 `0.000e0` |
| **M2 8ch × 100k 点 Min-Max 降采样压测** | 1200px 视口连续 120 帧**零堆重分配**，Release 实测 **P50 = 1.70 ms / P99 = 3.38 ms**（远优于 `< 8 ms` 目标与 `16.6 ms` 60 FPS 红线） |
| **M2 82 KB 乱码 + 异常浮点重同步压测** | 注入 82 KB 乱码与 `NaN/±Inf/1e38` 恶意帧后**第 2 帧即恢复**，`y_bounds = [1.0, 4.0]` 零污染 |
| **M1 20.8 MB 持续高吞吐压测（`m1_stress`）** | 6.8s 完成，**`rx_dropped == 0`、`log_dropped == 0`**，磁盘 `.bin` 逐字节 100% 一致 |
| **静态分析与依赖红线** | `cargo clippy --workspace --all-targets -- -D warnings` **0 warnings**；全依赖树唯一 `egui v0.38.0`；`transports` 零运行期依赖 `protocols` |
| **原生 Release 独立可执行文件（Windows x64）** | 纯 GUI 子系统（`PE_SUBSYSTEM = 2`，无黑框命令行），内嵌多分辨率透明齿轮波形 `.ico` 图标，零外部 DLL 运行时依赖 |

---

## 快速开始

### 方式一：直接下载预编译版本
前往本仓库的 **[Releases](../../releases)** 页面下载最新版 `BaudCraft-v0.2.0-windows-x86_64.exe`，双击即可运行（无需安装任何运行库）。

### 方式二：从源码编译运行

**环境要求**：Windows 10/11 + Rust Stable（MSVC 工具链，2024 Edition）。

```powershell
# 运行全工作区单元测试与 M1/M2 高吞吐压测
cargo test --workspace

# 运行 Release 模式 M2 波形极限压测（查看真实 P50/P99 耗时）
cargo test --release -p baudcraft-transports --test m2_waveform_stress -- --nocapture

# 静态质量门禁（零告警）
cargo clippy --workspace --all-targets -- -D warnings

# 构建并启动 Release 原生可执行程序
cargo build --release -p baudcraft-app
.\target\release\baudcraft-app.exe
```

---

## 技术栈与架构分层

```text
BaudCraft/
├── crates/
│   ├── core/        # baudcraft-core: 领域模型、Trait 契约、IME 安全 Hex 校验、虚拟终端与 100k 波形 Min-Max 引擎（零外部依赖）
│   ├── protocols/   # baudcraft-protocols: 流式 FireWater / JustFloat 解码器（64 KiB 上限 + 异常值熔断，零外部依赖）
│   ├── transports/  # baudcraft-transports: Win32 OVERLAPPED 串口、设备指纹枚举、独立解码线程会话引擎、MockTransport
│   └── app/         # baudcraft-app: eframe 0.38 + egui_dock 0.23 + egui_plot 0.39 双主题工作台、Win11 DWM 同步与实时示波器
└── docs/            # 规划路线图、架构文档、设计规格书与 M1/M2 实现计划
```

---

## 迭代路线图

| 里程碑 | 范围 | 状态 |
| :--- | :--- | :--- |
| **M1（v0.1.0）** | 工业级串口收发基石、Win32 Overlapped 零锁 I/O、虚拟列表终端、硬件指纹安全重连、直出落盘 | ✅ **已完成并发布** |
| **M2（v0.2.0）** | 极简浅/深双主题 + Win11 DWM 标题栏同步、60 FPS 多通道实时示波器（`egui_plot` + Min-Max）、`FireWater`/`JustFloat` 热切换、双游标测频与 CSV 导出 | ✅ **已完成并发布** |
| **M3.1** | 多串口会话并行、快捷指令集预设（JSON/YAML）、`TCP` / `UDP` / `Replay` 录制回放传输层 | 🔜 **下一阶段** |
| **M3.2** | 自定义二进制帧解析器、CRC8/16/32 工具箱、Modbus RTU / AT 模板、FFT 频谱与边沿触发 | 📋 规划中 |

---

## 文档导航

- [项目规划与里程碑（docs/ROADMAP.md）](docs/ROADMAP.md)
- [系统架构与工程设计（docs/ARCHITECTURE.md）](docs/ARCHITECTURE.md)
- [正式设计规格书（docs/specs/2026-12-07-baudcraft-design.md）](docs/specs/2026-12-07-baudcraft-design.md)
- [M1 串口基石实现计划（docs/plans/2026-12-07-m1-serial-foundation.md）](docs/plans/2026-12-07-m1-serial-foundation.md)
- [M2 实时波形与双主题实现计划（docs/plans/2026-12-09-m2-waveform-and-dual-theme.md）](docs/plans/2026-12-09-m2-waveform-and-dual-theme.md)

## 开源许可

本项目采用 [Apache License 2.0](LICENSE)。
