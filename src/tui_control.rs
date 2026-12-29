//! `herdr-app` 风格的本地窗口控制 socket 与命令分发器。
//! 监听一行 JSON 请求 -> 一行 JSON 响应的短连接，供窗格内 Agent 或外部脚本驱动分屏、
//! 开 Tab/Space、把后台 `herdr-core` 终端收编进窗格（keep）、暂存回后台（park）或浮窗预览（peek）。

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use ratatui::layout::Direction;
use serde_json::{json, Map, Value};
use tokio::sync::{mpsc, oneshot};
use tracing::warn;

use crate::app::{App, Mode};
use crate::core_bridge::CoreBridge;
use crate::layout::{NavDirection, PaneId};
use crate::pane::{AgentDetection, PaneLaunchEnv, PaneShellConfig};
use crate::terminal::{TerminalId, TerminalRuntime, TerminalState, HERDR_TUI_SOCKET_ENV};
use crate::workspace::Tab;

const MAX_CONTROL_CONCURRENT_CONNS: usize = 32;
const MAX_CONTROL_REQUEST_BYTES: u64 = 64 * 1024;
const CONTROL_READ_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) struct ControlRequest {
    pub(crate) cmd: Value,
    pub(crate) reply: oneshot::Sender<Value>,
}

pub(crate) fn default_tui_control_socket_path() -> PathBuf {
    if let Some(custom) = std::env::var_os(HERDR_TUI_SOCKET_ENV).filter(|v| !v.is_empty()) {
        return PathBuf::from(custom);
    }
    crate::session::data_dir().join("herdr-tui.sock")
}

fn sanitize_socket_slug(raw: &str) -> String {
    raw.chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '-'
            }
        })
        .collect()
}

pub(crate) fn tui_control_socket_path_for_launch(
    explicit_socket: Option<PathBuf>,
    hc_session: Option<&str>,
    layout_doc: Option<&str>,
) -> PathBuf {
    if let Some(path) = explicit_socket {
        return path;
    }
    // 显式指定独立 session 或布局文档时，派生独立控制 socket，避免继承父窗格的 HERDR_TUI_SOCKET。
    let session = hc_session.filter(|s| !s.is_empty());
    let doc = layout_doc.filter(|s| !s.is_empty());
    let slug = match (session, doc) {
        (Some(s), Some(d)) => Some(format!(
            "{}-{}",
            sanitize_socket_slug(s),
            sanitize_socket_slug(d)
        )),
        (Some(s), None) => Some(sanitize_socket_slug(s)),
        (None, Some(d)) => Some(sanitize_socket_slug(d)),
        (None, None) => None,
    };
    if let Some(slug) = slug {
        return crate::session::data_dir().join(format!("herdr-tui-{slug}.sock"));
    }
    default_tui_control_socket_path()
}

pub(crate) fn core_client_socket_path_for_control(control_socket: &Path) -> PathBuf {
    crate::server::socket_paths::derive_client_socket_from_api_socket(control_socket)
}

fn reply_timeout(cmd: &Value) -> Duration {
    if let Some(name) = cmd.get("do").and_then(Value::as_str) {
        if matches!(
            name,
            "space.new"
                | "tab.new"
                | "pane.split"
                | "terminal.open"
                | "terminal.keep"
                | "terminal.peek"
        ) {
            return Duration::from_secs(30);
        }
    }
    Duration::from_secs(5)
}

#[cfg(unix)]
pub(crate) struct ControlListener {
    path: PathBuf,
    socket_identity: Option<crate::ipc::SocketFileIdentity>,
    abort_handle: tokio::task::AbortHandle,
}

#[cfg(unix)]
impl ControlListener {
    pub(crate) fn bind(
        path: PathBuf,
    ) -> io::Result<(Self, mpsc::UnboundedReceiver<ControlRequest>)> {
        use std::sync::Arc;
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        use tokio::net::UnixListener;
        use tokio::sync::Semaphore;

        crate::ipc::prepare_socket_path(&path, |p| {
            format!(
                "已有 herdr TUI 正在监听 {}（可通过 --control-socket <path> 或 --layout-doc <name> 启动独立窗口）",
                p.display()
            )
        })?;
        let listener = UnixListener::bind(&path)?;
        crate::ipc::restrict_socket_permissions(&path, 0o600)?;
        let socket_identity = crate::ipc::socket_file_identity(&path).ok();
        let (tx, rx) = mpsc::unbounded_channel();
        let semaphore = Arc::new(Semaphore::new(MAX_CONTROL_CONCURRENT_CONNS));

        let task = tokio::spawn(async move {
            loop {
                let (stream, _) = match listener.accept().await {
                    Ok(conn) => conn,
                    Err(err) => {
                        warn!(error = %err, "接受 TUI 控制连接失败");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    }
                };
                let Ok(permit) = semaphore.clone().try_acquire_owned() else {
                    let (_, mut writer) = stream.into_split();
                    let _ = writer
                        .write_all(br#"{"error":"too many control connections"}"#)
                        .await;
                    let _ = writer.write_all(b"\n").await;
                    continue;
                };
                let tx = tx.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    let (reader, mut writer) = stream.into_split();
                    let mut limited = BufReader::new(reader.take(MAX_CONTROL_REQUEST_BYTES + 1));
                    let mut buf = Vec::new();
                    let read_res = tokio::time::timeout(
                        CONTROL_READ_TIMEOUT,
                        limited.read_until(b'\n', &mut buf),
                    )
                    .await;
                    let reply = match read_res {
                        Err(_) => json!({ "error": "request read timed out" }),
                        Ok(Err(err)) => json!({ "error": format!("read error: {err}") }),
                        Ok(Ok(0)) => return,
                        Ok(Ok(_)) if buf.len() as u64 > MAX_CONTROL_REQUEST_BYTES => {
                            json!({ "error": "request too large" })
                        }
                        Ok(Ok(_)) => match serde_json::from_slice::<Value>(&buf) {
                            Ok(cmd) => {
                                let timeout = reply_timeout(&cmd);
                                let (reply_tx, reply_rx) = oneshot::channel();
                                if tx
                                    .send(ControlRequest {
                                        cmd,
                                        reply: reply_tx,
                                    })
                                    .is_err()
                                {
                                    json!({ "error": "tui control loop closed" })
                                } else {
                                    match tokio::time::timeout(timeout, reply_rx).await {
                                        Ok(Ok(value)) => value,
                                        Ok(Err(_)) => json!({ "error": "tui control loop closed" }),
                                        Err(_) => json!({ "error": "the window did not answer" }),
                                    }
                                }
                            }
                            Err(err) => json!({ "error": format!("bad request: {err}") }),
                        },
                    };
                    let body = format!("{reply}\n");
                    let _ = writer.write_all(body.as_bytes()).await;
                    let _ = writer.flush().await;
                });
            }
        });

        Ok((
            Self {
                path,
                socket_identity,
                abort_handle: task.abort_handle(),
            },
            rx,
        ))
    }
}

#[cfg(unix)]
impl Drop for ControlListener {
    fn drop(&mut self) {
        self.abort_handle.abort();
        if let Some(identity) = self.socket_identity.as_ref() {
            let _ = crate::ipc::remove_socket_file_if_owned(&self.path, identity);
        }
    }
}

#[cfg(windows)]
pub(crate) struct ControlListener {
    path: PathBuf,
    socket_identity: Option<crate::ipc::SocketFileIdentity>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

#[cfg(windows)]
impl ControlListener {
    pub(crate) fn bind(
        path: PathBuf,
    ) -> io::Result<(Self, mpsc::UnboundedReceiver<ControlRequest>)> {
        use interprocess::local_socket::traits::Listener as _;
        use std::io::{BufRead, BufReader, Read, Write};
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };

        crate::ipc::prepare_socket_path(&path, |p| {
            format!(
                "已有 herdr TUI 正在监听 {}（可通过 --control-socket <path> 或 --layout-doc <name> 启动独立窗口）",
                p.display()
            )
        })?;
        let listener = crate::ipc::bind_local_listener(&path)?;
        let socket_identity = crate::ipc::socket_file_identity(&path).ok();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_for_accept = stop.clone();
        let (tx, rx) = mpsc::unbounded_channel();
        let active = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let rt_handle = tokio::runtime::Handle::current();

        std::thread::Builder::new()
            .name("herdr-tui-control-accept".into())
            .spawn(move || {
                for incoming in listener.incoming() {
                    if stop_for_accept.load(Ordering::Acquire) {
                        break;
                    }
                    let stream = match incoming {
                        Ok(stream) => stream,
                        Err(err) => {
                            if stop_for_accept.load(Ordering::Acquire) {
                                break;
                            }
                            warn!(error = %err, "接受 TUI 控制连接失败");
                            std::thread::sleep(Duration::from_millis(50));
                            continue;
                        }
                    };
                    let current = active.fetch_add(1, Ordering::AcqRel) + 1;
                    if current > MAX_CONTROL_CONCURRENT_CONNS {
                        active.fetch_sub(1, Ordering::AcqRel);
                        let mut stream = stream;
                        let _ = stream
                            .write_all(br#"{"error":"too many control connections"}"#)
                            .and_then(|()| stream.write_all(b"\n"));
                        continue;
                    }
                    let tx = tx.clone();
                    let active = active.clone();
                    let rt_handle = rt_handle.clone();
                    let _ = std::thread::Builder::new()
                        .name("herdr-tui-control-conn".into())
                        .spawn(move || {
                            struct ActiveGuard(Arc<std::sync::atomic::AtomicUsize>);
                            impl Drop for ActiveGuard {
                                fn drop(&mut self) {
                                    self.0.fetch_sub(1, Ordering::AcqRel);
                                }
                            }
                            let _guard = ActiveGuard(active);
                            let mut stream = stream;
                            let mut buf = Vec::new();
                            let read_res =
                                BufReader::new((&mut stream).take(MAX_CONTROL_REQUEST_BYTES + 1))
                                    .read_until(b'\n', &mut buf);
                            let reply = match read_res {
                                Err(err) => json!({ "error": format!("read error: {err}") }),
                                Ok(0) => return,
                                Ok(_) if buf.len() as u64 > MAX_CONTROL_REQUEST_BYTES => {
                                    json!({ "error": "request too large" })
                                }
                                Ok(_) => match serde_json::from_slice::<Value>(&buf) {
                                    Ok(cmd) => {
                                        let timeout = reply_timeout(&cmd);
                                        let (reply_tx, reply_rx) = oneshot::channel();
                                        if tx
                                            .send(ControlRequest {
                                                cmd,
                                                reply: reply_tx,
                                            })
                                            .is_err()
                                        {
                                            json!({ "error": "tui control loop closed" })
                                        } else {
                                            match rt_handle
                                                .block_on(tokio::time::timeout(timeout, reply_rx))
                                            {
                                                Ok(Ok(value)) => value,
                                                Ok(Err(_)) => {
                                                    json!({ "error": "tui control loop closed" })
                                                }
                                                Err(_) => {
                                                    json!({ "error": "the window did not answer" })
                                                }
                                            }
                                        }
                                    }
                                    Err(err) => json!({ "error": format!("bad request: {err}") }),
                                },
                            };
                            let body = format!("{reply}\n");
                            let _ = stream
                                .write_all(body.as_bytes())
                                .and_then(|()| stream.flush());
                        });
                }
            })?;

        Ok((
            Self {
                path,
                socket_identity,
                stop,
            },
            rx,
        ))
    }
}

#[cfg(windows)]
impl Drop for ControlListener {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        let _ = crate::ipc::connect_local_stream(&self.path);
        if let Some(identity) = self.socket_identity.as_ref() {
            let _ = crate::ipc::remove_socket_file_if_owned(&self.path, identity);
        }
    }
}

pub(crate) fn send_control_request(
    socket_path: &Path,
    request: &Value,
    timeout: Duration,
) -> Result<Value, String> {
    use std::io::{BufRead, BufReader, Write};

    #[cfg(unix)]
    let mut stream = {
        use std::os::unix::net::UnixStream;
        let stream = UnixStream::connect(socket_path)
            .map_err(|err| format!("无法连接 TUI 控制 socket {}: {err}", socket_path.display()))?;
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(timeout));
        stream
    };
    #[cfg(windows)]
    let mut stream = {
        let deadline = std::time::Instant::now() + timeout;
        let stopped = std::sync::atomic::AtomicBool::new(false);
        crate::ipc::connect_local_stream_cancellable(socket_path, &stopped, deadline)
            .map_err(|err| format!("无法连接 TUI 控制 socket {}: {err}", socket_path.display()))?
    };

    let body = format!("{request}\n");
    stream
        .write_all(body.as_bytes())
        .and_then(|()| stream.flush())
        .map_err(|err| format!("发送控制请求失败: {err}"))?;
    let mut line = String::new();
    BufReader::new(stream)
        .read_line(&mut line)
        .map_err(|err| format!("读取控制响应失败: {err}"))?;
    if line.is_empty() {
        return Err("TUI 控制连接已关闭".into());
    }
    serde_json::from_str(&line).map_err(|err| format!("解析控制响应失败: {err}"))
}

/// 解析 `do <command> [--arg value ... | '{json}']` 参数列表。
pub(crate) fn parse_do_args(args: &[String]) -> Result<Value, String> {
    if args.is_empty() {
        return Ok(json!({}));
    }
    if args.len() == 1 && args[0].trim_start().starts_with('{') {
        let parsed: Value =
            serde_json::from_str(&args[0]).map_err(|err| format!("非法 JSON 参数: {err}"))?;
        if !parsed.is_object() {
            return Err("JSON 参数必须是对象".into());
        }
        return Ok(parsed);
    }

    let mut map = Map::new();
    let mut idx = 0;
    while idx < args.len() {
        let token = &args[idx];
        let Some(rest) = token.strip_prefix("--") else {
            return Err(format!(
                "期望 --key 参数或单个 JSON 对象，实际收到: {token}"
            ));
        };
        if rest.is_empty() {
            return Err("参数名不能为空".into());
        }
        let (key, raw_value) = if let Some((k, v)) = rest.split_once('=') {
            (k, Some(v))
        } else if idx + 1 < args.len() && !args[idx + 1].starts_with("--") {
            idx += 1;
            (rest, Some(args[idx].as_str()))
        } else {
            (rest, None)
        };
        if key.is_empty() {
            return Err("参数名不能为空".into());
        }
        let value = match raw_value {
            None => Value::Bool(true),
            Some(raw) => match key {
                "focus" => match raw {
                    "true" => Value::Bool(true),
                    "false" => Value::Bool(false),
                    _ => return Err(format!("参数 --{key} 需要 true 或 false，实际收到: {raw}")),
                },
                "index" => {
                    let parsed = raw
                        .parse::<u64>()
                        .map_err(|_| format!("参数 --index 需要非负整数，实际收到: {raw}"))?;
                    Value::Number(parsed.into())
                }
                "argv" => {
                    let items: Vec<String> = serde_json::from_str(raw)
                        .map_err(|err| format!("参数 --argv 需要 JSON 字符串数组: {err}"))?;
                    Value::Array(items.into_iter().map(Value::String).collect())
                }
                _ => Value::String(raw.to_owned()),
            },
        };
        map.insert(key.to_owned(), value);
        idx += 1;
    }
    Ok(Value::Object(map))
}

pub(crate) fn command_listing() -> Value {
    json!({
        "commands": [
            { "name": "space.new", "args": ["name?", "folder?", "argv?", "machine?", "focus?"], "desc": "新建空间" },
            { "name": "space.close", "args": ["id?"], "desc": "关闭空间" },
            { "name": "space.rename", "args": ["id?", "name"], "desc": "重命名空间" },
            { "name": "space.select", "args": ["id?", "index?"], "desc": "切换空间" },
            { "name": "tab.new", "args": ["name?", "space?", "folder?", "argv?", "machine?", "focus?"], "desc": "新建标签页" },
            { "name": "tab.close", "args": ["id?"], "desc": "关闭标签页" },
            { "name": "tab.rename", "args": ["id?", "name"], "desc": "重命名标签页" },
            { "name": "tab.select", "args": ["id?", "index?"], "desc": "切换标签页" },
            { "name": "pane.split", "args": ["direction?", "pane?", "terminal?", "name?", "argv?", "folder?", "machine?", "focus?"], "desc": "默认向 right 分屏，可选 down" },
            { "name": "pane.close", "args": ["pane?"], "desc": "关闭窗格并结束对应终端" },
            { "name": "pane.focus", "args": ["pane?", "terminal?"], "desc": "聚焦指定窗格或终端" },
            { "name": "pane.zoom", "args": ["pane?"], "desc": "切换窗格最大化" },
            { "name": "pane.rename", "args": ["pane?", "name"], "desc": "重命名窗格" },
            { "name": "pane.swap", "args": ["pane?", "direction?", "target?"], "desc": "交换窗格位置" },
            { "name": "terminal.open", "args": ["place?", "argv?", "folder?", "name?", "machine?"], "desc": "在 tab/right/down/float 打开新终端" },
            { "name": "terminal.keep", "args": ["terminal", "place?"], "desc": "把后台存活的 herdr-core 终端收编为窗格" },
            { "name": "terminal.park", "args": ["terminal?", "pane?"], "desc": "移除窗格但保留 herdr-core 终端继续运行" },
            { "name": "terminal.peek", "args": ["terminal"], "desc": "用浮动窗格预览存活的 herdr-core 终端" },
        ]
    })
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ControlDispatchOutcome {
    pub(crate) mutated: bool,
    pub(crate) focus_clients: bool,
    pub(crate) reconcile_locations: bool,
}

fn control_do_outcome(app: &App, name: &str, args: &Value) -> ControlDispatchOutcome {
    let (focus_clients, reconcile_locations) = match name {
        "space.new" => (arg_bool(args, "focus", true), true),
        "tab.new" => {
            let focus = arg_bool(args, "focus", true);
            let targets_active_space = arg_str(args, "space")
                .is_none_or(|space| app.parse_workspace_id(space) == app.state.active);
            (focus && targets_active_space, true)
        }
        "space.close" | "tab.close" | "pane.close" | "terminal.park" | "pane.split" => {
            (false, true)
        }
        "space.select" | "tab.select" | "pane.focus" | "pane.zoom" => (true, false),
        "pane.swap" => (arg_str(args, "direction").is_some(), true),
        "terminal.open" => match arg_str(args, "place").unwrap_or("tab") {
            "tab" => {
                let focus = arg_bool(args, "focus", true);
                let targets_active_space = arg_str(args, "space")
                    .is_none_or(|space| app.parse_workspace_id(space) == app.state.active);
                (focus && targets_active_space, true)
            }
            "right" | "down" => (false, true),
            "float" => (true, true),
            _ => (false, false),
        },
        "terminal.keep" | "terminal.peek" => (true, true),
        _ => (false, false),
    };
    ControlDispatchOutcome {
        mutated: true,
        focus_clients,
        reconcile_locations,
    }
}

pub(crate) fn dispatch_control_request_with_outcome(
    app: &mut App,
    bridge: &mut CoreBridge,
    cmd: &Value,
) -> (Value, ControlDispatchOutcome) {
    if cmd.get("commands").and_then(Value::as_bool) == Some(true) {
        return (command_listing(), ControlDispatchOutcome::default());
    }
    if cmd.get("ls").and_then(Value::as_bool) == Some(true) {
        return (build_ls(app, bridge), ControlDispatchOutcome::default());
    }
    if cmd.get("status").and_then(Value::as_bool) == Some(true) {
        return (build_status(app, bridge), ControlDispatchOutcome::default());
    }
    if let Some(name) = cmd.get("do").and_then(Value::as_str) {
        let args = cmd.get("args").unwrap_or(&Value::Null);
        let outcome = control_do_outcome(app, name, args);
        return match dispatch_do(app, bridge, name, args) {
            Ok(result) => {
                app.state.mark_session_dirty();
                register_bridge_panes(app, bridge);
                (result, outcome)
            }
            Err(error) => (json!({ "error": error }), ControlDispatchOutcome::default()),
        };
    }
    (
        json!({ "error": "未知控制请求，支持 ls / status / commands / do" }),
        ControlDispatchOutcome::default(),
    )
}

#[cfg(test)]
pub(crate) fn dispatch_control_request(
    app: &mut App,
    bridge: &mut CoreBridge,
    cmd: &Value,
) -> Value {
    dispatch_control_request_with_outcome(app, bridge, cmd).0
}

fn build_ls(app: &App, bridge: &CoreBridge) -> Value {
    let mut spaces = Vec::new();
    for (ws_idx, ws) in app.state.workspaces.iter().enumerate() {
        let ws_focused = app.state.active == Some(ws_idx);
        let ws_name = ws.display_name_from_terminals(&app.state.terminals);
        let mut tabs = Vec::new();
        for (tab_idx, tab) in ws.tabs.iter().enumerate() {
            let tab_id = app
                .public_tab_id(ws_idx, tab_idx)
                .unwrap_or_else(|| format!("{}:t{}", ws.id, tab.number));
            let tab_focused = ws_focused && ws.active_tab_index() == tab_idx;
            let mut panes = Vec::new();
            for pane_id in tab.pane_ids() {
                let public_pane_id = app
                    .public_pane_id(ws_idx, pane_id)
                    .unwrap_or_else(|| format!("{}:p{}", ws.id, pane_id.raw()));
                let term_state = tab
                    .terminal_id(pane_id)
                    .and_then(|tid| app.state.terminals.get(tid));
                let rt = tab
                    .terminal_id(pane_id)
                    .and_then(|tid| app.terminal_runtimes.get(tid));
                let hc_addr = rt
                    .and_then(|r| r.herdr_core_address())
                    .or_else(|| bridge.address_for_pane(pane_id));
                let cwd = rt
                    .and_then(|r| r.follow_cwd())
                    .or_else(|| term_state.map(|t| t.cwd.clone()))
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let floating = tab.floating.contains(pane_id);
                let pinned = tab.floating.get(pane_id).is_some_and(|entry| entry.pinned);
                panes.push(json!({
                    "pane_id": public_pane_id,
                    "terminal": hc_addr,
                    "name": term_state.and_then(|t| t.manual_label.as_deref()),
                    "cwd": cwd,
                    "focused": tab_focused && tab.focused_pane() == pane_id,
                    "floating": floating,
                    "pinned": pinned,
                }));
            }
            tabs.push(json!({
                "id": tab_id,
                "index": tab_idx + 1,
                "name": tab.custom_name.clone().unwrap_or_else(|| (tab_idx + 1).to_string()),
                "focused": tab_focused,
                "zoomed": tab.zoomed,
                "panes": panes,
            }));
        }
        spaces.push(json!({
            "id": ws.id,
            "index": ws_idx + 1,
            "name": ws_name,
            "cwd": ws.identity_cwd.to_string_lossy().into_owned(),
            "focused": ws_focused,
            "tabs": tabs,
        }));
    }
    json!({ "spaces": spaces })
}

fn build_status(app: &App, bridge: &CoreBridge) -> Value {
    let focused_ws = app.state.active;
    let focused_space = focused_ws
        .and_then(|idx| app.state.workspaces.get(idx))
        .map(|ws| ws.id.clone());
    let focused_tab = focused_ws.and_then(|ws_idx| {
        let ws = app.state.workspaces.get(ws_idx)?;
        app.public_tab_id(ws_idx, ws.active_tab_index())
    });
    let focused_pane_raw =
        focused_ws.and_then(|ws_idx| app.state.workspaces.get(ws_idx)?.focused_pane_id());
    let focused_pane = focused_ws
        .zip(focused_pane_raw)
        .and_then(|(ws_idx, pane_id)| app.public_pane_id(ws_idx, pane_id));
    let focused_terminal = focused_pane_raw
        .and_then(|pane_id| bridge.address_for_pane(pane_id))
        .map(str::to_owned);
    let zoomed = focused_ws
        .and_then(|ws_idx| app.state.workspaces.get(ws_idx)?.active_tab())
        .is_some_and(|tab| tab.zoomed);
    let hello = bridge.client().hello_info();
    json!({
        "focused_space": focused_space,
        "focused_tab": focused_tab,
        "focused_pane": focused_pane,
        "focused_terminal": focused_terminal,
        "zoomed": zoomed,
        "layout_version": bridge.layout_version(),
        "core": {
            "id": hello.core.id,
            "name": hello.core.name,
            "version": hello.version,
        }
    })
}

/// 仅在内存中刷新窗格与 `herdr-core` 地址映射；网络 `where` 标签同步由主循环异步投递给后台任务。
pub(crate) fn register_bridge_panes(app: &App, bridge: &mut CoreBridge) {
    for ws in &app.state.workspaces {
        for tab in &ws.tabs {
            for pane_id in tab.pane_ids() {
                if let Some(addr) = tab
                    .terminal_id(pane_id)
                    .and_then(|tid| app.terminal_runtimes.get(tid))
                    .and_then(|rt| rt.herdr_core_address())
                    .map(str::to_owned)
                {
                    bridge.register_pane(pane_id, addr);
                }
            }
        }
    }
}

fn arg_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

fn arg_bool(args: &Value, key: &str, default: bool) -> bool {
    args.get(key).and_then(Value::as_bool).unwrap_or(default)
}

fn arg_argv(args: &Value) -> Option<Vec<String>> {
    let arr = args.get("argv")?.as_array()?;
    let items: Vec<String> = arr
        .iter()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect();
    (!items.is_empty()).then_some(items)
}

fn parse_split_direction(raw: &str) -> Result<Direction, String> {
    match raw {
        "right" | "vertical" => Ok(Direction::Horizontal),
        "down" | "horizontal" => Ok(Direction::Vertical),
        other => Err(format!("不支持的 direction: {other}（可选 right / down）")),
    }
}

fn parse_nav_direction(raw: &str) -> Result<NavDirection, String> {
    match raw {
        "left" => Ok(NavDirection::Left),
        "right" => Ok(NavDirection::Right),
        "up" => Ok(NavDirection::Up),
        "down" => Ok(NavDirection::Down),
        other => Err(format!("不支持的方向: {other}")),
    }
}

fn resolve_pane_target(
    app: &App,
    bridge: &CoreBridge,
    args: &Value,
) -> Result<(usize, usize, PaneId), String> {
    if let Some(pane_str) = arg_str(args, "pane") {
        let (ws_idx, pane_id) = app
            .parse_pane_id(pane_str)
            .ok_or_else(|| format!("找不到窗格 {pane_str}"))?;
        let tab_idx = app.state.workspaces[ws_idx]
            .find_tab_index_for_pane(pane_id)
            .ok_or_else(|| format!("窗格 {pane_str} 不在任何标签页中"))?;
        return Ok((ws_idx, tab_idx, pane_id));
    }
    if let Some(term_addr) = arg_str(args, "terminal") {
        if let Some(pane_id) = bridge.pane_for_address(term_addr) {
            for (ws_idx, ws) in app.state.workspaces.iter().enumerate() {
                if let Some(tab_idx) = ws.find_tab_index_for_pane(pane_id) {
                    return Ok((ws_idx, tab_idx, pane_id));
                }
            }
        }
        return Err(format!("找不到终端 {term_addr} 对应的窗格"));
    }
    let ws_idx = app
        .state
        .active
        .ok_or_else(|| "当前没有活跃空间".to_owned())?;
    let tab_idx = app.state.workspaces[ws_idx].active_tab_index();
    let pane_id = app.state.workspaces[ws_idx]
        .focused_pane_id()
        .ok_or_else(|| "当前没有聚焦窗格".to_owned())?;
    Ok((ws_idx, tab_idx, pane_id))
}

fn resolve_cwd(
    app: &App,
    ws_idx: usize,
    args: &Value,
    target_machine: Option<&str>,
    source_pane: Option<PaneId>,
) -> PathBuf {
    if let Some(folder) = arg_str(args, "folder") {
        return crate::worktree::expand_tilde_path(folder);
    }
    if let Some(machine) = target_machine {
        let pane_id = source_pane.or_else(|| app.state.workspaces.get(ws_idx)?.focused_pane_id());
        return pane_id
            .and_then(|id| app.pane_cwd_for_machine(ws_idx, id, Some(machine)))
            .unwrap_or_default();
    }
    let follow_cwd = match source_pane {
        Some(id) => app.launch_cwd_for_pane_in_workspace(ws_idx, id),
        None => app.focused_pane_cwd_in_workspace(ws_idx),
    };
    app.resolve_local_spawn_cwd(Some(ws_idx), follow_cwd)
}

fn focus_pane_in_app(app: &mut App, ws_idx: usize, tab_idx: usize, pane_id: PaneId) {
    let previous_focus = app.state.current_pane_focus_target();
    if app.state.switch_workspace_tab(ws_idx, tab_idx) {
        if let Some(tab) = app
            .state
            .workspaces
            .get_mut(ws_idx)
            .and_then(|ws| ws.tabs.get_mut(tab_idx))
        {
            tab.focus_pane(pane_id);
        }
        let current_focus = app.state.current_pane_focus_target();
        if previous_focus != current_focus {
            app.state.previous_pane_focus = previous_focus;
        }
        app.state.mode = Mode::Terminal;
    }
}

// 参数与 TerminalRuntime::attach_herdr_core 一一对应，便于异步 task 脱离 App 执行网络 attach。
#[allow(clippy::too_many_arguments)]
pub(crate) async fn prepare_live_terminal_attach(
    client: herdr_core_client::HerdrCoreClient,
    pane_id: PaneId,
    address: &str,
    rows: u16,
    cols: u16,
    scrollback_limit_bytes: usize,
    host_terminal_theme: crate::terminal_theme::TerminalTheme,
    events: mpsc::Sender<crate::events::AppEvent>,
    render_notify: std::sync::Arc<tokio::sync::Notify>,
    render_dirty: std::sync::Arc<crate::render_signal::RenderSignal>,
) -> Result<(TerminalState, TerminalRuntime), String> {
    let record = client
        .terminal_get(address)
        .await
        .map_err(|err| format!("查询终端 {address} 失败: {err}"))?;
    if !record.is_live() {
        return Err(format!("终端 {address} 已结束，无法接入窗格"));
    }
    let cwd = {
        let effective = record.effective_cwd();
        if effective.is_empty() {
            std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"))
        } else {
            PathBuf::from(effective)
        }
    };
    let runtime = TerminalRuntime::attach_herdr_core(
        pane_id,
        client,
        &record.address,
        rows,
        cols,
        scrollback_limit_bytes,
        host_terminal_theme,
        None,
        events,
        render_notify,
        render_dirty,
        AgentDetection::Enabled,
    )
    .await
    .map_err(|err| format!("attach 终端 {address} 失败: {err}"))?;

    let terminal_id = TerminalId::alloc();
    let terminal = TerminalState::new(terminal_id, cwd)
        .with_remote_machine(runtime.herdr_core_machine().map(str::to_owned));
    Ok((terminal, runtime))
}

/// 若终端已挂载在现有窗格中则直接聚焦复用，并返回对应响应。
pub(crate) fn focus_existing_terminal_pane(
    app: &mut App,
    bridge: &CoreBridge,
    addr: &str,
) -> Option<Value> {
    let existing_pane = bridge.pane_for_address(addr)?;
    for (ws_idx, ws) in app.state.workspaces.iter().enumerate() {
        if let Some(tab_idx) = ws.find_tab_index_for_pane(existing_pane) {
            focus_pane_in_app(app, ws_idx, tab_idx, existing_pane);
            return Some(json!({
                "ok": true,
                "pane": app.public_pane_id(ws_idx, existing_pane),
                "terminal": addr,
                "reused": true,
            }));
        }
    }
    None
}

/// 将异步准备完成的终端运行时同步挂载到当前活跃空间中。
pub(crate) fn mount_attached_terminal(
    app: &mut App,
    bridge: &mut CoreBridge,
    new_pane_id: PaneId,
    terminal: TerminalState,
    runtime: TerminalRuntime,
    place: &str,
) -> Result<Value, String> {
    let addr = runtime
        .herdr_core_address()
        .map(str::to_owned)
        .unwrap_or_default();
    if let Some(reused) = focus_existing_terminal_pane(app, bridge, &addr) {
        runtime.detach();
        return Ok(reused);
    }
    let Some(ws_idx) = app.state.active else {
        runtime.detach();
        return Err("当前没有活跃空间".to_owned());
    };
    let terminal_id = terminal.id.clone();
    match place {
        "tab" => {
            let next_num = app.state.workspaces[ws_idx].next_tab_number();
            let tab = Tab::from_existing_runtime(
                next_num,
                new_pane_id,
                terminal_id.clone(),
                app.event_tx.clone(),
                app.render_notify.clone(),
                app.render_dirty.clone(),
            );
            app.terminal_runtimes.insert(terminal_id.clone(), runtime);
            app.state.terminals.insert(terminal_id, terminal);
            let tab_idx = app.state.workspaces[ws_idx].push_tab(tab, true);
            register_bridge_panes(app, bridge);
            app.state.mark_session_dirty();
            Ok(json!({
                "ok": true,
                "tab": app.public_tab_id(ws_idx, tab_idx),
                "pane": app.public_pane_id(ws_idx, new_pane_id),
                "terminal": addr,
            }))
        }
        "right" | "down" => {
            let dir = match parse_split_direction(place) {
                Ok(dir) => dir,
                Err(err) => {
                    runtime.detach();
                    return Err(err);
                }
            };
            let tab_idx = app.state.workspaces[ws_idx].active_tab_index();
            let target = app.state.workspaces[ws_idx].tabs[tab_idx].focused_pane();
            if !app.state.workspaces[ws_idx].tabs[tab_idx].split_pane_with_existing_runtime(
                target,
                new_pane_id,
                dir,
                terminal_id.clone(),
                true,
            ) {
                runtime.detach();
                return Err("分屏收编终端失败".into());
            }
            app.state.workspaces[ws_idx].register_public_pane(new_pane_id);
            app.terminal_runtimes.insert(terminal_id.clone(), runtime);
            app.state.terminals.insert(terminal_id, terminal);
            register_bridge_panes(app, bridge);
            app.state.mark_session_dirty();
            Ok(json!({
                "ok": true,
                "pane": app.public_pane_id(ws_idx, new_pane_id),
                "terminal": addr,
            }))
        }
        "float" => {
            let tab_idx = app.state.workspaces[ws_idx].active_tab_index();
            if !app.state.workspaces[ws_idx].tabs[tab_idx].add_floating_pane_with_existing_runtime(
                new_pane_id,
                terminal_id.clone(),
                None,
                false,
                true,
            ) {
                runtime.detach();
                return Err("以浮窗收编终端失败".into());
            }
            app.state.workspaces[ws_idx].register_public_pane(new_pane_id);
            app.terminal_runtimes.insert(terminal_id.clone(), runtime);
            app.state.terminals.insert(terminal_id, terminal);
            register_bridge_panes(app, bridge);
            app.state.mark_session_dirty();
            Ok(json!({
                "ok": true,
                "pane": app.public_pane_id(ws_idx, new_pane_id),
                "terminal": addr,
                "floating": true,
            }))
        }
        other => {
            runtime.detach();
            Err(format!("不支持的 place: {other}"))
        }
    }
}

fn attach_live_terminal(
    app: &App,
    bridge: &CoreBridge,
    pane_id: PaneId,
    address: &str,
    rows: u16,
    cols: u16,
) -> Result<(TerminalState, TerminalRuntime), String> {
    let handle = tokio::runtime::Handle::try_current()
        .map_err(|err| format!("缺少 tokio runtime: {err}"))?;
    let client = bridge.client().clone();
    tokio::task::block_in_place(|| {
        handle.block_on(prepare_live_terminal_attach(
            client,
            pane_id,
            address,
            rows,
            cols,
            app.state.pane_scrollback_limit_bytes,
            app.state.host_terminal_theme,
            app.event_tx.clone(),
            app.render_notify.clone(),
            app.render_dirty.clone(),
        ))
    })
}

fn detach_or_close_pane(
    app: &mut App,
    bridge: &mut CoreBridge,
    ws_idx: usize,
    tab_idx: usize,
    pane_id: PaneId,
    kill_remote: bool,
) -> Result<Option<String>, String> {
    let terminal_id = app.state.workspaces[ws_idx].tabs[tab_idx]
        .terminal_id(pane_id)
        .cloned()
        .ok_or_else(|| "窗格没有绑定终端".to_owned())?;
    let addr = bridge
        .address_for_pane(pane_id)
        .map(str::to_owned)
        .or_else(|| {
            app.terminal_runtimes
                .get(&terminal_id)
                .and_then(|rt| rt.herdr_core_address())
                .map(str::to_owned)
        });
    if app.state.workspaces[ws_idx].tabs[tab_idx].pane_count() <= 1 {
        app.state.workspaces[ws_idx].tabs.remove(tab_idx);
        app.state.workspaces[ws_idx].unregister_pane(pane_id);
        cleanup_after_tab_removed(app, ws_idx, tab_idx);
    } else {
        app.state.workspaces[ws_idx].tabs[tab_idx]
            .remove_pane(pane_id)
            .ok_or_else(|| "移除窗格失败".to_owned())?;
        app.state.workspaces[ws_idx].unregister_pane(pane_id);
    }
    if let Some(rt) = app.terminal_runtimes.remove(&terminal_id) {
        if kill_remote {
            rt.shutdown();
        } else {
            // 关键不变量：park 只断流保留远端终端存活，绝不调用 shutdown。
            rt.detach();
        }
    }
    app.state.terminals.remove(&terminal_id);
    bridge.unregister_pane(pane_id);
    app.state.remove_plugin_pane_records([pane_id]);
    Ok(addr)
}

/// 按内部 `PaneId` 将窗格退回 `herdr-core` 后台游离态（仅断开 attach 流，保留远端进程继续运行）。
pub(crate) fn park_pane_by_id(
    app: &mut App,
    bridge: &mut CoreBridge,
    pane_id: PaneId,
) -> Result<Option<String>, String> {
    let location = app
        .state
        .workspaces
        .iter()
        .enumerate()
        .find_map(|(ws_idx, ws)| {
            ws.find_tab_index_for_pane(pane_id)
                .map(|tab_idx| (ws_idx, tab_idx))
        });
    let Some((ws_idx, tab_idx)) = location else {
        return Err(format!("找不到窗格 {}", pane_id.raw()));
    };
    let addr = detach_or_close_pane(app, bridge, ws_idx, tab_idx, pane_id, false)?;
    app.state.mark_session_dirty();
    Ok(addr)
}

/// 按公开窗格 ID（如 `w1:p2`）将窗格退回 `herdr-core` 后台游离态。
pub(crate) fn park_pane_by_public_id(
    app: &mut App,
    bridge: &mut CoreBridge,
    public_pane_id: &str,
) -> Result<(PaneId, Option<String>), String> {
    let Some((ws_idx, pane_id)) = app.parse_pane_id(public_pane_id) else {
        return Err(format!("找不到窗格 {public_pane_id}"));
    };
    let Some(tab_idx) = app.state.workspaces[ws_idx].find_tab_index_for_pane(pane_id) else {
        return Err(format!("找不到窗格 {public_pane_id}"));
    };
    let addr = detach_or_close_pane(app, bridge, ws_idx, tab_idx, pane_id, false)?;
    app.state.mark_session_dirty();
    Ok((pane_id, addr))
}

fn cleanup_after_tab_removed(app: &mut App, ws_idx: usize, removed_tab_idx: usize) {
    if app.state.workspaces[ws_idx].tabs.is_empty() {
        app.state.workspaces.remove(ws_idx);
        if app.state.workspaces.is_empty() {
            app.state.active = None;
            app.state.selected = 0;
        } else {
            let next_ws = ws_idx.min(app.state.workspaces.len() - 1);
            app.state.active = Some(next_ws);
            app.state.selected = next_ws;
        }
        return;
    }
    let ws = &mut app.state.workspaces[ws_idx];
    let current = ws.active_tab_index();
    let next_tab = if removed_tab_idx < current {
        current - 1
    } else {
        current.min(ws.tabs.len() - 1)
    };
    ws.switch_tab(next_tab);
}

fn dispatch_do(
    app: &mut App,
    bridge: &mut CoreBridge,
    name: &str,
    args: &Value,
) -> Result<Value, String> {
    match name {
        "space.new" => {
            let machine = arg_str(args, "machine").map(str::to_owned);
            let cwd = if let Some(folder) = arg_str(args, "folder") {
                crate::worktree::expand_tilde_path(folder)
            } else if machine.is_some() {
                PathBuf::new()
            } else {
                std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"))
            };
            let focus = arg_bool(args, "focus", true);
            let argv = arg_argv(args);
            let ws_idx = crate::terminal::with_target_machine(machine, || {
                if let Some(argv) = argv.as_deref() {
                    app.create_workspace_with_argv(cwd, focus, argv)
                } else {
                    app.create_workspace_with_options(cwd, focus)
                }
            })
            .map_err(|err| format!("创建空间失败: {err}"))?;
            if let Some(space_name) = arg_str(args, "name") {
                app.state.workspaces[ws_idx].set_custom_name(space_name.to_owned());
            }
            let ws = &app.state.workspaces[ws_idx];
            let pane_id = ws.tabs[0].root_pane;
            let public_pane_id = app.public_pane_id(ws_idx, pane_id);
            let term_addr = ws.tabs[0]
                .terminal_id(pane_id)
                .and_then(|tid| app.terminal_runtimes.get(tid))
                .and_then(|rt| rt.herdr_core_address())
                .map(str::to_owned);
            Ok(json!({
                "ok": true,
                "space": ws.id,
                "tab": app.public_tab_id(ws_idx, 0),
                "pane": public_pane_id,
                "terminal": term_addr,
            }))
        }
        "space.close" => {
            let ws_idx = if let Some(id) = arg_str(args, "id") {
                app.parse_workspace_id(id)
                    .ok_or_else(|| format!("找不到空间 {id}"))?
            } else {
                app.state
                    .active
                    .ok_or_else(|| "当前没有活跃空间".to_owned())?
            };
            let id = app.state.workspaces[ws_idx].id.clone();
            let pane_ids = app.state.pane_ids_for_workspace(ws_idx);
            app.state.close_workspaces(vec![ws_idx]);
            app.shutdown_detached_terminal_runtimes();
            for pane_id in &pane_ids {
                bridge.unregister_pane(*pane_id);
            }
            app.state.remove_plugin_pane_records(pane_ids);
            Ok(json!({ "ok": true, "space": id }))
        }
        "space.rename" => {
            let new_name = args
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| "缺少 name 参数".to_owned())?;
            let ws_idx = if let Some(id) = arg_str(args, "id") {
                app.parse_workspace_id(id)
                    .ok_or_else(|| format!("找不到空间 {id}"))?
            } else {
                app.state
                    .active
                    .ok_or_else(|| "当前没有活跃空间".to_owned())?
            };
            app.state.workspaces[ws_idx].set_custom_name(new_name.to_owned());
            Ok(json!({ "ok": true, "space": app.state.workspaces[ws_idx].id }))
        }
        "space.select" => {
            let ws_idx = if let Some(id) = arg_str(args, "id") {
                app.parse_workspace_id(id)
                    .ok_or_else(|| format!("找不到空间 {id}"))?
            } else if let Some(index) = args.get("index").and_then(Value::as_u64) {
                let idx = (index as usize).saturating_sub(1);
                if idx >= app.state.workspaces.len() {
                    return Err(format!("空间序号越界: {index}"));
                }
                idx
            } else {
                return Err("请提供 id 或 index".into());
            };
            app.state.switch_workspace(ws_idx);
            Ok(json!({ "ok": true, "space": app.state.workspaces[ws_idx].id }))
        }
        "tab.new" => {
            let ws_idx = if let Some(space) = arg_str(args, "space") {
                app.parse_workspace_id(space)
                    .ok_or_else(|| format!("找不到空间 {space}"))?
            } else {
                app.state
                    .active
                    .ok_or_else(|| "当前没有活跃空间".to_owned())?
            };
            let machine = arg_str(args, "machine").map(str::to_owned);
            let cwd = resolve_cwd(app, ws_idx, args, machine.as_deref(), None);
            let focus = arg_bool(args, "focus", true);
            let (rows, cols) = app.state.new_pane_size(crate::ui::NewPanePlacement::Alone);
            let shell_config = PaneShellConfig::new(&app.state.default_shell, app.state.shell_mode);
            let launch_env = PaneLaunchEnv::default();
            let argv = arg_argv(args);
            let next_num = app.state.workspaces[ws_idx].next_tab_number();
            let (mut tab, terminal, runtime) =
                crate::terminal::with_target_machine(machine, || {
                    if let Some(argv) = argv.as_deref() {
                        Tab::new_argv_command(
                            next_num,
                            cwd,
                            rows,
                            cols,
                            argv,
                            app.state.pane_scrollback_limit_bytes,
                            app.state.host_terminal_theme,
                            None,
                            &launch_env,
                            app.event_tx.clone(),
                            app.render_notify.clone(),
                            app.render_dirty.clone(),
                        )
                    } else {
                        Tab::new(
                            next_num,
                            cwd,
                            rows,
                            cols,
                            app.state.pane_scrollback_limit_bytes,
                            app.state.host_terminal_theme,
                            None,
                            shell_config,
                            &launch_env,
                            app.event_tx.clone(),
                            app.render_notify.clone(),
                            app.render_dirty.clone(),
                        )
                    }
                })
                .map_err(|err| format!("创建标签页失败: {err}"))?;
            if let Some(tab_name) = arg_str(args, "name") {
                tab.set_custom_name(tab_name.to_owned());
            }
            let root_pane = tab.root_pane;
            let addr = runtime.herdr_core_address().map(str::to_owned);
            app.terminal_runtimes.insert(terminal.id.clone(), runtime);
            app.state.terminals.insert(terminal.id.clone(), terminal);
            let tab_idx = app.state.workspaces[ws_idx].push_tab(tab, focus);
            Ok(json!({
                "ok": true,
                "tab": app.public_tab_id(ws_idx, tab_idx),
                "pane": app.public_pane_id(ws_idx, root_pane),
                "terminal": addr,
            }))
        }
        "tab.close" => {
            let (ws_idx, tab_idx) = if let Some(id) = arg_str(args, "id") {
                app.parse_tab_id(id)
                    .ok_or_else(|| format!("找不到标签页 {id}"))?
            } else {
                let ws_idx = app
                    .state
                    .active
                    .ok_or_else(|| "当前没有活跃空间".to_owned())?;
                (ws_idx, app.state.workspaces[ws_idx].active_tab_index())
            };
            let removed = app.state.workspaces[ws_idx].tabs.remove(tab_idx);
            let closed_panes = removed.pane_ids();
            for pane_id in &closed_panes {
                app.state.workspaces[ws_idx].unregister_pane(*pane_id);
                if let Some(tid) = removed.terminal_id(*pane_id) {
                    if let Some(rt) = app.terminal_runtimes.remove(tid) {
                        rt.shutdown();
                    }
                    app.state.terminals.remove(tid);
                }
                bridge.unregister_pane(*pane_id);
            }
            app.state.remove_plugin_pane_records(closed_panes);
            cleanup_after_tab_removed(app, ws_idx, tab_idx);
            Ok(json!({ "ok": true }))
        }
        "tab.rename" => {
            let new_name = args
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| "缺少 name 参数".to_owned())?;
            let (ws_idx, tab_idx) = if let Some(id) = arg_str(args, "id") {
                app.parse_tab_id(id)
                    .ok_or_else(|| format!("找不到标签页 {id}"))?
            } else {
                let ws_idx = app
                    .state
                    .active
                    .ok_or_else(|| "当前没有活跃空间".to_owned())?;
                (ws_idx, app.state.workspaces[ws_idx].active_tab_index())
            };
            let tab = &mut app.state.workspaces[ws_idx].tabs[tab_idx];
            if new_name.trim().is_empty() {
                tab.clear_custom_name();
            } else {
                tab.set_custom_name(new_name.to_owned());
            }
            Ok(json!({ "ok": true, "tab": app.public_tab_id(ws_idx, tab_idx) }))
        }
        "tab.select" => {
            let (ws_idx, tab_idx) = if let Some(id) = arg_str(args, "id") {
                app.parse_tab_id(id)
                    .ok_or_else(|| format!("找不到标签页 {id}"))?
            } else if let Some(index) = args.get("index").and_then(Value::as_u64) {
                let ws_idx = app
                    .state
                    .active
                    .ok_or_else(|| "当前没有活跃空间".to_owned())?;
                let idx = (index as usize).saturating_sub(1);
                if idx >= app.state.workspaces[ws_idx].tabs.len() {
                    return Err(format!("标签页序号越界: {index}"));
                }
                (ws_idx, idx)
            } else {
                return Err("请提供 id 或 index".into());
            };
            app.state.switch_workspace_tab(ws_idx, tab_idx);
            Ok(json!({ "ok": true, "tab": app.public_tab_id(ws_idx, tab_idx) }))
        }
        "pane.split" => {
            let dir_raw = arg_str(args, "direction").unwrap_or("right");
            let direction = parse_split_direction(dir_raw)?;
            let focus = arg_bool(args, "focus", true);
            let (ws_idx, tab_idx, target_pane) = resolve_pane_target(app, bridge, args)?;
            let machine = arg_str(args, "machine").map(str::to_owned);
            let cwd = resolve_cwd(app, ws_idx, args, machine.as_deref(), Some(target_pane));
            let (rows, cols) = app.state.new_pane_size(crate::ui::NewPanePlacement::Split {
                ws_idx,
                target: target_pane,
                direction,
                ratio: 0.5,
            });
            let launch_env = PaneLaunchEnv::default();
            let shell_config = PaneShellConfig::new(&app.state.default_shell, app.state.shell_mode);
            let argv = arg_argv(args);
            let created = crate::terminal::with_target_machine(machine, || {
                if let Some(argv) = argv.as_deref() {
                    app.state.workspaces[ws_idx].tabs[tab_idx].split_pane_argv(
                        target_pane,
                        focus,
                        direction,
                        None,
                        rows,
                        cols,
                        Some(cwd),
                        argv,
                        &launch_env,
                        app.state.pane_scrollback_limit_bytes,
                        app.state.host_terminal_theme,
                        None,
                    )
                } else {
                    app.state.workspaces[ws_idx].tabs[tab_idx].split_pane_shell(
                        target_pane,
                        focus,
                        direction,
                        None,
                        rows,
                        cols,
                        Some(cwd),
                        app.state.pane_scrollback_limit_bytes,
                        app.state.host_terminal_theme,
                        None,
                        shell_config,
                        &launch_env,
                    )
                }
            })
            .map_err(|err| format!("分屏失败: {err}"))?;
            let mut terminal = created.terminal;
            if let Some(pane_name) = arg_str(args, "name") {
                terminal.set_manual_label(pane_name.to_owned());
            }
            app.state.workspaces[ws_idx].register_public_pane(created.pane_id);
            let addr = created.runtime.herdr_core_address().map(str::to_owned);
            app.terminal_runtimes
                .insert(terminal.id.clone(), created.runtime);
            app.state.terminals.insert(terminal.id.clone(), terminal);
            Ok(json!({
                "ok": true,
                "pane": app.public_pane_id(ws_idx, created.pane_id),
                "terminal": addr,
            }))
        }
        "pane.close" => {
            let (ws_idx, tab_idx, pane_id) = resolve_pane_target(app, bridge, args)?;
            detach_or_close_pane(app, bridge, ws_idx, tab_idx, pane_id, true)?;
            Ok(json!({ "ok": true }))
        }
        "pane.focus" => {
            let (ws_idx, tab_idx, pane_id) = resolve_pane_target(app, bridge, args)?;
            focus_pane_in_app(app, ws_idx, tab_idx, pane_id);
            Ok(json!({
                "ok": true,
                "pane": app.public_pane_id(ws_idx, pane_id),
                "terminal": bridge.address_for_pane(pane_id),
            }))
        }
        "pane.zoom" => {
            let (ws_idx, tab_idx, pane_id) = resolve_pane_target(app, bridge, args)?;
            focus_pane_in_app(app, ws_idx, tab_idx, pane_id);
            app.state.workspaces[ws_idx].tabs[tab_idx].zoomed =
                !app.state.workspaces[ws_idx].tabs[tab_idx].zoomed;
            Ok(json!({
                "ok": true,
                "zoomed": app.state.workspaces[ws_idx].tabs[tab_idx].zoomed,
            }))
        }
        "pane.rename" => {
            let new_name = args
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| "缺少 name 参数".to_owned())?;
            let (ws_idx, tab_idx, pane_id) = resolve_pane_target(app, bridge, args)?;
            let tid = app.state.workspaces[ws_idx].tabs[tab_idx]
                .terminal_id(pane_id)
                .cloned()
                .ok_or_else(|| "窗格没有绑定终端".to_owned())?;
            if let Some(term) = app.state.terminals.get_mut(&tid) {
                if new_name.trim().is_empty() {
                    term.clear_manual_label();
                } else {
                    term.set_manual_label(new_name.to_owned());
                }
            }
            Ok(json!({ "ok": true, "pane": app.public_pane_id(ws_idx, pane_id) }))
        }
        "pane.swap" => {
            let (ws_idx, tab_idx, pane_id) = resolve_pane_target(app, bridge, args)?;
            if let Some(dir_raw) = arg_str(args, "direction") {
                let dir = parse_nav_direction(dir_raw)?;
                focus_pane_in_app(app, ws_idx, tab_idx, pane_id);
                let ok = app.state.swap_pane(dir);
                return Ok(json!({ "ok": ok }));
            }
            if let Some(target_str) = arg_str(args, "target") {
                let (t_ws, target_id) = app
                    .parse_pane_id(target_str)
                    .ok_or_else(|| format!("找不到目标窗格 {target_str}"))?;
                if t_ws != ws_idx {
                    return Err("pane.swap target 必须在同一标签页内".into());
                }
                let ok = app.state.workspaces[ws_idx].tabs[tab_idx].swap_panes(pane_id, target_id);
                return Ok(json!({ "ok": ok }));
            }
            Err("pane.swap 需要提供 direction 或 target".into())
        }
        "terminal.open" => {
            let place = arg_str(args, "place").unwrap_or("tab");
            match place {
                "tab" => dispatch_do(app, bridge, "tab.new", args),
                "right" | "down" => {
                    let mut split_args = args.clone();
                    if let Some(obj) = split_args.as_object_mut() {
                        obj.insert("direction".into(), Value::String(place.to_owned()));
                    }
                    dispatch_do(app, bridge, "pane.split", &split_args)
                }
                "float" => {
                    let ws_idx = app
                        .state
                        .active
                        .ok_or_else(|| "当前没有活跃空间".to_owned())?;
                    let tab_idx = app.state.workspaces[ws_idx].active_tab_index();
                    let machine = arg_str(args, "machine").map(str::to_owned);
                    let cwd = resolve_cwd(app, ws_idx, args, machine.as_deref(), None);
                    let (rows, cols) = app.state.new_pane_size(crate::ui::NewPanePlacement::Alone);
                    let argv = arg_argv(args);
                    let created = crate::terminal::with_target_machine(machine, || {
                        if let Some(argv) = argv.as_deref() {
                            app.state.workspaces[ws_idx].tabs[tab_idx].create_floating_pane_argv(
                                true,
                                rows,
                                cols,
                                Some(cwd),
                                argv,
                                app.state.pane_scrollback_limit_bytes,
                                app.state.host_terminal_theme,
                                None,
                                PaneShellConfig::new(
                                    &app.state.default_shell,
                                    app.state.shell_mode,
                                ),
                                &PaneLaunchEnv::default(),
                            )
                        } else {
                            app.state.workspaces[ws_idx].tabs[tab_idx].create_floating_pane_shell(
                                true,
                                rows,
                                cols,
                                Some(cwd),
                                app.state.pane_scrollback_limit_bytes,
                                app.state.host_terminal_theme,
                                None,
                                PaneShellConfig::new(
                                    &app.state.default_shell,
                                    app.state.shell_mode,
                                ),
                                &PaneLaunchEnv::default(),
                            )
                        }
                    })
                    .map_err(|err| format!("创建浮动窗格失败: {err}"))?;
                    let mut terminal = created.terminal;
                    if let Some(pane_name) = arg_str(args, "name") {
                        terminal.set_manual_label(pane_name.to_owned());
                    }
                    app.state.workspaces[ws_idx].register_public_pane(created.pane_id);
                    let addr = created.runtime.herdr_core_address().map(str::to_owned);
                    app.terminal_runtimes
                        .insert(terminal.id.clone(), created.runtime);
                    app.state.terminals.insert(terminal.id.clone(), terminal);
                    Ok(json!({
                        "ok": true,
                        "pane": app.public_pane_id(ws_idx, created.pane_id),
                        "terminal": addr,
                        "floating": true,
                    }))
                }
                other => Err(format!("不支持的 place: {other}")),
            }
        }
        "terminal.keep" => {
            let addr = arg_str(args, "terminal")
                .ok_or_else(|| "terminal.keep 需要提供 terminal 地址".to_owned())?;
            let place = arg_str(args, "place").unwrap_or("tab");
            if let Some(reused) = focus_existing_terminal_pane(app, bridge, addr) {
                return Ok(reused);
            }
            if app.state.active.is_none() {
                return Err("当前没有活跃空间".to_owned());
            }
            let (rows, cols) = app.state.new_pane_size(crate::ui::NewPanePlacement::Alone);
            let new_pane_id = PaneId::alloc();
            let (terminal, runtime) =
                attach_live_terminal(app, bridge, new_pane_id, addr, rows, cols)?;
            mount_attached_terminal(app, bridge, new_pane_id, terminal, runtime, place)
        }
        "terminal.park" => {
            let (ws_idx, tab_idx, pane_id) = resolve_pane_target(app, bridge, args)?;
            let addr = detach_or_close_pane(app, bridge, ws_idx, tab_idx, pane_id, false)?;
            Ok(json!({ "ok": true, "terminal": addr, "parked": true }))
        }
        "terminal.peek" => {
            let addr = arg_str(args, "terminal")
                .ok_or_else(|| "terminal.peek 需要提供 terminal 地址".to_owned())?;
            let peek_args = json!({ "terminal": addr, "place": "float" });
            dispatch_do(app, bridge, "terminal.keep", &peek_args)
        }
        other => Err(format!("未知命令: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core_bridge::{capture_tui_layout_doc, restore_from_tui_layout_doc, CoreBridge};
    use crate::terminal::{install_herdr_core_backend, HerdrCoreBackend};
    use herdr_core_client::{ConnectConfig, InitialSize, RunParams, WHERE_LABEL_KEY};
    use std::process::Command;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Instant;

    static TEST_COUNTER: AtomicU32 = AtomicU32::new(1);

    struct IsolatedHc {
        root: PathBuf,
        session: String,
        env: Vec<(String, String)>,
    }

    impl IsolatedHc {
        fn new() -> Option<Self> {
            let probe = Command::new("hc").arg("--version").output();
            if !matches!(probe, Ok(out) if out.status.success()) {
                eprintln!("未在 PATH 中找到 hc，跳过 tui_control 集成测试");
                return None;
            }
            let seq = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            let root = PathBuf::from(format!("/tmp/hct3-{}-{seq}", std::process::id()));
            let state = root.join("s");
            let config = root.join("c");
            let runtime = root.join("r");
            std::fs::create_dir_all(&state).unwrap();
            std::fs::create_dir_all(&config).unwrap();
            std::fs::create_dir_all(&runtime).unwrap();
            let session = format!("c{seq}");
            let env = vec![
                ("HC_SESSION".into(), session.clone()),
                (
                    "XDG_STATE_HOME".into(),
                    state.to_string_lossy().into_owned(),
                ),
                (
                    "XDG_CONFIG_HOME".into(),
                    config.to_string_lossy().into_owned(),
                ),
                (
                    "XDG_RUNTIME_DIR".into(),
                    runtime.to_string_lossy().into_owned(),
                ),
            ];
            Some(Self { root, session, env })
        }

        fn connect_config(&self) -> ConnectConfig {
            ConnectConfig {
                hc_binary: PathBuf::from("hc"),
                session: Some(self.session.clone()),
                extra_env: self.env.clone(),
                remove_env: vec!["HC_SOCKET".into()],
                call_timeout: Duration::from_secs(15),
            }
        }
    }

    impl Drop for IsolatedHc {
        fn drop(&mut self) {
            let mut cmd = Command::new("hc");
            cmd.args(["server", "stop"]).env_remove("HC_SOCKET");
            for (k, v) in &self.env {
                cmd.env(k, v);
            }
            let _ = cmd.output();
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn parses_do_args_flags_and_json() {
        let flags = ["right", "--focus", "false"];
        let _ = flags;
        let parsed = parse_do_args(&[
            "--direction".into(),
            "right".into(),
            "--focus".into(),
            "false".into(),
            "--confirm".into(),
        ])
        .unwrap();
        assert_eq!(parsed["direction"], "right");
        assert_eq!(parsed["focus"], false);
        assert_eq!(parsed["confirm"], true);

        let from_json = parse_do_args(&[r#"{"direction":"down","pane":"w1:p1"}"#.into()]).unwrap();
        assert_eq!(from_json["direction"], "down");
        assert_eq!(from_json["pane"], "w1:p1");

        assert!(parse_do_args(&["bare".into()]).is_err());
        assert!(parse_do_args(&["{bad".into()]).is_err());
        assert!(parse_do_args(&["--=val".into()]).is_err());
        assert!(parse_do_args(&["--focus".into(), "maybe".into()]).is_err());
        assert!(parse_do_args(&["--index".into(), "abc".into()]).is_err());

        // 字符串字段必须保持原始字符串类型，不得被 JSON 隐式转为数字/布尔/null。
        let names = parse_do_args(&["--name".into(), "123".into()]).unwrap();
        assert_eq!(names["name"], Value::String("123".into()));
        let name_bool = parse_do_args(&["--name".into(), "true".into()]).unwrap();
        assert_eq!(name_bool["name"], Value::String("true".into()));
        let name_null = parse_do_args(&["--name".into(), "null".into()]).unwrap();
        assert_eq!(name_null["name"], Value::String("null".into()));
        let indexed = parse_do_args(&[
            "--index".into(),
            "2".into(),
            "--argv".into(),
            r#"["echo","hi"]"#.into(),
        ])
        .unwrap();
        assert_eq!(indexed["index"], json!(2));
        assert_eq!(indexed["argv"], json!(["echo", "hi"]));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn control_listener_rejects_oversized_request_and_drops_cleanly() {
        let dir = PathBuf::from(format!("/tmp/hct-ctrl-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let sock = dir.join("c.sock");
        let (listener, _rx) = ControlListener::bind(sock.clone()).unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&sock).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "控制 socket 必须限制为 0o600 权限");
        }
        let big = json!({ "do": "space.rename", "args": { "name": "a".repeat(70 * 1024) } });
        let sock_clone = sock.clone();
        let resp = tokio::task::spawn_blocking(move || {
            send_control_request(&sock_clone, &big, Duration::from_secs(5))
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(resp["error"], "request too large");
        drop(listener);
        assert!(!sock.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn cleanup_after_tab_removed_and_space_close_keep_indices_valid() {
        let mut app = make_test_app();
        let ws0 = crate::workspace::Workspace::test_new("ws0");
        let ws1 = crate::workspace::Workspace::test_new("ws1");
        app.state.workspaces.push(ws0);
        app.state.workspaces.push(ws1);
        app.state.active = Some(1);
        app.state.selected = 1;

        let tab2 = Tab::from_existing_runtime(
            2,
            PaneId::alloc(),
            TerminalId::alloc(),
            app.event_tx.clone(),
            app.render_notify.clone(),
            app.render_dirty.clone(),
        );
        app.state.workspaces[1].tabs.push(tab2);
        app.state.workspaces[1].switch_tab(1);
        app.state.workspaces[1].tabs.remove(1);
        cleanup_after_tab_removed(&mut app, 1, 1);
        assert_eq!(app.state.workspaces[1].active_tab_index(), 0);

        app.state.workspaces[1].tabs.remove(0);
        cleanup_after_tab_removed(&mut app, 1, 0);
        assert_eq!(app.state.workspaces.len(), 1);
        assert_eq!(app.state.active, Some(0));
        assert_eq!(app.state.selected, 0);
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn live_restore_reattaches_even_when_saved_cwd_missing() {
        let Some(env) = IsolatedHc::new() else {
            return;
        };
        let (mut bridge, _events_rx, events_abort) = CoreBridge::connect(env.connect_config())
            .await
            .expect("CoreBridge::connect 应成功");
        let client = bridge.client().clone();
        let _backend_guard = install_herdr_core_backend(HerdrCoreBackend::new(
            client.clone(),
            tokio::runtime::Handle::current(),
            None,
            false,
        ));
        let ext = client
            .terminal_run(&RunParams {
                argv: vec!["sh".into(), "-c".into(), "echo REMOTE_OK; sleep 30".into()],
                keep: Some(false),
                size: Some(InitialSize { cols: 80, rows: 24 }),
                no_parent: Some(true),
                ..Default::default()
            })
            .await
            .unwrap();
        let addr = ext.address;

        let mut app = make_test_app();
        let ws_idx = app
            .create_workspace_with_options(std::env::current_dir().unwrap(), true)
            .unwrap();
        let pane_id = app.state.workspaces[ws_idx].tabs[0].root_pane;
        let mut doc = capture_tui_layout_doc(&app.state, &app.terminal_runtimes);
        doc.pane_addresses.insert(pane_id.raw(), addr.clone());
        let missing_dir = PathBuf::from("/tmp/herdr-nonexistent-restore-dir-999999");
        if let Some(ws_snap) = doc.session.workspaces.get_mut(ws_idx) {
            if let Some(tab_snap) = ws_snap.tabs.get_mut(0) {
                if let Some(saved_pane) = tab_snap.panes.get_mut(&pane_id.raw()) {
                    saved_pane.cwd = missing_dir;
                }
            }
        }
        drop(app);

        let mut app2 = make_test_app();
        let count = restore_from_tui_layout_doc(&mut app2, &mut bridge, &doc)
            .await
            .unwrap();
        assert_eq!(count, 1, "即便保存目录不存在，存活 hc 终端也必须重连");
        let restored_addrs: Vec<&str> = app2
            .terminal_runtimes
            .values()
            .filter_map(|rt| rt.herdr_core_address())
            .collect();
        assert_eq!(restored_addrs, vec![addr.as_str()]);

        drop(app2);
        let _ = client.terminal_kill(&addr).await;
        events_abort.abort();
        client.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn live_space_close_kills_terminal_and_clears_bridge() {
        let Some(env) = IsolatedHc::new() else {
            return;
        };
        let (mut bridge, _events_rx, events_abort) = CoreBridge::connect(env.connect_config())
            .await
            .expect("CoreBridge::connect 应成功");
        let client = bridge.client().clone();
        let _backend_guard = install_herdr_core_backend(HerdrCoreBackend::new(
            client.clone(),
            tokio::runtime::Handle::current(),
            None,
            false,
        ));

        let mut app = make_test_app();
        let created = dispatch_control_request(
            &mut app,
            &mut bridge,
            &json!({ "do": "space.new", "args": { "name": "to-close", "argv": ["sh", "-c", "sleep 30"] } }),
        );
        assert_eq!(created["ok"], true, "space.new 失败: {created}");
        let space_id = created["space"].as_str().unwrap().to_owned();
        let addr = created["terminal"].as_str().unwrap().to_owned();
        let float_res = dispatch_control_request(
            &mut app,
            &mut bridge,
            &json!({ "do": "terminal.open", "args": { "place": "float", "name": "my-float", "argv": ["sh", "-c", "sleep 30"] } }),
        );
        assert_eq!(float_res["ok"], true, "float open 失败: {float_res}");
        let float_addr = float_res["terminal"].as_str().unwrap().to_owned();
        let ls = dispatch_control_request(&mut app, &mut bridge, &json!({ "ls": true }));
        let has_named_float = ls["spaces"][0]["tabs"][0]["panes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| {
                p["terminal"] == float_addr && p["name"] == "my-float" && p["floating"] == true
            });
        assert!(has_named_float, "浮窗应保留 name 标签: {ls}");

        let closed = dispatch_control_request(
            &mut app,
            &mut bridge,
            &json!({ "do": "space.close", "args": { "id": space_id } }),
        );
        assert_eq!(closed["ok"], true);
        assert_eq!(app.terminal_runtimes.len(), 0);
        assert!(bridge.pane_for_address(&addr).is_none());
        assert!(bridge.pane_for_address(&float_addr).is_none());

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let r1 = client.terminal_get(&addr).await.unwrap();
            let r2 = client.terminal_get(&float_addr).await.unwrap();
            if !r1.is_live() && !r2.is_live() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "space.close 应终止空间内所有终端"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        events_abort.abort();
        client.shutdown().await;
    }

    #[test]
    fn tui_control_socket_path_for_launch_isolates_distinct_sessions_and_docs() {
        let explicit = PathBuf::from("/tmp/custom.sock");
        assert_eq!(
            tui_control_socket_path_for_launch(Some(explicit.clone()), Some("s1"), Some("d1")),
            explicit
        );
        let s1 = tui_control_socket_path_for_launch(None, Some("dev/1"), None);
        let d1 = tui_control_socket_path_for_launch(None, None, Some("herdr-app"));
        let both = tui_control_socket_path_for_launch(None, Some("dev/1"), Some("herdr-app"));
        assert!(s1.to_string_lossy().ends_with("herdr-tui-dev-1.sock"));
        assert!(d1.to_string_lossy().ends_with("herdr-tui-herdr-app.sock"));
        assert!(both
            .to_string_lossy()
            .ends_with("herdr-tui-dev-1-herdr-app.sock"));
        assert_ne!(s1, d1);
        assert_ne!(s1, both);
    }

    #[test]
    fn command_listing_exposes_core_actions() {
        let listing = command_listing();
        let names: Vec<&str> = listing["commands"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|c| c["name"].as_str())
            .collect();
        for required in [
            "space.new",
            "tab.new",
            "pane.split",
            "pane.close",
            "terminal.keep",
            "terminal.park",
            "terminal.peek",
        ] {
            assert!(names.contains(&required), "缺少命令: {required}");
        }
    }

    #[tokio::test]
    async fn single_pane_tab_close_and_park_remove_tab_and_unregister_public_pane() {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (sr, mut sw) = tokio::io::split(server_io);
        let mut sbr = tokio::io::BufReader::new(sr);
        let server = tokio::spawn(async move {
            use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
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
            while let Ok(Some(_)) = herdr_core_client::wire::read_frame(&mut sbr).await {}
        });

        let (cr, cw) = tokio::io::split(client_io);
        let client =
            herdr_core_client::HerdrCoreClient::connect_io(cr, cw, None, Duration::from_secs(5))
                .await
                .unwrap();
        let mut bridge = CoreBridge::from_client_with_doc(client.clone(), None);

        let mut app = make_test_app();
        let mut ws = crate::workspace::Workspace::test_new("ws");
        ws.tabs.clear();
        let p_close = PaneId::alloc();
        let tid_close = TerminalId::alloc();
        let tab_close = Tab::from_existing_runtime(
            1,
            p_close,
            tid_close.clone(),
            app.event_tx.clone(),
            app.render_notify.clone(),
            app.render_dirty.clone(),
        );
        ws.push_tab(tab_close, true);
        app.state.terminals.insert(
            tid_close.clone(),
            TerminalState::new(tid_close, PathBuf::from("/tmp")),
        );

        let p_park = PaneId::alloc();
        let tid_park = TerminalId::alloc();
        let tab_park = Tab::from_existing_runtime(
            2,
            p_park,
            tid_park.clone(),
            app.event_tx.clone(),
            app.render_notify.clone(),
            app.render_dirty.clone(),
        );
        ws.push_tab(tab_park, false);
        app.state.terminals.insert(
            tid_park.clone(),
            TerminalState::new(tid_park, PathBuf::from("/tmp")),
        );
        app.state.workspaces.push(ws);
        app.state.active = Some(0);
        bridge.register_pane(p_park, "t-park".into());

        let pub_close = app.public_pane_id(0, p_close).unwrap();
        let res_close = dispatch_do(
            &mut app,
            &mut bridge,
            "pane.close",
            &json!({ "pane": pub_close }),
        )
        .expect("单窗格 Tab pane.close 应成功");
        assert_eq!(res_close["ok"], true);
        assert_eq!(app.state.workspaces[0].tabs.len(), 1);
        assert!(app.public_pane_id(0, p_close).is_none());

        let res_park = dispatch_do(
            &mut app,
            &mut bridge,
            "terminal.park",
            &json!({ "terminal": "t-park" }),
        )
        .expect("单窗格 Tab terminal.park 应成功");
        assert_eq!(res_park["ok"], true);
        assert_eq!(res_park["terminal"], "t-park");
        assert_eq!(res_park["parked"], true);
        assert!(app.state.workspaces.is_empty());
        assert!(bridge.pane_for_address("t-park").is_none());

        client.shutdown().await;
        let _ = server.await;
    }

    fn make_test_app() -> App {
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        App::new(
            &crate::config::Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            crate::api::EventHub::default(),
        )
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn live_control_socket_split_peek_park_keep_and_restore() {
        let Some(env) = IsolatedHc::new() else {
            return;
        };
        let sock_path = env.root.join("ctrl.sock");
        let (mut bridge, _events_rx, events_abort) = CoreBridge::connect(env.connect_config())
            .await
            .expect("CoreBridge::connect 应成功");
        let client = bridge.client().clone();
        let _backend_guard = install_herdr_core_backend(HerdrCoreBackend::new(
            client.clone(),
            tokio::runtime::Handle::current(),
            Some(sock_path.clone()),
            false,
        ));
        let (_listener, mut ctrl_rx) =
            ControlListener::bind(sock_path.clone()).expect("绑定控制 socket 应成功");

        let mut app = make_test_app();
        let send = |req: Value| {
            let path = sock_path.clone();
            async move {
                tokio::task::spawn_blocking(move || {
                    send_control_request(&path, &req, Duration::from_secs(30))
                })
                .await
                .unwrap()
                .unwrap()
            }
        };

        let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();
        let server_task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = &mut stop_rx => break,
                    req = ctrl_rx.recv() => {
                        let Some(req) = req else { break };
                        let resp = dispatch_control_request(&mut app, &mut bridge, &req.cmd);
                        if req.cmd.get("do").is_some() {
                            let mut updates = Vec::new();
                            for ws in &app.state.workspaces {
                                let ws_label = ws.display_name_from_terminals(&app.state.terminals);
                                for (tab_idx, tab) in ws.tabs.iter().enumerate() {
                                    let tab_label = tab
                                        .custom_name
                                        .clone()
                                        .unwrap_or_else(|| (tab_idx + 1).to_string());
                                    for pane_id in tab.pane_ids() {
                                        if let Some(addr) = bridge
                                            .address_for_pane(pane_id)
                                            .map(str::to_owned)
                                        {
                                            updates.push((addr, ws_label.clone(), tab_label.clone()));
                                        }
                                    }
                                }
                            }
                            for (addr, ws_label, tab_label) in updates {
                                let _ = bridge
                                    .sync_where_label(&addr, &ws_label, &tab_label)
                                    .await;
                            }
                        }
                        let _ = req.reply.send(resp);
                    }
                }
            }
            (app, bridge)
        });

        // 1. space.new
        let created_space = send(json!({ "do": "space.new", "args": { "name": "demo" } })).await;
        assert_eq!(created_space["ok"], true, "space.new 失败: {created_space}");
        let addr_a = created_space["terminal"].as_str().unwrap().to_owned();

        // 2. pane.split right
        let split_res = send(json!({ "do": "pane.split", "args": { "direction": "right" } })).await;
        assert_eq!(split_res["ok"], true, "pane.split 失败: {split_res}");
        let addr_b = split_res["terminal"].as_str().unwrap().to_owned();
        assert_ne!(addr_a, addr_b);
        let rec_b = client.terminal_get(&addr_b).await.unwrap();
        assert!(rec_b.is_live());
        assert!(
            rec_b
                .labels
                .get(WHERE_LABEL_KEY)
                .is_some_and(|w| w.contains("demo")),
            "labels[where] 应同步: {:?}",
            rec_b.labels
        );

        // 3. 外部终端 peek 为浮窗
        let ext = client
            .terminal_run(&RunParams {
                argv: vec![
                    "sh".into(),
                    "-c".into(),
                    r#"printf "EXT_ALIVE\n"; sleep 30"#.into(),
                ],
                keep: Some(false),
                size: Some(InitialSize { cols: 80, rows: 24 }),
                no_parent: Some(true),
                ..Default::default()
            })
            .await
            .unwrap();
        let addr_ext = ext.address.clone();
        let peek_res =
            send(json!({ "do": "terminal.peek", "args": { "terminal": addr_ext } })).await;
        assert_eq!(peek_res["ok"], true, "terminal.peek 失败: {peek_res}");
        assert_eq!(peek_res["floating"], true);

        let ls_after_peek = send(json!({ "ls": true })).await;
        let has_float = ls_after_peek["spaces"][0]["tabs"][0]["panes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["terminal"] == addr_ext && p["floating"] == true);
        assert!(has_float, "ls 应展示浮窗: {ls_after_peek}");

        // 4. park 移除窗格但远端终端继续存活
        let park_res =
            send(json!({ "do": "terminal.park", "args": { "terminal": addr_ext } })).await;
        assert_eq!(park_res["ok"], true, "terminal.park 失败: {park_res}");
        let ls_after_park = send(json!({ "ls": true })).await;
        let still_in_ls = ls_after_park["spaces"][0]["tabs"][0]["panes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["terminal"] == addr_ext);
        assert!(!still_in_ls, "park 后窗格应从 ls 消失");
        assert!(
            client.terminal_get(&addr_ext).await.unwrap().is_live(),
            "park 后终端应在 hc 中保持存活"
        );

        // 5. keep 收编回新 Tab
        let keep_res = send(json!({
            "do": "terminal.keep",
            "args": { "terminal": addr_ext, "place": "tab" }
        }))
        .await;
        assert_eq!(keep_res["ok"], true, "terminal.keep 失败: {keep_res}");
        assert!(keep_res["tab"].is_string());

        // 6. 保存真实布局文档到 herdr-tui，drop(app) 后三个终端全部存活
        let _ = stop_tx.send(());
        drop(_listener);
        let (app, mut bridge) = server_task.await.unwrap();
        let doc = capture_tui_layout_doc(&app.state, &app.terminal_runtimes);
        assert_eq!(doc.pane_addresses.len(), 3);
        let saved = bridge.save_layout(&doc).await.unwrap();
        assert!(matches!(
            saved,
            herdr_core_client::SaveOutcome::Saved { version: 1 }
        ));
        drop(app);
        for addr in [&addr_a, &addr_b, &addr_ext] {
            assert!(
                client.terminal_get(addr).await.unwrap().is_live(),
                "drop(app) 后终端 {addr} 应保持存活"
            );
        }

        // 7. 全新 App 从 herdr-tui 文档重连恢复完全相同的三个地址
        let mut app2 = make_test_app();
        let reloaded = bridge.load_layout().await.unwrap().unwrap();
        let count = restore_from_tui_layout_doc(&mut app2, &mut bridge, &reloaded)
            .await
            .unwrap();
        assert_eq!(count, 3);
        let restored_addrs: Vec<String> = app2
            .terminal_runtimes
            .values()
            .filter_map(|rt| rt.herdr_core_address().map(str::to_owned))
            .collect();
        for addr in [&addr_a, &addr_b, &addr_ext] {
            assert!(
                restored_addrs.contains(addr),
                "恢复后缺少原终端 {addr}，实际: {restored_addrs:?}"
            );
        }

        let ext_rt = app2
            .terminal_runtimes
            .values()
            .find(|rt| rt.herdr_core_address() == Some(addr_ext.as_str()))
            .expect("恢复后的 app2 应包含 tExt 运行时");
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if ext_rt.visible_text().contains("EXT_ALIVE") {
                break;
            }
            assert!(Instant::now() < deadline, "等待 EXT_ALIVE 超时");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        drop(app2);
        for addr in [&addr_a, &addr_b, &addr_ext] {
            let _ = client.terminal_kill(addr).await;
        }
        events_abort.abort();
        client.shutdown().await;
    }

    #[test]
    fn core_client_socket_path_derives_from_control_socket() {
        assert_eq!(
            core_client_socket_path_for_control(Path::new("/tmp/herdr-tui.sock")),
            PathBuf::from("/tmp/herdr-tui-client.sock")
        );
        assert_eq!(
            core_client_socket_path_for_control(Path::new("/tmp/herdr-tui-win2.sock")),
            PathBuf::from("/tmp/herdr-tui-win2-client.sock")
        );
        assert_eq!(
            core_client_socket_path_for_control(Path::new("/tmp/custom-tui")),
            PathBuf::from("/tmp/custom-tui-client.sock")
        );
    }

    #[test]
    fn focus_pane_in_app_switches_tab_without_marking_previous_tab_seen() {
        let (_api_tx, api_rx) = mpsc::unbounded_channel();
        let mut app = App::new(
            &crate::config::Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        let mut ws = crate::workspace::Workspace::test_new("main");
        ws.test_add_tab(Some("second"));
        ws.switch_tab(0);
        let tab0_pane = ws.tabs[0].root_pane;
        let tab1_pane = ws.tabs[1].root_pane;
        ws.tabs[0].panes.get_mut(&tab0_pane).unwrap().seen = false;
        ws.tabs[1].panes.get_mut(&tab1_pane).unwrap().seen = false;
        app.state.workspaces = vec![ws];
        app.state.ensure_test_terminals();
        app.state.active = Some(0);
        app.state.selected = 0;

        focus_pane_in_app(&mut app, 0, 1, tab1_pane);

        let ws = &app.state.workspaces[0];
        assert_eq!(ws.active_tab_index(), 1);
        assert_eq!(ws.tabs[1].focused_pane(), tab1_pane);
        assert!(ws.tabs[1].panes[&tab1_pane].seen);
        assert!(
            !ws.tabs[0].panes[&tab0_pane].seen,
            "跨标签页聚焦不应先把旧 active_tab 标为已读"
        );
    }

    #[test]
    fn control_do_outcome_distinguishes_focus_and_non_focus_commands() {
        let (_api_tx, api_rx) = mpsc::unbounded_channel();
        let mut app = App::new(
            &crate::config::Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        let ws1 = crate::workspace::Workspace::test_new("one");
        let ws2 = crate::workspace::Workspace::test_new("two");
        let ws2_id = ws2.id.clone();
        app.state.workspaces = vec![ws1, ws2];
        app.state.active = Some(0);
        app.state.selected = 0;

        assert_eq!(
            control_do_outcome(&app, "space.select", &json!({})),
            ControlDispatchOutcome {
                mutated: true,
                focus_clients: true,
                reconcile_locations: false,
            }
        );
        assert_eq!(
            control_do_outcome(&app, "tab.select", &json!({})),
            ControlDispatchOutcome {
                mutated: true,
                focus_clients: true,
                reconcile_locations: false,
            }
        );
        assert_eq!(
            control_do_outcome(&app, "pane.focus", &json!({})),
            ControlDispatchOutcome {
                mutated: true,
                focus_clients: true,
                reconcile_locations: false,
            }
        );
        assert_eq!(
            control_do_outcome(&app, "space.new", &json!({ "focus": false })),
            ControlDispatchOutcome {
                mutated: true,
                focus_clients: false,
                reconcile_locations: true,
            }
        );
        assert_eq!(
            control_do_outcome(&app, "tab.new", &json!({ "space": ws2_id, "focus": true })),
            ControlDispatchOutcome {
                mutated: true,
                focus_clients: false,
                reconcile_locations: true,
            }
        );
        assert_eq!(
            control_do_outcome(&app, "space.close", &json!({})),
            ControlDispatchOutcome {
                mutated: true,
                focus_clients: false,
                reconcile_locations: true,
            }
        );
        assert_eq!(
            control_do_outcome(&app, "pane.swap", &json!({ "target": "w1:p2" })),
            ControlDispatchOutcome {
                mutated: true,
                focus_clients: false,
                reconcile_locations: true,
            }
        );
        assert_eq!(
            control_do_outcome(&app, "pane.swap", &json!({ "direction": "right" })),
            ControlDispatchOutcome {
                mutated: true,
                focus_clients: true,
                reconcile_locations: true,
            }
        );
        assert_eq!(
            control_do_outcome(&app, "pane.rename", &json!({ "name": "x" })),
            ControlDispatchOutcome {
                mutated: true,
                focus_clients: false,
                reconcile_locations: false,
            }
        );
    }

    async fn spawn_mock_herdr_core(
        remote_cwd: String,
    ) -> (
        herdr_core_client::HerdrCoreClient,
        std::sync::Arc<std::sync::Mutex<Vec<Value>>>,
        tokio::task::JoinHandle<()>,
    ) {
        use herdr_core_client::wire::{self, encode_frame, FrameKind};
        use std::sync::Arc;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let recorded_runs = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded_for_server = Arc::clone(&recorded_runs);
        let (client_io, server_io) = tokio::io::duplex(256 * 1024);
        let (sr, mut sw) = tokio::io::split(server_io);
        let mut sbr = BufReader::new(sr);

        let server = tokio::spawn(async move {
            let mut line = String::new();
            sbr.read_line(&mut line).await.unwrap();
            let hello_req: Value = serde_json::from_str(&line).unwrap();
            let hello_reply = json!({
                "jsonrpc": "2.0",
                "id": hello_req["id"],
                "result": {
                    "generation": 1,
                    "version": "test",
                    "core": { "id": "core-1", "name": "test-core" },
                    "framed": true,
                    "methods": [],
                    "features": []
                }
            });
            let mut hello_bytes = serde_json::to_vec(&hello_reply).unwrap();
            hello_bytes.push(b'\n');
            sw.write_all(&hello_bytes).await.unwrap();
            sw.flush().await.unwrap();

            let mut next_id = 1u32;
            let mut next_channel = 1u32;
            let mut last_terminal_by_addr = std::collections::HashMap::<String, Value>::new();
            while let Ok(Some(frame)) = wire::read_frame(&mut sbr).await {
                if frame.kind != FrameKind::Data {
                    continue;
                }
                let Ok(req) = serde_json::from_slice::<Value>(&frame.payload) else {
                    continue;
                };
                let method = req["method"].as_str().unwrap_or("");
                let params = &req["params"];
                let Some(id) = req.get("id").cloned() else {
                    continue;
                };
                let result = match method {
                    "terminal.run" => {
                        recorded_for_server.lock().unwrap().push(params.clone());
                        let on = params.get("on").and_then(Value::as_str);
                        let addr = match on {
                            Some(machine) => format!("{machine}/t{next_id}"),
                            None => format!("t{next_id}"),
                        };
                        next_id += 1;
                        let cwd = params
                            .get("cwd")
                            .and_then(Value::as_str)
                            .unwrap_or(if on.is_some() {
                                remote_cwd.as_str()
                            } else {
                                "/tmp"
                            })
                            .to_owned();
                        let rec = json!({
                            "address": addr,
                            "state": "live",
                            "cwd": cwd,
                            "cols": 80,
                            "rows": 24,
                        });
                        last_terminal_by_addr.insert(addr, rec.clone());
                        rec
                    }
                    "terminal.attach" => {
                        let addr = params["terminal"].as_str().unwrap_or("t0");
                        let channel = next_channel;
                        next_channel += 1;
                        let term = last_terminal_by_addr.get(addr).cloned().unwrap_or_else(|| {
                            json!({
                                "address": addr,
                                "state": "live",
                                "cwd": remote_cwd,
                                "cols": 80,
                                "rows": 24,
                            })
                        });
                        json!({
                            "channel": channel,
                            "terminal": term,
                        })
                    }
                    _ => json!({ "ok": true }),
                };
                let resp = serde_json::to_vec(&json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": result,
                }))
                .unwrap();
                if sw
                    .write_all(&encode_frame(0, FrameKind::DATA, &resp).unwrap())
                    .await
                    .is_err()
                {
                    break;
                }
                if sw.flush().await.is_err() {
                    break;
                }
            }
        });

        let (cr, cw) = tokio::io::split(client_io);
        let client =
            herdr_core_client::HerdrCoreClient::connect_io(cr, cw, None, Duration::from_secs(5))
                .await
                .unwrap();
        (client, recorded_runs, server)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cross_machine_terminal_creation_isolates_and_backfills_cwd() {
        let local_ws_dir = std::env::temp_dir().join(format!(
            "herdr-cross-machine-cwd-{}-{}",
            std::process::id(),
            crate::terminal::TerminalId::alloc()
        ));
        std::fs::create_dir_all(&local_ws_dir).unwrap();
        let remote_default_cwd = "/remote/default/home".to_owned();
        let remote_pane_cwd = "/remote/only/project".to_owned();

        let (client, recorded_runs, server) =
            spawn_mock_herdr_core(remote_default_cwd.clone()).await;
        let _backend_guard = install_herdr_core_backend(HerdrCoreBackend::new(
            client.clone(),
            tokio::runtime::Handle::current(),
            None,
            true,
        ));
        let mut bridge = CoreBridge::from_client(client.clone());
        let mut app = make_test_app();

        // 1. 远端 space.new 未指定 folder 时，应发 cwd=None 并回填远端返回的 cwd。
        let space_resp = dispatch_control_request(
            &mut app,
            &mut bridge,
            &json!({ "do": "space.new", "args": { "name": "box", "machine": "box" } }),
        );
        assert_eq!(space_resp["ok"], true, "space.new 失败: {space_resp}");
        let run0 = recorded_runs.lock().unwrap()[0].clone();
        assert_eq!(run0["on"], "box");
        assert!(
            run0.get("cwd").is_none(),
            "远端 space.new 不应发送本机 cwd: {run0}"
        );
        let remote_ws_idx = app.state.active.unwrap();
        assert_eq!(
            app.state.workspaces[remote_ws_idx].identity_cwd,
            PathBuf::from(&remote_default_cwd)
        );
        let remote_root = app.state.workspaces[remote_ws_idx].tabs[0].root_pane;
        let remote_tid = app.state.workspaces[remote_ws_idx].tabs[0]
            .terminal_id(remote_root)
            .cloned()
            .unwrap();
        assert_eq!(
            app.state.terminals.get(&remote_tid).unwrap().cwd,
            PathBuf::from(&remote_default_cwd)
        );
        assert_eq!(
            app.state
                .terminals
                .get(&remote_tid)
                .unwrap()
                .remote_machine
                .as_deref(),
            Some("box")
        );

        // 将工作区 identity_cwd 设为本机目录，模拟本机空间里聚焦了一个远端终端。
        app.state.workspaces[remote_ws_idx].identity_cwd = local_ws_dir.clone();
        if let Some(rt) = app.terminal_runtimes.get(&remote_tid) {
            rt.update_herdr_core_cwd(Some(PathBuf::from(&remote_pane_cwd)));
        }
        app.state.terminals.get_mut(&remote_tid).unwrap().cwd = PathBuf::from(&remote_pane_cwd);
        let remote_ws_id = app.public_workspace_id(remote_ws_idx);
        let remote_pane_id = app.public_pane_id(remote_ws_idx, remote_root).unwrap();

        // 2. 聚焦远端终端时，API tab.create 和 pane.split 仍在本机创建并使用本机目录。
        let tab_resp_raw = app.handle_api_request(crate::api::schema::Request {
            id: "req_tab_local".into(),
            method: crate::api::schema::Method::TabCreate(crate::api::schema::TabCreateParams {
                workspace_id: Some(remote_ws_id.clone()),
                cwd: None,
                focus: false,
                label: None,
                env: Default::default(),
            }),
        });
        let tab_resp: Value = serde_json::from_str(&tab_resp_raw).unwrap();
        assert_eq!(tab_resp["result"]["type"], "tab_created", "{tab_resp}");
        let run1 = recorded_runs.lock().unwrap()[1].clone();
        assert!(
            run1.get("on").is_none(),
            "本机 tab.create 不应设置 on: {run1}"
        );
        assert_eq!(
            run1["cwd"].as_str(),
            local_ws_dir.to_str(),
            "本机 tab.create 应回退到本地空间目录: {run1}"
        );
        let local_tab_root = app.state.workspaces[remote_ws_idx].tabs[1].root_pane;
        let local_tab_tid = app.state.workspaces[remote_ws_idx].tabs[1]
            .terminal_id(local_tab_root)
            .unwrap();
        assert_eq!(
            app.state
                .terminals
                .get(local_tab_tid)
                .unwrap()
                .remote_machine,
            None
        );

        let split_resp_raw = app.handle_api_request(crate::api::schema::Request {
            id: "req_split_local".into(),
            method: crate::api::schema::Method::PaneSplit(crate::api::schema::PaneSplitParams {
                workspace_id: Some(remote_ws_id.clone()),
                target_pane_id: Some(remote_pane_id.clone()),
                direction: crate::api::schema::SplitDirection::Right,
                ratio: None,
                cwd: None,
                focus: false,
                right_click: crate::api::schema::PaneRightClickTarget::default(),
                env: Default::default(),
            }),
        });
        let split_resp: Value = serde_json::from_str(&split_resp_raw).unwrap();
        assert_eq!(split_resp["result"]["type"], "pane_info", "{split_resp}");
        let run2 = recorded_runs.lock().unwrap()[2].clone();
        assert!(
            run2.get("on").is_none(),
            "本机 pane.split 不应设置 on: {run2}"
        );
        assert_eq!(
            run2["cwd"].as_str(),
            local_ws_dir.to_str(),
            "本机 pane.split 应回退到本地空间目录: {run2}"
        );

        // 3. 远端 tab.new 当聚焦窗格同属 box 时继承远端目录；聚焦窗格为本机时发出 cwd=None。
        let remote_tab_same = dispatch_control_request(
            &mut app,
            &mut bridge,
            &json!({ "do": "tab.new", "args": { "space": remote_ws_id, "machine": "box", "focus": false } }),
        );
        assert_eq!(remote_tab_same["ok"], true, "{remote_tab_same}");
        let run3 = recorded_runs.lock().unwrap()[3].clone();
        assert_eq!(run3["on"], "box");
        assert_eq!(run3["cwd"], remote_pane_cwd);

        // 将焦点切到刚刚创建的本机分屏窗格。
        let local_split_pane = app.state.workspaces[remote_ws_idx].tabs[0]
            .pane_ids()
            .into_iter()
            .find(|pid| *pid != remote_root)
            .unwrap();
        app.state.workspaces[remote_ws_idx].tabs[0].focus_pane(local_split_pane);
        let remote_tab_diff = dispatch_control_request(
            &mut app,
            &mut bridge,
            &json!({ "do": "tab.new", "args": { "space": remote_ws_id, "machine": "box", "focus": false } }),
        );
        assert_eq!(remote_tab_diff["ok"], true, "{remote_tab_diff}");
        let run4 = recorded_runs.lock().unwrap()[4].clone();
        assert_eq!(run4["on"], "box");
        assert!(
            run4.get("cwd").is_none(),
            "从本机窗格向远端创建 tab 不应发送本机 cwd: {run4}"
        );

        let local_split_public = app.public_pane_id(remote_ws_idx, local_split_pane).unwrap();
        let remote_split_diff = dispatch_control_request(
            &mut app,
            &mut bridge,
            &json!({ "do": "pane.split", "args": { "pane": local_split_public, "machine": "box", "focus": false } }),
        );
        assert_eq!(remote_split_diff["ok"], true, "{remote_split_diff}");
        let run5 = recorded_runs.lock().unwrap()[5].clone();
        assert_eq!(run5["on"], "box");
        assert!(
            run5.get("cwd").is_none(),
            "从本机窗格向远端分屏不应发送本机 cwd: {run5}"
        );

        for (_, rt) in app.terminal_runtimes.drain() {
            rt.detach();
        }
        drop(_backend_guard);
        drop(bridge);
        drop(client);
        let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
        let _ = std::fs::remove_dir_all(&local_ws_dir);
    }
}
