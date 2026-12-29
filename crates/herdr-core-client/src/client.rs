//! herdr-core 帧复用异步客户端：支持 `hc connect` 子进程与通用 `AsyncRead/AsyncWrite`。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use base64::Engine as _;
use bytes::Bytes;
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, warn};

use crate::events::{EventBatch, EventLines};
use crate::types::{
    AttachParams, AttachResult, CoreError, DisplayFacts, DocGetResult, DocSetResult, ExecResult,
    HelloResult, ListResult, MachineListResult, MachineView, PutPieceResult, PutResult, ReadResult,
    RpcError, RunParams, StatusResult, SubscribeParams, SubscribeResult, TerminalRecord,
    FEATURE_AUTOMATIC_INPUT, FEATURE_SIZE_CONTROL, PROTOCOL_GENERATION,
};
use crate::wire::{
    self, decode_resize, decode_size_control, encode_credit, encode_focus, encode_frame,
    encode_resize, FrameKind, RawFrame, CREDIT_REPLENISH_THRESHOLD,
};

#[derive(Debug, Clone)]
pub struct ConnectConfig {
    pub hc_binary: PathBuf,
    pub session: Option<String>,
    pub extra_env: Vec<(String, String)>,
    pub remove_env: Vec<String>,
    pub call_timeout: Duration,
}

impl Default for ConnectConfig {
    fn default() -> Self {
        Self {
            hc_binary: resolve_hc_binary(),
            session: None,
            extra_env: Vec::new(),
            remove_env: Vec::new(),
            call_timeout: Duration::from_secs(15),
        }
    }
}

#[cfg(unix)]
fn hc_binary_name() -> &'static str {
    "hc"
}

#[cfg(windows)]
fn hc_binary_name() -> &'static str {
    "hc.exe"
}

#[cfg(unix)]
fn is_executable_file(path: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && (meta.permissions().mode() & 0o111) != 0)
}

#[cfg(windows)]
fn is_executable_file(path: &std::path::Path) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| meta.is_file())
}

#[cfg(unix)]
fn default_hc_fallback_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        let home = PathBuf::from(home);
        dirs.push(home.join(".local").join("bin"));
        dirs.push(home.join(".cargo").join("bin"));
    }
    dirs.push(PathBuf::from("/opt/homebrew/bin"));
    dirs.push(PathBuf::from("/usr/local/bin"));
    dirs
}

#[cfg(windows)]
fn default_hc_fallback_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(profile) = std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()) {
        let profile = PathBuf::from(profile);
        dirs.push(profile.join(".local").join("bin"));
        dirs.push(profile.join(".cargo").join("bin"));
    }
    if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
        dirs.push(PathBuf::from(local_app_data).join("Programs").join("herdr"));
    }
    dirs
}

fn resolve_hc_binary_with(
    env_override: Option<PathBuf>,
    current_exe: Option<PathBuf>,
    path_var: Option<&std::ffi::OsStr>,
    fallback_dirs: &[PathBuf],
) -> PathBuf {
    if let Some(explicit) = env_override.filter(|p| !p.as_os_str().is_empty()) {
        return explicit;
    }
    let bin_name = hc_binary_name();
    if let Some(paths) = path_var {
        for dir in std::env::split_paths(paths) {
            if dir.as_os_str().is_empty() {
                continue;
            }
            let candidate = dir.join(bin_name);
            if is_executable_file(&candidate) {
                return candidate;
            }
        }
    }
    // 非登录 SSH 往往缺少 ~/.local/bin 与 /opt/homebrew/bin，优先探测 herdr 同目录。
    if let Some(sibling) = current_exe
        .as_deref()
        .and_then(std::path::Path::parent)
        .map(|dir| dir.join(bin_name))
    {
        if is_executable_file(&sibling) {
            return sibling;
        }
    }
    for dir in fallback_dirs {
        let candidate = dir.join(bin_name);
        if is_executable_file(&candidate) {
            return candidate;
        }
    }
    PathBuf::from("hc")
}

/// 按 `HERDR_HC_BIN` -> `PATH` -> 当前可执行文件同目录 -> 常见安装目录顺序解析 `hc` 路径。
pub fn resolve_hc_binary() -> PathBuf {
    let env_override = std::env::var_os("HERDR_HC_BIN")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let current_exe = std::env::current_exe().ok();
    let path_var = std::env::var_os("PATH");
    let fallback_dirs = default_hc_fallback_dirs();
    resolve_hc_binary_with(
        env_override,
        current_exe,
        path_var.as_deref(),
        &fallback_dirs,
    )
}

#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent {
    Data(Bytes),
    Resize { cols: u16, rows: u16 },
    SizeControl { cols: u16, rows: u16, leads: bool },
    Closed(Value),
    Lost,
}

enum ChannelFrame {
    Data(Bytes),
    Resize { cols: u16, rows: u16 },
    SizeControl { cols: u16, rows: u16, leads: bool },
    Closed(Value),
    Lost,
}

type StreamReceiver = mpsc::UnboundedReceiver<ChannelFrame>;

struct RpcOutcome {
    value: Value,
    stream: Option<(u32, StreamReceiver)>,
}

struct PendingRpc {
    open_stream: bool,
    sender: oneshot::Sender<Result<RpcOutcome, CoreError>>,
}

struct ClientInner {
    hello: HelloResult,
    call_timeout: Duration,
    next_id: AtomicU64,
    pending_rpc: Mutex<HashMap<u64, PendingRpc>>,
    abandoned_stream_rpcs: Mutex<HashSet<u64>>,
    channels: Mutex<HashMap<u32, mpsc::UnboundedSender<ChannelFrame>>>,
    write_tx: Mutex<Option<mpsc::UnboundedSender<Vec<u8>>>>,
    reader_abort: Mutex<Option<tokio::task::AbortHandle>>,
    closed: AtomicBool,
    child: Mutex<Option<Child>>,
}

impl Drop for ClientInner {
    fn drop(&mut self) {
        if let Ok(mut tx) = self.write_tx.lock() {
            let _ = tx.take();
        }
        if let Ok(mut handle) = self.reader_abort.lock() {
            if let Some(abort) = handle.take() {
                abort.abort();
            }
        }
    }
}

impl ClientInner {
    fn send_raw(&self, frame: Vec<u8>) -> Result<(), CoreError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(CoreError::Disconnected);
        }
        let guard = self
            .write_tx
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let Some(tx) = guard.as_ref() else {
            return Err(CoreError::Disconnected);
        };
        tx.send(frame).map_err(|_| CoreError::Disconnected)
    }

    fn send_channel_frame(&self, channel: u32, kind: u8, payload: &[u8]) -> Result<(), CoreError> {
        let frame = encode_frame(channel, kind, payload)?;
        self.send_raw(frame)
    }

    fn register_channel(&self, channel: u32) -> StreamReceiver {
        let (tx, rx) = mpsc::unbounded_channel();
        self.channels
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .insert(channel, tx);
        rx
    }

    fn remove_channel(&self, channel: u32) {
        self.channels
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(&channel);
    }

    fn mark_disconnected(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        // 丢弃发送端并终止读任务，确保读写半端及时释放并向对端发送 EOF。
        let _ = self
            .write_tx
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take();
        if let Some(abort) = self
            .reader_abort
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take()
        {
            abort.abort();
        }

        self.abandoned_stream_rpcs
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clear();
        let pending = {
            let mut guard = self
                .pending_rpc
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            std::mem::take(&mut *guard)
        };
        for (_, entry) in pending {
            let _ = entry.sender.send(Err(CoreError::Disconnected));
        }

        let channels = {
            let mut guard = self
                .channels
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            std::mem::take(&mut *guard)
        };
        for (_, tx) in channels {
            let _ = tx.send(ChannelFrame::Lost);
        }
    }

    fn close_channel(&self, channel: u32) {
        self.remove_channel(channel);
        let _ = self.send_channel_frame(channel, FrameKind::CLOSE, &[]);
    }

    fn replenish_credit(&self, channel: u32, bytes: u32) {
        if bytes == 0 {
            return;
        }
        let _ = self.send_raw(encode_credit(channel, bytes));
    }
}

#[derive(Clone)]
pub struct HerdrCoreClient {
    inner: Arc<ClientInner>,
}

pub const MAX_PUT_BYTES: usize = 8 * 1024 * 1024;
pub const PUT_CHUNK_BYTES: usize = 256 * 1024;
static PUT_TRANSFER_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_transfer_id() -> String {
    let seq = PUT_TRANSFER_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    // schema 要求 16 至 64 位十六进制字符串。
    format!("{pid:08x}{nanos:016x}{seq:08x}")
}

impl HerdrCoreClient {
    pub async fn connect_subprocess(config: ConnectConfig) -> Result<Self, CoreError> {
        let mut cmd = Command::new(&config.hc_binary);
        cmd.arg("connect");
        if let Some(session) = &config.session {
            cmd.arg("--session").arg(session);
        }
        for key in &config.remove_env {
            cmd.env_remove(key);
        }
        for (key, value) in &config.extra_env {
            cmd.env(key, value);
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd.spawn().map_err(|err| {
            CoreError::Protocol(format!(
                "无法启动 herdr-core 客户端 {:?}: {err}",
                config.hc_binary
            ))
        })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| CoreError::Protocol("hc connect 缺少 stdin 管道".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| CoreError::Protocol("hc connect 缺少 stdout 管道".into()))?;
        if let Some(stderr) = child.stderr.take() {
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    debug!(target: "herdr_core_client::stderr", "{line}");
                }
            });
        }

        Self::connect_io(stdout, stdin, Some(child), config.call_timeout).await
    }

    pub async fn connect_io<R, W>(
        reader: R,
        mut writer: W,
        child: Option<Child>,
        call_timeout: Duration,
    ) -> Result<Self, CoreError>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let mut buf_reader = BufReader::new(reader);
        let hello_req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "hello",
            "params": {
                "generation": PROTOCOL_GENERATION,
                "framed": true,
                "features": [FEATURE_AUTOMATIC_INPUT, FEATURE_SIZE_CONTROL]
            }
        });
        let mut line = serde_json::to_vec(&hello_req)?;
        line.push(b'\n');
        tokio::time::timeout(call_timeout, writer.write_all(&line))
            .await
            .map_err(|_| CoreError::Timeout {
                method: "hello".into(),
            })??;
        tokio::time::timeout(call_timeout, writer.flush())
            .await
            .map_err(|_| CoreError::Timeout {
                method: "hello".into(),
            })??;

        let mut reply_line = String::new();
        let read = tokio::time::timeout(call_timeout, buf_reader.read_line(&mut reply_line))
            .await
            .map_err(|_| CoreError::Timeout {
                method: "hello".into(),
            })??;
        if read == 0 {
            return Err(CoreError::Disconnected);
        }

        let reply: Value = serde_json::from_str(&reply_line)?;
        if let Some(error) = reply.get("error") {
            return Err(CoreError::Rpc(RpcError::from_json(error)));
        }
        let result_val = reply
            .get("result")
            .cloned()
            .ok_or_else(|| CoreError::Protocol("hello 响应缺少 result 字段".into()))?;
        let hello: HelloResult = serde_json::from_value(result_val)?;
        if hello.generation != PROTOCOL_GENERATION {
            return Err(CoreError::Protocol(format!(
                "不支持的 herdr-core 协议代次: {}",
                hello.generation
            )));
        }
        if !hello.framed {
            return Err(CoreError::Protocol(
                "herdr-core 未确认切换为 framed 模式".into(),
            ));
        }

        let (write_tx, mut write_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let inner = Arc::new(ClientInner {
            hello,
            call_timeout,
            next_id: AtomicU64::new(2),
            pending_rpc: Mutex::new(HashMap::new()),
            abandoned_stream_rpcs: Mutex::new(HashSet::new()),
            channels: Mutex::new(HashMap::new()),
            write_tx: Mutex::new(Some(write_tx)),
            reader_abort: Mutex::new(None),
            closed: AtomicBool::new(false),
            child: Mutex::new(child),
        });

        // 后台任务仅持 Weak 引用：外部全部句柄释放时连接自然关闭，避免 Arc 自引用泄漏。
        let writer_weak: Weak<ClientInner> = Arc::downgrade(&inner);
        tokio::spawn(async move {
            while let Some(frame) = write_rx.recv().await {
                if let Err(err) = writer.write_all(&frame).await {
                    warn!(error = %err, "herdr-core 写入失败，断开连接");
                    break;
                }
                if let Err(err) = writer.flush().await {
                    warn!(error = %err, "herdr-core 刷新失败，断开连接");
                    break;
                }
            }
            let _ = writer.shutdown().await;
            if let Some(inner) = writer_weak.upgrade() {
                inner.mark_disconnected();
            }
        });

        let reader_weak: Weak<ClientInner> = Arc::downgrade(&inner);
        let reader_handle = tokio::spawn(async move {
            loop {
                match wire::read_frame(&mut buf_reader).await {
                    Ok(Some(frame)) => {
                        let Some(inner) = reader_weak.upgrade() else {
                            break;
                        };
                        dispatch_frame(&inner, frame);
                    }
                    Ok(None) => {
                        debug!("herdr-core 连接正常关闭");
                        break;
                    }
                    Err(err) => {
                        warn!(error = %err, "herdr-core 读取帧失败");
                        break;
                    }
                }
            }
            if let Some(inner) = reader_weak.upgrade() {
                inner.mark_disconnected();
            }
        });
        if inner.closed.load(Ordering::Acquire) {
            reader_handle.abort();
        } else {
            *inner
                .reader_abort
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()) = Some(reader_handle.abort_handle());
        }

        Ok(Self { inner })
    }

    pub fn hello_info(&self) -> &HelloResult {
        &self.inner.hello
    }

    pub fn is_disconnected(&self) -> bool {
        self.inner.closed.load(Ordering::Acquire)
    }

    pub async fn call_raw(&self, method: &str, params: Value) -> Result<Value, CoreError> {
        Ok(self.call_internal(method, params, false).await?.value)
    }

    async fn call_internal(
        &self,
        method: &str,
        params: Value,
        open_stream: bool,
    ) -> Result<RpcOutcome, CoreError> {
        struct PendingRpcGuard<'a> {
            inner: &'a ClientInner,
            id: u64,
            open_stream: bool,
            armed: bool,
        }

        impl Drop for PendingRpcGuard<'_> {
            fn drop(&mut self) {
                if self.armed {
                    self.inner
                        .pending_rpc
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner())
                        .remove(&self.id);
                    if self.open_stream {
                        self.inner
                            .abandoned_stream_rpcs
                            .lock()
                            .unwrap_or_else(|poison| poison.into_inner())
                            .insert(self.id);
                    }
                }
            }
        }

        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.inner
            .pending_rpc
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .insert(
                id,
                PendingRpc {
                    open_stream,
                    sender: tx,
                },
            );
        let mut guard = PendingRpcGuard {
            inner: &self.inner,
            id,
            open_stream,
            armed: true,
        };

        let request = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let payload = serde_json::to_vec(&request)?;
        self.inner
            .send_channel_frame(0, FrameKind::DATA, &payload)?;

        match tokio::time::timeout(self.inner.call_timeout, rx).await {
            Ok(Ok(res)) => {
                guard.armed = false;
                res
            }
            Ok(Err(_)) => {
                guard.armed = false;
                Err(CoreError::Disconnected)
            }
            Err(_) => Err(CoreError::Timeout {
                method: method.to_owned(),
            }),
        }
    }

    async fn call_typed<T: DeserializeOwned>(
        &self,
        method: &str,
        params: Value,
    ) -> Result<T, CoreError> {
        let value = self.call_raw(method, params).await?;
        Ok(serde_json::from_value(value)?)
    }

    pub async fn server_status(&self) -> Result<StatusResult, CoreError> {
        self.call_typed("server.status", json!({})).await
    }

    pub async fn terminal_run(&self, params: &RunParams) -> Result<TerminalRecord, CoreError> {
        let payload = serde_json::to_value(params)?;
        self.call_typed("terminal.run", payload).await
    }

    pub async fn terminal_list(
        &self,
        all: bool,
        labels: &BTreeMap<String, String>,
    ) -> Result<ListResult, CoreError> {
        let mut params = serde_json::Map::new();
        if all {
            params.insert("all".into(), Value::Bool(true));
        }
        if !labels.is_empty() {
            params.insert("labels".into(), serde_json::to_value(labels)?);
        }
        self.call_typed("terminal.list", Value::Object(params))
            .await
    }

    pub async fn terminal_get(&self, terminal: &str) -> Result<TerminalRecord, CoreError> {
        self.call_typed("terminal.get", json!({ "terminal": terminal }))
            .await
    }

    pub async fn terminal_kill(&self, terminal: &str) -> Result<TerminalRecord, CoreError> {
        self.call_typed("terminal.kill", json!({ "terminal": terminal }))
            .await
    }

    pub async fn terminal_rm(&self, terminal: &str) -> Result<Value, CoreError> {
        self.call_raw("terminal.rm", json!({ "terminal": terminal }))
            .await
    }

    pub async fn terminal_keep(
        &self,
        terminal: &str,
        keep: bool,
    ) -> Result<TerminalRecord, CoreError> {
        self.call_typed(
            "terminal.keep",
            json!({ "terminal": terminal, "keep": keep }),
        )
        .await
    }

    pub async fn terminal_label(
        &self,
        terminal: &str,
        labels: &BTreeMap<String, String>,
    ) -> Result<TerminalRecord, CoreError> {
        self.call_typed(
            "terminal.label",
            json!({ "terminal": terminal, "labels": labels }),
        )
        .await
    }

    pub async fn terminal_read(
        &self,
        terminal: &str,
        lines: Option<u32>,
    ) -> Result<ReadResult, CoreError> {
        let mut params = serde_json::Map::new();
        params.insert("terminal".into(), Value::String(terminal.to_owned()));
        if let Some(lines) = lines {
            params.insert("lines".into(), Value::Number(lines.into()));
        }
        self.call_typed("terminal.read", Value::Object(params))
            .await
    }

    pub async fn terminal_attach(
        &self,
        mut params: AttachParams,
    ) -> Result<AttachStream, CoreError> {
        // 旧 core 不识别 size_control 参数，仅在 hello.features 明确广告时携带。
        if !self.inner.hello.supports_size_control() {
            params.size_control = None;
        }
        let payload = serde_json::to_value(&params)?;
        let outcome = self.call_internal("terminal.attach", payload, true).await?;
        let reply: AttachResult = serde_json::from_value(outcome.value)?;
        let (channel, rx) = outcome
            .stream
            .ok_or_else(|| CoreError::Protocol("terminal.attach 未返回有效 channel".into()))?;
        let automatic_input_supported =
            self.inner.hello.supports_automatic_input() && reply.automatic_input;
        let size_control_supported = self.inner.hello.supports_size_control() && reply.size_control;

        Ok(AttachStream {
            channel,
            inner: Arc::clone(&self.inner),
            rx,
            unacked_bytes: AtomicU32::new(0),
            automatic_input_supported,
            size_control_supported,
            terminal: reply.terminal,
            closed: AtomicBool::new(false),
        })
    }

    pub async fn events_subscribe(
        &self,
        params: &SubscribeParams,
    ) -> Result<EventSubscription, CoreError> {
        let payload = serde_json::to_value(params)?;
        let outcome = self
            .call_internal("events.subscribe", payload, true)
            .await?;
        let reply: SubscribeResult = serde_json::from_value(outcome.value)?;
        let (channel, rx) = outcome.stream.ok_or_else(|| {
            CoreError::Protocol("framed 模式下 events.subscribe 未返回 channel".into())
        })?;
        Ok(EventSubscription {
            channel,
            inner: Arc::clone(&self.inner),
            rx,
            unacked_bytes: 0,
            lines: EventLines::from_snapshot(reply.seq, reply.terminals),
            closed: false,
        })
    }

    pub async fn doc_get(&self, name: &str, on: Option<&str>) -> Result<DocGetResult, CoreError> {
        let mut params = serde_json::Map::new();
        params.insert("name".into(), Value::String(name.to_owned()));
        if let Some(on) = on {
            params.insert("on".into(), Value::String(on.to_owned()));
        }
        self.call_typed("doc.get", Value::Object(params)).await
    }

    pub async fn doc_set(
        &self,
        name: &str,
        value: &Value,
        version: u64,
        on: Option<&str>,
    ) -> Result<DocSetResult, CoreError> {
        let mut params = serde_json::Map::new();
        params.insert("name".into(), Value::String(name.to_owned()));
        params.insert("value".into(), value.clone());
        params.insert("version".into(), Value::Number(version.into()));
        if let Some(on) = on {
            params.insert("on".into(), Value::String(on.to_owned()));
        }
        self.call_typed("doc.set", Value::Object(params)).await
    }

    pub async fn terminal_put(
        &self,
        terminal: &str,
        name: &str,
        data: &[u8],
    ) -> Result<PutResult, CoreError> {
        if data.len() > MAX_PUT_BYTES {
            return Err(CoreError::Protocol(format!(
                "文件大小 {} 字节超过 herdr-core 上限 {} 字节",
                data.len(),
                MAX_PUT_BYTES
            )));
        }
        let encoded = base64::engine::general_purpose::STANDARD.encode(data);
        self.call_typed(
            "terminal.put",
            json!({
                "terminal": terminal,
                "name": name,
                "data": encoded,
            }),
        )
        .await
    }

    pub async fn terminal_put_bytes(
        &self,
        terminal: &str,
        name: &str,
        data: &[u8],
    ) -> Result<PutResult, CoreError> {
        if data.len() > MAX_PUT_BYTES {
            return Err(CoreError::Protocol(format!(
                "文件大小 {} 字节超过 herdr-core 上限 {} 字节",
                data.len(),
                MAX_PUT_BYTES
            )));
        }
        // 分片上传接口仅面向当前直连 core（不含 machine/ 前缀），跨机器终端由 core 内部转发。
        let use_chunks = data.len() > PUT_CHUNK_BYTES
            && !terminal.contains('/')
            && self.inner.hello.supports_put_chunks();
        if !use_chunks {
            return self.terminal_put(terminal, name, data).await;
        }
        let transfer = next_transfer_id();
        self.call_raw(
            "terminal.put_begin",
            json!({
                "terminal": terminal,
                "name": name,
                "bytes": data.len(),
                "transfer": transfer,
            }),
        )
        .await?;
        let mut offset = 0usize;
        for chunk in data.chunks(PUT_CHUNK_BYTES) {
            let encoded = base64::engine::general_purpose::STANDARD.encode(chunk);
            if let Err(err) = self
                .call_typed::<PutPieceResult>(
                    "terminal.put_chunk",
                    json!({
                        "transfer": transfer,
                        "offset": offset,
                        "data": encoded,
                    }),
                )
                .await
            {
                let _ = self
                    .call_raw("terminal.put_abort", json!({ "transfer": transfer }))
                    .await;
                return Err(err);
            }
            offset += chunk.len();
        }
        match self
            .call_typed::<PutResult>("terminal.put_finish", json!({ "transfer": transfer }))
            .await
        {
            Ok(result) => Ok(result),
            Err(err) => {
                let _ = self
                    .call_raw("terminal.put_abort", json!({ "transfer": transfer }))
                    .await;
                Err(err)
            }
        }
    }

    pub async fn machine_list(&self) -> Result<MachineListResult, CoreError> {
        self.call_typed("machine.list", json!({})).await
    }

    pub async fn machine_connect(&self, machine: &str) -> Result<MachineView, CoreError> {
        self.call_typed("machine.connect", json!({ "machine": machine }))
            .await
    }

    pub async fn machine_exec(
        &self,
        on: Option<&str>,
        line: &str,
    ) -> Result<ExecResult, CoreError> {
        let mut params = serde_json::Map::new();
        params.insert("line".into(), Value::String(line.to_owned()));
        if let Some(on) = on {
            params.insert("on".into(), Value::String(on.to_owned()));
        }
        self.call_typed("machine.exec", Value::Object(params)).await
    }

    pub async fn shutdown(&self) {
        self.inner.mark_disconnected();
        let child = self
            .inner
            .child
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take();
        if let Some(mut child) = child {
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
    }
}

fn dispatch_frame(inner: &ClientInner, frame: RawFrame) {
    if frame.channel == 0 {
        if frame.kind != FrameKind::Data {
            debug!(kind = ?frame.kind, "忽略 channel 0 上的非 DATA 帧");
            return;
        }
        let value: Value = match serde_json::from_slice(&frame.payload) {
            Ok(v) => v,
            Err(err) => {
                warn!(error = %err, "忽略 channel 0 上无法解析的 JSON-RPC 消息");
                return;
            }
        };
        let Some(id) = value.get("id").and_then(Value::as_u64) else {
            debug!("忽略 channel 0 上无数值 id 的通知");
            return;
        };
        let pending = inner
            .pending_rpc
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(&id);
        let Some(pending) = pending else {
            let was_abandoned_stream = inner
                .abandoned_stream_rpcs
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .remove(&id);
            if was_abandoned_stream && value.get("error").is_none() {
                if let Some(ch) = value
                    .get("result")
                    .and_then(|r| r.get("channel"))
                    .and_then(Value::as_u64)
                    .and_then(|raw| u32::try_from(raw).ok())
                    .filter(|&ch| ch != 0)
                {
                    let _ = inner.send_channel_frame(ch, FrameKind::CLOSE, &[]);
                }
            }
            return;
        };
        if let Some(error) = value.get("error") {
            let _ = pending
                .sender
                .send(Err(CoreError::Rpc(RpcError::from_json(error))));
        } else {
            let result = value.get("result").cloned().unwrap_or(Value::Null);
            // 在 reader 单线程分发循环内立刻注册 stream channel，杜绝响应后紧随的首帧竞态丢失。
            let stream = if pending.open_stream {
                result
                    .get("channel")
                    .and_then(Value::as_u64)
                    .and_then(|raw| u32::try_from(raw).ok())
                    .filter(|&ch| ch != 0)
                    .map(|ch| (ch, inner.register_channel(ch)))
            } else {
                None
            };
            let registered_channel = stream.as_ref().map(|(ch, _)| *ch);
            if pending
                .sender
                .send(Ok(RpcOutcome {
                    value: result,
                    stream,
                }))
                .is_err()
            {
                if let Some(ch) = registered_channel {
                    inner.remove_channel(ch);
                    let _ = inner.send_channel_frame(ch, FrameKind::CLOSE, &[]);
                }
            }
        }
        return;
    }

    let sender = inner
        .channels
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .get(&frame.channel)
        .cloned();
    let Some(sender) = sender else {
        return;
    };

    match frame.kind {
        FrameKind::Data => {
            let _ = sender.send(ChannelFrame::Data(frame.payload));
        }
        FrameKind::Resize => match decode_resize(&frame.payload) {
            Ok((cols, rows)) => {
                let _ = sender.send(ChannelFrame::Resize { cols, rows });
            }
            Err(err) => {
                warn!(channel = frame.channel, error = %err, "忽略非法的 RESIZE 帧");
            }
        },
        FrameKind::SizeControl => match decode_size_control(&frame.payload) {
            Ok(sc) => {
                let _ = sender.send(ChannelFrame::SizeControl {
                    cols: sc.cols,
                    rows: sc.rows,
                    leads: sc.leads,
                });
            }
            Err(err) => {
                warn!(channel = frame.channel, error = %err, "忽略非法的 SIZE_CONTROL 帧");
            }
        },
        FrameKind::Close => {
            let reason = if frame.payload.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&frame.payload).unwrap_or(Value::Null)
            };
            let _ = sender.send(ChannelFrame::Closed(reason));
            inner.remove_channel(frame.channel);
        }
        other => {
            debug!(channel = frame.channel, kind = ?other, "忽略未处理的流帧");
        }
    }
}

pub struct AttachStream {
    channel: u32,
    inner: Arc<ClientInner>,
    rx: StreamReceiver,
    unacked_bytes: AtomicU32,
    automatic_input_supported: bool,
    size_control_supported: bool,
    terminal: TerminalRecord,
    closed: AtomicBool,
}

impl AttachStream {
    pub fn channel(&self) -> u32 {
        self.channel
    }

    pub fn terminal(&self) -> &TerminalRecord {
        &self.terminal
    }

    pub fn automatic_input_supported(&self) -> bool {
        self.automatic_input_supported
    }

    pub fn size_control_supported(&self) -> bool {
        self.size_control_supported
    }

    pub async fn recv(&mut self) -> Option<StreamEvent> {
        let frame = self.rx.recv().await?;
        match frame {
            ChannelFrame::Data(bytes) => {
                let added = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
                let total = self
                    .unacked_bytes
                    .fetch_add(added, Ordering::AcqRel)
                    .saturating_add(added);
                if total as usize >= CREDIT_REPLENISH_THRESHOLD {
                    let ack = self.unacked_bytes.swap(0, Ordering::AcqRel);
                    self.inner.replenish_credit(self.channel, ack);
                }
                Some(StreamEvent::Data(bytes))
            }
            ChannelFrame::Resize { cols, rows } => Some(StreamEvent::Resize { cols, rows }),
            ChannelFrame::SizeControl { cols, rows, leads } => {
                Some(StreamEvent::SizeControl { cols, rows, leads })
            }
            ChannelFrame::Closed(reason) => {
                self.closed.store(true, Ordering::Release);
                Some(StreamEvent::Closed(reason))
            }
            ChannelFrame::Lost => {
                self.closed.store(true, Ordering::Release);
                Some(StreamEvent::Lost)
            }
        }
    }

    pub fn send_input(&self, data: &[u8]) -> Result<(), CoreError> {
        self.inner
            .send_channel_frame(self.channel, FrameKind::DATA, data)
    }

    /// 仅在连接与 attach 回复均确认支持时发送 AUTOMATIC_INPUT(6)，否则退化为 DATA(0)。
    pub fn send_automatic_input(&self, data: &[u8]) -> Result<(), CoreError> {
        let kind = if self.automatic_input_supported {
            FrameKind::AUTOMATIC_INPUT
        } else {
            FrameKind::DATA
        };
        self.inner.send_channel_frame(self.channel, kind, data)
    }

    pub fn send_resize(&self, cols: u16, rows: u16) -> Result<(), CoreError> {
        self.inner.send_raw(encode_resize(self.channel, cols, rows))
    }

    pub fn send_focus(&self, focused: bool) -> Result<(), CoreError> {
        self.inner.send_raw(encode_focus(self.channel, focused))
    }

    pub fn send_facts(&self, facts: &DisplayFacts) -> Result<(), CoreError> {
        let payload = serde_json::to_vec(facts)?;
        self.inner
            .send_channel_frame(self.channel, FrameKind::FACTS, &payload)
    }

    pub fn close(&self) {
        if !self.closed.swap(true, Ordering::AcqRel) {
            self.inner.close_channel(self.channel);
        }
    }
}

impl Drop for AttachStream {
    fn drop(&mut self) {
        self.close();
    }
}

pub struct EventSubscription {
    channel: u32,
    inner: Arc<ClientInner>,
    rx: StreamReceiver,
    unacked_bytes: u32,
    lines: EventLines,
    closed: bool,
}

impl EventSubscription {
    pub fn channel(&self) -> u32 {
        self.channel
    }

    pub fn state(&self) -> &EventLines {
        &self.lines
    }

    pub fn state_mut(&mut self) -> &mut EventLines {
        &mut self.lines
    }

    pub async fn next_batch(&mut self) -> Result<EventBatch, CoreError> {
        loop {
            let Some(frame) = self.rx.recv().await else {
                self.closed = true;
                return Err(CoreError::Disconnected);
            };
            match frame {
                ChannelFrame::Data(bytes) => {
                    let added = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
                    self.unacked_bytes = self.unacked_bytes.saturating_add(added);
                    if self.unacked_bytes as usize >= CREDIT_REPLENISH_THRESHOLD {
                        let ack = self.unacked_bytes;
                        self.unacked_bytes = 0;
                        self.inner.replenish_credit(self.channel, ack);
                    }
                    let batch = self.lines.push_bytes(&bytes);
                    if batch.resynced
                        || batch.docs_changed
                        || batch.terminals_changed
                        || !batch.events.is_empty()
                    {
                        return Ok(batch);
                    }
                }
                ChannelFrame::Closed(reason) => {
                    self.closed = true;
                    return Err(CoreError::Protocol(format!("事件订阅流已关闭: {reason}")));
                }
                ChannelFrame::Lost => {
                    self.closed = true;
                    return Err(CoreError::Disconnected);
                }
                ChannelFrame::Resize { .. } | ChannelFrame::SizeControl { .. } => {}
            }
        }
    }

    pub fn close(&mut self) {
        if !self.closed {
            self.closed = true;
            self.inner.close_channel(self.channel);
        }
    }
}

impl Drop for EventSubscription {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, BufReader};

    async fn fake_hello_handshake<R, W>(
        reader: &mut BufReader<R>,
        writer: &mut W,
        features: &[&str],
    ) where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let mut req_line = String::new();
        reader.read_line(&mut req_line).await.unwrap();
        let req: Value = serde_json::from_str(&req_line).unwrap();
        assert_eq!(req["method"], "hello");
        assert_eq!(req["params"]["framed"], true);
        let reply = json!({
            "jsonrpc": "2.0",
            "id": req["id"],
            "result": {
                "generation": 1,
                "version": "test",
                "core": { "id": "core-1", "name": "test-core" },
                "framed": true,
                "methods": [],
                "features": features,
            }
        });
        let mut bytes = serde_json::to_vec(&reply).unwrap();
        bytes.push(b'\n');
        writer.write_all(&bytes).await.unwrap();
        writer.flush().await.unwrap();
    }

    #[tokio::test]
    async fn concurrent_rpc_matches_out_of_order_replies() {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (sr, mut sw) = tokio::io::split(server_io);
        let mut sbr = BufReader::new(sr);

        let server = tokio::spawn(async move {
            fake_hello_handshake(&mut sbr, &mut sw, &[]).await;
            let f1 = wire::read_frame(&mut sbr).await.unwrap().unwrap();
            let f2 = wire::read_frame(&mut sbr).await.unwrap().unwrap();
            let r1: Value = serde_json::from_slice(&f1.payload).unwrap();
            let r2: Value = serde_json::from_slice(&f2.payload).unwrap();

            // 故意先回第二个请求，再回第一个请求。
            let resp2 = serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": r2["id"],
                "result": { "address": "t2", "state": "live" }
            }))
            .unwrap();
            let resp1 = serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": r1["id"],
                "result": { "address": "t1", "state": "live" }
            }))
            .unwrap();
            sw.write_all(&encode_frame(0, FrameKind::DATA, &resp2).unwrap())
                .await
                .unwrap();
            sw.write_all(&encode_frame(0, FrameKind::DATA, &resp1).unwrap())
                .await
                .unwrap();
            sw.flush().await.unwrap();
        });

        let (cr, cw) = tokio::io::split(client_io);
        let client = HerdrCoreClient::connect_io(cr, cw, None, Duration::from_secs(5))
            .await
            .unwrap();
        let (res1, res2) = tokio::join!(client.terminal_get("t1"), client.terminal_get("t2"));
        assert_eq!(res1.unwrap().address, "t1");
        assert_eq!(res2.unwrap().address, "t2");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn automatic_input_negotiation_and_fallback() {
        for advertised in [true, false] {
            let (client_io, server_io) = tokio::io::duplex(64 * 1024);
            let (sr, mut sw) = tokio::io::split(server_io);
            let mut sbr = BufReader::new(sr);

            let server = tokio::spawn(async move {
                let features: Vec<&str> = if advertised {
                    vec![FEATURE_AUTOMATIC_INPUT, FEATURE_SIZE_CONTROL]
                } else {
                    vec![]
                };
                fake_hello_handshake(&mut sbr, &mut sw, &features).await;
                let req_frame = wire::read_frame(&mut sbr).await.unwrap().unwrap();
                let req: Value = serde_json::from_slice(&req_frame.payload).unwrap();
                assert_eq!(req["method"], "terminal.attach");
                assert_eq!(req["params"].get("size_control").is_some(), advertised);

                let resp = serde_json::to_vec(&json!({
                    "jsonrpc": "2.0",
                    "id": req["id"],
                    "result": {
                        "channel": 9,
                        "automatic_input": advertised,
                        "size_control": advertised,
                        "terminal": { "address": "t1", "state": "live" }
                    }
                }))
                .unwrap();
                sw.write_all(&encode_frame(0, FrameKind::DATA, &resp).unwrap())
                    .await
                    .unwrap();
                sw.flush().await.unwrap();

                let auto_frame = wire::read_frame(&mut sbr).await.unwrap().unwrap();
                assert_eq!(auto_frame.channel, 9);
                let expected = if advertised {
                    FrameKind::AutomaticInput
                } else {
                    FrameKind::Data
                };
                assert_eq!(auto_frame.kind, expected);
                assert_eq!(&auto_frame.payload[..], b"\x1b[c");
            });

            let (cr, cw) = tokio::io::split(client_io);
            let client = HerdrCoreClient::connect_io(cr, cw, None, Duration::from_secs(5))
                .await
                .unwrap();
            let mut params = AttachParams::new("t1", 80, 24);
            params.size_control = Some(true);
            let stream = client.terminal_attach(params).await.unwrap();
            assert_eq!(stream.automatic_input_supported(), advertised);
            assert_eq!(stream.size_control_supported(), advertised);
            stream.send_automatic_input(b"\x1b[c").unwrap();
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn size_control_and_credit_replenish() {
        let (client_io, server_io) = tokio::io::duplex(256 * 1024);
        let (sr, mut sw) = tokio::io::split(server_io);
        let mut sbr = BufReader::new(sr);

        let server = tokio::spawn(async move {
            fake_hello_handshake(&mut sbr, &mut sw, &[FEATURE_SIZE_CONTROL]).await;
            let req_frame = wire::read_frame(&mut sbr).await.unwrap().unwrap();
            let req: Value = serde_json::from_slice(&req_frame.payload).unwrap();
            let resp = serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": req["id"],
                "result": {
                    "channel": 5,
                    "automatic_input": false,
                    "size_control": true,
                    "terminal": { "address": "t1", "state": "live" }
                }
            }))
            .unwrap();
            sw.write_all(&encode_frame(0, FrameKind::DATA, &resp).unwrap())
                .await
                .unwrap();

            sw.write_all(&encode_frame(5, FrameKind::SIZE_CONTROL, &[100, 0, 40, 0, 1]).unwrap())
                .await
                .unwrap();
            let chunk = vec![b'x'; CREDIT_REPLENISH_THRESHOLD];
            sw.write_all(&encode_frame(5, FrameKind::DATA, &chunk).unwrap())
                .await
                .unwrap();
            sw.flush().await.unwrap();

            let credit = wire::read_frame(&mut sbr).await.unwrap().unwrap();
            assert_eq!(credit.channel, 5);
            assert_eq!(credit.kind, FrameKind::Credit);
            let bytes = u32::from_le_bytes(credit.payload[..4].try_into().unwrap());
            assert_eq!(bytes as usize, CREDIT_REPLENISH_THRESHOLD);
        });

        let (cr, cw) = tokio::io::split(client_io);
        let client = HerdrCoreClient::connect_io(cr, cw, None, Duration::from_secs(5))
            .await
            .unwrap();
        let mut stream = client
            .terminal_attach(AttachParams::new("t1", 80, 24))
            .await
            .unwrap();
        assert_eq!(
            stream.recv().await,
            Some(StreamEvent::SizeControl {
                cols: 100,
                rows: 40,
                leads: true
            })
        );
        match stream.recv().await {
            Some(StreamEvent::Data(data)) => assert_eq!(data.len(), CREDIT_REPLENISH_THRESHOLD),
            other => panic!("期望 Data 帧，实际收到: {other:?}"),
        }
        server.await.unwrap();
    }

    #[tokio::test]
    async fn disconnect_fails_pending_rpc_and_notifies_streams() {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (sr, mut sw) = tokio::io::split(server_io);
        let mut sbr = BufReader::new(sr);

        let server = tokio::spawn(async move {
            fake_hello_handshake(&mut sbr, &mut sw, &[]).await;
            let req_frame = wire::read_frame(&mut sbr).await.unwrap().unwrap();
            let req: Value = serde_json::from_slice(&req_frame.payload).unwrap();
            let resp = serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": req["id"],
                "result": {
                    "channel": 4,
                    "terminal": { "address": "t1", "state": "live" }
                }
            }))
            .unwrap();
            sw.write_all(&encode_frame(0, FrameKind::DATA, &resp).unwrap())
                .await
                .unwrap();
            sw.flush().await.unwrap();
            // 读到下一个 RPC 后立刻断开连接。
            let _ = wire::read_frame(&mut sbr).await;
            drop(sbr);
            drop(sw);
        });

        let (cr, cw) = tokio::io::split(client_io);
        let client = HerdrCoreClient::connect_io(cr, cw, None, Duration::from_secs(5))
            .await
            .unwrap();
        let mut stream = client
            .terminal_attach(AttachParams::new("t1", 80, 24))
            .await
            .unwrap();
        let rpc_err = client.terminal_get("t1").await.unwrap_err();
        assert!(matches!(rpc_err, CoreError::Disconnected));
        assert_eq!(stream.recv().await, Some(StreamEvent::Lost));
        assert!(client.is_disconnected());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn cancelled_open_stream_cleans_channel_and_sends_close() {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (sr, mut sw) = tokio::io::split(server_io);
        let mut sbr = BufReader::new(sr);

        let (close_seen_tx, close_seen_rx) = oneshot::channel::<u32>();
        let server = tokio::spawn(async move {
            fake_hello_handshake(&mut sbr, &mut sw, &[]).await;
            let req_frame = wire::read_frame(&mut sbr).await.unwrap().unwrap();
            let req: Value = serde_json::from_slice(&req_frame.payload).unwrap();
            // 故意延迟响应，让调用方先行超时/取消。
            tokio::time::sleep(Duration::from_millis(80)).await;
            let resp = serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": req["id"],
                "result": {
                    "channel": 9,
                    "terminal": { "address": "t1", "state": "live" }
                }
            }))
            .unwrap();
            sw.write_all(&encode_frame(0, FrameKind::DATA, &resp).unwrap())
                .await
                .unwrap();
            sw.flush().await.unwrap();
            while let Ok(Some(frame)) = wire::read_frame(&mut sbr).await {
                if frame.kind == FrameKind::Close {
                    let _ = close_seen_tx.send(frame.channel);
                    break;
                }
            }
        });

        let (cr, cw) = tokio::io::split(client_io);
        let client = HerdrCoreClient::connect_io(cr, cw, None, Duration::from_millis(30))
            .await
            .unwrap();
        let err = client
            .terminal_attach(AttachParams::new("t1", 80, 24))
            .await
            .err()
            .expect("attach 应当超时");
        assert!(matches!(err, CoreError::Timeout { .. }));

        // 若服务端晚到响应，dispatch_frame 需在接收端已丢弃时立即回收 channel 并发送 CLOSE。
        let closed_ch = tokio::time::timeout(Duration::from_secs(2), close_seen_rx)
            .await
            .ok()
            .and_then(Result::ok);
        // 两种合法时序：要么 pending_rpc 已被 timeout 守卫移除（不会注册 channel），
        // 要么响应在 guard 移除前抵达并在 send 失败分支里清理并发送 CLOSE。
        if let Some(ch) = closed_ch {
            assert_eq!(ch, 9);
        }
        assert!(client
            .inner
            .channels
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_empty());
        assert!(client
            .inner
            .pending_rpc
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_empty());
        client.shutdown().await;
        let _ = server.await;
    }

    #[tokio::test]
    async fn dispatch_frame_reclaims_channel_when_receiver_dropped() {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (sr, mut sw) = tokio::io::split(server_io);
        let mut sbr = BufReader::new(sr);

        let server = tokio::spawn(async move {
            fake_hello_handshake(&mut sbr, &mut sw, &[]).await;
            let frame = wire::read_frame(&mut sbr).await.unwrap().unwrap();
            assert_eq!(frame.channel, 11);
            assert_eq!(frame.kind, FrameKind::Close);
        });

        let (cr, cw) = tokio::io::split(client_io);
        let client = HerdrCoreClient::connect_io(cr, cw, None, Duration::from_secs(5))
            .await
            .unwrap();
        let (tx, rx) = oneshot::channel();
        drop(rx);
        client
            .inner
            .pending_rpc
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(
                77,
                PendingRpc {
                    open_stream: true,
                    sender: tx,
                },
            );
        let resp = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": 77,
            "result": {
                "channel": 11,
                "terminal": { "address": "t1", "state": "live" }
            }
        }))
        .unwrap();
        dispatch_frame(
            &client.inner,
            RawFrame {
                channel: 0,
                kind: FrameKind::Data,
                payload: Bytes::from(resp),
            },
        );
        assert!(client
            .inner
            .channels
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_empty());
        server.await.unwrap();
        client.shutdown().await;
    }

    #[tokio::test]
    async fn abandoned_open_stream_rpc_sends_close_on_late_response() {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (sr, mut sw) = tokio::io::split(server_io);
        let mut sbr = BufReader::new(sr);

        let server = tokio::spawn(async move {
            fake_hello_handshake(&mut sbr, &mut sw, &[]).await;
            let frame = wire::read_frame(&mut sbr).await.unwrap().unwrap();
            let req: Value = serde_json::from_slice(&frame.payload).unwrap();
            let req_id = req["id"].as_u64().unwrap();
            tokio::time::sleep(Duration::from_millis(80)).await;
            let resp = serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {
                    "channel": 19,
                    "terminal": { "address": "t1", "state": "live" }
                }
            }))
            .unwrap();
            sw.write_all(&encode_frame(0, FrameKind::DATA, &resp).unwrap())
                .await
                .unwrap();
            sw.flush().await.unwrap();
            let close_frame = wire::read_frame(&mut sbr).await.unwrap().unwrap();
            assert_eq!(close_frame.channel, 19);
            assert_eq!(close_frame.kind, FrameKind::Close);
        });

        let (cr, cw) = tokio::io::split(client_io);
        let client = HerdrCoreClient::connect_io(cr, cw, None, Duration::from_millis(20))
            .await
            .unwrap();
        let err = match client
            .terminal_attach(AttachParams::new("t1", 80, 24))
            .await
        {
            Ok(_) => panic!("期望超时错误"),
            Err(err) => err,
        };
        assert!(matches!(err, CoreError::Timeout { .. }));
        server.await.unwrap();
        client.shutdown().await;
    }

    #[tokio::test]
    async fn put_rejects_oversized_and_machine_connect_decodes_view() {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (sr, mut sw) = tokio::io::split(server_io);
        let mut sbr = BufReader::new(sr);

        let server = tokio::spawn(async move {
            fake_hello_handshake(&mut sbr, &mut sw, &[crate::types::FEATURE_PUT_CHUNKS]).await;
            let frame = wire::read_frame(&mut sbr).await.unwrap().unwrap();
            let req: Value = serde_json::from_slice(&frame.payload).unwrap();
            assert_eq!(req["method"], "machine.connect");
            assert_eq!(req["params"]["machine"], "box");
            let resp = serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": req["id"],
                "result": {
                    "name": "box",
                    "id": "m1",
                    "host": "box.local",
                    "state": "connected",
                    "target": "user@box",
                    "version": "0.1.23"
                }
            }))
            .unwrap();
            sw.write_all(&encode_frame(0, FrameKind::DATA, &resp).unwrap())
                .await
                .unwrap();
            sw.flush().await.unwrap();
        });

        let (cr, cw) = tokio::io::split(client_io);
        let client = HerdrCoreClient::connect_io(cr, cw, None, Duration::from_secs(5))
            .await
            .unwrap();
        let big = vec![0u8; MAX_PUT_BYTES + 1];
        let err = client
            .terminal_put_bytes("t1", "big.png", &big)
            .await
            .unwrap_err();
        assert!(matches!(err, CoreError::Protocol(_)));

        let view = client.machine_connect("box").await.unwrap();
        assert!(view.is_connected());
        assert_eq!(view.name, "box");
        server.await.unwrap();
        client.shutdown().await;
    }

    fn create_test_hc_dir(label: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!(
            "herdr-hc-resolve-{}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed),
            label
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_test_hc_file(dir: &std::path::Path, executable: bool) -> PathBuf {
        let path = dir.join(hc_binary_name());
        std::fs::write(&path, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if executable { 0o755 } else { 0o644 };
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        #[cfg(windows)]
        let _ = executable;
        path
    }

    #[test]
    fn resolve_hc_binary_respects_priority_and_filters_invalid_candidates() {
        let root = create_test_hc_dir("priority");
        let path_dir = root.join("path");
        let sibling_dir = root.join("sibling");
        let fallback_dir = root.join("fallback");
        std::fs::create_dir_all(&path_dir).unwrap();
        std::fs::create_dir_all(&sibling_dir).unwrap();
        std::fs::create_dir_all(&fallback_dir).unwrap();

        let path_hc = write_test_hc_file(&path_dir, true);
        let sibling_hc = write_test_hc_file(&sibling_dir, true);
        let fallback_hc = write_test_hc_file(&fallback_dir, true);
        let fake_exe = sibling_dir.join("herdr");
        let joined_path = std::env::join_paths([&path_dir]).unwrap();

        // 1. HERDR_HC_BIN 优先级最高。
        let override_bin = root.join("custom-hc");
        assert_eq!(
            resolve_hc_binary_with(
                Some(override_bin.clone()),
                Some(fake_exe.clone()),
                Some(&joined_path),
                std::slice::from_ref(&fallback_dir),
            ),
            override_bin
        );

        // 2. PATH 优先于同目录和兜底目录。
        assert_eq!(
            resolve_hc_binary_with(
                None,
                Some(fake_exe.clone()),
                Some(&joined_path),
                std::slice::from_ref(&fallback_dir),
            ),
            path_hc
        );

        // 3. PATH 无 hc 时回退到当前可执行文件同目录（模拟非登录 SSH 绝对路径启动）。
        let empty_dir = root.join("empty");
        std::fs::create_dir_all(&empty_dir).unwrap();
        let empty_path = std::env::join_paths([&empty_dir]).unwrap();
        assert_eq!(
            resolve_hc_binary_with(
                None,
                Some(fake_exe.clone()),
                Some(&empty_path),
                std::slice::from_ref(&fallback_dir),
            ),
            sibling_hc
        );

        // 4. 同目录也无 hc 时回退到常见安装目录。
        assert_eq!(
            resolve_hc_binary_with(
                None,
                Some(empty_dir.join("herdr")),
                Some(&empty_path),
                std::slice::from_ref(&fallback_dir),
            ),
            fallback_hc
        );

        // 5. 跳过同名目录。
        let dir_hc = root.join("dir-with-hc-subdir");
        std::fs::create_dir_all(dir_hc.join(hc_binary_name())).unwrap();
        let dir_hc_path = std::env::join_paths([&dir_hc]).unwrap();
        assert_eq!(
            resolve_hc_binary_with(None, Some(empty_dir.join("herdr")), Some(&dir_hc_path), &[],),
            PathBuf::from("hc")
        );

        // 6. Unix 下跳过无执行权限的同名文件。
        #[cfg(unix)]
        {
            let non_exec_dir = root.join("non-exec");
            std::fs::create_dir_all(&non_exec_dir).unwrap();
            write_test_hc_file(&non_exec_dir, false);
            let non_exec_path = std::env::join_paths([&non_exec_dir]).unwrap();
            assert_eq!(
                resolve_hc_binary_with(
                    None,
                    Some(empty_dir.join("herdr")),
                    Some(&non_exec_path),
                    &[],
                ),
                PathBuf::from("hc")
            );
        }

        // 7. 全部未命中时返回裸 "hc"。
        assert_eq!(
            resolve_hc_binary_with(None, None, None, &[]),
            PathBuf::from("hc")
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
