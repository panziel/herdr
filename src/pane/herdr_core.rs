//! 基于 `herdr-core`（`hc`）`AttachStream` 的窗格后端 IO 实现。
//! 保持与本地 PTY 相同的 `PaneTerminal` / `render_dirty` / `AppEvent` 契约，
//! 同时遵循 `herdr-core` 的退出保活、自动应答隔离（AUTOMATIC_INPUT）与尺寸主导权（SIZE_CONTROL）。

use std::io;
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, Instant};

use bytes::Bytes;
use herdr_core_client::{AttachStream, DisplayFacts, HerdrCoreClient, StreamEvent};
use serde_json::Value;
use tokio::sync::{mpsc, Notify};
use tracing::{debug, info, warn};

use super::{
    mark_detection_content_changed, process_and_publish_pty_bytes, AgentDetection, PaneTerminal,
    PtyBytesPublishContext, MIN_PANE_COLS, MIN_PANE_ROWS,
};
use crate::events::AppEvent;
use crate::layout::PaneId;
use crate::platform::ChildExitReason;
use crate::render_signal::RenderSignal;

pub(super) enum HerdrCoreIoCommand {
    WriteUserInput(Bytes),
    WriteAutomaticInput(Bytes),
    SubmitUserInput {
        text: Bytes,
        enter: Bytes,
        delay: Duration,
        deadline: Option<Instant>,
        reply: std::sync::mpsc::Sender<io::Result<()>>,
    },
    Resize {
        cols: u16,
        rows: u16,
        cell_width_px: u32,
        cell_height_px: u32,
        terminal_responses: Vec<Bytes>,
    },
    UpdateCellSize {
        cell_width_px: u32,
        cell_height_px: u32,
    },
    Focus(bool),
    Shutdown {
        kill_remote: bool,
    },
}

pub(super) struct HerdrCorePaneIo {
    address: String,
    client: HerdrCoreClient,
    control_tx: mpsc::UnboundedSender<HerdrCoreIoCommand>,
    remote_cwd: Arc<Mutex<Option<PathBuf>>>,
    size_leads: Arc<AtomicBool>,
    remote_size_dirty: Arc<AtomicBool>,
    pump_abort: tokio::task::AbortHandle,
}

pub(super) struct HerdrCorePumpContext {
    pub(super) pane_id: PaneId,
    pub(super) address: String,
    pub(super) client: HerdrCoreClient,
    pub(super) stream: AttachStream,
    pub(super) terminal: Arc<PaneTerminal>,
    pub(super) response_writer: mpsc::Sender<Bytes>,
    pub(super) child_pid: Arc<AtomicU32>,
    pub(super) reported_cwd: Arc<Mutex<Option<PathBuf>>>,
    pub(super) remote_cwd: Arc<Mutex<Option<PathBuf>>>,
    pub(super) initial_cell_px: (u32, u32),
    pub(super) content_seq: Arc<AtomicU64>,
    pub(super) content_write_lock: Arc<Mutex<()>>,
    pub(super) detection_content_seq: Arc<AtomicU64>,
    pub(super) compression_wake: super::TerminalCompressionWake,
    pub(super) render_notify: Arc<Notify>,
    pub(super) render_dirty: Arc<RenderSignal>,
    pub(super) events: mpsc::Sender<AppEvent>,
    pub(super) agent_detection: AgentDetection,
}

impl HerdrCorePaneIo {
    pub(super) fn spawn(ctx: HerdrCorePumpContext) -> Self {
        let address = ctx.address.clone();
        let client = ctx.client.clone();
        let remote_cwd = ctx.remote_cwd.clone();
        let size_leads = Arc::new(AtomicBool::new(true));
        let remote_size_dirty = Arc::new(AtomicBool::new(false));
        let (control_tx, control_rx) = mpsc::unbounded_channel();
        let rt = tokio::runtime::Handle::current();
        let pump_handle = tokio::spawn(run_pump(
            ctx,
            control_rx,
            size_leads.clone(),
            remote_size_dirty.clone(),
            rt,
        ));

        Self {
            address,
            client,
            control_tx,
            remote_cwd,
            size_leads,
            remote_size_dirty,
            pump_abort: pump_handle.abort_handle(),
        }
    }

    pub(super) fn take_remote_resize_dirty(&self) -> bool {
        self.remote_size_dirty.swap(false, Ordering::AcqRel)
    }

    pub(super) fn size_leads(&self) -> bool {
        self.size_leads.load(Ordering::Acquire)
    }

    pub(super) fn address(&self) -> &str {
        &self.address
    }

    pub(super) fn remote_cwd(&self) -> Option<PathBuf> {
        self.remote_cwd
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }

    pub(super) fn set_remote_cwd(&self, cwd: Option<PathBuf>) {
        *self
            .remote_cwd
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = cwd;
    }

    pub(super) fn try_send_bytes(
        &self,
        bytes: Bytes,
    ) -> Result<(), mpsc::error::TrySendError<Bytes>> {
        self.control_tx
            .send(HerdrCoreIoCommand::WriteUserInput(bytes))
            .map_err(|err| match err.0 {
                HerdrCoreIoCommand::WriteUserInput(bytes) => {
                    mpsc::error::TrySendError::Closed(bytes)
                }
                _ => mpsc::error::TrySendError::Closed(Bytes::new()),
            })
    }

    pub(super) fn write_terminal_response(&self, response: impl FnOnce() -> Option<Bytes>) {
        if let Some(bytes) = response().filter(|bytes| !bytes.is_empty()) {
            let _ = self
                .control_tx
                .send(HerdrCoreIoCommand::WriteAutomaticInput(bytes));
        }
    }

    pub(super) fn resize(
        &self,
        rows: u16,
        cols: u16,
        cell_width_px: u32,
        cell_height_px: u32,
        terminal_responses: Vec<Bytes>,
    ) {
        let _ = self.control_tx.send(HerdrCoreIoCommand::Resize {
            cols,
            rows,
            cell_width_px,
            cell_height_px,
            terminal_responses,
        });
    }

    pub(super) fn update_cell_size(&self, cell_width_px: u32, cell_height_px: u32) {
        if cell_width_px > 0 && cell_height_px > 0 {
            let _ = self.control_tx.send(HerdrCoreIoCommand::UpdateCellSize {
                cell_width_px,
                cell_height_px,
            });
        }
    }

    pub(super) fn set_focus(&self, focused: bool) {
        let _ = self.control_tx.send(HerdrCoreIoCommand::Focus(focused));
    }

    pub(super) fn queue_user_input_submission(
        &self,
        text: Bytes,
        enter: Bytes,
        delay: Duration,
        deadline: Option<Instant>,
    ) -> io::Result<std::sync::mpsc::Receiver<io::Result<()>>> {
        let (reply_tx, reply_rx) = std::sync::mpsc::channel();
        self.control_tx
            .send(HerdrCoreIoCommand::SubmitUserInput {
                text,
                enter,
                delay,
                deadline,
                reply: reply_tx,
            })
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "herdr-core 窗格通道已关闭"))?;
        Ok(reply_rx)
    }

    /// 显式关闭窗格：先中止 attach 泵释放流，再独立异步请求 core 结束对应终端。
    /// 不经由 control_tx 转发，避免紧随其后的 Drop::abort 取消 kill 请求。
    pub(super) fn shutdown_kill_remote(&self) {
        self.pump_abort.abort();
        let client = self.client.clone();
        let address = self.address.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                if let Err(err) = client.terminal_kill(&address).await {
                    warn!(address = %address, error = %err, "关闭窗格时结束 herdr-core 终端失败");
                }
            });
        }
    }

    /// 仅断开本地 attach，保留远端终端在 herdr-core 内继续运行。
    pub(super) fn detach(&self) {
        let _ = self
            .control_tx
            .send(HerdrCoreIoCommand::Shutdown { kill_remote: false });
        self.pump_abort.abort();
    }
}

impl Drop for HerdrCorePaneIo {
    fn drop(&mut self) {
        // 默认 Drop 只断开 attach 流，绝不杀掉 herdr-core 中托管的终端。
        self.pump_abort.abort();
    }
}

async fn run_pump(
    mut ctx: HerdrCorePumpContext,
    mut control_rx: mpsc::UnboundedReceiver<HerdrCoreIoCommand>,
    size_leads: Arc<AtomicBool>,
    remote_size_dirty: Arc<AtomicBool>,
    delay_rt: tokio::runtime::Handle,
) {
    let publish_ctx = PtyBytesPublishContext {
        pane_id: ctx.pane_id,
        terminal: ctx.terminal.clone(),
        response_writer: ctx.response_writer.clone(),
        child_pid: ctx.child_pid.clone(),
        reported_cwd: ctx.reported_cwd.clone(),
        content_seq: ctx.content_seq.clone(),
        content_write_lock: ctx.content_write_lock.clone(),
        detection_content_seq: ctx.detection_content_seq.clone(),
        compression_wake: ctx.compression_wake.clone(),
        render_notify: ctx.render_notify.clone(),
        render_dirty: ctx.render_dirty.clone(),
        events: ctx.events.clone(),
        delay_rt,
        agent_detection: ctx.agent_detection,
    };

    let mut cell_px: (u32, u32) = ctx.initial_cell_px;

    loop {
        tokio::select! {
            stream_event = ctx.stream.recv() => {
                let Some(event) = stream_event else {
                    debug!(pane = ctx.pane_id.raw(), address = %ctx.address, "herdr-core 流已结束");
                    break;
                };
                match event {
                    StreamEvent::Data(bytes) => {
                        let outcome = process_and_publish_pty_bytes(&publish_ctx, &bytes);
                        if !outcome.terminal_responses.is_empty() {
                            for resp in outcome.terminal_responses {
                                if let Err(err) = ctx.stream.send_automatic_input(&resp) {
                                    warn!(
                                        pane = ctx.pane_id.raw(),
                                        address = %ctx.address,
                                        error = %err,
                                        "回写终端自动应答失败"
                                    );
                                    break;
                                }
                            }
                        }
                        if let Some(cwd) = outcome.newly_reported_cwd {
                            *ctx.remote_cwd
                                .lock()
                                .unwrap_or_else(|poison| poison.into_inner()) = Some(cwd);
                        }
                    }
                    StreamEvent::SizeControl { cols, rows, leads } => {
                        let was_leader = size_leads.swap(leads, Ordering::AcqRel);
                        if !leads && cols > 0 && rows > 0 {
                            let [cw, ch] = resolved_cell_px(cell_px).unwrap_or([0, 0]);
                            apply_remote_resize(&ctx, cols, rows, (cw, ch), &remote_size_dirty);
                        } else if leads {
                            send_cell_facts_if_known(&ctx, cell_px);
                            if !was_leader {
                                remote_size_dirty.store(true, Ordering::Release);
                                if ctx.render_dirty.request_pty(ctx.pane_id) {
                                    ctx.render_notify.notify_one();
                                }
                            }
                        }
                    }
                    StreamEvent::Resize { cols, rows } => {
                        if !size_leads.load(Ordering::Acquire) && cols > 0 && rows > 0 {
                            let [cw, ch] = resolved_cell_px(cell_px).unwrap_or([0, 0]);
                            apply_remote_resize(&ctx, cols, rows, (cw, ch), &remote_size_dirty);
                        }
                    }
                    StreamEvent::Closed(reason) => {
                        handle_stream_closed(&ctx, &reason).await;
                        break;
                    }
                    StreamEvent::Lost => {
                        info!(
                            pane = ctx.pane_id.raw(),
                            address = %ctx.address,
                            "herdr-core 连接中断，保留窗格等待重连"
                        );
                        break;
                    }
                }
            }
            command = control_rx.recv() => {
                let Some(command) = command else {
                    ctx.stream.close();
                    break;
                };
                match command {
                    HerdrCoreIoCommand::WriteUserInput(bytes) => {
                        if let Err(err) = ctx.stream.send_input(&bytes) {
                            warn!(
                                pane = ctx.pane_id.raw(),
                                address = %ctx.address,
                                error = %err,
                                "发送用户输入到 herdr-core 失败"
                            );
                        }
                    }
                    HerdrCoreIoCommand::WriteAutomaticInput(bytes) => {
                        if let Err(err) = ctx.stream.send_automatic_input(&bytes) {
                            warn!(
                                pane = ctx.pane_id.raw(),
                                address = %ctx.address,
                                error = %err,
                                "发送自动应答到 herdr-core 失败"
                            );
                        }
                    }
                    HerdrCoreIoCommand::SubmitUserInput {
                        text,
                        enter,
                        delay,
                        deadline,
                        reply,
                    } => {
                        let outcome = submit_input_async(
                            &ctx.stream,
                            &text,
                            &enter,
                            delay,
                            deadline,
                        )
                        .await;
                        let _ = reply.send(outcome);
                    }
                    HerdrCoreIoCommand::UpdateCellSize {
                        cell_width_px,
                        cell_height_px,
                    } => {
                        if cell_width_px > 0 && cell_height_px > 0 {
                            cell_px = (cell_width_px, cell_height_px);
                            send_cell_facts_if_known(&ctx, cell_px);
                        }
                    }
                    HerdrCoreIoCommand::Resize {
                        cols,
                        rows,
                        cell_width_px,
                        cell_height_px,
                        terminal_responses,
                    } => {
                        if cell_width_px > 0 && cell_height_px > 0 {
                            cell_px = (cell_width_px, cell_height_px);
                        }
                        for resp in terminal_responses {
                            if let Err(err) = ctx.stream.send_automatic_input(&resp) {
                                warn!(
                                    pane = ctx.pane_id.raw(),
                                    address = %ctx.address,
                                    error = %err,
                                    "resize 阶段回写终端应答失败"
                                );
                            }
                        }
                        if size_leads.load(Ordering::Acquire) {
                            if let Err(err) = ctx.stream.send_resize(cols, rows) {
                                warn!(
                                    pane = ctx.pane_id.raw(),
                                    address = %ctx.address,
                                    error = %err,
                                    "发送 RESIZE 到 herdr-core 失败"
                                );
                            }
                            send_cell_facts_if_known(&ctx, cell_px);
                        } else if cell_width_px > 0 && cell_height_px > 0 {
                            send_cell_facts_if_known(&ctx, cell_px);
                        }
                    }
                    HerdrCoreIoCommand::Focus(focused) => {
                        if let Err(err) = ctx.stream.send_focus(focused) {
                            warn!(
                                pane = ctx.pane_id.raw(),
                                address = %ctx.address,
                                error = %err,
                                "发送 FOCUS 到 herdr-core 失败"
                            );
                        }
                        if focused {
                            send_cell_facts_if_known(&ctx, cell_px);
                        }
                    }
                    HerdrCoreIoCommand::Shutdown { kill_remote } => {
                        ctx.stream.close();
                        if kill_remote {
                            let client = ctx.client.clone();
                            let address = ctx.address.clone();
                            let pane = ctx.pane_id.raw();
                            tokio::spawn(async move {
                                if let Err(err) = client.terminal_kill(&address).await {
                                    warn!(pane, address = %address, error = %err, "关闭窗格时结束 herdr-core 终端失败");
                                }
                            });
                        }
                        break;
                    }
                }
            }
        }
    }
}

fn resolved_cell_px(cell_px: (u32, u32)) -> Option<[u32; 2]> {
    if cell_px.0 > 0 && cell_px.1 > 0 {
        Some([cell_px.0, cell_px.1])
    } else {
        crate::terminal::active_host_cell_size()
    }
}

fn send_cell_facts_if_known(ctx: &HerdrCorePumpContext, cell_px: (u32, u32)) {
    if let Some(cell) = resolved_cell_px(cell_px) {
        let facts = DisplayFacts {
            cell: Some(cell),
            ..Default::default()
        };
        if let Err(err) = ctx.stream.send_facts(&facts) {
            warn!(
                pane = ctx.pane_id.raw(),
                address = %ctx.address,
                error = %err,
                "发送 FACTS 到 herdr-core 失败"
            );
        }
    }
}

fn apply_remote_resize(
    ctx: &HerdrCorePumpContext,
    cols: u16,
    rows: u16,
    cell_px: (u32, u32),
    remote_size_dirty: &AtomicBool,
) {
    let cols = cols.max(MIN_PANE_COLS);
    let rows = rows.max(MIN_PANE_ROWS);
    let _guard = ctx
        .content_write_lock
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    ctx.content_seq.fetch_add(1, Ordering::AcqRel);
    let _ = ctx.terminal.resize(rows, cols, cell_px.0, cell_px.1);
    ctx.content_seq.fetch_add(1, Ordering::Release);
    drop(_guard);
    remote_size_dirty.store(true, Ordering::Release);
    ctx.compression_wake.wake();
    mark_detection_content_changed(&ctx.detection_content_seq);
    if ctx.render_dirty.request_pty(ctx.pane_id) {
        ctx.render_notify.notify_one();
    }
}

async fn submit_input_async(
    stream: &AttachStream,
    text: &[u8],
    enter: &[u8],
    delay: Duration,
    deadline: Option<Instant>,
) -> io::Result<()> {
    if deadline.is_some_and(|limit| Instant::now() >= limit) {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "提交输入已超过截止时间",
        ));
    }
    stream
        .send_input(text)
        .map_err(|err| io::Error::new(io::ErrorKind::BrokenPipe, err.to_string()))?;
    if !delay.is_zero() {
        let sleep_for = match deadline {
            Some(limit) => delay.min(limit.saturating_duration_since(Instant::now())),
            None => delay,
        };
        if !sleep_for.is_zero() {
            tokio::time::sleep(sleep_for).await;
        }
        if deadline.is_some_and(|limit| Instant::now() >= limit) {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "提交回车前已超过截止时间",
            ));
        }
    }
    stream
        .send_input(enter)
        .map_err(|err| io::Error::new(io::ErrorKind::BrokenPipe, err.to_string()))
}

async fn handle_stream_closed(ctx: &HerdrCorePumpContext, reason: &Value) {
    let kind = reason
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let exit_code = reason
        .get("exit_code")
        .and_then(Value::as_i64)
        .and_then(|v| i32::try_from(v).ok());

    let terminal_ended = matches!(kind, "exited" | "killed");
    if !terminal_ended {
        info!(
            pane = ctx.pane_id.raw(),
            address = %ctx.address,
            reason = %reason,
            "herdr-core 流因恢复或重连事件关闭，保留窗格等待 restarted"
        );
        return;
    }

    let exit_reason = if kind == "killed" {
        ChildExitReason::Interrupted
    } else {
        ChildExitReason::Exited
    };
    let _ = ctx
        .events
        .send(AppEvent::PaneExitStatus {
            pane_id: ctx.pane_id,
            exit_code,
        })
        .await;
    let _ = ctx
        .events
        .send(AppEvent::PaneDied {
            pane_id: ctx.pane_id,
            exit_reason,
        })
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pane::PaneRuntime;
    use herdr_core_client::{
        wire::{self, encode_frame, FrameKind},
        AttachParams, FEATURE_SIZE_CONTROL,
    };
    use serde_json::json;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    #[tokio::test]
    async fn non_leader_size_control_resizes_locally_without_echoing_resize() {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (sr, mut sw) = tokio::io::split(server_io);
        let mut sbr = BufReader::new(sr);

        let (seen_resize_tx, mut seen_resize_rx) = mpsc::channel::<(u16, u16)>(4);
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
                    "features": [FEATURE_SIZE_CONTROL]
                }
            }))
            .unwrap();
            hello_resp.push(b'\n');
            sw.write_all(&hello_resp).await.unwrap();
            sw.flush().await.unwrap();

            let attach_frame = wire::read_frame(&mut sbr).await.unwrap().unwrap();
            let attach_req: Value = serde_json::from_slice(&attach_frame.payload).unwrap();
            let attach_resp = serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": attach_req["id"],
                "result": {
                    "channel": 3,
                    "automatic_input": false,
                    "size_control": true,
                    "terminal": { "address": "t1", "state": "live", "cols": 80, "rows": 24 }
                }
            }))
            .unwrap();
            sw.write_all(&encode_frame(0, FrameKind::DATA, &attach_resp).unwrap())
                .await
                .unwrap();
            // flags = 0 表示当前查看器不是尺寸 leader。
            sw.write_all(&encode_frame(3, FrameKind::SIZE_CONTROL, &[120, 0, 36, 0, 0]).unwrap())
                .await
                .unwrap();
            sw.flush().await.unwrap();

            while let Ok(Some(frame)) = wire::read_frame(&mut sbr).await {
                if frame.channel == 3 && frame.kind == FrameKind::Resize {
                    if let Ok(size) = wire::decode_resize(&frame.payload) {
                        let _ = seen_resize_tx.send(size).await;
                    }
                }
            }
        });

        let (cr, cw) = tokio::io::split(client_io);
        let client = HerdrCoreClient::connect_io(cr, cw, None, Duration::from_secs(5))
            .await
            .unwrap();
        let stream = client
            .terminal_attach(AttachParams::new("t1", 80, 24))
            .await
            .unwrap();
        let (events, _events_rx) = mpsc::channel(8);
        let render_notify = Arc::new(Notify::new());
        let render_dirty = Arc::new(RenderSignal::new());
        let runtime = PaneRuntime::from_herdr_core_stream(
            PaneId::from_raw(1),
            client.clone(),
            stream,
            0,
            crate::terminal_theme::TerminalTheme::default(),
            None,
            events,
            render_notify.clone(),
            render_dirty,
            AgentDetection::Disabled,
        )
        .unwrap();

        tokio::time::timeout(Duration::from_secs(2), render_notify.notified())
            .await
            .unwrap();
        assert_eq!(runtime.terminal.dimensions(), Some((120, 36)));

        // 即使上层再次调用 resize，非 leader 也不得向 core 回发 RESIZE 帧，且本地网格需保持远端尺寸。
        runtime.resize(40, 130, 8, 16);
        assert_eq!(runtime.terminal.dimensions(), Some((120, 36)));
        let unexpected =
            tokio::time::timeout(Duration::from_millis(120), seen_resize_rx.recv()).await;
        assert!(unexpected.is_err(), "非 leader 不应向 core 回发 RESIZE 帧");

        drop(runtime);
        client.shutdown().await;
        server.await.unwrap();
    }

    #[tokio::test]
    async fn handle_stream_closed_emits_exit_only_for_terminal_endings() {
        let (client_io, server_io) = tokio::io::duplex(16 * 1024);
        let (cr, cw) = tokio::io::split(client_io);
        let (sr, mut sw) = tokio::io::split(server_io);
        let mut sbr = BufReader::new(sr);
        let handshake = tokio::spawn(async move {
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

            let attach_frame = wire::read_frame(&mut sbr).await.unwrap().unwrap();
            let attach_req: Value = serde_json::from_slice(&attach_frame.payload).unwrap();
            let attach_resp = serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": attach_req["id"],
                "result": {
                    "channel": 2,
                    "automatic_input": false,
                    "size_control": false,
                    "terminal": { "address": "t1", "state": "live", "cols": 80, "rows": 24 }
                }
            }))
            .unwrap();
            sw.write_all(&encode_frame(0, FrameKind::DATA, &attach_resp).unwrap())
                .await
                .unwrap();
            sw.flush().await.unwrap();
            (sbr, sw)
        });

        let client = HerdrCoreClient::connect_io(cr, cw, None, Duration::from_secs(5))
            .await
            .unwrap();
        let stream = client
            .terminal_attach(AttachParams::new("t1", 80, 24))
            .await
            .unwrap();
        let _server_keep = handshake.await.unwrap();
        let (events, mut events_rx) = mpsc::channel(8);
        let (response_writer, _resp_rx) = mpsc::channel(4);
        let ghostty = crate::ghostty::Terminal::new(80, 24, 0).unwrap();
        let terminal = Arc::new(PaneTerminal::new(
            crate::pane::GhosttyPaneTerminal::new(ghostty, response_writer.clone()).unwrap(),
        ));
        let ctx = HerdrCorePumpContext {
            pane_id: PaneId::from_raw(7),
            address: "t1".into(),
            client: client.clone(),
            stream,
            terminal,
            response_writer,
            child_pid: Arc::new(AtomicU32::new(0)),
            reported_cwd: Arc::new(Mutex::new(None)),
            remote_cwd: Arc::new(Mutex::new(None)),
            initial_cell_px: (0, 0),
            content_seq: Arc::new(AtomicU64::new(0)),
            content_write_lock: Arc::new(Mutex::new(())),
            detection_content_seq: Arc::new(AtomicU64::new(0)),
            compression_wake: super::super::TerminalCompressionWake {
                notify: Arc::new(Notify::new()),
                generation: Arc::new(AtomicU64::new(0)),
            },
            render_notify: Arc::new(Notify::new()),
            render_dirty: Arc::new(RenderSignal::new()),
            events,
            agent_detection: AgentDetection::Disabled,
        };

        handle_stream_closed(&ctx, &json!({ "reason": "holder_lost" })).await;
        assert!(
            events_rx.try_recv().is_err(),
            "holder_lost 不应发出退出事件"
        );

        handle_stream_closed(&ctx, &json!({ "reason": "exited", "exit_code": 0 })).await;
        assert!(matches!(
            events_rx.try_recv().unwrap(),
            AppEvent::PaneExitStatus {
                exit_code: Some(0),
                ..
            }
        ));
        assert!(matches!(
            events_rx.try_recv().unwrap(),
            AppEvent::PaneDied {
                exit_reason: ChildExitReason::Exited,
                ..
            }
        ));

        handle_stream_closed(&ctx, &json!({ "reason": "killed" })).await;
        assert!(matches!(
            events_rx.try_recv().unwrap(),
            AppEvent::PaneExitStatus {
                exit_code: None,
                ..
            }
        ));
        assert!(matches!(
            events_rx.try_recv().unwrap(),
            AppEvent::PaneDied {
                exit_reason: ChildExitReason::Interrupted,
                ..
            }
        ));

        drop(ctx);
        client.shutdown().await;
    }

    #[tokio::test]
    async fn remote_pane_isolates_pid_and_preserves_updated_remote_cwd() {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (sr, mut sw) = tokio::io::split(server_io);
        let mut sbr = BufReader::new(sr);
        let (send_data_tx, send_data_rx) = tokio::sync::oneshot::channel::<()>();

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

            let attach_frame = wire::read_frame(&mut sbr).await.unwrap().unwrap();
            let attach_req: Value = serde_json::from_slice(&attach_frame.payload).unwrap();
            let attach_resp = serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": attach_req["id"],
                "result": {
                    "channel": 5,
                    "automatic_input": false,
                    "size_control": false,
                    "terminal": {
                        "address": "box/t1",
                        "state": "live",
                        "cols": 80,
                        "rows": 24,
                        "pid": 1,
                        "cwd": "/initial"
                    }
                }
            }))
            .unwrap();
            sw.write_all(&encode_frame(0, FrameKind::DATA, &attach_resp).unwrap())
                .await
                .unwrap();
            sw.flush().await.unwrap();

            let _ = send_data_rx.await;
            sw.write_all(&encode_frame(5, FrameKind::DATA, b"hello remote\r\n").unwrap())
                .await
                .unwrap();
            sw.flush().await.unwrap();
        });

        let (cr, cw) = tokio::io::split(client_io);
        let client = HerdrCoreClient::connect_io(cr, cw, None, Duration::from_secs(5))
            .await
            .unwrap();
        let stream = client
            .terminal_attach(AttachParams::new("box/t1", 80, 24))
            .await
            .unwrap();
        let (events, _events_rx) = mpsc::channel(8);
        let render_notify = Arc::new(Notify::new());
        let render_dirty = Arc::new(RenderSignal::new());
        let runtime = PaneRuntime::from_herdr_core_stream(
            PaneId::from_raw(9),
            client.clone(),
            stream,
            0,
            crate::terminal_theme::TerminalTheme::default(),
            None,
            events,
            render_notify.clone(),
            render_dirty,
            AgentDetection::Disabled,
        )
        .unwrap();

        assert_eq!(runtime.child_pid(), None);
        runtime.update_herdr_core_cwd(Some(PathBuf::from("/updated")));
        let _ = send_data_tx.send(());
        tokio::time::timeout(Duration::from_secs(2), render_notify.notified())
            .await
            .unwrap();

        let expected = Some(PathBuf::from("/updated"));
        assert_eq!(runtime.cwd(), expected);
        assert_eq!(runtime.cwd_for_persistence(), expected);
        assert_eq!(runtime.follow_cwd(), expected);

        drop(runtime);
        client.shutdown().await;
        server.await.unwrap();
    }

    #[tokio::test]
    async fn regaining_size_control_uses_remote_size_dirty_to_restore_local_dimensions() {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (sr, mut sw) = tokio::io::split(server_io);
        let mut sbr = BufReader::new(sr);
        let (lead_tx, lead_rx) = tokio::sync::oneshot::channel::<()>();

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
                    "features": [FEATURE_SIZE_CONTROL]
                }
            }))
            .unwrap();
            hello_resp.push(b'\n');
            sw.write_all(&hello_resp).await.unwrap();
            sw.flush().await.unwrap();

            let attach_frame = wire::read_frame(&mut sbr).await.unwrap().unwrap();
            let attach_req: Value = serde_json::from_slice(&attach_frame.payload).unwrap();
            let attach_resp = serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": attach_req["id"],
                "result": {
                    "channel": 6,
                    "automatic_input": false,
                    "size_control": true,
                    "terminal": { "address": "t1", "state": "live", "cols": 80, "rows": 24 }
                }
            }))
            .unwrap();
            sw.write_all(&encode_frame(0, FrameKind::DATA, &attach_resp).unwrap())
                .await
                .unwrap();
            sw.write_all(&encode_frame(6, FrameKind::SIZE_CONTROL, &[120, 0, 36, 0, 0]).unwrap())
                .await
                .unwrap();
            sw.flush().await.unwrap();

            let _ = lead_rx.await;
            // flags = 1 表示恢复为 leader。
            sw.write_all(&encode_frame(6, FrameKind::SIZE_CONTROL, &[120, 0, 36, 0, 1]).unwrap())
                .await
                .unwrap();
            sw.flush().await.unwrap();
        });

        let (cr, cw) = tokio::io::split(client_io);
        let client = HerdrCoreClient::connect_io(cr, cw, None, Duration::from_secs(5))
            .await
            .unwrap();
        let stream = client
            .terminal_attach(AttachParams::new("t1", 80, 24))
            .await
            .unwrap();
        let (events, _events_rx) = mpsc::channel(8);
        let render_notify = Arc::new(Notify::new());
        let render_dirty = Arc::new(RenderSignal::new());
        let runtime = PaneRuntime::from_herdr_core_stream(
            PaneId::from_raw(10),
            client.clone(),
            stream,
            0,
            crate::terminal_theme::TerminalTheme::default(),
            None,
            events,
            render_notify.clone(),
            render_dirty,
            AgentDetection::Disabled,
        )
        .unwrap();

        tokio::time::timeout(Duration::from_secs(2), render_notify.notified())
            .await
            .unwrap();
        assert_eq!(runtime.terminal.dimensions(), Some((120, 36)));

        let _ = lead_tx.send(());
        let deadline = Instant::now() + Duration::from_secs(2);
        while !runtime.io.allows_local_resize() {
            assert!(Instant::now() < deadline, "等待恢复 size leader 超时");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // current_size 仍为 (24, 80)，因 remote_size_dirty 置位必须执行 resize 同步回 80x24。
        runtime.resize(24, 80, 0, 0);
        assert_eq!(runtime.terminal.dimensions(), Some((80, 24)));
        // 脏标消费后再次调用同尺寸走无锁短路。
        assert!(!runtime.io.take_remote_resize_dirty());

        drop(runtime);
        client.shutdown().await;
        server.await.unwrap();
    }

    #[tokio::test]
    async fn non_leader_resize_sends_facts_without_resize_and_keeps_remote_grid() {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (sr, mut sw) = tokio::io::split(server_io);
        let mut sbr = BufReader::new(sr);

        let (seen_resize_tx, mut seen_resize_rx) = mpsc::channel::<(u16, u16)>(4);
        let (seen_facts_tx, mut seen_facts_rx) = mpsc::channel::<Value>(4);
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
                    "features": [FEATURE_SIZE_CONTROL]
                }
            }))
            .unwrap();
            hello_resp.push(b'\n');
            sw.write_all(&hello_resp).await.unwrap();
            sw.flush().await.unwrap();

            let attach_frame = wire::read_frame(&mut sbr).await.unwrap().unwrap();
            let attach_req: Value = serde_json::from_slice(&attach_frame.payload).unwrap();
            let attach_resp = serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": attach_req["id"],
                "result": {
                    "channel": 8,
                    "automatic_input": false,
                    "size_control": true,
                    "terminal": { "address": "t1", "state": "live", "cols": 80, "rows": 24 }
                }
            }))
            .unwrap();
            sw.write_all(&encode_frame(0, FrameKind::DATA, &attach_resp).unwrap())
                .await
                .unwrap();
            sw.write_all(&encode_frame(8, FrameKind::SIZE_CONTROL, &[120, 0, 36, 0, 0]).unwrap())
                .await
                .unwrap();
            sw.flush().await.unwrap();

            while let Ok(Some(frame)) = wire::read_frame(&mut sbr).await {
                if frame.channel == 8 && frame.kind == FrameKind::Resize {
                    if let Ok(size) = wire::decode_resize(&frame.payload) {
                        let _ = seen_resize_tx.send(size).await;
                    }
                } else if frame.channel == 8 && frame.kind == FrameKind::Facts {
                    if let Ok(facts) = serde_json::from_slice::<Value>(&frame.payload) {
                        let _ = seen_facts_tx.send(facts).await;
                    }
                }
            }
        });

        let (cr, cw) = tokio::io::split(client_io);
        let client = HerdrCoreClient::connect_io(cr, cw, None, Duration::from_secs(5))
            .await
            .unwrap();
        let stream = client
            .terminal_attach(AttachParams::new("t1", 80, 24))
            .await
            .unwrap();
        let (events, _events_rx) = mpsc::channel(8);
        let render_notify = Arc::new(Notify::new());
        let render_dirty = Arc::new(RenderSignal::new());
        let runtime = PaneRuntime::from_herdr_core_stream(
            PaneId::from_raw(11),
            client.clone(),
            stream,
            0,
            crate::terminal_theme::TerminalTheme::default(),
            None,
            events,
            render_notify.clone(),
            render_dirty,
            AgentDetection::Disabled,
        )
        .unwrap();

        tokio::time::timeout(Duration::from_secs(2), render_notify.notified())
            .await
            .unwrap();
        assert_eq!(runtime.terminal.dimensions(), Some((120, 36)));

        runtime.resize(40, 130, 16, 36);
        let facts = tokio::time::timeout(Duration::from_secs(2), seen_facts_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(facts, json!({ "cell": [16, 36] }));
        assert_eq!(runtime.terminal.dimensions(), Some((120, 36)));
        assert_eq!(runtime.current_size(), (24, 80));
        let unexpected =
            tokio::time::timeout(Duration::from_millis(120), seen_resize_rx.recv()).await;
        assert!(unexpected.is_err(), "非 leader 不应向 core 回发 RESIZE 帧");

        drop(runtime);
        client.shutdown().await;
        server.await.unwrap();
    }

    #[tokio::test]
    async fn regaining_leader_and_focus_resend_cell_facts() {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (sr, mut sw) = tokio::io::split(server_io);
        let mut sbr = BufReader::new(sr);
        let (lead_tx, lead_rx) = tokio::sync::oneshot::channel::<()>();
        let (seen_facts_tx, mut seen_facts_rx) = mpsc::channel::<Value>(8);
        let (seen_focus_tx, mut seen_focus_rx) = mpsc::channel::<bool>(4);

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
                    "features": [FEATURE_SIZE_CONTROL]
                }
            }))
            .unwrap();
            hello_resp.push(b'\n');
            sw.write_all(&hello_resp).await.unwrap();
            sw.flush().await.unwrap();

            let attach_frame = wire::read_frame(&mut sbr).await.unwrap().unwrap();
            let attach_req: Value = serde_json::from_slice(&attach_frame.payload).unwrap();
            let attach_resp = serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": attach_req["id"],
                "result": {
                    "channel": 9,
                    "automatic_input": false,
                    "size_control": true,
                    "terminal": { "address": "t1", "state": "live", "cols": 80, "rows": 24 }
                }
            }))
            .unwrap();
            sw.write_all(&encode_frame(0, FrameKind::DATA, &attach_resp).unwrap())
                .await
                .unwrap();
            sw.write_all(&encode_frame(9, FrameKind::SIZE_CONTROL, &[120, 0, 36, 0, 0]).unwrap())
                .await
                .unwrap();
            sw.flush().await.unwrap();

            let mut lead_rx = Some(lead_rx);
            loop {
                tokio::select! {
                    maybe_lead = async {
                        match lead_rx.as_mut() {
                            Some(rx) => rx.await.ok(),
                            None => std::future::pending().await,
                        }
                    } => {
                        lead_rx = None;
                        if maybe_lead.is_some() {
                            sw.write_all(&encode_frame(9, FrameKind::SIZE_CONTROL, &[120, 0, 36, 0, 1]).unwrap())
                                .await
                                .unwrap();
                            sw.flush().await.unwrap();
                        }
                    }
                    frame = wire::read_frame(&mut sbr) => {
                        let Ok(Some(frame)) = frame else { break };
                        if frame.channel == 9 && frame.kind == FrameKind::Facts {
                            if let Ok(facts) = serde_json::from_slice::<Value>(&frame.payload) {
                                let _ = seen_facts_tx.send(facts).await;
                            }
                        } else if frame.channel == 9 && frame.kind == FrameKind::Focus {
                            if let Some(&b) = frame.payload.first() {
                                let _ = seen_focus_tx.send(b != 0).await;
                            }
                        }
                    }
                }
            }
        });

        let (cr, cw) = tokio::io::split(client_io);
        let client = HerdrCoreClient::connect_io(cr, cw, None, Duration::from_secs(5))
            .await
            .unwrap();
        let stream = client
            .terminal_attach(AttachParams::new("t1", 80, 24))
            .await
            .unwrap();
        let (events, _events_rx) = mpsc::channel(8);
        let render_notify = Arc::new(Notify::new());
        let render_dirty = Arc::new(RenderSignal::new());
        let runtime = PaneRuntime::from_herdr_core_stream(
            PaneId::from_raw(12),
            client.clone(),
            stream,
            0,
            crate::terminal_theme::TerminalTheme::default(),
            None,
            events,
            render_notify.clone(),
            render_dirty,
            AgentDetection::Disabled,
        )
        .unwrap();

        tokio::time::timeout(Duration::from_secs(2), render_notify.notified())
            .await
            .unwrap();

        // 先在非 leader 状态登记 cell 像素尺寸，会触发第一次 FACTS。
        runtime.update_host_cell_size(16, 36);
        let first = tokio::time::timeout(Duration::from_secs(2), seen_facts_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first, json!({ "cell": [16, 36] }));

        // 恢复为 leader 后应再次补发 FACTS。
        let _ = lead_tx.send(());
        let second = tokio::time::timeout(Duration::from_secs(2), seen_facts_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(second, json!({ "cell": [16, 36] }));

        // set_herdr_core_focus(true) 应发送 FOCUS(true) 并补发 FACTS。
        runtime.set_herdr_core_focus(true);
        let focused = tokio::time::timeout(Duration::from_secs(2), seen_focus_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(focused);
        let third = tokio::time::timeout(Duration::from_secs(2), seen_facts_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(third, json!({ "cell": [16, 36] }));

        drop(runtime);
        client.shutdown().await;
        server.await.unwrap();
    }
}
