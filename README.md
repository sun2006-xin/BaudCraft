<div align="center">

![BaudCraft Hero Banner](docs/assets/baudcraft-hero.jpg)

<p align="center">
  <img src="docs/assets/baudcraft-logo.png" alt="BaudCraft Logo" width="92" />
</p>

# BaudCraft（波特工匠）

**纯 Rust 打造的工业级串口调试、可信波形显示与协议故障溯源工作台**

![Rust](https://img.shields.io/badge/Rust-2024%20Edition-orange?logo=rust)
![Platform](https://img.shields.io/badge/Platform-Windows%20x64-0078D6?logo=windows)
![Release](https://img.shields.io/badge/Release-v0.5.1-00B4D8)
![Tests](https://img.shields.io/badge/Tests-343%20Passed-38B000)
![Clippy](https://img.shields.io/badge/Clippy-0%20Warnings-38B000)
![License](https://img.shields.io/badge/License-Apache--2.0-blue)

</div>

---

## 这是什么软件？

**BaudCraft（波特工匠）** 是一款从零使用 **Rust** 编写的原生 Windows 桌面硬件调试工作台——无浏览器内核套壳、单文件绿色运行、GPU 硬件加速。

在常规串口收发与曲线绘制之外，BaudCraft 的核心设计目标是回答现场调试中最常遇到的那个问题：

> **「设备出问题时，究竟是传感器/固件真的报了异常、链路发生了丢帧/误码，还是上位机解析字段配错了？」**

围绕 **「看见曲线异常 → 点击直达原始帧与校验结果 → 离线录制回放复查」** 的故障溯源闭环，BaudCraft 将原生异步串口收发、可信多通道波形显示器、二进制协议帧检视器、高精度离线回放引擎与**交互式协议仿真器（模拟串口）**整合在同一工作台中。

顶部三种工作模式一键切换：**`串口实时`**（连接真实硬件） · **`仿真模拟`**（无硬件，按你自己的帧格式生成数据并注入故障） · **`离线回放`**（复查 `.bcrec` / `.log` / `.bin` 录制）。

---

## 实机界面预览（浅色极简 / 深邃工作室双模式）

> 顶部三种工作模式一键切换（`串口实时` / `仿真模拟` / `离线回放`），默认采用**「左边看、右边写」**分栏：左侧主视觉为「波形显示器 + 协议帧检视」，右侧上下均衡排布「收发终端 + 发送控制 / 模拟串口」，看波形与写报文互不挤占。

### 极简浅色模式（默认）
![BaudCraft Light Minimalist UI](docs/assets/baudcraft-v04-light.png)

### 深邃工作室模式（一键同帧热切换）
![BaudCraft Dark Studio UI](docs/assets/baudcraft-v04-dark.png)

---

## 核心功能

### 1. 可信多通道波形显示器（不是“伪示波器”）
- **明确时间基准**：横轴显式区分并标注 **`⏱ 设备采样时间`** 与 **`🖥 电脑接收时间`**，支持协议携带设备时间戳时自动切换基准，不再混淆采集时刻与接收时刻。
- **序号跳变丢帧断线标记**：支持按协议模数（如 `u8` 模 256，自动区分正常 `255 → 0` 回绕与真实丢包）检测序号跳变；发生丢帧时曲线**主动断开绝不伪造直线连接**，并在图上标出缺失帧数与前后序号（如 `⚠ -1 (#12→#14)`）。
- **100k 点保尖峰 Min-Max 渲染**：每通道最高保留 `100,000` 个高精度采样点（最多 64 通道），按像素列保留真实正负极值不抹平毛刺；支持「跟随最新」与自由拖拽/滚轮/框选回看全部历史。
- **归一化叠显与双游标测量**：一键将多量纲通道独立归一化至 `[0, 1]` 比对相位与超调；双游标 A/B 直接吸附**原始采样缓冲**读出精确 `A / B / ΔX / ΔY（真实物理量）/ 频率 f`；支持标准 RFC-4180 CSV 一键导出。

### 2. 曲线 ↔ 原始帧双向联动 & 离线录制回放
- **点击曲线直达原始帧**：左键单击波形上任意异常点，按 2D 屏幕距离精准吸附对应通道采样点，自动定位并展开该点的**原始字节 Hex、逐字段物理量与 CRC 计算对比**；在帧列表中点击任意帧同样在曲线上标出 `🎯 帧 #N` 靶标。
- **高精度录制、数据源留痕与离线复盘**：支持将串口调试一键录制成带纳秒时间戳、方向与**数据来源标记（`真实串口` vs `仿真模拟`）**的 **`.bcrec`** 结构化文件（完全向后兼容旧录制、`.bin` 原始字节流与 `.log` 文本日志），脱离硬件也能离线加载、**暂停 / 播放 / `0.25× ~ 10×` 倍速 / 拖拽时间轴（Seek） / 干净循环重播**。

### 3. 交互式协议仿真器（模拟串口）、双向虚拟下位机与故障注入
- **渐进式操作与双模式手动注入**：面板置顶紧凑运行栏与**手动模拟下位机 RX 注入（`文本/CSV | HEX` 双模式 + 可选行尾）**，FireWater/AT 文本与二进制 Hex 均可 2 秒上手；进阶配置折叠收纳，清爽不臃肿。
- **8 种确定性信号源 + 固定种子可复现**：支持 `固定值 / 正弦波 / 方波 / 三角波 / 锯齿波 / 阶跃 / 斜坡 / 随机噪声`（零依赖 `SplitMix64` 固定 `u64` 随机种子）、相位偏移与发送帧数上限（如精确发 50 帧自动停），保证同一套测试可逐字节复现。
- **发送前即可核对**：对称编码器实时生成**线缆字节 Hex 与校验码预览**（与解码器同一套 CRC 查表实现），越界钳位、受保护帧头/长度字段等问题以警告形式直接提示——在烧录固件之前就能确认模板和帧格式配置是否正确。
- **全谱系通信故障注入**：单帧或连续流中一键注入 **`跳序号（模拟丢帧）`**、**`破坏校验`**、**`前置噪声`**、**`截断残帧`**、**`拆包半包发送`**、**`粘包合并`**、**`重复帧`**、**`CRC 合法的数据突跳`**（清晰区分设备真实异常与链路误码）以及 **`模拟断线`**；连续仿真运行中调参**下一帧立即生效**。
- **轻量双向应答规则（虚拟下位机）与场景共享**：支持配置事件驱动的 `TX → RX` 匹配应答规则（`文本包含 / 文本精确 / Hex 前缀` → 延迟 `N ms` 返回固定文本、固定 Hex 或**当前协议模板实时编码帧**），在硬件固件未就绪前即可完成上下位机联调；完整仿真配置可一键保存/加载为 **`.bcsim.json`** 场景文件。
- **真实链路、零捷径**：模拟数据经 `VirtualSimTransport` 进入与真实串口**完全相同**的会话引擎 → 解码器 → 终端 / 波形显示器 / 帧检视器 / `.bcrec` 录制器，支持 `TX→RX 环回` 自测。

### 4. 自定义二进制协议模板与流式解码
- **内置主流文本/二进制波形协议**：支持 `Raw 透传`（零拷贝零开销）、`FireWater CSV`（支持纯逗号数值、`temp=25.6, humi=68.2` 键值对自动命名通道，且对混发普通 `printf` 文本日志友好过滤不误报解码错）与 `JustFloat`（小端 IEEE-754 `f32` + `00 00 80 7F` 帧尾），运行期随时热切换无需断开串口，底层代际过滤杜绝旧帧回灌。
- **通用自定义二进制协议模板**：内置界面模板编辑器（含缩放 `×`、偏置 `+`、单位、条件匹配）与 JSON 导入/导出，支持帧头、定长/可变长字段（含 `LEN = 总帧长` 与 `LEN = 负载 + CRC`）、大小端、8 种数据类型、固定通道槽位映射（多消息条件帧绝不串通道、图例自带单位）、非绘图控制帧序号续接及设备复位时间基准续接（复位归零绝不卡成竖墙）。
- **外部示例库（按需导入，不编译进程序）**：仓库 [`examples/`](examples/) 提供多个即用外部模板与仿真场景——含真实项目线格式模板 [`autolink-v2.2-grainsilo.template.json`](examples/autolink-v2.2-grainsilo.template.json)、三通道 PID 文本场景 [`firewater-pid.bcsim.json`](examples/firewater-pid.bcsim.json) 以及带双向应答与故障配置的 [`generic-sensor-faults.bcsim.json`](examples/generic-sensor-faults.bcsim.json)；软件本体仅内置一个中性的通用二进制示例模板。校验失败帧自动留痕进帧检视器且绝不污染波形曲线。

### 5. Windows 原生 `FILE_FLAG_OVERLAPPED` 零锁串口、快捷指令库与配置持久化
- **真正全双工并发读写**：Windows 底层基于 `windows-sys` 封装 `FILE_FLAG_OVERLAPPED` + `WaitForMultipleObjects` + `CancelIoEx`，彻底规避同步句柄读写互斥死锁；覆盖 `COM10`~`COM256`（`\\.\COMx`）、清晰中文参数标签（`8位 / 无校验·奇校验·偶校验 / 1停 / 流控`）、拔线错误识别、假死句柄探测及 `VID:PID + 序列号` 安全重连。
- **硬件防误复位**：打开串口时一次性将初始 `DTR / RTS` 写入 `DCB`，开启 `RTS/CTS` 硬件流控时自动锁定互斥手动 RTS。
- **50,000 行虚拟列表终端、快捷指令库与校验追加**：接收区采用固定行高虚拟滚动与横向滚动（长 HEX 帧不裁切）、本地时区墙钟时间戳、**无损保留 `0x0D/0x0A` 的二进制 HEX 视图**、ASCII/HEX 双模式过滤（支持 `AA55` 与 `AA 55`）与跨行拖选复制；发送区采用 IME 安全只读 Hex 校验，切换 HEX 自动关闭 `\r\n` 尾缀防破坏 Modbus/二进制帧，内置**分组快捷指令库**、**Hex 一键追加校验码（`CRC16-Modbus LE/BE` / `CCITT` / `Sum8` / `Xor8`）**、带模式记忆的发送历史与代际防残余定时发送（`1 ms ~ 24h`）。
- **原子级配置持久化 & 「左边看、右边写」双主题工作台**：自动原子保存与恢复波特率、串口参数、主题、布局预设、当前协议与自定义模板、发送历史及快捷指令库（支持便携同级 `baudcraft-settings.json` 与 `%APPDATA%\BaudCraft\settings.json`，损坏文件优雅回退绝不崩溃）；默认左看右写分栏配合 Light Minimalist / Dark Studio 双主题与 Win32 `DwmSetWindowAttribute` 原生标题栏同步。

---

## 工程验证指标（v0.5.1 实测）

| 验证项 | 实测结果 |
| :--- | :--- |
| **自动化测试套件（`cargo test --workspace`）** | **343 passed, 0 failed** |
| **静态质量门禁（`cargo clippy --workspace --all-targets -- -D warnings`）** | **0 warnings, 0 errors** |
| **`.bcrec` 离线回放节奏精度（Release）** | `1.0×` / `2.0×` 倍速误差均远优于 `< 2%`，支持 `Serial` / `Simulator` 数据来源留痕与旧版兼容 |
| **100k 点含 50 处丢帧断线 Min-Max 渲染（Release）** | 1200px 视口连续 120 帧**零堆重分配**，**P50 = `0.80 ms` / P99 = `0.98 ms`** |
| **8 通道 × 10k 帧 `JustFloat` / 10k 帧自定义模板压测** | 非对齐跨包切分下 **`decode_errors == 0`、`waveform_dropped == 0`、`rx_dropped == 0`** |
| **编码器 ↔ 解码器对称性** | 定长/长度字段、大小端、全部校验算法、条件字段与序号回绕均通过编码→解码往返测试 |
| **20.8 MB 持续高吞吐压测（`m1_stress`）** | **`rx_dropped == 0`、`log_dropped == 0`**，磁盘 `.bin` 逐字节 100% 一致 |
| **Windows x64 独立分发包** | 原生纯 GUI 子系统（无黑框命令行），内嵌多分辨率透明图标，零外部 DLL 运行时依赖 |

---

## 快速开始

### 方式一：直接下载预编译版本
前往本仓库的 **[Releases](../../releases)** 页面下载最新版 `BaudCraft-v0.5.1-windows-x86_64.exe`，双击即可运行，无需安装任何运行库。

> 手边暂无串口硬件？点击顶部 **「仿真模拟」**（或波形显示器空白处的 **「打开模拟串口」**），选择「自定义协议模板」后点 **「启动连续仿真」**，即可体验波形断线标记、异常点溯源与坏帧校验流程。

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
│   ├── protocols/   # FireWater / JustFloat / 通用二进制模板流式解码器、对称帧编码器与故障注入、const 查表 CRC 校验引擎（零外部依赖）
│   ├── transports/  # Win32 OVERLAPPED 异步串口、硬件指纹枚举、多线程会话引擎、.bcrec 录制、高精度 ReplayTransport 与虚拟模拟串口
│   └── app/         # eframe 0.38 + egui_dock 0.23 + egui_plot 0.39 双主题工作台、波形显示器、协议帧检视器与模拟串口面板
├── examples/        # 外部协议模板示例（按需导入，不编译进程序）
└── docs/            # 架构文档与界面预览资源
```

## 开源许可

本项目采用 [Apache-2.0](LICENSE) 开源许可协议。
