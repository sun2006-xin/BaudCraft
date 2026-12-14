# M3 故障溯源诊断闭环实施计划（波形正名 + 设备时间/丢帧标记 + 录制回放联动 + 自定义协议模板与 AutoLink 粮仓探杆）

> **核心目标**：让 BaudCraft 成为**「设备出问题时，能查清是哪一环出错」**的工业级串口调试与波形显示工作台——看见曲线异常 → 一键点回原始帧 Hex 与字段解码 → 离线录制回放复查。

## 真实协议锚点（已核对 `sun2006-xin/autoLink` & `Grainsilo-SmartProbe`）
- **AutoLink v2.2.0 线格式**：`[VER=0x01][ADDR:1][SEQ:1][FUNC:1][LEN:1][DATA:LEN][CRC16-Modbus:2 LE]`（总长 `7..254`，`CRC16` 多项式 `0xA001` 初值 `0xFFFF`，`"123456789" -> 0x4B37`）。
- **GrainSilo SHT31 `0x03 READ_SAMPLE` 响应载荷（13 字节）**：`sensor_type(1)` + `ch_count(1)` + `schema_rev(2 BE)` + `ch1(id=0x01, len=2, temp i16 BE × 0.01 °C)` + `ch2(id=0x02, len=2, rh i16 BE × 0.01 %RH)` + `status(1)`（`0x01=SENSOR_ERR, 0x02=LOW_BAT, 0x04=CFG_ERR`）。

## 6 个 SDD 任务划分
1. **Task 1 (`baudcraft-core`)**：`TimeSource` / `FrameGap` / `SnappedSample` / `DecodedField` / `DecodedFrameRecord` / `FrameHistoryStore`、`WaveformStore` 丢帧断线与帧溯源、`ProtocolTemplate` 模板引擎与内置真实 `AutoLink v2.2.0 粮仓探杆` 模板及演示录制生成器。
2. **Task 2 (`baudcraft-protocols`)**：`checksum.rs`（Sum8 / Xor8 / CRC-16 Modbus LE & BE / CRC-16 CCITT）与 `TemplateCodec` 流式解析器（滑窗重同步 + 坏 CRC 留痕 + 自动输出 `StructuredFrame` 与绑定 `WaveformBatch`）。
3. **Task 3 (`baudcraft-transports`)**：`SessionEngine::spawn_with_controls`（支持可选 `SerialControl`/`ReplayControl` 与 `last_chunk_timestamp_ns`）、`.bcrec` 高精度结构化落盘、`ReplayTransport`（`.bcrec`/`.log`/`.bin`/内存记录、播放/暂停/倍速/Seek/循环，帧间误差 `< 2%`）。
4. **Task 4 (`baudcraft-app`)**：全应用正名「波形显示器」、时间来源徽章（设备采样时间 vs 电脑接收时间）、丢帧断线曲线断开 + 醒目竖标、点击波形点反查源 `frame_id` 联动。
5. **Task 5 (`baudcraft-app`)**：新增「协议帧检视」面板（原始字节分区 Hex 高亮、逐字段解码表、CRC 核对、模板选择/轻量编辑/JSON 导入导出）、顶部模式切换（串口实时 / 离线回放 + 播放进度条 + 一键加载「粮仓探杆演示」）、底栏 `.bcrec` 录制。
6. **Task 6 (`crates/transports/tests/m3_diagnostic_stress.rs`)**：AutoLink 真实故障溯源压测、`.bcrec` 回放 `< 2%` 节奏精度压测、100k 含丢帧断线 Min-Max P99 `< 8ms` 压测、全分支终审、双主题实机截图与 `v0.3.0` 开源发布。
