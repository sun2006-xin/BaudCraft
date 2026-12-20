# BaudCraft v0.5.0 日常主力体验升级与通用协议仿真完善计划

> **面向 AI 代理的工作者：** 必需子技能：使用 `subagent-driven-development`（子代理驱动，每任务独立实现 + 独立严格审查 + 全分支终审）逐任务实现此计划。步骤使用复选框（`- [ ]`）语法跟踪进度。

**目标：** 先把 BaudCraft 补齐为真正顺手的**日常主力串口调试工具**（自动持久化配置、激活快捷指令库、发送区一键追加 CRC），再吸收 GPT 审查中 ROI 最高的建议，把 `v0.4.0` 已有的模拟串口升级为**确定性可复现、支持双向应答与完整链路故障注入的通用协议仿真实验台**，同时坚决拒绝过度设计。

**架构：** 严守现有四层 Crate 单向依赖（`core` ← `protocols` / `transports` ← `app`）。配置持久化采用原子临时文件替换（`settings.rs`）；快捷指令复用 `baudcraft-core::macros` 已有的 1,697 行模型；数据源溯源通过 `DataSource` 枚举贯穿 `SessionEngine` 与 `.bcrec` JSONL（完全向后兼容旧文件）；信号扩展、确定性 PRNG 与新增故障模式留在零外部依赖的 `protocols`；事件驱动 TX→RX 应答规则与延迟派发留在 `transports::simulator`；`app` 仅做渐进式 UI 编排与 `.bcsim.json` 场景读写。

**技术栈：** Rust 2024 Edition, `eframe 0.38`, `egui 0.38`, `egui_dock 0.23`, `egui_plot 0.39`, `serde` / `serde_json`, `crossbeam-channel`, `spin_sleep`, `windows-sys`。

**规格依据：** 本计划内嵌下方的「产品定位审计与取舍矩阵」（对照 GPT 基于 v0.3.0 的审查建议与当前 v0.4.0 真实代码现状逐项裁决）。

---

## 产品定位审计：现在是一个好用的串口调试软件吗？

### 一、先说大实话：v0.4.0 强在哪、痛在哪？

| 维度 | 当前 v0.4.0 现状 | 结论 |
| :--- | :--- | :--- |
| **底层可靠性** | Win32 `FILE_FLAG_OVERLAPPED` 零锁全双工、50k 虚拟列表终端、IME 安全校验、292 项自动化测试、0 Clippy 告警 | **已远超绝大多数开源串口助手，必须保留** |
| **核心差异化** | 可信波形显示器（设备时间 vs 电脑时间 + 序号丢帧断线 + 曲线↔原始帧双向联动）、自定义二进制模板 + CRC 检视、`.bcrec` 离线回放、交互式模拟串口 | **核心护城河，完全契合嵌入式排障痛点，必须保留** |
| **日常主力顺手度（最大短板 #1）** | **零配置持久化**：每次重启，波特率、主题、布局、协议、自定义模板、发送历史全部清零 | **严重伤日常体验——必须优先补齐！** |
| **日常主力顺手度（最大短板 #2）** | **`crates/core/src/macros.rs` 已写好 1,697 行完整快捷指令库，但 UI 一行没接！**日常调试 AT / Modbus / 电机指令只能反复手打；Hex 发送也不支持一键附带 CRC16/Sum8 | **高频刚需且核心已就绪——必须激活！** |
| **交互与布局痛点（实机反馈 #3）** | ① 默认「全能分栏」左右颠倒且左侧终端占 68% 把发送/模拟串口挤压在左下角，既不方便看波形也不方便写报文；② 工具栏校验位直接写英文 `None / Odd / Even`，用户完全看不懂那就是校验位；③ 已在仿真模式下，波形空态仍显示「打开模拟串口」 | **核心人机体验缺陷——必须立即重构！** |
| **工业留证完整性（短板 #4）** | `.bcrec` 录制与状态栏未显式写入数据来源（`真实串口` vs `仿真模拟`），归档复查时难辨真假数据 | **改动极小、工程价值高——必须补齐！** |

### 二、对照 GPT 审查建议的逐项裁决（去伪存真）

> 注：GPT 审阅的是 GitHub 公开的 `v0.3.0`；`v0.4.0` 已经落地了其中约 60% 的底座能力。

| GPT 建议项 | v0.4.0 现状 | 本轮裁决 | 理由（第一性原理 & YAGNI） |
| :--- | :--- | :--- | :--- |
| 移除内置粮仓探杆、独立到 `examples/` | **✅ 已完成** | 保留现状，扩充 `examples/` | 已经完全解耦，软件本体零个人项目绑定 |
| 顶部三模式（串口 / 仿真 / 回放）共享解析链路 | **✅ 已完成** | 保留现状 | 已通过 `VirtualSimTransport` → `SessionEngine` 贯通 |
| 自定义二进制帧构造 + 实时 Hex/CRC 预览 | **✅ 已完成** | 保留并增强 | 已在 `frame_encoder.rs` 与 `simulator_panel.rs` 实现 |
| 手动 **Text/CSV + HEX** 双模式 RX 注入 | 仅有 HEX 注入 | **✅ 纳入（Task 5）** | FireWater / AT 文本用户最顺手的 2 秒上手入口 |
| 扩展信号（三角/锯齿/斜坡/固定种子噪声）+ 帧数上限 | 已有固定/正弦/方波/阶跃 | **✅ 纳入（Task 3）** | 纯函数零依赖实现，固定 `u64` 种子保证可复现 |
| 扩展故障（粘包/重复帧/合法CRC突变/模拟断线） | 已有跳序号/坏CRC/噪声/截断/拆包 | **✅ 纳入（Task 3）** | 特别是「合法 CRC 数值突变 vs 坏 CRC 误码」直击排障核心 |
| 轻量双向应答规则（TX 匹配 → 延迟回复 RX） | 仅有 TX→RX 环回 | **✅ 纳入（Task 4 & 5）** | 让模拟串口从“发数器”升级为“虚拟下位机”，提前联调协议 |
| 仿真场景保存/导入（`.bcsim.json`）+ 外部示例库 | 仅支持模板 JSON 导入导出 | **✅ 纳入（Task 5）** | 团队复现同一套故障测试场景的关键闭环 |
| 数据来源标记（`Serial` / `Simulator` / `Replay`） | 未写入 `.bcrec` | **✅ 纳入（Task 1）** | 工业排障严禁混淆实测数据与仿真数据 |
| 自定义数学表达式解析器 / 脚本语言 VM | 无 | **❌ 明确不做** | 复杂度高、排错成本大，8 种标准波形足够覆盖 99% 场景 |
| 多节点 RS-485 复杂状态机编辑器 | 无 | **❌ 明确不做** | 容易把串口助手做成臃肿的仿真 IDE，背离轻量定位 |
| 内核级虚拟 COM 驱动（替代 com0com） | 无 | **❌ 明确不做** | 破坏绿色单文件免安装属性，且不宣称替代电气层测试 |

---

## 全局约束

- **依赖 DAG 铁律**：`Cargo.lock` 必须保持唯一 `egui 0.38.0`；`baudcraft-protocols` 保持零外部依赖（仅依赖 `baudcraft-core`）；`baudcraft-transports` `[dependencies]` 严禁依赖 `baudcraft-protocols`（仅允许 `[dev-dependencies]`）。
- **零个人项目冗余**：二进制内严禁硬编码 GrainSilo / AutoLink 业务数据；外部示例统一放在 `examples/` 目录按需加载。
- **术语与主题规范**：用户可见界面与 README 严禁出现 `"示波器"`（统一用 `"波形显示器"` / `"波形显示"`）；除 `crates/app/src/theme.rs` 外严禁硬编码 `Color32::from_rgb` / `from_rgba`。
- **生产代码安全底线**：非测试代码严禁 `unwrap()`、`expect()`（保留现有线程 spawn 的明确策略外优先返回 `Result`）、`panic!()`、`unreachable!()` 及 `let _ =` 静默吞错。
- **egui 0.38 布局规范**：严禁在 `ui.horizontal_wrapped` 内嵌套 `ui.horizontal` 或 `Frame::show(Extend)`；所有新增 UI 必须通过 Light/Dark 双主题及 900/1280/1600/1920px `screen_rect` 零重叠零裁剪回归测试。
- **IME 安全**：所有 Hex 与规则输入框采用只读校验，绝不原地改写用户正在输入的字符串。

---

## 审查重点（Review Focus）

1. **损坏或半写入的本地配置文件导致启动崩溃**：用户强制断电或手动改坏 `baudcraft-settings.json` 时，软件必须优雅回退默认配置并在状态栏给出清晰警告（绝不能 panic 或覆盖坏文件前不留备份/提示），写入必须走 `temp -> flush -> rename` 原子替换。→ 由 **Task 1** 测试钉死。
2. **快捷指令 / 校验追加破坏中文输入法或发送非法字节**：Hex 模式输入奇数 nibble 或含中文输入法预编辑字符时点击发送或附加 CRC，必须阻止发送并原地保留输入框内容，给出精确错误位置。→ 由 **Task 2** 测试钉死。
3. **固定种子噪声与故障序列在不同运行间漂移或跨会话残留**：相同 `seed` + 相同配置连续运行两次必须产生逐字节一致的帧流；停止仿真或切换协议/模式后，延迟应答队列与粘包缓存必须立即清空，绝不允许旧响应回灌新会话。→ 由 **Task 3 & Task 4** 测试钉死。
4. **双向应答规则触发无限回环风暴**：当用户同时开启 `TX→RX 环回` 与应答规则，或高频定时发送命中带延迟的应答规则时，延迟应答队列必须有严格上限（防 OOM），且规则仅响应来自 `SimWriter::write_all` 的上位机 TX（绝不递归响应 RX），并在 `shutdown()` / `cancel()` 时毫秒级退出不阻塞关闭。→ 由 **Task 4** 测试钉死。
5. **`.bcrec` 源标记向后兼容性 & 场景文件恶意/超大 JSON 防护**：旧版无 `source` 字段的 `.bcrec` 文件必须无损加载（默认 `None`/未知）；导入超过大小上限或格式非法的 `.bcsim.json` 场景文件必须拒绝并保留当前运行状态不闪退。→ 由 **Task 1 & Task 5** 测试钉死。

---

## 文件结构规划

| 文件 | 变更 | 职责 |
| :--- | :--- | :--- |
| `crates/core/src/types.rs` | 修改 | 新增 `DataSource` 枚举（`Serial` / `Simulator` / `Replay`）并导出 |
| `crates/core/src/template.rs` | 修改 | `ReplayRecord` 增加可选 `source: Option<DataSource>`（后向兼容） |
| `crates/transports/src/session.rs` & `replay.rs` | 修改 | `.bcrec` 写入可选 `"src"` 字段，`load_replay_records` 解析旧/新格式并保留来源元数据 |
| `crates/app/src/settings.rs` | 新建 | 轻量级工作区配置结构体、跨平台配置路径解析、原子保存与容错加载 |
| `crates/app/src/ui/send_panel.rs` | 修改 | 集成 `MacroLibrary` 快捷指令栏（分组/一键发送/增删/导入导出）与发送区一键追加校验（CRC16-Modbus LE/BE, Sum8, Xor8） |
| `crates/protocols/src/frame_encoder.rs` | 修改 | 扩展 `SignalWaveform` 数学/确定性 `SplitMix64` PRNG、`FaultInjection` 新增 `CoalesceSticky` / `DuplicateFrame` / `DataSpike` |
| `crates/transports/src/simulator.rs` | 修改 | 新增 `SimResponderRule`、`SimResponderMatch`、`SimResponderReply`、有界延迟应答调度器、`trigger_disconnect()` 模拟断线 |
| `crates/app/src/ui/simulator_panel.rs` | 修改 | 渐进式披露布局、手动 `文本/CSV \| HEX` RX 注入、8 种波形 + 种子 + 帧数上限、新增 4 类故障按钮、双向应答规则表、`.bcsim.json` 场景导入导出 |
| `crates/app/src/app.rs` & `status_bar.rs` | 修改 | 串联配置自动加载/保存、快捷指令发送、应答规则下发、数据源状态提示与回放源标识 |
| `examples/` | 扩充 | 保持 `autolink-v2.2-grainsilo.template.json`，新增 `firewater-pid.bcsim.json` 与 `generic-sensor-faults.bcsim.json` |

---

## 分阶段实现任务

### 任务 1：工作区配置原子持久化与数据源溯源（`DataSource`）

**文件：**
- 修改：`crates/core/src/types.rs`、`crates/core/src/template.rs`、`crates/core/src/lib.rs`
- 修改：`crates/transports/src/session.rs`、`crates/transports/src/replay.rs`
- 创建：`crates/app/src/settings.rs`
- 修改：`crates/app/src/main.rs`、`crates/app/src/app.rs`、`crates/app/src/ui/status_bar.rs`

- [ ] **步骤 1：编写失败的测试（`DataSource` 兼容解析 + 配置原子持久化与损坏回退）**
  - 在 `crates/transports/src/replay.rs` 新增 `test_bcrec_source_provenance_roundtrip_and_legacy_compat`：验证带 `"src":"simulator"` / `"src":"serial"` 的 `.bcrec` 能正确还原 `ReplayRecord.source`，且不含 `"src"` 字段的旧版 `.bcrec` 仍解析成功（`source == None`）。
  - 在 `crates/app/src/settings.rs` 新增：
    - `test_settings_atomic_save_and_reload_roundtrip`（波特率、主题、布局、协议、自定义模板、发送历史、快捷指令库完整往返）；
    - `test_settings_corrupt_or_oversized_file_falls_back_with_warning`（损坏 JSON 与超 `4 MiB` 文件返回默认值 + 明确警告，不 panic）。

- [ ] **步骤 2：运行测试验证失败**
  - 运行：`cargo test -p baudcraft-core -p baudcraft-transports -p baudcraft-app settings bcrec_source`
  - 预期：FAIL（类型与模块尚未定义）。

- [ ] **步骤 3：实现 `DataSource`、`.bcrec` 来源字段与 `AppSettings` 原子读写**
  - `crates/core/src/types.rs` 定义 `#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)] #[serde(rename_all = "snake_case")] pub enum DataSource { Serial, Simulator, Replay }`，并在 `ReplayRecord` 中加入 `#[serde(default)] pub source: Option<DataSource>`。
  - `crates/transports/src/session.rs`：`LogSinkConfig::StructuredRec` / 会话写入 `.bcrec` 时附带来源字段 `"src":"serial"` 或 `"src":"simulator"`（通过 `SessionEngine` 传入 `DataSource`，默认 `Serial` 保持既有签名兼容）。
  - `crates/app/src/settings.rs` 实现 `AppSettings`（含 `schema_version = 1`、串口配置、主题、预设、协议、模板、终端/发送状态、发送历史、`MacroLibrary`），`default_settings_path()` 优先读取可执行文件同级 `baudcraft-settings.json`（若存在则便携模式），否则写入 `%APPDATA%\BaudCraft\settings.json`；写入采用同目录 `.tmp` + `sync_all()` + 替换策略，退出时及关键变更时保存。
  - 在 `BaudCraftApp::new` 加载配置（损坏时在 `status_state.notice` 提示警告），在 `on_exit` / `Drop` 保存配置；回放加载带 `source == Some(DataSource::Simulator)` 的 `.bcrec` 时在状态栏显示 `仿真录制回放` 标识。

- [ ] **步骤 4：运行测试与静态检查验证通过**
  - 运行：`cargo fmt --all -- --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace`
  - 预期：全部 PASS，0 warnings。

- [ ] **步骤 5：Commit**
  - `git commit -m "feat(app,transports): add atomic workspace settings persistence and DataSource .bcrec provenance"`

---

### 任务 2：人机布局重排（「左边看、右边写」）、中文校验位标签、快捷指令库与发送区校验追加

**文件：**
- 修改：`crates/app/src/app.rs`（`build_dock_preset` 左右互换与比例重配）
- 修改：`crates/app/src/ui/toolbar.rs`（串口校验位中文化：`无校验` / `奇校验` / `偶校验` + 清晰悬浮说明）
- 修改：`crates/app/src/ui/oscilloscope_panel.rs`（已在仿真模式下空态按钮改为直接触发仿真/发帧，不再误导提示「打开模拟串口」）
- 修改：`crates/app/src/ui/send_panel.rs`（集成 `MacroLibrary` 快捷指令栏与 Hex 发送一键追加校验码）

- [ ] **步骤 1：编写失败的测试（左右布局比例、中文校验位、快捷指令发送 + 校验码追加 + IME 安全 + 双主题无裁剪）**
  - 在 `crates/app/src/app.rs` 更新并断言 `WorkspacePreset::Workbench` 布局：**左侧 58%** 为「上 `波形显示器 (62%)` + 下 `协议帧检视 (38%)`」，**右侧 42%** 为「上 `收发终端 (45%)` + 下 `[发送控制, 模拟串口] (55%)`」；`WorkspacePreset::SerialOnly` 为「上 `收发终端 (52%)` + 下 `[发送控制, 模拟串口] (48%)`」。
  - 在 `crates/app/src/ui/toolbar.rs` 新增/更新断言：校验位下拉文本显示 **`无校验`** / **`奇校验`** / **`偶校验`**（绝不再出现孤立难懂的英文 `None`），且 860/900/1280/1600/1920px 双主题零重叠零裁剪测试全过。
  - 在 `crates/app/src/ui/send_panel.rs` 新增：
    - `test_append_checksum_helper_supports_crc16_modbus_le_be_sum8_xor8_and_preserves_invalid_hex`（校验对 `01 03 00 00 00 02` 追加 `CRC16-Modbus(LE)` 输出 `C4 0B`；非法 Hex 输入时报错且绝不修改 `state.input`）；
    - `test_macro_quick_send_emits_payload_and_crud_updates_library`（新建/编辑/删除快捷指令并一键触发 `SendAction::SendOnce`）；
    - `test_send_panel_with_macros_headless_layout_zero_overlap_light_and_dark`（900/1280px 浅色/深色无重叠无裁剪）。

- [ ] **步骤 2：运行测试验证失败**
  - 运行：`cargo test -p baudcraft-app send_panel toolbar layout_presets`
  - 预期：FAIL（新布局、中文校验位、校验追加函数与快捷指令动作未定义）。

- [ ] **步骤 3：实现「左边看、右边写」布局、中文校验位、快捷指令 UI 与发送区校验追加**
  - `crates/app/src/app.rs` (`build_dock_preset`)：
    - `Workbench`：主根先为 `[PanelTab::Oscilloscope]`，向右按 `0.58` 拆分出 `[PanelTab::Terminal]`；左叶向下按 `0.62` 拆分 `[PanelTab::FrameInspector]`；右叶向下按 `0.45` 拆分 `[PanelTab::SendControl, PanelTab::Simulator]`——让波形显示器占据最显眼的左上主视觉，协议帧检视紧贴波形下方，右侧收发终端（45%）与发送/模拟区（55%）上下均衡，看报文和写报文互不挤占！
    - `SerialOnly`：`Terminal`（52%）上、`[SendControl, Simulator]`（48%）下。
  - `crates/app/src/ui/toolbar.rs`：将 `ParityMode` 显示文案改为 `无校验` / `奇校验` / `偶校验`（hover 完整提示 `校验位 (Parity)：8N1 常用无校验`），同时微调下拉宽度与单行阈值确保全分辨率零挤压。
  - `crates/app/src/ui/oscilloscope_panel.rs`：空态渲染接收 `in_simulator_mode: bool`，当已在仿真模式时按钮显示 `▶ 启动连续仿真`（触发 `OscilloscopeAction::StartSimulatorStream`）与 `发送 1 帧`（触发 `OscilloscopeAction::InjectOneSimFrame`），不再显示冗余的「打开模拟串口」。
  - `crates/app/src/ui/send_panel.rs`：复用 `baudcraft_core::macros::{MacroLibrary, MacroGroup, MacroCommand, MacroSendMode, MacroLineEnding}`，集成 `单条发送 | 快捷指令 (N)` 切换与 Hex 发送区一键追加校验（`CRC16-Modbus LE/BE` / `CRC16-CCITT` / `Sum8` / `Xor8`，复用 `baudcraft_protocols::checksum::compute_checksum`）。

- [ ] **步骤 4：运行测试与静态检查验证通过**
  - 运行：`cargo fmt --all -- --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace`
  - 预期：全部 PASS，0 warnings。

- [ ] **步骤 5：Commit**
  - `git commit -m "feat(app): redesign left-view/right-write layout, localize parity labels, and wire MacroLibrary quick-send"`

---

### 任务 3：确定性多波形信号源与完整故障注入扩展（`protocols`）

**文件：**
- 修改：`crates/protocols/src/frame_encoder.rs`、`crates/protocols/src/lib.rs`

- [ ] **步骤 1：编写失败的测试（8 种波形 + 固定种子复现 + 粘包/重复帧/合法CRC突变）**
  - 在 `crates/protocols/src/frame_encoder.rs` 新增：
    - `test_signal_generator_triangle_sawtooth_ramp_and_deterministic_seeded_noise`（相同 `seed` 两次运行逐样本完全一致，不同 `seed` 结果不同，`period == 0` 安全防护）；
    - `test_fault_coalesce_sticky_packs_multiple_valid_frames_and_decodes_all`（单块粘包 3 帧进入 `TemplateCodec::feed` 全部无损解出 3 帧）；
    - `test_fault_duplicate_frame_emits_same_sequence_without_false_gap`（重复发送同序号帧，验证 `TemplateCodec` 与 `WaveformStore` 行为明确可测）；
    - `test_fault_data_spike_keeps_valid_crc_and_plots_anomaly_for_traceback`（数值突变帧 CRC 合法通过，解码后精准呈现目标异常值，与 `CorruptChecksum` 形成鲜明对照）。

- [ ] **步骤 2：运行测试验证失败**
  - 运行：`cargo test -p baudcraft-protocols frame_encoder`
  - 预期：FAIL（新枚举变体与信号发生器函数尚未定义）。

- [ ] **步骤 3：实现确定性 PRNG、扩展波形求值器与新故障模式**
  - 在 `crates/protocols/src/frame_encoder.rs` 实现零依赖 `SplitMix64` 确定性随机函数 `deterministic_noise(seed: u64, channel_id: u64, tick: u64) -> f64`（返回 `[-1.0, 1.0]`，纯函数无可变全局状态，天然线程安全且跨重启 100% 可复现！）。
  - 新增公共 `SignalWaveformKind`（`Fixed` / `Sine` / `Square` / `Triangle` / `Sawtooth` / `Step` / `Ramp` / `Noise`）与 `evaluate_signal(kind, base, amplitude, period_frames, phase_deg, seed, channel_id, tick) -> f64`。
  - 扩展 `FaultInjection`（或提供辅助编码函数）：
    - `CoalesceSticky { count: usize }`（生成 `2..=5` 个连续序号完整帧拼成单个连续 `wire_bytes` 块测试粘包拆帧）；
    - `DuplicateFrame`（将当前合法帧复制一份并保持相同序号，支持紧邻发出或拆成两块发出）；
    - `DataSpike { field_name: String, override_value: f64 }`（在计算校验**之前**替换指定字段值，确保生成 **CRC 100% 合法** 的异常数据帧）。

- [ ] **步骤 4：运行测试与静态检查验证通过**
  - 运行：`cargo fmt --all -- --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace`
  - 预期：全部 PASS，0 warnings。

- [ ] **步骤 5：Commit**
  - `git commit -m "feat(protocols): add deterministic seeded waveforms and sticky/duplicate/valid-CRC-spike fault injection"`

---

### 任务 4：`VirtualSimTransport` 轻量双向应答引擎与模拟断线（`transports`）

**文件：**
- 修改：`crates/transports/src/simulator.rs`、`crates/transports/src/lib.rs`

- [ ] **步骤 1：编写失败的测试（TX 匹配应答、延迟调度、队列上限、模拟断线、无回环风暴与退出清理）**
  - 在 `crates/transports/src/simulator.rs` 新增：
    - `test_simulator_responder_text_and_hex_rules_reply_with_delay`（上位机写 `PING\r\n` → 延迟 20ms 后 RX 收到 `PONG\r\n`；写 Hex 前缀 `01 03` → 动态回调返回编码帧）；
    - `test_simulator_responder_never_loops_on_rx_and_enforces_pending_cap`（同时开启 `tx_loopback` 与应答规则不会死循环，高频突发 TX 超过待发应答上限时计数丢弃不 OOM）；
    - `test_simulator_responder_cancels_pending_replies_fast_on_shutdown`（挂起一个 5 秒延迟应答后调用 `shutdown()` / `cancel()`，必须在 `< 50ms` 内退出且不向新会话泄漏字节）；
    - `test_simulator_trigger_disconnect_emits_disconnected_error`（调用 `sim.trigger_disconnect("模拟线缆拔出")` 后 `SimReader::read_chunk` 立即返回 `Err(TransportError::Disconnected(_))`）。

- [ ] **步骤 2：运行测试验证失败**
  - 运行：`cargo test -p baudcraft-transports simulator`
  - 预期：FAIL（新应答规则 API 与 `trigger_disconnect` 尚未定义）。

- [ ] **步骤 3：实现事件驱动双向应答与模拟断线**
  - 在 `crates/transports/src/simulator.rs` 定义（不引入任何 `baudcraft-protocols` 依赖！）：
    - `pub enum SimMatchPattern { TextContains(String), TextExact(String), HexPrefix(Vec<u8>) }`
    - `pub enum SimReplyPayload { StaticBytes(Vec<u8>), Dynamic(Arc<dyn Fn(&[u8]) -> Vec<u8> + Send + Sync>) }`
    - `pub struct SimResponderRule { pub id: String, pub name: String, pub enabled: bool, pub pattern: SimMatchPattern, pub delay: Duration, pub reply: SimReplyPayload }`
    - `MAX_PENDING_SIM_REPLIES: usize = 256`、`MAX_SIM_REPLY_DELAY: Duration = Duration::from_secs(10)`。
  - 在 `SimHandle` 新增：`set_responder_rules(&self, rules: Vec<SimResponderRule>)`、`clear_responder_rules(&self)`、`responder_hits(&self) -> u64`、`trigger_disconnect(&self, reason: impl Into<String>)`。
  - 实现策略：仅当 `SimWriter::write_all` 收到上位机 TX 时遍历已启用规则（首条匹配即触发）；`delay == Duration::ZERO` 直接入 RX 队列，`delay > 0` 推入按到期时间排序的有界最小堆并由单一按需唤醒的 `"baudcraft-sim-responder"` 后台线程（`Condvar::wait_timeout`）派发，生命周期严格挂在 `StreamWorkerGuard` 下（无 `Arc` 循环、无轮询空转、`shutdown()` / `Drop` 毫秒级唤醒并 join）。

- [ ] **步骤 4：运行测试与静态检查验证通过**
  - 运行：`cargo fmt --all -- --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace`
  - 预期：全部 PASS，0 warnings。

- [ ] **步骤 5：Commit**
  - `git commit -m "feat(transports): add event-driven TX-to-RX responder rules and disconnect simulation to VirtualSimTransport"`

---

### 任务 5：模拟串口渐进式 UI、手动 Text/HEX 注入、场景保存/加载与外部示例库

**文件：**
- 修改：`crates/app/src/ui/simulator_panel.rs`、`crates/app/src/app.rs`
- 创建：`examples/firewater-pid.bcsim.json`、`examples/generic-sensor-faults.bcsim.json`
- 修改：`Cargo.toml`（升至 `0.5.0`）、`README.md`

- [ ] **步骤 1：编写失败的测试（手动 Text/CSV 注入、场景往返、应答端到端、示例文件校验、双主题布局）**
  - 在 `crates/app/src/ui/simulator_panel.rs` 新增：
    - `test_manual_rx_inject_text_csv_and_hex_modes`（文本模式 `25.6,68.2` + `\n` 直接驱动 `FireWaterCodec`；HEX 模式保留只读报错保护）；
    - `test_sim_scenario_json_roundtrip_and_invalid_size_guard`（`.bcsim.json` 包含协议、模板、信号、种子、帧数上限、故障与应答规则完整往返；超大或畸形 JSON 拒绝且不破坏原状态）；
    - `test_external_example_scenarios_parse_and_validate`（逐一加载 `examples/*.bcsim.json` 与 `examples/autolink-v2.2-grainsilo.template.json` 校验 100% 合法）；
    - 更新双主题无裁剪无重叠布局测试覆盖折叠/展开状态。
  - 在 `crates/app/src/app.rs` 新增 `test_simulator_bidirectional_responder_and_max_frames_end_to_end`（从 `SendPanel` 发送 `PING` → 模拟串口应答 `PONG` 进入 `TerminalBuffer`；发送 `01 03` → 动态回复当前模板帧进入 `WaveformStore` 与 `FrameHistoryStore`；设置 `max_frames = 5` 连续仿真精确发出 5 帧后自动停止）。

- [ ] **步骤 2：运行测试验证失败**
  - 运行：`cargo test -p baudcraft-app simulator_panel bidirectional`
  - 预期：FAIL（新场景类型、手动文本注入与应答 UI 动作尚未实现）。

- [ ] **步骤 3：实现渐进式模拟串口面板、场景管理与示例库**
  - 按「渐进式披露」重构 `crates/app/src/ui/simulator_panel.rs` 视觉层级（保持所有原有功能不退化）：
    1. **顶层快捷操作区**：运行状态、单步/连续仿真、`间隔 ms`、`帧数上限 (0=无限)`、`随机种子 seed`、`场景导入/导出 (.bcsim.json)`。
    2. **基础区（默认展开）**：手动模拟下位机 RX 注入（`文本/CSV | HEX` 切换 + 尾缀选择 `\n`/`\r\n`/`无` + `注入 RX` / `拆包注入`）+ **线缆字节 & CRC 实时预览**。
    3. **进阶折叠区 1 — 实时故障注入**：完整覆盖 `正常帧 / 跳序号 / 破坏校验 / 前置噪声 / 截断残帧 / 粘包 / 重复帧 / 合法CRC突跳` + `拆包半包发送` + `模拟断线` + 流中瞬时一键注入按钮。
    4. **进阶折叠区 2 — 字段与信号发生器**：8 种波形（含三角/锯齿/斜坡/固定种子噪声）、相位/基准/幅值/周期、枚举下拉、可选字节覆盖。
    5. **进阶折叠区 3 — 双向应答规则（虚拟下位机）**：启停开关 + 规则增删改（匹配 `文本包含/精确` 或 `Hex前缀` → 延迟 `ms` → 回复 `固定文本` / `固定Hex` / `当前模板实时帧`），实时下发至 `SimHandle::set_responder_rules`。
  - 编写外部示例文件 `examples/firewater-pid.bcsim.json` 与 `examples/generic-sensor-faults.bcsim.json`。
  - 全分支最终严格审查通过后，升版至 `v0.5.0`，实机采集双主题新界面截图，更新纯产品向 `README.md`，刷新桌面快捷方式并发布 GitHub Release `v0.5.0`。

- [ ] **步骤 4：全量验收命令**
  - 运行：
    - `cargo fmt --all -- --check`
    - `cargo clippy --workspace --all-targets -- -D warnings`
    - `cargo test --workspace`
    - `cargo test --release -p baudcraft-transports --test m3_diagnostic_stress -- --nocapture`
    - `cargo build --release -p baudcraft-app`
  - 校验：`PE_SUBSYSTEM = 2`、`Cargo.lock` 唯一 `egui 0.38.0`、`transports` `[dependencies]` 零依赖 `protocols`。

- [ ] **步骤 5：Commit、合并 `main` 并发布 `v0.5.0`**
  - `git commit -m "feat(app): upgrade simulator with Text/HEX inject, responder rules, .bcsim scenarios, and examples"`
