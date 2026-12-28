//! `herdr-core` TUI 宿主进程与薄客户端启动器。
//! 按需拉起独立的 `core-host` 宿主进程托管 `CoreBridge`、`ControlListener` 与共享 `HeadlessServer`，
//! 多个 `herdr` 客户端实时共用同一份工作区/标签页/窗格状态；最后一个客户端退出后宿主自动刷盘并退出，
//! 所有终端继续在 `herdr-core` 内存活。

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use herdr_core_client::{ConnectConfig, CoreDocLayoutStore, SaveOutcome};
use tokio::sync::{mpsc, oneshot};
use tracing::{info, warn};

use crate::app::{App, AppPolicy};
use crate::config::Config;
use crate::core_bridge::{
    capture_tui_layout_doc, restore_from_tui_layout_doc, terminal_status_to_program_status,
    CoreBridge, CoreBridgeEvent, TuiLayoutDoc,
};
use crate::events::AppEvent;
use crate::layout::PaneId;
use crate::pane::AgentDetection;
use crate::server::autodetect::STARTUP_CWD_ENV_VAR;
use crate::server::headless::HeadlessServer;
use crate::server::shutdown::ServerStop;
use crate::terminal::{install_herdr_core_backend, HerdrCoreBackend, TerminalRuntime};
use crate::tui_control::{
    core_client_socket_path_for_control, tui_control_socket_path_for_launch, ControlListener,
    ControlRequest,
};

const LAYOUT_SAVE_DEBOUNCE: Duration = Duration::from_secs(1);
const LAYOUT_SHUTDOWN_FLUSH_TIMEOUT: Duration = Duration::from_secs(2);
const MACHINE_POLL_INTERVAL: Duration = Duration::from_secs(10);
const CORE_HOST_READY_TIMEOUT: Duration = Duration::from_secs(15);
const CORE_HOST_POLL_INTERVAL: Duration = Duration::from_millis(50);
const INITIAL_ATTACH_TIMEOUT: Duration = Duration::from_secs(30);
const CONTROL_BIND_RETRY_TIMEOUT: Duration = Duration::from_millis(2500);
const CORE_HOST_STARTUP_ERROR_FILE_ENV: &str = "HERDR_CORE_STARTUP_ERROR_FILE";

static STARTUP_ERR_SEQ: AtomicU32 = AtomicU32::new(1);

pub(crate) type LayoutSaveJob = (TuiLayoutDoc, Option<oneshot::Sender<()>>);

pub(crate) fn spawn_layout_save_worker(
    store: CoreDocLayoutStore,
    initial_version: u64,
) -> (
    mpsc::UnboundedSender<LayoutSaveJob>,
    tokio::task::AbortHandle,
) {
    let (tx, mut rx) = mpsc::unbounded_channel::<LayoutSaveJob>();
    let handle = tokio::spawn(async move {
        let mut version = initial_version;
        while let Some((doc, done_tx)) = rx.recv().await {
            match store.save(&doc, version).await {
                Ok(SaveOutcome::Saved { version: next }) => {
                    version = next;
                    info!(version, "已保存 herdr-tui 布局文档");
                }
                Ok(SaveOutcome::Conflict {
                    current_version,
                    message,
                }) => {
                    // 冲突时不快进 version 强行重试覆盖，防止破坏远端并发修改。
                    warn!(
                        current_version,
                        expected_version = version,
                        %message,
                        "保存 herdr-tui 布局文档发生版本冲突，已中止本次写入"
                    );
                }
                Err(err) => {
                    warn!(error = %err, "保存 herdr-tui 布局文档失败");
                }
            }
            if let Some(done) = done_tx {
                let _ = done.send(());
            }
        }
    });
    (tx, handle.abort_handle())
}

pub(crate) struct InProcessCoreRuntime {
    pub(crate) bridge: CoreBridge,
    pub(crate) bridge_events_rx: mpsc::UnboundedReceiver<CoreBridgeEvent>,
    pub(crate) bridge_events_abort: tokio::task::AbortHandle,
    pub(crate) bridge_events_closed: bool,
    pub(crate) control_rx: mpsc::UnboundedReceiver<ControlRequest>,
    pub(crate) control_closed: bool,
    pub(crate) _control_listener: ControlListener,
    pub(crate) where_sync_dirty: bool,
    pub(crate) label_sync_tx: mpsc::UnboundedSender<(String, BTreeMap<String, String>)>,
    pub(crate) label_sync_abort: tokio::task::AbortHandle,
    pub(crate) layout_save_tx: mpsc::UnboundedSender<LayoutSaveJob>,
    pub(crate) layout_save_abort: tokio::task::AbortHandle,
    pub(crate) layout_writes_suspended: bool,
    pub(crate) core_state_generation: u64,
    pub(crate) cached_core_state: Option<(u64, Arc<crate::protocol::endpoint::EndpointCoreState>)>,
    pub(crate) machines: Vec<herdr_core_client::MachineView>,
    pub(crate) machines_rx: mpsc::UnboundedReceiver<Vec<herdr_core_client::MachineView>>,
    pub(crate) machines_closed: bool,
    pub(crate) machines_refresh_tx: mpsc::UnboundedSender<()>,
    pub(crate) machines_abort: tokio::task::AbortHandle,
    pub(crate) layout_save_deadline: Option<Instant>,
    pub(crate) initial_attach_deadline: Option<Instant>,
    pub(crate) last_focused_pane: Option<PaneId>,
    pub(crate) exit_on_last_client_disconnect: bool,
    pub(crate) ever_had_client: bool,
}

impl Drop for InProcessCoreRuntime {
    fn drop(&mut self) {
        self.bridge_events_abort.abort();
        self.label_sync_abort.abort();
        self.layout_save_abort.abort();
        self.machines_abort.abort();
    }
}

impl InProcessCoreRuntime {
    pub(crate) fn core_state_generation(&self) -> u64 {
        self.core_state_generation
    }

    pub(crate) fn mark_core_state_dirty(&mut self) {
        self.core_state_generation = self.core_state_generation.wrapping_add(1).max(1);
    }

    pub(crate) fn core_state_projection(
        &mut self,
        app: &App,
        boot_id: &str,
        revision: u64,
    ) -> crate::protocol::endpoint::EndpointCoreState {
        if let Some((cached_gen, cached)) = &self.cached_core_state {
            if *cached_gen == self.core_state_generation {
                let mut state = (**cached).clone();
                if state.boot_id != boot_id {
                    state.boot_id = boot_id.to_owned();
                }
                state.revision = revision;
                return state;
            }
        }
        let focused_remote_terminal = app
            .state
            .active
            .and_then(|ws_idx| app.state.workspaces.get(ws_idx)?.focused_pane_id())
            .and_then(|pane_id| self.bridge.address_for_pane(pane_id))
            .is_some_and(|addr| addr.contains('/'));
        let machines = self
            .machines
            .iter()
            .map(|m| crate::protocol::endpoint::EndpointCoreMachine {
                name: m.name.clone(),
                host: m.host.clone(),
                state: m.state.clone(),
                temporary: m.temporary,
            })
            .collect();
        let state = crate::protocol::endpoint::EndpointCoreState {
            boot_id: boot_id.to_owned(),
            revision,
            focused_remote_terminal,
            background_terminals: self.bridge.background_terminals(app),
            machines,
        };
        self.cached_core_state = Some((self.core_state_generation, Arc::new(state.clone())));
        state
    }

    pub(crate) fn schedule_layout_save(&mut self) {
        if self.layout_writes_suspended {
            return;
        }
        let target = Instant::now() + LAYOUT_SAVE_DEBOUNCE;
        self.layout_save_deadline = Some(
            self.layout_save_deadline
                .map_or(target, |existing| existing.min(target)),
        );
    }

    pub(crate) fn enqueue_layout_save(&mut self, app: &App) {
        self.layout_save_deadline = None;
        if self.layout_writes_suspended {
            warn!("启动布局恢复曾失败，跳过自动保存 herdr-tui 布局文档以免覆写远端布局");
            return;
        }
        let doc = capture_tui_layout_doc(&app.state, &app.terminal_runtimes);
        if self.layout_save_tx.send((doc, None)).is_err() {
            warn!("后台布局保存任务已退出，无法保存 herdr-tui 布局文档");
        }
    }

    pub(crate) async fn flush_layout_on_shutdown(&mut self, app: &App) {
        self.layout_save_deadline = None;
        if self.layout_writes_suspended {
            warn!("启动布局恢复曾失败，退出时跳过保存 herdr-tui 布局文档以免覆写远端布局");
            return;
        }
        let doc = capture_tui_layout_doc(&app.state, &app.terminal_runtimes);
        let (done_tx, done_rx) = oneshot::channel();
        if self.layout_save_tx.send((doc, Some(done_tx))).is_err() {
            warn!("后台布局保存任务已退出，退出时未能落盘布局文档");
            return;
        }
        if tokio::time::timeout(LAYOUT_SHUTDOWN_FLUSH_TIMEOUT, done_rx)
            .await
            .is_err()
        {
            warn!("退出时等待 herdr-tui 布局文档保存超时");
        }
    }

    pub(crate) fn sync_focus(&mut self, app: &App) {
        let current_focus = app
            .state
            .active
            .and_then(|ws_idx| app.state.workspaces.get(ws_idx)?.focused_pane_id());
        if current_focus != self.last_focused_pane {
            if let Some(prev_pane) = self.last_focused_pane {
                set_pane_focus(app, prev_pane, false);
            }
            if let Some(next_pane) = current_focus {
                set_pane_focus(app, next_pane, true);
            }
            self.last_focused_pane = current_focus;
            self.mark_core_state_dirty();
        }
        // 将当前活跃标签页中已阅读窗格的 herdr.seen 水位非阻塞写回 herdr-core。
        if let Some(ws_idx) = app.state.active {
            if let Some(ws) = app.state.workspaces.get(ws_idx) {
                if let Some(tab) = ws.active_tab() {
                    for pane_id in tab.pane_ids() {
                        let is_seen = tab.panes.get(&pane_id).is_some_and(|p| p.seen);
                        if !is_seen && current_focus != Some(pane_id) {
                            continue;
                        }
                        if let Some(addr) = self.bridge.address_for_pane(pane_id).map(str::to_owned)
                        {
                            if let Some((target_addr, labels)) =
                                self.bridge.take_changed_seen_label(&addr)
                            {
                                if self.label_sync_tx.send((target_addr, labels)).is_err() {
                                    warn!("后台标签同步任务已退出");
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    pub(crate) fn flush_where_labels_if_dirty(&mut self, app: &App) {
        if !self.where_sync_dirty {
            return;
        }
        self.where_sync_dirty = false;
        let mut pairs = Vec::new();
        for ws in &app.state.workspaces {
            let ws_label = ws.display_name_from_terminals(&app.state.terminals);
            for (tab_idx, tab) in ws.tabs.iter().enumerate() {
                let tab_label = tab
                    .custom_name
                    .clone()
                    .unwrap_or_else(|| (tab_idx + 1).to_string());
                for pane_id in tab.pane_ids() {
                    if let Some(addr) = tab
                        .terminal_id(pane_id)
                        .and_then(|tid| app.terminal_runtimes.get(tid))
                        .and_then(|rt| rt.herdr_core_address())
                        .map(str::to_owned)
                    {
                        self.bridge.register_pane(pane_id, addr.clone());
                        pairs.push((addr, ws_label.clone(), tab_label.clone()));
                    }
                }
            }
        }
        for (addr, labels) in self.bridge.take_changed_where_labels(&pairs) {
            if self.label_sync_tx.send((addr, labels)).is_err() {
                warn!("后台标签同步任务已退出");
                break;
            }
        }
    }

    pub(crate) async fn handle_bridge_event(
        &mut self,
        app: &mut App,
        event: CoreBridgeEvent,
    ) -> bool {
        match event {
            CoreBridgeEvent::TerminalUpdated(rec) | CoreBridgeEvent::TerminalStatus(rec) => {
                let prev_turn = self.bridge.upsert_known_terminal(rec.clone());
                let Some(pane_id) = self.bridge.pane_for_address(&rec.address) else {
                    return true;
                };
                let mut changed = false;
                let cwd = {
                    let effective = rec.effective_cwd();
                    (!effective.is_empty()).then(|| PathBuf::from(effective))
                };
                if let Some((ws_idx, tid)) = find_pane_terminal(app, pane_id) {
                    if let Some(rt) = app.terminal_runtimes.get(&tid) {
                        rt.update_herdr_core_cwd(cwd.clone());
                    }
                    if let Some(cwd) = cwd {
                        if let Some(term) = app.state.terminals.get_mut(&tid) {
                            term.cwd = cwd;
                        }
                    }
                    let remote_seen = CoreBridge::parsed_remote_seen(&rec).unwrap_or(0);
                    let is_active_tab = app.state.active == Some(ws_idx)
                        && app.state.workspaces[ws_idx]
                            .find_tab_index_for_pane(pane_id)
                            .is_some_and(|tab_idx| {
                                tab_idx == app.state.workspaces[ws_idx].active_tab_index()
                            });
                    if let Some(tab_idx) =
                        app.state.workspaces[ws_idx].find_tab_index_for_pane(pane_id)
                    {
                        if let Some(pane_state) = app.state.workspaces[ws_idx].tabs[tab_idx]
                            .panes
                            .get_mut(&pane_id)
                        {
                            if rec.turn > 0 && remote_seen >= rec.turn && !pane_state.seen {
                                pane_state.seen = true;
                            } else if rec.turn > prev_turn
                                && rec.turn > remote_seen
                                && !is_active_tab
                                && pane_state.seen
                            {
                                pane_state.seen = false;
                            }
                        }
                    }
                    changed = true;
                }
                if let Some(status) = terminal_status_to_program_status(&rec) {
                    let _ = app.event_tx.try_send(AppEvent::ProgramStatusChanged {
                        pane_id,
                        status: Some(status),
                        observed_at: Instant::now(),
                    });
                    changed = true;
                }
                changed
            }
            CoreBridgeEvent::TerminalRestarted(rec) => {
                self.bridge.upsert_known_terminal(rec.clone());
                let Some(pane_id) = self.bridge.pane_for_address(&rec.address) else {
                    return false;
                };
                let Some((_, tid)) = find_pane_terminal(app, pane_id) else {
                    return false;
                };
                let (rows, cols) = app.state.new_pane_size(crate::ui::NewPanePlacement::Alone);
                match TerminalRuntime::attach_herdr_core(
                    pane_id,
                    self.bridge.client().clone(),
                    &rec.address,
                    rows,
                    cols,
                    app.state.pane_scrollback_limit_bytes,
                    app.state.host_terminal_theme,
                    None,
                    app.event_tx.clone(),
                    app.render_notify.clone(),
                    app.render_dirty.clone(),
                    AgentDetection::Enabled,
                )
                .await
                {
                    Ok(runtime) => {
                        if let Some(old) = app.terminal_runtimes.insert(tid, runtime) {
                            old.detach();
                        }
                        info!(pane = pane_id.raw(), address = %rec.address, "已重新 attach 恢复后的 herdr-core 终端");
                        true
                    }
                    Err(err) => {
                        warn!(pane = pane_id.raw(), address = %rec.address, error = %err, "重连恢复后的 herdr-core 终端失败");
                        false
                    }
                }
            }
            CoreBridgeEvent::TerminalFinished {
                address,
                exit_code,
                reason,
            } => {
                info!(address = %address, ?exit_code, ?reason, "收到 herdr-core 终端结束事件");
                self.bridge.remove_known_terminal(&address);
                true
            }
            CoreBridgeEvent::TerminalRemoved { address } => {
                info!(address = %address, "收到 herdr-core 终端移除事件");
                self.bridge.remove_known_terminal(&address);
                true
            }
            CoreBridgeEvent::DocChanged(change) => {
                info!(doc = %change.name, version = ?change.version, "收到 herdr-core 文档变更事件");
                false
            }
            CoreBridgeEvent::Resynced { terminals } => {
                info!(count = terminals.len(), "herdr-core 事件流完成快照同步");
                for rec in &terminals {
                    if let Some(pane_id) = self.bridge.pane_for_address(&rec.address) {
                        if let Some((ws_idx, _)) = find_pane_terminal(app, pane_id) {
                            let remote_seen = CoreBridge::parsed_remote_seen(rec).unwrap_or(0);
                            if rec.turn > 0 && remote_seen >= rec.turn {
                                if let Some(tab_idx) =
                                    app.state.workspaces[ws_idx].find_tab_index_for_pane(pane_id)
                                {
                                    if let Some(pane_state) = app.state.workspaces[ws_idx].tabs
                                        [tab_idx]
                                        .panes
                                        .get_mut(&pane_id)
                                    {
                                        pane_state.seen = true;
                                    }
                                }
                            }
                        }
                    }
                }
                self.bridge.replace_known_terminals(terminals);
                true
            }
            CoreBridgeEvent::Disconnected => {
                warn!("herdr-core 事件流已断开");
                false
            }
            CoreBridgeEvent::TerminalCreated(rec) => {
                self.bridge.upsert_known_terminal(rec);
                true
            }
        }
    }
}

fn find_pane_terminal(app: &App, pane_id: PaneId) -> Option<(usize, crate::terminal::TerminalId)> {
    for (ws_idx, ws) in app.state.workspaces.iter().enumerate() {
        if let Some(tab_idx) = ws.find_tab_index_for_pane(pane_id) {
            let tid = ws.tabs[tab_idx].terminal_id(pane_id)?.clone();
            return Some((ws_idx, tid));
        }
    }
    None
}

fn set_pane_focus(app: &App, pane_id: PaneId, focused: bool) {
    if let Some((_, tid)) = find_pane_terminal(app, pane_id) {
        if let Some(rt) = app.terminal_runtimes.get(&tid) {
            rt.set_herdr_core_focus(focused);
        }
    }
}

struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn startup_error_file_path() -> PathBuf {
    let seq = STARTUP_ERR_SEQ.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "herdr-core-host-err-{}-{seq}.txt",
        std::process::id()
    ))
}

fn write_startup_error_atomic(path: &Path, message: &str) {
    let Some(parent) = path.parent() else {
        return;
    };
    let _ = std::fs::create_dir_all(parent);
    let tmp_name = path
        .file_name()
        .map(|name| format!("{}.part", name.to_string_lossy()))
        .unwrap_or_else(|| format!("herdr-core-host-err-{}.part", std::process::id()));
    let tmp_path = parent.join(tmp_name);
    if std::fs::write(&tmp_path, message.as_bytes()).is_ok() {
        let _ = std::fs::rename(&tmp_path, path);
    }
}

fn read_startup_error(path: &Path) -> Option<String> {
    let content = std::fs::read_to_string(path).ok()?;
    let trimmed = content.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn resolve_layout_doc_name(layout_doc: Option<String>) -> Option<String> {
    layout_doc.filter(|name| !name.is_empty()).or_else(|| {
        std::env::var("HERDR_LAYOUT_DOC")
            .ok()
            .filter(|v| !v.is_empty())
    })
}

fn try_connect_core_host(client_socket_path: &Path) -> io::Result<Option<crate::ipc::LocalStream>> {
    match crate::ipc::connect_local_stream(client_socket_path) {
        Ok(stream) => Ok(Some(stream)),
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound
                    | io::ErrorKind::ConnectionRefused
                    | io::ErrorKind::TimedOut
                    | io::ErrorKind::WouldBlock
            ) =>
        {
            Ok(None)
        }
        Err(err) => Err(err),
    }
}

fn spawn_core_host_daemon(
    hc_session: Option<&str>,
    control_socket_path: &Path,
    layout_doc_name: Option<&str>,
    startup_error_file: &Path,
) -> io::Result<u32> {
    let exe = std::env::current_exe().map_err(|err| {
        io::Error::new(err.kind(), format!("无法确定 herdr 可执行文件路径: {err}"))
    })?;
    let mut command = Command::new(&exe);
    command
        .arg("core-host")
        .arg("--control-socket")
        .arg(control_socket_path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    if let Some(session) = hc_session.filter(|s| !s.is_empty()) {
        command.arg("--hc-session").arg(session);
    }
    if let Some(doc) = layout_doc_name.filter(|s| !s.is_empty()) {
        command.arg("--layout-doc").arg(doc);
    }
    crate::platform::detach_server_daemon_command(&mut command);

    match std::env::current_dir() {
        Ok(cwd) => {
            command.env(STARTUP_CWD_ENV_VAR, cwd);
        }
        Err(_) => {
            command.env_remove(STARTUP_CWD_ENV_VAR);
        }
    }
    command.env(CORE_HOST_STARTUP_ERROR_FILE_ENV, startup_error_file);
    command.env_remove(crate::HERDR_ENV_VAR);

    let pid =
        crate::platform::launch_server_daemon_command(&mut command).map_err(|err: io::Error| {
            io::Error::new(err.kind(), format!("启动 herdr core-host 失败: {err}"))
        })?;
    info!(pid, control_socket = %control_socket_path.display(), "已拉起 core-host 宿主进程");
    Ok(pid)
}

fn wait_for_core_host_stream(
    client_socket_path: &Path,
    startup_error_file: &Path,
    timeout: Duration,
) -> io::Result<crate::ipc::LocalStream> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(stream) = try_connect_core_host(client_socket_path)? {
            info!(path = %client_socket_path.display(), "已连接到 core-host 客户端 socket");
            return Ok(stream);
        }
        if let Some(message) = read_startup_error(startup_error_file) {
            // 并发拉起两个 core-host 时，失败方写入错误前胜出方可能已经就绪。
            if let Some(stream) = try_connect_core_host(client_socket_path)? {
                return Ok(stream);
            }
            return Err(io::Error::other(message));
        }
        std::thread::sleep(CORE_HOST_POLL_INTERVAL);
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        format!(
            "等待 herdr core-host 就绪超时（{}s，socket: {}）。请检查日志 {}",
            timeout.as_secs(),
            client_socket_path.display(),
            crate::session::data_dir()
                .join("herdr-server.log")
                .display()
        ),
    ))
}

fn bind_control_listener_with_retry(
    control_socket_path: &Path,
    client_socket_path: &Path,
) -> io::Result<(ControlListener, mpsc::UnboundedReceiver<ControlRequest>)> {
    let deadline = Instant::now() + CONTROL_BIND_RETRY_TIMEOUT;
    loop {
        match ControlListener::bind(control_socket_path.to_path_buf()) {
            Ok(bound) => return Ok(bound),
            Err(err) if err.kind() == io::ErrorKind::AddrInUse => {
                if matches!(try_connect_core_host(client_socket_path), Ok(Some(_))) {
                    return Err(err);
                }
                if Instant::now() >= deadline {
                    return Err(err);
                }
                std::thread::sleep(CORE_HOST_POLL_INTERVAL);
            }
            Err(err) => return Err(err),
        }
    }
}

fn initial_workspace_cwd() -> PathBuf {
    std::env::var_os(STARTUP_CWD_ENV_VAR)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("/"))
}

pub(crate) fn run_core_tui(
    hc_session: Option<String>,
    control_socket: Option<PathBuf>,
    layout_doc: Option<String>,
) -> io::Result<()> {
    crate::platform::terminal_grid_size().map_err(|err| {
        io::Error::new(
            err.kind(),
            format!("无法在非交互终端启动 herdr: {err}; 请在终端内运行"),
        )
    })?;
    let layout_doc_name = resolve_layout_doc_name(layout_doc);
    let control_socket_path = tui_control_socket_path_for_launch(
        control_socket,
        hc_session.as_deref(),
        layout_doc_name.as_deref(),
    );
    let client_socket_path = core_client_socket_path_for_control(&control_socket_path);

    let stream = if let Some(stream) = try_connect_core_host(&client_socket_path)? {
        info!(path = %client_socket_path.display(), "检测到运行中的 core-host，直接附着");
        stream
    } else {
        let error_file = TempFileGuard(startup_error_file_path());
        spawn_core_host_daemon(
            hc_session.as_deref(),
            &control_socket_path,
            layout_doc_name.as_deref(),
            &error_file.0,
        )?;
        wait_for_core_host_stream(&client_socket_path, &error_file.0, CORE_HOST_READY_TIMEOUT)?
    };

    crate::client::run_client_with_stream(stream, client_socket_path)
}

pub(crate) fn run_core_host(
    hc_session: Option<String>,
    control_socket: Option<PathBuf>,
    layout_doc: Option<String>,
) -> io::Result<()> {
    let launcher_warning = crate::platform::leave_launcher_job();
    crate::platform::ignore_server_hangup();
    crate::logging::init_file_logging("herdr-server.log");
    if let Some(warning) = launcher_warning {
        warn!("{warning}");
    }
    crate::platform::raise_server_nofile_limit();

    let startup_error_file = std::env::var_os(CORE_HOST_STARTUP_ERROR_FILE_ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let result = run_core_host_inner(hc_session, control_socket, layout_doc);
    if let Err(ref err) = result {
        if let Some(path) = startup_error_file.as_deref() {
            write_startup_error_atomic(path, &err.to_string());
        }
    }
    result
}

fn run_core_host_inner(
    hc_session: Option<String>,
    control_socket: Option<PathBuf>,
    layout_doc: Option<String>,
) -> io::Result<()> {
    let loaded_config = Config::load();
    let layout_doc_name = resolve_layout_doc_name(layout_doc);
    let control_socket_path = tui_control_socket_path_for_launch(
        control_socket,
        hc_session.as_deref(),
        layout_doc_name.as_deref(),
    );
    let client_socket_path = core_client_socket_path_for_control(&control_socket_path);

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(io::Error::other)?;

    let server_stop = ServerStop::default();
    let (_backend_guard, mut server) = rt.block_on(async {
        let (control_listener, control_rx) =
            bind_control_listener_with_retry(&control_socket_path, &client_socket_path)?;
        let connect_cfg = ConnectConfig {
            session: hc_session,
            ..Default::default()
        };
        let (mut bridge, bridge_events_rx, bridge_events_abort) =
            CoreBridge::connect_with_doc(connect_cfg, layout_doc_name)
                .await
                .map_err(|err| {
                    io::Error::other(format!(
                        "连接 herdr-core (hc) 失败，请确认已安装 hc 并可运行: {err}"
                    ))
                })?;

        let backend_guard = install_herdr_core_backend(HerdrCoreBackend::new(
            bridge.client().clone(),
            tokio::runtime::Handle::current(),
            Some(control_socket_path.clone()),
            true,
        ));

        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let event_hub = crate::api::EventHub::default();
        let mut app = App::try_new(
            &loaded_config.config,
            AppPolicy {
                restore_session: false,
                persist_session: false,
                persist_plugin_registry: false,
                background_updates: false,
            },
            crate::config::config_diagnostic_summary(&loaded_config.diagnostics),
            api_rx,
            event_hub,
        )?;

        let mut restore_failed = false;
        match bridge.load_layout().await {
            Ok(Some(doc)) => {
                if let Err(err) = restore_from_tui_layout_doc(&mut app, &mut bridge, &doc).await {
                    restore_failed = true;
                    warn!(error = %err, "从 herdr-tui 文档恢复布局失败，将创建默认空间并跳过启动覆盖写入");
                }
            }
            Ok(None) => {}
            Err(err) => {
                restore_failed = true;
                warn!(error = %err, "读取 herdr-tui 文档失败，将创建默认空间并跳过启动覆盖写入");
            }
        }

        if app.state.workspaces.is_empty() {
            app.create_workspace_with_options(initial_workspace_cwd(), true)?;
        }

        let (label_sync_tx, mut label_sync_rx) =
            mpsc::unbounded_channel::<(String, BTreeMap<String, String>)>();
        let label_client = bridge.client().clone();
        let label_sync_handle = tokio::spawn(async move {
            while let Some((addr, labels)) = label_sync_rx.recv().await {
                if let Err(err) = label_client.terminal_label(&addr, &labels).await {
                    warn!(address = %addr, error = %err, "同步 herdr-core 标签失败");
                }
            }
        });

        let (machines_tx, machines_rx) = mpsc::unbounded_channel();
        let (machines_refresh_tx, mut machines_refresh_rx) = mpsc::unbounded_channel::<()>();
        let machines_client = bridge.client().clone();
        let machines_handle = tokio::spawn(async move {
            loop {
                match machines_client.machine_list().await {
                    Ok(res) => {
                        if machines_tx.send(res.machines).is_err() {
                            break;
                        }
                    }
                    Err(err) => {
                        warn!(error = %err, "查询 herdr-core 机器列表失败");
                    }
                }
                tokio::select! {
                    _ = tokio::time::sleep(MACHINE_POLL_INTERVAL) => {}
                    maybe_refresh = machines_refresh_rx.recv() => {
                        if maybe_refresh.is_none() {
                            break;
                        }
                    }
                }
            }
        });

        let (layout_save_tx, layout_save_abort) =
            spawn_layout_save_worker(bridge.clone_layout_store(), bridge.layout_version());

        let mut core_runtime = InProcessCoreRuntime {
            bridge,
            bridge_events_rx,
            bridge_events_abort,
            bridge_events_closed: false,
            control_rx,
            control_closed: false,
            _control_listener: control_listener,
            where_sync_dirty: true,
            label_sync_tx,
            label_sync_abort: label_sync_handle.abort_handle(),
            layout_save_tx,
            layout_save_abort,
            layout_writes_suspended: restore_failed,
            core_state_generation: 1,
            cached_core_state: None,
            machines: Vec::new(),
            machines_rx,
            machines_closed: false,
            machines_refresh_tx,
            machines_abort: machines_handle.abort_handle(),
            layout_save_deadline: None,
            initial_attach_deadline: Some(Instant::now() + INITIAL_ATTACH_TIMEOUT),
            last_focused_pane: None,
            exit_on_last_client_disconnect: true,
            ever_had_client: false,
        };
        core_runtime.sync_focus(&app);
        core_runtime.flush_where_labels_if_dirty(&app);
        if !restore_failed {
            core_runtime.enqueue_layout_save(&app);
        }

        let server = HeadlessServer::new_core_host(
            app,
            &loaded_config.diagnostics,
            client_socket_path.clone(),
            core_runtime,
            server_stop.clone(),
        )?;
        Ok::<_, io::Error>((backend_guard, server))
    })?;

    let server_result = rt.block_on(server.run());
    rt.shutdown_timeout(Duration::from_millis(200));
    server_result
}

#[cfg(test)]
mod tests {
    use super::*;
    use herdr_core_client::wire::{self, encode_frame, FrameKind};
    use herdr_core_client::HerdrCoreClient;
    use serde_json::{json, Value};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    async fn fake_client_with_doc_server(
        respond_conflict: bool,
    ) -> (
        HerdrCoreClient,
        tokio::sync::mpsc::Receiver<String>,
        tokio::task::JoinHandle<()>,
    ) {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (sr, mut sw) = tokio::io::split(server_io);
        let mut sbr = BufReader::new(sr);
        let (method_tx, method_rx) = tokio::sync::mpsc::channel(16);

        let server = tokio::spawn(async move {
            let mut hello_line = String::new();
            sbr.read_line(&mut hello_line).await.unwrap();
            let hello_req: Value = serde_json::from_str(&hello_line).unwrap();
            let mut hello_resp = serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": hello_req["id"],
                "result": {
                    "generation": 1,
                    "version": "test",
                    "core": { "id": "c1", "name": "test" },
                    "framed": true,
                    "methods": [],
                    "features": []
                }
            }))
            .unwrap();
            hello_resp.push(b'\n');
            sw.write_all(&hello_resp).await.unwrap();
            sw.flush().await.unwrap();

            while let Ok(Some(frame)) = wire::read_frame(&mut sbr).await {
                let req: Value = serde_json::from_slice(&frame.payload).unwrap();
                let method = req["method"].as_str().unwrap_or_default().to_owned();
                let _ = method_tx.send(method.clone()).await;
                let resp = match method.as_str() {
                    "doc.set" if respond_conflict => json!({
                        "jsonrpc": "2.0",
                        "id": req["id"],
                        "error": {
                            "code": -32000,
                            "message": "version mismatch",
                            "data": { "kind": "conflict" }
                        }
                    }),
                    "doc.set" => json!({
                        "jsonrpc": "2.0",
                        "id": req["id"],
                        "result": { "version": 2 }
                    }),
                    "doc.get" => json!({
                        "jsonrpc": "2.0",
                        "id": req["id"],
                        "result": { "value": null, "version": 9 }
                    }),
                    _ => json!({
                        "jsonrpc": "2.0",
                        "id": req["id"],
                        "result": {}
                    }),
                };
                let bytes = serde_json::to_vec(&resp).unwrap();
                sw.write_all(&encode_frame(0, FrameKind::DATA, &bytes).unwrap())
                    .await
                    .unwrap();
                sw.flush().await.unwrap();
            }
        });

        let (cr, cw) = tokio::io::split(client_io);
        let client = HerdrCoreClient::connect_io(cr, cw, None, Duration::from_secs(5))
            .await
            .unwrap();
        (client, method_rx, server)
    }

    fn make_runtime(
        client: HerdrCoreClient,
        layout_writes_suspended: bool,
    ) -> (InProcessCoreRuntime, App, PathBuf) {
        let sock_dir = PathBuf::from(format!("/tmp/hct-rt-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&sock_dir);
        let seq = STARTUP_ERR_SEQ.fetch_add(1, Ordering::Relaxed);
        let sock_path = sock_dir.join(format!("c-{seq}.sock"));
        let (listener, control_rx) = ControlListener::bind(sock_path).unwrap();
        let bridge = CoreBridge::from_client(client);
        let (layout_save_tx, layout_save_abort) =
            spawn_layout_save_worker(bridge.clone_layout_store(), 0);
        let (bridge_events_tx, bridge_events_rx) = mpsc::unbounded_channel();
        let bridge_events_task = tokio::spawn(async move {
            let _tx = bridge_events_tx;
            std::future::pending::<()>().await;
        });
        let (label_sync_tx, _label_sync_rx) = mpsc::unbounded_channel();
        let label_task = tokio::spawn(std::future::pending::<()>());
        let (_machines_tx, machines_rx) = mpsc::unbounded_channel();
        let (machines_refresh_tx, _machines_refresh_rx) = mpsc::unbounded_channel();
        let machines_task = tokio::spawn(std::future::pending::<()>());
        let (_api_tx, api_rx) = mpsc::unbounded_channel();
        let app = App::new(
            &Config::default(),
            AppPolicy::TEST,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        let rt = InProcessCoreRuntime {
            bridge,
            bridge_events_rx,
            bridge_events_abort: bridge_events_task.abort_handle(),
            bridge_events_closed: false,
            control_rx,
            control_closed: false,
            _control_listener: listener,
            where_sync_dirty: false,
            label_sync_tx,
            label_sync_abort: label_task.abort_handle(),
            layout_save_tx,
            layout_save_abort,
            layout_writes_suspended,
            core_state_generation: 1,
            cached_core_state: None,
            machines: Vec::new(),
            machines_rx,
            machines_closed: false,
            machines_refresh_tx,
            machines_abort: machines_task.abort_handle(),
            layout_save_deadline: None,
            initial_attach_deadline: None,
            last_focused_pane: None,
            exit_on_last_client_disconnect: false,
            ever_had_client: false,
        };
        (rt, app, sock_dir)
    }

    #[tokio::test]
    async fn suspended_layout_writes_skip_auto_and_shutdown_flush() {
        let (client, mut methods, server) = fake_client_with_doc_server(false).await;
        let (mut rt, app, sock_dir) = make_runtime(client.clone(), true);

        rt.schedule_layout_save();
        assert!(rt.layout_save_deadline.is_none());
        rt.enqueue_layout_save(&app);
        rt.flush_layout_on_shutdown(&app).await;

        assert!(
            tokio::time::timeout(Duration::from_millis(120), methods.recv())
                .await
                .is_err(),
            "restore 失败后不应发出任何 doc.set"
        );
        drop(rt);
        client.shutdown().await;
        let _ = server.await;
        let _ = std::fs::remove_dir_all(sock_dir);
    }

    #[tokio::test]
    async fn layout_save_worker_aborts_on_conflict_without_forced_retry() {
        let (client, mut methods, server) = fake_client_with_doc_server(true).await;
        let (mut rt, app, sock_dir) = make_runtime(client.clone(), false);

        rt.flush_layout_on_shutdown(&app).await;
        assert_eq!(methods.recv().await.as_deref(), Some("doc.set"));
        assert_eq!(methods.recv().await.as_deref(), Some("doc.get"));
        assert!(
            tokio::time::timeout(Duration::from_millis(120), methods.recv())
                .await
                .is_err(),
            "冲突后不应强行再次 doc.set 覆盖远端布局"
        );
        drop(rt);
        client.shutdown().await;
        let _ = server.await;
        let _ = std::fs::remove_dir_all(sock_dir);
    }

    #[tokio::test]
    async fn core_state_projection_reuses_cache_until_generation_changes() {
        let (client, _methods, server) = fake_client_with_doc_server(false).await;
        let (mut rt, app, sock_dir) = make_runtime(client.clone(), false);

        let first = rt.core_state_projection(&app, "boot-1", 1);
        assert!(first.machines.is_empty());
        // 未 mark_core_state_dirty 时应直接命中缓存。
        rt.machines.push(herdr_core_client::MachineView {
            name: "box".into(),
            id: "m1".into(),
            host: "box.local".into(),
            state: "connected".into(),
            temporary: false,
            ..Default::default()
        });
        let cached = rt.core_state_projection(&app, "boot-1", 2);
        assert!(cached.machines.is_empty());
        assert_eq!(cached.revision, 2);

        rt.mark_core_state_dirty();
        let refreshed = rt.core_state_projection(&app, "boot-1", 3);
        assert_eq!(refreshed.machines.len(), 1);
        assert_eq!(refreshed.machines[0].name, "box");

        drop(rt);
        client.shutdown().await;
        let _ = server.await;
        let _ = std::fs::remove_dir_all(sock_dir);
    }

    #[test]
    fn try_connect_core_host_handles_missing_stale_and_live_sockets() {
        let dir = PathBuf::from(format!("/tmp/hct-conn-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let missing = dir.join("missing.sock");
        assert!(try_connect_core_host(&missing).unwrap().is_none());

        #[cfg(unix)]
        {
            let stale = dir.join("stale.sock");
            {
                let _listener = std::os::unix::net::UnixListener::bind(&stale).unwrap();
            }
            assert!(try_connect_core_host(&stale).unwrap().is_none());

            let live = dir.join("live.sock");
            let _listener = crate::ipc::bind_local_listener(&live).unwrap();
            assert!(try_connect_core_host(&live).unwrap().is_some());
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn startup_error_file_round_trips_atomically_without_part_file() {
        let dir = PathBuf::from(format!("/tmp/hct-err-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("startup.err");
        write_startup_error_atomic(&path, "hc connect failed\n");
        assert_eq!(
            read_startup_error(&path).as_deref(),
            Some("hc connect failed")
        );
        assert!(!dir.join("startup.err.part").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
