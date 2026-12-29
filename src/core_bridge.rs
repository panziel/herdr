//! `App` 与 `herdr-core-client` 之间的薄领域边界层。
//! 负责 OSC 7501 状态映射、事件流转发、`where` / `herdr.seen` 标签去重同步以及 `herdr-tui` 布局文档存取。

use std::collections::{BTreeMap, HashMap};

use herdr_core_client::{
    seen_label_map, where_label_map, ConnectConfig, CoreDocLayoutStore, CoreError, DocChange,
    EventKind, EventSubscription, HerdrCoreClient, SubscribeParams, TerminalRecord,
};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

#[cfg(test)]
use crate::app::AppState;
use crate::detect::{parse_agent_label, AgentState, ProgramStatus};
use crate::layout::PaneId;
use crate::persist::{self, SessionSnapshot};
#[cfg(test)]
use crate::terminal::TerminalRuntimeRegistry;

#[cfg(test)]
pub(crate) const TUI_LAYOUT_DOC_VERSION: u32 = 1;

#[derive(Serialize, Deserialize)]
pub(crate) struct TuiLayoutDoc {
    pub(crate) version: u32,
    pub(crate) session: SessionSnapshot,
    #[serde(default)]
    pub(crate) pane_addresses: BTreeMap<u32, String>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum CoreBridgeEvent {
    Resynced {
        terminals: Vec<TerminalRecord>,
    },
    TerminalCreated(TerminalRecord),
    TerminalUpdated(TerminalRecord),
    TerminalStatus(TerminalRecord),
    TerminalRestarted(TerminalRecord),
    TerminalFinished {
        address: String,
        exit_code: Option<i32>,
        reason: Option<String>,
    },
    TerminalRemoved {
        address: String,
    },
    DocChanged(DocChange),
    Disconnected,
}

/// 把 `herdr-core` 的 OSC 7501 记录映射为现有 `ProgramStatus`。
/// 状态词映射规则与 `src/pane/osc.rs::parse_program_status` 保持一致。
pub(crate) fn terminal_status_to_program_status(record: &TerminalRecord) -> Option<ProgramStatus> {
    let status = record.active_status()?;
    let state = match status.state.as_str() {
        "working" => AgentState::Working,
        "blocked" => AgentState::Blocked,
        "idle" | "done" | "error" => AgentState::Idle,
        _ => return None,
    };
    let agent = if status.app.is_empty() {
        None
    } else {
        parse_agent_label(&status.app)
    };
    Some(ProgramStatus { state, agent })
}

#[cfg(test)]
pub(crate) fn capture_tui_layout_doc(
    state: &AppState,
    runtimes: &TerminalRuntimeRegistry,
) -> TuiLayoutDoc {
    let session = persist::capture(
        &state.workspaces,
        &state.terminals,
        runtimes,
        state.active,
        state.selected,
    );
    let mut pane_addresses = BTreeMap::new();
    for workspace in &state.workspaces {
        for tab in &workspace.tabs {
            for pane_id in tab.pane_ids() {
                if let Some(address) = tab
                    .terminal_id(pane_id)
                    .and_then(|terminal_id| runtimes.get(terminal_id))
                    .and_then(|runtime| runtime.herdr_core_address())
                {
                    pane_addresses.insert(pane_id.raw(), address.to_owned());
                }
            }
        }
    }
    TuiLayoutDoc {
        version: TUI_LAYOUT_DOC_VERSION,
        session,
        pane_addresses,
    }
}

/// 从 `TuiLayoutDoc` 恢复工作区、标签页与窗格布局：
/// 存活的 `herdr-core` 地址直接 re-attach 到原终端，缺失地址则按保存目录新建终端兜底。
pub(crate) async fn restore_from_tui_layout_doc(
    app: &mut crate::app::App,
    bridge: &mut CoreBridge,
    doc: &TuiLayoutDoc,
) -> Result<usize, CoreError> {
    let live = bridge
        .client()
        .terminal_list(false, &BTreeMap::new())
        .await?;
    let live_addrs: std::collections::HashSet<String> = live
        .terminals
        .into_iter()
        .filter(|t| t.is_live())
        .map(|t| t.address)
        .collect();

    let reattach_addresses: BTreeMap<u32, String> = doc
        .pane_addresses
        .iter()
        .filter(|(_, addr)| live_addrs.contains(addr.as_str()))
        .map(|(pane, addr)| (*pane, addr.clone()))
        .collect();
    let fallback_machines: BTreeMap<u32, String> = doc
        .pane_addresses
        .iter()
        .filter_map(|(pane, addr)| {
            let (machine, _) = addr.split_once('/')?;
            (!machine.is_empty()).then(|| (*pane, machine.to_owned()))
        })
        .collect();

    let (rows, cols) = app.state.new_pane_size(crate::ui::NewPanePlacement::Alone);
    let (workspaces, terminals, runtimes) = persist::restore_with_herdr_core(
        &doc.session,
        rows,
        cols,
        app.state.pane_scrollback_limit_bytes,
        &app.state.default_shell,
        app.state.shell_mode,
        &reattach_addresses,
        Some(&fallback_machines),
        app.event_tx.clone(),
        app.render_notify.clone(),
        app.render_dirty.clone(),
    );

    let previous_runtimes: Vec<_> = app.terminal_runtimes.drain().collect();
    for (_, runtime) in previous_runtimes {
        runtime.detach();
    }

    app.state.workspaces = workspaces;
    app.state.terminals = terminals;
    for (terminal_id, runtime) in runtimes {
        app.terminal_runtimes.insert(terminal_id, runtime);
    }

    let ws_count = app.state.workspaces.len();
    app.state.active = doc
        .session
        .active
        .filter(|&idx| idx < ws_count)
        .or_else(|| (ws_count > 0).then_some(0));
    app.state.selected = doc.session.selected.min(ws_count.saturating_sub(1));

    let mut reattached_count = 0usize;
    let mut where_updates = Vec::new();
    for workspace in &app.state.workspaces {
        let ws_label = workspace.display_name_from_terminals(&app.state.terminals);
        for (tab_idx, tab) in workspace.tabs.iter().enumerate() {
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
                    bridge.register_pane(pane_id, addr.clone());
                    where_updates.push((addr, ws_label.clone(), tab_label.clone()));
                    reattached_count += 1;
                }
            }
        }
    }
    for (addr, ws_label, tab_label) in where_updates {
        if let Err(err) = bridge.sync_where_label(&addr, &ws_label, &tab_label).await {
            tracing::warn!(address = %addr, error = %err, "恢复布局后同步 where 标签失败");
        }
    }
    Ok(reattached_count)
}

pub(crate) fn spawn_event_forwarder(
    mut sub: EventSubscription,
) -> (
    mpsc::UnboundedReceiver<CoreBridgeEvent>,
    tokio::task::AbortHandle,
) {
    let (tx, rx) = mpsc::unbounded_channel();
    let handle = tokio::spawn(async move {
        let initial = sub.state().terminals().to_vec();
        if tx
            .send(CoreBridgeEvent::Resynced { terminals: initial })
            .is_err()
        {
            return;
        }
        loop {
            let batch = match sub.next_batch().await {
                Ok(batch) => batch,
                Err(_) => {
                    let _ = tx.send(CoreBridgeEvent::Disconnected);
                    break;
                }
            };
            if batch.resynced {
                let terminals = sub.state().terminals().to_vec();
                if tx.send(CoreBridgeEvent::Resynced { terminals }).is_err() {
                    break;
                }
            }
            for event in batch.events {
                let mapped = match event {
                    EventKind::Created { address } => sub
                        .state()
                        .get(&address)
                        .cloned()
                        .map(CoreBridgeEvent::TerminalCreated),
                    EventKind::Updated { address } => sub
                        .state()
                        .get(&address)
                        .cloned()
                        .map(CoreBridgeEvent::TerminalUpdated),
                    EventKind::Status { address } => sub
                        .state()
                        .get(&address)
                        .cloned()
                        .map(CoreBridgeEvent::TerminalStatus),
                    EventKind::Restarted { address } => sub
                        .state()
                        .get(&address)
                        .cloned()
                        .map(CoreBridgeEvent::TerminalRestarted),
                    EventKind::Finished {
                        address,
                        exit_code,
                        reason,
                    } => Some(CoreBridgeEvent::TerminalFinished {
                        address,
                        exit_code,
                        reason,
                    }),
                    EventKind::Removed { address } => {
                        Some(CoreBridgeEvent::TerminalRemoved { address })
                    }
                    EventKind::Doc(change) => Some(CoreBridgeEvent::DocChanged(change)),
                    EventKind::Heartbeat | EventKind::Other { .. } => None,
                };
                if let Some(item) = mapped {
                    if tx.send(item).is_err() {
                        return;
                    }
                }
            }
        }
    });
    (rx, handle.abort_handle())
}

pub(crate) struct CoreBridge {
    client: HerdrCoreClient,
    layout_store: CoreDocLayoutStore,
    layout_version: u64,
    pane_to_address: HashMap<PaneId, String>,
    address_to_pane: HashMap<String, PaneId>,
    known_terminals: HashMap<String, TerminalRecord>,
    terminal_turns: HashMap<String, u64>,
    last_where_labels: HashMap<String, String>,
    last_seen_labels: HashMap<String, u64>,
}

impl CoreBridge {
    #[cfg(test)]
    pub(crate) fn from_client(client: HerdrCoreClient) -> Self {
        Self::from_client_with_doc(client, None)
    }

    pub(crate) fn from_client_with_doc(client: HerdrCoreClient, doc_name: Option<String>) -> Self {
        let layout_store = match doc_name.filter(|name| !name.is_empty()) {
            Some(name) => CoreDocLayoutStore::new(client.clone(), name, None),
            None => CoreDocLayoutStore::new(
                client.clone(),
                herdr_core_client::DEFAULT_SHARED_APP_DOC_NAME,
                None,
            ),
        };
        Self {
            client,
            layout_store,
            layout_version: 0,
            pane_to_address: HashMap::new(),
            address_to_pane: HashMap::new(),
            known_terminals: HashMap::new(),
            terminal_turns: HashMap::new(),
            last_where_labels: HashMap::new(),
            last_seen_labels: HashMap::new(),
        }
    }

    pub(crate) fn replace_known_terminals(&mut self, terminals: Vec<TerminalRecord>) {
        self.known_terminals.clear();
        self.terminal_turns.clear();
        for record in terminals {
            if let Some(seen) = Self::parsed_remote_seen(&record) {
                self.observe_remote_seen(&record.address, seen);
            }
            self.terminal_turns
                .insert(record.address.clone(), record.turn);
            self.known_terminals.insert(record.address.clone(), record);
        }
    }

    pub(crate) fn upsert_known_terminal(&mut self, record: TerminalRecord) -> u64 {
        let prev_turn = self
            .terminal_turns
            .insert(record.address.clone(), record.turn)
            .unwrap_or(0);
        if let Some(seen) = Self::parsed_remote_seen(&record) {
            self.observe_remote_seen(&record.address, seen);
        }
        self.known_terminals.insert(record.address.clone(), record);
        prev_turn
    }

    pub(crate) fn remove_known_terminal(&mut self, address: &str) {
        self.known_terminals.remove(address);
        self.terminal_turns.remove(address);
    }

    pub(crate) fn parsed_remote_seen(record: &TerminalRecord) -> Option<u64> {
        record
            .labels
            .get(herdr_core_client::SEEN_LABEL_KEY)
            .and_then(|value| value.parse::<u64>().ok())
    }

    pub(crate) fn observe_remote_seen(&mut self, address: &str, seen: u64) {
        let entry = self.last_seen_labels.entry(address.to_owned()).or_default();
        if seen > *entry {
            *entry = seen;
        }
    }

    pub(crate) fn take_changed_seen_label(
        &mut self,
        address: &str,
    ) -> Option<(String, BTreeMap<String, String>)> {
        let turn = self.terminal_turns.get(address).copied().unwrap_or(0);
        if turn == 0 {
            return None;
        }
        if self
            .last_seen_labels
            .get(address)
            .is_some_and(|&prev| turn <= prev)
        {
            return None;
        }
        self.last_seen_labels.insert(address.to_owned(), turn);
        Some((address.to_owned(), seen_label_map(turn)))
    }

    pub(crate) fn background_terminals(
        &self,
        app: &crate::app::App,
        peeking_address: Option<&str>,
    ) -> Vec<crate::protocol::endpoint::EndpointCoreBackgroundTerminal> {
        let mut bound = std::collections::HashSet::new();
        for ws in &app.state.workspaces {
            for tab in &ws.tabs {
                for pane_id in tab.pane_ids() {
                    if let Some(addr) = tab
                        .terminal_id(pane_id)
                        .and_then(|tid| app.terminal_runtimes.get(tid))
                        .and_then(|rt| rt.herdr_core_address())
                    {
                        bound.insert(addr);
                    }
                }
            }
        }
        let mut items: Vec<_> = self
            .known_terminals
            .values()
            .filter(|rec| {
                rec.is_live()
                    && (!bound.contains(rec.address.as_str())
                        || peeking_address == Some(rec.address.as_str()))
            })
            .map(|rec| {
                let peeking = peeking_address == Some(rec.address.as_str());
                let machine = rec
                    .address
                    .split_once('/')
                    .map(|(prefix, _)| prefix.to_owned());
                let label = rec
                    .name
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .or_else(|| (!rec.title.is_empty()).then_some(rec.title.as_str()))
                    .or_else(|| rec.argv.first().map(String::as_str))
                    .unwrap_or(&rec.address)
                    .to_owned();
                let status = match terminal_status_to_program_status(rec).map(|s| s.state) {
                    Some(AgentState::Blocked) => crate::api::schema::AgentStatus::Blocked,
                    Some(AgentState::Working) => crate::api::schema::AgentStatus::Working,
                    Some(AgentState::Idle) => crate::api::schema::AgentStatus::Idle,
                    Some(AgentState::Unknown) | None => crate::api::schema::AgentStatus::Unknown,
                };
                crate::protocol::endpoint::EndpointCoreBackgroundTerminal {
                    address: rec.address.clone(),
                    label,
                    cwd: rec.effective_cwd().to_owned(),
                    machine,
                    status,
                    parent: rec.parent.clone(),
                    peeking,
                }
            })
            .collect();
        items.sort_by(|a, b| {
            let prio = |status: crate::api::schema::AgentStatus| match status {
                crate::api::schema::AgentStatus::Blocked => 3u8,
                crate::api::schema::AgentStatus::Working => 2,
                crate::api::schema::AgentStatus::Idle => 1,
                _ => 0,
            };
            prio(b.status)
                .cmp(&prio(a.status))
                .then_with(|| a.address.cmp(&b.address))
        });
        items
    }

    #[cfg(test)]
    pub(crate) async fn connect(
        config: ConnectConfig,
    ) -> Result<
        (
            Self,
            mpsc::UnboundedReceiver<CoreBridgeEvent>,
            tokio::task::AbortHandle,
        ),
        CoreError,
    > {
        Self::connect_with_doc(config, None).await
    }

    pub(crate) async fn connect_with_doc(
        config: ConnectConfig,
        doc_name: Option<String>,
    ) -> Result<
        (
            Self,
            mpsc::UnboundedReceiver<CoreBridgeEvent>,
            tokio::task::AbortHandle,
        ),
        CoreError,
    > {
        let client = HerdrCoreClient::connect_subprocess(config).await?;
        // 空订阅参数会同时返回终端快照、终端事件与 doc 事件；仅传 docs 会屏蔽终端事件。
        let sub = client.events_subscribe(&SubscribeParams::default()).await?;
        let (rx, abort) = spawn_event_forwarder(sub);
        Ok((Self::from_client_with_doc(client, doc_name), rx, abort))
    }

    pub(crate) fn client(&self) -> &HerdrCoreClient {
        &self.client
    }

    pub(crate) fn clone_layout_store(&self) -> CoreDocLayoutStore {
        self.layout_store.clone()
    }

    pub(crate) fn layout_doc_name(&self) -> &str {
        self.layout_store.doc_name()
    }

    pub(crate) fn clone_meta_layout_store(&self) -> CoreDocLayoutStore {
        let meta_name = crate::app_layout_doc::sidecar_meta_doc_name(self.layout_doc_name());
        CoreDocLayoutStore::new(
            self.client.clone(),
            meta_name,
            self.layout_store.machine().map(str::to_owned),
        )
    }

    pub(crate) fn layout_version(&self) -> u64 {
        self.layout_version
    }

    pub(crate) fn set_layout_version(&mut self, version: u64) {
        self.layout_version = version;
    }

    pub(crate) fn take_changed_where_labels(
        &mut self,
        pairs: &[(String, String, String)],
    ) -> Vec<(String, BTreeMap<String, String>)> {
        let mut changed = Vec::new();
        for (address, workspace, tab) in pairs {
            let labels = where_label_map(workspace, tab);
            let formatted = labels
                .get(herdr_core_client::WHERE_LABEL_KEY)
                .cloned()
                .unwrap_or_default();
            if self.last_where_labels.get(address).map(String::as_str) == Some(formatted.as_str()) {
                continue;
            }
            self.last_where_labels.insert(address.clone(), formatted);
            changed.push((address.clone(), labels));
        }
        changed
    }

    pub(crate) fn register_pane(&mut self, pane_id: PaneId, address: String) {
        if let Some(prev_addr) = self.pane_to_address.insert(pane_id, address.clone()) {
            if prev_addr != address {
                self.address_to_pane.remove(&prev_addr);
            }
        }
        if let Some(prev_pane) = self.address_to_pane.insert(address, pane_id) {
            if prev_pane != pane_id {
                self.pane_to_address.remove(&prev_pane);
            }
        }
    }

    pub(crate) fn unregister_pane(&mut self, pane_id: PaneId) -> Option<String> {
        let address = self.pane_to_address.remove(&pane_id)?;
        self.address_to_pane.remove(&address);
        self.last_where_labels.remove(&address);
        self.last_seen_labels.remove(&address);
        Some(address)
    }

    pub(crate) fn address_for_pane(&self, pane_id: PaneId) -> Option<&str> {
        self.pane_to_address.get(&pane_id).map(String::as_str)
    }

    pub(crate) fn pane_for_address(&self, address: &str) -> Option<PaneId> {
        self.address_to_pane.get(address).copied()
    }

    pub(crate) async fn sync_where_label(
        &mut self,
        address: &str,
        workspace: &str,
        tab: &str,
    ) -> Result<bool, CoreError> {
        let labels = where_label_map(workspace, tab);
        let formatted = labels
            .get(herdr_core_client::WHERE_LABEL_KEY)
            .cloned()
            .unwrap_or_default();
        if self.last_where_labels.get(address).map(String::as_str) == Some(formatted.as_str()) {
            return Ok(false);
        }
        self.client.terminal_label(address, &labels).await?;
        self.last_where_labels.insert(address.to_owned(), formatted);
        Ok(true)
    }

    #[cfg(test)]
    pub(crate) async fn sync_seen_label(
        &mut self,
        address: &str,
        seen_seq: u64,
    ) -> Result<bool, CoreError> {
        if self
            .last_seen_labels
            .get(address)
            .is_some_and(|&prev| seen_seq <= prev)
        {
            return Ok(false);
        }
        let labels = seen_label_map(seen_seq);
        self.client.terminal_label(address, &labels).await?;
        self.last_seen_labels.insert(address.to_owned(), seen_seq);
        Ok(true)
    }

    /// 读取原始主文档 JSON 与版本号，以兼容 `herdr-app` 文档与旧版 `herdr-tui` 文档。
    pub(crate) async fn load_raw_layout(
        &mut self,
    ) -> Result<(Option<serde_json::Value>, u64), CoreError> {
        let loaded = self.layout_store.load::<serde_json::Value>().await?;
        self.layout_version = loaded.version;
        Ok((loaded.value, loaded.version))
    }

    #[cfg(test)]
    pub(crate) async fn load_layout(&mut self) -> Result<Option<TuiLayoutDoc>, CoreError> {
        let loaded = self.layout_store.load::<TuiLayoutDoc>().await?;
        self.layout_version = loaded.version;
        Ok(loaded.value)
    }

    #[cfg(test)]
    pub(crate) async fn save_layout(
        &mut self,
        doc: &TuiLayoutDoc,
    ) -> Result<herdr_core_client::SaveOutcome, CoreError> {
        let outcome = self.layout_store.save(doc, self.layout_version).await?;
        // 冲突时不快进 layout_version，避免后续保存在未合并前静默覆盖远端变更。
        if let herdr_core_client::SaveOutcome::Saved { version } = &outcome {
            self.layout_version = *version;
        }
        Ok(outcome)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pane::AgentDetection;
    use crate::render_signal::RenderSignal;
    use crate::terminal::TerminalRuntime;
    use herdr_core_client::{
        wire::{self, encode_frame, FrameKind},
        InitialSize, RunParams, SaveOutcome, SEEN_LABEL_KEY, WHERE_LABEL_KEY,
    };
    use serde_json::{json, Value};
    use std::path::PathBuf;
    use std::process::Command;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::sync::Notify;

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
                eprintln!("未在 PATH 中找到 hc，跳过 live_herdr_core 集成测试");
                return None;
            }
            let seq = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            let root = PathBuf::from(format!("/tmp/hct2-{}-{seq}", std::process::id()));
            let state = root.join("s");
            let config = root.join("c");
            let runtime = root.join("r");
            std::fs::create_dir_all(&state).unwrap();
            std::fs::create_dir_all(&config).unwrap();
            std::fs::create_dir_all(&runtime).unwrap();

            let session = format!("u{seq}");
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
    fn maps_terminal_status_to_program_status() {
        use herdr_core_client::TerminalStatus;

        let make = |state: &str, app: &str| TerminalRecord {
            status: Some(TerminalStatus {
                state: state.into(),
                app: app.into(),
                ..Default::default()
            }),
            ..Default::default()
        };

        assert_eq!(
            terminal_status_to_program_status(&make("working", "claude")),
            Some(ProgramStatus {
                state: AgentState::Working,
                agent: parse_agent_label("claude"),
            })
        );
        assert_eq!(
            terminal_status_to_program_status(&make("idle", "")).map(|s| s.state),
            Some(AgentState::Idle)
        );
        assert_eq!(
            terminal_status_to_program_status(&make("done", "codex")).map(|s| s.state),
            Some(AgentState::Idle)
        );
        assert_eq!(
            terminal_status_to_program_status(&make("error", "")).map(|s| s.state),
            Some(AgentState::Idle)
        );
        assert_eq!(
            terminal_status_to_program_status(&make("blocked", "")).map(|s| s.state),
            Some(AgentState::Blocked)
        );

        let mut child_blocked = TerminalRecord::default();
        child_blocked.records.insert(
            "trust".into(),
            TerminalStatus {
                state: "blocked".into(),
                kind: Some("permission".into()),
                ..Default::default()
            },
        );
        assert_eq!(
            terminal_status_to_program_status(&child_blocked).map(|s| s.state),
            Some(AgentState::Blocked)
        );
    }

    #[tokio::test]
    async fn deduplicates_where_and_monotonic_seen_labels() {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (sr, mut sw) = tokio::io::split(server_io);
        let mut sbr = BufReader::new(sr);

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

            let mut label_calls = Vec::new();
            while let Some(frame) = wire::read_frame(&mut sbr).await.unwrap() {
                let req: Value = serde_json::from_slice(&frame.payload).unwrap();
                assert_eq!(req["method"], "terminal.label");
                label_calls.push(req["params"]["labels"].clone());
                let resp = serde_json::to_vec(&json!({
                    "jsonrpc": "2.0",
                    "id": req["id"],
                    "result": { "address": "t1", "state": "live" }
                }))
                .unwrap();
                sw.write_all(&encode_frame(0, FrameKind::DATA, &resp).unwrap())
                    .await
                    .unwrap();
                sw.flush().await.unwrap();
            }
            label_calls
        });

        let (cr, cw) = tokio::io::split(client_io);
        let client = HerdrCoreClient::connect_io(cr, cw, None, Duration::from_secs(5))
            .await
            .unwrap();
        let mut bridge = CoreBridge::from_client(client);

        assert!(bridge.sync_where_label("t1", "work", "tab1").await.unwrap());
        assert!(!bridge.sync_where_label("t1", "work", "tab1").await.unwrap());
        assert!(bridge.sync_where_label("t1", "work", "tab2").await.unwrap());

        assert!(bridge.sync_seen_label("t1", 5).await.unwrap());
        assert!(!bridge.sync_seen_label("t1", 5).await.unwrap());
        assert!(!bridge.sync_seen_label("t1", 3).await.unwrap());
        assert!(bridge.sync_seen_label("t1", 8).await.unwrap());

        drop(bridge);
        let calls = server.await.unwrap();
        assert_eq!(calls.len(), 4);
        assert_eq!(calls[0][WHERE_LABEL_KEY], "work / tab1");
        assert_eq!(calls[1][WHERE_LABEL_KEY], "work / tab2");
        assert_eq!(calls[2][SEEN_LABEL_KEY], "5");
        assert_eq!(calls[3][SEEN_LABEL_KEY], "8");
    }

    async fn wait_for_screen_contains(runtime: &TerminalRuntime, needle: &str, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            if runtime.visible_text().contains(needle) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "等待屏幕包含 {needle:?} 超时，当前屏幕:\n{}",
                runtime.visible_text()
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    #[tokio::test]
    async fn live_herdr_core_pane_runtime_and_bridge_roundtrip() {
        let Some(env) = IsolatedHc::new() else {
            return;
        };

        let (mut bridge, mut events_rx, events_abort) = CoreBridge::connect(env.connect_config())
            .await
            .expect("CoreBridge::connect 应成功");
        let initial_event = tokio::time::timeout(Duration::from_secs(5), events_rx.recv())
            .await
            .expect("应收到初始 Resynced 事件")
            .expect("事件流不应关闭");
        assert!(matches!(initial_event, CoreBridgeEvent::Resynced { .. }));
        let client = bridge.client().clone();
        let (pane_events_tx, _pane_events_rx) = mpsc::channel(16);
        let render_notify = Arc::new(Notify::new());
        let render_dirty = Arc::new(RenderSignal::new());

        let run_params = RunParams {
            argv: vec![
                "sh".into(),
                "-c".into(),
                r#"printf "VT_BOOT_OK\n"; IFS= read -r x; printf "VT_GOT:%s\n" "$x"; sleep 30"#
                    .into(),
            ],
            keep: Some(false),
            size: Some(InitialSize { cols: 80, rows: 24 }),
            no_parent: Some(true),
            ..Default::default()
        };

        let runtime = TerminalRuntime::spawn_herdr_core(
            PaneId::from_raw(1),
            client.clone(),
            run_params,
            24,
            80,
            0,
            crate::terminal_theme::TerminalTheme::default(),
            None,
            pane_events_tx.clone(),
            render_notify.clone(),
            render_dirty.clone(),
            AgentDetection::Disabled,
        )
        .await
        .expect("spawn_herdr_core 应成功");

        let addr = runtime
            .herdr_core_address()
            .expect("应记录 herdr-core 地址")
            .to_owned();
        bridge.register_pane(PaneId::from_raw(1), addr.clone());

        wait_for_screen_contains(&runtime, "VT_BOOT_OK", Duration::from_secs(10)).await;
        runtime
            .try_send_bytes(bytes::Bytes::from_static(b"hello_tui\n"))
            .expect("try_send_bytes 应成功");
        wait_for_screen_contains(&runtime, "VT_GOT:hello_tui", Duration::from_secs(10)).await;

        runtime.resize(30, 100, 8, 16);
        let resize_deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let rec = client.terminal_get(&addr).await.unwrap();
            if rec.cols == 100 && rec.rows == 30 {
                break;
            }
            assert!(
                Instant::now() < resize_deadline,
                "等待远端 resize 100x30 超时，实际: {}x{}",
                rec.cols,
                rec.rows
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        // drop(runtime) 必须只断开 attach，不杀死 herdr-core 中的终端。
        drop(runtime);
        let still_live = client.terminal_get(&addr).await.unwrap();
        assert!(still_live.is_live(), "drop(runtime) 后终端应继续存活");

        let reattached = TerminalRuntime::attach_herdr_core(
            PaneId::from_raw(1),
            client.clone(),
            &addr,
            30,
            100,
            0,
            crate::terminal_theme::TerminalTheme::default(),
            None,
            pane_events_tx,
            render_notify,
            render_dirty,
            AgentDetection::Disabled,
        )
        .await
        .expect("重连 attach_herdr_core 应成功");
        wait_for_screen_contains(&reattached, "VT_GOT:hello_tui", Duration::from_secs(10)).await;

        assert!(bridge
            .sync_where_label(&addr, "herdr", "main")
            .await
            .unwrap());
        let labeled = client.terminal_get(&addr).await.unwrap();
        assert_eq!(
            labeled.labels.get(WHERE_LABEL_KEY).map(String::as_str),
            Some("herdr / main")
        );

        let app_state = AppState::test_new();
        let runtimes = crate::terminal::TerminalRuntimeRegistry::default();
        let doc = capture_tui_layout_doc(&app_state, &runtimes);
        assert_eq!(
            bridge.save_layout(&doc).await.unwrap(),
            SaveOutcome::Saved { version: 1 }
        );
        let reloaded = bridge.load_layout().await.unwrap().expect("应读回布局文档");
        assert_eq!(reloaded.version, TUI_LAYOUT_DOC_VERSION);
        assert_eq!(bridge.layout_version(), 1);

        // 显式 shutdown 必须结束 herdr-core 中的终端。
        reattached.shutdown();
        let kill_deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let rec = client.terminal_get(&addr).await.unwrap();
            if !rec.is_live() {
                break;
            }
            assert!(
                Instant::now() < kill_deadline,
                "shutdown 后终端应在 core 中结束"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        events_abort.abort();
        client.shutdown().await;
    }

    #[tokio::test]
    async fn live_core_bridge_connect_receives_terminal_label_and_doc_events() {
        let Some(env) = IsolatedHc::new() else {
            return;
        };

        let (mut bridge, mut events_rx, events_abort) = CoreBridge::connect(env.connect_config())
            .await
            .expect("CoreBridge::connect 应成功");
        let client = bridge.client().clone();

        let first = tokio::time::timeout(Duration::from_secs(5), events_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(first, CoreBridgeEvent::Resynced { .. }));

        let run = client
            .terminal_run(&RunParams {
                argv: vec!["sh".into(), "-c".into(), "sleep 30".into()],
                keep: Some(false),
                size: Some(InitialSize { cols: 80, rows: 24 }),
                no_parent: Some(true),
                ..Default::default()
            })
            .await
            .unwrap();
        let addr = run.address;

        let labels = where_label_map("alpha", "1");
        client.terminal_label(&addr, &labels).await.unwrap();

        let doc = capture_tui_layout_doc(
            &AppState::test_new(),
            &crate::terminal::TerminalRuntimeRegistry::default(),
        );
        assert_eq!(
            bridge.save_layout(&doc).await.unwrap(),
            SaveOutcome::Saved { version: 1 }
        );

        let mut saw_created = false;
        let mut saw_updated_where = false;
        let mut saw_doc = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while !(saw_created && saw_updated_where && saw_doc) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "等待事件超时: created={saw_created}, updated_where={saw_updated_where}, doc={saw_doc}");
            let ev = tokio::time::timeout(remaining, events_rx.recv())
                .await
                .unwrap()
                .unwrap();
            match ev {
                CoreBridgeEvent::TerminalCreated(rec) if rec.address == addr => {
                    saw_created = true;
                }
                CoreBridgeEvent::TerminalUpdated(rec)
                    if rec.address == addr
                        && rec.labels.get(WHERE_LABEL_KEY).map(String::as_str)
                            == Some("alpha / 1") =>
                {
                    saw_updated_where = true;
                }
                CoreBridgeEvent::DocChanged(change)
                    if change.name == herdr_core_client::DEFAULT_SHARED_APP_DOC_NAME =>
                {
                    saw_doc = true;
                }
                _ => {}
            }
        }

        let _ = client.terminal_kill(&addr).await;
        events_abort.abort();
        client.shutdown().await;
    }

    #[tokio::test]
    async fn take_changed_seen_label_is_monotonic_with_remote_high_water() {
        let (client_io, _server_io) = tokio::io::duplex(16 * 1024);
        let (cr, cw) = tokio::io::split(client_io);
        let (sr, mut sw) = tokio::io::split(_server_io);
        let mut sbr = BufReader::new(sr);
        let server = tokio::spawn(async move {
            let mut line = String::new();
            sbr.read_line(&mut line).await.unwrap();
            let req: Value = serde_json::from_str(&line).unwrap();
            let mut resp = serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": req["id"],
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
            resp.push(b'\n');
            sw.write_all(&resp).await.unwrap();
            sw.flush().await.unwrap();
            (sbr, sw)
        });
        let client = HerdrCoreClient::connect_io(cr, cw, None, Duration::from_secs(5))
            .await
            .unwrap();
        let _keep = server.await.unwrap();
        let mut bridge = CoreBridge::from_client(client.clone());

        bridge.upsert_known_terminal(TerminalRecord {
            address: "t1".into(),
            state: "live".into(),
            turn: 3,
            ..Default::default()
        });
        let (_, labels) = bridge
            .take_changed_seen_label("t1")
            .expect("首次应发出 seen=3");
        assert_eq!(labels.get(SEEN_LABEL_KEY).map(String::as_str), Some("3"));
        assert!(bridge.take_changed_seen_label("t1").is_none());

        // 远端水位已高于本地 turn 时不得回退覆盖。
        bridge.observe_remote_seen("t1", 6);
        bridge.upsert_known_terminal(TerminalRecord {
            address: "t1".into(),
            state: "live".into(),
            turn: 5,
            ..Default::default()
        });
        assert!(bridge.take_changed_seen_label("t1").is_none());

        bridge.upsert_known_terminal(TerminalRecord {
            address: "t1".into(),
            state: "live".into(),
            turn: 7,
            ..Default::default()
        });
        let (_, labels) = bridge
            .take_changed_seen_label("t1")
            .expect("turn 超过水位后应发出 seen=7");
        assert_eq!(labels.get(SEEN_LABEL_KEY).map(String::as_str), Some("7"));
        client.shutdown().await;
    }

    #[tokio::test]
    async fn background_terminals_filters_bound_and_finished_and_sorts_by_priority() {
        let (client_io, server_io) = tokio::io::duplex(16 * 1024);
        let (cr, cw) = tokio::io::split(client_io);
        let (sr, mut sw) = tokio::io::split(server_io);
        let mut sbr = BufReader::new(sr);
        let server = tokio::spawn(async move {
            let mut line = String::new();
            sbr.read_line(&mut line).await.unwrap();
            let req: Value = serde_json::from_str(&line).unwrap();
            let mut resp = serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": req["id"],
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
            resp.push(b'\n');
            sw.write_all(&resp).await.unwrap();
            sw.flush().await.unwrap();
            (sbr, sw)
        });
        let client = HerdrCoreClient::connect_io(cr, cw, None, Duration::from_secs(5))
            .await
            .unwrap();
        let _keep = server.await.unwrap();
        let mut bridge = CoreBridge::from_client(client.clone());

        bridge.replace_known_terminals(vec![
            TerminalRecord {
                address: "t1".into(),
                state: "live".into(),
                title: "idle-term".into(),
                status: Some(herdr_core_client::TerminalStatus {
                    state: "idle".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
            TerminalRecord {
                address: "box/t2".into(),
                state: "live".into(),
                name: Some("worker".into()),
                status: Some(herdr_core_client::TerminalStatus {
                    state: "blocked".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
            TerminalRecord {
                address: "t3".into(),
                state: "finished".into(),
                ..Default::default()
            },
        ]);

        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let app = crate::app::App::new(
            &crate::config::Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        let bg = bridge.background_terminals(&app, None);
        assert_eq!(bg.len(), 2);
        assert_eq!(bg[0].address, "box/t2");
        assert_eq!(bg[0].machine.as_deref(), Some("box"));
        assert_eq!(bg[0].label, "worker");
        assert_eq!(bg[0].status, crate::api::schema::AgentStatus::Blocked);
        assert!(!bg[0].peeking);
        assert_eq!(bg[1].address, "t1");
        assert_eq!(bg[1].label, "idle-term");
        assert_eq!(bg[1].status, crate::api::schema::AgentStatus::Idle);
        assert!(!bg[1].peeking);
        let bg_peek = bridge.background_terminals(&app, Some("t1"));
        assert!(bg_peek
            .iter()
            .any(|item| item.address == "t1" && item.peeking));
        assert!(bg_peek
            .iter()
            .any(|item| item.address == "box/t2" && !item.peeking));
        client.shutdown().await;
    }
}
