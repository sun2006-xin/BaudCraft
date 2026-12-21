//! Top-level BaudCraft workbench controller: `egui_dock` layout, multi-viewport repaint wakeup,
//! non-blocking serial open/reconnect lifecycle, per-frame 4ms RX drain, and global shortcut guard.

use std::collections::HashSet;
use std::fs::File;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use baudcraft_core::{
    DataSource, DecodedEvent, DecodedFrameRecord, FrameHistoryStore, MAX_MACRO_IMPORT_BYTES,
    MAX_TEMPLATE_JSON_BYTES, MacroLibrary, PortInfo, ProtocolCodec, ProtocolKind, ProtocolTemplate,
    ReplayConfig, ReplayProgress, SerialConfig, TerminalBuffer, TimeSource, TransportError,
    TransportState, WaveformStore,
};
use baudcraft_protocols::try_create_codec_with_template;
use baudcraft_transports::{
    GenericTransportParts, RepaintHook, SessionCapacities, SessionEngine, SessionStatsSnapshot,
    SimDynamicReplyFn, SimHandle, TransportParts, enumerate_serial_ports, load_replay_records,
    open_replay_from_records, open_serial_transport, open_simulator_transport,
    summarize_replay_source,
};
use egui::{ViewportBuilder, ViewportId};
use egui_dock::{DockArea, DockState, NodeIndex, TabViewer};
use serde::{Deserialize, Serialize};

use crate::settings::{
    AppSettings, SettingsLoadOutcome, default_settings_path, load_settings, save_settings_atomic,
};

use crate::theme::{self, ThemeMode, ThemePalette};
use crate::ui::frame_inspector_panel::{
    FrameInspectorAction, FrameInspectorState, render_frame_inspector_panel,
};
use crate::ui::oscilloscope_panel::{
    HighlightedFrame, OscilloscopeAction, OscilloscopeState, export_waveform_csv,
    render_oscilloscope_panel,
};
use crate::ui::send_panel::{
    LineEnding, MAX_SEND_HISTORY, SendAction, SendMode, SendPanelState, record_history_with_mode,
    render_send_panel,
};
use crate::ui::simulator_panel::{
    MAX_SIM_SCENARIO_BYTES, SimOneShotFault, SimStreamConfig, SimulatorAction, SimulatorPanelState,
    SimulatorPanelView, SimulatorScenario, advance_sequence, compile_responder_rules,
    render_simulator_panel,
};
use crate::ui::status_bar::{
    DiskLogFormat, StatusBarAction, StatusBarState, StatusNotice, StatusSnapshot, render_status_bar,
};
use crate::ui::terminal_panel::{TerminalAction, TerminalPanelState, render_terminal_panel};
use crate::ui::toolbar::{
    AppTransportMode, ReplayToolbarView, SimulatorToolbarView, ToolbarAction, ToolbarState,
    render_toolbar,
};
use crate::win_dwm;

/// Maximum per-frame time budget spent draining queued RX chunks into [`TerminalBuffer`].
pub const FRAME_RX_DRAIN_BUDGET: Duration = Duration::from_millis(4);
/// Maximum per-frame time budget spent draining decoded waveform events into [`WaveformStore`].
pub const FRAME_WAVEFORM_DRAIN_BUDGET: Duration = Duration::from_millis(4);
/// Brief pause at natural EOF before UI-orchestrated replay looping resets and restarts from 0%.
const REPLAY_LOOP_EOF_DWELL: Duration = Duration::from_millis(150);

/// Dockable workbench panel identifiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PanelTab {
    Terminal,
    SendControl,
    Simulator,
    Oscilloscope,
    FrameInspector,
}

impl PanelTab {
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::Terminal => "收发终端",
            Self::SendControl => "发送控制",
            Self::Simulator => "模拟串口",
            Self::Oscilloscope => "波形显示器",
            Self::FrameInspector => "协议帧检视",
        }
    }

    #[must_use]
    pub fn secondary_viewport_id(self) -> ViewportId {
        match self {
            Self::Terminal => ViewportId::from_hash_of("baudcraft_detached_terminal_viewport"),
            Self::SendControl => ViewportId::from_hash_of("baudcraft_detached_send_viewport"),
            Self::Simulator => ViewportId::from_hash_of("baudcraft_detached_simulator_viewport"),
            Self::Oscilloscope => {
                ViewportId::from_hash_of("baudcraft_detached_oscilloscope_viewport")
            }
            Self::FrameInspector => {
                ViewportId::from_hash_of("baudcraft_detached_frame_inspector_viewport")
            }
        }
    }
}

/// One-click dockable workbench layout presets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum WorkspacePreset {
    SerialOnly,
    Oscilloscope,
    #[default]
    Workbench,
}

impl WorkspacePreset {
    pub const ALL: [Self; 3] = [Self::SerialOnly, Self::Oscilloscope, Self::Workbench];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::SerialOnly => "纯串口",
            Self::Oscilloscope => "波形显示",
            Self::Workbench => "全能分栏",
        }
    }
}

/// Thread-safe registry of all active `egui` viewports (always includes [`ViewportId::ROOT`]).
///
/// Shared with [`SessionEngine::set_repaint_hook`] so background RX/state threads wake every
/// root and secondary monitor window without requiring mouse hover.
#[derive(Debug, Clone)]
pub struct ViewportRegistry {
    ids: Arc<Mutex<HashSet<ViewportId>>>,
}

impl Default for ViewportRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ViewportRegistry {
    #[must_use]
    pub fn new() -> Self {
        let mut set = HashSet::new();
        set.insert(ViewportId::ROOT);
        Self {
            ids: Arc::new(Mutex::new(set)),
        }
    }

    pub fn register(&self, id: ViewportId) {
        let mut guard = self.ids.lock().unwrap_or_else(PoisonError::into_inner);
        guard.insert(id);
    }

    pub fn unregister(&self, id: ViewportId) {
        if id == ViewportId::ROOT {
            return;
        }
        let mut guard = self.ids.lock().unwrap_or_else(PoisonError::into_inner);
        guard.remove(&id);
    }

    #[must_use]
    pub fn snapshot(&self) -> Vec<ViewportId> {
        let guard = self.ids.lock().unwrap_or_else(PoisonError::into_inner);
        guard.iter().copied().collect()
    }
}

struct PendingOpen {
    attempt_id: u64,
    rx: std::sync::mpsc::Receiver<Result<(SerialConfig, TransportParts), TransportError>>,
}

struct PendingReplayOpen {
    attempt_id: u64,
    source_label: String,
    rx: std::sync::mpsc::Receiver<
        Result<(GenericTransportParts, Option<DataSource>), TransportError>,
    >,
}

/// Main `eframe::App` state for the BaudCraft Serial Workbench.
pub struct BaudCraftApp {
    app_mode: AppTransportMode,
    config: SerialConfig,
    protocol_kind: ProtocolKind,
    active_template: ProtocolTemplate,
    last_waveform_protocol: Option<ProtocolKind>,
    waveform_origin_ns: Option<u64>,
    waveform_origin_time_source: Option<TimeSource>,
    waveform_host_origin_ns: Option<u64>,
    waveform_device_last_raw_ns: Option<u64>,
    waveform_device_offset_ns: u64,
    waveform_last_synced_anchor: Option<(u64, u64)>,
    next_app_frame_id: u64,
    workspace_preset: WorkspacePreset,
    transport_state: TransportState,
    session: Option<SessionEngine>,
    sim_handle: Option<SimHandle>,
    sim_shared_seq: Arc<AtomicU64>,
    sim_pending_one_shot: Arc<Mutex<Option<SimOneShotFault>>>,
    sim_live_stream_config: Option<Arc<Mutex<SimStreamConfig>>>,
    sim_responder_config: Arc<Mutex<SimStreamConfig>>,
    sim_stream_limit_reached: Arc<AtomicU64>,
    sim_repaint_hook: Option<RepaintHook>,
    pending_open: Option<PendingOpen>,
    pending_replay_open: Option<PendingReplayOpen>,
    next_open_attempt_id: u64,
    replay_source_label: Option<String>,
    replay_data_source: Option<DataSource>,
    cached_replay_progress: Option<ReplayProgress>,
    replay_loop_enabled: bool,
    replay_loop_eof_since: Option<Instant>,
    terminal_buffer: TerminalBuffer,
    waveform_store: WaveformStore,
    frame_history: FrameHistoryStore,
    selected_frame_id: Option<u64>,
    toolbar_state: ToolbarState,
    terminal_state: TerminalPanelState,
    send_state: SendPanelState,
    simulator_state: SimulatorPanelState,
    oscilloscope_state: OscilloscopeState,
    frame_inspector_state: FrameInspectorState,
    status_state: StatusBarState,
    cached_stats: SessionStatsSnapshot,
    cached_log_dropped: u64,
    cached_log_errors: u64,
    cached_is_logging: bool,
    cached_periodic_running: bool,
    dock_state: DockState<PanelTab>,
    detached_tabs: HashSet<PanelTab>,
    active_viewports: ViewportRegistry,
    theme_mode: ThemeMode,
    settings_path: Option<PathBuf>,
    settings_dirty: bool,
    last_saved_settings: AppSettings,
    app_icon: Option<Arc<egui::IconData>>,
    main_hwnd: Option<isize>,
    dwm_sync_frames_remaining: u8,
}

impl BaudCraftApp {
    /// Creates the workbench app, loads persisted workspace settings, installs Windows CJK
    /// fallback fonts and active theme, synchronizes the Windows 11 DWM titlebar, and performs
    /// initial serial port discovery.
    #[must_use]
    pub fn new(cc: &eframe::CreationContext<'_>, app_icon: Option<Arc<egui::IconData>>) -> Self {
        let settings_path = default_settings_path();
        let (loaded_settings, startup_warning) = match load_settings(&settings_path) {
            SettingsLoadOutcome::Loaded(settings) => (settings, None),
            SettingsLoadOutcome::Missing => (AppSettings::default(), None),
            SettingsLoadOutcome::FallbackWithWarning { settings, warning } => {
                (settings, Some(warning))
            }
        };

        let theme_mode = loaded_settings.theme_mode;
        theme::install_from_creation_context(cc, theme_mode);

        let main_hwnd = win_dwm::extract_hwnd(cc);
        if let Some(hwnd) = main_hwnd {
            win_dwm::sync_window_titlebar_theme(hwnd, theme_mode);
        }
        win_dwm::sync_current_thread_windows_titlebar_theme(theme_mode);
        cc.egui_ctx
            .send_viewport_cmd(egui::ViewportCommand::SetTheme(
                theme_mode.to_system_theme(),
            ));

        let mut app = Self::from_loaded_settings(
            loaded_settings,
            Some(settings_path),
            app_icon,
            main_hwnd,
            // Re-sync DWM titlebar on the first two frames to guard against initial Win11 paint
            // or async `ViewportCommand::SetTheme` overwriting caption attributes.
            2,
        );

        app.refresh_ports();
        if let Some(warning) = startup_warning {
            app.status_state.notice = Some(StatusNotice::warning(warning));
        }
        app.last_saved_settings = app.capture_settings();
        app.settings_dirty = false;
        app
    }

    fn from_loaded_settings(
        settings: AppSettings,
        settings_path: Option<PathBuf>,
        app_icon: Option<Arc<egui::IconData>>,
        main_hwnd: Option<isize>,
        dwm_sync_frames_remaining: u8,
    ) -> Self {
        let workspace_preset = settings.workspace_preset;
        let active_template = settings.active_template;
        let frame_inspector_state = FrameInspectorState::from_template(&active_template);
        let simulator_state = SimulatorPanelState::from_template(&active_template);
        let sim_responder_config = Arc::new(Mutex::new(
            simulator_state.create_responder_snapshot(settings.protocol_kind, &active_template),
        ));

        let mut toolbar_state = ToolbarState::default();
        toolbar_state.sync_baud_from_config(settings.serial_config.baud_rate);
        toolbar_state.dtr_active = settings.serial_config.initial_dtr;
        toolbar_state.rts_active = settings.serial_config.initial_rts;

        let terminal_state = TerminalPanelState {
            display_mode: settings.terminal_display_mode,
            show_timestamp: settings.terminal_show_timestamp,
            auto_scroll: settings.terminal_auto_scroll,
            ..TerminalPanelState::default()
        };

        let mut history = settings.send_history;
        history.truncate(MAX_SEND_HISTORY);
        let mut history_modes = settings.send_history_modes;
        history_modes.resize(history.len(), SendMode::Ascii);
        let last_ascii_line_ending = if settings.send_mode == SendMode::Ascii {
            settings.send_line_ending
        } else {
            LineEnding::CrLf
        };
        let send_state = SendPanelState {
            mode: settings.send_mode,
            line_ending: settings.send_line_ending,
            last_ascii_line_ending,
            history,
            history_modes,
            macro_library: settings.macro_library,
            ..SendPanelState::default()
        };

        let mut app = Self {
            app_mode: AppTransportMode::default(),
            config: settings.serial_config,
            protocol_kind: settings.protocol_kind,
            active_template,
            last_waveform_protocol: None,
            waveform_origin_ns: None,
            waveform_origin_time_source: None,
            waveform_host_origin_ns: None,
            waveform_device_last_raw_ns: None,
            waveform_device_offset_ns: 0,
            waveform_last_synced_anchor: None,
            next_app_frame_id: 1,
            workspace_preset,
            transport_state: TransportState::Disconnected,
            session: None,
            sim_handle: None,
            sim_shared_seq: Arc::new(AtomicU64::new(0)),
            sim_pending_one_shot: Arc::new(Mutex::new(None)),
            sim_live_stream_config: None,
            sim_responder_config,
            sim_stream_limit_reached: Arc::new(AtomicU64::new(0)),
            sim_repaint_hook: None,
            pending_open: None,
            pending_replay_open: None,
            next_open_attempt_id: 1,
            replay_source_label: None,
            replay_data_source: None,
            cached_replay_progress: None,
            replay_loop_enabled: false,
            replay_loop_eof_since: None,
            terminal_buffer: TerminalBuffer::default(),
            waveform_store: WaveformStore::default(),
            frame_history: FrameHistoryStore::default(),
            selected_frame_id: None,
            toolbar_state,
            terminal_state,
            send_state,
            simulator_state,
            oscilloscope_state: OscilloscopeState::new(),
            frame_inspector_state,
            status_state: StatusBarState::default(),
            cached_stats: SessionStatsSnapshot::default(),
            cached_log_dropped: 0,
            cached_log_errors: 0,
            cached_is_logging: false,
            cached_periodic_running: false,
            dock_state: build_dock_preset(workspace_preset),
            detached_tabs: HashSet::new(),
            active_viewports: ViewportRegistry::new(),
            theme_mode: settings.theme_mode,
            settings_path,
            settings_dirty: false,
            last_saved_settings: AppSettings::default(),
            app_icon,
            main_hwnd,
            dwm_sync_frames_remaining,
        };
        app.last_saved_settings = app.capture_settings();
        app
    }

    /// Captures a serializable snapshot of all persisted workspace settings.
    #[must_use]
    pub fn capture_settings(&self) -> AppSettings {
        let mut send_history = self.send_state.history.clone();
        send_history.truncate(MAX_SEND_HISTORY);
        let mut send_history_modes = self.send_state.history_modes.clone();
        send_history_modes.resize(send_history.len(), SendMode::Ascii);
        AppSettings {
            schema_version: crate::settings::SETTINGS_SCHEMA_VERSION,
            theme_mode: self.theme_mode,
            workspace_preset: self.workspace_preset,
            serial_config: self.config.clone(),
            protocol_kind: self.protocol_kind,
            active_template: self.active_template.clone(),
            terminal_display_mode: self.terminal_state.display_mode,
            terminal_show_timestamp: self.terminal_state.show_timestamp,
            terminal_auto_scroll: self.terminal_state.auto_scroll,
            send_mode: self.send_state.mode,
            send_line_ending: self.send_state.line_ending,
            send_history,
            send_history_modes,
            macro_library: self.send_state.macro_library.clone(),
        }
    }

    /// Persists workspace settings atomically when a `settings_path` is configured.
    fn persist_settings_if_configured(&mut self) {
        let Some(ref path) = self.settings_path else {
            return;
        };
        let current = self.capture_settings();
        match save_settings_atomic(path, &current) {
            Ok(()) => {
                self.last_saved_settings = current;
                self.settings_dirty = false;
            }
            Err(err) => {
                self.settings_dirty = true;
                self.status_state.notice =
                    Some(StatusNotice::warning(format!("保存工作区配置失败: {err}")));
            }
        }
    }

    /// Persists workspace settings only if marked dirty or if any persisted field changed
    /// since the last load/save (so untouched corrupt files are never blindly overwritten).
    fn persist_settings_if_changed(&mut self) {
        if self.settings_path.is_none() {
            return;
        }
        let current = self.capture_settings();
        if self.settings_dirty || current != self.last_saved_settings {
            self.persist_settings_if_configured();
        }
    }

    /// Switches the active workbench theme, updating `egui` styles, native viewport theme commands
    /// across all active viewports, and Windows 11 DWM titlebar colors atomically.
    pub fn set_theme_mode(&mut self, ctx: &egui::Context, mode: ThemeMode) {
        self.theme_mode = mode;
        theme::apply_theme(ctx, mode);
        let sys_theme = mode.to_system_theme();
        for viewport_id in self.active_viewports.snapshot() {
            ctx.send_viewport_cmd_to(viewport_id, egui::ViewportCommand::SetTheme(sys_theme));
        }
        if let Some(hwnd) = self.main_hwnd {
            win_dwm::sync_window_titlebar_theme(hwnd, mode);
        }
        win_dwm::sync_current_thread_windows_titlebar_theme(mode);
        self.dwm_sync_frames_remaining = 2;
        self.settings_dirty = true;
        self.persist_settings_if_configured();
        self.request_repaint_all_viewports(ctx);
    }

    /// Toggles between [`ThemeMode::Light`] and [`ThemeMode::Dark`].
    pub fn toggle_theme(&mut self, ctx: &egui::Context) {
        self.set_theme_mode(ctx, self.theme_mode.toggled());
    }

    /// Detaches a dockable tab into a secondary OS viewport and schedules Win11 DWM titlebar sync
    /// so the newly created native window receives attributes 20/34/35/36 immediately.
    fn detach_tab(&mut self, ctx: &egui::Context, tab: PanelTab) {
        let is_new = self.detached_tabs.insert(tab);
        let viewport_id = tab.secondary_viewport_id();
        self.active_viewports.register(viewport_id);
        if is_new {
            ctx.send_viewport_cmd_to(
                viewport_id,
                egui::ViewportCommand::SetTheme(self.theme_mode.to_system_theme()),
            );
            self.dwm_sync_frames_remaining = self.dwm_sync_frames_remaining.max(2);
            self.request_repaint_all_viewports(ctx);
        }
    }

    /// Returns a detached tab to the dock when its secondary viewport closes.
    ///
    /// Idempotent: if the user closed the placeholder tab inside the dock while the window was
    /// detached, the tab is re-inserted into the focused leaf so it never silently disappears;
    /// if it is still docked, no duplicate is created.
    fn reattach_tab(&mut self, tab: PanelTab) {
        self.detached_tabs.remove(&tab);
        self.active_viewports
            .unregister(tab.secondary_viewport_id());
        if !dock_contains_tab(&self.dock_state, tab) {
            self.dock_state.push_to_focused_leaf(tab);
        }
    }

    fn build_repaint_hook(&self, ctx: &egui::Context) -> RepaintHook {
        let ctx_clone = ctx.clone();
        let registry = self.active_viewports.clone();
        Arc::new(move || {
            for viewport_id in registry.snapshot() {
                ctx_clone.request_repaint_of(viewport_id);
            }
        })
    }

    fn request_repaint_all_viewports(&self, ctx: &egui::Context) {
        for viewport_id in self.active_viewports.snapshot() {
            ctx.request_repaint_of(viewport_id);
        }
    }

    fn refresh_ports(&mut self) {
        match enumerate_serial_ports() {
            Ok(ports) => self.apply_refreshed_ports(ports),
            Err(err) => {
                self.status_state.notice =
                    Some(StatusNotice::error(format!("刷新串口列表失败: {err}")));
            }
        }
    }

    fn apply_refreshed_ports(&mut self, ports: Vec<PortInfo>) {
        if matches!(
            self.transport_state,
            TransportState::Connected | TransportState::Connecting
        ) {
            // While connected or connecting, refresh the observable port list only;
            // never mutate the active session's `config.port_name` or `last_connected_identity`.
            self.toolbar_state.ports = ports;
            return;
        }

        if let Some(migration_msg) = self
            .toolbar_state
            .apply_discovered_ports(ports, &mut self.config)
        {
            self.status_state.notice = Some(StatusNotice::info(migration_msg));
        }
    }

    fn initiate_connect(&mut self, ctx: &egui::Context) {
        if let Err(err) = self.toolbar_state.validate_baud_input() {
            self.status_state.notice = Some(StatusNotice::error(format!(
                "无法打开串口：波特率非法 ({err})"
            )));
            return;
        }
        if self.config.port_name.trim().is_empty() {
            self.status_state.notice = Some(StatusNotice::error(
                "无法打开串口：请先选择有效端口（可点击「刷新」扫描设备）",
            ));
            return;
        }

        // Tear down any previous session cleanly before starting a fresh connection
        self.shutdown_active_session();

        self.toolbar_state
            .capture_identity_for_port(&self.config.port_name);
        self.toolbar_state.dtr_active = self.config.initial_dtr;
        self.toolbar_state.rts_active = self.config.initial_rts;
        self.transport_state = TransportState::Connecting;
        self.status_state.notice = None;

        let attempt_id = self.next_open_attempt_id;
        self.next_open_attempt_id = self.next_open_attempt_id.saturating_add(1);

        let cfg = self.config.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let wakeup = self.build_repaint_hook(ctx);

        match thread::Builder::new()
            .name("baudcraft-open-port".to_string())
            .spawn(move || {
                let outcome = open_serial_transport(&cfg).map(|parts| (cfg, parts));
                if let Err(send_err) = tx.send(outcome) {
                    // Caller cancelled or exited before open completed; dropping the payload
                    // closes any opened OS handle cleanly.
                    drop(send_err);
                }
                wakeup();
            }) {
            Ok(_join_handle) => {
                self.pending_open = Some(PendingOpen { attempt_id, rx });
            }
            Err(err) => {
                let transport_err = TransportError::Io(format!("无法启动串口连接后台线程: {err}"));
                self.transport_state = TransportState::Error(transport_err.clone());
                self.status_state.notice = Some(StatusNotice::error(transport_err.to_string()));
            }
        }
    }

    fn disconnect(&mut self) {
        self.pending_open = None;
        self.shutdown_active_session();
        self.transport_state = TransportState::Disconnected;
        self.status_state.notice = Some(StatusNotice::info("已断开串口连接"));
    }

    fn reconnect(&mut self, ctx: &egui::Context) {
        self.app_mode = AppTransportMode::Serial;
        self.pending_open = None;
        self.pending_replay_open = None;
        self.replay_source_label = None;
        self.replay_data_source = None;
        self.cached_replay_progress = None;
        self.toolbar_state.replay_seek_draft = None;
        self.shutdown_active_session();

        let ports = match enumerate_serial_ports() {
            Ok(ports) => ports,
            Err(err) => {
                self.transport_state = TransportState::Error(err.clone());
                self.status_state.notice = Some(StatusNotice::error(format!(
                    "一键重连失败：枚举串口出错 ({err})"
                )));
                return;
            }
        };

        match self
            .toolbar_state
            .resolve_reconnect_target(ports, &mut self.config)
        {
            Ok((_resolved_port, migration_notice)) => {
                self.initiate_connect(ctx);
                if let Some(msg) = migration_notice
                    && matches!(self.transport_state, TransportState::Connecting)
                {
                    self.status_state.notice = Some(StatusNotice::info(msg));
                }
            }
            Err(msg) => {
                self.transport_state = TransportState::Error(TransportError::PortNotFound);
                self.status_state.notice = Some(StatusNotice::error(msg));
            }
        }
    }

    fn build_codec_for(
        &self,
        kind: ProtocolKind,
    ) -> Result<Option<Box<dyn ProtocolCodec>>, String> {
        try_create_codec_with_template(kind, Some(self.active_template.clone()))
    }

    fn simulator_toolbar_view(&self) -> SimulatorToolbarView {
        match self.sim_handle {
            Some(ref handle) if !handle.is_closed() => SimulatorToolbarView {
                active: true,
                streaming: handle.is_streaming(),
                stream_frames: self
                    .simulator_state
                    .manual_injected_frames
                    .saturating_add(handle.stream_frame_count()),
                tx_loopback: handle.tx_loopback(),
            },
            _ => SimulatorToolbarView {
                active: false,
                streaming: false,
                stream_frames: 0,
                tx_loopback: self.simulator_state.tx_loopback,
            },
        }
    }

    fn simulator_panel_view(&self) -> SimulatorPanelView {
        match self.sim_handle {
            Some(ref handle) if !handle.is_closed() => SimulatorPanelView {
                active: true,
                streaming: handle.is_streaming(),
                injected_frames: self
                    .simulator_state
                    .manual_injected_frames
                    .saturating_add(handle.stream_frame_count()),
                dropped_frames: handle.dropped_stream_frames(),
                responder_hits: handle.responder_hits(),
                responder_dropped: handle.responder_dropped(),
            },
            _ => SimulatorPanelView::default(),
        }
    }

    fn refresh_simulator_responder_config(&self) {
        let snapshot = self
            .simulator_state
            .create_responder_snapshot(self.protocol_kind, &self.active_template);
        let mut guard = self
            .sim_responder_config
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *guard = snapshot;
    }

    fn clear_simulator_one_shot(&self) {
        let mut guard = self
            .sim_pending_one_shot
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *guard = None;
    }

    fn purge_simulator_responder_for_swap(&self) {
        if let Some(ref sim) = self.sim_handle
            && !sim.is_closed()
        {
            sim.clear_responder_rules();
        }
    }

    fn sync_simulator_responder_rules(&mut self) {
        self.refresh_simulator_responder_config();
        let responder_cfg = Arc::clone(&self.sim_responder_config);
        let shared_seq = Arc::clone(&self.sim_shared_seq);
        let sim_start = self.simulator_state.sim_start_instant;
        let reply_tick = Arc::new(AtomicU64::new(0));
        let dynamic_builder: SimDynamicReplyFn = Arc::new(move |_tx: &[u8]| {
            let cfg = responder_cfg
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            let tick = reply_tick.fetch_add(1, Ordering::Relaxed);
            #[allow(clippy::cast_possible_truncation)]
            let elapsed_ms = sim_start.elapsed().as_millis() as u64;
            cfg.generate_dynamic_reply_frame(tick, &shared_seq, elapsed_ms)
        });

        match compile_responder_rules(&self.simulator_state.responder_rules, dynamic_builder) {
            Ok(compiled) => {
                self.simulator_state.responder_error = None;
                if let Some(ref sim) = self.sim_handle
                    && !sim.is_closed()
                    && let Err(err) = sim.set_responder_rules(compiled)
                {
                    let msg = format!("下发模拟串口应答规则失败: {err}");
                    self.simulator_state.responder_error = Some(msg.clone());
                    self.status_state.notice = Some(StatusNotice::error(msg));
                }
            }
            Err(err) => {
                self.simulator_state.responder_error = Some(err);
                if let Some(ref sim) = self.sim_handle
                    && !sim.is_closed()
                {
                    sim.clear_responder_rules();
                }
            }
        }
    }

    fn switch_transport_mode(&mut self, ctx: &egui::Context, mode: AppTransportMode) {
        if self.app_mode == mode {
            if mode == AppTransportMode::Simulator {
                if self.sim_handle.as_ref().is_none_or(SimHandle::is_closed) {
                    self.start_simulator_session(ctx);
                }
                focus_or_add_dock_tab(&mut self.dock_state, PanelTab::Simulator);
            }
            return;
        }
        self.pending_open = None;
        self.pending_replay_open = None;
        self.shutdown_active_session();
        self.replay_source_label = None;
        self.replay_data_source = None;
        self.cached_replay_progress = None;
        self.toolbar_state.replay_seek_draft = None;
        self.transport_state = TransportState::Disconnected;
        self.app_mode = mode;

        match mode {
            AppTransportMode::Serial => {
                self.status_state.notice = Some(StatusNotice::info("已切换至串口实时模式"));
            }
            AppTransportMode::Simulator => {
                if self.protocol_kind == ProtocolKind::Raw {
                    self.protocol_kind = ProtocolKind::CustomTemplate;
                }
                self.simulator_state
                    .sync_with_template(&self.active_template);
                self.start_simulator_session(ctx);
                focus_or_add_dock_tab(&mut self.dock_state, PanelTab::Simulator);
            }
            AppTransportMode::Replay => {
                self.status_state.notice = Some(StatusNotice::info("已切换至离线回放模式"));
            }
        }
    }

    fn start_simulator_session(&mut self, ctx: &egui::Context) {
        self.pending_open = None;
        self.pending_replay_open = None;
        self.shutdown_active_session();
        self.clear_waveform();
        self.app_mode = AppTransportMode::Simulator;
        self.simulator_state
            .sync_with_template(&self.active_template);

        let (parts, sim_handle) = open_simulator_transport();
        sim_handle.set_tx_loopback(self.simulator_state.tx_loopback);

        let session = SessionEngine::spawn_with_controls_log_and_source(
            parts,
            SessionCapacities::default(),
            None,
            DataSource::Simulator,
        );
        let repaint_hook = self.build_repaint_hook(ctx);
        session.set_repaint_hook(Some(Arc::clone(&repaint_hook)));
        self.sim_repaint_hook = Some(repaint_hook);

        let mut protocol_apply_err: Option<String> = None;
        if self.protocol_kind != ProtocolKind::Raw {
            match self.build_codec_for(self.protocol_kind) {
                Ok(codec) => {
                    if let Err(err) = session.set_codec(self.protocol_kind, codec) {
                        self.protocol_kind = session.active_protocol();
                        protocol_apply_err = Some(err.to_string());
                    }
                }
                Err(err) => {
                    self.protocol_kind = session.active_protocol();
                    protocol_apply_err = Some(err);
                }
            }
        }

        self.sim_shared_seq
            .store(self.simulator_state.next_sequence, Ordering::Release);
        self.sim_stream_limit_reached.store(0, Ordering::Release);
        {
            let mut guard = self
                .sim_pending_one_shot
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            *guard = None;
        }
        self.simulator_state.sim_start_instant = Instant::now();
        self.simulator_state.manual_injected_frames = 0;
        self.simulator_state.last_error = None;

        self.sim_handle = Some(sim_handle);
        self.sync_simulator_responder_rules();
        self.session = Some(session);
        self.transport_state = TransportState::Connected;
        self.cached_stats = SessionStatsSnapshot::default();
        self.cached_log_dropped = 0;
        self.cached_log_errors = 0;
        self.cached_is_logging = false;
        self.cached_periodic_running = false;
        self.status_state.notice = if let Some(err) = protocol_apply_err {
            Some(StatusNotice::error(format!(
                "模拟串口已启动，但应用协议失败: {err}"
            )))
        } else {
            Some(StatusNotice::info(format!(
                "模拟串口已就绪（协议：{}，可直接单帧注入或启动连续仿真）",
                protocol_kind_label(self.protocol_kind)
            )))
        };
        self.request_repaint_all_viewports(ctx);
    }

    fn stop_simulator_session(&mut self) {
        self.shutdown_active_session();
        self.simulator_state.next_sequence = self.sim_shared_seq.load(Ordering::Acquire);
        self.transport_state = TransportState::Disconnected;
        self.simulator_state.last_error = None;
        self.status_state.notice = Some(StatusNotice::info("已停止模拟串口会话"));
    }

    fn inject_current_simulator_frame(&mut self, ctx: &egui::Context) {
        let Some(ref sim) = self.sim_handle else {
            let msg = "模拟串口尚未启动，请先点击「启动模拟串口」";
            self.simulator_state.last_error = Some(msg.to_string());
            self.status_state.notice = Some(StatusNotice::warning(msg));
            return;
        };
        if sim.is_closed() {
            let msg = "模拟串口会话已关闭，请重新启动模拟串口";
            self.simulator_state.last_error = Some(msg.to_string());
            self.status_state.notice = Some(StatusNotice::warning(msg));
            return;
        }
        if sim.is_streaming() {
            self.status_state.notice = Some(StatusNotice::warning(
                "连续仿真运行中，请使用流中瞬时注入按钮或先停止仿真后再单步发送",
            ));
            return;
        }

        let seq = self.simulator_state.next_sequence;
        let ts_ms = self.simulator_state.effective_timestamp_ms();
        let preview = match self.simulator_state.build_preview(
            self.protocol_kind,
            &self.active_template,
            self.simulator_state.manual_tick,
            seq,
            ts_ms,
            None,
        ) {
            Ok(p) => p,
            Err(err) => {
                self.simulator_state.last_error = Some(err.clone());
                self.status_state.notice =
                    Some(StatusNotice::error(format!("构造模拟帧失败: {err}")));
                return;
            }
        };

        if preview.wire_bytes.is_empty() {
            let msg = "当前构造帧为空（请填写原始 Hex 或切换至协议模板）";
            self.simulator_state.last_error = Some(msg.to_string());
            self.status_state.notice = Some(StatusNotice::warning(msg));
            return;
        }

        let inject_res = if self.simulator_state.split_frame_enabled {
            sim.inject_split(&preview.wire_bytes, self.simulator_state.split_at_byte)
        } else {
            sim.inject_bytes(&preview.wire_bytes)
        };

        match inject_res {
            Ok(_) => {
                self.simulator_state.last_error = None;
                self.simulator_state.manual_tick = self.simulator_state.manual_tick.wrapping_add(1);
                self.simulator_state.manual_injected_frames = self
                    .simulator_state
                    .manual_injected_frames
                    .saturating_add(1);
                if self.simulator_state.auto_increment_seq
                    && self.protocol_kind == ProtocolKind::CustomTemplate
                {
                    let step = match self.simulator_state.active_fault_injection() {
                        baudcraft_protocols::FaultInjection::SkipSequence(delta) => {
                            delta.saturating_add(1)
                        }
                        baudcraft_protocols::FaultInjection::CoalesceSticky { count } => {
                            count.clamp(
                                baudcraft_protocols::MIN_COALESCE_STICKY_COUNT,
                                baudcraft_protocols::MAX_COALESCE_STICKY_COUNT,
                            ) as u64
                        }
                        _ => 1,
                    };
                    let next_seq = advance_sequence(seq, step, self.active_template.seq_modulus);
                    self.simulator_state.next_sequence = next_seq;
                    self.sim_shared_seq.store(next_seq, Ordering::Release);
                }
                self.request_repaint_all_viewports(ctx);
            }
            Err(err) => {
                let msg = format!("注入模拟帧失败: {err}");
                self.simulator_state.last_error = Some(msg.clone());
                self.status_state.notice = Some(StatusNotice::error(msg));
            }
        }
    }

    fn launch_simulator_chunk_stream(
        &mut self,
        snapshot: SimStreamConfig,
        wakeup: Option<RepaintHook>,
    ) -> Result<(), TransportError> {
        let Some(ref sim) = self.sim_handle else {
            return Err(TransportError::Disconnected(
                "simulator transport not started".to_string(),
            ));
        };
        let interval_ms = snapshot.interval_ms;
        let shared_cfg = Arc::new(Mutex::new(snapshot));
        let worker_cfg = Arc::clone(&shared_cfg);
        self.refresh_simulator_responder_config();
        self.sim_shared_seq
            .store(self.simulator_state.next_sequence, Ordering::Release);
        self.sim_stream_limit_reached.store(0, Ordering::Release);
        self.clear_simulator_one_shot();

        let shared_seq = Arc::clone(&self.sim_shared_seq);
        let pending_one_shot = Arc::clone(&self.sim_pending_one_shot);
        let limit_reached = Arc::clone(&self.sim_stream_limit_reached);
        let sim_start = self.simulator_state.sim_start_instant;
        let mut emitted_in_run: u64 = 0;

        sim.start_chunk_stream(
            Duration::from_millis(interval_ms),
            Box::new(move |tick| {
                let cfg = worker_cfg
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone();
                let max_frames = cfg.max_stream_frames;
                if max_frames > 0 && emitted_in_run >= max_frames {
                    limit_reached.store(max_frames, Ordering::Release);
                    if let Some(ref hook) = wakeup {
                        hook();
                    }
                    return Vec::new();
                }
                #[allow(clippy::cast_possible_truncation)]
                let elapsed_ms = sim_start.elapsed().as_millis() as u64;
                let chunks =
                    cfg.generate_tick_chunks(tick, &shared_seq, &pending_one_shot, elapsed_ms);
                if !chunks.is_empty() {
                    emitted_in_run = emitted_in_run.saturating_add(1);
                    if max_frames > 0 && emitted_in_run >= max_frames {
                        limit_reached.store(max_frames, Ordering::Release);
                        if let Some(ref hook) = wakeup {
                            hook();
                        }
                    }
                }
                chunks
            }),
        )?;

        self.sim_live_stream_config = Some(shared_cfg);
        self.simulator_state.last_error = None;
        Ok(())
    }

    fn start_simulator_stream(&mut self, ctx: &egui::Context) {
        let Some(ref sim) = self.sim_handle else {
            let msg = "启动连续仿真失败：模拟串口尚未启动";
            self.simulator_state.last_error = Some(msg.to_string());
            self.status_state.notice = Some(StatusNotice::warning(msg));
            return;
        };
        if sim.is_closed() {
            let msg = "启动连续仿真失败：模拟串口会话已关闭";
            self.simulator_state.last_error = Some(msg.to_string());
            self.status_state.notice = Some(StatusNotice::warning(msg));
            return;
        }

        let snapshot = match self
            .simulator_state
            .create_stream_snapshot(self.protocol_kind, &self.active_template)
        {
            Ok(snap) => snap,
            Err(err) => {
                self.simulator_state.last_error = Some(err.clone());
                self.status_state.notice =
                    Some(StatusNotice::error(format!("启动连续仿真失败: {err}")));
                return;
            }
        };

        let interval_ms = snapshot.interval_ms;
        let max_frames_label = snapshot.max_stream_frames;
        let wakeup = self.build_repaint_hook(ctx);
        self.sim_repaint_hook = Some(Arc::clone(&wakeup));

        match self.launch_simulator_chunk_stream(snapshot, Some(wakeup)) {
            Ok(()) => {
                let limit_suffix = if max_frames_label > 0 {
                    format!("，上限 {max_frames_label} 帧")
                } else {
                    String::new()
                };
                self.status_state.notice = Some(StatusNotice::info(format!(
                    "已启动连续仿真（周期 {interval_ms} ms{limit_suffix}，协议：{}）",
                    protocol_kind_label(self.protocol_kind)
                )));
                self.request_repaint_all_viewports(ctx);
            }
            Err(err) => {
                self.sim_live_stream_config = None;
                let msg = format!("启动连续仿真失败: {err}");
                self.simulator_state.last_error = Some(msg.clone());
                self.status_state.notice = Some(StatusNotice::error(msg));
            }
        }
    }

    fn stop_simulator_stream(&mut self) {
        self.stop_simulator_stream_with_notice(None);
    }

    fn stop_simulator_stream_with_notice(&mut self, custom_notice: Option<String>) {
        if let Some(ref sim) = self.sim_handle {
            sim.stop_stream();
        }
        // Clear limit flag strictly AFTER joining the stream worker thread.
        self.sim_stream_limit_reached.store(0, Ordering::Release);
        self.sim_live_stream_config = None;
        self.simulator_state.next_sequence = self.sim_shared_seq.load(Ordering::Acquire);
        self.status_state.notice = Some(StatusNotice::info(
            custom_notice.unwrap_or_else(|| "已停止连续仿真".to_string()),
        ));
    }

    fn pause_simulator_stream_for_swap(&mut self) -> bool {
        let Some(ref sim) = self.sim_handle else {
            return false;
        };
        if !sim.is_streaming() || sim.is_closed() {
            return false;
        }
        sim.stop_stream();
        // Clear limit flag strictly AFTER joining the stream worker thread.
        self.sim_stream_limit_reached.store(0, Ordering::Release);
        self.sim_live_stream_config = None;
        self.simulator_state.next_sequence = self.sim_shared_seq.load(Ordering::Acquire);
        true
    }

    fn restart_simulator_stream_after_swap(&mut self, was_streaming: bool) -> Result<(), String> {
        if !was_streaming {
            return Ok(());
        }
        let Some(ref sim) = self.sim_handle else {
            return Ok(());
        };
        if sim.is_closed() {
            return Ok(());
        }

        match self
            .simulator_state
            .create_stream_snapshot(self.protocol_kind, &self.active_template)
        {
            Ok(snapshot) => {
                let wakeup = self.sim_repaint_hook.clone();
                match self.launch_simulator_chunk_stream(snapshot, wakeup) {
                    Ok(()) => Ok(()),
                    Err(err) => {
                        if let Some(ref sim) = self.sim_handle {
                            sim.stop_stream();
                        }
                        self.sim_stream_limit_reached.store(0, Ordering::Release);
                        self.sim_live_stream_config = None;
                        let msg = format!("按新协议热重启连续仿真失败: {err}");
                        self.simulator_state.last_error = Some(msg.clone());
                        Err(msg)
                    }
                }
            }
            Err(err) => {
                sim.stop_stream();
                self.sim_stream_limit_reached.store(0, Ordering::Release);
                self.sim_live_stream_config = None;
                self.simulator_state.last_error = Some(err.clone());
                Err(err)
            }
        }
    }

    fn import_simulator_scenario(&mut self, ctx: &egui::Context, path: PathBuf) {
        let display_path = path.display().to_string();
        let file = match File::open(&path) {
            Ok(f) => f,
            Err(err) => {
                self.status_state.notice = Some(StatusNotice::error(format!(
                    "导入仿真场景失败：无法打开文件 {display_path} ({err})"
                )));
                return;
            }
        };
        let mut raw = Vec::new();
        let limit = MAX_SIM_SCENARIO_BYTES.saturating_add(1);
        if let Err(err) = file.take(limit).read_to_end(&mut raw) {
            self.status_state.notice = Some(StatusNotice::error(format!(
                "导入仿真场景失败：读取文件 {display_path} 出错 ({err})"
            )));
            return;
        }
        if (raw.len() as u64) > MAX_SIM_SCENARIO_BYTES {
            self.status_state.notice = Some(StatusNotice::error(format!(
                "导入仿真场景失败：文件 {display_path} 超出最大限制 ({MAX_SIM_SCENARIO_BYTES} 字节)"
            )));
            return;
        }
        let text = match String::from_utf8(raw) {
            Ok(s) => s,
            Err(err) => {
                self.status_state.notice = Some(StatusNotice::error(format!(
                    "导入仿真场景失败：{display_path} 不是有效的 UTF-8 文本 ({err})"
                )));
                return;
            }
        };
        let scenario = match SimulatorScenario::from_json_str(&text) {
            Ok(s) => s,
            Err(err) => {
                self.status_state.notice = Some(StatusNotice::error(format!(
                    "导入仿真场景失败 ({display_path}): {err}"
                )));
                return;
            }
        };

        let target_protocol = scenario.protocol_kind;
        let target_template = scenario
            .template
            .clone()
            .unwrap_or_else(|| self.active_template.clone());

        // Transactional validation & codec build BEFORE mutating any existing state
        let codec =
            match try_create_codec_with_template(target_protocol, Some(target_template.clone())) {
                Ok(c) => c,
                Err(err) => {
                    self.status_state.notice = Some(StatusNotice::error(format!(
                        "导入仿真场景「{}」失败（构建解码器错误）: {err}",
                        scenario.name
                    )));
                    return;
                }
            };

        let was_sim_streaming = self.pause_simulator_stream_for_swap();
        self.purge_simulator_responder_for_swap();
        if let Some(ref session) = self.session
            && let Err(err) = session.set_codec(target_protocol, codec)
        {
            self.sync_simulator_responder_rules();
            let mut msg = format!("导入仿真场景「{}」切换解码器失败: {err}", scenario.name);
            if let Err(stream_err) = self.restart_simulator_stream_after_swap(was_sim_streaming) {
                msg.push_str(&format!("（且恢复连续仿真失败：{stream_err}）"));
            }
            self.status_state.notice = Some(StatusNotice::error(msg));
            return;
        }

        if scenario.template.is_some() {
            self.active_template = target_template;
            self.frame_inspector_state
                .sync_from_template(&self.active_template);
        }
        self.protocol_kind = target_protocol;
        self.simulator_state
            .apply_scenario(&scenario, &self.active_template);
        self.clear_waveform();
        self.clear_simulator_one_shot();

        if let Some(ref sim) = self.sim_handle
            && !sim.is_closed()
        {
            sim.set_tx_loopback(self.simulator_state.tx_loopback);
            self.sim_shared_seq
                .store(self.simulator_state.next_sequence, Ordering::Release);
        }
        self.sync_simulator_responder_rules();

        let stream_restart_res = self.restart_simulator_stream_after_swap(was_sim_streaming);
        self.status_state.notice = match stream_restart_res {
            Ok(()) => Some(StatusNotice::info(format!(
                "已导入仿真场景「{}」（协议：{}，种子：{}）",
                scenario.name,
                protocol_kind_label(self.protocol_kind),
                scenario.prng_seed
            ))),
            Err(stream_err) => Some(StatusNotice::warning(format!(
                "已导入仿真场景「{}」，但已暂停连续仿真：{stream_err}",
                scenario.name
            ))),
        };
        self.settings_dirty = true;
        self.persist_settings_if_configured();
        self.request_repaint_all_viewports(ctx);
    }

    fn export_simulator_scenario(&mut self, path: PathBuf) {
        let display_path = path.display().to_string();
        let scenario = self
            .simulator_state
            .to_scenario(self.protocol_kind, &self.active_template);
        match scenario.to_json_pretty() {
            Ok(json) => match std::fs::write(&path, json) {
                Ok(()) => {
                    self.status_state.notice = Some(StatusNotice::info(format!(
                        "已导出仿真场景「{}」至 {display_path}",
                        scenario.name
                    )));
                }
                Err(err) => {
                    self.status_state.notice = Some(StatusNotice::error(format!(
                        "导出仿真场景至 {display_path} 失败: {err}"
                    )));
                }
            },
            Err(err) => {
                self.status_state.notice = Some(StatusNotice::error(format!(
                    "导出仿真场景失败（当前仿真配置校验未通过）: {err}"
                )));
            }
        }
    }

    fn handle_simulator_actions(&mut self, ctx: &egui::Context, actions: Vec<SimulatorAction>) {
        for action in actions {
            match action {
                SimulatorAction::StartSimulator => {
                    self.start_simulator_session(ctx);
                }
                SimulatorAction::StopSimulator => {
                    self.stop_simulator_session();
                }
                SimulatorAction::InjectCurrentFrame => {
                    self.inject_current_simulator_frame(ctx);
                }
                SimulatorAction::StartStream => {
                    self.start_simulator_stream(ctx);
                }
                SimulatorAction::StopStream => {
                    self.stop_simulator_stream();
                }
                SimulatorAction::SyncLiveStreamConfig => {
                    self.refresh_simulator_responder_config();
                    if let Some(shared_cfg) = self.sim_live_stream_config.as_ref() {
                        match self
                            .simulator_state
                            .create_stream_snapshot(self.protocol_kind, &self.active_template)
                        {
                            Ok(new_cfg) => {
                                let mut guard =
                                    shared_cfg.lock().unwrap_or_else(PoisonError::into_inner);
                                *guard = new_cfg;
                                self.simulator_state.last_error = None;
                            }
                            Err(err) => {
                                self.simulator_state.last_error =
                                    Some(format!("实时参数暂未生效（保持上次有效配置）：{err}"));
                            }
                        }
                    }
                }
                SimulatorAction::SetNextSequence(seq) => {
                    self.simulator_state.next_sequence = seq;
                    if !self
                        .sim_handle
                        .as_ref()
                        .is_some_and(SimHandle::is_streaming)
                    {
                        self.sim_shared_seq.store(seq, Ordering::Release);
                        self.refresh_simulator_responder_config();
                    }
                }
                SimulatorAction::TriggerOneShotFault(fault) => {
                    let label = match &fault {
                        SimOneShotFault::SkipSequence(d) => format!("跳序号 (+{d})"),
                        SimOneShotFault::CorruptChecksum => "破坏校验".to_string(),
                        SimOneShotFault::PrependNoise => "前置噪声".to_string(),
                        SimOneShotFault::SplitHalf => "半包拆包".to_string(),
                        SimOneShotFault::CoalesceSticky(n) => format!("粘包 ({n} 帧)"),
                        SimOneShotFault::DuplicateFrame => "重复帧".to_string(),
                        SimOneShotFault::DataSpike {
                            field_name,
                            override_value,
                        } => format!("合法CRC突跳 ({field_name}={override_value})"),
                    };
                    {
                        let mut guard = self
                            .sim_pending_one_shot
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner);
                        *guard = Some(fault);
                    }
                    self.status_state.notice = Some(StatusNotice::info(format!(
                        "已排队流中瞬时故障：{label}（将在下一仿真帧注入）"
                    )));
                    self.request_repaint_all_viewports(ctx);
                }
                SimulatorAction::TriggerDisconnect => {
                    if let Some(ref sim) = self.sim_handle
                        && !sim.is_closed()
                    {
                        sim.trigger_disconnect("用户触发模拟断线");
                        self.sim_live_stream_config = None;
                        self.sim_stream_limit_reached.store(0, Ordering::Release);
                        self.status_state.notice = Some(StatusNotice::warning(
                            "已触发模拟断线故障，正在回收虚拟会话",
                        ));
                        self.request_repaint_all_viewports(ctx);
                    } else {
                        self.status_state.notice =
                            Some(StatusNotice::warning("触发模拟断线失败：模拟串口尚未启动"));
                    }
                }
                SimulatorAction::SetTxLoopback(enabled) => {
                    self.simulator_state.tx_loopback = enabled;
                    if let Some(ref sim) = self.sim_handle {
                        sim.set_tx_loopback(enabled);
                    }
                    let msg = if enabled {
                        "已开启模拟串口 TX→RX 环回（发送控制区发出的数据将直接回显到 RX）"
                    } else {
                        "已关闭模拟串口 TX→RX 环回"
                    };
                    self.status_state.notice = Some(StatusNotice::info(msg));
                }
                SimulatorAction::InjectManualRx { bytes, split, mode } => {
                    let Some(ref sim) = self.sim_handle else {
                        self.status_state.notice =
                            Some(StatusNotice::warning("手动注入 RX 失败：请先启动模拟串口"));
                        continue;
                    };
                    let res = if split {
                        sim.inject_split(&bytes, self.simulator_state.split_at_byte)
                    } else {
                        sim.inject_bytes(&bytes)
                    };
                    match res {
                        Ok(n) => {
                            self.simulator_state.last_error = None;
                            self.simulator_state.manual_injected_frames = self
                                .simulator_state
                                .manual_injected_frames
                                .saturating_add(1);
                            self.status_state.notice = Some(StatusNotice::info(format!(
                                "已{}注入 {n} 字节 ({}) 至模拟串口 RX",
                                if split { "拆包" } else { "" },
                                mode.label()
                            )));
                            self.request_repaint_all_viewports(ctx);
                        }
                        Err(err) => {
                            let msg = format!("手动注入 RX 失败: {err}");
                            self.simulator_state.last_error = Some(msg.clone());
                            self.status_state.notice = Some(StatusNotice::error(msg));
                        }
                    }
                }
                SimulatorAction::SyncResponderRules => {
                    self.sync_simulator_responder_rules();
                }
                SimulatorAction::ImportScenario(path) => {
                    self.import_simulator_scenario(ctx, path);
                }
                SimulatorAction::ExportScenario(path) => {
                    self.export_simulator_scenario(path);
                }
                SimulatorAction::SwitchProtocol(kind) => {
                    self.apply_protocol_selection(kind);
                }
                SimulatorAction::CopyPreviewHex(hex) => {
                    let len = hex.len();
                    ctx.copy_text(hex);
                    self.status_state.notice = Some(StatusNotice::info(format!(
                        "已复制预览线缆 Hex（{len} 字符）到剪贴板"
                    )));
                }
            }
        }
    }

    fn is_replay_read_only(&self) -> bool {
        self.app_mode == AppTransportMode::Replay
            || self
                .session
                .as_ref()
                .is_some_and(|s| s.replay_control().is_some())
    }

    fn overlay_replay_loop_flag(&self, mut progress: ReplayProgress) -> ReplayProgress {
        progress.loop_enabled = self.replay_loop_enabled;
        progress
    }

    fn initiate_open_replay_file(&mut self, ctx: &egui::Context, path: PathBuf) {
        self.app_mode = AppTransportMode::Replay;
        self.pending_open = None;
        self.pending_replay_open = None;
        self.shutdown_active_session();
        self.replay_source_label = None;
        self.replay_data_source = None;
        self.cached_replay_progress = None;
        self.toolbar_state.replay_seek_draft = None;
        self.transport_state = TransportState::Disconnected;

        let source_label = path
            .file_name()
            .and_then(|n| n.to_str())
            .map_or_else(|| path.display().to_string(), ToString::to_string);
        self.status_state.notice = Some(StatusNotice::info(format!(
            "正在后台加载录制文件 {source_label}..."
        )));

        let attempt_id = self.next_open_attempt_id;
        self.next_open_attempt_id = self.next_open_attempt_id.saturating_add(1);

        let replay_cfg = ReplayConfig {
            path: path.to_string_lossy().into_owned(),
            // Keep underlying transport non-looping so UI orchestrates atomic cycle resets at EOF.
            loop_enabled: false,
            ..ReplayConfig::default()
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let wakeup = self.build_repaint_hook(ctx);

        match thread::Builder::new()
            .name("baudcraft-load-replay".to_string())
            .spawn(move || {
                let outcome = replay_cfg
                    .validate()
                    .and_then(|()| {
                        load_replay_records(Path::new(replay_cfg.path.trim()), &replay_cfg)
                    })
                    .and_then(|records| {
                        let source = summarize_replay_source(&records);
                        open_replay_from_records(records, &replay_cfg).map(|parts| (parts, source))
                    });
                if let Err(send_err) = tx.send(outcome) {
                    drop(send_err);
                }
                wakeup();
            }) {
            Ok(_join_handle) => {
                self.pending_replay_open = Some(PendingReplayOpen {
                    attempt_id,
                    source_label,
                    rx,
                });
            }
            Err(err) => {
                self.transport_state = TransportState::Disconnected;
                self.status_state.notice = Some(StatusNotice::error(format!(
                    "无法启动录制文件加载线程: {err}"
                )));
            }
        }
    }

    fn activate_replay_session(
        &mut self,
        ctx: &egui::Context,
        source_label: String,
        parts: GenericTransportParts,
        replay_data_source: Option<DataSource>,
        auto_play: bool,
    ) {
        self.pending_open = None;
        self.pending_replay_open = None;
        self.shutdown_active_session();
        self.clear_waveform();
        self.terminal_buffer.clear();
        self.terminal_state.selection.clear();

        let session = SessionEngine::spawn_with_controls_log_and_source(
            parts,
            SessionCapacities::default(),
            None,
            DataSource::Replay,
        );
        let repaint_hook = self.build_repaint_hook(ctx);
        session.set_repaint_hook(Some(Arc::clone(&repaint_hook)));
        self.sim_repaint_hook = Some(repaint_hook);

        let mut protocol_apply_err: Option<String> = None;
        if self.protocol_kind != ProtocolKind::Raw {
            match self.build_codec_for(self.protocol_kind) {
                Ok(codec) => {
                    if let Err(err) = session.set_codec(self.protocol_kind, codec) {
                        self.protocol_kind = session.active_protocol();
                        protocol_apply_err = Some(err.to_string());
                    }
                }
                Err(err) => {
                    self.protocol_kind = session.active_protocol();
                    protocol_apply_err = Some(err);
                }
            }
        }

        if let Some(ctrl) = session.replay_control() {
            if auto_play {
                ctrl.play();
            }
            self.cached_replay_progress = Some(self.overlay_replay_loop_flag(ctrl.progress()));
        } else {
            self.cached_replay_progress = None;
        }

        self.replay_source_label = Some(source_label.clone());
        self.replay_data_source = replay_data_source;
        self.toolbar_state.replay_seek_draft = None;
        self.session = Some(session);
        self.transport_state = TransportState::Connected;
        self.cached_stats = SessionStatsSnapshot::default();
        self.cached_log_dropped = 0;
        self.cached_log_errors = 0;
        self.cached_is_logging = false;
        self.cached_periodic_running = false;
        self.status_state.notice = if let Some(err) = protocol_apply_err {
            Some(StatusNotice::error(format!(
                "已加载离线回放「{source_label}」，但应用协议失败: {err}"
            )))
        } else {
            Some(StatusNotice::info(format!(
                "已启动离线回放：{source_label}"
            )))
        };
        self.request_repaint_all_viewports(ctx);
    }

    fn seek_replay(&mut self, ratio: f64) -> bool {
        self.replay_loop_eof_since = None;
        let clamped = ratio.clamp(0.0, 1.0);
        let Some(ref session) = self.session else {
            return false;
        };
        let Some(ctrl) = session.replay_control() else {
            return false;
        };
        let was_playing = ctrl.is_playing();
        ctrl.pause();

        if let Err(err) = ctrl.seek_ratio(clamped) {
            if was_playing {
                ctrl.play();
            }
            self.status_state.notice =
                Some(StatusNotice::error(format!("回放进度跳转失败: {err}")));
            return false;
        }

        // Rebuild a fresh codec so decoder parser state / sequence trackers reset cleanly and
        // `SessionEngine::set_codec` bumps `active_codec_gen`, discarding any pre-seek events.
        let codec_reset_err = match self.build_codec_for(self.protocol_kind) {
            Ok(fresh_codec) => session
                .set_codec(self.protocol_kind, fresh_codec)
                .err()
                .map(|e| e.to_string()),
            Err(err) => Some(err),
        };

        self.clear_waveform();
        self.toolbar_state.replay_seek_draft = None;

        if was_playing {
            ctrl.play();
        }
        self.cached_replay_progress = Some(self.overlay_replay_loop_flag(ctrl.progress()));

        if let Some(err) = codec_reset_err {
            self.status_state.notice = Some(StatusNotice::error(format!(
                "回放跳转后重置协议解码器失败: {err}"
            )));
        }
        true
    }

    fn close_replay_session(&mut self) {
        self.pending_replay_open = None;
        self.shutdown_active_session();
        self.replay_source_label = None;
        self.replay_data_source = None;
        self.cached_replay_progress = None;
        self.toolbar_state.replay_seek_draft = None;
        self.transport_state = TransportState::Disconnected;
        self.status_state.notice = Some(StatusNotice::info("已关闭离线回放"));
    }

    fn apply_custom_template(&mut self, template: ProtocolTemplate) {
        if let Err(err) = template.validate() {
            let msg = format!("模板校验失败: {err}");
            self.frame_inspector_state.draft_error = Some(msg.clone());
            self.status_state.notice = Some(StatusNotice::error(msg));
            return;
        }
        let template_name = template.name.clone();

        // Two-phase transactional commit: build codec and hot-switch active session BEFORE mutating
        // `active_template`, `protocol_kind`, editor draft state, or waveform/frame history.
        let codec = match try_create_codec_with_template(
            ProtocolKind::CustomTemplate,
            Some(template.clone()),
        ) {
            Ok(codec) => codec,
            Err(err) => {
                let msg = format!("构建模板「{template_name}」解码器失败: {err}");
                self.frame_inspector_state.draft_error = Some(msg.clone());
                self.status_state.notice = Some(StatusNotice::error(msg));
                return;
            }
        };

        // Stop any running simulator stream and purge pending delayed responder replies BEFORE
        // installing the new codec so no old-template frame can leak into the new TemplateCodec.
        let was_sim_streaming = self.pause_simulator_stream_for_swap();
        self.purge_simulator_responder_for_swap();
        if let Some(ref session) = self.session
            && let Err(err) = session.set_codec(ProtocolKind::CustomTemplate, codec)
        {
            self.sync_simulator_responder_rules();
            let mut msg = format!("热切换模板「{template_name}」失败: {err}");
            if let Err(stream_err) = self.restart_simulator_stream_after_swap(was_sim_streaming) {
                msg.push_str(&format!("（且恢复连续仿真失败：{stream_err}）"));
            }
            self.frame_inspector_state.draft_error = Some(msg.clone());
            self.status_state.notice = Some(StatusNotice::error(msg));
            return;
        }

        self.active_template = template;
        self.protocol_kind = ProtocolKind::CustomTemplate;
        self.frame_inspector_state
            .sync_from_template(&self.active_template);
        self.simulator_state
            .sync_with_template(&self.active_template);
        self.clear_simulator_one_shot();
        self.sync_simulator_responder_rules();
        self.clear_waveform();
        let stream_restart_res = self.restart_simulator_stream_after_swap(was_sim_streaming);
        let base_notice = if self.session.is_some() {
            format!("已应用自定义协议模板「{template_name}」并热切换解码器")
        } else {
            format!("已应用自定义协议模板「{template_name}」（打开串口或模拟串口后自动生效）")
        };
        self.status_state.notice = match stream_restart_res {
            Ok(()) => Some(StatusNotice::info(base_notice)),
            Err(stream_err) => Some(StatusNotice::warning(format!(
                "{base_notice}，但已暂停连续仿真：{stream_err}"
            ))),
        };
        self.settings_dirty = true;
        self.persist_settings_if_configured();
    }

    fn import_template_json(&mut self, path: PathBuf) {
        let display_path = path.display().to_string();
        let file = match File::open(&path) {
            Ok(f) => f,
            Err(err) => {
                self.status_state.notice = Some(StatusNotice::error(format!(
                    "导入协议模板失败：无法打开文件 {display_path} ({err})"
                )));
                return;
            }
        };
        let mut raw = Vec::new();
        let limit = (MAX_TEMPLATE_JSON_BYTES as u64).saturating_add(1);
        if let Err(err) = file.take(limit).read_to_end(&mut raw) {
            self.status_state.notice = Some(StatusNotice::error(format!(
                "导入协议模板失败：读取文件 {display_path} 出错 ({err})"
            )));
            return;
        }
        if raw.len() > MAX_TEMPLATE_JSON_BYTES {
            self.status_state.notice = Some(StatusNotice::error(format!(
                "导入协议模板失败：文件 {display_path} 超出最大限制 ({MAX_TEMPLATE_JSON_BYTES} 字节)"
            )));
            return;
        }
        let text = match String::from_utf8(raw) {
            Ok(s) => s,
            Err(err) => {
                self.status_state.notice = Some(StatusNotice::error(format!(
                    "导入协议模板失败：{display_path} 不是有效的 UTF-8 文本 ({err})"
                )));
                return;
            }
        };
        match ProtocolTemplate::from_json_str(&text) {
            Ok(tpl) => self.apply_custom_template(tpl),
            Err(err) => {
                self.status_state.notice = Some(StatusNotice::error(format!(
                    "导入协议模板失败 ({display_path}): {err}"
                )));
            }
        }
    }

    fn export_template_json(&mut self, path: PathBuf) {
        let display_path = path.display().to_string();
        match self.active_template.to_json_pretty() {
            Ok(json) => match std::fs::write(&path, json) {
                Ok(()) => {
                    self.status_state.notice = Some(StatusNotice::info(format!(
                        "已导出协议模板「{}」至 {display_path}",
                        self.active_template.name
                    )));
                }
                Err(err) => {
                    self.status_state.notice = Some(StatusNotice::error(format!(
                        "导出协议模板至 {display_path} 失败: {err}"
                    )));
                }
            },
            Err(err) => {
                self.status_state.notice = Some(StatusNotice::error(format!(
                    "导出协议模板失败（当前模板校验未通过）: {err}"
                )));
            }
        }
    }

    fn handle_frame_inspector_actions(&mut self, actions: Vec<FrameInspectorAction>) {
        for action in actions {
            match action {
                FrameInspectorAction::SelectFrame(fid) => {
                    self.selected_frame_id = Some(fid);
                    if self
                        .oscilloscope_state
                        .selected_sample
                        .is_some_and(|(_, sample)| sample.frame_id != Some(fid))
                    {
                        self.oscilloscope_state.selected_sample = None;
                    }
                    let detail = self
                        .frame_history
                        .find_by_frame_id(fid)
                        .map(DecodedFrameRecord::summary)
                        .unwrap_or_else(|| format!("F#{fid}"));
                    self.status_state.notice =
                        Some(StatusNotice::info(format!("已选中协议帧 {detail}")));
                }
                FrameInspectorAction::ClearFrames => {
                    self.frame_history.clear();
                    self.selected_frame_id = None;
                    self.frame_inspector_state.on_frames_cleared();
                    self.status_state.notice = Some(StatusNotice::info("已清空协议帧历史"));
                }
                FrameInspectorAction::ApplyTemplate(tpl) => {
                    self.apply_custom_template(tpl);
                }
                FrameInspectorAction::ResetBuiltinDefaultTemplate => {
                    self.apply_custom_template(ProtocolTemplate::generic_binary_example());
                }
                FrameInspectorAction::ImportTemplateJson(path) => {
                    self.import_template_json(path);
                }
                FrameInspectorAction::ExportTemplateJson(path) => {
                    self.export_template_json(path);
                }
            }
        }
    }

    fn shutdown_active_session(&mut self) {
        if let Some(sim) = self.sim_handle.take() {
            sim.shutdown();
            self.simulator_state.next_sequence = self.sim_shared_seq.load(Ordering::Acquire);
        }
        // Clear limit flag strictly AFTER joining the stream worker thread.
        self.sim_stream_limit_reached.store(0, Ordering::Release);
        self.sim_live_stream_config = None;
        if let Some(session) = self.session.take() {
            session.shutdown_and_flush();
        }
        self.cached_is_logging = false;
        self.cached_periodic_running = false;
        self.cached_replay_progress = None;
        self.replay_loop_enabled = false;
        self.replay_loop_eof_since = None;
    }

    /// Drains control-plane state transitions and bounded-budget RX chunks from the active
    /// session. On fatal non-logger [`TransportState::Error`], immediately takes and shuts down
    /// the old [`SessionEngine`] first (stopping timers, cancelling and joining Reader/Writer
    /// threads, and flushing disk logs so `rx_rx` is sealed to a finite residual queue), then
    /// drains residual RX chunks, snapshots final stats, drops the session, and keeps
    /// `self.transport_state` in `Error` for reconnect.
    ///
    /// Returns `(needs_immediate_repaint, active_traffic)`.
    fn poll_active_session_events(&mut self) -> (bool, bool) {
        let mut needs_immediate_repaint = false;
        let mut active_traffic = false;
        let mut fatal_error: Option<TransportError> = None;
        let mut trigger_replay_loop_restart = false;

        if let Some(ref session) = self.session {
            while let Some(state) = session.try_recv_state() {
                match state {
                    TransportState::Connected => {
                        if fatal_error.is_none() {
                            self.transport_state = TransportState::Connected;
                        }
                    }
                    TransportState::Connecting => {
                        if fatal_error.is_none() {
                            self.transport_state = TransportState::Connecting;
                        }
                    }
                    TransportState::Disconnected => {
                        if fatal_error.is_none()
                            && !matches!(self.transport_state, TransportState::Error(_))
                        {
                            self.transport_state = TransportState::Disconnected;
                        }
                    }
                    TransportState::Error(err) => {
                        self.status_state.notice = Some(StatusNotice::error(err.to_string()));
                        // Distinguish fatal transport errors from non-fatal disk logger I/O errors
                        if is_disk_logger_error(&err) {
                            self.cached_is_logging = session.is_logging();
                        } else {
                            fatal_error = Some(err);
                        }
                    }
                }
                needs_immediate_repaint = true;
            }

            if fatal_error.is_none() {
                let drained = session.drain_rx_with_budget(FRAME_RX_DRAIN_BUDGET, |chunk| {
                    self.terminal_buffer.push_chunk(&chunk);
                });
                let waveform_drained =
                    session.drain_waveform_with_budget(FRAME_WAVEFORM_DRAIN_BUDGET, |event| {
                        apply_decoded_event(
                            event,
                            self.protocol_kind,
                            &mut self.waveform_origin_ns,
                            &mut self.waveform_origin_time_source,
                            &mut self.waveform_host_origin_ns,
                            &mut self.waveform_device_last_raw_ns,
                            &mut self.waveform_device_offset_ns,
                            &mut self.waveform_last_synced_anchor,
                            &mut self.next_app_frame_id,
                            &mut self.last_waveform_protocol,
                            &mut self.waveform_store,
                            &mut self.frame_history,
                            &mut self.oscilloscope_state,
                            &mut self.status_state,
                        );
                    });
                if drained > 0
                    || session.has_pending_rx()
                    || waveform_drained > 0
                    || session.has_pending_waveform()
                {
                    needs_immediate_repaint = true;
                }

                self.cached_stats = session.stats();
                self.cached_log_dropped = session.log_dropped();
                self.cached_log_errors = session.log_errors();
                self.cached_is_logging = session.is_logging();
                self.cached_periodic_running = session.is_periodic_tx_running();
                self.cached_replay_progress = session
                    .replay_control()
                    .map(|c| self.overlay_replay_loop_flag(c.progress()));
                if self.sim_handle.as_ref().is_some_and(|h| !h.is_closed()) {
                    self.simulator_state.next_sequence =
                        self.sim_shared_seq.load(Ordering::Acquire);
                }
                active_traffic = self.cached_stats.rx_bps > 0.0 || self.cached_stats.tx_bps > 0.0;

                if self.replay_loop_enabled
                    && let Some(progress) = self.cached_replay_progress
                {
                    let at_natural_eof = !progress.playing
                        && progress.total_records > 0
                        && progress.current_index >= progress.total_records;
                    if at_natural_eof
                        && !session.has_pending_rx()
                        && !session.has_pending_waveform()
                    {
                        let eof_since =
                            *self.replay_loop_eof_since.get_or_insert_with(Instant::now);
                        if eof_since.elapsed() >= REPLAY_LOOP_EOF_DWELL {
                            trigger_replay_loop_restart = true;
                        }
                    } else {
                        self.replay_loop_eof_since = None;
                    }
                } else {
                    self.replay_loop_eof_since = None;
                }
            }
        }

        if trigger_replay_loop_restart {
            self.replay_loop_eof_since = None;
            if self.seek_replay(0.0)
                && let Some(ctrl) = self
                    .session
                    .as_ref()
                    .and_then(SessionEngine::replay_control)
            {
                ctrl.play();
                self.cached_replay_progress = Some(self.overlay_replay_loop_flag(ctrl.progress()));
            }
            needs_immediate_repaint = true;
        }

        let reached_limit = self.sim_stream_limit_reached.swap(0, Ordering::AcqRel);
        if reached_limit > 0 && fatal_error.is_none() {
            if self
                .sim_handle
                .as_ref()
                .is_some_and(|h| !h.is_closed() && h.is_streaming())
            {
                self.stop_simulator_stream_with_notice(Some(format!(
                    "连续仿真已达设定帧数上限（{reached_limit} 帧），已自动停止"
                )));
                needs_immediate_repaint = true;
            } else {
                self.sim_stream_limit_reached.store(0, Ordering::Release);
            }
        }

        if let Some(err) = fatal_error {
            let was_replay_session = self.app_mode == AppTransportMode::Replay
                || self
                    .session
                    .as_ref()
                    .is_some_and(|s| s.replay_control().is_some());
            if let Some(sim) = self.sim_handle.take() {
                sim.shutdown();
            }
            // Clear limit flag strictly AFTER joining the stream worker thread.
            self.sim_stream_limit_reached.store(0, Ordering::Release);
            self.sim_live_stream_config = None;
            // Take and shut down the old session FIRST so Reader/Writer threads are cancelled and
            // joined and the disk logger BufWriter is flushed before draining finite residual RX.
            // This eliminates any livelock when Writer fails while Reader is still streaming.
            if let Some(session) = self.session.take() {
                session.shutdown_and_flush();
                while let Some(chunk) = session.try_recv_rx() {
                    self.terminal_buffer.push_chunk(&chunk);
                }
                while let Some(event) = session.try_recv_waveform() {
                    apply_decoded_event(
                        event,
                        self.protocol_kind,
                        &mut self.waveform_origin_ns,
                        &mut self.waveform_origin_time_source,
                        &mut self.waveform_host_origin_ns,
                        &mut self.waveform_device_last_raw_ns,
                        &mut self.waveform_device_offset_ns,
                        &mut self.waveform_last_synced_anchor,
                        &mut self.next_app_frame_id,
                        &mut self.last_waveform_protocol,
                        &mut self.waveform_store,
                        &mut self.frame_history,
                        &mut self.oscilloscope_state,
                        &mut self.status_state,
                    );
                }
                self.cached_stats = session.stats();
                self.cached_log_dropped = session.log_dropped();
                self.cached_log_errors = session.log_errors();
                drop(session);
            }
            self.cached_periodic_running = false;
            self.cached_is_logging = false;
            self.cached_replay_progress = None;
            self.replay_data_source = None;
            self.replay_loop_enabled = false;
            self.replay_loop_eof_since = None;
            self.transport_state = if was_replay_session {
                TransportState::Disconnected
            } else {
                TransportState::Error(err)
            };
            needs_immediate_repaint = true;
            active_traffic = false;
        }

        (needs_immediate_repaint, active_traffic)
    }

    fn poll_session(&mut self, ctx: &egui::Context) {
        // 1. Poll asynchronous port-open completion
        if let Some(pending) = self.pending_open.as_ref() {
            let attempt_id = pending.attempt_id;
            match pending.rx.try_recv() {
                Ok(Ok((opened_cfg, parts))) => {
                    self.pending_open = None;
                    let session = SessionEngine::spawn_with_controls_log_and_source(
                        parts.into(),
                        SessionCapacities::default(),
                        None,
                        DataSource::Serial,
                    );
                    let repaint_hook = self.build_repaint_hook(ctx);
                    session.set_repaint_hook(Some(Arc::clone(&repaint_hook)));
                    self.sim_repaint_hook = Some(repaint_hook);
                    let mut protocol_apply_err: Option<String> = None;
                    if self.protocol_kind != ProtocolKind::Raw {
                        match self.build_codec_for(self.protocol_kind) {
                            Ok(codec) => {
                                if let Err(err) = session.set_codec(self.protocol_kind, codec) {
                                    self.protocol_kind = session.active_protocol();
                                    protocol_apply_err = Some(err.to_string());
                                }
                            }
                            Err(err) => {
                                self.protocol_kind = session.active_protocol();
                                protocol_apply_err = Some(err);
                            }
                        }
                    }
                    self.config = opened_cfg;
                    self.toolbar_state
                        .sync_baud_from_config(self.config.baud_rate);
                    self.toolbar_state.dtr_active = self.config.initial_dtr;
                    self.toolbar_state.rts_active = self.config.initial_rts;
                    self.session = Some(session);
                    self.transport_state = TransportState::Connected;
                    self.cached_stats = SessionStatsSnapshot::default();
                    self.cached_log_dropped = 0;
                    self.cached_log_errors = 0;
                    self.cached_is_logging = false;
                    self.cached_periodic_running = false;
                    self.status_state.notice = if let Some(err) = protocol_apply_err {
                        Some(StatusNotice::error(format!(
                            "串口 {} 已打开，但应用协议失败: {err}",
                            self.config.port_name
                        )))
                    } else {
                        Some(StatusNotice::info(format!(
                            "串口 {} 已打开 ({} bps)",
                            self.config.port_name, self.config.baud_rate
                        )))
                    };
                    self.settings_dirty = true;
                    self.persist_settings_if_configured();
                    self.request_repaint_all_viewports(ctx);
                }
                Ok(Err(err)) => {
                    self.pending_open = None;
                    self.transport_state = TransportState::Error(err.clone());
                    self.status_state.notice = Some(StatusNotice::error(format!(
                        "打开串口 {} 失败: {err}",
                        self.config.port_name
                    )));
                    self.request_repaint_all_viewports(ctx);
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    // Still opening; keep subtle repaint pulse so connecting state updates promptly
                    ctx.request_repaint_after(Duration::from_millis(50));
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.pending_open = None;
                    let err = TransportError::Io(format!(
                        "串口连接线程 (#{attempt_id}) 异常终止，未返回结果"
                    ));
                    self.transport_state = TransportState::Error(err.clone());
                    self.status_state.notice = Some(StatusNotice::error(err.to_string()));
                }
            }
        }

        // 1b. Poll asynchronous replay-file load completion
        if let Some(pending) = self.pending_replay_open.as_ref() {
            let attempt_id = pending.attempt_id;
            let source_label = pending.source_label.clone();
            match pending.rx.try_recv() {
                Ok(Ok((parts, replay_source))) => {
                    self.pending_replay_open = None;
                    self.activate_replay_session(ctx, source_label, parts, replay_source, true);
                }
                Ok(Err(err)) => {
                    self.pending_replay_open = None;
                    self.transport_state = TransportState::Disconnected;
                    self.status_state.notice = Some(StatusNotice::error(format!(
                        "加载录制文件 {source_label} 失败: {err}"
                    )));
                    self.request_repaint_all_viewports(ctx);
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint_after(Duration::from_millis(50));
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.pending_replay_open = None;
                    self.transport_state = TransportState::Disconnected;
                    self.status_state.notice = Some(StatusNotice::error(format!(
                        "录制文件加载线程 (#{attempt_id}) 异常终止，未返回结果"
                    )));
                }
            }
        }

        // 2. Drain control-plane state transitions and bounded-budget RX chunks
        let (needs_immediate_repaint, active_traffic) = self.poll_active_session_events();

        if needs_immediate_repaint {
            self.request_repaint_all_viewports(ctx);
        }
        if let Some(eof_since) = self.replay_loop_eof_since {
            let remaining = REPLAY_LOOP_EOF_DWELL.saturating_sub(eof_since.elapsed());
            ctx.request_repaint_after(remaining);
        } else if !needs_immediate_repaint
            && (self.cached_replay_progress.is_some_and(|p| p.playing)
                || self
                    .sim_handle
                    .as_ref()
                    .is_some_and(SimHandle::is_streaming))
        {
            // Smoothly update offline replay progress bar & simulator live counters
            ctx.request_repaint_after(Duration::from_millis(50));
        } else if !needs_immediate_repaint && active_traffic {
            // Smoothly decay 1-second sliding throughput window back to 0 B/s after burst ends
            ctx.request_repaint_after(Duration::from_millis(250));
        }
    }

    fn handle_toolbar_actions(&mut self, ctx: &egui::Context, actions: Vec<ToolbarAction>) {
        for action in actions {
            match action {
                ToolbarAction::SetTransportMode(mode) => self.switch_transport_mode(ctx, mode),
                ToolbarAction::RefreshPorts => self.refresh_ports(),
                ToolbarAction::Connect => self.initiate_connect(ctx),
                ToolbarAction::Disconnect => self.disconnect(),
                ToolbarAction::SetDtr(level) => {
                    if let Some(ref session) = self.session {
                        match session.control().set_dtr(level) {
                            Ok(()) => {
                                self.toolbar_state.dtr_active = level;
                                self.config.initial_dtr = level;
                                self.settings_dirty = true;
                                self.persist_settings_if_configured();
                            }
                            Err(err) => {
                                self.status_state.notice = Some(StatusNotice::error(format!(
                                    "设置 DTR={} 失败: {err}",
                                    u8::from(level)
                                )));
                            }
                        }
                    }
                }
                ToolbarAction::SetRts(level) => {
                    if let Some(ref session) = self.session {
                        match session.control().set_rts(level) {
                            Ok(()) => {
                                self.toolbar_state.rts_active = level;
                                self.config.initial_rts = level;
                                self.settings_dirty = true;
                                self.persist_settings_if_configured();
                            }
                            Err(err) => {
                                self.status_state.notice = Some(StatusNotice::error(format!(
                                    "设置 RTS={} 失败: {err}",
                                    u8::from(level)
                                )));
                            }
                        }
                    }
                }
                ToolbarAction::ApplyBaudRate(baud) => {
                    if let Some(ref session) = self.session {
                        match session.control().set_baud_rate(baud) {
                            Ok(()) => {
                                self.config.baud_rate = baud;
                                self.toolbar_state.sync_baud_from_config(baud);
                                self.status_state.notice = Some(StatusNotice::info(format!(
                                    "波特率已热更新为 {baud} bps"
                                )));
                                self.settings_dirty = true;
                                self.persist_settings_if_configured();
                            }
                            Err(err) => {
                                self.status_state.notice = Some(StatusNotice::error(format!(
                                    "在线切换波特率至 {baud} bps 失败: {err}"
                                )));
                            }
                        }
                    }
                }
                ToolbarAction::SetProtocol(kind) => {
                    self.apply_protocol_selection(kind);
                }
                ToolbarAction::SetWorkspacePreset(preset) => {
                    self.apply_workspace_preset(preset);
                }
                ToolbarAction::SimStart => {
                    self.start_simulator_session(ctx);
                }
                ToolbarAction::SimStop => {
                    self.stop_simulator_session();
                }
                ToolbarAction::SimInjectOnce => {
                    self.inject_current_simulator_frame(ctx);
                }
                ToolbarAction::SimToggleStream => {
                    if self
                        .sim_handle
                        .as_ref()
                        .is_some_and(SimHandle::is_streaming)
                    {
                        self.stop_simulator_stream();
                    } else {
                        self.start_simulator_stream(ctx);
                    }
                }
                ToolbarAction::OpenReplayFile(path) => {
                    self.initiate_open_replay_file(ctx, path);
                }
                ToolbarAction::ReplayPlay => {
                    self.replay_loop_eof_since = None;
                    if let Some(ctrl) = self
                        .session
                        .as_ref()
                        .and_then(SessionEngine::replay_control)
                    {
                        let progress = ctrl.progress();
                        let restarted = if progress.total_records > 0
                            && progress.current_index >= progress.total_records
                        {
                            // Natural EOF restart: atomically reset replay position, codec
                            // generation/state, and waveform/frame buffers before playing so
                            // frames never duplicate or emit phantom sequence wrap gaps.
                            self.seek_replay(0.0)
                        } else {
                            true
                        };
                        if restarted
                            && let Some(ctrl) = self
                                .session
                                .as_ref()
                                .and_then(SessionEngine::replay_control)
                        {
                            ctrl.play();
                            self.cached_replay_progress =
                                Some(self.overlay_replay_loop_flag(ctrl.progress()));
                        }
                        self.request_repaint_all_viewports(ctx);
                    }
                }
                ToolbarAction::ReplayPause => {
                    self.replay_loop_eof_since = None;
                    if let Some(ctrl) = self
                        .session
                        .as_ref()
                        .and_then(SessionEngine::replay_control)
                    {
                        ctrl.pause();
                        self.cached_replay_progress =
                            Some(self.overlay_replay_loop_flag(ctrl.progress()));
                        self.request_repaint_all_viewports(ctx);
                    }
                }
                ToolbarAction::ReplaySetSpeed(speed) => {
                    if let Some(ctrl) = self
                        .session
                        .as_ref()
                        .and_then(SessionEngine::replay_control)
                    {
                        match ctrl.set_speed(speed) {
                            Ok(()) => {
                                self.cached_replay_progress =
                                    Some(self.overlay_replay_loop_flag(ctrl.progress()));
                            }
                            Err(err) => {
                                self.status_state.notice =
                                    Some(StatusNotice::error(format!("设置回放倍速失败: {err}")));
                            }
                        }
                    }
                }
                ToolbarAction::ReplaySetLoop(enabled) => {
                    self.replay_loop_enabled = enabled;
                    if !enabled {
                        self.replay_loop_eof_since = None;
                    }
                    if let Some(ctrl) = self
                        .session
                        .as_ref()
                        .and_then(SessionEngine::replay_control)
                    {
                        // Keep underlying `ReplayControl::loop_enabled == false` so natural EOF
                        // triggers UI-orchestrated atomic `seek_replay(0.0)` + `play()` cleanly.
                        self.cached_replay_progress =
                            Some(self.overlay_replay_loop_flag(ctrl.progress()));
                        self.request_repaint_all_viewports(ctx);
                    }
                }
                ToolbarAction::ReplaySeekRatio(ratio) => {
                    self.seek_replay(ratio);
                    self.request_repaint_all_viewports(ctx);
                }
                ToolbarAction::CloseReplay => {
                    self.close_replay_session();
                }
                ToolbarAction::ResetLayout => {
                    self.reset_dock_layout();
                }
                ToolbarAction::ToggleTheme => {
                    self.toggle_theme(ctx);
                }
            }
        }
    }

    fn clear_waveform(&mut self) {
        self.waveform_store.clear();
        self.frame_history.clear();
        self.selected_frame_id = None;
        self.next_app_frame_id = 1;
        self.waveform_origin_ns = None;
        self.waveform_origin_time_source = None;
        self.waveform_host_origin_ns = None;
        self.waveform_device_last_raw_ns = None;
        self.waveform_device_offset_ns = 0;
        self.waveform_last_synced_anchor = None;
        self.last_waveform_protocol = None;
        self.oscilloscope_state.on_waveform_cleared();
        self.frame_inspector_state.on_frames_cleared();
    }

    fn highlighted_frame(&self) -> Option<HighlightedFrame> {
        let fid = self.selected_frame_id?;
        if let Some(rec) = self.frame_history.find_by_frame_id(fid) {
            if let Some(plotted_time_s) = self.waveform_store.time_for_frame_id(rec.frame_id) {
                return Some(HighlightedFrame {
                    frame_id: fid,
                    seq: rec.seq,
                    time_s: plotted_time_s,
                });
            }
            let origin_src = self.waveform_origin_time_source.unwrap_or(rec.time_source);
            let same_unreset_epoch = rec.time_source == origin_src
                && !(origin_src == TimeSource::DeviceSample && self.waveform_device_offset_ns > 0);
            #[allow(clippy::cast_precision_loss)]
            let rel_s = if same_unreset_epoch {
                let rec_ts = match rec.time_source {
                    TimeSource::DeviceSample => rec.device_ts_ns.unwrap_or(rec.host_rx_ns),
                    TimeSource::HostRx => rec.host_rx_ns,
                };
                let origin_ns = self.waveform_origin_ns.unwrap_or(rec_ts);
                (i128::from(rec_ts) - i128::from(origin_ns)) as f64 / 1_000_000_000.0
            } else if let Some((anchor_host_ns, anchor_plot_ns)) = self.waveform_last_synced_anchor
            {
                // Mixed-epoch or post-MCU-reset fallback (e.g. HostRx-only bad-CRC or non-plotted
                // / evicted DeviceSample frame after a device timestamp rollback): anchor relative
                // to the latest synced (host_rx_ns, plotted_rel_ns) pair so both pre-reset and
                // post-reset non-plotted frames map accurately without jumping into the future.
                (i128::from(anchor_plot_ns)
                    + (i128::from(rec.host_rx_ns) - i128::from(anchor_host_ns)))
                    as f64
                    / 1_000_000_000.0
            } else {
                let host_origin_ns = self.waveform_host_origin_ns.unwrap_or(rec.host_rx_ns);
                (i128::from(rec.host_rx_ns) - i128::from(host_origin_ns)) as f64 / 1_000_000_000.0
            };
            return Some(HighlightedFrame {
                frame_id: fid,
                seq: rec.seq,
                time_s: rel_s,
            });
        }
        self.oscilloscope_state
            .selected_sample
            .filter(|(_, sample)| sample.frame_id == Some(fid))
            .map(|(_, sample)| HighlightedFrame {
                frame_id: fid,
                seq: sample.seq,
                time_s: sample.time_s,
            })
    }

    fn apply_protocol_selection(&mut self, kind: ProtocolKind) {
        let should_clear_waveform = kind != ProtocolKind::Raw
            && self.last_waveform_protocol.is_some_and(|prev| prev != kind);

        if self.session.is_some() {
            match self.build_codec_for(kind) {
                Ok(codec) => {
                    let was_sim_streaming = self.pause_simulator_stream_for_swap();
                    self.purge_simulator_responder_for_swap();
                    if let Some(set_res) = self
                        .session
                        .as_ref()
                        .map(|session| session.set_codec(kind, codec))
                    {
                        match set_res {
                            Ok(()) => {
                                self.protocol_kind = kind;
                                self.clear_simulator_one_shot();
                                self.sync_simulator_responder_rules();
                                if should_clear_waveform {
                                    self.clear_waveform();
                                }
                                let stream_restart_res =
                                    self.restart_simulator_stream_after_swap(was_sim_streaming);
                                let proto_label = protocol_kind_label(kind);
                                self.status_state.notice = match stream_restart_res {
                                    Ok(()) => Some(StatusNotice::info(format!(
                                        "解码协议已热切换为 {proto_label}"
                                    ))),
                                    Err(stream_err) => Some(StatusNotice::warning(format!(
                                        "解码协议已热切换为 {proto_label}，但已暂停连续仿真：{stream_err}"
                                    ))),
                                };
                                self.settings_dirty = true;
                                self.persist_settings_if_configured();
                            }
                            Err(err) => {
                                if let Some(ref session) = self.session {
                                    self.protocol_kind = session.active_protocol();
                                }
                                self.sync_simulator_responder_rules();
                                let mut msg = format!(
                                    "切换解码协议至 {} 失败: {err}",
                                    protocol_kind_label(kind)
                                );
                                if let Err(stream_err) =
                                    self.restart_simulator_stream_after_swap(was_sim_streaming)
                                {
                                    msg.push_str(&format!("（且恢复连续仿真失败：{stream_err}）"));
                                }
                                self.status_state.notice = Some(StatusNotice::error(msg));
                            }
                        }
                    }
                }
                Err(err) => {
                    self.status_state.notice = Some(StatusNotice::error(format!(
                        "构建 {} 解码器失败: {err}",
                        protocol_kind_label(kind)
                    )));
                }
            }
        } else {
            self.protocol_kind = kind;
            self.clear_simulator_one_shot();
            self.sync_simulator_responder_rules();
            if should_clear_waveform {
                self.clear_waveform();
            }
            self.status_state.notice = Some(StatusNotice::info(format!(
                "已预设解码协议为 {}（打开串口或回放后自动生效）",
                protocol_kind_label(kind)
            )));
            self.settings_dirty = true;
            self.persist_settings_if_configured();
        }
    }

    fn apply_workspace_preset(&mut self, preset: WorkspacePreset) {
        self.workspace_preset = preset;
        for tab in self.detached_tabs.drain() {
            self.active_viewports
                .unregister(tab.secondary_viewport_id());
        }
        self.dock_state = build_dock_preset(preset);
        self.settings_dirty = true;
        self.persist_settings_if_configured();
    }

    fn handle_oscilloscope_actions(
        &mut self,
        ctx: &egui::Context,
        actions: Vec<OscilloscopeAction>,
    ) {
        for action in actions {
            match action {
                OscilloscopeAction::ClearWaveform => {
                    self.clear_waveform();
                    self.status_state.notice = Some(StatusNotice::info("已清空波形显示器缓冲"));
                }
                OscilloscopeAction::ExportCsv(path) => {
                    match export_waveform_csv(
                        &self.waveform_store,
                        &self.oscilloscope_state.channel_names,
                        &path,
                    ) {
                        Ok(rows) => {
                            self.status_state.notice = Some(StatusNotice::info(format!(
                                "已导出 {rows} 行波形数据至 {}",
                                path.display()
                            )));
                        }
                        Err(err) => {
                            self.status_state.notice = Some(StatusNotice::error(format!(
                                "导出波形 CSV 至 {} 失败: {err}",
                                path.display()
                            )));
                        }
                    }
                }
                OscilloscopeAction::SelectFrame(fid) => {
                    self.selected_frame_id = Some(fid);
                    let detail = self
                        .frame_history
                        .find_by_frame_id(fid)
                        .map(DecodedFrameRecord::summary)
                        .unwrap_or_else(|| format!("F#{fid}"));
                    self.status_state.notice =
                        Some(StatusNotice::info(format!("已定位帧 {detail}")));
                }
                OscilloscopeAction::OpenSimulator => {
                    self.switch_transport_mode(ctx, AppTransportMode::Simulator);
                }
                OscilloscopeAction::StartSimulatorStream => {
                    if self.sim_handle.as_ref().is_none_or(SimHandle::is_closed) {
                        self.start_simulator_session(ctx);
                    }
                    self.start_simulator_stream(ctx);
                }
                OscilloscopeAction::InjectOneSimFrame => {
                    if self.sim_handle.as_ref().is_none_or(SimHandle::is_closed) {
                        self.start_simulator_session(ctx);
                    }
                    self.inject_current_simulator_frame(ctx);
                }
            }
        }
    }

    fn handle_terminal_actions(&mut self, actions: Vec<TerminalAction>) {
        for action in actions {
            match action {
                TerminalAction::ClearBuffer => {
                    self.terminal_buffer.clear();
                    self.terminal_state.selection.clear();
                }
                TerminalAction::CopiedToClipboard { char_count } => {
                    self.status_state.notice = Some(StatusNotice::info(format!(
                        "已复制 {char_count} 个字符到系统剪贴板"
                    )));
                }
            }
        }
    }

    fn import_macros_file(&mut self, path: PathBuf) {
        let display_path = path.display().to_string();
        let file = match File::open(&path) {
            Ok(f) => f,
            Err(err) => {
                self.status_state.notice = Some(StatusNotice::error(format!(
                    "导入快捷指令库失败：无法打开文件 {display_path} ({err})"
                )));
                return;
            }
        };
        let mut raw = Vec::new();
        let limit = (MAX_MACRO_IMPORT_BYTES as u64).saturating_add(1);
        if let Err(err) = file.take(limit).read_to_end(&mut raw) {
            self.status_state.notice = Some(StatusNotice::error(format!(
                "导入快捷指令库失败：读取文件 {display_path} 出错 ({err})"
            )));
            return;
        }
        if raw.len() > MAX_MACRO_IMPORT_BYTES {
            self.status_state.notice = Some(StatusNotice::error(format!(
                "导入快捷指令库失败：文件 {display_path} 超出最大限制 ({MAX_MACRO_IMPORT_BYTES} 字节)"
            )));
            return;
        }
        let text = match String::from_utf8(raw) {
            Ok(s) => s,
            Err(err) => {
                self.status_state.notice = Some(StatusNotice::error(format!(
                    "导入快捷指令库失败：{display_path} 不是有效的 UTF-8 文本 ({err})"
                )));
                return;
            }
        };
        let is_yaml = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("yaml") || ext.eq_ignore_ascii_case("yml"));
        let parsed = if is_yaml {
            MacroLibrary::from_yaml_str(&text)
        } else {
            MacroLibrary::from_json_str(&text)
        };
        match parsed {
            Ok(library) => {
                let group_count = library.groups.len();
                let cmd_count: usize = library.groups.iter().map(|g| g.commands.len()).sum();
                self.send_state.macro_library = library;
                self.send_state.clamp_selected_group();
                self.send_state.macro_error = None;
                self.settings_dirty = true;
                self.persist_settings_if_configured();
                self.status_state.notice = Some(StatusNotice::info(format!(
                    "已导入快捷指令库（{group_count} 个分组，{cmd_count} 条指令）"
                )));
            }
            Err(err) => {
                self.status_state.notice = Some(StatusNotice::error(format!(
                    "导入快捷指令库失败 ({display_path}): {err}"
                )));
            }
        }
    }

    fn export_macros_file(&mut self, path: PathBuf) {
        let display_path = path.display().to_string();
        let is_yaml = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("yaml") || ext.eq_ignore_ascii_case("yml"));
        let serialized = if is_yaml {
            self.send_state.macro_library.to_yaml_string()
        } else {
            self.send_state.macro_library.to_json_pretty()
        };
        match serialized {
            Ok(content) => match std::fs::write(&path, content) {
                Ok(()) => {
                    let total = self.send_state.total_macro_count();
                    self.status_state.notice = Some(StatusNotice::info(format!(
                        "已导出快捷指令库（{total} 条指令）至 {display_path}"
                    )));
                }
                Err(err) => {
                    self.status_state.notice = Some(StatusNotice::error(format!(
                        "导出快捷指令库至 {display_path} 失败: {err}"
                    )));
                }
            },
            Err(err) => {
                self.status_state.notice = Some(StatusNotice::error(format!(
                    "导出快捷指令库失败（当前指令库校验未通过）: {err}"
                )));
            }
        }
    }

    fn handle_send_actions(&mut self, actions: Vec<SendAction>) {
        if actions.is_empty() {
            return;
        }
        let read_only = self.is_replay_read_only();
        for action in actions {
            match action {
                SendAction::ImportMacros(path) => {
                    self.import_macros_file(path);
                }
                SendAction::ExportMacros(path) => {
                    self.export_macros_file(path);
                }
                SendAction::MacroLibraryChanged => {
                    self.settings_dirty = true;
                    self.persist_settings_if_configured();
                }
                SendAction::SendOnce {
                    payload,
                    raw_input,
                    mode,
                } => {
                    if read_only {
                        self.status_state.notice = Some(StatusNotice::warning(
                            "离线回放模式为只读，无法发送串口数据",
                        ));
                        continue;
                    }
                    if let Some(ref session) = self.session {
                        if session.send_bytes(payload) {
                            record_history_with_mode(
                                &mut self.send_state.history,
                                &mut self.send_state.history_modes,
                                &raw_input,
                                mode,
                                MAX_SEND_HISTORY,
                            );
                            self.settings_dirty = true;
                            self.persist_settings_if_configured();
                        } else {
                            self.status_state.notice = Some(StatusNotice::warning(
                                "发送失败：发送队列已满或会话已断开，请检查设备流控状态",
                            ));
                        }
                    } else {
                        self.status_state.notice =
                            Some(StatusNotice::warning("发送失败：串口尚未连接"));
                    }
                }
                SendAction::StartPeriodic {
                    interval_ms,
                    payload,
                    raw_input,
                    mode,
                } => {
                    if read_only {
                        self.status_state.notice = Some(StatusNotice::warning(
                            "离线回放模式为只读，无法发送串口数据",
                        ));
                        continue;
                    }
                    if let Some(ref session) = self.session {
                        match session.start_periodic_tx(Duration::from_millis(interval_ms), payload)
                        {
                            Ok(_gen) => {
                                record_history_with_mode(
                                    &mut self.send_state.history,
                                    &mut self.send_state.history_modes,
                                    &raw_input,
                                    mode,
                                    MAX_SEND_HISTORY,
                                );
                                self.cached_periodic_running = true;
                                self.status_state.notice = Some(StatusNotice::info(format!(
                                    "已启动定时发送 (周期 {interval_ms} ms)"
                                )));
                                self.settings_dirty = true;
                                self.persist_settings_if_configured();
                            }
                            Err(err) => {
                                self.status_state.notice =
                                    Some(StatusNotice::error(format!("启动定时发送失败: {err}")));
                            }
                        }
                    } else {
                        self.status_state.notice =
                            Some(StatusNotice::warning("启动定时发送失败：串口尚未连接"));
                    }
                }
                SendAction::StopPeriodic => {
                    if read_only {
                        self.status_state.notice = Some(StatusNotice::warning(
                            "离线回放模式为只读，无法发送串口数据",
                        ));
                        continue;
                    }
                    if let Some(ref session) = self.session {
                        session.stop_periodic_tx();
                        self.cached_periodic_running = false;
                        self.status_state.notice =
                            Some(StatusNotice::info("已停止定时发送并丢弃队列残留帧"));
                    }
                }
            }
        }
    }

    fn handle_status_actions(&mut self, ctx: &egui::Context, actions: Vec<StatusBarAction>) {
        for action in actions {
            match action {
                StatusBarAction::Reconnect => self.reconnect(ctx),
                StatusBarAction::StartLogging { path, format } => {
                    self.start_disk_logging(path, format);
                }
                StatusBarAction::StopLogging => {
                    self.stop_disk_logging();
                }
                StatusBarAction::DismissNotice => {
                    self.status_state.notice = None;
                }
            }
        }
    }

    fn start_disk_logging(&mut self, path: PathBuf, format: DiskLogFormat) {
        if !matches!(self.transport_state, TransportState::Connected) {
            self.status_state.notice = Some(StatusNotice::warning("开启落盘失败：串口尚未连接"));
            return;
        }
        let Some(ref session) = self.session else {
            self.status_state.notice = Some(StatusNotice::warning("开启落盘失败：串口尚未连接"));
            return;
        };
        let display_path = path.display().to_string();
        match session.start_logging(format.build_config(path)) {
            Ok(()) => {
                self.cached_is_logging = true;
                self.status_state.notice = Some(StatusNotice::info(format!(
                    "已开启高速落盘抓包 ({}) -> {display_path}",
                    format.label()
                )));
            }
            Err(err) => {
                self.cached_is_logging = session.is_logging();
                self.status_state.notice =
                    Some(StatusNotice::error(format!("开启落盘抓包失败: {err}")));
            }
        }
    }

    fn stop_disk_logging(&mut self) {
        let Some(ref session) = self.session else {
            self.cached_is_logging = false;
            return;
        };
        match session.stop_logging() {
            Ok(()) => {
                self.cached_is_logging = false;
                self.status_state.notice =
                    Some(StatusNotice::info("已停止落盘抓包并冲刷全部缓冲字节"));
            }
            Err(err) => {
                self.cached_is_logging = session.is_logging();
                self.status_state.notice =
                    Some(StatusNotice::error(format!("关闭落盘文件失败: {err}")));
            }
        }
    }

    fn reset_dock_layout(&mut self) {
        for tab in self.detached_tabs.drain() {
            self.active_viewports
                .unregister(tab.secondary_viewport_id());
        }
        self.dock_state = build_dock_preset(self.workspace_preset);
    }

    fn handle_global_shortcuts(&mut self, ctx: &egui::Context) {
        let (clear_pressed, refresh_pressed) = poll_global_shortcut_flags(ctx);
        self.apply_global_shortcuts(clear_pressed, refresh_pressed);
    }

    fn apply_global_shortcuts(&mut self, clear_pressed: bool, refresh_pressed: bool) {
        if clear_pressed {
            self.terminal_buffer.clear();
            self.terminal_state.selection.clear();
        }
        if refresh_pressed && !matches!(self.transport_state, TransportState::Connecting) {
            self.refresh_ports();
        }
    }

    fn render_detached_viewports(&mut self, ctx: &egui::Context, palette: &ThemePalette) {
        let detached: Vec<PanelTab> = self.detached_tabs.iter().copied().collect();
        let has_detached = !detached.is_empty();
        let mut reattach = Vec::new();
        let mut terminal_actions = Vec::new();
        let mut send_actions = Vec::new();
        let mut simulator_actions = Vec::new();
        let mut oscilloscope_actions = Vec::new();
        let mut inspector_actions = Vec::new();
        let mut detached_clear = false;
        let mut detached_refresh = false;
        let sim_panel_view = self.simulator_panel_view();

        for tab in detached {
            let viewport_id = tab.secondary_viewport_id();
            self.active_viewports.register(viewport_id);

            let builder = build_detached_viewport_builder(tab, self.app_icon.as_ref());

            ctx.show_viewport_immediate(viewport_id, builder, |ui, _class| {
                let (clear, refresh) = poll_global_shortcut_flags(ui.ctx());
                detached_clear |= clear;
                detached_refresh |= refresh;

                let close_requested = ui.ctx().input(|i| i.viewport().close_requested());
                egui::CentralPanel::default()
                    .frame(
                        egui::Frame::central_panel(ui.style())
                            .fill(palette.bg_panel)
                            .inner_margin(egui::Margin::same(10)),
                    )
                    .show(ui, |ui| match tab {
                        PanelTab::Terminal => {
                            terminal_actions.extend(render_terminal_panel(
                                ui,
                                &mut self.terminal_state,
                                &mut self.terminal_buffer,
                                &self.transport_state,
                                self.toolbar_state.ports.len(),
                                palette,
                            ));
                        }
                        PanelTab::SendControl => {
                            let is_read_only = self.is_replay_read_only();
                            send_actions.extend(render_send_panel(
                                ui,
                                &mut self.send_state,
                                &self.transport_state,
                                self.cached_periodic_running,
                                is_read_only,
                                palette,
                            ));
                        }
                        PanelTab::Simulator => {
                            simulator_actions.extend(render_simulator_panel(
                                ui,
                                &mut self.simulator_state,
                                sim_panel_view,
                                self.protocol_kind,
                                &self.active_template,
                                palette,
                            ));
                        }
                        PanelTab::Oscilloscope => {
                            let highlighted = self.highlighted_frame();
                            oscilloscope_actions.extend(render_oscilloscope_panel(
                                ui,
                                &mut self.oscilloscope_state,
                                &self.waveform_store,
                                self.protocol_kind,
                                highlighted,
                                self.app_mode == AppTransportMode::Simulator,
                                sim_panel_view.streaming,
                                palette,
                            ));
                        }
                        PanelTab::FrameInspector => {
                            inspector_actions.extend(render_frame_inspector_panel(
                                ui,
                                &mut self.frame_inspector_state,
                                &self.frame_history,
                                &self.active_template,
                                self.selected_frame_id,
                                palette,
                            ));
                        }
                    });
                if close_requested {
                    reattach.push(tab);
                }
            });
        }

        if has_detached && self.dwm_sync_frames_remaining > 0 {
            win_dwm::sync_current_thread_windows_titlebar_theme(self.theme_mode);
        }

        let state_changed = !reattach.is_empty()
            || detached_clear
            || detached_refresh
            || !terminal_actions.is_empty()
            || !send_actions.is_empty()
            || !simulator_actions.is_empty()
            || !oscilloscope_actions.is_empty()
            || !inspector_actions.is_empty();

        for tab in reattach {
            self.reattach_tab(tab);
        }
        self.apply_global_shortcuts(detached_clear, detached_refresh);
        self.handle_terminal_actions(terminal_actions);
        self.handle_send_actions(send_actions);
        self.handle_simulator_actions(ctx, simulator_actions);
        self.handle_oscilloscope_actions(ctx, oscilloscope_actions);
        self.handle_frame_inspector_actions(inspector_actions);

        if state_changed {
            self.request_repaint_all_viewports(ctx);
        }
    }
}

impl Drop for BaudCraftApp {
    fn drop(&mut self) {
        self.persist_settings_if_changed();
        self.shutdown_active_session();
    }
}

impl eframe::App for BaudCraftApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        ThemePalette::for_mode(self.theme_mode)
            .bg_base
            .to_normalized_gamma_f32()
    }

    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        if self.main_hwnd.is_none() {
            self.main_hwnd = win_dwm::extract_hwnd(frame);
        }
        if self.dwm_sync_frames_remaining > 0 {
            self.dwm_sync_frames_remaining -= 1;
            if let Some(hwnd) = self.main_hwnd {
                win_dwm::sync_window_titlebar_theme(hwnd, self.theme_mode);
            }
            win_dwm::sync_current_thread_windows_titlebar_theme(self.theme_mode);
            if self.dwm_sync_frames_remaining > 0 {
                ctx.request_repaint();
            }
        }
        self.active_viewports.register(ctx.viewport_id());
        self.poll_session(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.active_viewports.register(ctx.viewport_id());
        self.handle_global_shortcuts(&ctx);

        let prev_theme_mode = self.theme_mode;
        let palette = ThemePalette::for_mode(self.theme_mode);

        // 1. Top serial / simulator / offline replay toolbar
        let sim_view = self.simulator_toolbar_view();
        let replay_view = ReplayToolbarView {
            active: self.cached_replay_progress.is_some(),
            loading: self.pending_replay_open.is_some(),
            source_label: self.replay_source_label.as_deref(),
            progress: self.cached_replay_progress,
        };
        let toolbar_actions = egui::Panel::top("baudcraft_top_toolbar")
            .frame(
                egui::Frame::side_top_panel(ui.style())
                    .fill(palette.bg_panel)
                    .stroke(egui::Stroke::new(1.0, palette.border))
                    .inner_margin(egui::Margin::symmetric(12, 8)),
            )
            .show(ui, |ui| {
                render_toolbar(
                    ui,
                    &mut self.toolbar_state,
                    &mut self.config,
                    self.app_mode,
                    sim_view,
                    replay_view,
                    &self.transport_state,
                    self.protocol_kind,
                    self.workspace_preset,
                    self.theme_mode,
                    &palette,
                )
            })
            .inner;
        self.handle_toolbar_actions(&ctx, toolbar_actions);

        // Synchronize both the current frame's root `ui` style and local palette immediately if
        // the user toggled theme in the toolbar above, eliminating the 1-frame stale style lag.
        if self.theme_mode != prev_theme_mode {
            ui.set_style(theme::style_for_mode(self.theme_mode));
        }
        let palette = ThemePalette::for_mode(self.theme_mode);

        // 2. Bottom telemetry & disk logging status bar
        let sim_view_after = self.simulator_toolbar_view();
        let status_actions = egui::Panel::bottom("baudcraft_bottom_status")
            .frame(
                egui::Frame::side_top_panel(ui.style())
                    .fill(palette.bg_panel)
                    .stroke(egui::Stroke::new(1.0, palette.border))
                    .inner_margin(egui::Margin::symmetric(12, 7)),
            )
            .show(ui, |ui| {
                let snapshot = StatusSnapshot {
                    app_mode: self.app_mode,
                    transport_state: &self.transport_state,
                    config: &self.config,
                    available_port_count: self.toolbar_state.ports.len(),
                    stats: self.cached_stats,
                    log_dropped: self.cached_log_dropped,
                    log_errors: self.cached_log_errors,
                    is_logging: self.cached_is_logging,
                    has_session: self.session.is_some(),
                    sim_view: sim_view_after,
                    replay_loading: self.pending_replay_open.is_some(),
                    replay_progress: self.cached_replay_progress,
                    replay_data_source: self.replay_data_source,
                };
                render_status_bar(ui, &mut self.status_state, &snapshot, &palette)
            })
            .inner;
        self.handle_status_actions(&ctx, status_actions);

        // 3. Central dockable workbench area
        let mut terminal_actions = Vec::new();
        let mut send_actions = Vec::new();
        let mut simulator_actions = Vec::new();
        let mut oscilloscope_actions = Vec::new();
        let mut inspector_actions = Vec::new();
        let mut detach_requests = Vec::new();

        let highlighted_frame = self.highlighted_frame();
        let is_read_only_send = self.is_replay_read_only();
        let sim_panel_view = self.simulator_panel_view();
        egui::CentralPanel::default()
            .frame(
                egui::Frame::central_panel(ui.style())
                    .fill(palette.bg_base)
                    .inner_margin(egui::Margin::same(theme::GRID_UNIT as i8)),
            )
            .show(ui, |ui| {
                let dock_style = theme::dock_style_for_mode(ui.style().as_ref(), self.theme_mode);
                let mut viewer = WorkbenchTabViewer {
                    terminal_buffer: &mut self.terminal_buffer,
                    waveform_store: &self.waveform_store,
                    frame_history: &self.frame_history,
                    active_template: &self.active_template,
                    selected_frame_id: self.selected_frame_id,
                    terminal_state: &mut self.terminal_state,
                    send_state: &mut self.send_state,
                    simulator_state: &mut self.simulator_state,
                    sim_panel_view,
                    oscilloscope_state: &mut self.oscilloscope_state,
                    frame_inspector_state: &mut self.frame_inspector_state,
                    protocol_kind: self.protocol_kind,
                    highlighted_frame,
                    in_simulator_mode: self.app_mode == AppTransportMode::Simulator,
                    transport_state: &self.transport_state,
                    available_port_count: self.toolbar_state.ports.len(),
                    is_periodic_running: self.cached_periodic_running,
                    is_read_only_send,
                    detached_tabs: &self.detached_tabs,
                    active_viewports: &self.active_viewports,
                    palette: &palette,
                    terminal_actions: &mut terminal_actions,
                    send_actions: &mut send_actions,
                    simulator_actions: &mut simulator_actions,
                    oscilloscope_actions: &mut oscilloscope_actions,
                    inspector_actions: &mut inspector_actions,
                    detach_requests: &mut detach_requests,
                };

                DockArea::new(&mut self.dock_state)
                    .style(dock_style)
                    .show_close_buttons(false)
                    .show_leaf_close_all_buttons(false)
                    .show_inside(ui, &mut viewer);
            });

        for tab in detach_requests {
            self.detach_tab(&ctx, tab);
        }
        self.handle_terminal_actions(terminal_actions);
        self.handle_send_actions(send_actions);
        self.handle_simulator_actions(&ctx, simulator_actions);
        self.handle_oscilloscope_actions(&ctx, oscilloscope_actions);
        self.handle_frame_inspector_actions(inspector_actions);

        // 4. Render any popped-out secondary OS monitor viewports
        self.render_detached_viewports(&ctx, &palette);
    }

    fn on_exit(&mut self) {
        self.persist_settings_if_changed();
        self.shutdown_active_session();
    }
}

struct WorkbenchTabViewer<'a> {
    terminal_buffer: &'a mut TerminalBuffer,
    waveform_store: &'a WaveformStore,
    frame_history: &'a FrameHistoryStore,
    active_template: &'a ProtocolTemplate,
    selected_frame_id: Option<u64>,
    terminal_state: &'a mut TerminalPanelState,
    send_state: &'a mut SendPanelState,
    simulator_state: &'a mut SimulatorPanelState,
    sim_panel_view: SimulatorPanelView,
    oscilloscope_state: &'a mut OscilloscopeState,
    frame_inspector_state: &'a mut FrameInspectorState,
    protocol_kind: ProtocolKind,
    highlighted_frame: Option<HighlightedFrame>,
    in_simulator_mode: bool,
    transport_state: &'a TransportState,
    available_port_count: usize,
    is_periodic_running: bool,
    is_read_only_send: bool,
    detached_tabs: &'a HashSet<PanelTab>,
    active_viewports: &'a ViewportRegistry,
    palette: &'a ThemePalette,
    terminal_actions: &'a mut Vec<TerminalAction>,
    send_actions: &'a mut Vec<SendAction>,
    simulator_actions: &'a mut Vec<SimulatorAction>,
    oscilloscope_actions: &'a mut Vec<OscilloscopeAction>,
    inspector_actions: &'a mut Vec<FrameInspectorAction>,
    detach_requests: &'a mut Vec<PanelTab>,
}

impl TabViewer for WorkbenchTabViewer<'_> {
    type Tab = PanelTab;

    fn id(&mut self, tab: &mut Self::Tab) -> egui::Id {
        egui::Id::unique(*tab)
    }

    fn title(&mut self, tab: &mut Self::Tab) -> egui::WidgetText {
        tab.title().into()
    }

    fn ui(&mut self, ui: &mut egui::Ui, tab: &mut Self::Tab) {
        self.active_viewports.register(ui.ctx().viewport_id());

        if self.detached_tabs.contains(tab) {
            ui.centered_and_justified(|ui| {
                ui.label(
                    egui::RichText::new(format!(
                        "「{}」已在独立窗口中显示（关闭独立窗口或点击「重置布局」可收回）",
                        tab.title()
                    ))
                    .color(self.palette.text_muted),
                );
            });
            return;
        }

        match *tab {
            PanelTab::Terminal => {
                self.terminal_actions.extend(render_terminal_panel(
                    ui,
                    self.terminal_state,
                    self.terminal_buffer,
                    self.transport_state,
                    self.available_port_count,
                    self.palette,
                ));
            }
            PanelTab::SendControl => {
                self.send_actions.extend(render_send_panel(
                    ui,
                    self.send_state,
                    self.transport_state,
                    self.is_periodic_running,
                    self.is_read_only_send,
                    self.palette,
                ));
            }
            PanelTab::Simulator => {
                self.simulator_actions.extend(render_simulator_panel(
                    ui,
                    self.simulator_state,
                    self.sim_panel_view,
                    self.protocol_kind,
                    self.active_template,
                    self.palette,
                ));
            }
            PanelTab::Oscilloscope => {
                self.oscilloscope_actions.extend(render_oscilloscope_panel(
                    ui,
                    self.oscilloscope_state,
                    self.waveform_store,
                    self.protocol_kind,
                    self.highlighted_frame,
                    self.in_simulator_mode,
                    self.sim_panel_view.streaming,
                    self.palette,
                ));
            }
            PanelTab::FrameInspector => {
                self.inspector_actions.extend(render_frame_inspector_panel(
                    ui,
                    self.frame_inspector_state,
                    self.frame_history,
                    self.active_template,
                    self.selected_frame_id,
                    self.palette,
                ));
            }
        }
    }

    fn context_menu(&mut self, ui: &mut egui::Ui, tab: &mut Self::Tab, _path: egui_dock::NodePath) {
        if !self.detached_tabs.contains(tab) && ui.button("弹出为独立窗口 (副屏)").clicked()
        {
            self.detach_requests.push(*tab);
            ui.close();
        }
    }
}

/// Builds a dockable [`DockState<PanelTab>`] matching the selected [`WorkspacePreset`].
#[must_use]
pub fn build_dock_preset(preset: WorkspacePreset) -> DockState<PanelTab> {
    match preset {
        WorkspacePreset::SerialOnly => {
            let mut dock_state = DockState::new(vec![PanelTab::Terminal]);
            let surface = dock_state.main_surface_mut();
            surface.split_below(
                NodeIndex::root(),
                0.52,
                vec![PanelTab::SendControl, PanelTab::Simulator],
            );
            dock_state
        }
        WorkspacePreset::Oscilloscope => {
            let mut dock_state = DockState::new(vec![PanelTab::Oscilloscope]);
            let surface = dock_state.main_surface_mut();
            surface.split_below(
                NodeIndex::root(),
                0.62,
                vec![PanelTab::FrameInspector, PanelTab::Simulator],
            );
            dock_state
        }
        WorkspacePreset::Workbench => {
            // Left-Watch (58%): Waveform Plotter (62%) over Frame Inspector (38%)
            // Right-Write (42%): Terminal (45%) over [SendControl, Simulator] (55%)
            let mut dock_state = DockState::new(vec![PanelTab::Oscilloscope]);
            let surface = dock_state.main_surface_mut();
            let [left_node, right_node] =
                surface.split_right(NodeIndex::root(), 0.58, vec![PanelTab::Terminal]);
            surface.split_below(left_node, 0.62, vec![PanelTab::FrameInspector]);
            surface.split_below(
                right_node,
                0.45,
                vec![PanelTab::SendControl, PanelTab::Simulator],
            );
            dock_state
        }
    }
}

/// Returns `true` if `dock_state` contains `target` anywhere across its surfaces.
#[must_use]
pub fn dock_contains_tab(dock_state: &DockState<PanelTab>, target: PanelTab) -> bool {
    dock_state.iter_all_tabs().any(|(_, tab)| *tab == target)
}

/// Brings `target` to the active foreground tab in `dock_state`, or appends it to the focused
/// leaf if it was previously removed.
pub fn focus_or_add_dock_tab(dock_state: &mut DockState<PanelTab>, target: PanelTab) {
    if let Some(tab_path) = dock_state.find_tab(&target) {
        if dock_state.set_active_tab(tab_path).is_ok() {
            dock_state.set_focused_node_and_surface(tab_path.node_path());
        } else {
            dock_state.push_to_focused_leaf(target);
        }
    } else {
        dock_state.push_to_focused_leaf(target);
    }
}

fn build_detached_viewport_builder(
    tab: PanelTab,
    app_icon: Option<&Arc<egui::IconData>>,
) -> ViewportBuilder {
    let default_size = match tab {
        PanelTab::Terminal => [960.0, 540.0],
        PanelTab::SendControl => [640.0, 260.0],
        PanelTab::Simulator => [520.0, 620.0],
        PanelTab::Oscilloscope => [1024.0, 620.0],
        PanelTab::FrameInspector => [760.0, 520.0],
    };
    let mut builder = ViewportBuilder::default()
        .with_title(format!("BaudCraft — {}", tab.title()))
        .with_inner_size(default_size);
    if let Some(icon) = app_icon {
        builder = builder.with_icon(Arc::clone(icon));
    }
    builder
}

#[allow(clippy::too_many_arguments)]
fn apply_decoded_event(
    event: DecodedEvent,
    active_protocol: ProtocolKind,
    waveform_origin_ns: &mut Option<u64>,
    waveform_origin_time_source: &mut Option<TimeSource>,
    waveform_host_origin_ns: &mut Option<u64>,
    waveform_device_last_raw_ns: &mut Option<u64>,
    waveform_device_offset_ns: &mut u64,
    waveform_last_synced_anchor: &mut Option<(u64, u64)>,
    next_app_frame_id: &mut u64,
    last_waveform_protocol: &mut Option<ProtocolKind>,
    waveform_store: &mut WaveformStore,
    frame_history: &mut FrameHistoryStore,
    oscilloscope_state: &mut OscilloscopeState,
    status_state: &mut StatusBarState,
) {
    match event {
        DecodedEvent::WaveformBatch {
            timestamp_ns,
            channels,
        } => {
            if waveform_origin_time_source.is_some_and(|src| src != TimeSource::HostRx) {
                waveform_store.clear();
                *waveform_origin_ns = None;
                *waveform_origin_time_source = None;
                *waveform_host_origin_ns = None;
                *waveform_device_last_raw_ns = None;
                *waveform_device_offset_ns = 0;
                *waveform_last_synced_anchor = None;
                oscilloscope_state.on_waveform_cleared();
            }
            let origin_ns = *waveform_origin_ns.get_or_insert(timestamp_ns);
            waveform_origin_time_source.get_or_insert(TimeSource::HostRx);
            waveform_host_origin_ns.get_or_insert(timestamp_ns);
            let rel_ts_ns = timestamp_ns.saturating_sub(origin_ns);
            *waveform_last_synced_anchor = Some((timestamp_ns, rel_ts_ns));
            waveform_store.push_sample(rel_ts_ns, &channels);
            oscilloscope_state.ensure_channels(waveform_store.channel_count());
            if active_protocol != ProtocolKind::Raw {
                *last_waveform_protocol = Some(active_protocol);
            }
        }
        DecodedEvent::WaveformBatchWithNames {
            timestamp_ns,
            channel_names,
            channels,
        } => {
            if waveform_origin_time_source.is_some_and(|src| src != TimeSource::HostRx) {
                waveform_store.clear();
                *waveform_origin_ns = None;
                *waveform_origin_time_source = None;
                *waveform_host_origin_ns = None;
                *waveform_device_last_raw_ns = None;
                *waveform_device_offset_ns = 0;
                *waveform_last_synced_anchor = None;
                oscilloscope_state.on_waveform_cleared();
            }
            let origin_ns = *waveform_origin_ns.get_or_insert(timestamp_ns);
            waveform_origin_time_source.get_or_insert(TimeSource::HostRx);
            waveform_host_origin_ns.get_or_insert(timestamp_ns);
            let rel_ts_ns = timestamp_ns.saturating_sub(origin_ns);
            *waveform_last_synced_anchor = Some((timestamp_ns, rel_ts_ns));
            waveform_store.push_sample(rel_ts_ns, &channels);
            oscilloscope_state.ensure_channels(waveform_store.channel_count());
            if !channel_names.is_empty() {
                oscilloscope_state.set_channel_names(&channel_names);
            }
            if active_protocol != ProtocolKind::Raw {
                *last_waveform_protocol = Some(active_protocol);
            }
        }
        DecodedEvent::ChannelTopologyChanged { channel_count } => {
            oscilloscope_state.ensure_channels(channel_count);
            if active_protocol != ProtocolKind::Raw {
                *last_waveform_protocol = Some(active_protocol);
            }
        }
        DecodedEvent::CodecWarning(msg) => {
            status_state.notice = Some(StatusNotice::warning(format!("协议解码警告: {msg}")));
        }
        DecodedEvent::StructuredFrame(mut frame) => {
            // Stamp an app-level monotonic frame_id so reconnects or CustomTemplate -> Raw ->
            // CustomTemplate round-trips never collide with existing FrameHistoryStore entries.
            frame.frame_id = *next_app_frame_id;
            *next_app_frame_id = next_app_frame_id.saturating_add(1);

            if frame.checksum_ok != Some(false) {
                if !frame.plot_values.is_empty() {
                    let (rel_ts_ns, effective_time_source) = match frame.time_source {
                        TimeSource::DeviceSample => {
                            let raw_dev_ns = frame.device_ts_ns.unwrap_or(frame.host_rx_ns);
                            if waveform_origin_time_source
                                .is_some_and(|src| src != TimeSource::DeviceSample)
                            {
                                // Clean transition from a pure HostRx stream into DeviceSample epoch.
                                waveform_store.clear();
                                *waveform_origin_ns = None;
                                *waveform_origin_time_source = None;
                                *waveform_host_origin_ns = None;
                                *waveform_device_last_raw_ns = None;
                                *waveform_device_offset_ns = 0;
                                *waveform_last_synced_anchor = None;
                                oscilloscope_state.on_waveform_cleared();
                            }
                            waveform_origin_time_source.get_or_insert(TimeSource::DeviceSample);
                            waveform_host_origin_ns.get_or_insert(frame.host_rx_ns);

                            let rel = if let Some(prev_raw) = *waveform_device_last_raw_ns
                                && raw_dev_ns < prev_raw
                            {
                                // MCU reset or 32-bit tick wraparound: advance offset by elapsed
                                // host wall time (>= 1 ms) and re-anchor origin at `raw_dev_ns`
                                // so post-reset samples continue monotonically without collapsing
                                // into a vertical wall.
                                let host_delta = waveform_last_synced_anchor.map_or(
                                    1_000_000,
                                    |(prev_host, _)| {
                                        frame.host_rx_ns.saturating_sub(prev_host).max(1_000_000)
                                    },
                                );
                                let prev_plot_ns = waveform_last_synced_anchor
                                    .map_or(0, |(_, prev_plot)| prev_plot);
                                *waveform_device_offset_ns =
                                    prev_plot_ns.saturating_add(host_delta);
                                *waveform_origin_ns = Some(raw_dev_ns);
                                *waveform_device_offset_ns
                            } else {
                                let origin = *waveform_origin_ns.get_or_insert(raw_dev_ns);
                                waveform_device_offset_ns
                                    .saturating_add(raw_dev_ns.saturating_sub(origin))
                            };
                            *waveform_device_last_raw_ns = Some(raw_dev_ns);
                            *waveform_last_synced_anchor = Some((frame.host_rx_ns, rel));
                            (rel, TimeSource::DeviceSample)
                        }
                        TimeSource::HostRx => {
                            if *waveform_origin_time_source == Some(TimeSource::DeviceSample)
                                && let Some((last_host, last_plot)) = *waveform_last_synced_anchor
                            {
                                // Conditional multi-message frame without DeviceTimestampMs inside
                                // an active DeviceSample stream: interpolate onto the active device
                                // timeline without wiping WaveformStore.
                                let rel = last_plot
                                    .saturating_add(frame.host_rx_ns.saturating_sub(last_host));
                                (rel, TimeSource::DeviceSample)
                            } else {
                                let origin = *waveform_origin_ns.get_or_insert(frame.host_rx_ns);
                                waveform_origin_time_source.get_or_insert(TimeSource::HostRx);
                                waveform_host_origin_ns.get_or_insert(frame.host_rx_ns);
                                let rel = frame.host_rx_ns.saturating_sub(origin);
                                *waveform_last_synced_anchor = Some((frame.host_rx_ns, rel));
                                (rel, TimeSource::HostRx)
                            }
                        }
                    };

                    waveform_store.push_sample_with_meta(
                        rel_ts_ns,
                        &frame.plot_values,
                        effective_time_source,
                        frame.seq,
                        frame.seq_modulus,
                        Some(frame.frame_id),
                    );
                    oscilloscope_state.ensure_channels(waveform_store.channel_count());
                    if !frame.plot_channel_names.is_empty() {
                        oscilloscope_state.set_channel_names(&frame.plot_channel_names);
                    }
                    if active_protocol != ProtocolKind::Raw {
                        *last_waveform_protocol = Some(active_protocol);
                    }
                } else if let Some(seq) = frame.seq {
                    // Valid non-plotted control frame (e.g. ACK / READ_INFO): advance sequence
                    // tracker without plotting so no phantom missing-frame gap is emitted.
                    waveform_store.observe_sequence_only(seq, frame.seq_modulus);
                }
            }
            frame_history.push(*frame);
        }
    }
}

fn protocol_kind_label(kind: ProtocolKind) -> &'static str {
    match kind {
        ProtocolKind::Raw => "Raw 透传",
        ProtocolKind::FireWater => "FireWater CSV",
        ProtocolKind::JustFloat => "JustFloat 二进制",
        ProtocolKind::CustomTemplate => "自定义协议模板",
    }
}

fn poll_global_shortcut_flags(ctx: &egui::Context) -> (bool, bool) {
    // Strictly guard all global shortcuts when any input widget owns keyboard focus.
    if ctx.egui_wants_keyboard_input() {
        return (false, false);
    }
    ctx.input(|i| {
        let clear = i.modifiers.command && i.key_pressed(egui::Key::L);
        let refresh = i.key_pressed(egui::Key::F5);
        (clear, refresh)
    })
}

fn is_disk_logger_error(err: &TransportError) -> bool {
    matches!(err, TransportError::Io(msg) if msg.contains("disk log") || msg.contains("disk logger"))
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use baudcraft_core::ReplayRecord;
    use baudcraft_protocols::{FaultInjection, TemplateEncodeInput, encode_template_frame};
    use baudcraft_transports::{LogSinkConfig, MockTransport};

    use super::*;
    use crate::ui::simulator_panel::SimFaultSelection;

    impl BaudCraftApp {
        /// Test fixture generating a 37-frame generic binary replay stream (`#1..=#38`, skipping
        /// `#13`, `#23` channel-2 spike to `99.00`, `#24` bad CRC) for offline replay tests.
        fn build_generic_example_records() -> Result<Vec<ReplayRecord>, String> {
            const INTERVAL_MS: u64 = 150;
            const INTERVAL_NS: u64 = INTERVAL_MS * 1_000_000;
            let tpl = ProtocolTemplate::generic_binary_example();
            let ch1_offsets: [f64; 12] = [
                0.00, 0.03, 0.06, 0.08, 0.09, 0.07, 0.04, 0.00, -0.04, -0.07, -0.06, -0.03,
            ];
            let ch2_offsets: [f64; 12] = [
                0.00, 0.18, 0.35, 0.52, 0.70, 0.88, 0.95, 0.82, 0.64, 0.45, 0.28, 0.12,
            ];

            let mut records = Vec::with_capacity(37);
            for seq in 1u64..=38 {
                if seq == 13 {
                    continue;
                }
                let idx = ((seq - 1) as usize) % ch1_offsets.len();
                let ch1 = if seq == 23 {
                    24.60
                } else {
                    24.50 + ch1_offsets[idx]
                };
                let ch2 = if seq == 23 {
                    99.00
                } else {
                    58.40 + ch2_offsets[idx]
                };
                let fault = if seq == 24 {
                    FaultInjection::CorruptChecksum
                } else {
                    FaultInjection::None
                };
                let encoded = encode_template_frame(
                    &tpl,
                    &TemplateEncodeInput {
                        field_values: vec![
                            ("节点地址".to_string(), 1.0),
                            ("通道 1".to_string(), ch1),
                            ("通道 2".to_string(), ch2),
                        ],
                        seq: Some(seq),
                        device_ts_ms: Some((seq - 1) * INTERVAL_MS),
                        fault,
                        ..TemplateEncodeInput::default()
                    },
                )?;
                records.push(ReplayRecord {
                    offset_ns: (seq - 1) * INTERVAL_NS,
                    data: encoded.wire_bytes,
                    source: None,
                });
            }
            Ok(records)
        }

        fn start_example_demo_with_speed(&mut self, ctx: &egui::Context, speed: f64) {
            let records = match Self::build_generic_example_records() {
                Ok(records) => records,
                Err(err) => {
                    self.status_state.notice = Some(StatusNotice::error(format!(
                        "启动离线录制测试流失败: {err}"
                    )));
                    return;
                }
            };
            let cfg = ReplayConfig {
                speed,
                loop_enabled: false,
                ..ReplayConfig::default()
            };
            let parts = match open_replay_from_records(records, &cfg) {
                Ok(parts) => parts,
                Err(err) => {
                    self.status_state.notice = Some(StatusNotice::error(format!(
                        "启动离线录制测试流失败: {err}"
                    )));
                    return;
                }
            };

            self.app_mode = AppTransportMode::Replay;
            self.active_template = ProtocolTemplate::generic_binary_example();
            self.frame_inspector_state
                .sync_from_template(&self.active_template);
            self.protocol_kind = ProtocolKind::CustomTemplate;

            if !dock_contains_tab(&self.dock_state, PanelTab::Oscilloscope)
                || !dock_contains_tab(&self.dock_state, PanelTab::FrameInspector)
            {
                self.apply_workspace_preset(WorkspacePreset::Workbench);
            }

            self.activate_replay_session(ctx, "离线录制测试流".to_string(), parts, None, true);
        }
    }

    fn new_headless_app_with_session(session: SessionEngine) -> BaudCraftApp {
        let active_template = ProtocolTemplate::generic_binary_example();
        let frame_inspector_state = FrameInspectorState::from_template(&active_template);
        let simulator_state = SimulatorPanelState::from_template(&active_template);
        let sim_responder_config = Arc::new(Mutex::new(
            simulator_state.create_responder_snapshot(ProtocolKind::Raw, &active_template),
        ));
        BaudCraftApp {
            app_mode: AppTransportMode::Serial,
            config: SerialConfig {
                port_name: "COM9".to_string(),
                ..SerialConfig::default()
            },
            protocol_kind: ProtocolKind::Raw,
            active_template,
            last_waveform_protocol: None,
            waveform_origin_ns: None,
            waveform_origin_time_source: None,
            waveform_host_origin_ns: None,
            waveform_device_last_raw_ns: None,
            waveform_device_offset_ns: 0,
            waveform_last_synced_anchor: None,
            next_app_frame_id: 1,
            workspace_preset: WorkspacePreset::Workbench,
            transport_state: TransportState::Connected,
            session: Some(session),
            sim_handle: None,
            sim_shared_seq: Arc::new(AtomicU64::new(0)),
            sim_pending_one_shot: Arc::new(Mutex::new(None)),
            sim_live_stream_config: None,
            sim_responder_config,
            sim_stream_limit_reached: Arc::new(AtomicU64::new(0)),
            sim_repaint_hook: None,
            pending_open: None,
            pending_replay_open: None,
            next_open_attempt_id: 1,
            replay_source_label: None,
            replay_data_source: None,
            cached_replay_progress: None,
            replay_loop_enabled: false,
            replay_loop_eof_since: None,
            terminal_buffer: TerminalBuffer::default(),
            waveform_store: WaveformStore::default(),
            frame_history: FrameHistoryStore::default(),
            selected_frame_id: None,
            toolbar_state: ToolbarState::default(),
            terminal_state: TerminalPanelState::default(),
            send_state: SendPanelState::default(),
            simulator_state,
            oscilloscope_state: OscilloscopeState::new(),
            frame_inspector_state,
            status_state: StatusBarState::default(),
            cached_stats: SessionStatsSnapshot::default(),
            cached_log_dropped: 0,
            cached_log_errors: 0,
            cached_is_logging: true,
            cached_periodic_running: true,
            dock_state: build_dock_preset(WorkspacePreset::Workbench),
            detached_tabs: HashSet::new(),
            active_viewports: ViewportRegistry::new(),
            theme_mode: ThemeMode::Light,
            settings_path: None,
            settings_dirty: false,
            last_saved_settings: AppSettings::default(),
            app_icon: None,
            main_hwnd: None,
            dwm_sync_frames_remaining: 0,
        }
    }

    #[test]
    fn test_fatal_transport_error_shuts_down_session_flushes_log_and_keeps_error_for_reconnect() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let temp_log = std::env::temp_dir().join(format!(
            "baudcraft_fatal_err_flush_{}_{}.bin",
            std::process::id(),
            nanos
        ));

        let (parts, harness) = MockTransport::new_pair();
        let session =
            SessionEngine::spawn_with_log(parts, Some(LogSinkConfig::RawBinary(temp_log.clone())));
        session
            .start_periodic_tx(Duration::from_millis(20), b"HB".to_vec())
            .expect("start periodic TX");

        let mut app = new_headless_app_with_session(session);
        // Drain initial Connected state
        app.poll_active_session_events();
        assert!(app.session.is_some());
        assert!(app.cached_is_logging);
        assert!(app.cached_periodic_running);

        // Inject pre-disconnect RX payload then simulate sudden physical USB unplug
        let payload = b"LAST_FRAME_BEFORE_UNPLUG\r\n";
        harness.inject_rx(payload);
        harness.trigger_disconnect();

        // Poll until fatal Disconnected error is processed and old session is cleaned up
        let deadline = Instant::now() + Duration::from_secs(2);
        while app.session.is_some() && Instant::now() < deadline {
            app.poll_active_session_events();
            thread::sleep(Duration::from_millis(2));
        }

        // Old SessionEngine must be dropped & flushed immediately so COM handle is released
        assert!(
            app.session.is_none(),
            "fatal transport error must shut down and release old SessionEngine immediately"
        );
        assert!(
            !app.cached_is_logging,
            "logging indicator must reset after fatal transport error"
        );
        assert!(
            !app.cached_periodic_running,
            "periodic TX indicator must reset after fatal transport error"
        );
        assert!(
            matches!(
                app.transport_state,
                TransportState::Error(TransportError::Disconnected(_))
            ),
            "transport_state must remain Error(Disconnected) to expose one-click reconnect"
        );

        // Residual RX data and disk log must be 100% preserved & flushed
        assert!(
            app.terminal_buffer.lines().iter().any(|l| {
                l.direction == baudcraft_core::Direction::Rx
                    && l.as_ascii_text() == "LAST_FRAME_BEFORE_UNPLUG"
            }),
            "pre-disconnect RX frame must be drained into TerminalBuffer before session drop"
        );
        let on_disk = std::fs::read(&temp_log).expect("flushed disk log must exist");
        assert_eq!(on_disk, payload);

        let _ = std::fs::remove_file(&temp_log);
    }

    #[test]
    fn test_viewport_registry_tracks_secondary_viewports_and_preserves_root() {
        let registry = ViewportRegistry::new();
        assert_eq!(registry.snapshot().len(), 1);
        assert!(registry.snapshot().contains(&ViewportId::ROOT));

        // ROOT must never be removed
        registry.unregister(ViewportId::ROOT);
        assert_eq!(registry.snapshot().len(), 1);
        assert!(registry.snapshot().contains(&ViewportId::ROOT));

        let term_vp = PanelTab::Terminal.secondary_viewport_id();
        let send_vp = PanelTab::SendControl.secondary_viewport_id();
        let scope_vp = PanelTab::Oscilloscope.secondary_viewport_id();
        assert_ne!(term_vp, ViewportId::ROOT);
        assert_ne!(term_vp, send_vp);
        assert_ne!(scope_vp, term_vp);
        assert_ne!(scope_vp, send_vp);

        registry.register(term_vp);
        registry.register(send_vp);
        let snap = registry.snapshot();
        assert_eq!(snap.len(), 3);
        assert!(snap.contains(&ViewportId::ROOT));
        assert!(snap.contains(&term_vp));
        assert!(snap.contains(&send_vp));

        registry.unregister(term_vp);
        let after = registry.snapshot();
        assert_eq!(after.len(), 2);
        assert!(!after.contains(&term_vp));
        assert!(after.contains(&send_vp));
    }

    #[test]
    fn test_layout_presets_construct_expected_dock_tabs() {
        use egui_dock::Node;

        let serial_only = build_dock_preset(WorkspacePreset::SerialOnly);
        let scope_only = build_dock_preset(WorkspacePreset::Oscilloscope);
        let all_in_one = build_dock_preset(WorkspacePreset::Workbench);

        // 1. Tab membership checks
        assert!(dock_contains_tab(&serial_only, PanelTab::Terminal));
        assert!(dock_contains_tab(&serial_only, PanelTab::SendControl));
        assert!(dock_contains_tab(&serial_only, PanelTab::Simulator));
        assert!(!dock_contains_tab(&serial_only, PanelTab::Oscilloscope));
        assert!(!dock_contains_tab(&serial_only, PanelTab::FrameInspector));

        assert!(dock_contains_tab(&scope_only, PanelTab::Oscilloscope));
        assert!(dock_contains_tab(&scope_only, PanelTab::FrameInspector));
        assert!(dock_contains_tab(&scope_only, PanelTab::Simulator));
        assert!(!dock_contains_tab(&scope_only, PanelTab::Terminal));

        assert!(dock_contains_tab(&all_in_one, PanelTab::Terminal));
        assert!(dock_contains_tab(&all_in_one, PanelTab::SendControl));
        assert!(dock_contains_tab(&all_in_one, PanelTab::Simulator));
        assert!(dock_contains_tab(&all_in_one, PanelTab::Oscilloscope));
        assert!(dock_contains_tab(&all_in_one, PanelTab::FrameInspector));

        // 2. Verify Workbench Left-Watch (58% -> Oscilloscope 62% / FrameInspector 38%) +
        //    Right-Write (42% -> Terminal 45% / [SendControl, Simulator] 55%) geometry
        let wb_tree = all_in_one.main_surface();
        match &wb_tree[NodeIndex::root()] {
            Node::Horizontal(split) => assert!(
                (split.fraction - 0.58).abs() < 1e-4,
                "Workbench left/right split must be 0.58, got {}",
                split.fraction
            ),
            other => panic!("Workbench root must be Horizontal split, got {other:?}"),
        }
        let left_idx = NodeIndex::root().left();
        let right_idx = NodeIndex::root().right();
        match &wb_tree[left_idx] {
            Node::Vertical(split) => assert!(
                (split.fraction - 0.62).abs() < 1e-4,
                "Workbench left vertical split must be 0.62, got {}",
                split.fraction
            ),
            other => panic!("Workbench left column must be Vertical split, got {other:?}"),
        }
        assert_eq!(
            wb_tree[left_idx.left()].tabs(),
            Some(&[PanelTab::Oscilloscope][..])
        );
        assert_eq!(
            wb_tree[left_idx.right()].tabs(),
            Some(&[PanelTab::FrameInspector][..])
        );

        match &wb_tree[right_idx] {
            Node::Vertical(split) => assert!(
                (split.fraction - 0.45).abs() < 1e-4,
                "Workbench right vertical split must be 0.45, got {}",
                split.fraction
            ),
            other => panic!("Workbench right column must be Vertical split, got {other:?}"),
        }
        assert_eq!(
            wb_tree[right_idx.left()].tabs(),
            Some(&[PanelTab::Terminal][..])
        );
        assert_eq!(
            wb_tree[right_idx.right()].tabs(),
            Some(&[PanelTab::SendControl, PanelTab::Simulator][..])
        );

        // 3. Verify SerialOnly balanced 52% Terminal / 48% [SendControl, Simulator]
        let serial_tree = serial_only.main_surface();
        match &serial_tree[NodeIndex::root()] {
            Node::Vertical(split) => assert!(
                (split.fraction - 0.52).abs() < 1e-4,
                "SerialOnly vertical split must be 0.52, got {}",
                split.fraction
            ),
            other => panic!("SerialOnly root must be Vertical split, got {other:?}"),
        }
        assert_eq!(
            serial_tree[NodeIndex::root().left()].tabs(),
            Some(&[PanelTab::Terminal][..])
        );
        assert_eq!(
            serial_tree[NodeIndex::root().right()].tabs(),
            Some(&[PanelTab::SendControl, PanelTab::Simulator][..])
        );

        // 4. Verify Oscilloscope preset keeps 62% Oscilloscope / 38% [FrameInspector, Simulator]
        let scope_tree = scope_only.main_surface();
        match &scope_tree[NodeIndex::root()] {
            Node::Vertical(split) => assert!(
                (split.fraction - 0.62).abs() < 1e-4,
                "Oscilloscope vertical split must be 0.62, got {}",
                split.fraction
            ),
            other => panic!("Oscilloscope root must be Vertical split, got {other:?}"),
        }
        assert_eq!(
            scope_tree[NodeIndex::root().left()].tabs(),
            Some(&[PanelTab::Oscilloscope][..])
        );
        assert_eq!(
            scope_tree[NodeIndex::root().right()].tabs(),
            Some(&[PanelTab::FrameInspector, PanelTab::Simulator][..])
        );
    }

    #[test]
    fn test_protocol_hot_switch_and_4ms_budget_waveform_drain() {
        let (parts, harness) = MockTransport::new_pair();
        let session = SessionEngine::spawn_default(parts);
        let mut app = new_headless_app_with_session(session);
        let ctx = egui::Context::default();

        // Hot-switch active session to FireWater CSV via toolbar action
        app.handle_toolbar_actions(
            &ctx,
            vec![ToolbarAction::SetProtocol(ProtocolKind::FireWater)],
        );
        assert_eq!(app.protocol_kind, ProtocolKind::FireWater);
        assert_eq!(
            app.session
                .as_ref()
                .expect("active session")
                .active_protocol(),
            ProtocolKind::FireWater
        );

        // Inject FireWater frames and drain into WaveformStore via poll_active_session_events
        harness.inject_rx(b"1.25,2.50,-3.75\n4.00,5.00,6.00\n");

        let deadline = Instant::now() + Duration::from_secs(2);
        while app.waveform_store.len() < 2 && Instant::now() < deadline {
            app.poll_active_session_events();
            thread::sleep(Duration::from_millis(2));
        }

        assert_eq!(app.waveform_store.len(), 2);
        assert_eq!(app.waveform_store.channel_count(), 3);
        assert_eq!(app.oscilloscope_state.visible_channels.len(), 3);
        assert_eq!(app.waveform_store.latest_value(0), Some(4.0));
        assert_eq!(app.waveform_store.latest_value(2), Some(6.0));

        // Clear waveform action resets store cleanly
        app.handle_oscilloscope_actions(&ctx, vec![OscilloscopeAction::ClearWaveform]);
        assert!(app.waveform_store.is_empty());

        // Switching layout preset updates dock tabs immediately
        app.handle_toolbar_actions(
            &ctx,
            vec![ToolbarAction::SetWorkspacePreset(
                WorkspacePreset::SerialOnly,
            )],
        );
        assert_eq!(app.workspace_preset, WorkspacePreset::SerialOnly);
        assert!(!dock_contains_tab(&app.dock_state, PanelTab::Oscilloscope));
        assert!(dock_contains_tab(&app.dock_state, PanelTab::Terminal));
    }

    #[test]
    fn test_disk_logger_error_classification_preserves_transport_connection() {
        assert!(is_disk_logger_error(&TransportError::Io(
            "failed to open disk log 'foo.bin': access denied".to_string()
        )));
        assert!(!is_disk_logger_error(&TransportError::Disconnected(
            "USB cable unplugged".to_string()
        )));
        assert!(!is_disk_logger_error(&TransportError::PortBusy));
    }

    #[test]
    fn test_writer_fatal_error_with_streaming_reader_shuts_down_without_livelock() {
        use std::sync::atomic::{AtomicBool, Ordering};

        use baudcraft_core::{TransportCanceller, TransportReader, TransportWriter};

        struct StreamCanceller(Arc<AtomicBool>);
        impl TransportCanceller for StreamCanceller {
            fn cancel(&self) {
                self.0.store(true, Ordering::Release);
            }
        }

        struct ContinuousStreamReader {
            cancelled: Arc<AtomicBool>,
        }
        impl TransportReader for ContinuousStreamReader {
            fn read_chunk(&mut self, buf: &mut [u8]) -> Result<usize, TransportError> {
                if self.cancelled.load(Ordering::Acquire) {
                    return Err(TransportError::Disconnected(
                        "stream reader cancelled".to_string(),
                    ));
                }
                let msg = b"STREAM_LINE\n";
                let len = msg.len().min(buf.len());
                buf[..len].copy_from_slice(&msg[..len]);
                Ok(len)
            }

            fn cancel(&self) {
                self.cancelled.store(true, Ordering::Release);
            }

            fn canceller(&self) -> Arc<dyn TransportCanceller> {
                Arc::new(StreamCanceller(Arc::clone(&self.cancelled)))
            }
        }

        struct FailingWriter;
        impl TransportWriter for FailingWriter {
            fn write_all(&mut self, _data: &[u8]) -> Result<(), TransportError> {
                Err(TransportError::Io(
                    "simulated fatal TX write failure".to_string(),
                ))
            }
        }

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let temp_log = std::env::temp_dir().join(format!(
            "baudcraft_writer_fatal_nolivelock_{}_{}.bin",
            std::process::id(),
            nanos
        ));

        let ((_mock_reader, _mock_writer, control), _harness) = MockTransport::new_pair();
        let reader_cancelled = Arc::new(AtomicBool::new(false));
        let parts: TransportParts = (
            Box::new(ContinuousStreamReader {
                cancelled: Arc::clone(&reader_cancelled),
            }),
            Box::new(FailingWriter),
            control,
        );
        let session =
            SessionEngine::spawn_with_log(parts, Some(LogSinkConfig::RawBinary(temp_log.clone())));

        let mut app = new_headless_app_with_session(session);
        // Trigger fatal writer error while reader continuously floods `rx_rx`.
        assert!(
            app.session
                .as_ref()
                .expect("session active")
                .send_bytes(b"BOOM".to_vec())
        );

        let start = Instant::now();
        let deadline = start + Duration::from_secs(2);
        while app.session.is_some() && Instant::now() < deadline {
            app.poll_active_session_events();
            thread::sleep(Duration::from_millis(2));
        }

        assert!(
            app.session.is_none(),
            "poll_active_session_events must shut down session promptly without livelocking"
        );
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "shutdown took too long: {:?}",
            start.elapsed()
        );
        assert!(
            reader_cancelled.load(Ordering::Acquire),
            "continuous reader must be cancelled before residual RX drain"
        );
        assert!(!app.cached_is_logging);
        assert!(!app.cached_periodic_running);
        assert!(matches!(
            app.transport_state,
            TransportState::Error(TransportError::Io(ref msg))
                if msg.contains("simulated fatal TX write failure")
        ));
        assert!(app.cached_stats.rx_bytes > 0);
        assert!(!app.terminal_buffer.lines().is_empty());

        let on_disk = std::fs::read(&temp_log).expect("flushed disk log must exist");
        assert!(!on_disk.is_empty());
        assert_eq!(
            on_disk.len() as u64 + app.cached_log_dropped * b"STREAM_LINE\n".len() as u64,
            app.cached_stats.rx_bytes,
            "all reader bytes must be accounted for between flushed disk log and tracked drops"
        );

        let _ = std::fs::remove_file(&temp_log);
    }

    #[test]
    fn test_refresh_ports_while_connected_or_connecting_preserves_active_port_and_identity() {
        let (parts, _harness) = MockTransport::new_pair();
        let session = SessionEngine::spawn_default(parts);
        let mut app = new_headless_app_with_session(session);

        let original_identity = PortInfo {
            port_name: "COM9".to_string(),
            description: "CP2102 USB to UART".to_string(),
            vid_pid: Some((0x10C4, 0xEA60)),
            serial_number: Some("SN-ACTIVE".to_string()),
        };
        let other_port = PortInfo {
            port_name: "COM12".to_string(),
            description: "USB-SERIAL CH340".to_string(),
            vid_pid: Some((0x1A86, 0x7523)),
            serial_number: None,
        };
        app.config.port_name = "COM9".to_string();
        app.toolbar_state.ports = vec![original_identity.clone()];
        app.toolbar_state.last_connected_identity = Some(original_identity.clone());

        // 1. Connected + empty port list: updates observable list only, never mutates config/identity.
        app.transport_state = TransportState::Connected;
        app.apply_refreshed_ports(Vec::new());
        assert!(app.toolbar_state.ports.is_empty());
        assert_eq!(app.config.port_name, "COM9");
        assert_eq!(
            app.toolbar_state.last_connected_identity.as_ref(),
            Some(&original_identity)
        );

        // 2. Connected + different port list: still preserves active config/identity.
        app.apply_refreshed_ports(vec![other_port.clone()]);
        assert_eq!(app.toolbar_state.ports, vec![other_port.clone()]);
        assert_eq!(app.config.port_name, "COM9");
        assert_eq!(
            app.toolbar_state.last_connected_identity.as_ref(),
            Some(&original_identity)
        );

        // 3. Connecting + empty/new port list: preserves pending connection config/identity.
        app.transport_state = TransportState::Connecting;
        app.apply_refreshed_ports(Vec::new());
        assert!(app.toolbar_state.ports.is_empty());
        assert_eq!(app.config.port_name, "COM9");
        assert_eq!(
            app.toolbar_state.last_connected_identity.as_ref(),
            Some(&original_identity)
        );

        app.apply_refreshed_ports(vec![other_port.clone()]);
        assert_eq!(app.toolbar_state.ports, vec![other_port.clone()]);
        assert_eq!(app.config.port_name, "COM9");
        assert_eq!(
            app.toolbar_state.last_connected_identity.as_ref(),
            Some(&original_identity)
        );

        // 4. Disconnected: normal discovery updates config.port_name as expected.
        app.shutdown_active_session();
        app.transport_state = TransportState::Disconnected;
        app.apply_refreshed_ports(vec![other_port]);
        assert_eq!(app.config.port_name, "COM12");
    }

    #[test]
    fn test_toggle_theme_updates_mode_context_theme_and_arms_dwm_sync() {
        let (parts, _harness) = MockTransport::new_pair();
        let session = SessionEngine::spawn_default(parts);
        let mut app = new_headless_app_with_session(session);
        let ctx = egui::Context::default();
        theme::apply_theme(&ctx, app.theme_mode);

        assert_eq!(app.theme_mode, ThemeMode::Light);
        assert_eq!(ctx.theme(), egui::Theme::Light);

        app.handle_toolbar_actions(&ctx, vec![ToolbarAction::ToggleTheme]);
        assert_eq!(app.theme_mode, ThemeMode::Dark);
        assert_eq!(ctx.theme(), egui::Theme::Dark);
        assert_eq!(app.dwm_sync_frames_remaining, 2);

        app.toggle_theme(&ctx);
        assert_eq!(app.theme_mode, ThemeMode::Light);
        assert_eq!(ctx.theme(), egui::Theme::Light);
        assert_eq!(app.dwm_sync_frames_remaining, 2);
    }

    #[test]
    fn test_detaching_tab_registers_viewport_and_arms_dwm_sync_for_secondary_window() {
        let (parts, _harness) = MockTransport::new_pair();
        let session = SessionEngine::spawn_default(parts);
        let mut app = new_headless_app_with_session(session);
        let ctx = egui::Context::default();

        assert_eq!(app.dwm_sync_frames_remaining, 0);
        app.detach_tab(&ctx, PanelTab::Terminal);

        assert!(app.detached_tabs.contains(&PanelTab::Terminal));
        assert!(
            app.active_viewports
                .snapshot()
                .contains(&PanelTab::Terminal.secondary_viewport_id())
        );
        assert_eq!(app.dwm_sync_frames_remaining, 2);
    }

    #[test]
    fn test_reattach_restores_closed_tab_without_duplicating_docked_tab() {
        let (parts, _harness) = MockTransport::new_pair();
        let session = SessionEngine::spawn_default(parts);
        let mut app = new_headless_app_with_session(session);
        let ctx = egui::Context::default();
        let count_tab = |dock: &DockState<PanelTab>, target: PanelTab| {
            dock.iter_all_tabs().filter(|(_, t)| **t == target).count()
        };

        // Still docked: reattach must not create a duplicate tab
        app.detach_tab(&ctx, PanelTab::Oscilloscope);
        app.reattach_tab(PanelTab::Oscilloscope);
        assert!(!app.detached_tabs.contains(&PanelTab::Oscilloscope));
        assert!(
            !app.active_viewports
                .snapshot()
                .contains(&PanelTab::Oscilloscope.secondary_viewport_id())
        );
        assert_eq!(count_tab(&app.dock_state, PanelTab::Oscilloscope), 1);

        // Placeholder closed inside the dock while detached: reattach must restore it
        app.detach_tab(&ctx, PanelTab::Oscilloscope);
        app.dock_state.retain_tabs(|t| *t != PanelTab::Oscilloscope);
        assert!(!dock_contains_tab(&app.dock_state, PanelTab::Oscilloscope));
        app.reattach_tab(PanelTab::Oscilloscope);
        assert_eq!(count_tab(&app.dock_state, PanelTab::Oscilloscope), 1);
    }

    #[test]
    fn test_active_protocol_hot_switch_clears_waveform_and_resets_primary_while_raw_preserves() {
        let (parts, harness) = MockTransport::new_pair();
        let session = SessionEngine::spawn_default(parts);
        let mut app = new_headless_app_with_session(session);
        let ctx = egui::Context::default();

        // 1. Start in FireWater and stream a 6-channel sample; select CH5 (index 4) as primary
        app.handle_toolbar_actions(
            &ctx,
            vec![ToolbarAction::SetProtocol(ProtocolKind::FireWater)],
        );
        harness.inject_rx(b"1.0,2.0,3.0,4.0,5.0,6.0\n");
        let deadline = Instant::now() + Duration::from_secs(2);
        while app.waveform_store.is_empty() && Instant::now() < deadline {
            app.poll_active_session_events();
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(app.waveform_store.len(), 1);
        assert_eq!(app.waveform_store.channel_count(), 6);
        app.oscilloscope_state.primary_channel = 4; // CH5

        // 2. Switching to Raw must preserve existing waveform data and primary_channel (for analysis/CSV export)
        app.handle_toolbar_actions(&ctx, vec![ToolbarAction::SetProtocol(ProtocolKind::Raw)]);
        assert_eq!(app.protocol_kind, ProtocolKind::Raw);
        assert_eq!(app.waveform_store.len(), 1);
        assert_eq!(app.waveform_store.channel_count(), 6);
        assert_eq!(app.oscilloscope_state.primary_channel, 4);

        // 3. Re-enter FireWater (Raw -> FireWater preserves existing data) then hot-switch directly
        //    to JustFloat (FireWater -> JustFloat MUST clear store and reset primary_channel = 0)
        app.handle_toolbar_actions(
            &ctx,
            vec![ToolbarAction::SetProtocol(ProtocolKind::FireWater)],
        );
        assert_eq!(app.waveform_store.len(), 1);
        assert_eq!(app.oscilloscope_state.primary_channel, 4);

        app.handle_toolbar_actions(
            &ctx,
            vec![ToolbarAction::SetProtocol(ProtocolKind::JustFloat)],
        );
        assert_eq!(app.protocol_kind, ProtocolKind::JustFloat);
        assert!(
            app.waveform_store.is_empty(),
            "hot-switching FireWater -> JustFloat must clear stale waveform samples"
        );
        assert_eq!(
            app.waveform_store.channel_count(),
            0,
            "hot-switching FireWater -> JustFloat must clear stale channel topology"
        );
        assert_eq!(
            app.oscilloscope_state.primary_channel, 0,
            "on_waveform_cleared must reset primary_channel to 0"
        );

        // 4. Stream a 2-channel JustFloat frame and confirm clean 2-channel topology with no ghost channels
        let mut jf_frame = Vec::with_capacity(12);
        jf_frame.extend_from_slice(&1.5_f32.to_le_bytes());
        jf_frame.extend_from_slice(&(-2.25_f32).to_le_bytes());
        jf_frame.extend_from_slice(&[0x00, 0x00, 0x80, 0x7F]);
        harness.inject_rx(&jf_frame);

        let deadline = Instant::now() + Duration::from_secs(2);
        while app.waveform_store.is_empty() && Instant::now() < deadline {
            app.poll_active_session_events();
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(app.waveform_store.len(), 1);
        assert_eq!(app.waveform_store.channel_count(), 2);
        assert_eq!(app.oscilloscope_state.primary_channel, 0);
        assert_eq!(app.waveform_store.latest_value(0), Some(1.5));
        assert_eq!(app.waveform_store.latest_value(1), Some(-2.25));
    }

    #[test]
    fn test_waveform_timestamps_anchor_unix_epoch_to_zero_preserving_sub_ms_precision() {
        let (parts, _harness) = MockTransport::new_pair();
        let session = SessionEngine::spawn_default(parts);
        let mut app = new_headless_app_with_session(session);
        app.protocol_kind = ProtocolKind::FireWater;

        let base_unix_ns: u64 = 1_797_168_404_000_000_000;
        for (offset_ns, val) in [(0_u64, 1.0), (500_000_u64, 2.0), (1_000_000_u64, 3.0)] {
            apply_decoded_event(
                DecodedEvent::WaveformBatch {
                    timestamp_ns: base_unix_ns + offset_ns,
                    channels: vec![val],
                },
                app.protocol_kind,
                &mut app.waveform_origin_ns,
                &mut app.waveform_origin_time_source,
                &mut app.waveform_host_origin_ns,
                &mut app.waveform_device_last_raw_ns,
                &mut app.waveform_device_offset_ns,
                &mut app.waveform_last_synced_anchor,
                &mut app.next_app_frame_id,
                &mut app.last_waveform_protocol,
                &mut app.waveform_store,
                &mut app.frame_history,
                &mut app.oscilloscope_state,
                &mut app.status_state,
            );
        }

        assert_eq!(app.waveform_origin_ns, Some(base_unix_ns));
        assert_eq!(app.waveform_store.len(), 3);
        let mut pts = Vec::new();
        app.waveform_store
            .downsample_minmax(0, 0.0, 1.0, 16, &mut pts);
        assert_eq!(pts.len(), 3);
        assert_eq!(pts[0], [0.0, 1.0]);
        assert!((pts[1][0] - 0.0005).abs() < 1e-12, "got {:?}", pts[1]);
        assert_eq!(pts[1][1], 2.0);
        assert!((pts[2][0] - 0.001).abs() < 1e-12, "got {:?}", pts[2]);
        assert_eq!(pts[2][1], 3.0);

        // Clearing waveform must reset `waveform_origin_ns` so subsequent samples re-anchor at 0.0s.
        let ctx = egui::Context::default();
        app.handle_oscilloscope_actions(&ctx, vec![OscilloscopeAction::ClearWaveform]);
        assert!(app.waveform_store.is_empty());
        assert_eq!(app.waveform_origin_ns, None);
        assert_eq!(app.last_waveform_protocol, None);

        let later_unix_ns = base_unix_ns + 42_000_000_000;
        apply_decoded_event(
            DecodedEvent::WaveformBatch {
                timestamp_ns: later_unix_ns,
                channels: vec![9.5],
            },
            app.protocol_kind,
            &mut app.waveform_origin_ns,
            &mut app.waveform_origin_time_source,
            &mut app.waveform_host_origin_ns,
            &mut app.waveform_device_last_raw_ns,
            &mut app.waveform_device_offset_ns,
            &mut app.waveform_last_synced_anchor,
            &mut app.next_app_frame_id,
            &mut app.last_waveform_protocol,
            &mut app.waveform_store,
            &mut app.frame_history,
            &mut app.oscilloscope_state,
            &mut app.status_state,
        );
        assert_eq!(app.waveform_origin_ns, Some(later_unix_ns));
        assert_eq!(app.waveform_store.time_bounds(), Some((0.0, 0.0)));
        assert_eq!(app.waveform_store.latest_value(0), Some(9.5));
    }

    #[test]
    fn test_two_step_protocol_switch_via_raw_clears_stale_waveform_and_preserves_same_protocol() {
        let (parts, harness) = MockTransport::new_pair();
        let session = SessionEngine::spawn_default(parts);
        let mut app = new_headless_app_with_session(session);
        let ctx = egui::Context::default();

        // 1. Stream a 6-channel FireWater sample and select CH5 (index 4).
        app.handle_toolbar_actions(
            &ctx,
            vec![ToolbarAction::SetProtocol(ProtocolKind::FireWater)],
        );
        harness.inject_rx(b"1.0,2.0,3.0,4.0,5.0,6.0\n");
        let deadline = Instant::now() + Duration::from_secs(2);
        while app.waveform_store.is_empty() && Instant::now() < deadline {
            app.poll_active_session_events();
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(app.waveform_store.len(), 1);
        assert_eq!(app.waveform_store.channel_count(), 6);
        assert_eq!(app.last_waveform_protocol, Some(ProtocolKind::FireWater));
        assert!(app.waveform_origin_ns.is_some());
        let fw_origin = app.waveform_origin_ns;
        app.oscilloscope_state.primary_channel = 4;

        // 2. FireWater -> Raw -> FireWater must preserve existing waveform data, origin, and primary channel.
        app.handle_toolbar_actions(&ctx, vec![ToolbarAction::SetProtocol(ProtocolKind::Raw)]);
        assert_eq!(app.waveform_store.len(), 1);
        assert_eq!(app.waveform_store.channel_count(), 6);
        assert_eq!(app.waveform_origin_ns, fw_origin);
        assert_eq!(app.last_waveform_protocol, Some(ProtocolKind::FireWater));

        app.handle_toolbar_actions(
            &ctx,
            vec![ToolbarAction::SetProtocol(ProtocolKind::FireWater)],
        );
        assert_eq!(app.waveform_store.len(), 1);
        assert_eq!(app.waveform_store.channel_count(), 6);
        assert_eq!(app.waveform_origin_ns, fw_origin);
        assert_eq!(app.oscilloscope_state.primary_channel, 4);

        // 3. FireWater -> Raw -> JustFloat MUST clear stale 6-channel waveform, reset origin and primary_channel = 0.
        app.handle_toolbar_actions(&ctx, vec![ToolbarAction::SetProtocol(ProtocolKind::Raw)]);
        assert_eq!(app.waveform_store.len(), 1);
        assert_eq!(app.waveform_store.channel_count(), 6);

        app.handle_toolbar_actions(
            &ctx,
            vec![ToolbarAction::SetProtocol(ProtocolKind::JustFloat)],
        );
        assert_eq!(app.protocol_kind, ProtocolKind::JustFloat);
        assert!(
            app.waveform_store.is_empty(),
            "two-step FireWater -> Raw -> JustFloat must clear stale FireWater waveform"
        );
        assert_eq!(app.waveform_store.channel_count(), 0);
        assert_eq!(app.waveform_origin_ns, None);
        assert_eq!(app.last_waveform_protocol, None);
        assert_eq!(app.oscilloscope_state.primary_channel, 0);

        // 4. Inject 2-channel JustFloat frame and confirm clean 2-channel topology anchored at 0.0s.
        let mut jf_frame = Vec::with_capacity(12);
        jf_frame.extend_from_slice(&2.25_f32.to_le_bytes());
        jf_frame.extend_from_slice(&(-4.5_f32).to_le_bytes());
        jf_frame.extend_from_slice(&[0x00, 0x00, 0x80, 0x7F]);
        harness.inject_rx(&jf_frame);

        let deadline = Instant::now() + Duration::from_secs(2);
        while app.waveform_store.is_empty() && Instant::now() < deadline {
            app.poll_active_session_events();
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(app.waveform_store.len(), 1);
        assert_eq!(app.waveform_store.channel_count(), 2);
        assert_eq!(app.waveform_store.time_bounds(), Some((0.0, 0.0)));
        assert_eq!(app.last_waveform_protocol, Some(ProtocolKind::JustFloat));
        assert_eq!(app.oscilloscope_state.primary_channel, 0);
    }

    #[test]
    fn test_detached_viewport_builder_attaches_shared_app_icon() {
        let icon = Arc::new(egui::IconData {
            rgba: vec![255; 4 * 4 * 4],
            width: 4,
            height: 4,
        });
        let builder = build_detached_viewport_builder(PanelTab::Oscilloscope, Some(&icon));
        let attached = builder
            .icon
            .as_ref()
            .expect("detached viewport builder must bind the shared application icon");
        assert!(Arc::ptr_eq(attached, &icon));

        let builder_no_icon = build_detached_viewport_builder(PanelTab::Terminal, None);
        assert!(builder_no_icon.icon.is_none());
    }

    #[test]
    fn test_full_workbench_responsive_layout_across_window_sizes() {
        let sizes = [
            ("min_900x560", 900.0_f32, 560.0_f32, 92.0_f32, 86.0_f32),
            (
                "default_1280x820",
                1280.0_f32,
                820.0_f32,
                92.0_f32,
                50.0_f32,
            ),
            ("wide_1600x900", 1600.0_f32, 900.0_f32, 54.0_f32, 50.0_f32),
            (
                "fullscreen_1920x1080",
                1920.0_f32,
                1080.0_f32,
                54.0_f32,
                50.0_f32,
            ),
        ];

        for mode in [ThemeMode::Light, ThemeMode::Dark] {
            for (label, w, h, max_toolbar_h, max_status_h) in sizes {
                let (parts, _harness) = MockTransport::new_pair();
                let session = SessionEngine::spawn_default(parts);
                let mut app = new_headless_app_with_session(session);
                app.theme_mode = mode;
                app.cached_is_logging = false;
                app.cached_periodic_running = false;

                let ctx = egui::Context::default();
                theme::install_fonts_and_theme(&ctx, mode);
                let palette = ThemePalette::for_mode(mode);

                let mut top_rect = egui::Rect::NOTHING;
                let mut bottom_rect = egui::Rect::NOTHING;
                let mut central_rect = egui::Rect::NOTHING;

                let raw_input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::Vec2::new(w, h),
                    )),
                    ..Default::default()
                };
                let mut out = ctx.run_ui(raw_input, |ui| {
                    let sim_view = app.simulator_toolbar_view();
                    top_rect = egui::Panel::top("test_wb_top")
                        .frame(
                            egui::Frame::side_top_panel(ui.style())
                                .fill(palette.bg_panel)
                                .stroke(egui::Stroke::new(1.0, palette.border))
                                .inner_margin(egui::Margin::symmetric(12, 8)),
                        )
                        .show(ui, |ui| {
                            render_toolbar(
                                ui,
                                &mut app.toolbar_state,
                                &mut app.config,
                                app.app_mode,
                                sim_view,
                                ReplayToolbarView::default(),
                                &app.transport_state,
                                app.protocol_kind,
                                app.workspace_preset,
                                app.theme_mode,
                                &palette,
                            )
                        })
                        .response
                        .rect;

                    bottom_rect = egui::Panel::bottom("test_wb_bottom")
                        .frame(
                            egui::Frame::side_top_panel(ui.style())
                                .fill(palette.bg_panel)
                                .stroke(egui::Stroke::new(1.0, palette.border))
                                .inner_margin(egui::Margin::symmetric(12, 7)),
                        )
                        .show(ui, |ui| {
                            let snapshot = StatusSnapshot {
                                app_mode: app.app_mode,
                                transport_state: &app.transport_state,
                                config: &app.config,
                                available_port_count: app.toolbar_state.ports.len(),
                                stats: app.cached_stats,
                                log_dropped: app.cached_log_dropped,
                                log_errors: app.cached_log_errors,
                                is_logging: app.cached_is_logging,
                                has_session: app.session.is_some(),
                                sim_view: app.simulator_toolbar_view(),
                                replay_loading: app.pending_replay_open.is_some(),
                                replay_progress: app.cached_replay_progress,
                                replay_data_source: app.replay_data_source,
                            };
                            render_status_bar(ui, &mut app.status_state, &snapshot, &palette)
                        })
                        .response
                        .rect;

                    let mut terminal_actions = Vec::new();
                    let mut send_actions = Vec::new();
                    let mut simulator_actions = Vec::new();
                    let mut oscilloscope_actions = Vec::new();
                    let mut inspector_actions = Vec::new();
                    let mut detach_requests = Vec::new();

                    central_rect = egui::CentralPanel::default()
                        .frame(
                            egui::Frame::central_panel(ui.style())
                                .fill(palette.bg_base)
                                .inner_margin(egui::Margin::same(theme::GRID_UNIT as i8)),
                        )
                        .show(ui, |ui| {
                            let dock_style =
                                theme::dock_style_for_mode(ui.style().as_ref(), app.theme_mode);
                            let highlighted_frame = app.highlighted_frame();
                            let is_read_only_send = app.is_replay_read_only();
                            let sim_panel_view = app.simulator_panel_view();
                            let mut viewer = WorkbenchTabViewer {
                                terminal_buffer: &mut app.terminal_buffer,
                                waveform_store: &app.waveform_store,
                                frame_history: &app.frame_history,
                                active_template: &app.active_template,
                                selected_frame_id: app.selected_frame_id,
                                terminal_state: &mut app.terminal_state,
                                send_state: &mut app.send_state,
                                simulator_state: &mut app.simulator_state,
                                sim_panel_view,
                                oscilloscope_state: &mut app.oscilloscope_state,
                                frame_inspector_state: &mut app.frame_inspector_state,
                                protocol_kind: app.protocol_kind,
                                highlighted_frame,
                                in_simulator_mode: app.app_mode == AppTransportMode::Simulator,
                                transport_state: &app.transport_state,
                                available_port_count: app.toolbar_state.ports.len(),
                                is_periodic_running: app.cached_periodic_running,
                                is_read_only_send,
                                detached_tabs: &app.detached_tabs,
                                active_viewports: &app.active_viewports,
                                palette: &palette,
                                terminal_actions: &mut terminal_actions,
                                send_actions: &mut send_actions,
                                simulator_actions: &mut simulator_actions,
                                oscilloscope_actions: &mut oscilloscope_actions,
                                inspector_actions: &mut inspector_actions,
                                detach_requests: &mut detach_requests,
                            };
                            DockArea::new(&mut app.dock_state)
                                .style(dock_style)
                                .show_close_buttons(false)
                                .show_leaf_close_all_buttons(false)
                                .show_inside(ui, &mut viewer);
                        })
                        .response
                        .rect;
                });
                out.textures_delta.clear();

                assert!(
                    top_rect.height() <= max_toolbar_h,
                    "{mode:?} {label}: top toolbar too tall ({:.1}px > {max_toolbar_h:.1}px)",
                    top_rect.height()
                );
                assert!(
                    bottom_rect.height() <= max_status_h,
                    "{mode:?} {label}: bottom status bar too tall ({:.1}px > {max_status_h:.1}px)",
                    bottom_rect.height()
                );
                assert!(
                    central_rect.height() >= 350.0,
                    "{mode:?} {label}: central dock height unexpectedly compressed ({:.1}px)",
                    central_rect.height()
                );
            }
        }
    }

    #[test]
    fn test_terminology_renamed_to_waveform_plotter() {
        assert_eq!(PanelTab::Oscilloscope.title(), "波形显示器");
        assert_eq!(PanelTab::FrameInspector.title(), "协议帧检视");
        assert_eq!(WorkspacePreset::Oscilloscope.label(), "波形显示");
    }

    #[test]
    fn test_generic_binary_37_frames_end_to_end_gap_crc_and_click_traceback() {
        use baudcraft_core::ProtocolCodec;
        use baudcraft_protocols::TemplateCodec;

        let (parts, _harness) = MockTransport::new_pair();
        let session = SessionEngine::spawn_default(parts);
        let mut app = new_headless_app_with_session(session);
        app.protocol_kind = ProtocolKind::CustomTemplate;

        let mut codec = TemplateCodec::generic_binary_example();
        let demo = BaudCraftApp::build_generic_example_records().expect("build generic demo");
        assert_eq!(demo.len(), 37);

        let base_ts_ns: u64 = 1_700_000_000_000_000_000;
        let mut events = Vec::new();
        for rec in &demo {
            events.clear();
            codec.decode(&rec.data, base_ts_ns + rec.offset_ns, &mut events);
            for ev in events.drain(..) {
                apply_decoded_event(
                    ev,
                    app.protocol_kind,
                    &mut app.waveform_origin_ns,
                    &mut app.waveform_origin_time_source,
                    &mut app.waveform_host_origin_ns,
                    &mut app.waveform_device_last_raw_ns,
                    &mut app.waveform_device_offset_ns,
                    &mut app.waveform_last_synced_anchor,
                    &mut app.next_app_frame_id,
                    &mut app.last_waveform_protocol,
                    &mut app.waveform_store,
                    &mut app.frame_history,
                    &mut app.oscilloscope_state,
                    &mut app.status_state,
                );
            }
        }

        // All 37 frames recorded in frame_history (including #24 bad CRC)
        assert_eq!(app.frame_history.len(), 37);
        assert_eq!(app.frame_history.checksum_error_count(), 1);
        let bad_crc_frame = app
            .frame_history
            .iter()
            .find(|f| f.seq == Some(24))
            .expect("frame #24 with bad CRC must be retained in frame_history");
        assert_eq!(bad_crc_frame.checksum_ok, Some(false));
        assert!(bad_crc_frame.plot_values.is_empty());
        let bad_crc_id = bad_crc_frame.frame_id;

        // Channel names updated from template
        assert_eq!(
            app.oscilloscope_state.channel_names,
            vec!["通道 1".to_string(), "通道 2".to_string()]
        );

        // WaveformStore recorded #12 -> #14 wire-loss gap AND #23 -> #25 CRC-excluded gap
        // (#24 had bad CRC and was excluded from waveform_store, so 36 valid samples + 2 sentinels).
        let gaps: Vec<(u64, u64, u64)> = app
            .waveform_store
            .gaps()
            .iter()
            .map(|g| (g.prev_seq, g.next_seq, g.missing_count))
            .collect();
        assert!(
            gaps.contains(&(12, 14, 1)),
            "expected #12 -> #14 frame-loss gap, got {gaps:?}"
        );
        assert!(
            gaps.contains(&(23, 25, 1)),
            "expected #23 -> #25 gap across CRC-rejected #24, got {gaps:?}"
        );
        assert_eq!(app.waveform_store.total_missing_frames(), 2);
        assert_eq!(app.waveform_store.len(), 38); // 36 plotted samples + 2 gap sentinels

        // Verify #24 is NOT plotted into waveform_store
        let frame23 = app
            .frame_history
            .iter()
            .find(|f| f.seq == Some(23))
            .expect("frame #23");
        let frame23_id = frame23.frame_id;
        let frame23_rel_t =
            (frame23.effective_timestamp_ns() - app.waveform_origin_ns.unwrap()) as f64 / 1e9;
        let snapped_ch2 = app
            .waveform_store
            .snap_nearest_with_meta(1, frame23_rel_t)
            .expect("snap #23 CH2");
        assert_eq!(snapped_ch2.frame_id, Some(frame23_id));
        assert!((snapped_ch2.value - 99.0).abs() < 1e-9);

        // Render waveform panel headlessly and click directly on the #23 99.00 spike on channel 1
        // (even though primary_channel is channel 0 = 24.60!)
        app.oscilloscope_state.primary_channel = 0;
        app.oscilloscope_state.follow_latest = false;
        app.oscilloscope_state.y_auto_fit = false;
        app.oscilloscope_state.x_bounds = (0.0, 6.0);
        app.oscilloscope_state.y_bounds = (0.0, 110.0);

        let ctx = egui::Context::default();
        theme::install_fonts_and_theme(&ctx, ThemeMode::Light);
        let palette = ThemePalette::for_mode(ThemeMode::Light);
        let screen_rect =
            egui::Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::new(960.0, 560.0));
        let mut plot_id = None;

        // Warm-up 2 frames so PlotMemory settles
        for i in 0..2 {
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen_rect),
                    time: Some(i as f64 * 0.016),
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        plot_id = Some(ui.make_persistent_id("baudcraft_oscilloscope_plot"));
                        let highlighted = app.highlighted_frame();
                        let _ = render_oscilloscope_panel(
                            ui,
                            &mut app.oscilloscope_state,
                            &app.waveform_store,
                            app.protocol_kind,
                            highlighted,
                            false,
                            false,
                            &palette,
                        );
                    });
                },
            );
            out.textures_delta.clear();
        }

        let tf = egui_plot::PlotMemory::load(&ctx, plot_id.expect("plot id"))
            .expect("PlotMemory")
            .transform();
        let spike_screen_pos =
            tf.position_from_point(&egui_plot::PlotPoint::new(frame23_rel_t, 99.0));

        // Press then release primary mouse button at spike_screen_pos (clean single click)
        let mut emitted = Vec::new();
        for (idx, pressed) in [(0, true), (1, false)] {
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen_rect),
                    time: Some(0.10 + idx as f64 * 0.02),
                    events: vec![
                        egui::Event::PointerMoved(spike_screen_pos),
                        egui::Event::PointerButton {
                            pos: spike_screen_pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        let highlighted = app.highlighted_frame();
                        emitted.extend(render_oscilloscope_panel(
                            ui,
                            &mut app.oscilloscope_state,
                            &app.waveform_store,
                            app.protocol_kind,
                            highlighted,
                            false,
                            false,
                            &palette,
                        ));
                    });
                },
            );
            out.textures_delta.clear();
        }

        assert_eq!(
            emitted,
            vec![OscilloscopeAction::SelectFrame(frame23_id)],
            "clicking #23 99.00 spike must emit SelectFrame({frame23_id})"
        );
        assert_eq!(
            app.oscilloscope_state.selected_sample.map(|(ch, _)| ch),
            Some(1),
            "2D click pick must select channel 1 (通道 2) even when primary_channel == 0"
        );

        // Feed SelectFrame back into BaudCraftApp controller
        app.handle_oscilloscope_actions(&ctx, emitted);
        assert_eq!(app.selected_frame_id, Some(frame23_id));
        let hl = app
            .highlighted_frame()
            .expect("highlighted_frame must resolve selected frame");
        assert_eq!(hl.frame_id, frame23_id);
        assert_eq!(hl.seq, Some(23));
        assert!((hl.time_s - frame23_rel_t).abs() < 1e-9);

        let notice = app
            .status_state
            .notice
            .as_ref()
            .expect("status notice must summarize located frame");
        assert!(
            notice.message.contains("#23") && notice.message.contains("99.00"),
            "unexpected status notice: {}",
            notice.message
        );

        // Selecting the bad-CRC frame (#24, frame_id=23 because #13 was dropped!) must carry
        // seq=Some(24) and render `🎯 帧 #24` rather than falsely reusing `frame_id` as `帧 #23`.
        assert_eq!(bad_crc_id, 23);
        app.selected_frame_id = Some(bad_crc_id);
        let bad_hl = app
            .highlighted_frame()
            .expect("highlighted_frame for bad CRC frame");
        assert_eq!(bad_hl.frame_id, 23);
        assert_eq!(bad_hl.seq, Some(24));
        let mut out_bad = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen_rect),
                time: Some(0.20),
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let _ = render_oscilloscope_panel(
                        ui,
                        &mut app.oscilloscope_state,
                        &app.waveform_store,
                        app.protocol_kind,
                        Some(bad_hl),
                        false,
                        false,
                        &palette,
                    );
                });
            },
        );
        out_bad.textures_delta.clear();
        let mut bad_texts = Vec::new();
        fn collect_texts(shape: &egui::Shape, out: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(t) => out.push(t.galley.text().to_string()),
                egui::Shape::Vec(children) => {
                    for c in children {
                        collect_texts(c, out);
                    }
                }
                _ => {}
            }
        }
        for clipped in &out_bad.shapes {
            collect_texts(&clipped.shape, &mut bad_texts);
        }
        assert!(
            bad_texts.iter().any(|s| s == "🎯 帧 #24"),
            "bad-CRC frame (frame_id=23, seq=24) must display '🎯 帧 #24', got {bad_texts:?}"
        );
        assert!(
            !bad_texts.iter().any(|s| s == "🎯 帧 #23"),
            "bad-CRC frame must NEVER alias frame_id=23 as '🎯 帧 #23', got {bad_texts:?}"
        );

        // Verify source frame lookup retrieves exact generic binary example fields for #23
        let source = app
            .frame_history
            .find_by_frame_id(frame23_id)
            .expect("source frame in frame_history");
        assert_eq!(source.seq, Some(23));
        assert_eq!(source.node_id.as_deref(), Some("0x01"));
        assert!(
            source
                .fields
                .iter()
                .any(|f| f.name == "设备时间" && f.value_display == "3300" && f.unit == "ms"),
            "expected 3300 ms device timestamp field in source frame: {:?}",
            source.fields
        );
        assert!(
            source
                .fields
                .iter()
                .any(|f| f.name == "通道 1" && f.value_display == "24.60" && f.plotted),
            "expected 通道 1 = 24.60 field in source frame: {:?}",
            source.fields
        );
        assert!(
            source
                .fields
                .iter()
                .any(|f| f.name == "通道 2" && f.value_display == "99.00" && f.plotted),
            "expected 通道 2 = 99.00 field in source frame: {:?}",
            source.fields
        );

        // Clear waveform resets frame_history, selected_frame_id, origins, and template channel names
        app.clear_waveform();
        assert!(app.waveform_store.is_empty());
        assert!(app.frame_history.is_empty());
        assert_eq!(app.selected_frame_id, None);
        assert_eq!(app.waveform_origin_ns, None);
        assert_eq!(app.waveform_origin_time_source, None);
        assert_eq!(app.waveform_host_origin_ns, None);
        assert_eq!(app.highlighted_frame(), None);
        assert_eq!(
            app.oscilloscope_state.channel_names,
            vec!["CH1".to_string(), "CH2".to_string()]
        );
    }

    #[test]
    fn test_mixed_epoch_device_sample_highlight_and_pre_origin_negative_time() {
        let (parts, _harness) = MockTransport::new_pair();
        let session = SessionEngine::spawn_default(parts);
        let mut app = new_headless_app_with_session(session);
        app.protocol_kind = ProtocolKind::CustomTemplate;

        let host_t0: u64 = 1_700_000_000_000_000_000;
        let dev_t0: u64 = 10_000_000_000; // 10.0s device uptime

        // 1. Pre-waveform bad-CRC frame arriving 0.5s BEFORE the first valid DeviceSample frame
        let pre_origin_frame = DecodedFrameRecord {
            frame_id: 1,
            host_rx_ns: host_t0 - 500_000_000,
            device_ts_ns: None,
            time_source: TimeSource::HostRx,
            seq: Some(1),
            seq_modulus: Some(256),
            node_id: Some("0x01".to_string()),
            msg_type: Some("READ_SAMPLE".to_string()),
            checksum_ok: Some(false),
            checksum_detail: "CRC mismatch".to_string(),
            raw_bytes: vec![0x01, 0x01, 0x01],
            header_len: 1,
            checksum_len: 2,
            fields: Vec::new(),
            plot_channel_names: Vec::new(),
            plot_values: Vec::new(),
        };

        // 2. First valid DeviceSample frame (anchors device origin=10.0s and host origin=host_t0)
        let first_valid = DecodedFrameRecord {
            frame_id: 2,
            host_rx_ns: host_t0,
            device_ts_ns: Some(dev_t0),
            time_source: TimeSource::DeviceSample,
            seq: Some(2),
            seq_modulus: Some(256),
            node_id: Some("0x01".to_string()),
            msg_type: Some("READ_SAMPLE".to_string()),
            checksum_ok: Some(true),
            checksum_detail: "CRC OK".to_string(),
            raw_bytes: vec![0x01, 0x01, 0x02],
            header_len: 1,
            checksum_len: 2,
            fields: Vec::new(),
            plot_channel_names: vec!["Temp".to_string()],
            plot_values: vec![25.0],
        };

        // 3. Bad-CRC frame arriving 1.5s later (HostRx-only, no device_ts_ns)
        let later_bad_crc = DecodedFrameRecord {
            frame_id: 3,
            host_rx_ns: host_t0 + 1_500_000_000,
            device_ts_ns: None,
            time_source: TimeSource::HostRx,
            seq: Some(3),
            seq_modulus: Some(256),
            node_id: Some("0x01".to_string()),
            msg_type: Some("READ_SAMPLE".to_string()),
            checksum_ok: Some(false),
            checksum_detail: "CRC mismatch".to_string(),
            raw_bytes: vec![0x01, 0x01, 0x03],
            header_len: 1,
            checksum_len: 2,
            fields: Vec::new(),
            plot_channel_names: Vec::new(),
            plot_values: Vec::new(),
        };

        for rec in [pre_origin_frame, first_valid, later_bad_crc] {
            apply_decoded_event(
                DecodedEvent::StructuredFrame(Box::new(rec)),
                app.protocol_kind,
                &mut app.waveform_origin_ns,
                &mut app.waveform_origin_time_source,
                &mut app.waveform_host_origin_ns,
                &mut app.waveform_device_last_raw_ns,
                &mut app.waveform_device_offset_ns,
                &mut app.waveform_last_synced_anchor,
                &mut app.next_app_frame_id,
                &mut app.last_waveform_protocol,
                &mut app.waveform_store,
                &mut app.frame_history,
                &mut app.oscilloscope_state,
                &mut app.status_state,
            );
        }

        assert_eq!(app.waveform_origin_ns, Some(dev_t0));
        assert_eq!(
            app.waveform_origin_time_source,
            Some(TimeSource::DeviceSample)
        );
        assert_eq!(app.waveform_host_origin_ns, Some(host_t0));

        // Bad-CRC HostRx frame 1.5s after first sample MUST highlight at ~1.5s (NEVER ~1.7e9s / 54 years!)
        app.selected_frame_id = Some(3);
        let hl_bad = app
            .highlighted_frame()
            .expect("highlight for mixed-epoch bad-CRC frame");
        assert_eq!(hl_bad.frame_id, 3);
        assert_eq!(hl_bad.seq, Some(3));
        assert!(
            (hl_bad.time_s - 1.5).abs() < 1e-9,
            "expected ~1.5s relative time for HostRx bad-CRC frame on DeviceSample plot, got {}",
            hl_bad.time_s
        );

        // Pre-origin frame arriving 0.5s before first sample MUST highlight at -0.5s (not clamped to 0.0s)
        app.selected_frame_id = Some(1);
        let hl_pre = app
            .highlighted_frame()
            .expect("highlight for pre-origin frame");
        assert!(
            (hl_pre.time_s - (-0.5)).abs() < 1e-9,
            "expected -0.5s signed relative time for pre-origin frame, got {}",
            hl_pre.time_s
        );

        // Same-epoch earlier DeviceSample frame (e.g. device_ts = 9.25s < origin 10.0s) also yields -0.75s
        let earlier_dev = DecodedFrameRecord {
            frame_id: 4,
            host_rx_ns: host_t0 + 2_000_000_000,
            device_ts_ns: Some(9_250_000_000),
            time_source: TimeSource::DeviceSample,
            seq: None,
            seq_modulus: None,
            node_id: None,
            msg_type: None,
            checksum_ok: Some(true),
            checksum_detail: String::new(),
            raw_bytes: vec![0x01],
            header_len: 1,
            checksum_len: 0,
            fields: Vec::new(),
            plot_channel_names: Vec::new(),
            plot_values: Vec::new(),
        };
        app.frame_history.push(earlier_dev);
        app.selected_frame_id = Some(4);
        let hl_dev_neg = app
            .highlighted_frame()
            .expect("highlight for earlier DeviceSample");
        assert_eq!(hl_dev_neg.seq, None);
        assert!(
            (hl_dev_neg.time_s - (-0.75)).abs() < 1e-9,
            "expected -0.75s signed delta for earlier DeviceSample, got {}",
            hl_dev_neg.time_s
        );

        // Conditional HostRx StructuredFrame inside an active DeviceSample stream interpolates
        // onto the active device timeline (+5.0s) WITHOUT wiping WaveformStore.
        let mixed_host_frame = DecodedFrameRecord {
            frame_id: 5,
            host_rx_ns: host_t0 + 5_000_000_000,
            device_ts_ns: None,
            time_source: TimeSource::HostRx,
            seq: Some(3),
            seq_modulus: Some(256),
            node_id: Some("0x01".to_string()),
            msg_type: Some("READ_SAMPLE".to_string()),
            checksum_ok: Some(true),
            checksum_detail: String::new(),
            raw_bytes: vec![0x01],
            header_len: 1,
            checksum_len: 0,
            fields: Vec::new(),
            plot_channel_names: vec!["Temp".to_string()],
            plot_values: vec![26.5],
        };
        apply_decoded_event(
            DecodedEvent::StructuredFrame(Box::new(mixed_host_frame)),
            app.protocol_kind,
            &mut app.waveform_origin_ns,
            &mut app.waveform_origin_time_source,
            &mut app.waveform_host_origin_ns,
            &mut app.waveform_device_last_raw_ns,
            &mut app.waveform_device_offset_ns,
            &mut app.waveform_last_synced_anchor,
            &mut app.next_app_frame_id,
            &mut app.last_waveform_protocol,
            &mut app.waveform_store,
            &mut app.frame_history,
            &mut app.oscilloscope_state,
            &mut app.status_state,
        );
        assert_eq!(
            app.waveform_origin_time_source,
            Some(TimeSource::DeviceSample)
        );
        assert_eq!(app.waveform_store.len(), 2);
        assert_eq!(app.waveform_store.time_bounds(), Some((0.0, 5.0)));

        // Switching to a pure HostRx WaveformBatch stream resets waveform & origins cleanly
        apply_decoded_event(
            DecodedEvent::WaveformBatch {
                timestamp_ns: host_t0 + 6_000_000_000,
                channels: vec![27.0],
            },
            ProtocolKind::FireWater,
            &mut app.waveform_origin_ns,
            &mut app.waveform_origin_time_source,
            &mut app.waveform_host_origin_ns,
            &mut app.waveform_device_last_raw_ns,
            &mut app.waveform_device_offset_ns,
            &mut app.waveform_last_synced_anchor,
            &mut app.next_app_frame_id,
            &mut app.last_waveform_protocol,
            &mut app.waveform_store,
            &mut app.frame_history,
            &mut app.oscilloscope_state,
            &mut app.status_state,
        );
        assert_eq!(app.waveform_origin_time_source, Some(TimeSource::HostRx));
        assert_eq!(app.waveform_origin_ns, Some(host_t0 + 6_000_000_000));
        assert_eq!(app.waveform_store.len(), 1);
        assert_eq!(app.waveform_store.time_bounds(), Some((0.0, 0.0)));
    }

    #[test]
    fn test_example_demo_end_to_end_replay_template_hotswitch_and_clean_seek() {
        let (parts, _harness) = MockTransport::new_pair();
        let session = SessionEngine::spawn_default(parts);
        let mut app = new_headless_app_with_session(session);
        // Start from SerialOnly preset to verify demo auto-exposes Oscilloscope + FrameInspector
        app.apply_workspace_preset(WorkspacePreset::SerialOnly);
        assert!(!dock_contains_tab(
            &app.dock_state,
            PanelTab::FrameInspector
        ));

        let ctx = egui::Context::default();
        // Run at 50x replay speed so all 37 frames (5.55s recording) complete in ~120ms deterministically
        app.start_example_demo_with_speed(&ctx, 50.0);

        assert_eq!(app.app_mode, AppTransportMode::Replay);
        assert_eq!(app.protocol_kind, ProtocolKind::CustomTemplate);
        assert!(dock_contains_tab(&app.dock_state, PanelTab::Oscilloscope));
        assert!(dock_contains_tab(&app.dock_state, PanelTab::FrameInspector));

        // Drain all 37 frames from the live ReplayTransport + TemplateCodec pipeline
        let deadline = Instant::now() + Duration::from_secs(3);
        while app.frame_history.len() < 37 && Instant::now() < deadline {
            app.poll_active_session_events();
            thread::sleep(Duration::from_millis(5));
        }

        assert_eq!(
            app.frame_history.len(),
            37,
            "all 37 generic example frames must decode through ReplayTransport + TemplateCodec"
        );
        assert_eq!(app.frame_history.checksum_error_count(), 1);
        assert_eq!(app.waveform_store.channel_count(), 2);
        assert_eq!(
            app.oscilloscope_state.channel_names,
            vec!["通道 1".to_string(), "通道 2".to_string()]
        );
        assert!(
            app.waveform_store.total_missing_frames() >= 1,
            "missing #13 gap must be marked in waveform_store"
        );

        // Select frame #23 (99.00 spike) via FrameInspectorAction and verify waveform highlight
        let frame23 = app
            .frame_history
            .iter()
            .find(|r| r.seq == Some(23))
            .expect("frame #23")
            .clone();
        app.handle_frame_inspector_actions(vec![FrameInspectorAction::SelectFrame(
            frame23.frame_id,
        )]);
        assert_eq!(app.selected_frame_id, Some(frame23.frame_id));
        let hl = app
            .highlighted_frame()
            .expect("highlighted_frame must resolve #23");
        assert_eq!(hl.seq, Some(23));

        // Seek to 50% (clean seek contract: clears old waveform/frame history, resets codec, plays remaining frames)
        if let Some(ctrl) = app.session.as_ref().and_then(SessionEngine::replay_control) {
            ctrl.play();
        }
        app.seek_replay(0.5);
        assert!(
            app.waveform_store.is_empty(),
            "seek_replay must immediately clear old waveform_store"
        );
        assert!(
            app.frame_history.is_empty(),
            "seek_replay must immediately clear old frame_history"
        );

        let seek_deadline = Instant::now() + Duration::from_secs(3);
        while app.frame_history.len() < 15 && Instant::now() < seek_deadline {
            app.poll_active_session_events();
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            app.frame_history.len() >= 15 && app.frame_history.len() < 37,
            "seeking to 50% should cleanly replay only the second half, got {} frames",
            app.frame_history.len()
        );
        // First replayed frame after 50% seek must start at seq >= 18 without a phantom gap from #1
        let first_after_seek = app
            .frame_history
            .get_by_index(0)
            .expect("first post-seek frame");
        assert!(
            first_after_seek.seq.unwrap_or(0) >= 18,
            "expected post-seek seq >= 18, got {:?}",
            first_after_seek.seq
        );

        // Apply custom template hot-switch and verify template JSON export/import roundtrip
        let mut custom_tpl = ProtocolTemplate::generic_binary_example();
        custom_tpl.name = "自定义协议-测试".to_string();
        app.handle_frame_inspector_actions(vec![FrameInspectorAction::ApplyTemplate(
            custom_tpl.clone(),
        )]);
        assert_eq!(app.active_template.name, "自定义协议-测试");
        assert!(app.frame_history.is_empty());

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let tpl_path = std::env::temp_dir().join(format!(
            "baudcraft_tpl_roundtrip_{}_{}.json",
            std::process::id(),
            nanos
        ));
        app.handle_frame_inspector_actions(vec![FrameInspectorAction::ExportTemplateJson(
            tpl_path.clone(),
        )]);
        app.handle_frame_inspector_actions(vec![FrameInspectorAction::ResetBuiltinDefaultTemplate]);
        assert!(app.active_template.name.contains("通用二进制帧"));

        app.handle_frame_inspector_actions(vec![FrameInspectorAction::ImportTemplateJson(
            tpl_path.clone(),
        )]);
        assert_eq!(app.active_template, custom_tpl);
        let _ = std::fs::remove_file(&tpl_path);

        app.close_replay_session();
        assert!(app.session.is_none());
        assert_eq!(app.cached_replay_progress, None);
    }

    #[test]
    fn test_bcrec_structured_capture_wiring_and_replay_roundtrip() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let bcrec_path = std::env::temp_dir().join(format!(
            "baudcraft_app_capture_{}_{}.bcrec",
            std::process::id(),
            nanos
        ));

        let (parts, harness) = MockTransport::new_pair();
        let session = SessionEngine::spawn_default(parts);
        let mut app = new_headless_app_with_session(session);
        app.cached_is_logging = false;

        // Start .bcrec structured capture via StatusBarAction
        let ctx = egui::Context::default();
        app.handle_status_actions(
            &ctx,
            vec![StatusBarAction::StartLogging {
                path: bcrec_path.clone(),
                format: DiskLogFormat::StructuredRec,
            }],
        );
        assert!(app.cached_is_logging);

        let demo = BaudCraftApp::build_generic_example_records().expect("build generic demo");
        harness.inject_rx(&demo[0].data);
        let deadline = Instant::now() + Duration::from_secs(2);
        while app.cached_stats.rx_bytes < demo[0].data.len() as u64 && Instant::now() < deadline {
            app.poll_active_session_events();
            thread::sleep(Duration::from_millis(2));
        }
        app.handle_status_actions(&ctx, vec![StatusBarAction::StopLogging]);
        assert!(!app.cached_is_logging);

        let content = std::fs::read_to_string(&bcrec_path).expect("captured .bcrec must exist");
        assert!(
            content.contains("\"dir\":\"Rx\"") && content.contains("\"hex\":\"AA550101"),
            "unexpected .bcrec content: {content}"
        );

        let _ = std::fs::remove_file(&bcrec_path);
    }

    #[test]
    fn test_replay_eof_restart_clears_buffers_and_avoids_duplicate_or_phantom_gaps() {
        let (parts, _harness) = MockTransport::new_pair();
        let session = SessionEngine::spawn_default(parts);
        let mut app = new_headless_app_with_session(session);
        let ctx = egui::Context::default();

        // Pass 1: Play 37 frames at 50x to natural EOF
        app.start_example_demo_with_speed(&ctx, 50.0);
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            app.poll_active_session_events();
            let at_eof = app
                .cached_replay_progress
                .is_some_and(|p| !p.playing && p.current_index >= p.total_records);
            if at_eof && app.frame_history.len() == 37 {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(app.frame_history.len(), 37);
        assert_eq!(app.waveform_store.total_missing_frames(), 2);

        // Trigger Play from natural EOF: must atomically clear buffers & reset codec before replaying
        app.handle_toolbar_actions(&ctx, vec![ToolbarAction::ReplayPlay]);
        assert!(
            app.frame_history.is_empty() && app.waveform_store.is_empty(),
            "restarting from natural EOF must clear prior frame_history and waveform_store"
        );

        let deadline2 = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline2 {
            app.poll_active_session_events();
            let at_eof = app
                .cached_replay_progress
                .is_some_and(|p| !p.playing && p.current_index >= p.total_records);
            if at_eof && app.frame_history.len() == 37 {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }

        assert_eq!(
            app.frame_history.len(),
            37,
            "replaying after EOF must contain exactly 37 frames, never 74"
        );
        assert_eq!(
            app.waveform_store.total_missing_frames(),
            2,
            "replaying after EOF must preserve exact 2 real missing frames with zero phantom wrap gap"
        );
        app.close_replay_session();
    }

    #[test]
    fn test_replay_mode_blocks_send_actions_without_destroying_active_replay_session() {
        let (parts, _harness) = MockTransport::new_pair();
        let session = SessionEngine::spawn_default(parts);
        let mut app = new_headless_app_with_session(session);
        let ctx = egui::Context::default();

        app.start_example_demo_with_speed(&ctx, 1.0);
        app.poll_active_session_events();
        assert_eq!(app.transport_state, TransportState::Connected);
        assert!(
            app.session
                .as_ref()
                .and_then(SessionEngine::replay_control)
                .is_some()
        );

        // Dispatch SendOnce and StartPeriodic during active offline replay
        app.handle_send_actions(vec![
            SendAction::SendOnce {
                payload: b"AT\r\n".to_vec(),
                raw_input: "AT".to_string(),
                mode: SendMode::Ascii,
            },
            SendAction::StartPeriodic {
                interval_ms: 100,
                payload: b"HB\r\n".to_vec(),
                raw_input: "HB".to_string(),
                mode: SendMode::Ascii,
            },
        ]);
        thread::sleep(Duration::from_millis(30));
        app.poll_active_session_events();

        // Active replay session must remain alive & connected, with explicit read-only warning notice
        assert_eq!(
            app.transport_state,
            TransportState::Connected,
            "read-only send guard must keep replay session connected instead of triggering ReplayWriter error"
        );
        assert!(
            app.session
                .as_ref()
                .and_then(SessionEngine::replay_control)
                .is_some(),
            "active replay session must remain intact"
        );
        assert!(!app.cached_periodic_running);
        let notice = app
            .status_state
            .notice
            .as_ref()
            .expect("must emit read-only warning notice");
        assert_eq!(
            notice.severity,
            crate::ui::status_bar::NoticeSeverity::Warning
        );
        assert!(notice.message.contains("只读"));

        app.close_replay_session();
    }

    #[test]
    fn test_replay_load_failure_resets_to_disconnected_with_notice_and_never_renders_reconnect() {
        let (parts, _harness) = MockTransport::new_pair();
        let session = SessionEngine::spawn_default(parts);
        let mut app = new_headless_app_with_session(session);
        let ctx = egui::Context::default();

        let missing_path = std::env::temp_dir().join(format!(
            "baudcraft_missing_replay_{}.bcrec",
            std::process::id()
        ));
        app.initiate_open_replay_file(&ctx, missing_path);
        assert_eq!(app.app_mode, AppTransportMode::Replay);
        assert_eq!(app.transport_state, TransportState::Disconnected);

        let deadline = Instant::now() + Duration::from_secs(2);
        while app.pending_replay_open.is_some() && Instant::now() < deadline {
            app.poll_session(&ctx);
            thread::sleep(Duration::from_millis(5));
        }

        assert!(app.pending_replay_open.is_none());
        assert!(app.session.is_none());
        assert_eq!(
            app.transport_state,
            TransportState::Disconnected,
            "failed replay load must leave transport_state Disconnected (not serial Error)"
        );
        let notice = app
            .status_state
            .notice
            .as_ref()
            .expect("failed replay load must display error notice");
        assert_eq!(
            notice.severity,
            crate::ui::status_bar::NoticeSeverity::Error
        );
        assert!(notice.message.contains("加载录制文件"));

        // Verify bottom status bar never renders serial `[一键重连]` button
        theme::install_fonts_and_theme(&ctx, ThemeMode::Light);
        let palette = ThemePalette::for_mode(ThemeMode::Light);
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::Vec2::new(1280.0, 120.0),
                )),
                ..Default::default()
            },
            |ui| {
                egui::Panel::bottom("test_replay_fail_status").show(ui, |ui| {
                    let snapshot = StatusSnapshot {
                        app_mode: app.app_mode,
                        transport_state: &app.transport_state,
                        config: &app.config,
                        available_port_count: 1,
                        stats: app.cached_stats,
                        log_dropped: 0,
                        log_errors: 0,
                        is_logging: false,
                        has_session: false,
                        sim_view: app.simulator_toolbar_view(),
                        replay_loading: app.pending_replay_open.is_some(),
                        replay_progress: app.cached_replay_progress,
                        replay_data_source: app.replay_data_source,
                    };
                    let actions = render_status_bar(ui, &mut app.status_state, &snapshot, &palette);
                    assert!(actions.is_empty());
                });
            },
        );
        out.textures_delta.clear();
        let mut texts = Vec::new();
        fn collect(shape: &egui::Shape, out: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(t) => out.push(t.galley.text().to_string()),
                egui::Shape::Vec(children) => {
                    for c in children {
                        collect(c, out);
                    }
                }
                _ => {}
            }
        }
        for clipped in &out.shapes {
            collect(&clipped.shape, &mut texts);
        }
        assert!(
            !texts.iter().any(|t| t.contains("一键重连")),
            "Replay load failure must NEVER render serial reconnect button, got {texts:?}"
        );
    }

    #[test]
    fn test_apply_custom_template_is_transactional_on_set_codec_failure() {
        let (parts, _harness) = MockTransport::new_pair();
        let session = SessionEngine::spawn_default(parts);
        // Shut down session BEFORE calling apply_custom_template so `session.set_codec` returns Err
        session.shutdown_and_flush();
        let mut app = new_headless_app_with_session(session);
        app.protocol_kind = ProtocolKind::FireWater;

        let original_template = app.active_template.clone();
        let mut candidate = ProtocolTemplate::generic_binary_example();
        candidate.name = "事务回滚测试模板".to_string();

        app.apply_custom_template(candidate);

        assert_eq!(
            app.active_template, original_template,
            "failed set_codec must NOT mutate active_template"
        );
        assert_eq!(
            app.protocol_kind,
            ProtocolKind::FireWater,
            "failed set_codec must NOT mutate protocol_kind"
        );
        assert!(
            app.frame_inspector_state
                .draft_error
                .as_deref()
                .is_some_and(|e| e.contains("热切换模板")),
            "failed set_codec must write error into draft_error: {:?}",
            app.frame_inspector_state.draft_error
        );
        assert!(
            app.status_state.notice.as_ref().is_some_and(|n| n.severity
                == crate::ui::status_bar::NoticeSeverity::Error
                && n.message.contains("热切换模板")),
            "failed set_codec must write error notice: {:?}",
            app.status_state.notice
        );
    }

    #[test]
    fn test_replay_ui_loop_enabled_resets_buffers_and_codec_cleanly_across_cycles() {
        let (parts, _harness) = MockTransport::new_pair();
        let session = SessionEngine::spawn_default(parts);
        let mut app = new_headless_app_with_session(session);
        let ctx = egui::Context::default();

        // Start 37-frame example demo at 50x and enable UI-orchestrated replay looping
        app.start_example_demo_with_speed(&ctx, 50.0);
        assert!(!app.replay_loop_enabled);
        app.handle_toolbar_actions(&ctx, vec![ToolbarAction::ReplaySetLoop(true)]);
        assert!(app.replay_loop_enabled);
        assert!(
            app.cached_replay_progress.is_some_and(|p| p.loop_enabled),
            "cached_replay_progress must reflect UI replay_loop_enabled == true"
        );
        // Underlying ReplayControl must stay non-looping so silent transport wrap never occurs
        let underlying_loop = app
            .session
            .as_ref()
            .and_then(SessionEngine::replay_control)
            .is_some_and(|c| c.progress().loop_enabled);
        assert!(
            !underlying_loop,
            "underlying ReplayControl must keep loop_enabled == false for UI atomic cycle reset"
        );

        // Cycle 1: wait for natural EOF with all 37 frames decoded and EOF dwell armed
        let deadline1 = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline1 {
            app.poll_session(&ctx);
            let at_eof = app
                .cached_replay_progress
                .is_some_and(|p| !p.playing && p.current_index >= p.total_records);
            if at_eof && app.frame_history.len() == 37 && app.replay_loop_eof_since.is_some() {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(app.frame_history.len(), 37);
        assert_eq!(app.waveform_store.total_missing_frames(), 2);
        assert!(
            app.replay_loop_eof_since.is_some(),
            "cycle 1 natural EOF must arm replay_loop_eof_since dwell timer"
        );

        // Wait past the 150ms EOF dwell and verify automatic atomic cycle-2 restart
        thread::sleep(REPLAY_LOOP_EOF_DWELL + Duration::from_millis(25));
        app.poll_session(&ctx);
        assert!(
            app.replay_loop_eof_since.is_none(),
            "cycle 2 auto-restart must clear replay_loop_eof_since"
        );
        assert!(
            app.cached_replay_progress
                .is_some_and(|p| p.playing && p.loop_enabled),
            "cycle 2 must auto-resume playing while keeping loop_enabled == true: {:?}",
            app.cached_replay_progress
        );

        // Cycle 2: wait for natural EOF with all 37 frames cleanly re-decoded
        let deadline2 = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline2 {
            app.poll_session(&ctx);
            let at_eof = app
                .cached_replay_progress
                .is_some_and(|p| !p.playing && p.current_index >= p.total_records);
            if at_eof && app.frame_history.len() == 37 && app.replay_loop_eof_since.is_some() {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }

        assert_eq!(
            app.frame_history.len(),
            37,
            "cycle 2 must contain exactly 37 frames with zero cross-cycle accumulation"
        );
        assert_eq!(
            app.waveform_store.total_missing_frames(),
            2,
            "cycle 2 must preserve exact 2 real missing frames with zero phantom wrap gap"
        );
        assert!(
            app.cached_replay_progress.is_some_and(|p| p.loop_enabled),
            "cached_replay_progress.loop_enabled must remain true across cycles"
        );

        // Unchecking loop cancels armed dwell cleanly
        app.handle_toolbar_actions(&ctx, vec![ToolbarAction::ReplaySetLoop(false)]);
        assert!(!app.replay_loop_enabled);
        assert!(app.replay_loop_eof_since.is_none());
        assert!(app.cached_replay_progress.is_some_and(|p| !p.loop_enabled));
        app.close_replay_session();
    }

    #[test]
    fn test_start_example_demo_failure_preserves_prior_state_and_session() {
        let (parts, _harness) = MockTransport::new_pair();
        let session = SessionEngine::spawn_default(parts);
        let mut app = new_headless_app_with_session(session);
        app.apply_workspace_preset(WorkspacePreset::SerialOnly);
        app.protocol_kind = ProtocolKind::FireWater;
        let mut custom_tpl = ProtocolTemplate::generic_binary_example();
        custom_tpl.name = "保留原模板".to_string();
        app.active_template = custom_tpl.clone();
        app.frame_inspector_state
            .sync_from_template(&app.active_template);
        let ctx = egui::Context::default();

        // Invalid speed (0.0) causes `open_replay_from_records` to fail before any state mutation
        app.start_example_demo_with_speed(&ctx, 0.0);

        assert_eq!(app.app_mode, AppTransportMode::Serial);
        assert_eq!(app.protocol_kind, ProtocolKind::FireWater);
        assert_eq!(app.active_template, custom_tpl);
        assert_eq!(app.workspace_preset, WorkspacePreset::SerialOnly);
        assert!(!dock_contains_tab(
            &app.dock_state,
            PanelTab::FrameInspector
        ));
        assert_eq!(app.transport_state, TransportState::Connected);
        assert!(
            app.session.is_some(),
            "failed demo launch must not destroy existing active session"
        );
        assert!(app.status_state.notice.as_ref().is_some_and(|n| n.severity
            == crate::ui::status_bar::NoticeSeverity::Error
            && n.message.contains("启动离线录制测试流失败")));
    }

    #[test]
    fn test_replay_runtime_fatal_error_keeps_disconnected_state_and_error_notice() {
        let (parts, harness) = MockTransport::new_pair();
        let session = SessionEngine::spawn_default(parts);
        let mut app = new_headless_app_with_session(session);
        app.app_mode = AppTransportMode::Replay;
        app.replay_loop_enabled = true;

        // Trigger a non-logger transport error while in Replay mode
        harness.trigger_disconnect();

        let deadline = Instant::now() + Duration::from_secs(2);
        while app.session.is_some() && Instant::now() < deadline {
            app.poll_active_session_events();
            thread::sleep(Duration::from_millis(2));
        }

        assert!(app.session.is_none());
        assert_eq!(
            app.transport_state,
            TransportState::Disconnected,
            "Replay runtime fatal error must settle to Disconnected (symmetric with load failure)"
        );
        assert!(!app.replay_loop_enabled);
        assert!(app.replay_loop_eof_since.is_none());
        assert!(
            app.status_state
                .notice
                .as_ref()
                .is_some_and(|n| n.severity == crate::ui::status_bar::NoticeSeverity::Error),
            "Replay runtime error must be surfaced in status_state.notice"
        );
    }

    #[test]
    fn test_simulator_mode_switch_starts_virtual_transport_and_focuses_tab() {
        let (parts, _harness) = MockTransport::new_pair();
        let session = SessionEngine::spawn_default(parts);
        let mut app = new_headless_app_with_session(session);
        let ctx = egui::Context::default();

        assert_eq!(app.app_mode, AppTransportMode::Serial);
        assert_eq!(app.protocol_kind, ProtocolKind::Raw);
        assert!(app.sim_handle.is_none());

        app.handle_toolbar_actions(
            &ctx,
            vec![ToolbarAction::SetTransportMode(AppTransportMode::Simulator)],
        );

        assert_eq!(app.app_mode, AppTransportMode::Simulator);
        assert_eq!(app.protocol_kind, ProtocolKind::CustomTemplate);
        assert_eq!(app.transport_state, TransportState::Connected);
        assert!(app.sim_handle.as_ref().is_some_and(|h| !h.is_closed()));
        assert!(app.session.is_some());
        assert_eq!(
            app.dock_state.find_active_focused().map(|(_, tab)| *tab),
            Some(PanelTab::Simulator),
            "switching to Simulator mode must focus PanelTab::Simulator"
        );

        app.stop_simulator_session();
        assert!(app.sim_handle.is_none());
        assert!(app.session.is_none());
        assert_eq!(app.transport_state, TransportState::Disconnected);
    }

    #[test]
    fn test_simulator_open_from_waveform_empty_state_action() {
        let (parts, _harness) = MockTransport::new_pair();
        let session = SessionEngine::spawn_default(parts);
        let mut app = new_headless_app_with_session(session);
        let ctx = egui::Context::default();

        app.handle_oscilloscope_actions(&ctx, vec![OscilloscopeAction::OpenSimulator]);

        assert_eq!(app.app_mode, AppTransportMode::Simulator);
        assert_eq!(app.protocol_kind, ProtocolKind::CustomTemplate);
        assert!(app.sim_handle.is_some());
        assert_eq!(
            app.dock_state.find_active_focused().map(|(_, tab)| *tab),
            Some(PanelTab::Simulator)
        );
    }

    #[test]
    fn test_simulator_single_frame_split_gap_bad_crc_and_noise_resync_end_to_end() {
        let (parts, _harness) = MockTransport::new_pair();
        let session = SessionEngine::spawn_default(parts);
        let mut app = new_headless_app_with_session(session);
        let ctx = egui::Context::default();

        app.switch_transport_mode(&ctx, AppTransportMode::Simulator);
        app.simulator_state.next_sequence = 0;
        app.simulator_state.auto_increment_seq = true;
        app.simulator_state.auto_timestamp_ms = false;

        // 1. Normal frame (seq=0)
        app.simulator_state.manual_timestamp_ms = 100;
        app.simulator_state.fault_selection = SimFaultSelection::None;
        app.simulator_state.split_frame_enabled = false;
        app.handle_simulator_actions(&ctx, vec![SimulatorAction::InjectCurrentFrame]);

        // 2. Split-frame (seq=1)
        app.simulator_state.manual_timestamp_ms = 200;
        app.simulator_state.split_frame_enabled = true;
        app.simulator_state.split_at_byte = 5;
        app.handle_simulator_actions(&ctx, vec![SimulatorAction::InjectCurrentFrame]);

        // 3. SkipSequence(delta=2) -> seq=2+2=4 (missing #2, #3 -> 2 frames lost!)
        app.simulator_state.manual_timestamp_ms = 500;
        app.simulator_state.split_frame_enabled = false;
        app.simulator_state.fault_selection = SimFaultSelection::SkipSequence;
        app.simulator_state.skip_seq_delta = 2;
        app.handle_simulator_actions(&ctx, vec![SimulatorAction::InjectCurrentFrame]);

        // 4. CorruptChecksum (seq=5) -> recorded in FrameHistoryStore with checksum_ok=Some(false),
        //    must NOT pollute WaveformStore
        app.simulator_state.manual_timestamp_ms = 600;
        app.simulator_state.fault_selection = SimFaultSelection::CorruptChecksum;
        app.handle_simulator_actions(&ctx, vec![SimulatorAction::InjectCurrentFrame]);

        // 5. PrependNoise (seq=6) -> TemplateCodec resyncs past leading garbage and decodes cleanly
        app.simulator_state.manual_timestamp_ms = 700;
        app.simulator_state.fault_selection = SimFaultSelection::PrependNoise;
        app.handle_simulator_actions(&ctx, vec![SimulatorAction::InjectCurrentFrame]);

        let deadline = Instant::now() + Duration::from_secs(3);
        while app.frame_history.len() < 5 && Instant::now() < deadline {
            app.poll_active_session_events();
            thread::sleep(Duration::from_millis(5));
        }

        assert!(
            !app.terminal_buffer.lines().is_empty(),
            "injected simulator frames must populate TerminalBuffer"
        );
        assert_eq!(
            app.frame_history.len(),
            5,
            "all 5 simulator frames (normal, split, skip, bad CRC, noise-resync) must appear in FrameHistoryStore"
        );
        assert_eq!(app.frame_history.checksum_error_count(), 1);

        let seqs: Vec<(Option<u64>, Option<bool>)> = app
            .frame_history
            .iter()
            .map(|f| (f.seq, f.checksum_ok))
            .collect();
        assert_eq!(
            seqs,
            vec![
                (Some(0), Some(true)),
                (Some(1), Some(true)),
                (Some(4), Some(true)),
                (Some(5), Some(false)),
                (Some(6), Some(true)),
            ]
        );

        // WaveformStore must contain 4 valid frames + gap sentinels (never the bad CRC frame #5)
        assert_eq!(app.waveform_store.channel_count(), 2);
        let gaps: Vec<(u64, u64, u64)> = app
            .waveform_store
            .gaps()
            .iter()
            .map(|g| (g.prev_seq, g.next_seq, g.missing_count))
            .collect();
        assert!(
            gaps.contains(&(1, 4, 2)),
            "SkipSequence(delta=2) must record #1 -> #4 (2 missing frames) gap in WaveformStore, got {gaps:?}"
        );
        assert!(
            gaps.contains(&(4, 6, 1)),
            "bad-CRC frame #5 must be excluded from WaveformStore, producing #4 -> #6 gap, got {gaps:?}"
        );
        assert_eq!(app.waveform_store.total_missing_frames(), 3);

        app.stop_simulator_session();
    }

    #[test]
    fn test_simulator_continuous_stream_mid_stream_oneshot_fault_and_clean_shutdown() {
        let (parts, _harness) = MockTransport::new_pair();
        let session = SessionEngine::spawn_default(parts);
        let mut app = new_headless_app_with_session(session);
        let ctx = egui::Context::default();

        app.switch_transport_mode(&ctx, AppTransportMode::Simulator);
        app.simulator_state.interval_ms = 20;
        app.simulator_state.fault_selection = SimFaultSelection::None;

        app.handle_simulator_actions(&ctx, vec![SimulatorAction::StartStream]);
        assert!(
            app.sim_handle.as_ref().is_some_and(SimHandle::is_streaming),
            "continuous stream must be active"
        );

        // Wait for at least 2 clean frames before injecting one-shot CorruptChecksum mid-stream
        let d1 = Instant::now() + Duration::from_secs(2);
        while app.frame_history.len() < 2 && Instant::now() < d1 {
            app.poll_active_session_events();
            thread::sleep(Duration::from_millis(5));
        }
        assert!(app.frame_history.len() >= 2);

        app.handle_simulator_actions(
            &ctx,
            vec![SimulatorAction::TriggerOneShotFault(
                SimOneShotFault::CorruptChecksum,
            )],
        );

        let d2 = Instant::now() + Duration::from_secs(2);
        while app.frame_history.checksum_error_count() < 1 && Instant::now() < d2 {
            app.poll_active_session_events();
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            app.frame_history.checksum_error_count(),
            1,
            "mid-stream one-shot CorruptChecksum must trigger exactly 1 checksum error without stopping stream"
        );

        // Clean stream stop and session shutdown
        app.handle_simulator_actions(&ctx, vec![SimulatorAction::StopStream]);
        assert!(!app.sim_handle.as_ref().is_some_and(SimHandle::is_streaming));
        app.stop_simulator_session();
        assert!(app.sim_handle.is_none());
        assert!(app.session.is_none());
    }

    #[test]
    fn test_simulator_tx_rx_loopback_end_to_end() {
        let (parts, _harness) = MockTransport::new_pair();
        let session = SessionEngine::spawn_default(parts);
        let mut app = new_headless_app_with_session(session);
        let ctx = egui::Context::default();

        app.switch_transport_mode(&ctx, AppTransportMode::Simulator);
        app.handle_simulator_actions(&ctx, vec![SimulatorAction::SetTxLoopback(true)]);
        assert!(app.sim_handle.as_ref().is_some_and(SimHandle::tx_loopback));

        // Send via SendControl -> SimWriter -> loopback -> SimReader -> TerminalBuffer RX
        app.handle_send_actions(vec![SendAction::SendOnce {
            payload: b"PING_LOOPBACK\r\n".to_vec(),
            raw_input: "PING_LOOPBACK".to_string(),
            mode: SendMode::Ascii,
        }]);

        let deadline = Instant::now() + Duration::from_secs(2);
        while !app.terminal_buffer.lines().iter().any(|l| {
            l.direction == baudcraft_core::Direction::Rx && l.as_ascii_text() == "PING_LOOPBACK"
        }) && Instant::now() < deadline
        {
            app.poll_active_session_events();
            thread::sleep(Duration::from_millis(5));
        }

        assert!(
            app.terminal_buffer.lines().iter().any(|l| {
                l.direction == baudcraft_core::Direction::Rx && l.as_ascii_text() == "PING_LOOPBACK"
            }),
            "TX→RX loopback must echo SendPanel payload back into TerminalBuffer RX"
        );

        app.stop_simulator_session();
    }

    #[test]
    fn test_simulator_mode_switching_serial_replay_cleanly_shuts_down_stream() {
        let (parts, _harness) = MockTransport::new_pair();
        let session = SessionEngine::spawn_default(parts);
        let mut app = new_headless_app_with_session(session);
        let ctx = egui::Context::default();

        app.switch_transport_mode(&ctx, AppTransportMode::Simulator);
        app.simulator_state.interval_ms = 20;
        app.handle_simulator_actions(&ctx, vec![SimulatorAction::StartStream]);
        let sim_clone = app.sim_handle.clone().expect("active sim handle");
        assert!(sim_clone.is_streaming());

        // Switching Simulator -> Serial must cleanly shut down simulator stream & handle
        app.handle_toolbar_actions(
            &ctx,
            vec![ToolbarAction::SetTransportMode(AppTransportMode::Serial)],
        );
        assert_eq!(app.app_mode, AppTransportMode::Serial);
        assert!(app.sim_handle.is_none());
        assert!(app.session.is_none());
        assert!(sim_clone.is_closed());
        assert!(!sim_clone.is_streaming());

        // Serial -> Replay -> Simulator -> Replay must also leave zero leaked state
        app.handle_toolbar_actions(
            &ctx,
            vec![ToolbarAction::SetTransportMode(AppTransportMode::Replay)],
        );
        assert_eq!(app.app_mode, AppTransportMode::Replay);
        assert!(app.sim_handle.is_none());
        assert!(app.session.is_none());

        app.handle_toolbar_actions(
            &ctx,
            vec![ToolbarAction::SetTransportMode(AppTransportMode::Simulator)],
        );
        let sim2 = app.sim_handle.clone().expect("second sim handle");
        app.handle_toolbar_actions(
            &ctx,
            vec![ToolbarAction::SetTransportMode(AppTransportMode::Replay)],
        );
        assert!(app.sim_handle.is_none());
        assert!(sim2.is_closed());
    }

    #[test]
    fn test_simulator_manual_inject_blocked_while_streaming_prevents_seq_race() {
        let (parts, _harness) = MockTransport::new_pair();
        let session = SessionEngine::spawn_default(parts);
        let mut app = new_headless_app_with_session(session);
        let ctx = egui::Context::default();

        app.switch_transport_mode(&ctx, AppTransportMode::Simulator);
        app.simulator_state.next_sequence = 0;
        app.simulator_state.auto_increment_seq = true;
        app.simulator_state.interval_ms = 20;
        app.simulator_state.fault_selection = SimFaultSelection::None;

        app.handle_simulator_actions(&ctx, vec![SimulatorAction::StartStream]);
        assert!(app.sim_handle.as_ref().is_some_and(SimHandle::is_streaming));

        // Wait for initial streamed frames
        let d1 = Instant::now() + Duration::from_secs(2);
        while app.frame_history.len() < 3 && Instant::now() < d1 {
            app.poll_active_session_events();
            thread::sleep(Duration::from_millis(5));
        }
        assert!(app.frame_history.len() >= 3);

        // Attempting single-frame inject while streaming must be blocked cleanly with Warning notice
        for _ in 0..5 {
            app.inject_current_simulator_frame(&ctx);
            let notice = app
                .status_state
                .notice
                .as_ref()
                .expect("manual inject while streaming must emit warning notice");
            assert_eq!(
                notice.severity,
                crate::ui::status_bar::NoticeSeverity::Warning
            );
            assert!(notice.message.contains("连续仿真运行中"));
        }
        assert_eq!(
            app.simulator_state.manual_injected_frames, 0,
            "blocked manual inject must not increment manual_injected_frames"
        );

        // Let stream continue for a few more frames
        let target_len = app.frame_history.len() + 4;
        let d2 = Instant::now() + Duration::from_secs(2);
        while app.frame_history.len() < target_len && Instant::now() < d2 {
            app.poll_active_session_events();
            thread::sleep(Duration::from_millis(5));
        }
        assert!(app.frame_history.len() >= target_len);

        // Verify strictly monotonic sequence numbers without duplicates, gaps, or rewinds
        let seqs: Vec<u64> = app.frame_history.iter().filter_map(|f| f.seq).collect();
        assert!(seqs.len() >= target_len);
        for pair in seqs.windows(2) {
            assert_eq!(
                pair[1],
                pair[0] + 1,
                "streamed sequence must remain strictly contiguous (+1) without race: {seqs:?}"
            );
        }
        assert_eq!(app.waveform_store.total_missing_frames(), 0);

        // Directly stopping the simulator session while streaming must sync next_sequence & clear live config
        app.stop_simulator_session();
        assert!(app.sim_live_stream_config.is_none());
        assert_eq!(
            app.simulator_state.next_sequence,
            app.sim_shared_seq.load(Ordering::Acquire),
            "stop_simulator_session must sync next_sequence from sim_shared_seq"
        );
        assert!(app.simulator_state.next_sequence >= target_len as u64);
    }

    #[test]
    fn test_simulator_hot_restart_error_preserves_warning_notice_and_last_error() {
        let (parts, _harness) = MockTransport::new_pair();
        let session = SessionEngine::spawn_default(parts);
        let mut app = new_headless_app_with_session(session);
        let ctx = egui::Context::default();

        app.switch_transport_mode(&ctx, AppTransportMode::Simulator);
        app.simulator_state.interval_ms = 20;
        app.simulator_state.manual_input.clear();
        app.handle_simulator_actions(&ctx, vec![SimulatorAction::StartStream]);
        assert!(app.sim_handle.as_ref().is_some_and(SimHandle::is_streaming));
        assert!(app.sim_live_stream_config.is_some());

        // Switching to Raw with empty raw_hex_input fails hot-restart -> must pause stream,
        // preserve Warning notice (never overwrite with Info), and populate last_error.
        app.apply_protocol_selection(ProtocolKind::Raw);

        assert_eq!(app.protocol_kind, ProtocolKind::Raw);
        assert!(!app.sim_handle.as_ref().is_some_and(SimHandle::is_streaming));
        assert!(app.sim_live_stream_config.is_none());
        assert!(
            app.simulator_state.last_error.is_some(),
            "hot-restart failure must populate simulator_state.last_error"
        );
        let notice = app
            .status_state
            .notice
            .as_ref()
            .expect("hot-restart failure must emit status notice");
        assert_eq!(
            notice.severity,
            crate::ui::status_bar::NoticeSeverity::Warning,
            "hot-restart failure must preserve Warning severity instead of overwriting with Info: {notice:?}"
        );
        assert!(notice.message.contains("已暂停连续仿真"));

        // Also verify apply_custom_template preserves Warning + last_error if hot-restart fails
        app.apply_protocol_selection(ProtocolKind::CustomTemplate);
        app.handle_simulator_actions(&ctx, vec![SimulatorAction::StartStream]);
        assert!(app.sim_handle.as_ref().is_some_and(SimHandle::is_streaming));

        app.simulator_state.raw_overrides_input = "bad_override_syntax".to_string();
        let mut updated_tpl = ProtocolTemplate::generic_binary_example();
        updated_tpl.name = "热更新测试模板".to_string();
        app.apply_custom_template(updated_tpl);

        assert!(!app.sim_handle.as_ref().is_some_and(SimHandle::is_streaming));
        assert!(app.sim_live_stream_config.is_none());
        assert!(app.simulator_state.last_error.is_some());
        let tpl_notice = app
            .status_state
            .notice
            .as_ref()
            .expect("template hot-restart failure must emit status notice");
        assert_eq!(
            tpl_notice.severity,
            crate::ui::status_bar::NoticeSeverity::Warning
        );
        assert!(tpl_notice.message.contains("已暂停连续仿真"));

        app.stop_simulator_session();
    }

    #[test]
    fn test_simulator_live_stream_config_updates_running_worker_in_place() {
        use crate::ui::simulator_panel::SimSignalMode;

        let (parts, _harness) = MockTransport::new_pair();
        let session = SessionEngine::spawn_default(parts);
        let mut app = new_headless_app_with_session(session);
        let ctx = egui::Context::default();

        app.switch_transport_mode(&ctx, AppTransportMode::Simulator);
        app.simulator_state.interval_ms = 20;
        app.simulator_state.fault_selection = SimFaultSelection::None;

        let ch1_cfg = app
            .simulator_state
            .field_configs
            .iter_mut()
            .find(|c| c.field_name == "通道 1")
            .expect("generic binary template must have 通道 1 field");
        ch1_cfg.mode = SimSignalMode::Fixed;
        ch1_cfg.base = 10.0;
        ch1_cfg.amplitude = 0.0;

        app.handle_simulator_actions(&ctx, vec![SimulatorAction::StartStream]);
        assert!(app.sim_handle.as_ref().is_some_and(SimHandle::is_streaming));
        assert!(app.sim_live_stream_config.is_some());

        // Wait for initial Fixed(10.0) decoded frames
        let d1 = Instant::now() + Duration::from_secs(2);
        while Instant::now() < d1 {
            app.poll_active_session_events();
            if app
                .waveform_store
                .latest_value(0)
                .is_some_and(|v| (v - 10.0).abs() < 0.05)
            {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            app.waveform_store
                .latest_value(0)
                .is_some_and(|v| (v - 10.0).abs() < 0.05),
            "initial stream must decode 通道 1 == 10.0, got {:?}",
            app.waveform_store.latest_value(0)
        );

        // Update field config to Fixed(42.5) and sync LIVE without stopping stream
        {
            let ch1_cfg = app
                .simulator_state
                .field_configs
                .iter_mut()
                .find(|c| c.field_name == "通道 1")
                .expect("通道 1 field");
            ch1_cfg.base = 42.5;
        }
        app.handle_simulator_actions(&ctx, vec![SimulatorAction::SyncLiveStreamConfig]);
        assert!(
            app.sim_handle.as_ref().is_some_and(SimHandle::is_streaming),
            "SyncLiveStreamConfig must update worker in-place without stopping stream"
        );
        assert!(app.simulator_state.last_error.is_none());

        let d2 = Instant::now() + Duration::from_secs(2);
        while Instant::now() < d2 {
            app.poll_active_session_events();
            if app
                .waveform_store
                .latest_value(0)
                .is_some_and(|v| (v - 42.5).abs() < 0.05)
            {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            app.waveform_store
                .latest_value(0)
                .is_some_and(|v| (v - 42.5).abs() < 0.05),
            "running stream must reflect live-tuned 42.5 value in-place, got {:?}",
            app.waveform_store.latest_value(0)
        );

        // Invalid raw_overrides_input must surface last_error while keeping previous valid stream alive
        let frames_before_invalid = app.frame_history.len();
        app.simulator_state.raw_overrides_input = "2=ZZ_INVALID".to_string();
        app.handle_simulator_actions(&ctx, vec![SimulatorAction::SyncLiveStreamConfig]);
        assert!(
            app.sim_handle.as_ref().is_some_and(SimHandle::is_streaming),
            "invalid mid-typing edit must keep running stream alive"
        );
        assert!(
            app.simulator_state
                .last_error
                .as_deref()
                .is_some_and(|e| e.contains("保持上次有效配置")),
            "invalid live sync must populate descriptive last_error: {:?}",
            app.simulator_state.last_error
        );

        let d3 = Instant::now() + Duration::from_secs(2);
        while app.frame_history.len() < frames_before_invalid + 2 && Instant::now() < d3 {
            app.poll_active_session_events();
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            app.frame_history.len() >= frames_before_invalid + 2,
            "stream must continue delivering frames using previous valid config"
        );
        assert!(
            app.waveform_store
                .latest_value(0)
                .is_some_and(|v| (v - 42.5).abs() < 0.05),
            "previous valid 42.5 config must remain active during invalid edit"
        );

        app.stop_simulator_session();
    }

    #[test]
    fn test_simulator_restart_and_replay_switch_resets_waveform_epoch_and_seq_without_phantom_gap()
    {
        let (parts, _harness) = MockTransport::new_pair();
        let session = SessionEngine::spawn_default(parts);
        let mut app = new_headless_app_with_session(session);
        let ctx = egui::Context::default();
        let tpl = ProtocolTemplate::generic_binary_example();

        let encode_frame = |seq: u64, ts_ms: u64, ch1: f64, ch2: f64| -> Vec<u8> {
            encode_template_frame(
                &tpl,
                &TemplateEncodeInput {
                    field_values: vec![
                        ("节点地址".to_string(), 1.0),
                        ("通道 1".to_string(), ch1),
                        ("通道 2".to_string(), ch2),
                    ],
                    seq: Some(seq),
                    device_ts_ms: Some(ts_ms),
                    fault: FaultInjection::None,
                    ..TemplateEncodeInput::default()
                },
            )
            .expect("encode generic binary frame")
            .wire_bytes
        };

        // --- Phase 1: Prior Simulator session advancing waveform epoch to 15.0s and seq to 38 ---
        app.switch_transport_mode(&ctx, AppTransportMode::Simulator);
        let sim1 = app.sim_handle.clone().expect("initial simulator handle");
        sim1.inject_bytes(&encode_frame(37, 0, 20.0, 50.0))
            .expect("inject prior anchor frame");
        sim1.inject_bytes(&encode_frame(38, 15_000, 21.0, 51.0))
            .expect("inject prior 15s frame");

        let d1 = Instant::now() + Duration::from_secs(2);
        while app.waveform_store.len() < 2 && Instant::now() < d1 {
            app.poll_active_session_events();
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(app.waveform_store.len(), 2);
        let prior_bounds = app
            .waveform_store
            .time_bounds()
            .expect("prior waveform time bounds");
        assert!((prior_bounds.0 - 0.0).abs() < 1e-6);
        assert!((prior_bounds.1 - 15.0).abs() < 1e-6);
        app.selected_frame_id = app.frame_history.iter().last().map(|f| f.frame_id);
        assert!(app.selected_frame_id.is_some());

        // Stop and restart simulator; reset sequence to 0 and inject 2 fresh frames (t=0.0s, t=0.1s)
        app.stop_simulator_session();
        app.simulator_state.next_sequence = 0;
        app.start_simulator_session(&ctx);
        assert!(app.waveform_store.is_empty());
        assert!(app.frame_history.is_empty());
        assert!(app.selected_frame_id.is_none());
        assert!(app.waveform_origin_ns.is_none());

        let sim2 = app.sim_handle.clone().expect("restarted simulator handle");
        sim2.inject_bytes(&encode_frame(0, 0, 25.0, 60.0))
            .expect("inject fresh frame 0");
        sim2.inject_bytes(&encode_frame(1, 100, 26.0, 61.0))
            .expect("inject fresh frame 1");

        let d2 = Instant::now() + Duration::from_secs(2);
        while app.waveform_store.len() < 2 && Instant::now() < d2 {
            app.poll_active_session_events();
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(app.waveform_store.len(), 2);
        assert_eq!(app.frame_history.len(), 2);
        assert!(
            app.waveform_store.gaps().is_empty(),
            "restarted simulator must not record phantom sequence gap: {:?}",
            app.waveform_store.gaps()
        );
        assert_eq!(app.waveform_store.total_missing_frames(), 0);
        let (t0, t1) = app
            .waveform_store
            .time_bounds()
            .expect("fresh simulator time bounds");
        assert!(
            (t0 - 0.0).abs() < 1e-6 && (t1 - 0.1).abs() < 1e-6,
            "fresh frames must plot at t≈0.0 and t≈0.1 (not clamped at 15.0), got ({t0}, {t1})"
        );

        // --- Phase 2: Replay session advancing epoch/seq -> switch to Simulator ---
        let replay_records = vec![
            ReplayRecord {
                offset_ns: 0,
                data: encode_frame(37, 0, 22.0, 52.0),
                source: None,
            },
            ReplayRecord {
                offset_ns: 1_000_000,
                data: encode_frame(38, 15_000, 23.0, 53.0),
                source: None,
            },
        ];
        let replay_parts = open_replay_from_records(
            replay_records,
            &ReplayConfig {
                speed: 100.0,
                loop_enabled: false,
                ..ReplayConfig::default()
            },
        )
        .expect("open replay records");
        app.app_mode = AppTransportMode::Replay;
        app.protocol_kind = ProtocolKind::CustomTemplate;
        app.activate_replay_session(
            &ctx,
            "epoch-switch-test".to_string(),
            replay_parts,
            None,
            true,
        );

        let d3 = Instant::now() + Duration::from_secs(2);
        while app.waveform_store.len() < 2 && Instant::now() < d3 {
            app.poll_active_session_events();
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(app.waveform_store.len(), 2);
        let replay_bounds = app
            .waveform_store
            .time_bounds()
            .expect("replay waveform time bounds");
        assert!((replay_bounds.1 - 15.0).abs() < 1e-6);
        app.selected_frame_id = app.frame_history.iter().last().map(|f| f.frame_id);

        // Switch from Replay -> Simulator and inject fresh frames (seq 0 ts 0, seq 1 ts 100)
        app.simulator_state.next_sequence = 0;
        app.switch_transport_mode(&ctx, AppTransportMode::Simulator);
        assert!(app.waveform_store.is_empty());
        assert!(app.frame_history.is_empty());
        assert!(app.selected_frame_id.is_none());

        let sim3 = app
            .sim_handle
            .clone()
            .expect("post-replay simulator handle");
        sim3.inject_bytes(&encode_frame(0, 0, 30.0, 70.0))
            .expect("inject post-replay fresh frame 0");
        sim3.inject_bytes(&encode_frame(1, 100, 31.0, 71.0))
            .expect("inject post-replay fresh frame 1");

        let d4 = Instant::now() + Duration::from_secs(2);
        while app.waveform_store.len() < 2 && Instant::now() < d4 {
            app.poll_active_session_events();
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(app.waveform_store.len(), 2);
        assert_eq!(app.frame_history.len(), 2);
        assert!(
            app.waveform_store.gaps().is_empty(),
            "Replay -> Simulator switch must not record phantom sequence gap: {:?}",
            app.waveform_store.gaps()
        );
        assert_eq!(app.waveform_store.total_missing_frames(), 0);
        let (rt0, rt1) = app
            .waveform_store
            .time_bounds()
            .expect("post-replay simulator time bounds");
        assert!(
            (rt0 - 0.0).abs() < 1e-6 && (rt1 - 0.1).abs() < 1e-6,
            "post-replay fresh frames must plot at t≈0.0 and t≈0.1 (not clamped at 15.0), got ({rt0}, {rt1})"
        );

        // Also verify Simulator -> Serial while streaming syncs next_sequence in shutdown_active_session
        app.simulator_state.interval_ms = 20;
        app.handle_simulator_actions(&ctx, vec![SimulatorAction::StartStream]);
        let d5 = Instant::now() + Duration::from_secs(2);
        while app.sim_shared_seq.load(Ordering::Acquire) < 3 && Instant::now() < d5 {
            app.poll_active_session_events();
            thread::sleep(Duration::from_millis(5));
        }
        app.switch_transport_mode(&ctx, AppTransportMode::Serial);
        assert_eq!(
            app.simulator_state.next_sequence,
            app.sim_shared_seq.load(Ordering::Acquire),
            "shutdown_active_session must sync next_sequence from sim_shared_seq on mode switch"
        );
    }

    #[test]
    fn test_no_forbidden_terminology_or_hardcoded_rgb_outside_theme() {
        let app_src_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let ui_files = [
            app_src_dir.join("app.rs"),
            app_src_dir.join("ui").join("toolbar.rs"),
            app_src_dir.join("ui").join("status_bar.rs"),
            app_src_dir.join("ui").join("simulator_panel.rs"),
            app_src_dir.join("ui").join("oscilloscope_panel.rs"),
            app_src_dir.join("ui").join("frame_inspector_panel.rs"),
            app_src_dir.join("ui").join("send_panel.rs"),
            app_src_dir.join("ui").join("terminal_panel.rs"),
        ];

        let forbidden_term = concat!("示", "波器");
        let forbidden_rgb = concat!("Color32::", "from_rgb");
        let forbidden_rgba = concat!("Color32::", "from_rgba");

        for path in ui_files {
            let content = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
            // Strip #[cfg(test)] tail so test assertions themselves are not flagged, while still
            // checking 100% of production code & comments in every UI file.
            let prod_code = content
                .split("#[cfg(test)]")
                .next()
                .unwrap_or(content.as_str());
            assert!(
                !prod_code.contains(forbidden_term),
                "forbidden UI term '{forbidden_term}' found in {}",
                path.display()
            );
            assert!(
                !prod_code.contains(forbidden_rgb) && !prod_code.contains(forbidden_rgba),
                "hardcoded Color32::from_rgb/rgba found outside theme.rs in {}",
                path.display()
            );
        }
    }

    #[test]
    fn test_app_applies_loaded_settings_and_persists_on_save_without_touching_global_appdata() {
        use baudcraft_core::{
            DataBits, DisplayMode, FlowControlMode, MacroCommand, MacroGroup, MacroLibrary,
            MacroLineEnding, MacroSendMode, ParityMode, StopBitsMode,
        };

        use crate::ui::send_panel::{LineEnding, SendMode};
        use crate::ui::status_bar::NoticeSeverity;

        // 1. Default test helper must stay 100% hermetic (`settings_path == None`)
        let (parts, _harness) = MockTransport::new_pair();
        let session = SessionEngine::spawn_default(parts);
        let hermetic_app = new_headless_app_with_session(session);
        assert!(
            hermetic_app.settings_path.is_none(),
            "test constructor must never bind global %APPDATA% settings path"
        );
        drop(hermetic_app);

        // 2. Prepare an isolated temporary settings file
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let temp_dir = std::env::temp_dir().join(format!(
            "baudcraft_app_settings_{}_{nanos}",
            std::process::id()
        ));
        let settings_path = temp_dir.join("settings.json");

        let mut custom_tpl = ProtocolTemplate::generic_binary_example();
        custom_tpl.name = "自定义产线模板".to_string();
        custom_tpl.header = vec![0x5A, 0xA5];

        let mut macros = MacroLibrary::default_starter();
        macros.groups.push(MacroGroup {
            name: "测试组".to_string(),
            commands: vec![MacroCommand {
                id: "cmd-reset".to_string(),
                name: "软复位".to_string(),
                payload: "RST".to_string(),
                mode: MacroSendMode::Ascii,
                line_ending: MacroLineEnding::CrLf,
                shortcut: Some("Alt+8".to_string()),
                note: "发送复位指令".to_string(),
            }],
        });

        let initial = AppSettings {
            schema_version: crate::settings::SETTINGS_SCHEMA_VERSION,
            theme_mode: ThemeMode::Dark,
            workspace_preset: WorkspacePreset::SerialOnly,
            serial_config: SerialConfig {
                port_name: "COM11".to_string(),
                baud_rate: 460_800,
                data_bits: DataBits::Eight,
                parity: ParityMode::Odd,
                stop_bits: StopBitsMode::Two,
                flow_control: FlowControlMode::SoftwareXonXoff,
                initial_dtr: true,
                initial_rts: true,
            },
            protocol_kind: ProtocolKind::CustomTemplate,
            active_template: custom_tpl.clone(),
            terminal_display_mode: DisplayMode::Hex,
            terminal_show_timestamp: false,
            terminal_auto_scroll: false,
            send_mode: SendMode::Hex,
            send_line_ending: LineEnding::None,
            send_history: vec!["AA 55".to_string(), "01 03".to_string()],
            send_history_modes: vec![SendMode::Hex, SendMode::Hex],
            macro_library: macros.clone(),
        };
        save_settings_atomic(&settings_path, &initial).expect("write initial temp settings");

        let loaded = match load_settings(&settings_path) {
            SettingsLoadOutcome::Loaded(s) => s,
            other => panic!("expected Loaded, got {other:?}"),
        };
        let mut app =
            BaudCraftApp::from_loaded_settings(loaded, Some(settings_path.clone()), None, None, 0);

        // Verify all loaded settings propagated into app & child panel states
        assert_eq!(app.theme_mode, ThemeMode::Dark);
        assert_eq!(app.workspace_preset, WorkspacePreset::SerialOnly);
        assert!(!dock_contains_tab(&app.dock_state, PanelTab::Oscilloscope));
        assert_eq!(app.config.port_name, "COM11");
        assert_eq!(app.config.baud_rate, 460_800);
        assert_eq!(app.toolbar_state.baud_input, "460800");
        assert!(app.toolbar_state.dtr_active);
        assert!(app.toolbar_state.rts_active);
        assert_eq!(app.protocol_kind, ProtocolKind::CustomTemplate);
        assert_eq!(app.active_template, custom_tpl);
        assert_eq!(app.frame_inspector_state.draft_name, "自定义产线模板");
        assert_eq!(app.terminal_state.display_mode, DisplayMode::Hex);
        assert!(!app.terminal_state.show_timestamp);
        assert!(!app.terminal_state.auto_scroll);
        assert_eq!(app.send_state.mode, SendMode::Hex);
        assert_eq!(app.send_state.line_ending, LineEnding::None);
        assert_eq!(app.send_state.history, vec!["AA 55", "01 03"]);
        assert_eq!(app.send_state.macro_library, macros);

        // Mutate workspace settings & verify persistence on save/drop writes to the isolated path
        let ctx = egui::Context::default();
        app.set_theme_mode(&ctx, ThemeMode::Light);
        app.apply_workspace_preset(WorkspacePreset::Workbench);
        app.terminal_state.show_timestamp = true;
        app.send_state.history.insert(0, "DE AD BE EF".to_string());
        drop(app);

        let reloaded = match load_settings(&settings_path) {
            SettingsLoadOutcome::Loaded(s) => s,
            other => panic!("expected reloaded settings, got {other:?}"),
        };
        assert_eq!(reloaded.theme_mode, ThemeMode::Light);
        assert_eq!(reloaded.workspace_preset, WorkspacePreset::Workbench);
        assert!(reloaded.terminal_show_timestamp);
        assert_eq!(reloaded.send_history[0], "DE AD BE EF");

        // 3. Corrupt file fallback must warn and NEVER clobber the broken file if user makes no edits
        let corrupt_path = temp_dir.join("corrupt.json");
        let broken_text = "{ invalid json";
        std::fs::write(&corrupt_path, broken_text).expect("write corrupt settings");
        let (fallback_settings, warning) = match load_settings(&corrupt_path) {
            SettingsLoadOutcome::FallbackWithWarning { settings, warning } => (settings, warning),
            other => panic!("expected FallbackWithWarning, got {other:?}"),
        };
        let mut corrupt_app = BaudCraftApp::from_loaded_settings(
            fallback_settings,
            Some(corrupt_path.clone()),
            None,
            None,
            0,
        );
        corrupt_app.status_state.notice = Some(StatusNotice::warning(warning));
        assert_eq!(
            corrupt_app.status_state.notice.as_ref().map(|n| n.severity),
            Some(NoticeSeverity::Warning)
        );
        drop(corrupt_app);
        assert_eq!(
            std::fs::read_to_string(&corrupt_path).expect("corrupt file must remain intact"),
            broken_text
        );

        std::fs::remove_dir_all(&temp_dir).expect("clean up temp settings dir");
    }

    #[test]
    fn test_simulator_bcrec_capture_and_replay_preserves_simulator_data_source() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let bcrec_path = std::env::temp_dir().join(format!(
            "baudcraft_sim_provenance_{}_{nanos}.bcrec",
            std::process::id()
        ));

        let ctx = egui::Context::default();
        let mut app =
            BaudCraftApp::from_loaded_settings(AppSettings::default(), None, None, None, 0);
        app.switch_transport_mode(&ctx, AppTransportMode::Simulator);
        assert_eq!(
            app.session.as_ref().map(SessionEngine::data_source),
            Some(DataSource::Simulator)
        );

        app.handle_status_actions(
            &ctx,
            vec![StatusBarAction::StartLogging {
                path: bcrec_path.clone(),
                format: DiskLogFormat::StructuredRec,
            }],
        );
        assert!(app.cached_is_logging);

        app.inject_current_simulator_frame(&ctx);
        let deadline = Instant::now() + Duration::from_secs(2);
        while app.cached_stats.rx_bytes == 0 && Instant::now() < deadline {
            app.poll_active_session_events();
            thread::sleep(Duration::from_millis(2));
        }
        assert!(app.cached_stats.rx_bytes > 0);
        app.handle_status_actions(&ctx, vec![StatusBarAction::StopLogging]);
        assert!(!app.cached_is_logging);

        let content = std::fs::read_to_string(&bcrec_path).expect("read simulator .bcrec");
        assert!(
            content.contains("\"src\":\"simulator\""),
            "simulator capture must tag src=simulator: {content}"
        );

        // Open the captured .bcrec in Replay mode and verify replay_data_source == Some(Simulator)
        app.initiate_open_replay_file(&ctx, bcrec_path.clone());
        let load_deadline = Instant::now() + Duration::from_secs(2);
        while app.pending_replay_open.is_some() && Instant::now() < load_deadline {
            app.poll_session(&ctx);
            thread::sleep(Duration::from_millis(2));
        }
        assert!(app.pending_replay_open.is_none());
        assert_eq!(app.replay_data_source, Some(DataSource::Simulator));

        app.close_replay_session();
        assert_eq!(app.replay_data_source, None);

        std::fs::remove_file(&bcrec_path).expect("remove temp simulator .bcrec");
    }

    #[test]
    fn test_oscilloscope_empty_state_actions_trigger_simulator_directly_when_in_sim_mode() {
        let ctx = egui::Context::default();
        let mut app =
            BaudCraftApp::from_loaded_settings(AppSettings::default(), None, None, None, 0);

        // Enter simulator mode (session ready, waveform empty)
        app.switch_transport_mode(&ctx, AppTransportMode::Simulator);
        assert_eq!(app.app_mode, AppTransportMode::Simulator);
        assert!(app.waveform_store.is_empty());

        // 1. Trigger single-frame injection directly from Waveform empty-state action
        app.handle_oscilloscope_actions(&ctx, vec![OscilloscopeAction::InjectOneSimFrame]);
        let d1 = Instant::now() + Duration::from_secs(2);
        while app.waveform_store.is_empty() && Instant::now() < d1 {
            app.poll_active_session_events();
            thread::sleep(Duration::from_millis(2));
        }
        assert!(
            !app.waveform_store.is_empty(),
            "InjectOneSimFrame action must immediately inject and decode at least 1 waveform sample"
        );
        assert!(
            !app.sim_handle.as_ref().is_some_and(SimHandle::is_streaming),
            "InjectOneSimFrame must not start continuous streaming"
        );

        // 2. Trigger continuous simulator stream directly from Waveform empty-state action
        app.simulator_state.interval_ms = 20;
        app.handle_oscilloscope_actions(&ctx, vec![OscilloscopeAction::StartSimulatorStream]);
        assert!(
            app.sim_handle.as_ref().is_some_and(SimHandle::is_streaming),
            "StartSimulatorStream action must activate continuous simulator stream"
        );

        let before = app.waveform_store.len();
        let d2 = Instant::now() + Duration::from_secs(2);
        while app.waveform_store.len() <= before && Instant::now() < d2 {
            app.poll_active_session_events();
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            app.waveform_store.len() > before,
            "continuous stream started from empty-state action must keep plotting samples"
        );

        app.stop_simulator_session();
    }

    #[test]
    fn test_macro_import_export_roundtrip_and_oversized_guard() {
        use crate::ui::status_bar::NoticeSeverity;
        use baudcraft_core::{MacroCommand, MacroGroup, MacroLineEnding, MacroSendMode};

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let temp_dir =
            std::env::temp_dir().join(format!("baudcraft_macro_io_{}_{nanos}", std::process::id()));
        std::fs::create_dir_all(&temp_dir).expect("create temp macro dir");
        let export_path = temp_dir.join("macros_roundtrip.json");
        let oversized_path = temp_dir.join("macros_oversized.json");

        let mut app =
            BaudCraftApp::from_loaded_settings(AppSettings::default(), None, None, None, 0);
        let custom_lib = MacroLibrary {
            version: baudcraft_core::MACRO_LIBRARY_SCHEMA_VERSION,
            groups: vec![MacroGroup {
                name: "产线测试".to_string(),
                commands: vec![MacroCommand {
                    id: "line-modbus-read".to_string(),
                    name: "读寄存器".to_string(),
                    payload: "01 03 00 00 00 02 C4 0B".to_string(),
                    mode: MacroSendMode::Hex,
                    line_ending: MacroLineEnding::None,
                    shortcut: Some("Alt+1".to_string()),
                    note: "Modbus RTU 读取".to_string(),
                }],
            }],
        };
        app.send_state.macro_library = custom_lib.clone();

        // 1. Export JSON via SendAction::ExportMacros
        app.handle_send_actions(vec![SendAction::ExportMacros(export_path.clone())]);
        assert!(export_path.exists(), "exported macro JSON must exist");
        assert_eq!(
            app.status_state.notice.as_ref().map(|n| n.severity),
            Some(NoticeSeverity::Info)
        );

        // 2. Reset library to starter default, then re-import JSON and verify exact roundtrip
        app.send_state.macro_library = MacroLibrary::default_starter();
        assert_ne!(app.send_state.macro_library, custom_lib);
        app.handle_send_actions(vec![SendAction::ImportMacros(export_path.clone())]);
        assert_eq!(app.send_state.macro_library, custom_lib);
        assert_eq!(
            app.status_state.notice.as_ref().map(|n| n.severity),
            Some(NoticeSeverity::Info)
        );

        // 3. Oversized file (> MAX_MACRO_IMPORT_BYTES) must be rejected without clobbering library
        let oversized_buf = vec![b' '; MAX_MACRO_IMPORT_BYTES + 16];
        std::fs::write(&oversized_path, oversized_buf).expect("write oversized macro file");
        app.handle_send_actions(vec![SendAction::ImportMacros(oversized_path.clone())]);
        assert_eq!(
            app.send_state.macro_library, custom_lib,
            "oversized import must preserve existing macro library"
        );
        let err_notice = app
            .status_state
            .notice
            .as_ref()
            .expect("oversized import must emit error notice");
        assert_eq!(err_notice.severity, NoticeSeverity::Error);
        assert!(
            err_notice.message.contains("超出最大限制"),
            "unexpected error notice: {}",
            err_notice.message
        );

        std::fs::remove_dir_all(&temp_dir).expect("clean up temp macro dir");
    }

    #[test]
    fn test_simulator_bidirectional_responder_and_max_frames_end_to_end() {
        use crate::ui::simulator_panel::{
            SimMatchModeDraft, SimReplyKindDraft, SimResponderRuleDraft,
        };

        let ctx = egui::Context::default();
        let mut app =
            BaudCraftApp::from_loaded_settings(AppSettings::default(), None, None, None, 0);
        app.switch_transport_mode(&ctx, AppTransportMode::Simulator);
        assert_eq!(app.protocol_kind, ProtocolKind::CustomTemplate);

        // Configure two responder rules:
        // 1. TextExact("PING") -> StaticText("PONG\r\n") after 10ms
        // 2. HexPrefix("01 03") -> CurrentTemplateFrame after 10ms
        app.simulator_state.responder_rules = vec![
            SimResponderRuleDraft {
                id: "e2e-ping".to_string(),
                name: "Ping".to_string(),
                enabled: true,
                match_mode: SimMatchModeDraft::TextExact,
                pattern: "PING".to_string(),
                delay_ms: 10,
                reply_kind: SimReplyKindDraft::StaticText,
                reply_payload: "PONG\r\n".to_string(),
            },
            SimResponderRuleDraft {
                id: "e2e-modbus".to_string(),
                name: "SlavePoll".to_string(),
                enabled: true,
                match_mode: SimMatchModeDraft::HexPrefix,
                pattern: "01 03".to_string(),
                delay_ms: 10,
                reply_kind: SimReplyKindDraft::CurrentTemplateFrame,
                reply_payload: String::new(),
            },
        ];
        app.handle_simulator_actions(&ctx, vec![SimulatorAction::SyncResponderRules]);
        assert!(
            app.simulator_state.responder_error.is_none(),
            "valid responder rules must compile cleanly: {:?}",
            app.simulator_state.responder_error
        );

        // 1. Send "PING\r\n" via SendPanel -> expect "PONG" in TerminalBuffer
        app.handle_send_actions(vec![SendAction::SendOnce {
            payload: b"PING\r\n".to_vec(),
            raw_input: "PING".to_string(),
            mode: SendMode::Ascii,
        }]);
        let d1 = Instant::now() + Duration::from_secs(2);
        while Instant::now() < d1 {
            app.poll_active_session_events();
            if app.terminal_buffer.lines().iter().any(|l| {
                l.direction == baudcraft_core::Direction::Rx && l.as_ascii_text().contains("PONG")
            }) {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            app.terminal_buffer.lines().iter().any(|l| {
                l.direction == baudcraft_core::Direction::Rx && l.as_ascii_text().contains("PONG")
            }),
            "PING TX must trigger delayed PONG RX into TerminalBuffer"
        );

        // 2. Send 01 03 00 00 via SendPanel -> expect valid CRC template frame in WaveformStore & FrameHistoryStore
        app.handle_send_actions(vec![SendAction::SendOnce {
            payload: vec![0x01, 0x03, 0x00, 0x00],
            raw_input: "01 03 00 00".to_string(),
            mode: SendMode::Hex,
        }]);
        let d2 = Instant::now() + Duration::from_secs(2);
        while (app.waveform_store.is_empty() || app.frame_history.is_empty()) && Instant::now() < d2
        {
            app.poll_active_session_events();
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            !app.waveform_store.is_empty(),
            "01 03 TX must trigger dynamic CurrentTemplateFrame into WaveformStore"
        );
        assert!(
            app.frame_history
                .iter()
                .any(|f| f.checksum_ok == Some(true)),
            "dynamic template responder reply must decode with valid CRC"
        );
        assert_eq!(app.simulator_panel_view().responder_hits, 2);

        // 3. Start continuous stream with max_stream_frames = 5 (interval = 20ms) -> exact 5 frames & auto-stop!
        let frames_before_stream = app.frame_history.len();
        app.simulator_state.interval_ms = 20;
        app.simulator_state.max_stream_frames = 5;
        app.handle_simulator_actions(&ctx, vec![SimulatorAction::StartStream]);
        assert!(app.sim_handle.as_ref().is_some_and(SimHandle::is_streaming));

        let d3 = Instant::now() + Duration::from_secs(3);
        while app.sim_handle.as_ref().is_some_and(SimHandle::is_streaming) && Instant::now() < d3 {
            app.poll_active_session_events();
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            !app.sim_handle.as_ref().is_some_and(SimHandle::is_streaming),
            "stream must auto-stop cleanly upon reaching max_stream_frames = 5"
        );

        // Drain any residual decoded frames from the 5th tick
        let d4 = Instant::now() + Duration::from_millis(500);
        while app.frame_history.len() < frames_before_stream + 5 && Instant::now() < d4 {
            app.poll_active_session_events();
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            app.sim_handle.as_ref().map(SimHandle::stream_frame_count),
            Some(5),
            "simulator must inject exact 5 stream frames"
        );
        assert_eq!(
            app.frame_history.len(),
            frames_before_stream + 5,
            "decoder must receive exact 5 streamed frames with zero overshoot"
        );
        assert!(
            app.status_state
                .notice
                .as_ref()
                .is_some_and(|n| n.message.contains("已自动停止") && n.message.contains("5 帧")),
            "auto-stop must surface clear completion notice: {:?}",
            app.status_state.notice
        );

        app.stop_simulator_session();
    }

    #[test]
    fn test_simulator_trigger_disconnect_surfaces_disconnected_error_cleanly() {
        use crate::ui::status_bar::NoticeSeverity;

        let ctx = egui::Context::default();
        let mut app =
            BaudCraftApp::from_loaded_settings(AppSettings::default(), None, None, None, 0);
        app.switch_transport_mode(&ctx, AppTransportMode::Simulator);
        app.simulator_state.interval_ms = 20;
        app.handle_simulator_actions(&ctx, vec![SimulatorAction::StartStream]);
        assert!(app.sim_handle.as_ref().is_some_and(SimHandle::is_streaming));

        app.handle_simulator_actions(&ctx, vec![SimulatorAction::TriggerDisconnect]);

        let deadline = Instant::now() + Duration::from_secs(2);
        while app.session.is_some() && Instant::now() < deadline {
            app.poll_active_session_events();
            thread::sleep(Duration::from_millis(5));
        }

        assert!(
            app.session.is_none(),
            "TriggerDisconnect must tear down active session cleanly without hanging"
        );
        assert!(
            app.sim_handle.is_none(),
            "TriggerDisconnect must release simulator handle cleanly"
        );
        assert!(
            matches!(
                app.transport_state,
                TransportState::Error(TransportError::Disconnected(ref msg)) if msg.contains("用户触发模拟断线")
            ),
            "expected TransportState::Error(Disconnected), got {:?}",
            app.transport_state
        );
        let notice = app
            .status_state
            .notice
            .as_ref()
            .expect("disconnect must surface status notice");
        assert_eq!(notice.severity, NoticeSeverity::Error);
        assert!(
            notice.message.contains("用户触发模拟断线"),
            "unexpected disconnect notice: {}",
            notice.message
        );
    }

    #[test]
    fn test_simulator_scenario_import_oversized_or_corrupt_preserves_existing_state() {
        use crate::ui::status_bar::NoticeSeverity;

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let temp_dir = std::env::temp_dir().join(format!(
            "baudcraft_sim_scenario_guard_{}_{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&temp_dir).expect("create temp scenario dir");
        let isolated_settings_path = temp_dir.join("settings.json");

        let ctx = egui::Context::default();
        let mut app = BaudCraftApp::from_loaded_settings(
            AppSettings::default(),
            Some(isolated_settings_path.clone()),
            None,
            None,
            0,
        );
        app.switch_transport_mode(&ctx, AppTransportMode::Simulator);
        app.simulator_state.prng_seed = 7777;
        app.simulator_state.interval_ms = 250;
        app.simulator_state.scenario_name = "保留原场景".to_string();
        app.settings_dirty = true;
        app.persist_settings_if_configured();
        let original_template = app.active_template.clone();
        let original_protocol = app.protocol_kind;

        // 1. Corrupt JSON file -> rejected, prior state & persisted settings untouched
        let corrupt_path = temp_dir.join("corrupt.bcsim.json");
        std::fs::write(&corrupt_path, "{ not valid json !!!").expect("write corrupt scenario");
        app.handle_simulator_actions(&ctx, vec![SimulatorAction::ImportScenario(corrupt_path)]);
        assert_eq!(app.simulator_state.prng_seed, 7777);
        assert_eq!(app.simulator_state.interval_ms, 250);
        assert_eq!(app.simulator_state.scenario_name, "保留原场景");
        assert_eq!(app.active_template, original_template);
        assert_eq!(app.protocol_kind, original_protocol);
        assert_eq!(
            app.status_state.notice.as_ref().map(|n| n.severity),
            Some(NoticeSeverity::Error)
        );
        let after_corrupt = match load_settings(&isolated_settings_path) {
            SettingsLoadOutcome::Loaded(s) => s,
            other => panic!("expected persisted settings after corrupt import, got {other:?}"),
        };
        assert_eq!(after_corrupt.protocol_kind, original_protocol);
        assert_eq!(after_corrupt.active_template, original_template);

        // 2. Oversized file (> MAX_SIM_SCENARIO_BYTES) -> rejected, prior state & persisted settings untouched
        let oversized_path = temp_dir.join("oversized.bcsim.json");
        let huge_buf = vec![b' '; (MAX_SIM_SCENARIO_BYTES as usize) + 32];
        std::fs::write(&oversized_path, huge_buf).expect("write oversized scenario");
        app.handle_simulator_actions(&ctx, vec![SimulatorAction::ImportScenario(oversized_path)]);
        assert_eq!(app.simulator_state.prng_seed, 7777);
        assert_eq!(app.simulator_state.interval_ms, 250);
        assert_eq!(app.active_template, original_template);
        assert_eq!(app.protocol_kind, original_protocol);
        let err_notice = app
            .status_state
            .notice
            .as_ref()
            .expect("oversized import must emit error notice");
        assert_eq!(err_notice.severity, NoticeSeverity::Error);
        assert!(err_notice.message.contains("超出最大限制"));
        let after_oversized = match load_settings(&isolated_settings_path) {
            SettingsLoadOutcome::Loaded(s) => s,
            other => panic!("expected persisted settings after oversized import, got {other:?}"),
        };
        assert_eq!(after_oversized.protocol_kind, original_protocol);
        assert_eq!(after_oversized.active_template, original_template);

        // 3. Valid export + import roundtrip updates state AND persists protocol/template to isolated settings
        let mut imported_tpl = ProtocolTemplate::generic_binary_example();
        imported_tpl.name = "场景持久化验证模板".to_string();
        imported_tpl.header = vec![0x5A, 0xA5];
        let mut custom_scenario = app
            .simulator_state
            .to_scenario(ProtocolKind::CustomTemplate, &imported_tpl);
        custom_scenario.name = "导入持久场景".to_string();
        custom_scenario.prng_seed = 9001;
        custom_scenario.interval_ms = 120;
        let export_path = temp_dir.join("valid_roundtrip.bcsim.json");
        std::fs::write(
            &export_path,
            custom_scenario
                .to_json_pretty()
                .expect("serialize custom scenario"),
        )
        .expect("write custom scenario");

        app.handle_simulator_actions(&ctx, vec![SimulatorAction::ImportScenario(export_path)]);
        assert_eq!(app.simulator_state.prng_seed, 9001);
        assert_eq!(app.simulator_state.interval_ms, 120);
        assert_eq!(app.active_template, imported_tpl);
        assert_eq!(app.protocol_kind, ProtocolKind::CustomTemplate);
        assert_eq!(
            app.status_state.notice.as_ref().map(|n| n.severity),
            Some(NoticeSeverity::Info)
        );
        let persisted_after_custom = match load_settings(&isolated_settings_path) {
            SettingsLoadOutcome::Loaded(s) => s,
            other => panic!("expected persisted settings after valid import, got {other:?}"),
        };
        assert_eq!(
            persisted_after_custom.protocol_kind,
            ProtocolKind::CustomTemplate
        );
        assert_eq!(persisted_after_custom.active_template, imported_tpl);

        // Also import a FireWater scenario and verify persisted protocol_kind updates to FireWater
        let fw_scenario = app
            .simulator_state
            .to_scenario(ProtocolKind::FireWater, &imported_tpl);
        let fw_path = temp_dir.join("fw_persist.bcsim.json");
        std::fs::write(
            &fw_path,
            fw_scenario.to_json_pretty().expect("serialize fw scenario"),
        )
        .expect("write fw scenario");
        app.handle_simulator_actions(&ctx, vec![SimulatorAction::ImportScenario(fw_path)]);
        assert_eq!(app.protocol_kind, ProtocolKind::FireWater);
        let persisted_after_fw = match load_settings(&isolated_settings_path) {
            SettingsLoadOutcome::Loaded(s) => s,
            other => panic!("expected persisted settings after fw import, got {other:?}"),
        };
        assert_eq!(persisted_after_fw.protocol_kind, ProtocolKind::FireWater);

        app.stop_simulator_session();
        drop(app);
        std::fs::remove_dir_all(&temp_dir).expect("clean up temp scenario dir");
    }

    #[test]
    fn test_simulator_edit_next_sequence_while_active_survives_poll_and_governs_next_frame() {
        use crate::ui::simulator_panel::{
            SimMatchModeDraft, SimReplyKindDraft, SimResponderRuleDraft,
        };

        let ctx = egui::Context::default();
        let mut app =
            BaudCraftApp::from_loaded_settings(AppSettings::default(), None, None, None, 0);
        app.switch_transport_mode(&ctx, AppTransportMode::Simulator);
        assert_eq!(app.protocol_kind, ProtocolKind::CustomTemplate);

        // User edits next_sequence to 77 while simulator is active (idle, not streaming)
        app.handle_simulator_actions(&ctx, vec![SimulatorAction::SetNextSequence(77)]);
        // Polling active session events MUST NOT clobber next_sequence back to 0!
        app.poll_active_session_events();
        assert_eq!(
            app.simulator_state.next_sequence, 77,
            "manual next_sequence edit while active must survive poll_active_session_events"
        );
        assert_eq!(app.sim_shared_seq.load(Ordering::Acquire), 77);

        // Single-frame inject must encode seq=77 and advance to 78
        app.handle_simulator_actions(&ctx, vec![SimulatorAction::InjectCurrentFrame]);
        let d1 = Instant::now() + Duration::from_secs(2);
        while app.frame_history.is_empty() && Instant::now() < d1 {
            app.poll_active_session_events();
            thread::sleep(Duration::from_millis(5));
        }
        let first = app
            .frame_history
            .iter()
            .next()
            .expect("injected frame must decode");
        assert_eq!(first.seq, Some(77));
        assert_eq!(app.simulator_state.next_sequence, 78);

        // Manual edit to 120 must also govern the next CurrentTemplateFrame responder reply
        app.simulator_state.responder_rules = vec![SimResponderRuleDraft {
            id: "seq-check".to_string(),
            name: "SeqCheck".to_string(),
            enabled: true,
            match_mode: SimMatchModeDraft::HexPrefix,
            pattern: "01 03".to_string(),
            delay_ms: 0,
            reply_kind: SimReplyKindDraft::CurrentTemplateFrame,
            reply_payload: String::new(),
        }];
        app.handle_simulator_actions(
            &ctx,
            vec![
                SimulatorAction::SetNextSequence(120),
                SimulatorAction::SyncResponderRules,
            ],
        );
        app.poll_active_session_events();
        assert_eq!(app.simulator_state.next_sequence, 120);

        app.handle_send_actions(vec![SendAction::SendOnce {
            payload: vec![0x01, 0x03, 0x00, 0x01],
            raw_input: "01 03 00 01".to_string(),
            mode: SendMode::Hex,
        }]);
        let d2 = Instant::now() + Duration::from_secs(2);
        while app.frame_history.len() < 2 && Instant::now() < d2 {
            app.poll_active_session_events();
            thread::sleep(Duration::from_millis(5));
        }
        let second = app
            .frame_history
            .iter()
            .nth(1)
            .expect("responder template reply must decode");
        assert_eq!(
            second.seq,
            Some(120),
            "CurrentTemplateFrame responder reply must use updated manual sequence 120"
        );
        assert_eq!(app.simulator_state.next_sequence, 121);

        app.stop_simulator_session();
    }

    #[test]
    fn test_protocol_or_template_hot_swap_cancels_pending_delayed_responder_reply() {
        use crate::ui::simulator_panel::{
            SimMatchModeDraft, SimReplyKindDraft, SimResponderRuleDraft,
        };

        let ctx = egui::Context::default();
        let mut app =
            BaudCraftApp::from_loaded_settings(AppSettings::default(), None, None, None, 0);
        app.switch_transport_mode(&ctx, AppTransportMode::Simulator);
        assert_eq!(app.protocol_kind, ProtocolKind::CustomTemplate);

        // --- Part A: Protocol hot-swap cancels pending delayed responder reply & stale one-shot ---
        app.simulator_state.responder_rules = vec![SimResponderRuleDraft {
            id: "delayed-fw".to_string(),
            name: "DelayedCsv".to_string(),
            enabled: true,
            match_mode: SimMatchModeDraft::TextExact,
            pattern: "PING".to_string(),
            delay_ms: 140,
            reply_kind: SimReplyKindDraft::StaticText,
            reply_payload: r"12.5,34.5\n".to_string(),
        }];
        app.handle_simulator_actions(
            &ctx,
            vec![
                SimulatorAction::SyncResponderRules,
                SimulatorAction::TriggerOneShotFault(SimOneShotFault::CorruptChecksum),
            ],
        );

        // Queue a 140ms delayed reply from CustomTemplate session
        app.handle_send_actions(vec![SendAction::SendOnce {
            payload: b"PING\r\n".to_vec(),
            raw_input: "PING".to_string(),
            mode: SendMode::Ascii,
        }]);
        // Give writer thread time to process PING and enqueue the delayed reply
        thread::sleep(Duration::from_millis(25));

        // Hot-swap protocol to FireWater BEFORE the 140ms delay elapses
        app.apply_protocol_selection(ProtocolKind::FireWater);
        assert_eq!(app.protocol_kind, ProtocolKind::FireWater);
        assert!(
            app.sim_pending_one_shot
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_none(),
            "protocol hot-swap must clear stale sim_pending_one_shot"
        );

        // Wait well past 140ms while polling -> ZERO stale bytes may leak into FireWater codec
        let wait_a = Instant::now() + Duration::from_millis(220);
        while Instant::now() < wait_a {
            app.poll_active_session_events();
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            app.waveform_store.is_empty(),
            "delayed reply from prior protocol must be purged on protocol hot-swap"
        );
        assert_eq!(
            app.simulator_panel_view().responder_hits,
            0,
            "cancelled delayed reply must not deliver any hit"
        );

        // --- Part B: Template hot-swap cancels pending delayed CurrentTemplateFrame reply ---
        app.apply_protocol_selection(ProtocolKind::CustomTemplate);
        app.simulator_state.responder_rules = vec![SimResponderRuleDraft {
            id: "delayed-tpl".to_string(),
            name: "DelayedTemplate".to_string(),
            enabled: true,
            match_mode: SimMatchModeDraft::HexPrefix,
            pattern: "01 03".to_string(),
            delay_ms: 140,
            reply_kind: SimReplyKindDraft::CurrentTemplateFrame,
            reply_payload: String::new(),
        }];
        app.handle_simulator_actions(
            &ctx,
            vec![
                SimulatorAction::SyncResponderRules,
                SimulatorAction::TriggerOneShotFault(SimOneShotFault::DuplicateFrame),
            ],
        );

        app.handle_send_actions(vec![SendAction::SendOnce {
            payload: vec![0x01, 0x03, 0x00, 0x00],
            raw_input: "01 03 00 00".to_string(),
            mode: SendMode::Hex,
        }]);
        thread::sleep(Duration::from_millis(25));

        let mut next_tpl = ProtocolTemplate::generic_binary_example();
        next_tpl.name = "热切换新模板".to_string();
        next_tpl.header = vec![0x5A, 0xA5];
        app.apply_custom_template(next_tpl);
        assert!(
            app.sim_pending_one_shot
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_none(),
            "template hot-swap must clear stale sim_pending_one_shot"
        );

        let wait_b = Instant::now() + Duration::from_millis(220);
        while Instant::now() < wait_b {
            app.poll_active_session_events();
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            app.frame_history.is_empty() && app.waveform_store.is_empty(),
            "delayed reply from prior template must be purged on template hot-swap"
        );
        assert_eq!(app.simulator_panel_view().responder_hits, 0);

        app.stop_simulator_session();
    }

    #[test]
    fn test_mcu_reset_device_timestamp_rollback_continues_monotonically_without_vertical_wall() {
        use crate::ui::oscilloscope_panel::resolve_highlight_target;

        let (parts, _harness) = MockTransport::new_pair();
        let session = SessionEngine::spawn_default(parts);
        let mut app = new_headless_app_with_session(session);
        app.protocol_kind = ProtocolKind::CustomTemplate;

        let host_base_ns: u64 = 1_750_000_000_000_000_000;
        let make_dev_frame = |raw_id: u64, dev_ms: u64, host_offset_ms: u64, seq: u64, val: f64| {
            DecodedFrameRecord {
                frame_id: raw_id,
                host_rx_ns: host_base_ns + host_offset_ms * 1_000_000,
                device_ts_ns: Some(dev_ms * 1_000_000),
                time_source: TimeSource::DeviceSample,
                seq: Some(seq),
                seq_modulus: Some(256),
                node_id: Some("0x01".to_string()),
                msg_type: Some("SAMPLE".to_string()),
                checksum_ok: Some(true),
                checksum_detail: "CRC OK".to_string(),
                raw_bytes: vec![0xAA, 0x55, seq as u8],
                header_len: 2,
                checksum_len: 1,
                fields: Vec::new(),
                plot_channel_names: vec!["温度 (°C)".to_string()],
                plot_values: vec![val],
            }
        };

        // Pre-reset plotted frames (0ms -> 30_000ms) with an intermediate pre-reset non-plotted
        // DeviceSample control frame at 10_000ms, followed by Reset #1 (100ms..300ms -> 5_000ms)
        // and Reset #2 (50ms -> 150ms).
        let mut pre_reset_ctrl = make_dev_frame(2, 10_000, 10_000, 2, 0.0);
        pre_reset_ctrl.msg_type = Some("CTRL_INFO".to_string());
        pre_reset_ctrl.plot_channel_names.clear();
        pre_reset_ctrl.plot_values.clear();

        let frames = [
            make_dev_frame(1, 0, 0, 1, 25.0),
            pre_reset_ctrl,
            make_dev_frame(3, 30_000, 30_000, 3, 26.0),
            make_dev_frame(1, 100, 30_250, 0, 24.0), // MCU reset #1 rollback!
            make_dev_frame(2, 200, 30_350, 1, 24.5),
            make_dev_frame(3, 300, 30_450, 2, 25.2),
            make_dev_frame(4, 5_000, 35_150, 3, 25.8),
            make_dev_frame(1, 50, 35_400, 0, 23.1), // MCU reset #2 rollback!
            make_dev_frame(2, 150, 35_500, 1, 23.9),
        ];

        for rec in frames {
            apply_decoded_event(
                DecodedEvent::StructuredFrame(Box::new(rec)),
                app.protocol_kind,
                &mut app.waveform_origin_ns,
                &mut app.waveform_origin_time_source,
                &mut app.waveform_host_origin_ns,
                &mut app.waveform_device_last_raw_ns,
                &mut app.waveform_device_offset_ns,
                &mut app.waveform_last_synced_anchor,
                &mut app.next_app_frame_id,
                &mut app.last_waveform_protocol,
                &mut app.waveform_store,
                &mut app.frame_history,
                &mut app.oscilloscope_state,
                &mut app.status_state,
            );
        }

        // Extract all finite plotted points on channel 0 across [0.0, 50.0]
        let mut pts = Vec::new();
        app.waveform_store
            .downsample_minmax(0, 0.0, 50.0, 64, &mut pts);
        let finite_pts: Vec<[f64; 2]> = pts
            .into_iter()
            .filter(|p| p[0].is_finite() && p[1].is_finite())
            .collect();
        assert_eq!(
            finite_pts.len(),
            8,
            "all 8 plotted samples must be retained"
        );

        let expected_times = [0.0, 30.0, 30.25, 30.35, 30.45, 35.15, 35.40, 35.50];
        for (idx, (&pt, &exp_t)) in finite_pts.iter().zip(expected_times.iter()).enumerate() {
            assert!(
                (pt[0] - exp_t).abs() < 1e-9,
                "plotted sample #{idx}: expected {exp_t}s, got {:?}",
                pt
            );
            if idx > 0 {
                assert!(
                    pt[0] > finite_pts[idx - 1][0],
                    "sample #{idx} must advance strictly monotonically across double MCU reset"
                );
            }
        }

        // Selecting the pre-reset non-plotted DeviceSample control frame (#2, dev=10s, host=+10s)
        // AFTER double MCU reset must highlight near ~10.0s via synced host anchor (NEVER ~45s!).
        let pre_ctrl_frame = app
            .frame_history
            .iter()
            .nth(1)
            .expect("pre-reset control frame");
        assert_eq!(pre_ctrl_frame.frame_id, 2);
        app.selected_frame_id = Some(pre_ctrl_frame.frame_id);
        let hl_pre_ctrl = app
            .highlighted_frame()
            .expect("pre-reset non-plotted DeviceSample frame must highlight");
        assert_eq!(hl_pre_ctrl.frame_id, 2);
        assert!(
            (hl_pre_ctrl.time_s - 10.0).abs() < 1e-6,
            "pre-reset non-plotted DeviceSample frame must anchor near 10.0s after resets, got {}",
            hl_pre_ctrl.time_s
        );

        // Clicking final post-double-reset frame (#9) highlights its exact plotted 35.50s X coordinate!
        let last_frame = app.frame_history.iter().last().expect("9th frame");
        assert_eq!(last_frame.frame_id, 9);
        app.selected_frame_id = Some(last_frame.frame_id);
        let hl = app
            .highlighted_frame()
            .expect("post-reset frame must produce HighlightedFrame");
        assert_eq!(hl.frame_id, 9);
        assert!(
            hl.time_s > 35.0 && (hl.time_s - 35.50).abs() < 1e-9,
            "highlighted_frame must use exact plotted time 35.50s, got {}",
            hl.time_s
        );

        let palette = ThemePalette::for_mode(ThemeMode::Light);
        let resolved = resolve_highlight_target(
            &app.oscilloscope_state,
            &app.waveform_store,
            app.waveform_store.channel_count(),
            hl,
            &palette,
        );
        assert_eq!(resolved.marker_channel, Some(0));
        let (_, [pt]) = resolved.marker.expect("marker dot must resolve on ch 0");
        assert!((pt.x - 35.50).abs() < 1e-9);
        assert!((pt.y - 23.9).abs() < 1e-9);
    }

    #[test]
    fn test_conditional_mixed_time_source_and_non_plotted_ack_do_not_wipe_or_false_gap() {
        use crate::ui::oscilloscope_panel::resolve_highlight_target;

        let (parts, _harness) = MockTransport::new_pair();
        let session = SessionEngine::spawn_default(parts);
        let mut app = new_headless_app_with_session(session);
        app.protocol_kind = ProtocolKind::CustomTemplate;

        let host_base_ns: u64 = 1_750_000_000_000_000_000;
        let ch_names = vec![
            "温度 (°C)".to_string(),
            "湿度 (%RH)".to_string(),
            "电池电压 (V)".to_string(),
        ];

        // Frame #1: DeviceSample [Temp, Humi, NaN] (seq = 10)
        let frame_a = DecodedFrameRecord {
            frame_id: 1,
            host_rx_ns: host_base_ns,
            device_ts_ns: Some(5_000_000_000),
            time_source: TimeSource::DeviceSample,
            seq: Some(10),
            seq_modulus: Some(256),
            node_id: Some("0x01".to_string()),
            msg_type: Some("ENV".to_string()),
            checksum_ok: Some(true),
            checksum_detail: "CRC OK".to_string(),
            raw_bytes: vec![0xAA, 0x55, 0x01],
            header_len: 2,
            checksum_len: 1,
            fields: Vec::new(),
            plot_channel_names: ch_names.clone(),
            plot_values: vec![24.5, 60.0, f64::NAN],
        };

        // Frame #2: Valid ACK control frame with empty plot_values (seq = 11)
        let frame_ack = DecodedFrameRecord {
            frame_id: 2,
            host_rx_ns: host_base_ns + 100_000_000,
            device_ts_ns: None,
            time_source: TimeSource::HostRx,
            seq: Some(11),
            seq_modulus: Some(256),
            node_id: Some("0x01".to_string()),
            msg_type: Some("ACK".to_string()),
            checksum_ok: Some(true),
            checksum_detail: "CRC OK".to_string(),
            raw_bytes: vec![0xAA, 0x55, 0x02],
            header_len: 2,
            checksum_len: 1,
            fields: Vec::new(),
            plot_channel_names: Vec::new(),
            plot_values: Vec::new(),
        };

        // Frame #3: Conditional Frame B (HostRx, no device_ts) [NaN, NaN, Batt] (seq = 12)
        let frame_b = DecodedFrameRecord {
            frame_id: 3,
            host_rx_ns: host_base_ns + 250_000_000,
            device_ts_ns: None,
            time_source: TimeSource::HostRx,
            seq: Some(12),
            seq_modulus: Some(256),
            node_id: Some("0x01".to_string()),
            msg_type: Some("BATT".to_string()),
            checksum_ok: Some(true),
            checksum_detail: "CRC OK".to_string(),
            raw_bytes: vec![0xAA, 0x55, 0x03],
            header_len: 2,
            checksum_len: 1,
            fields: Vec::new(),
            plot_channel_names: ch_names,
            plot_values: vec![f64::NAN, f64::NAN, 3.72],
        };

        for rec in [frame_a, frame_ack, frame_b] {
            apply_decoded_event(
                DecodedEvent::StructuredFrame(Box::new(rec)),
                app.protocol_kind,
                &mut app.waveform_origin_ns,
                &mut app.waveform_origin_time_source,
                &mut app.waveform_host_origin_ns,
                &mut app.waveform_device_last_raw_ns,
                &mut app.waveform_device_offset_ns,
                &mut app.waveform_last_synced_anchor,
                &mut app.next_app_frame_id,
                &mut app.last_waveform_protocol,
                &mut app.waveform_store,
                &mut app.frame_history,
                &mut app.oscilloscope_state,
                &mut app.status_state,
            );
        }

        // ZERO phantom gaps from ACK control frame, and WaveformStore NOT wiped by HostRx Frame B
        assert!(
            app.waveform_store.gaps().is_empty(),
            "valid non-plotted ACK must not cause phantom frame-loss gaps: {:?}",
            app.waveform_store.gaps()
        );
        assert_eq!(app.waveform_store.total_missing_frames(), 0);
        assert_eq!(app.waveform_store.len(), 2);
        assert_eq!(app.waveform_store.channel_count(), 3);
        assert_eq!(
            app.waveform_origin_time_source,
            Some(TimeSource::DeviceSample)
        );

        // All 3 sparse slots retain their latest finite values
        assert_eq!(app.waveform_store.latest_value(0), Some(24.5));
        assert_eq!(app.waveform_store.latest_value(1), Some(60.0));
        assert_eq!(app.waveform_store.latest_value(2), Some(3.72));

        // Clicking Frame #3 (sparse [NaN, NaN, 3.72]) while primary_channel == 0 MUST resolve target dot on ch 2!
        app.oscilloscope_state.primary_channel = 0;
        let frame_b_id = app.frame_history.iter().nth(2).expect("Frame #3").frame_id;
        assert_eq!(frame_b_id, 3);
        app.selected_frame_id = Some(frame_b_id);

        let hl = app
            .highlighted_frame()
            .expect("Frame #3 highlight must resolve");
        assert_eq!(hl.frame_id, frame_b_id);
        assert!(
            (hl.time_s - 0.25).abs() < 1e-9,
            "Frame #3 must interpolate onto active DeviceSample timeline at 0.25s, got {}",
            hl.time_s
        );

        let palette = ThemePalette::for_mode(ThemeMode::Dark);
        let resolved = resolve_highlight_target(
            &app.oscilloscope_state,
            &app.waveform_store,
            app.waveform_store.channel_count(),
            hl,
            &palette,
        );
        assert_eq!(
            resolved.marker_channel,
            Some(2),
            "sparse Frame #3 must resolve highlight target dot onto channel 2 (Batt)"
        );
        let (_, [pt]) = resolved
            .marker
            .expect("marker dot must be present on channel 2");
        assert!((pt.x - 0.25).abs() < 1e-9);
        assert!((pt.y - 3.72).abs() < 1e-9);
    }

    #[test]
    fn test_reconnect_and_raw_roundtrip_maintain_monotonic_frame_ids_without_collision() {
        let tpl = ProtocolTemplate::generic_binary_example();
        let make_wire = |seq: u64, ch1: f64| -> Vec<u8> {
            encode_template_frame(
                &tpl,
                &TemplateEncodeInput {
                    field_values: vec![
                        ("节点地址".to_string(), 1.0),
                        ("通道 1".to_string(), ch1),
                        ("通道 2".to_string(), 55.0),
                    ],
                    seq: Some(seq),
                    device_ts_ms: Some(seq * 100),
                    ..TemplateEncodeInput::default()
                },
            )
            .expect("encode wire frame")
            .wire_bytes
        };

        let (parts1, harness1) = MockTransport::new_pair();
        let session1 = SessionEngine::spawn_default(parts1);
        let mut app = new_headless_app_with_session(session1);
        app.apply_protocol_selection(ProtocolKind::CustomTemplate);

        // 1. Feed 2 frames on initial CustomTemplate codec (codec internal IDs 1, 2)
        harness1.inject_rx(&make_wire(1, 21.0));
        harness1.inject_rx(&make_wire(2, 22.0));
        let d1 = Instant::now() + Duration::from_secs(2);
        while app.frame_history.len() < 2 && Instant::now() < d1 {
            app.poll_active_session_events();
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(app.frame_history.len(), 2);

        // 2. Roundtrip CustomTemplate -> Raw -> CustomTemplate (spawns a brand-new TemplateCodec
        //    starting at internal frame_id = 1, while preserving WaveformStore & FrameHistoryStore!)
        app.apply_protocol_selection(ProtocolKind::Raw);
        app.apply_protocol_selection(ProtocolKind::CustomTemplate);
        assert_eq!(
            app.frame_history.len(),
            2,
            "CustomTemplate -> Raw -> CustomTemplate must preserve prior frame history"
        );

        harness1.inject_rx(&make_wire(3, 23.0));
        harness1.inject_rx(&make_wire(4, 24.0));
        let d2 = Instant::now() + Duration::from_secs(2);
        while app.frame_history.len() < 4 && Instant::now() < d2 {
            app.poll_active_session_events();
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(app.frame_history.len(), 4);

        // 3. Simulate serial reconnect: replace session with a brand-new SessionEngine + fresh
        //    TemplateCodec (internal counter back at 1!) without clearing frame_history
        app.shutdown_active_session();
        let (parts2, harness2) = MockTransport::new_pair();
        let session2 = SessionEngine::spawn_default(parts2);
        let fresh_codec = app
            .build_codec_for(ProtocolKind::CustomTemplate)
            .expect("build fresh template codec");
        session2
            .set_codec(ProtocolKind::CustomTemplate, fresh_codec)
            .expect("install fresh codec on reconnected session");
        app.session = Some(session2);
        app.transport_state = TransportState::Connected;

        harness2.inject_rx(&make_wire(5, 25.0));
        let d3 = Instant::now() + Duration::from_secs(2);
        while app.frame_history.len() < 5 && Instant::now() < d3 {
            app.poll_active_session_events();
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(app.frame_history.len(), 5);

        // All 5 frames MUST have strictly monotonic app-level IDs [1, 2, 3, 4, 5] with zero collision
        let ids: Vec<u64> = app.frame_history.iter().map(|f| f.frame_id).collect();
        assert_eq!(ids, vec![1, 2, 3, 4, 5]);
        assert_eq!(
            app.frame_history.find_by_frame_id(3).and_then(|f| f.seq),
            Some(3)
        );
        assert_eq!(
            app.frame_history.find_by_frame_id(4).and_then(|f| f.seq),
            Some(4)
        );
        assert_eq!(
            app.frame_history.find_by_frame_id(5).and_then(|f| f.seq),
            Some(5)
        );
    }
}
