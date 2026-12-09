# BaudCraft M2（实时波形示波器 + 双主题美学升级）实现计划

> **面向 AI 代理的工作者：** 必需子技能：使用 subagent-driven-development（推荐）或 executing-plans 逐任务实现此计划。步骤使用复选框（`- [ ]`）语法来跟踪进度。

**目标：** 彻底重构 BaudCraft 为 Apple/Linear 级「白色简约 + 深邃暗黑」双模式主题并根治 Windows 11 标题栏白底白字故障，同时交付 60 FPS 多通道实时波形示波器（`FireWater` / `JustFloat` 流式解码、Min-Max 抽稀、双游标原始采样吸附与 CSV 导出）。

**架构：** 在 `baudcraft-core` 新增零外部依赖的 `WaveformStore`（100k 点/通道环形缓冲 + 时间戳二分查找 + CSV 导出）与零分配 `MinMaxDownsampler`；在 `baudcraft-protocols` 实现带 `64 KB` 残余上限与异常浮点熔断的 `FireWaterCodec` / `JustFloatCodec`；在 `baudcraft-transports::session` 保持 Raw 旁路零耦合，新增独立解码线程与运行期热切协议通道；在 `baudcraft-app` 引入 `egui_plot 0.39`（匹配唯一 `egui 0.38.0`），构建动态 `ThemePalette`（Light/Dark）+ Win32 DWM 标题栏同步与 `ui/oscilloscope_panel.rs`。

**技术栈：** Rust (2024 Edition)、`eframe 0.38` / `egui 0.38` / `egui_dock 0.23` / `egui_plot 0.39`、`windows-sys`（`Win32_Graphics_Dwm` 标题栏同步）、`crossbeam-channel`。

**规格：** `docs/specs/2026-12-07-baudcraft-design.md`（辅参：`docs/ARCHITECTURE.md`、`docs/ROADMAP.md`）

---

## 全局约束

- 语言与平台：Rust `2024` Edition；`Cargo.lock` 中必须仅存在唯一一个 `egui` 版本（`0.38.0`）；`baudcraft-core` 与 `baudcraft-protocols` 保持零 GUI 依赖、纯 `std`。
- 禁止静默吞错：严禁生产代码中使用 `let _ =` 或空 `Err(_)` 吞掉 I/O、CSV 导出、解码通道或 Win32 调用错误。
- 硬上限与预算：波形环形缓冲默认每通道 `100,000` 点；协议残余缓冲 `remainder_buf` 硬上限 `64 KB`（`65_536` 字节）；`WaveformBatch` 有界通道容量 `4096`；UI 渲染与消费保持 60 FPS（P99 `<= 16.6 ms`）。
- 异常数值熔断：`FireWaterCodec` 与 `JustFloatCodec` 必须过滤 `NaN`、`Inf` 及绝对值超限的异常浮点（默认上限 `1e12`），防止波特率错配乱码凑出合法帧尾后永久撑爆示波器 Y 轴自适应。
- 双主题与 DWM 红线：全部 UI 面板动态消费 `ThemePalette`（Light 白色简约 / Dark 深邃暗黑），严禁残留写死的暗色常量导致浅色模式下文字不可读；Windows 下必须通过 `DwmSetWindowAttribute` 显式同步 `DWMWA_USE_IMMERSIVE_DARK_MODE (20)`、`DWMWA_CAPTION_COLOR (35)`、`DWMWA_TEXT_COLOR (36)`，杜绝白底白字。
- 示波器红线：业务层显式调用 `plot_ui.set_plot_bounds(...)` 接管坐标系（严禁依赖 `auto_bounds` 锁死历史 100k 点缩放）；双游标 A/B 通过热区动态 `allow_drag(false)` 拦截画布拖拽，读数必须直接二分查找吸附**原始采样缓冲**而非抽稀点；关闭高开销默认 `find_closest` Tooltip。

## 审查重点（Review Focus）

1. **Windows 11 标题栏颜色格式 `COLORREF` 字节序反转陷阱（`0x00BBGGRR` 而非 `0x00RRGGBB`）**：`DWMWA_CAPTION_COLOR` 与 `DWMWA_TEXT_COLOR` 接收 Win32 `COLORREF`（低字节 R、中字节 G、高字节 B），若误传 `0x00RRGGBB` 会导致红蓝通道互换变色（已钉入任务 1 测试 `test_rgb_to_win32_colorref_byte_order`）。
2. **`JustFloat` 帧尾 `0x00 0x00 0x80 0x7F` 恰好被串口分包劈成两半（如前包结尾 `0x00 0x00`，后包开头 `0x80 0x7F`），或包内前导字节数不是 4 的倍数**：必须跨包正确重组同步，且对非 4 字节对齐残余帧丢弃记入 `decode_errors` 并在下一帧立即重同步（已钉入任务 3 测试 `test_justfloat_split_tail_and_misaligned_prefix_resync`）。
3. **波特率错配乱码凑出 `JustFloat` 帧尾并解出 `NaN`/`Inf`/`1e38` 污染示波器 Y 轴**：解码器必须拦截非有限及超限浮点，切回正确波特率后 **2 帧内自动重同步**，且示波器 Y 轴范围不受污染（已钉入任务 3 与任务 6 测试 `test_garble_then_valid_resyncs_within_two_frames_without_y_pollution`）。
4. **Min-Max 像素抽稀在空桶（USB-TTL 16ms 合包间隔）与极值时间顺序颠倒时的波形失真**：每桶输出 `(t_min, v_min)` 与 `(t_max, v_max)` 必须按**原始时间先后顺序**排列（先出现的极值在前，否则折线会横向回折打结），且空桶直接跳过连线不产生断崖或 `0` 值假点（已钉入任务 2 测试 `test_minmax_preserves_spikes_chronological_order_and_skips_empty_buckets`）。
5. **切换协议（`Raw` ↔ `FireWater` ↔ `JustFloat`）或通道数动态变化时，旧协议残余字节污染新协议或越界访问通道数组**：热切协议时必须清空解码器状态机与通道拓扑，示波器遇到 `ChannelTopologyChanged` 或不同通道数批次时安全扩容/重配颜色图例绝不越界 Panic（已钉入任务 4 与任务 5 测试 `test_runtime_protocol_hot_switch_clears_state_without_disconnect`）。

---

## 文件结构

```text
e:\串口软件\
├── Cargo.toml                                    # 新增 egui_plot = "0.39"（唯一 egui 0.38.0）与 baudcraft-protocols 依赖
├── crates/
│   ├── core/src/
│   │   ├── lib.rs                                # 导出 waveform 模块
│   │   ├── types.rs                              # 扩展 DecodedEvent / ProtocolKind 等核心枚举
│   │   └── waveform.rs                           # WaveformStore(100k/ch)、MinMaxDownsampler、CursorMeasurement、CSV 导出
│   ├── protocols/
│   │   ├── Cargo.toml
│   │   └── src/
│   │       ├── lib.rs                            # 导出 FireWaterCodec, JustFloatCodec, CodecConfig, create_codec
│   │       ├── firewater.rs                      # FireWater 流式文本 CSV 解码器（64KB 防护 + NaN/Inf/极值过滤）
│   │       └── justfloat.rs                      # JustFloat 二进制小端 f32 + 0x0000807F 流式解码器（跨包帧尾 + 自动重同步）
│   ├── transports/
│   │   ├── Cargo.toml                            # 保持不依赖 baudcraft-protocols（仅 dev-dependencies 供 m2_waveform_stress 测试）
│   │   ├── src/session.rs                        # 新增独立 Decoder 线程、set_codec(kind, Option<Box<dyn ProtocolCodec>>) 热切协议与 waveform_rx(4096)
│   │   └── tests/m2_waveform_stress.rs           # M2 量化验收压测（8ch@1kHz、8ch@100k/s、乱码 2 帧重同步）
│   └── app/
│       ├── Cargo.toml                            # 依赖 egui_plot、baudcraft-protocols、windows-sys(Win32_Graphics_Dwm)
│       └── src/
│           ├── main.rs                           # 启动默认主题对齐（follow_system_theme = false）
│           ├── theme.rs                          # 重构为双模式 ThemeMode(Light/Dark) + ThemePalette + 8 通道高对比波形色板
│           ├── win_dwm.rs                        # Windows 11 DwmSetWindowAttribute(20/34/35/36) 同步与 COLORREF 转换
│           ├── app.rs                            # 主题切换、工作台布局预设（纯串口/示波器/全能分栏）、协议热切与示波器面板接入
│           └── ui/
│               ├── mod.rs                        # 导出 oscilloscope_panel
│               ├── toolbar.rs                    # 极简精排工具栏 + ☀/🌙 双主题切换 + 协议选择 + 布局预设
│               ├── terminal_panel.rs             # 全量改用动态 ThemePalette（零硬编码暗色）
│               ├── send_panel.rs                 # 全量改用动态 ThemePalette
│               ├── status_bar.rs                 # 全量改用动态 ThemePalette + decode_errors / waveform_dropped 指标
│               └── oscilloscope_panel.rs         # egui_plot 边界接管、Min-Max 抽稀、归一化叠显、双游标 A/B 与 CSV 导出
```

---

### 任务 1：双主题设计系统重构（白色简约 + 深邃暗黑）与 Windows 11 DWM 标题栏同步（`baudcraft-app`）

**文件：**
- 创建：`crates/app/src/win_dwm.rs`
- 修改：`crates/app/Cargo.toml`、`crates/app/src/main.rs`、`crates/app/src/theme.rs`、`crates/app/src/app.rs`、`crates/app/src/ui/{toolbar,terminal_panel,send_panel,status_bar}.rs`

- [ ] **步骤 1：编写失败的双主题对比度与 Win32 `COLORREF` 字节序单元测试**

在 `crates/app/src/win_dwm.rs` 与 `crates/app/src/theme.rs` 编写以下测试（先返回 `todo!()`）：

```rust
#[test]
fn test_rgb_to_win32_colorref_byte_order() {
    // Win32 COLORREF is 0x00BBGGRR: R=0x12, G=0x34, B=0x56 -> 0x00563412
    assert_eq!(rgb_to_colorref(egui::Color32::from_rgb(0x12, 0x34, 0x56)), 0x0056_3412);
    assert_eq!(rgb_to_colorref(egui::Color32::from_rgb(0xFF, 0xFF, 0xFF)), 0x00FF_FFFF);
    assert_eq!(rgb_to_colorref(egui::Color32::from_rgb(0x0F, 0x17, 0x2A)), 0x002A_170F);
}

#[test]
fn test_dual_theme_palettes_have_distinct_surfaces_and_accessible_contrast() {
    let light = ThemePalette::for_mode(ThemeMode::Light);
    let dark = ThemePalette::for_mode(ThemeMode::Dark);
    assert!(light.bg_base.r() > 230 && light.text_primary.r() < 40);
    assert!(dark.bg_base.r() < 30 && dark.text_primary.r() > 220);
    assert_eq!(light.channel_colors.len(), 8);
    assert_eq!(dark.channel_colors.len(), 8);
}
```

- [ ] **步骤 2：运行测试验证失败**

运行：`cargo test -p baudcraft-app theme`
预期：FAIL

- [ ] **步骤 3：实现双主题 `ThemePalette`、Win32 DWM 标题栏同步与全 UI 面板主题解耦**

- 在 `crates/app/src/theme.rs`：
  - 定义 `ThemeMode { Light, Dark }`（默认 `ThemeMode::Light` 白色简约，用户可一键切换）与 `ThemePalette`（包含 `bg_base`, `bg_panel`, `bg_elevated`, `bg_hovered`, `border`, `accent`, `accent_fg`, `rx_green`, `tx_amber`, `alert_red`, `text_primary`, `text_muted`, `selection_bg`, `titlebar_bg`, `titlebar_text`, `channel_colors: [Color32; 8]`）。
  - 白色简约色板：`bg_base = #F6F8FA`、`bg_panel = #FFFFFF`、`bg_elevated = #F1F5F9`、`bg_hovered = #E2E8F0`、`border = #E2E8F0`、`accent = #0284C7`、`accent_fg = #FFFFFF`、`rx_green = #16A34A`、`tx_amber = #D97706`、`alert_red = #DC2626`、`text_primary = #0F172A`、`text_muted = #64748B`、`selection_bg = #DBEAFE`、`titlebar_bg = #FFFFFF`、`titlebar_text = #0F172A`。
  - 深邃暗黑色板：`bg_base = #0F1117`、`bg_panel = #161A23`、`bg_elevated = #1E2430`、`bg_hovered = #283040`、`border = #2B3344`、`accent = #38BDF8`、`accent_fg = #082F49`、`rx_green = #22C55E`、`tx_amber = #F59E0B`、`alert_red = #F43F5E`、`text_primary = #F1F5F9`、`text_muted = #94A3B8`、`selection_bg = #0C4A6E`、`titlebar_bg = #161A23`、`titlebar_text = #F1F5F9`。
  - 柔和 6px 圆角（`CORNER_RADIUS = 6`）、宽敞 8pt 间距、极简细边框与清晰的实心主操作按钮层级；新增 `apply_theme(ctx: &egui::Context, mode: ThemeMode)` 与 `dock_style_for_mode(style: &egui::Style, mode: ThemeMode) -> egui_dock::Style`。
- 在 `crates/app/src/win_dwm.rs`：
  - 引入 `windows-sys`（`Win32_Graphics_Dwm`, `Win32_Foundation`）与 `raw-window-handle`（从 `eframe::CreationContext` 或 `cc.window_handle()` 获取 `HWND`），实现 `sync_window_titlebar_theme(hwnd: isize, mode: ThemeMode)`，依次调用 `DwmSetWindowAttribute` 设置 `DWMWA_USE_IMMERSIVE_DARK_MODE (20)`、`DWMWA_CAPTION_COLOR (35)`、`DWMWA_TEXT_COLOR (36)`、`DWMWA_BORDER_COLOR (34)`（Windows 10 不支持 35/36 时安全容忍 `E_INVALIDARG` 并保留 20 生效）；在 `main.rs` 显式设置 `follow_system_theme: false` 与 `default_theme: eframe::Theme::Light`。
- 全量更新 `toolbar.rs`（合并冗余波特率控件、精排呼吸感布局、增加顶部 **☀ 浅色 / 🌙 深色** 切换按钮）、`terminal_panel.rs`、`send_panel.rs`、`status_bar.rs`、`app.rs` 全部消费当前 `&ThemePalette`，彻底消除硬编码暗色常量。

- [ ] **步骤 4：运行全量测试、Clippy 并 Commit**

运行：`cargo fmt --all -- --check && cargo test --workspace && cargo clippy --workspace --all-targets -- -D warnings`
预期：全部 PASS，零警告

```bash
git add Cargo.toml Cargo.lock crates/app
git commit -m "feat(app): redesign Light/Dark dual theme and sync Win11 DWM titlebar colors"
```

---

### 任务 2：`baudcraft-core` 波形环形缓冲、Min-Max 抽稀器、双游标吸附与 CSV 导出

**文件：**
- 创建：`crates/core/src/waveform.rs`
- 修改：`crates/core/src/lib.rs`、`crates/core/src/types.rs`（新增 `ProtocolKind { Raw, FireWater, JustFloat }` 与 `WaveformSample`）

- [ ] **步骤 1：编写失败的波形环形覆盖、Min-Max 极值保序与双游标原始采样吸附测试**

```rust
#[test]
fn test_waveform_store_ring_eviction_and_binary_search_cursor_snap() {
    let mut store = WaveformStore::new(4);
    store.push_sample(1_000_000, &[1.0, 10.0]);
    store.push_sample(2_000_000, &[2.0, 20.0]);
    store.push_sample(3_000_000, &[3.0, 30.0]);
    store.push_sample(4_000_000, &[4.0, 40.0]);
    store.push_sample(5_000_000, &[5.0, 50.0]);
    assert_eq!(store.len(), 4);
    assert_eq!(store.channel_count(), 2);
    // Closest timestamp to 3.4ms (0.0034s) snaps to exact raw sample at 3.0ms
    let snapped = store.snap_nearest(0.0034, 1).unwrap();
    assert!((snapped.time_sec - 0.003).abs() < 1e-9);
    assert!((snapped.value - 30.0).abs() < 1e-9);
}

#[test]
fn test_minmax_preserves_spikes_chronological_order_and_skips_empty_buckets() {
    let mut store = WaveformStore::new(10_000);
    // Cluster 1 at t=0.0..0.001 with positive spike +99.0 then negative spike -88.0
    for i in 0..100 {
        let v = match i { 20 => 99.0, 60 => -88.0, _ => 0.0 };
        store.push_sample(i * 10_000, &[v]);
    }
    // 16ms USB-TTL gap (empty buckets) then cluster 2 at t=0.017..0.018
    for i in 0..100 {
        store.push_sample(17_000_000 + i * 10_000, &[1.0]);
    }
    let mut out = Vec::new();
    store.downsample_minmax(0, 0.0, 0.020, 20, &mut out);
    assert!(out.len() <= 40);
    assert!(out.iter().any(|p| (p[1] - 99.0).abs() < 1e-9));
    assert!(out.iter().any(|p| (p[1] + 88.0).abs() < 1e-9));
    // Chronological order strictly non-decreasing (no zig-zag backtracking)
    assert!(out.windows(2).all(|w| w[0][0] <= w[1][0]));
}

#[test]
fn test_cursor_measurement_delta_and_csv_export() {
    let m = CursorMeasurement::compute(
        SnappedPoint { time_sec: 0.010, value: 1.5 },
        SnappedPoint { time_sec: 0.030, value: 4.5 },
    );
    assert!((m.delta_t_sec - 0.020).abs() < 1e-9);
    assert!((m.delta_y - 3.0).abs() < 1e-9);
    assert!((m.frequency_hz.unwrap() - 50.0).abs() < 1e-6);
}
```

- [ ] **步骤 2：运行测试验证失败**

运行：`cargo test -p baudcraft-core waveform`
预期：FAIL

- [ ] **步骤 3：实现 `WaveformStore`、`Min-Max` 抽稀、双游标计算与 CSV 写入器**

在 `crates/core/src/waveform.rs` 实现：
- 常量 `DEFAULT_MAX_WAVEFORM_POINTS: usize = 100_000`、`MAX_WAVEFORM_CHANNELS: usize = 64`。
- `WaveformStore`：维护共享时间轴 `timestamps_sec: VecDeque<f64>`（相对首采样或单调秒）及每通道 `VecDeque<f64>`（动态扩容通道时用 `f64::NAN` 补齐历史前序长度；通道数减少或变化时安全兼容不越界），支持 `push_sample(timestamp_ns: u64, values: &[f64])`、`clear()`、`time_bounds() -> Option<(f64, f64)>`、`y_bounds(visible_channels: &[bool], x_min: f64, x_max: f64) -> Option<(f64, f64)>`、`channel_min_max(ch, x_min, x_max) -> Option<(f64, f64)>`（供归一化叠显使用）。
- `downsample_minmax(ch: usize, x_min: f64, x_max: f64, pixel_width: usize, out: &mut Vec<[f64; 2]>)`：先清空并复用 `out`（零重复分配）；利用 `VecDeque::as_slices()` 对有序时间轴执行 O(log N) 二分查找定位视口 `[start_idx, end_idx]`（两端各多含 1 个锚点确保边界连线不断裂）；当可见点数 `<= 2 * pixel_width` 时全量输出，否则分 `pixel_width` 桶，每桶跳过空桶、按原始时间先后顺序输出 `[t_min, v_min]` 与 `[t_max, v_max]`。
- `snap_nearest(target_time_sec: f64, channel: usize) -> Option<SnappedPoint>`：二分查找直接吸附**原始缓冲**。
- `export_csv<W: std::io::Write>(&self, writer: &mut W, channel_names: &[String]) -> std::io::Result<usize>`：写出标准 UTF-8 CSV 表头（`time_s,ch0,ch1,...`）与全部采样行。

- [ ] **步骤 4：运行测试确认通过并 Commit**

运行：`cargo test -p baudcraft-core && cargo clippy -p baudcraft-core --all-targets -- -D warnings`
预期：PASS

```bash
git add crates/core
git commit -m "feat(core): add 100k-point waveform ring store, Min-Max downsampler, cursor snap, and CSV export"
```

---

### 任务 3：`baudcraft-protocols` 流式 `FireWaterCodec` 与 `JustFloatCodec` 解码器

**文件：**
- 创建：`crates/protocols/src/firewater.rs`、`crates/protocols/src/justfloat.rs`
- 修改：`crates/protocols/src/lib.rs`

- [ ] **步骤 1：编写失败的 `FireWater` / `JustFloat` 半包、跨包帧尾、乱码截断与 2 帧重同步测试**

```rust
#[test]
fn test_firewater_parses_split_lines_prefix_and_filters_nan_inf() {
    let mut codec = FireWaterCodec::default();
    let mut out = Vec::new();
    codec.decode(b"sensor:1.25,-2.5,", 1_000, &mut out);
    assert!(out.is_empty());
    codec.decode(b"3.75\r\nNaN,1.0,2.0\n4.0,5.0,6.0\n", 2_000, &mut out);
    let samples: Vec<_> = out.iter().filter_map(|e| match e {
        DecodedEvent::WaveformBatch { channels, .. } => Some(channels.clone()),
        _ => None,
    }).collect();
    assert_eq!(samples, vec![vec![1.25, -2.5, 3.75], vec![4.0, 5.0, 6.0]]);
}

#[test]
fn test_justfloat_split_tail_and_misaligned_prefix_resync() {
    let mut codec = JustFloatCodec::default();
    let mut out = Vec::new();
    let mut frame = Vec::new();
    // Misaligned 3-byte garbage prefix + tail -> rejected with CodecWarning
    frame.extend_from_slice(&[0xAA, 0xBB, 0xCC, 0x00, 0x00, 0x80, 0x7F]);
    // Valid 2-channel frame split right inside the 4-byte tail!
    frame.extend_from_slice(&1.5f32.to_le_bytes());
    frame.extend_from_slice(&(-2.25f32).to_le_bytes());
    frame.extend_from_slice(&[0x00, 0x00, 0x80, 0x7F]);

    let split_at = frame.len() - 2; // cuts 0x00 0x00 | 0x80 0x7F
    codec.decode(&frame[..split_at], 1_000, &mut out);
    codec.decode(&frame[split_at..], 2_000, &mut out);

    let samples: Vec<_> = out.iter().filter_map(|e| match e {
        DecodedEvent::WaveformBatch { channels, .. } => Some(channels.clone()),
        _ => None,
    }).collect();
    assert_eq!(samples, vec![vec![1.5, -2.25]]);
    assert!(out.iter().any(|e| matches!(e, DecodedEvent::CodecWarning(_))));
}

#[test]
fn test_garble_then_valid_resyncs_within_two_frames_without_y_pollution() {
    let mut codec = JustFloatCodec::default();
    let mut out = Vec::new();
    // 70 KB garble > 64 KB cap + crafted huge 1e38 float with valid tail
    codec.decode(&vec![0xFF; 70 * 1024], 1_000, &mut out);
    let mut huge = Vec::new();
    huge.extend_from_slice(&1e38f32.to_le_bytes());
    huge.extend_from_slice(&[0x00, 0x00, 0x80, 0x7F]);
    codec.decode(&huge, 2_000, &mut out);
    out.clear();

    // Switch back to valid baud rate: 2 valid frames
    let mut valid = Vec::new();
    for v in [10.0f32, 20.0f32] {
        valid.extend_from_slice(&v.to_le_bytes());
        valid.extend_from_slice(&[0x00, 0x00, 0x80, 0x7F]);
    }
    codec.decode(&valid, 3_000, &mut out);
    let samples: Vec<_> = out.iter().filter_map(|e| match e {
        DecodedEvent::WaveformBatch { channels, .. } => Some(channels[0]),
        _ => None,
    }).collect();
    assert!(samples.contains(&20.0));
    assert!(samples.iter().all(|v| v.is_finite() && v.abs() <= 1e12));
}
```

- [ ] **步骤 2：运行测试验证失败**

运行：`cargo test -p baudcraft-protocols`
预期：FAIL

- [ ] **步骤 3：实现 `FireWaterCodec`、`JustFloatCodec` 与工厂函数 `create_codec`**

- 公共常量：`MAX_REMAINDER_BYTES: usize = 64 * 1024`、`DEFAULT_MAX_ABS_VALUE: f64 = 1e12`、`JUSTFLOAT_TAIL: [u8; 4] = [0x00, 0x00, 0x80, 0x7F]`。
- `FireWaterCodec`：按 `\n` 切分（剥离尾部 `\r`），可选剥离首个 `:` 之前通道前缀，按逗号解析 `f64`，校验全部值 `is_finite() && v.abs() <= max_abs` 且非空，超 `64 KB` 残余强制清空并发出 `CodecWarning`，通道数变化时发出 `ChannelTopologyChanged`。
- `JustFloatCodec`：流式扫描 `JUSTFLOAT_TAIL`（支持跨 chunk 边界拆分），帧载荷为空、非 4 字节整数倍、超过 `MAX_WAVEFORM_CHANNELS` 或任一 `f32` 非有限/超 `max_abs` 时丢弃该帧并发出 `CodecWarning`；超 `64 KB` 未见帧尾时保留末尾 3 字节（防恰好截断帧尾）其余清空并发出 `CodecWarning`，确保恢复正确波特率后最多 2 帧内重同步。
- `create_codec(kind: ProtocolKind) -> Option<Box<dyn ProtocolCodec>>`（`Raw` 返回 `None`）。

- [ ] **步骤 4：运行测试确认通过并 Commit**

运行：`cargo test -p baudcraft-protocols && cargo clippy -p baudcraft-protocols --all-targets -- -D warnings`
预期：PASS

```bash
git add crates/protocols
git commit -m "feat(protocols): implement streaming FireWater and JustFloat codecs with 64KB cap and outlier guard"
```

---

### 任务 4：`baudcraft-transports` 独立解码线程、协议热切换与波形通道集成

**文件：**
- 修改：`crates/transports/Cargo.toml`、`crates/transports/src/lib.rs`、`crates/transports/src/session.rs`

- [ ] **步骤 1：编写失败的独立解码线程、Raw 旁路零耦合与运行期热切协议测试**

```rust
#[test]
fn test_runtime_protocol_hot_switch_clears_state_without_disconnect() {
    let (parts, harness) = MockTransport::new_pair();
    let session = SessionEngine::spawn_default(parts);
    session.set_codec(ProtocolKind::FireWater, create_codec(ProtocolKind::FireWater)).unwrap();
    harness.inject_rx(b"1.0,2.0\n");
    // Wait until waveform event arrives and raw chunk also arrived on Raw bypass
    let wf = session.wait_for_waveform_timeout(Duration::from_millis(500)).unwrap();
    assert!(matches!(wf, DecodedEvent::WaveformBatch { ref channels, .. } if channels == &[1.0, 2.0]));
    assert!(session.try_recv_rx().is_some());

    // Hot switch to JustFloat mid-session without disconnecting
    session.set_codec(ProtocolKind::JustFloat, create_codec(ProtocolKind::JustFloat)).unwrap();
    let mut jf = Vec::new();
    jf.extend_from_slice(&3.5f32.to_le_bytes());
    jf.extend_from_slice(&[0x00, 0x00, 0x80, 0x7F]);
    harness.inject_rx(&jf);
    let wf2 = session.wait_for_waveform_timeout(Duration::from_millis(500)).unwrap();
    assert!(matches!(wf2, DecodedEvent::WaveformBatch { ref channels, .. } if (channels[0] - 3.5).abs() < 1e-6));
    session.shutdown_and_flush();
}
```

- [ ] **步骤 2：运行测试验证失败**

运行：`cargo test -p baudcraft-transports test_runtime_protocol_hot_switch`
预期：FAIL

- [ ] **步骤 3：在 `SessionEngine` 接入独立 `Decoder` 线程与有界波形通道**

- 常量 `DEFAULT_WAVEFORM_CAP: usize = 4096`、`DEFAULT_DECODER_IN_CAP: usize = 4096`。
- `SessionEngine` 内部新增独立 `baudcraft-decoder` 线程：
  - `active_protocol: AtomicU8`（`Raw = 0`, `FireWater = 1`, `JustFloat = 2`）；当处于 `Raw` 模式时，Reader 线程零克隆零开销跳过解码分流！
  - 运行期调用 `set_codec(&self, kind: ProtocolKind, codec: Option<Box<dyn ProtocolCodec>>) -> Result<(), TransportError>` 发送 `DecoderMsg::SwitchCodec { kind, codec }`，Decoder 线程立即替换解码器实例（彻底清空旧协议残余字节），无需断开串口，同时保持 `baudcraft-transports` 运行时零依赖 `baudcraft-protocols`（仅在 `[dev-dependencies]` 引入供集成测试）。
  - Decoder 线程复用同一个 `Vec<DecodedEvent>` 输出缓冲批量解码；将 `WaveformBatch` / `ChannelTopologyChanged` 经 `waveform_tx.try_send(...)` 发往 UI（满时递增 `waveform_dropped: AtomicU64`），将 `CodecWarning` 计入 `decode_errors: AtomicU64`；完成后触发 `notify_repaint()`。
  - 暴露 `drain_waveform_with_budget(&self, budget: Duration, mut on_event: impl FnMut(DecodedEvent)) -> usize`、`has_pending_waveform(&self) -> bool`、`active_protocol(&self) -> ProtocolKind`；在 `SessionStatsSnapshot` 补充 `waveform_dropped: u64` 与 `decode_errors: u64`；`shutdown_and_flush()` 在 Reader 退出后关闭解码通道并 `join()` Decoder 线程（含 panic 上报，零 `let _ =`）。

- [ ] **步骤 4：运行测试确认通过并 Commit**

运行：`cargo test --workspace && cargo clippy --workspace --all-targets -- -D warnings`
预期：PASS

```bash
git add Cargo.toml Cargo.lock crates/transports
git commit -m "feat(transports): add dedicated decoder thread with runtime protocol hot-switch and bounded waveform queue"
```

---

### 任务 5：`baudcraft-app` 60 FPS 实时示波器面板、`egui_plot` 边界接管、双游标与工作台预设

**文件：**
- 创建：`crates/app/src/ui/oscilloscope_panel.rs`
- 修改：`Cargo.toml`、`crates/app/Cargo.toml`、`crates/app/src/app.rs`、`crates/app/src/ui/{mod,toolbar,status_bar}.rs`

- [ ] **步骤 1：编写失败的示波器视口边界、归一化叠显与双游标状态测试**

在 `crates/app/src/ui/oscilloscope_panel.rs` 编写测试：

```rust
#[test]
fn test_oscilloscope_normalized_transform_and_cursor_hit_test() {
    let mut state = OscilloscopeState::new();
    state.ensure_channels(2);
    // Normalized overlay maps [min, max] -> [0.0, 1.0] safely including constant signal
    assert!((normalize_value(50.0, 0.0, 100.0) - 0.5).abs() < 1e-9);
    assert!((normalize_value(3.3, 3.3, 3.3) - 0.5).abs() < 1e-9);
    // Cursor hit-test activates within 8px hot zone and misses outside
    assert_eq!(detect_cursor_hit(104.0, Some(100.0), Some(200.0), 8.0), Some(ActiveCursor::A));
    assert_eq!(detect_cursor_hit(150.0, Some(100.0), Some(200.0), 8.0), None);
}

#[test]
fn test_layout_presets_construct_expected_dock_tabs() {
    let serial_only = build_dock_preset(WorkspacePreset::SerialOnly);
    let scope_only = build_dock_preset(WorkspacePreset::Oscilloscope);
    let all_in_one = build_dock_preset(WorkspacePreset::Workbench);
    assert!(dock_contains_tab(&serial_only, PanelTab::Terminal));
    assert!(!dock_contains_tab(&serial_only, PanelTab::Oscilloscope));
    assert!(dock_contains_tab(&scope_only, PanelTab::Oscilloscope));
    assert!(dock_contains_tab(&all_in_one, PanelTab::Terminal));
    assert!(dock_contains_tab(&all_in_one, PanelTab::Oscilloscope));
}
```

- [ ] **步骤 2：运行测试验证失败**

运行：`cargo test -p baudcraft-app oscilloscope`
预期：FAIL

- [ ] **步骤 3：引入 `egui_plot = "0.39"` 并实现实时示波器面板与工作台预设**

- 在根 `Cargo.toml` 与 `crates/app/Cargo.toml` 添加 `egui_plot = "0.39"`（核验 `Cargo.lock` 仍仅含唯一 `egui 0.38.0`）。
- 实现 `crates/app/src/ui/oscilloscope_panel.rs`：
  - 顶部控制条：暂停/跟随最新（Auto-scroll）开关、时间窗长度选择（1s / 5s / 10s / 30s / 全部历史）、Y 轴自适应/锁定、**归一化叠显（Normalized Overlay）**开关、双游标 A/B 开关、清屏与 **导出 CSV** 按钮（文件写入错误明确上报状态栏）。
  - 通道图例条：每通道显隐复选框、颜色指示点、实时最新值读数、点击选为游标 $\Delta Y$ 主通道。
  - `egui_plot::Plot` 核心渲染：
    - 禁用 `auto_bounds`（`auto_bounds([false, false])`）并关闭默认 `show_x(false).show_y(false)` 全点 Tooltip；业务层维护当前 `x_bounds` / `y_bounds`，每帧调用 `plot_ui.set_plot_bounds(...)`（支持用户滚轮缩放与拖拽回看全部 100k 历史点，点击“跟随最新”平滑锁定窗口右缘）。
    - 每通道复用预分配 `Vec<[f64; 2]>` 调用 `WaveformStore::downsample_minmax` 送入 `egui_plot::Line`。
    - **双游标 A/B**：指针靠近游标屏幕 X 热区（`8 px`）或拖拽中动态设置 `plot = plot.allow_drag(false)` 拦截画布平移；实时跟随模式下游标按屏幕相对比例 `[0.0..=1.0]` 锚定，暂停模式锚定绝对时间；通过 `WaveformStore::snap_nearest` 吸附**原始采样缓冲**，在角标清晰展示 `A`、`B`、$\Delta X$、$\Delta Y$（主通道）与估算频率 $f = 1/\Delta X$。
- 在 `toolbar.rs` 与 `app.rs`：
  - 顶部新增协议热切换下拉（`Raw 透传` / `FireWater CSV` / `JustFloat 二进制`）与工作台布局预设一键切换（`纯串口` / `示波器` / `全能分栏`）。
  - `app.rs` 每帧以 `4 ms` 预算调用 `session.drain_waveform_with_budget` 写入 `WaveformStore`；状态栏新增 `decode_errors` 与 `waveform_dropped` 实时展示（`> 0` 时高亮告警）。

- [ ] **步骤 4：运行全量测试、Clippy 并 Commit**

运行：`cargo fmt --all -- --check && cargo test --workspace && cargo clippy --workspace --all-targets -- -D warnings`
预期：PASS

```bash
git add Cargo.toml Cargo.lock crates/app
git commit -m "feat(app): add 60fps real-time oscilloscope panel with Min-Max downsampling, dual cursors, and presets"
```

---

### 任务 6：M2 量化验收压测（`m2_waveform_stress`）、Release 构建与双主题实机验证

**文件：**
- 创建：`crates/transports/tests/m2_waveform_stress.rs`

- [ ] **步骤 1：编写 M2 全部三项量化验收集成压测**

在 `crates/transports/tests/m2_waveform_stress.rs` 编写：
1. `test_m2_justfloat_8ch_1khz_sustained_zero_error_zero_drop`：通过 `MockTransport` + `SessionEngine(ProtocolKind::JustFloat)` 推送 8 通道 `JustFloat` 连续 10,000 帧（等效 1kHz 10 秒全速推流），断言 `decode_errors == 0`、`waveform_dropped == 0`、`rx_dropped == 0`，且 `WaveformStore` 中样本与发射端正弦/余弦值逐点误差 `< 1e-5`。
2. `test_m2_mock_100k_samples_per_sec_bounded_memory_and_fast_minmax`：推送 8 通道共 100,000 帧至 `WaveformStore` 并连续 120 帧模拟 `1200 px` 视口 Min-Max 抽稀，断言 `store.len() <= 100_000` 且单帧 8 通道抽稀 P99 耗时 `< 8 ms`（远低于 `16.6 ms` 60fps 红线）。
3. `test_m2_baud_garble_recovers_within_two_frames_without_y_pollution`：先向 `SessionEngine(JustFloat)` 注入 80 KB 乱码 + 含 `NaN`/`Inf`/`1e38` 的伪造合法帧尾帧，再切回 5 帧正常 4 通道 `[1.0, 2.0, 3.0, 4.0]` 数据，断言恢复后第 2 帧内准确入库正常样本，且 `WaveformStore::y_bounds` 最大绝对值 `<= 10.0`（未被乱码污染）。

- [ ] **步骤 2：运行压测、全工作区测试、Clippy 与 Release 构建验证**

运行：`cargo fmt --all -- --check && cargo test --workspace -- --nocapture && cargo clippy --workspace --all-targets -- -D warnings && cargo build --release -p baudcraft-app`
预期：全部 PASS（`egui` 唯一 `0.38.0`、零告警、产出 `target/release/baudcraft-app.exe`）。

- [ ] **步骤 3：Commit**

```bash
git add crates/transports/tests/m2_waveform_stress.rs
git commit -m "test(transports): add M2 waveform throughput, 100k downsampling, and garble resync stress tests"
```
