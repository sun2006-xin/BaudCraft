<div align="center">

![BaudCraft Hero Banner](docs/assets/baudcraft-hero.jpg)

<p align="center">
  <img src="docs/assets/baudcraft-logo.png" alt="BaudCraft Logo" width="88" />
</p>

# BaudCraft（波特工匠）

**纯 Rust 打造的工业级高性能串口与信号调试上位机工作台**

![Rust](https://img.shields.io/badge/Rust-2024%20Edition-orange?logo=rust)
![Platform](https://img.shields.io/badge/Platform-Windows%20x64-0078D6?logo=windows)
![Version](https://img.shields.io/badge/Release-v0.1.1%20(M1)-00B4D8)
![Tests](https://img.shields.io/badge/Tests-103%20Passed-38B000)
![Clippy](https://img.shields.io/badge/Clippy-0%20Warnings-38B000)

</div>

---

## 简介

**BaudCraft（波特工匠）** 是一款从零用 **Rust** 编写、无浏览器内核套壳、单文件分发的原生 GPU 加速硬件调试软件。

项目坚持**不自欺、不吹牛的工业工程原则**：以稳定压倒一切的**高可靠串口调试（M1）**为基石，采用彻底解耦的 4-Crate 分层架构（`core` / `transports` / `protocols` / `app`），下一步将平滑演进为集成 **60 FPS 多通道实时波形示波器（M2）**、自定义二进制协议解析与多端口协同的**多功能硬件调试工作台（M3）**。

---

## 界面预览（v0.1.1 实机截屏）

![BaudCraft M1 Workbench UI](docs/assets/baudcraft-m1-ui.png)

> 工业暗黑视觉体系（`#141619` / `#1C1F24` + 示波青 `#00B4D8` + RX 翠绿 `#38B000` + TX 琥珀 `#FFB703`），运行时动态探测 Windows 系统 CJK 字体（不打包 20MB 大字体进 `.exe`），支持 `egui_dock` 自由拖拽分栏与独立副屏弹出。

---

## v0.1.0（M1 串口基石）已交付特性

### 1. Windows 原生 `FILE_FLAG_OVERLAPPED` 零锁串口引擎
- **彻底规避同步句柄死锁**：Windows 底层基于 `windows-sys` 封装 `FILE_FLAG_OVERLAPPED` + `WaitForMultipleObjects` + `CancelIoEx`，实现真正的全双工零锁并发读写、独立读写超时与毫秒级取消退出。
- **硬件防误复位与安全重连**：打开端口时一次性将 `initial_dtr` / `initial_rts` 写入 `DCB` 抑制上电复位毛刺；开启 `RTS/CTS` 硬件流控时自动锁定互斥手动 RTS；断线一键重连优先按 `VID:PID` + 序列号追踪迁移的 COM 口，**同芯片不同序列号严格防误连、绝不静默回退连接无关设备**。
- **真实硬件异常容错**：覆盖 `COM10`~`COM256`（`\\.\COMx`）路径规范化、拔线错误码精准识别（`AccessDenied(5)` / `GenFailure(31)` / `OperationAborted(995)` 等）以及连续 30 次空闲超时的 `ClearCommError` 假死句柄探测。

### 2. 控制面/数据面隔离与零丢包高吞吐管线
- **永不丢弃断线状态**：控制面状态通道与有界数据通道（`RxRaw = 4096`、`TxCmd = 256`）彻底分离，高负载满队时依然精准上报断线与错误，并显式统计 `rx_dropped` / `tx_dropped`。
- **Reader 直出串行化落盘**：原始 `.bin` 与带时间戳 `.log` 落盘直接从 Reader 侧分流给独立异步写盘线程，不受 UI 渲染背压影响。
- **代际防残余定时发送**：基于 `Condvar` + `SpinSleeper` 精修调度（支持 `1 ms ~ 24h` 周期），点击停止瞬间递增 `Generation ID` 立即作废队列残余帧，杜绝停止后继续向硬件吐出旧指令。

### 3. 50,000 行虚拟列表终端与 Windows IME 安全交互
- **零卡顿虚拟列表**：接收区严格采用 `ScrollArea::show_rows`（严禁 `TextEdit::multiline`），支持 50,000 行 / 10 MiB 环形上限、跨块 UTF-8 多字节与跨块 `\r\n` 无损流式组装、O(1) 零分配关键字增量过滤、跨行鼠标拖选与过滤视图一致的 `Ctrl+C` 复制。
- **IME 安全与乱码熔断**：Hex 发送框采用只读词法校验（红框精准标错、绝不中途篡改文本破坏中文输入法 Preedit 组合态）；内置 `FontAtlas` 乱码光栅化熔断保护，防止波特率错配产生海量生僻字拖垮 GPU 纹理。

---

## 工程验证指标（v0.1.1 实测）

| 验证项 | 结果 |
| :--- | :--- |
| **自动化测试套件（`cargo test --workspace`）** | **103 passed, 0 failed**（`core` 27 / `transports` 38 / `app` 36 / `m1_stress` 2） |
| **20.8 MB 持续高吞吐压测（`m1_stress`）** | 6.75s 完成，**`rx_dropped == 0`、`log_dropped == 0`**，磁盘 `.bin` 逐字节 100% 校验一致，终端严格受限于 50,000 行 / 10 MiB |
| **静态分析（`cargo clippy --workspace --all-targets -- -D warnings`）** | **0 warnings, 0 errors** |
| **原生 Release 独立可执行文件（Windows x64）** | `15.39 MB` 纯 GUI 子系统（无黑框命令行），内嵌多分辨率透明 `.ico` 图标，零外部 DLL 运行时依赖 |

---

## 快速开始

### 方式一：直接下载预编译版本
前往本仓库的 **[Releases](../../releases)** 页面下载最新版 `BaudCraft-v0.1.1-windows-x64.exe`，双击即可运行（无需安装运行库）。

### 方式二：从源码编译运行

**环境要求**：Windows 10/11 + Rust Stable（MSVC 工具链，2024 Edition）。

```powershell
# 运行全工作区单元测试与 20.8 MB 高吞吐压测
cargo test --workspace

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
│   ├── core/        # baudcraft-core: 领域模型、Trait 契约、IME 安全 Hex 校验、环形虚拟终端（零外部依赖）
│   ├── transports/  # baudcraft-transports: Win32 FILE_FLAG_OVERLAPPED 串口、设备枚举、多线程会话引擎、MockTransport
│   ├── protocols/   # baudcraft-protocols: 流式协议解码层（M2 接入 FireWater / JustFloat，M3 接入自定义帧 / Modbus）
│   └── app/         # baudcraft-app: eframe 0.38 + egui_dock 0.23 工业暗黑工作台、虚拟终端与多视口唤醒
└── docs/            # 规划路线图、架构文档、设计规格书与 M1 实现计划
```

---

## 迭代路线图

| 里程碑 | 范围 | 状态 |
| :--- | :--- | :--- |
| **M1（v0.1.0）** | 工业级串口收发基石、Win32 Overlapped 零锁 I/O、虚拟列表终端、硬件指纹安全重连、直出落盘 | ✅ **已完成并发布** |
| **M2** | 60 FPS 多通道实时波形示波器（`egui_plot` + Min-Max 抽稀）、`FireWater` / `JustFloat` 协议、双游标测频与 CSV 导出 | 🔜 **下一阶段** |
| **M3.1** | 多串口会话并行、快捷指令集预设（JSON/YAML）、`TCP` / `UDP` / `Replay` 录制回放传输层 | 📋 规划中 |
| **M3.2** | 自定义二进制帧解析器、CRC8/16/32 工具箱、Modbus RTU / AT 模板、FFT 频谱与边沿触发 | 📋 规划中 |

---

## 文档导航

- [项目规划与里程碑（docs/ROADMAP.md）](docs/ROADMAP.md)
- [系统架构与工程设计（docs/ARCHITECTURE.md）](docs/ARCHITECTURE.md)
- [正式设计规格书（docs/specs/2026-12-07-baudcraft-design.md）](docs/specs/2026-12-07-baudcraft-design.md)
- [M1 串口基石实现计划（docs/plans/2026-12-07-m1-serial-foundation.md）](docs/plans/2026-12-07-m1-serial-foundation.md)
