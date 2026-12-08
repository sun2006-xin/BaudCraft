//! Top-level BaudCraft workbench controller: `egui_dock` layout, multi-viewport repaint wakeup,
//! non-blocking serial open/reconnect lifecycle, per-frame 4ms RX drain, and global shortcut guard.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use baudcraft_core::{SerialConfig, TerminalBuffer, TransportError, TransportState};
use baudcraft_transports::{
    RepaintHook, SessionEngine, SessionStatsSnapshot, TransportParts, enumerate_serial_ports,
    open_serial_transport,
};
use egui::{ViewportBuilder, ViewportId};
use egui_dock::{DockArea, DockState, NodeIndex, TabViewer};

use crate::theme;
use crate::ui::send_panel::{
    MAX_SEND_HISTORY, SendAction, SendPanelState, record_history, render_send_panel,
};
use crate::ui::status_bar::{
    DiskLogFormat, StatusBarAction, StatusBarState, StatusNotice, StatusSnapshot, render_status_bar,
};
use crate::ui::terminal_panel::{TerminalAction, TerminalPanelState, render_terminal_panel};
use crate::ui::toolbar::{ToolbarAction, ToolbarState, render_toolbar};

/// Maximum per-frame time budget spent draining queued RX chunks into [`TerminalBuffer`].
pub const FRAME_RX_DRAIN_BUDGET: Duration = Duration::from_millis(4);

/// Dockable workbench panel identifiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DockTab {
    Terminal,
    SendControl,
}

impl DockTab {
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::Terminal => "收发终端",
            Self::SendControl => "发送控制",
        }
    }

    #[must_use]
    pub fn secondary_viewport_id(self) -> ViewportId {
        match self {
            Self::Terminal => ViewportId::from_hash_of("baudcraft_detached_terminal_viewport"),
            Self::SendControl => ViewportId::from_hash_of("baudcraft_detached_send_viewport"),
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

/// Main `eframe::App` state for the M1 BaudCraft Serial Workbench.
pub struct BaudCraftApp {
    config: SerialConfig,
    transport_state: TransportState,
    session: Option<SessionEngine>,
    pending_open: Option<PendingOpen>,
    next_open_attempt_id: u64,
    terminal_buffer: TerminalBuffer,
    toolbar_state: ToolbarState,
    terminal_state: TerminalPanelState,
    send_state: SendPanelState,
    status_state: StatusBarState,
    cached_stats: SessionStatsSnapshot,
    cached_log_dropped: u64,
    cached_log_errors: u64,
    cached_is_logging: bool,
    cached_periodic_running: bool,
    dock_state: DockState<DockTab>,
    detached_tabs: HashSet<DockTab>,
    active_viewports: ViewportRegistry,
}

impl BaudCraftApp {
    /// Creates the workbench app, installs Windows CJK fallback fonts and industrial dark theme,
    /// and performs initial serial port discovery.
    #[must_use]
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        theme::install_from_creation_context(cc);

        let mut app = Self {
            config: SerialConfig::default(),
            transport_state: TransportState::Disconnected,
            session: None,
            pending_open: None,
            next_open_attempt_id: 1,
            terminal_buffer: TerminalBuffer::default(),
            toolbar_state: ToolbarState::default(),
            terminal_state: TerminalPanelState::default(),
            send_state: SendPanelState::default(),
            status_state: StatusBarState::default(),
            cached_stats: SessionStatsSnapshot::default(),
            cached_log_dropped: 0,
            cached_log_errors: 0,
            cached_is_logging: false,
            cached_periodic_running: false,
            dock_state: build_default_dock_state(),
            detached_tabs: HashSet::new(),
            active_viewports: ViewportRegistry::new(),
        };

        app.refresh_ports();
        app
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
            Ok(ports) => {
                if let Some(migration_msg) = self
                    .toolbar_state
                    .apply_discovered_ports(ports, &mut self.config)
                {
                    self.status_state.notice = Some(StatusNotice::info(migration_msg));
                }
            }
            Err(err) => {
                self.status_state.notice =
                    Some(StatusNotice::error(format!("刷新串口列表失败: {err}")));
            }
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
        self.pending_open = None;
        self.shutdown_active_session();
        self.refresh_ports();
        if self.config.port_name.trim().is_empty() {
            self.transport_state = TransportState::Error(TransportError::PortNotFound);
            self.status_state.notice = Some(StatusNotice::error(
                "一键重连失败：未检测到原设备或可用串口，请检查线缆后重试",
            ));
            return;
        }
        self.initiate_connect(ctx);
    }

    fn shutdown_active_session(&mut self) {
        if let Some(session) = self.session.take() {
            session.shutdown_and_flush();
        }
        self.cached_is_logging = false;
        self.cached_periodic_running = false;
    }

    fn poll_session(&mut self, ctx: &egui::Context) {
        // 1. Poll asynchronous port-open completion
        if let Some(pending) = self.pending_open.as_ref() {
            let attempt_id = pending.attempt_id;
            match pending.rx.try_recv() {
                Ok(Ok((opened_cfg, parts))) => {
                    self.pending_open = None;
                    let session = SessionEngine::spawn_default(parts);
                    session.set_repaint_hook(Some(self.build_repaint_hook(ctx)));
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
                    self.status_state.notice = Some(StatusNotice::info(format!(
                        "串口 {} 已打开 ({} bps)",
                        self.config.port_name, self.config.baud_rate
                    )));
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

        // 2. Drain control-plane state transitions and bounded-budget RX chunks
        let mut needs_immediate_repaint = false;
        let mut active_traffic = false;

        if let Some(ref session) = self.session {
            while let Some(state) = session.try_recv_state() {
                match state {
                    TransportState::Connected => {
                        self.transport_state = TransportState::Connected;
                    }
                    TransportState::Connecting => {
                        self.transport_state = TransportState::Connecting;
                    }
                    TransportState::Disconnected => {
                        if !matches!(self.transport_state, TransportState::Error(_)) {
                            self.transport_state = TransportState::Disconnected;
                        }
                    }
                    TransportState::Error(err) => {
                        self.status_state.notice = Some(StatusNotice::error(err.to_string()));
                        // Distinguish fatal transport errors from non-fatal disk logger I/O errors
                        if is_disk_logger_error(&err) {
                            self.cached_is_logging = session.is_logging();
                        } else {
                            session.stop_periodic_tx();
                            self.transport_state = TransportState::Error(err);
                        }
                    }
                }
                needs_immediate_repaint = true;
            }

            let drained = session.drain_rx_with_budget(FRAME_RX_DRAIN_BUDGET, |chunk| {
                self.terminal_buffer.push_chunk(&chunk);
            });
            if drained > 0 || session.has_pending_rx() {
                needs_immediate_repaint = true;
            }

            self.cached_stats = session.stats();
            self.cached_log_dropped = session.log_dropped();
            self.cached_log_errors = session.log_errors();
            self.cached_is_logging = session.is_logging();
            self.cached_periodic_running = session.is_periodic_tx_running();
            active_traffic = self.cached_stats.rx_bps > 0.0 || self.cached_stats.tx_bps > 0.0;
        }

        if needs_immediate_repaint {
            self.request_repaint_all_viewports(ctx);
        } else if active_traffic {
            // Smoothly decay 1-second sliding throughput window back to 0 B/s after burst ends
            ctx.request_repaint_after(Duration::from_millis(250));
        }
    }

    fn handle_toolbar_actions(&mut self, ctx: &egui::Context, actions: Vec<ToolbarAction>) {
        for action in actions {
            match action {
                ToolbarAction::RefreshPorts => self.refresh_ports(),
                ToolbarAction::Connect => self.initiate_connect(ctx),
                ToolbarAction::Disconnect => self.disconnect(),
                ToolbarAction::SetDtr(level) => {
                    if let Some(ref session) = self.session {
                        match session.control().set_dtr(level) {
                            Ok(()) => {
                                self.toolbar_state.dtr_active = level;
                                self.config.initial_dtr = level;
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
                            }
                            Err(err) => {
                                self.status_state.notice = Some(StatusNotice::error(format!(
                                    "在线切换波特率至 {baud} bps 失败: {err}"
                                )));
                            }
                        }
                    }
                }
                ToolbarAction::ResetLayout => {
                    self.reset_dock_layout();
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

    fn handle_send_actions(&mut self, actions: Vec<SendAction>) {
        for action in actions {
            match action {
                SendAction::SendOnce { payload, raw_input } => {
                    if let Some(ref session) = self.session {
                        if session.send_bytes(payload) {
                            record_history(
                                &mut self.send_state.history,
                                &raw_input,
                                MAX_SEND_HISTORY,
                            );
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
                } => {
                    if let Some(ref session) = self.session {
                        match session.start_periodic_tx(Duration::from_millis(interval_ms), payload)
                        {
                            Ok(_gen) => {
                                record_history(
                                    &mut self.send_state.history,
                                    &raw_input,
                                    MAX_SEND_HISTORY,
                                );
                                self.cached_periodic_running = true;
                                self.status_state.notice = Some(StatusNotice::info(format!(
                                    "已启动定时发送 (周期 {interval_ms} ms)"
                                )));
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
        self.dock_state = build_default_dock_state();
    }

    fn handle_global_shortcuts(&mut self, ctx: &egui::Context) {
        // Strictly guard all global shortcuts when any input widget owns keyboard focus.
        if ctx.egui_wants_keyboard_input() {
            return;
        }

        let (clear_pressed, refresh_pressed) = ctx.input(|i| {
            let clear = i.modifiers.command && i.key_pressed(egui::Key::L);
            let refresh = i.key_pressed(egui::Key::F5);
            (clear, refresh)
        });

        if clear_pressed {
            self.terminal_buffer.clear();
            self.terminal_state.selection.clear();
        }
        if refresh_pressed && !matches!(self.transport_state, TransportState::Connecting) {
            self.refresh_ports();
        }
    }

    fn render_detached_viewports(&mut self, ctx: &egui::Context) {
        let detached: Vec<DockTab> = self.detached_tabs.iter().copied().collect();
        let mut reattach = Vec::new();
        let mut terminal_actions = Vec::new();
        let mut send_actions = Vec::new();

        for tab in detached {
            let viewport_id = tab.secondary_viewport_id();
            self.active_viewports.register(viewport_id);

            let default_size = match tab {
                DockTab::Terminal => [960.0, 540.0],
                DockTab::SendControl => [640.0, 260.0],
            };
            let builder = ViewportBuilder::default()
                .with_title(format!("BaudCraft — {}", tab.title()))
                .with_inner_size(default_size);

            ctx.show_viewport_immediate(viewport_id, builder, |ui, _class| {
                let close_requested = ui.ctx().input(|i| i.viewport().close_requested());
                egui::CentralPanel::default().show(ui, |ui| match tab {
                    DockTab::Terminal => {
                        terminal_actions.extend(render_terminal_panel(
                            ui,
                            &mut self.terminal_state,
                            &mut self.terminal_buffer,
                            &self.transport_state,
                            self.toolbar_state.ports.len(),
                        ));
                    }
                    DockTab::SendControl => {
                        send_actions.extend(render_send_panel(
                            ui,
                            &mut self.send_state,
                            &self.transport_state,
                            self.cached_periodic_running,
                        ));
                    }
                });
                if close_requested {
                    reattach.push(tab);
                }
            });
        }

        for tab in reattach {
            self.detached_tabs.remove(&tab);
            self.active_viewports
                .unregister(tab.secondary_viewport_id());
        }
        self.handle_terminal_actions(terminal_actions);
        self.handle_send_actions(send_actions);
    }
}

impl Drop for BaudCraftApp {
    fn drop(&mut self) {
        self.shutdown_active_session();
    }
}

impl eframe::App for BaudCraftApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.active_viewports.register(ctx.viewport_id());
        self.poll_session(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.active_viewports.register(ctx.viewport_id());
        self.handle_global_shortcuts(&ctx);

        // 1. Top serial parameter toolbar
        let toolbar_actions = egui::Panel::top("baudcraft_top_toolbar")
            .frame(
                egui::Frame::side_top_panel(ui.style())
                    .fill(theme::BG_PANEL)
                    .inner_margin(egui::Margin::same(theme::GRID_UNIT as i8)),
            )
            .show(ui, |ui| {
                render_toolbar(
                    ui,
                    &mut self.toolbar_state,
                    &mut self.config,
                    &self.transport_state,
                )
            })
            .inner;
        self.handle_toolbar_actions(&ctx, toolbar_actions);

        // 2. Bottom telemetry & disk logging status bar
        let status_actions = egui::Panel::bottom("baudcraft_bottom_status")
            .frame(
                egui::Frame::side_top_panel(ui.style())
                    .fill(theme::BG_PANEL)
                    .inner_margin(egui::Margin::same(theme::GRID_UNIT as i8)),
            )
            .show(ui, |ui| {
                let snapshot = StatusSnapshot {
                    transport_state: &self.transport_state,
                    config: &self.config,
                    available_port_count: self.toolbar_state.ports.len(),
                    stats: self.cached_stats,
                    log_dropped: self.cached_log_dropped,
                    log_errors: self.cached_log_errors,
                    is_logging: self.cached_is_logging,
                    has_session: self.session.is_some(),
                };
                render_status_bar(ui, &mut self.status_state, &snapshot)
            })
            .inner;
        self.handle_status_actions(&ctx, status_actions);

        // 3. Central dockable workbench area
        let mut terminal_actions = Vec::new();
        let mut send_actions = Vec::new();
        let mut detach_requests = Vec::new();

        egui::CentralPanel::default()
            .frame(
                egui::Frame::central_panel(ui.style())
                    .fill(theme::BG_BASE)
                    .inner_margin(egui::Margin::same(4)),
            )
            .show(ui, |ui| {
                let dock_style = theme::industrial_dark_dock_style(ui.style().as_ref());
                let mut viewer = WorkbenchTabViewer {
                    terminal_buffer: &mut self.terminal_buffer,
                    terminal_state: &mut self.terminal_state,
                    send_state: &mut self.send_state,
                    transport_state: &self.transport_state,
                    available_port_count: self.toolbar_state.ports.len(),
                    is_periodic_running: self.cached_periodic_running,
                    detached_tabs: &self.detached_tabs,
                    active_viewports: &self.active_viewports,
                    terminal_actions: &mut terminal_actions,
                    send_actions: &mut send_actions,
                    detach_requests: &mut detach_requests,
                };

                DockArea::new(&mut self.dock_state)
                    .style(dock_style)
                    .show_close_buttons(false)
                    .show_leaf_close_all_buttons(false)
                    .show_inside(ui, &mut viewer);
            });

        for tab in detach_requests {
            self.detached_tabs.insert(tab);
            self.active_viewports.register(tab.secondary_viewport_id());
        }
        self.handle_terminal_actions(terminal_actions);
        self.handle_send_actions(send_actions);

        // 4. Render any popped-out secondary OS monitor viewports
        self.render_detached_viewports(&ctx);
    }

    fn on_exit(&mut self) {
        self.shutdown_active_session();
    }
}

struct WorkbenchTabViewer<'a> {
    terminal_buffer: &'a mut TerminalBuffer,
    terminal_state: &'a mut TerminalPanelState,
    send_state: &'a mut SendPanelState,
    transport_state: &'a TransportState,
    available_port_count: usize,
    is_periodic_running: bool,
    detached_tabs: &'a HashSet<DockTab>,
    active_viewports: &'a ViewportRegistry,
    terminal_actions: &'a mut Vec<TerminalAction>,
    send_actions: &'a mut Vec<SendAction>,
    detach_requests: &'a mut Vec<DockTab>,
}

impl TabViewer for WorkbenchTabViewer<'_> {
    type Tab = DockTab;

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
                    .color(theme::TEXT_MUTED),
                );
            });
            return;
        }

        match *tab {
            DockTab::Terminal => {
                self.terminal_actions.extend(render_terminal_panel(
                    ui,
                    self.terminal_state,
                    self.terminal_buffer,
                    self.transport_state,
                    self.available_port_count,
                ));
            }
            DockTab::SendControl => {
                self.send_actions.extend(render_send_panel(
                    ui,
                    self.send_state,
                    self.transport_state,
                    self.is_periodic_running,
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

fn build_default_dock_state() -> DockState<DockTab> {
    let mut dock_state = DockState::new(vec![DockTab::Terminal]);
    let surface = dock_state.main_surface_mut();
    surface.split_below(NodeIndex::root(), 0.72, vec![DockTab::SendControl]);
    dock_state
}

fn is_disk_logger_error(err: &TransportError) -> bool {
    matches!(err, TransportError::Io(msg) if msg.contains("disk log") || msg.contains("disk logger"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_viewport_registry_tracks_secondary_viewports_and_preserves_root() {
        let registry = ViewportRegistry::new();
        assert_eq!(registry.snapshot().len(), 1);
        assert!(registry.snapshot().contains(&ViewportId::ROOT));

        // ROOT must never be removed
        registry.unregister(ViewportId::ROOT);
        assert_eq!(registry.snapshot().len(), 1);
        assert!(registry.snapshot().contains(&ViewportId::ROOT));

        let term_vp = DockTab::Terminal.secondary_viewport_id();
        let send_vp = DockTab::SendControl.secondary_viewport_id();
        assert_ne!(term_vp, ViewportId::ROOT);
        assert_ne!(term_vp, send_vp);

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
    fn test_default_dock_state_contains_both_core_m1_tabs() {
        let dock_state = build_default_dock_state();
        let tabs: Vec<DockTab> = dock_state.iter_all_tabs().map(|(_, tab)| *tab).collect();
        assert!(tabs.contains(&DockTab::Terminal));
        assert!(tabs.contains(&DockTab::SendControl));
        assert_eq!(tabs.len(), 2);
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
}
