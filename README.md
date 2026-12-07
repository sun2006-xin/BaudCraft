# BaudCraft（波特工匠）

**一款基于 Rust 构建的高性能、可扩展多功能硬件调试上位机。**

BaudCraft 以**工程级高可靠串口调试**为基石，内置低延迟**实时多通道波形示波器**，并通过解耦的传输层与协议层架构，逐步演进为支持自定义帧解析、多端口协同与多种硬件接口的通用调试工作台。

---

## 核心设计理念

1. **纯 Rust 原生体验，拒绝臃肿**：基于 `eframe`（`egui`）+ `egui_plot` + `egui_dock` 构建原生 GPU 加速桌面应用，无浏览器内核套壳，单文件分发、冷启动快、内存占用低。
2. **不自欺的工程边界**：
   - **I/O 与渲染严格解耦**：串口收发运行在独立 OS 线程，通过有界通道与 UI 交互，任何高负载或串口阻塞都不会卡死界面。
   - **有界内存与显式背压**：终端历史与波形通道均采用固定容量环形缓冲，超出内存上限支持异步落盘；队列满时在状态栏显式统计 `Dropped` 计数，绝不静默丢数据或无限吃内存。
   - **真实硬件容错**：针对 Windows USB-TTL 驱动断线、粘包半包、波特率错乱导致的乱码与非法 UTF-8 字节流提供状态机级防护。
3. **从串口助手平滑演进为通用上位机**：
   - **传输层（`Transport`）**：一期聚焦串口（UART），后续可扩展 TCP/UDP、USB-HID、CAN 与本地文件回放。
   - **协议层（`ProtocolCodec`）**：内置 Raw（ASCII/Hex）、VOFA+ 兼容波形协议（`FireWater` / `JustFloat`），后续支持自定义帧头/CRC 校验、Modbus RTU 与 AT 指令集。

---

## 技术栈

| 模块 | 选型 | 说明 |
| :--- | :--- | :--- |
| **语言** | Rust（2024 Edition） | 内存安全、零成本抽象、无 GC 抖动 |
| **GUI 框架** | `eframe` / `egui` | 原生 GPU 加速即时模式 GUI，单 `.exe` 分发 |
| **工作区布局** | `egui_dock` | 可拖拽分栏、多标签、独立弹出副屏 |
| **波形绘制** | `egui_plot` | 硬件加速缩放/拖拽/双游标 + Min-Max 像素抽稀 |
| **串口驱动** | `serialport` | 跨平台串口枚举与独立线程短超时读写 |
| **线程通信** | `crossbeam-channel` | 有界零锁/低开销消息与字节块传递 |

---

## 仓库文档导航

- [项目规划与里程碑（ROADMAP.md）](docs/ROADMAP.md)
- [系统架构与工程设计（ARCHITECTURE.md）](docs/ARCHITECTURE.md)
- [正式设计规格书（2026-12-07-baudcraft-design.md）](docs/specs/2026-12-07-baudcraft-design.md)

---

## 开发环境前置要求（Windows）

- **Rust 工具链**：通过 [rustup](https://rustup.rs/) 安装最新 Stable 版（含 `rustc`、`cargo` 及 MSVC 构建工具链）。
- **Git 与 GitHub CLI**：已安装 `git` 与 `gh`（用于版本控制与私有仓库管理）。
