<div align="center">

![BaudCraft Hero Banner](docs/assets/baudcraft-hero.jpg)

<p align="center">
  <img src="docs/assets/baudcraft-logo.png" alt="BaudCraft Logo" width="92" />
</p>

# BaudCraft（波特工匠）

**纯 Rust 打造的工业级串口调试、可信波形显示与协议故障溯源工作台**

![Rust](https://img.shields.io/badge/Rust-2024%20Edition-orange?logo=rust)
![Platform](https://img.shields.io/badge/Platform-Windows%20x64-0078D6?logo=windows)
![Release](https://img.shields.io/badge/Release-v0.3.0-00B4D8)
![Tests](https://img.shields.io/badge/Tests-251%20Passed-38B000)
![Clippy](https://img.shields.io/badge/Clippy-0%20Warnings-38B000)
![License](https://img.shields.io/badge/License-MIT%20%2F%20Apache--2.0-blue)

</div>

---

## 这是什么软件？

**BaudCraft（波特工匠）** 是一款从零使用 **Rust** 编写的原生 Windows 桌面硬件调试工作台——无浏览器内核套壳、单文件绿色运行、GPU 硬件加速。

在常规串口收发与曲线绘制之外，BaudCraft 的核心设计目标是回答现场调试中最常遇到的那个问题：

> **「设备出问题时，究竟是传感器/固件真的报了异常、链路发生了丢帧/误码，还是上位机解析字段配错了？」**

围绕 **「看见曲线异常 → 点击直达原始帧与校验结果 → 离线录制回放复查」** 的故障溯源闭环，BaudCraft 将原生异步串口收发、可信多通道波形显示器、二进制协议帧检视器与高精度离线回放引擎整合在同一工作台中。

---

## 实机界面预览（v0.3.0 · 真实 AutoLink v2.2.0 粮仓探杆案例）

> 下图展示内置的 [AutoLink v2.2.0](https://github.com/sun2006-xin/autoLink) + [Grainsilo-SmartProbe（粮仓探杆）](https://github.com/sun2006-xin/Grainsilo-SmartProbe) 真实线格式故障溯源演示：曲线自动在序号跳变处断开并标出 `⚠ -1 (#12→#14)` 与 `⚠ -1 (#23→#25)`；点击 `99.00%RH` 湿度突跳点，下方「协议帧检视」自动滚至 `#23` 亮出 `CRC16-Modbus(LE) 校验通过 (0x9FF6)`、完整原始字节与字段解码，同时一眼识别出紧随其后的 `#24` RS-485 链路误码坏帧（`✖ 校验错`）。

### 极简浅色模式（默认）
![BaudCraft v0.3.0 Light Minimalist UI](docs/assets/baudcraft-v03-light.png)

### 深邃工作室模式（一键同帧热切换）
![BaudCraft v0.3.0 Dark Studio UI](docs/assets/baudcraft-v03-dark.png)

---

## 核心功能

### 1. 可信多通道波形显示器（不是“伪示波器”）
- **明确时间基准**：横轴显式区分并标注 **`⏱ 设备采样时间`** 与 **`🖥 电脑接收时间`**，支持协议携带设备时间戳时自动切换基准，不再混淆采集时刻与接收时刻。
- **序号跳变丢帧断线标记**：支持按协议模数（如 `u8` 模 256，自动区分正常 `255 → 0` 回绕与真实丢包）检测序号跳变；发生丢帧时曲线**主动断开绝不伪造直线连接**，并在图上标出缺失帧数与前后序号（如 `⚠ -1 (#12→#14)`）。
- **100k 点保尖峰 Min-Max 渲染**：每通道最高保留 `100,000` 个高精度采样点（最多 64 通道），按像素列保留真实正负极值不抹平毛刺；支持「跟随最新」与自由拖拽/滚轮/框选回看全部历史。
- **归一化叠显与双游标测量**：一键将多量纲通道独立归一化至 `[0, 1]` 比对相位与超调；双游标 A/B 直接吸附**原始采样缓冲**读出精确 `A / B / ΔX / ΔY（真实物理量）/ 频率 f`；支持标准 RFC-4180 CSV 一键导出。

### 2. 曲线 ↔ 原始帧双向联动 & 离线录制回放
- **点击曲线直达原始帧**：左键单击波形上任意异常点，按 2D 屏幕距离精准吸附对应通道采样点，自动定位并展开该点的**原始字节 Hex、逐字段物理量与 CRC 计算对比**；在帧列表中点击任意帧同样在曲线上标出 `🎯 帧 #N` 靶标。
- **高精度录制与离线复盘**：支持将串口调试一键录制成带纳秒时间戳与方向的 **`.bcrec`** 结构化文件（同时兼容 `.bin` 原始字节流与 `.log` 文本日志），脱离硬件也能离线加载、**暂停 / 播放 / `0.25× ~ 10×` 倍速 / 拖拽时间轴（Seek） / 干净循环重播**。
- **开箱即用演示案例**：无需接入任何实体硬件，点击波形区或离线回放栏中的 **「▶ 粮仓探杆演示」**，即可直接体验完整 38 帧真实 AutoLink v2.2.0 协议帧的丢帧标记、湿度突跳溯源与 CRC 坏帧隔离。

### 3. 自定义二进制协议模板与流式解码
- **内置主流文本/二进制波形协议**：支持 `Raw 透传`（零拷贝零开销）、`FireWater CSV`（文本逗号分隔）与 `JustFloat`（小端 IEEE-754 `f32` + `00 00 80 7F` 帧尾），运行期随时热切换无需断开串口，底层代际过滤杜绝旧帧回灌。
- **通用自定义二进制协议模板**：内置界面模板编辑器与 JSON 导入/导出，可灵活配置帧头、固定/动态长度字段、大小端、8 种数据类型（`u8/i8/u16/i16/u32/i32/f32/f64`）、缩放/偏移/单位、条件匹配、语义角色（节点地址 / 消息类型 / 帧序号 / 设备时间戳 / 绑定波形通道）与校验算法（`Sum8` / `Xor8` / `CRC16-Modbus LE & BE` / `CRC16-CCITT`）。
- **内置真实模板**：开箱预置 **`AutoLink v2.2.0 粮仓探杆 (SHT31)`** 完整线格式模板，含 17 项协议功能码标签、SHT31 温湿度缩放与状态位解码；校验失败帧自动留痕进帧检视器且绝不污染波形曲线。

### 4. Windows 原生 `FILE_FLAG_OVERLAPPED` 零锁串口与虚拟终端
- **真正全双工并发读写**：Windows 底层基于 `windows-sys` 封装 `FILE_FLAG_OVERLAPPED` + `WaitForMultipleObjects` + `CancelIoEx`，彻底规避同步句柄读写互斥死锁；覆盖 `COM10`~`COM256`（`\\.\COMx`）、拔线错误识别、假死句柄探测及 `VID:PID + 序列号` 安全重连。
- **硬件防误复位**：打开串口时一次性将初始 `DTR / RTS` 写入 `DCB`，开启 `RTS/CTS` 硬件流控时自动锁定互斥手动 RTS。
- **50,000 行虚拟列表终端与 IME 安全**：接收区采用固定行高虚拟滚动、跨块 UTF-8/CRLF 无损拼接、增量关键字过滤、跨行拖选复制与 `FontAtlas` 乱码光栅化熔断；Hex 发送框采用只读词法校验绝不破坏中文输入法 Preedit；支持代际防残余定时发送（`1 ms ~ 24h`）。
- **原生双主题与多屏停靠**：Light Minimalist（默认）+ Dark Studio 一键同帧切换，Win32 `DwmSetWindowAttribute` 同步主窗口及所有独立分离视口标题栏；自适应响应式排版覆盖 900px 小窗至 4K 全屏，支持 `egui_dock` 自由拖拽分栏与三套视图预设（`纯串口` / `波形显示` / `全能分栏`）。

---

## 工程验证指标（v0.3.0 实测）

| 验证项 | 实测结果 |
| :--- | :--- |
| **自动化测试套件（`cargo test --workspace`）** | **251 passed, 0 failed** |
| **静态质量门禁（`cargo clippy --workspace --all-targets -- -D warnings`）** | **0 warnings, 0 errors** |
| **`.bcrec` 离线回放节奏精度（Release）** | `1.0×` 相对误差 **`0.26%`**、`2.0×` 相对误差 **`0.01%`**（均远优于 `< 2%`），波形采集时间轴与倍速完全解耦 |
| **100k 点含 50 处丢帧断线 Min-Max 渲染（Release）** | 1200px 视口连续 120 帧**零堆重分配**，**P50 = `0.82 ms` / P99 = `1.06 ms`** |
| **8 通道 × 10k 帧 `JustFloat` / 10k 帧 `AutoLink` 压测** | 非对齐跨包切分下 **`decode_errors == 0`、`waveform_dropped == 0`、`rx_dropped == 0`** |
| **20.8 MB 持续高吞吐压测（`m1_stress`）** | **`rx_dropped == 0`、`log_dropped == 0`**，磁盘 `.bin` 逐字节 100% 一致 |
| **Windows x64 独立分发包** | 原生纯 GUI 子系统（无黑框命令行），内嵌多分辨率透明图标，零外部 DLL 运行时依赖 |

---

## 快速开始

### 方式一：直接下载预编译版本
前往本仓库的 **[Releases](../../releases)** 页面下载最新版 `BaudCraft-v0.3.0-windows-x86_64.exe`，双击即可运行，无需安装任何运行库。

> 手边暂无串口硬件？打开软件后直接点击右侧的 **「▶ 体验『AutoLink 粮仓探杆』故障溯源演示」** 即可体验完整波形断线、异常点溯源与坏帧校验流程。

### 方式二：从源码编译运行

**环境要求**：Windows 10/11 + Rust Stable（MSVC 工具链，Rust 2024 Edition）。

```powershell
# 运行全工作区单元测试与压测
cargo test --workspace

# 运行 Release 模式诊断闭环与回放精度压测
cargo test --release -p baudcraft-transports --test m3_diagnostic_stress -- --nocapture

# 静态分析门禁
cargo clippy --workspace --all-targets -- -D warnings

# 构建并启动 Release 原生可执行程序
cargo build --release -p baudcraft-app
.\target\release\baudcraft-app.exe
```

---

## 工程结构

```text
BaudCraft/
├── crates/
│   ├── core/        # 领域模型、Trait 契约、虚拟终端、100k 波形与丢帧引擎、协议模板与帧历史仓库（零 GUI 依赖）
│   ├── protocols/   # FireWater / JustFloat / 通用二进制模板流式解码器与 const 查表 CRC 校验引擎（零外部依赖）
│   ├── transports/  # Win32 OVERLAPPED 异步串口、硬件指纹枚举、多线程会话引擎、.bcrec 录制与高精度 ReplayTransport
│   └── app/         # eframe 0.38 + egui_dock 0.23 + egui_plot 0.39 双主题工作台、波形显示器与协议帧检视器
└── docs/            # 架构文档与界面预览资源
```

## 开源许可

本项目采用 **MIT OR Apache-2.0** 双许可协议开源。
