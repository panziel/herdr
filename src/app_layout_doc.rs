//! `herdr-app` 共享布局文档与 TUI 专属 sidecar 元数据的双向适配器、三路合并与增量对账器。
//!
//! 共享文档（默认 `herdr-app`）严格遵循 `herdrdev/herdr-app` 的 `spaces / tabs / root` JSON 结构，
//! 通过 `#[serde(flatten)] rest` 保留未知字段，并保留非终端 `mod` / `stack` 节点；
//! TUI 专属状态（浮动窗格、pinned、zoomed、worktree、公共编号、焦点与终端 agent 元数据）
//! 独立存储在 sidecar 文档（默认 `herdr-tui-meta`），避免污染共享文档或被远端覆盖丢失。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;

use herdr_core_client::{CoreError, DEFAULT_SHARED_APP_DOC_NAME};
use ratatui::layout::Direction;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tracing::{info, warn};

use crate::agent_resume::{AgentSessionRef, PersistedAgentSession, ReportedAgentResume};
use crate::app::{App, AppState, Mode};
use crate::core_bridge::CoreBridge;
use crate::detect::parse_agent_label;
use crate::layout::{Node, PaneId, TileLayout};
use crate::pane::{AgentDetection, PaneState};
use crate::persist::{PaneAgentResumeSnapshot, PaneAgentSessionSnapshot};
use crate::terminal::{TerminalId, TerminalRuntime, TerminalRuntimeRegistry, TerminalState};
use crate::workspace::{
    fallback_label_from_cwd, FloatingLayer, FloatingPane, FloatingRect, Tab, Workspace,
    WorktreeSpaceMembership,
};

pub(crate) const DEFAULT_TUI_META_DOC_SUFFIX: &str = "-tui-meta";

/// 根据共享主文档名派生 TUI sidecar 文档名。
/// 默认 `herdr-app` 对应 `herdr-tui-meta`，其余自定义文档 `<name>` 对应 `<name>-tui-meta`。
pub(crate) fn sidecar_meta_doc_name(layout_doc_name: &str) -> String {
    if layout_doc_name == DEFAULT_SHARED_APP_DOC_NAME {
        "herdr-tui-meta".to_owned()
    } else {
        format!("{layout_doc_name}{DEFAULT_TUI_META_DOC_SUFFIX}")
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct HerdrAppDoc {
    pub(crate) spaces: Vec<HerdrAppSpace>,
    #[serde(flatten)]
    pub(crate) rest: Map<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct HerdrAppSpace {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) folder: String,
    pub(crate) tabs: Vec<HerdrAppTab>,
    #[serde(flatten)]
    pub(crate) rest: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct HerdrAppTab {
    #[serde(default)]
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) name: String,
    #[serde(default = "empty_row_node")]
    pub(crate) root: HerdrAppNode,
    #[serde(flatten)]
    pub(crate) rest: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct HerdrAppNode {
    #[serde(default)]
    pub(crate) id: String,
    #[serde(rename = "type", default = "default_row_kind")]
    pub(crate) kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) size: Option<HerdrAppSize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) content: Option<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) children: Vec<HerdrAppNode>,
    #[serde(flatten)]
    pub(crate) rest: Map<String, Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub(crate) enum HerdrAppSize {
    Weight { weight: f32 },
    Px { px: f32 },
}

fn default_row_kind() -> String {
    "row".to_owned()
}

fn empty_row_node() -> HerdrAppNode {
    HerdrAppNode {
        id: String::new(),
        kind: "row".to_owned(),
        size: None,
        content: None,
        children: Vec::new(),
        rest: Map::new(),
    }
}

impl HerdrAppNode {
    pub(crate) fn terminal_address(&self) -> Option<&str> {
        if self.kind != "block" {
            return None;
        }
        self.content
            .as_ref()?
            .get("terminal")?
            .as_str()
            .filter(|s| !s.is_empty())
    }

    pub(crate) fn terminal_block(id: String, address: String, weight: Option<f32>) -> Self {
        let mut content = Map::new();
        content.insert("terminal".to_owned(), Value::String(address));
        Self {
            id,
            kind: "block".to_owned(),
            size: weight.map(|w| HerdrAppSize::Weight { weight: w }),
            content: Some(Value::Object(content)),
            children: Vec::new(),
            rest: Map::new(),
        }
    }

    pub(crate) fn container(
        id: String,
        kind: &str,
        children: Vec<HerdrAppNode>,
        weight: Option<f32>,
    ) -> Self {
        Self {
            id,
            kind: kind.to_owned(),
            size: weight.map(|w| HerdrAppSize::Weight { weight: w }),
            content: None,
            children,
            rest: Map::new(),
        }
    }

    pub(crate) fn weight(&self) -> f32 {
        match self.size {
            Some(HerdrAppSize::Weight { weight }) if weight.is_finite() && weight > 0.0 => weight,
            Some(HerdrAppSize::Px { px }) if px.is_finite() && px > 0.0 => px,
            _ => 1.0,
        }
    }

    pub(crate) fn collect_terminals(&self, out: &mut Vec<String>) {
        if let Some(addr) = self.terminal_address() {
            out.push(addr.to_owned());
            return;
        }
        for child in &self.children {
            child.collect_terminals(out);
        }
    }

    /// 递归提取所有非终端节点（`mod` 块、`stack` 容器等），供写回时无损保留。
    fn collect_non_terminal_siblings(&self, out: &mut Vec<HerdrAppNode>) {
        if self.terminal_address().is_some() {
            return;
        }
        if self.kind == "block" || self.kind == "stack" {
            out.push(self.clone());
            return;
        }
        for child in &self.children {
            child.collect_non_terminal_siblings(out);
        }
    }

    fn find_terminal_node_id(&self, address: &str) -> Option<&str> {
        if self.terminal_address() == Some(address) {
            return (!self.id.is_empty()).then_some(self.id.as_str());
        }
        for child in &self.children {
            if let Some(id) = child.find_terminal_node_id(address) {
                return Some(id);
            }
        }
        None
    }

    /// 从树中移除指定终端地址并折叠空/单子容器。
    fn remove_terminal(&mut self, address: &str) -> bool {
        let mut removed = false;
        let mut next = Vec::with_capacity(self.children.len());
        for mut child in std::mem::take(&mut self.children) {
            if child.terminal_address() == Some(address) {
                removed = true;
                continue;
            }
            if child.remove_terminal(address) {
                removed = true;
                if matches!(child.kind.as_str(), "row" | "column") && child.children.is_empty() {
                    continue;
                }
                if matches!(child.kind.as_str(), "row" | "column")
                    && child.children.len() == 1
                    && child.rest.is_empty()
                {
                    if let Some(mut only) = child.children.pop() {
                        only.size = child.size;
                        next.push(only);
                        continue;
                    }
                }
            }
            next.push(child);
        }
        self.children = next;
        removed
    }

    /// 把一个新终端节点追加到当前根节点（若根不是 row/column，则包一层 row）。
    fn append_terminal_node(&mut self, node: HerdrAppNode) {
        if matches!(self.kind.as_str(), "row" | "column") {
            self.children.push(node);
        } else {
            let previous = std::mem::replace(
                self,
                HerdrAppNode::container(self.id.clone(), "row", Vec::new(), None),
            );
            self.children.push(previous);
            self.children.push(node);
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct TuiSidecarMeta {
    pub(crate) version: u32,
    pub(crate) active_space_id: Option<String>,
    pub(crate) selected_space_id: Option<String>,
    pub(crate) sidebar_width: Option<u16>,
    pub(crate) sidebar_section_split: Option<f32>,
    pub(crate) collapsed_space_keys: Vec<String>,
    pub(crate) spaces: BTreeMap<String, TuiSpaceMeta>,
    pub(crate) tabs: BTreeMap<String, TuiTabMeta>,
    pub(crate) terminals: BTreeMap<String, TuiTerminalMeta>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct TuiSpaceMeta {
    pub(crate) active_tab_id: Option<String>,
    pub(crate) worktree_space: Option<WorktreeSpaceMembership>,
    pub(crate) public_tab_numbers: Vec<usize>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) public_pane_numbers: BTreeMap<String, usize>,
    pub(crate) next_public_tab_number: usize,
    pub(crate) next_public_pane_number: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct TuiTabMeta {
    pub(crate) zoomed: bool,
    pub(crate) focused_terminal: Option<String>,
    pub(crate) floating: Vec<TuiFloatingPaneMeta>,
    pub(crate) floating_visible: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct TuiFloatingPaneMeta {
    pub(crate) terminal: String,
    pub(crate) x: u16,
    pub(crate) y: u16,
    pub(crate) width: u16,
    pub(crate) height: u16,
    #[serde(default)]
    pub(crate) pinned: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct TuiTerminalMeta {
    pub(crate) manual_label: Option<String>,
    pub(crate) agent_name: Option<String>,
    pub(crate) managed_agent_kind: Option<String>,
    pub(crate) agent_session: Option<PaneAgentSessionSnapshot>,
    pub(crate) agent_resume: Option<PaneAgentResumeSnapshot>,
    pub(crate) launch_argv: Option<Vec<String>>,
}

/// 维护 TUI 内部对象与 `herdr-app` 共享文档稳定 ID 之间的双向映射及未知字段缓存。
#[derive(Debug, Clone, Default)]
pub(crate) struct SharedLayoutIndex {
    pub(crate) doc_rest: Map<String, Value>,
    pub(crate) ws_to_space_id: HashMap<String, String>,
    pub(crate) space_id_to_rest: HashMap<String, Map<String, Value>>,
    /// Key: `(workspace_id, tab_number)` -> `herdr-app` tab id.
    pub(crate) tab_to_shared_id: HashMap<(String, usize), String>,
    pub(crate) tab_id_to_rest: HashMap<String, Map<String, Value>>,
    /// 保留每个 tab 中非终端节点（`mod` / `stack` 等），防止写回时丢失 `herdr-app` 元素。
    pub(crate) tab_id_non_terminal_nodes: HashMap<String, Vec<HerdrAppNode>>,
    /// 保留每个 tab 最近一次同步到的完整原始 root（当平铺终端集合未变且无结构变化时可复用）。
    pub(crate) tab_id_last_root: HashMap<String, HerdrAppNode>,
    /// Key: `hc` terminal address -> `herdr-app` pane block id.
    pub(crate) addr_to_pane_node_id: HashMap<String, String>,
}

impl SharedLayoutIndex {
    pub(crate) fn ensure_space_id(&mut self, ws_id: &str) -> String {
        self.ws_to_space_id
            .entry(ws_id.to_owned())
            .or_insert_with(|| fresh_shared_id("s"))
            .clone()
    }

    pub(crate) fn ensure_tab_id(&mut self, ws_id: &str, tab_number: usize) -> String {
        self.tab_to_shared_id
            .entry((ws_id.to_owned(), tab_number))
            .or_insert_with(|| fresh_shared_id("t"))
            .clone()
    }

    pub(crate) fn ensure_pane_node_id(&mut self, address: &str) -> String {
        self.addr_to_pane_node_id
            .entry(address.to_owned())
            .or_insert_with(|| fresh_shared_id("p"))
            .clone()
    }

    pub(crate) fn tab_shared_id(&self, ws_id: &str, tab_number: usize) -> Option<&str> {
        self.tab_to_shared_id
            .get(&(ws_id.to_owned(), tab_number))
            .map(String::as_str)
    }

    pub(crate) fn space_shared_id(&self, ws_id: &str) -> Option<&str> {
        self.ws_to_space_id.get(ws_id).map(String::as_str)
    }

    pub(crate) fn record_from_doc(&mut self, doc: &HerdrAppDoc) {
        self.doc_rest = doc.rest.clone();
        for space in &doc.spaces {
            if !space.id.is_empty() {
                self.space_id_to_rest
                    .insert(space.id.clone(), space.rest.clone());
            }
            for tab in &space.tabs {
                if !tab.id.is_empty() {
                    self.tab_id_to_rest.insert(tab.id.clone(), tab.rest.clone());
                    let mut non_term = Vec::new();
                    tab.root.collect_non_terminal_siblings(&mut non_term);
                    if non_term.is_empty() {
                        self.tab_id_non_terminal_nodes.remove(&tab.id);
                    } else {
                        self.tab_id_non_terminal_nodes
                            .insert(tab.id.clone(), non_term);
                    }
                    self.tab_id_last_root
                        .insert(tab.id.clone(), tab.root.clone());
                }
                let mut addrs = Vec::new();
                tab.root.collect_terminals(&mut addrs);
                for addr in addrs {
                    if let Some(node_id) = tab.root.find_terminal_node_id(&addr) {
                        self.addr_to_pane_node_id.insert(addr, node_id.to_owned());
                    }
                }
            }
        }
    }
}

pub(crate) fn fresh_shared_id(prefix: &str) -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};

    let random = || RandomState::new().build_hasher().finish();
    format!("{prefix}{:016x}{:016x}", random(), random())
}

/// 从内存 `AppState` 生成符合 `herdr-app` schema 的共享文档。
pub(crate) fn capture_herdr_app_doc(
    state: &AppState,
    runtimes: &TerminalRuntimeRegistry,
    index: &mut SharedLayoutIndex,
) -> HerdrAppDoc {
    let mut spaces = Vec::with_capacity(state.workspaces.len());
    for ws in &state.workspaces {
        let space_id = index.ensure_space_id(&ws.id);
        let space_rest = index
            .space_id_to_rest
            .get(&space_id)
            .cloned()
            .unwrap_or_default();
        let mut tabs = Vec::with_capacity(ws.tabs.len());
        for tab in &ws.tabs {
            let tab_id = index.ensure_tab_id(&ws.id, tab.number);
            let tab_rest = index
                .tab_id_to_rest
                .get(&tab_id)
                .cloned()
                .unwrap_or_default();
            let mut root = build_app_root_for_tab(&tab_id, tab, runtimes, index);
            // 若该 tab 在 herdr-app 文档中原含有非终端节点（如 mod/stack），无损保留在末尾。
            if let Some(extra_nodes) = index.tab_id_non_terminal_nodes.get(&tab_id) {
                for extra in extra_nodes {
                    if !node_contains_id(&root, &extra.id) {
                        root.append_terminal_node(extra.clone());
                    }
                }
            }
            index.tab_id_last_root.insert(tab_id.clone(), root.clone());
            tabs.push(HerdrAppTab {
                id: tab_id,
                name: tab.custom_name.clone().unwrap_or_default(),
                root,
                rest: tab_rest,
            });
        }
        spaces.push(HerdrAppSpace {
            id: space_id,
            name: ws.custom_name.clone().unwrap_or_default(),
            folder: ws.identity_cwd.to_string_lossy().into_owned(),
            tabs,
            rest: space_rest,
        });
    }
    HerdrAppDoc {
        spaces,
        rest: index.doc_rest.clone(),
    }
}

fn node_contains_id(node: &HerdrAppNode, target_id: &str) -> bool {
    if target_id.is_empty() {
        return false;
    }
    if node.id == target_id {
        return true;
    }
    node.children
        .iter()
        .any(|child| node_contains_id(child, target_id))
}

fn build_app_root_for_tab(
    tab_id: &str,
    tab: &Tab,
    runtimes: &TerminalRuntimeRegistry,
    index: &mut SharedLayoutIndex,
) -> HerdrAppNode {
    let inner = capture_bsp_node(tab.layout.root(), tab_id, "", tab, runtimes, index, None);
    let Some(node) = inner else {
        return HerdrAppNode::container(tab_id.to_owned(), "row", Vec::new(), None);
    };
    if matches!(node.kind.as_str(), "row" | "column") {
        let mut root = node;
        root.id = tab_id.to_owned();
        root.size = None;
        root
    } else {
        HerdrAppNode::container(tab_id.to_owned(), "row", vec![node], None)
    }
}

fn capture_bsp_node(
    node: &Node,
    tab_id: &str,
    path: &str,
    tab: &Tab,
    runtimes: &TerminalRuntimeRegistry,
    index: &mut SharedLayoutIndex,
    weight: Option<f32>,
) -> Option<HerdrAppNode> {
    match node {
        Node::Pane(pane_id) => {
            let addr = tab
                .terminal_id(*pane_id)
                .and_then(|tid| runtimes.get(tid))
                .and_then(|rt| rt.herdr_core_address())?
                .to_owned();
            let node_id = index.ensure_pane_node_id(&addr);
            Some(HerdrAppNode::terminal_block(node_id, addr, weight))
        }
        Node::Split {
            direction,
            ratio,
            first,
            second,
        } => {
            let clamped = if ratio.is_finite() {
                ratio.clamp(0.05, 0.95)
            } else {
                0.5
            };
            let first_path = format!("{path}0");
            let second_path = format!("{path}1");
            let first_node = capture_bsp_node(
                first,
                tab_id,
                &first_path,
                tab,
                runtimes,
                index,
                Some(clamped),
            );
            let second_node = capture_bsp_node(
                second,
                tab_id,
                &second_path,
                tab,
                runtimes,
                index,
                Some(1.0 - clamped),
            );
            match (first_node, second_node) {
                (Some(a), Some(b)) => {
                    let kind = match direction {
                        Direction::Horizontal => "row",
                        Direction::Vertical => "column",
                    };
                    Some(HerdrAppNode::container(
                        format!("{tab_id}:s{path}"),
                        kind,
                        vec![a, b],
                        weight,
                    ))
                }
                (Some(mut only), None) | (None, Some(mut only)) => {
                    only.size = weight.map(|w| HerdrAppSize::Weight { weight: w });
                    Some(only)
                }
                (None, None) => None,
            }
        }
    }
}

/// 从内存 `AppState` 捕获 TUI 专属 sidecar 元数据。
pub(crate) fn capture_tui_sidecar_meta(
    state: &AppState,
    runtimes: &TerminalRuntimeRegistry,
    index: &SharedLayoutIndex,
) -> TuiSidecarMeta {
    let active_space_id = state
        .active
        .and_then(|idx| state.workspaces.get(idx))
        .and_then(|ws| index.space_shared_id(&ws.id))
        .map(str::to_owned);
    let selected_space_id = state
        .workspaces
        .get(state.selected)
        .and_then(|ws| index.space_shared_id(&ws.id))
        .map(str::to_owned);

    let mut spaces = BTreeMap::new();
    let mut tabs = BTreeMap::new();
    let mut terminals = BTreeMap::new();

    for ws in &state.workspaces {
        let Some(space_id) = index.space_shared_id(&ws.id).map(str::to_owned) else {
            continue;
        };
        let active_tab_id = ws
            .tabs
            .get(ws.active_tab)
            .and_then(|tab| index.tab_shared_id(&ws.id, tab.number))
            .map(str::to_owned);
        let mut public_pane_numbers = BTreeMap::new();
        for tab in &ws.tabs {
            for pane_id in tab.panes.keys() {
                let Some(pane_number) = ws.public_pane_number(*pane_id) else {
                    continue;
                };
                let Some(addr) = tab
                    .terminal_id(*pane_id)
                    .and_then(|tid| runtimes.get(tid))
                    .and_then(|rt| rt.herdr_core_address())
                else {
                    continue;
                };
                public_pane_numbers.insert(addr.to_owned(), pane_number);
            }
        }
        spaces.insert(
            space_id,
            TuiSpaceMeta {
                active_tab_id,
                worktree_space: ws.worktree_space.clone(),
                public_tab_numbers: ws.tabs.iter().map(|t| t.number).collect(),
                public_pane_numbers,
                next_public_tab_number: ws.next_public_tab_number,
                next_public_pane_number: ws.next_public_pane_number,
            },
        );
        for tab in &ws.tabs {
            let Some(tab_id) = index.tab_shared_id(&ws.id, tab.number).map(str::to_owned) else {
                continue;
            };
            let focused_terminal = tab
                .terminal_id(tab.layout.focused())
                .and_then(|tid| runtimes.get(tid))
                .and_then(|rt| rt.herdr_core_address())
                .map(str::to_owned);
            let mut floating = Vec::new();
            for entry in tab.floating.panes() {
                if let Some(addr) = tab
                    .terminal_id(entry.id)
                    .and_then(|tid| runtimes.get(tid))
                    .and_then(|rt| rt.herdr_core_address())
                {
                    floating.push(TuiFloatingPaneMeta {
                        terminal: addr.to_owned(),
                        x: entry.rect.x,
                        y: entry.rect.y,
                        width: entry.rect.width,
                        height: entry.rect.height,
                        pinned: entry.pinned,
                    });
                }
            }
            tabs.insert(
                tab_id,
                TuiTabMeta {
                    zoomed: tab.zoomed,
                    focused_terminal,
                    floating,
                    floating_visible: tab.floating.is_visible(),
                },
            );
            for pane_id in tab.panes.keys() {
                let Some(tid) = tab.terminal_id(*pane_id) else {
                    continue;
                };
                let Some(addr) = runtimes
                    .get(tid)
                    .and_then(|rt| rt.herdr_core_address())
                    .map(str::to_owned)
                else {
                    continue;
                };
                let Some(term) = state.terminals.get(tid) else {
                    continue;
                };
                let (agent_name, managed_agent_kind) = if !term.managed_agent_launch_pending() {
                    (
                        term.agent_name.clone(),
                        term.managed_agent_kind()
                            .map(|a| crate::detect::agent_label(a).to_owned()),
                    )
                } else {
                    (None, None)
                };
                let agent_session = if let Some(auth) = term.hook_authority.as_ref() {
                    auth.session_ref.as_ref().map(|s| PaneAgentSessionSnapshot {
                        source: auth.source.clone(),
                        agent: auth.agent_label.clone(),
                        kind: s.kind,
                        value: s.value.clone(),
                    })
                } else {
                    term.persisted_agent_session
                        .as_ref()
                        .map(|s| PaneAgentSessionSnapshot {
                            source: s.source.clone(),
                            agent: s.agent.clone(),
                            kind: s.session_ref.kind,
                            value: s.session_ref.value.clone(),
                        })
                };
                let agent_resume = term.reported_resume().map(|r| PaneAgentResumeSnapshot {
                    source: r.source.clone(),
                    agent: r.agent.clone(),
                    argv: r.argv.clone(),
                });
                let meta = TuiTerminalMeta {
                    manual_label: term.manual_label.clone(),
                    agent_name,
                    managed_agent_kind,
                    agent_session,
                    agent_resume,
                    launch_argv: term.launch_argv.clone(),
                };
                if meta != TuiTerminalMeta::default() {
                    terminals.insert(addr, meta);
                }
            }
        }
    }

    TuiSidecarMeta {
        version: 1,
        active_space_id,
        selected_space_id,
        sidebar_width: None,
        sidebar_section_split: None,
        collapsed_space_keys: Vec::new(),
        spaces,
        tabs,
        terminals,
    }
}

/// 三路合并：`base -> local` 的增量意图应用到 `remote`，保留 `remote` 并发新增与全部 `rest` 未知字段。
pub(crate) fn merge_herdr_app_docs(
    base: &HerdrAppDoc,
    local: &HerdrAppDoc,
    remote: &HerdrAppDoc,
) -> HerdrAppDoc {
    let base_spaces: HashMap<&str, &HerdrAppSpace> =
        base.spaces.iter().map(|s| (s.id.as_str(), s)).collect();
    let local_spaces: HashMap<&str, &HerdrAppSpace> =
        local.spaces.iter().map(|s| (s.id.as_str(), s)).collect();

    let mut merged_rest = remote.rest.clone();
    for (k, v) in &local.rest {
        if base.rest.get(k) != Some(v) {
            merged_rest.insert(k.clone(), v.clone());
        }
    }

    let mut merged_spaces = Vec::new();
    let mut seen_space_ids = HashSet::new();

    for r_space in &remote.spaces {
        let sid = r_space.id.as_str();
        let b_space = base_spaces.get(sid).copied();
        let l_space = local_spaces.get(sid).copied();

        // 本地明确删除了该空间（base 中存在，local 中已删除）。
        if b_space.is_some() && l_space.is_none() {
            continue;
        }
        let merged = match (b_space, l_space) {
            (Some(b), Some(l)) => merge_space(b, l, r_space),
            (None, Some(l)) => merge_space(&HerdrAppSpace::default(), l, r_space),
            _ => r_space.clone(),
        };
        seen_space_ids.insert(merged.id.clone());
        merged_spaces.push(merged);
    }

    // 追加本地新增的空间（base 中不存在且不在 remote 中）。
    for l_space in &local.spaces {
        if !base_spaces.contains_key(l_space.id.as_str()) && !seen_space_ids.contains(&l_space.id) {
            merged_spaces.push(l_space.clone());
        }
    }

    HerdrAppDoc {
        spaces: merged_spaces,
        rest: merged_rest,
    }
}

fn merge_space(
    base: &HerdrAppSpace,
    local: &HerdrAppSpace,
    remote: &HerdrAppSpace,
) -> HerdrAppSpace {
    let name = if local.name != base.name {
        local.name.clone()
    } else {
        remote.name.clone()
    };
    let folder = if local.folder != base.folder {
        local.folder.clone()
    } else {
        remote.folder.clone()
    };
    let mut rest = remote.rest.clone();
    for (k, v) in &local.rest {
        if base.rest.get(k) != Some(v) {
            rest.insert(k.clone(), v.clone());
        }
    }

    let base_tabs: HashMap<&str, &HerdrAppTab> =
        base.tabs.iter().map(|t| (t.id.as_str(), t)).collect();
    let local_tabs: HashMap<&str, &HerdrAppTab> =
        local.tabs.iter().map(|t| (t.id.as_str(), t)).collect();

    let mut merged_tabs = Vec::new();
    let mut seen_tab_ids = HashSet::new();

    for r_tab in &remote.tabs {
        let tid = r_tab.id.as_str();
        let b_tab = base_tabs.get(tid).copied();
        let l_tab = local_tabs.get(tid).copied();
        if b_tab.is_some() && l_tab.is_none() {
            continue;
        }
        let merged = match (b_tab, l_tab) {
            (Some(b), Some(l)) => merge_tab(b, l, r_tab),
            (None, Some(l)) => l.clone(),
            _ => r_tab.clone(),
        };
        seen_tab_ids.insert(merged.id.clone());
        merged_tabs.push(merged);
    }

    for l_tab in &local.tabs {
        if !base_tabs.contains_key(l_tab.id.as_str()) && !seen_tab_ids.contains(&l_tab.id) {
            merged_tabs.push(l_tab.clone());
        }
    }

    HerdrAppSpace {
        id: remote.id.clone(),
        name,
        folder,
        tabs: merged_tabs,
        rest,
    }
}

fn merge_tab(base: &HerdrAppTab, local: &HerdrAppTab, remote: &HerdrAppTab) -> HerdrAppTab {
    let name = if local.name != base.name {
        local.name.clone()
    } else {
        remote.name.clone()
    };
    let mut rest = remote.rest.clone();
    for (k, v) in &local.rest {
        if base.rest.get(k) != Some(v) {
            rest.insert(k.clone(), v.clone());
        }
    }

    let root = if local.root == base.root {
        remote.root.clone()
    } else if remote.root == base.root {
        local.root.clone()
    } else {
        merge_tab_roots(&base.root, &local.root, &remote.root)
    };

    HerdrAppTab {
        id: remote.id.clone(),
        name,
        root,
        rest,
    }
}

fn merge_tab_roots(
    base: &HerdrAppNode,
    local: &HerdrAppNode,
    remote: &HerdrAppNode,
) -> HerdrAppNode {
    let mut base_terms = Vec::new();
    let mut local_terms = Vec::new();
    let mut remote_terms = Vec::new();
    base.collect_terminals(&mut base_terms);
    local.collect_terminals(&mut local_terms);
    remote.collect_terminals(&mut remote_terms);

    let base_set: HashSet<&str> = base_terms.iter().map(String::as_str).collect();
    let local_set: HashSet<&str> = local_terms.iter().map(String::as_str).collect();
    let remote_set: HashSet<&str> = remote_terms.iter().map(String::as_str).collect();

    let mut merged = remote.clone();
    // 删除本地明确删掉的终端。
    for addr in &base_terms {
        if !local_set.contains(addr.as_str()) {
            merged.remove_terminal(addr);
        }
    }
    // 并入本地新增且远端尚无的终端。
    for addr in &local_terms {
        if !base_set.contains(addr.as_str()) && !remote_set.contains(addr.as_str()) {
            let node_id = local
                .find_terminal_node_id(addr)
                .map(str::to_owned)
                .unwrap_or_else(|| fresh_shared_id("p"));
            merged.append_terminal_node(HerdrAppNode::terminal_block(
                node_id,
                addr.clone(),
                Some(1.0),
            ));
        }
    }
    merged
}

struct ExistingPaneBundle {
    pane_id: PaneId,
    terminal_id: TerminalId,
    pane_state: PaneState,
    terminal_state: TerminalState,
    runtime: TerminalRuntime,
}

struct ExistingWorkspaceMeta {
    ws_id: String,
    cached_git_branch: Option<String>,
    cached_git_ahead_behind: Option<(usize, usize)>,
    cached_git_space: Option<crate::workspace::GitSpaceMetadata>,
    worktree_space: Option<WorktreeSpaceMembership>,
    metadata_tokens: crate::metadata_tokens::MetadataTokens,
    metadata_token_sequences: HashMap<String, u64>,
    public_pane_numbers: HashMap<PaneId, usize>,
    next_public_pane_number: usize,
    next_public_tab_number: usize,
    tab_numbers: HashMap<String, usize>,
    active_tab_shared_id: Option<String>,
}

struct ExistingFloatingTab {
    panes: Vec<(FloatingPane, ExistingPaneBundle)>,
    visible: bool,
}

pub(crate) struct ReconcileOutcome {
    pub(crate) attached_new: usize,
    pub(crate) reused: usize,
    pub(crate) detached: usize,
}

fn assign_public_pane_numbers(
    panes: &HashMap<PaneId, PaneState>,
    new_pane_addresses: &HashMap<PaneId, String>,
    saved_numbers: Option<&BTreeMap<String, usize>>,
    public_pane_numbers: &mut HashMap<PaneId, usize>,
    used_pane_numbers: &mut HashSet<usize>,
    next_public_pane_number: &mut usize,
) {
    let mut ordered_panes: Vec<PaneId> = panes.keys().copied().collect();
    ordered_panes.sort_by(|left, right| {
        let left_addr = new_pane_addresses
            .get(left)
            .map(String::as_str)
            .unwrap_or("");
        let right_addr = new_pane_addresses
            .get(right)
            .map(String::as_str)
            .unwrap_or("");
        (left_addr, left.raw()).cmp(&(right_addr, right.raw()))
    });
    for pid in ordered_panes {
        if public_pane_numbers.contains_key(&pid) {
            continue;
        }
        let restored = new_pane_addresses
            .get(&pid)
            .and_then(|addr| saved_numbers.and_then(|map| map.get(addr).copied()))
            .filter(|n| *n > 0 && used_pane_numbers.insert(*n));
        let number = match restored {
            Some(n) => {
                *next_public_pane_number = (*next_public_pane_number).max(n + 1);
                n
            }
            None => {
                while !used_pane_numbers.insert(*next_public_pane_number) {
                    *next_public_pane_number += 1;
                }
                let n = *next_public_pane_number;
                *next_public_pane_number += 1;
                n
            }
        };
        public_pane_numbers.insert(pid, number);
    }
}

/// 将远端 `HerdrAppDoc`（以及可选的启动 `TuiSidecarMeta`）增量对账到运行中的 `App`。
/// - 已挂载的终端直接复用原 `TerminalRuntime`，不中断流也不丢滚动历史；
/// - 远端新增的终端异步 `terminal.attach`；
/// - 从远端消失的平铺窗格仅调用 `runtime.detach()`，绝不杀掉 `hc` 终端；
/// - 本地浮动窗格层不受远端平铺树变更影响。
pub(crate) async fn reconcile_herdr_app_doc(
    app: &mut App,
    bridge: &mut CoreBridge,
    index: &mut SharedLayoutIndex,
    doc: &HerdrAppDoc,
    initial_meta: Option<&TuiSidecarMeta>,
) -> Result<ReconcileOutcome, CoreError> {
    index.record_from_doc(doc);

    let live_list = bridge
        .client()
        .terminal_list(false, &BTreeMap::new())
        .await?;
    let live_addrs: HashMap<String, herdr_core_client::TerminalRecord> = live_list
        .terminals
        .into_iter()
        .filter(|t| t.is_live())
        .map(|t| (t.address.clone(), t))
        .collect();

    let prev_active_space_id = app
        .state
        .active
        .and_then(|idx| app.state.workspaces.get(idx))
        .and_then(|ws| index.space_shared_id(&ws.id))
        .map(str::to_owned)
        .or_else(|| initial_meta.and_then(|m| m.active_space_id.clone()));
    let prev_selected_space_id = app
        .state
        .workspaces
        .get(app.state.selected)
        .and_then(|ws| index.space_shared_id(&ws.id))
        .map(str::to_owned)
        .or_else(|| initial_meta.and_then(|m| m.selected_space_id.clone()));

    let mut old_ws_meta: HashMap<String, ExistingWorkspaceMeta> = HashMap::new();
    let mut old_tiled_by_addr: HashMap<String, ExistingPaneBundle> = HashMap::new();
    let mut old_unmapped_runtimes: Vec<TerminalRuntime> = Vec::new();
    let mut old_floating_by_tab: HashMap<String, ExistingFloatingTab> = HashMap::new();
    let mut old_tab_zoomed: HashMap<String, bool> = HashMap::new();
    let mut old_tab_focused_addr: HashMap<String, String> = HashMap::new();

    for ws in app.state.workspaces.drain(..) {
        let space_id = index.ensure_space_id(&ws.id);
        let mut tab_numbers = HashMap::new();
        let active_tab_shared_id = ws
            .tabs
            .get(ws.active_tab)
            .and_then(|t| index.tab_shared_id(&ws.id, t.number))
            .map(str::to_owned);
        for tab in ws.tabs {
            let tab_id = index.ensure_tab_id(&ws.id, tab.number);
            tab_numbers.insert(tab_id.clone(), tab.number);
            old_tab_zoomed.insert(tab_id.clone(), tab.zoomed);
            if let Some(tid) = tab.terminal_id(tab.layout.focused()) {
                if let Some(addr) = app
                    .terminal_runtimes
                    .get(tid)
                    .and_then(|rt| rt.herdr_core_address())
                {
                    old_tab_focused_addr.insert(tab_id.clone(), addr.to_owned());
                }
            }
            let floating_ids: HashSet<PaneId> = tab.floating.panes().iter().map(|p| p.id).collect();
            let mut float_bundles = Vec::new();
            let float_visible = tab.floating.is_visible();
            let float_entries: Vec<FloatingPane> = tab.floating.panes().to_vec();
            let mut panes = tab.panes;
            for entry in float_entries {
                if let Some(pane_state) = panes.remove(&entry.id) {
                    let tid = pane_state.attached_terminal_id.clone();
                    if let (Some(terminal_state), Some(runtime)) = (
                        app.state.terminals.remove(&tid),
                        app.terminal_runtimes.remove(&tid),
                    ) {
                        float_bundles.push((
                            entry,
                            ExistingPaneBundle {
                                pane_id: entry.id,
                                terminal_id: tid,
                                pane_state,
                                terminal_state,
                                runtime,
                            },
                        ));
                    }
                }
            }
            if !float_bundles.is_empty() {
                old_floating_by_tab.insert(
                    tab_id,
                    ExistingFloatingTab {
                        panes: float_bundles,
                        visible: float_visible,
                    },
                );
            }
            for (pane_id, pane_state) in panes {
                if floating_ids.contains(&pane_id) {
                    continue;
                }
                let tid = pane_state.attached_terminal_id.clone();
                let maybe_rt = app.terminal_runtimes.remove(&tid);
                let maybe_ts = app.state.terminals.remove(&tid);
                match (maybe_ts, maybe_rt) {
                    (Some(terminal_state), Some(runtime)) => {
                        if let Some(addr) = runtime.herdr_core_address().map(str::to_owned) {
                            old_tiled_by_addr.insert(
                                addr,
                                ExistingPaneBundle {
                                    pane_id,
                                    terminal_id: tid,
                                    pane_state,
                                    terminal_state,
                                    runtime,
                                },
                            );
                        } else {
                            old_unmapped_runtimes.push(runtime);
                        }
                    }
                    (_, Some(runtime)) => old_unmapped_runtimes.push(runtime),
                    _ => {}
                }
            }
        }
        old_ws_meta.insert(
            space_id,
            ExistingWorkspaceMeta {
                ws_id: ws.id,
                cached_git_branch: ws.cached_git_branch,
                cached_git_ahead_behind: ws.cached_git_ahead_behind,
                cached_git_space: ws.cached_git_space,
                worktree_space: ws.worktree_space,
                metadata_tokens: ws.metadata_tokens,
                metadata_token_sequences: ws.metadata_token_sequences,
                public_pane_numbers: ws.public_pane_numbers,
                next_public_pane_number: ws.next_public_pane_number,
                next_public_tab_number: ws.next_public_tab_number,
                tab_numbers,
                active_tab_shared_id,
            },
        );
    }

    let mut remaining_terminals = app.state.terminals.drain().collect::<HashMap<_, _>>();
    let mut remaining_runtimes = app.terminal_runtimes.drain().collect::<HashMap<_, _>>();
    let _ = &mut remaining_terminals;

    let (default_rows, default_cols) = app.state.new_pane_size(crate::ui::NewPanePlacement::Alone);
    let mut new_workspaces = Vec::new();
    let mut new_terminals = HashMap::new();
    let mut new_runtimes = HashMap::new();
    let mut attached_new = 0usize;
    let mut reused = 0usize;
    let mut new_ws_to_space_id = HashMap::new();
    let mut new_tab_to_shared_id = HashMap::new();
    let mut new_pane_addresses = HashMap::new();

    for space in &doc.spaces {
        let space_id = if space.id.is_empty() {
            fresh_shared_id("s")
        } else {
            space.id.clone()
        };
        let prev_meta = old_ws_meta.remove(&space_id);
        let space_sidecar = initial_meta.and_then(|m| m.spaces.get(&space_id));
        let ws_id = prev_meta
            .as_ref()
            .map(|m| m.ws_id.clone())
            .unwrap_or_else(crate::workspace::generate_workspace_id);
        let identity_cwd = if !space.folder.is_empty() {
            PathBuf::from(&space.folder)
        } else {
            std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"))
        };
        let mut public_pane_numbers = prev_meta
            .as_ref()
            .map(|m| m.public_pane_numbers.clone())
            .unwrap_or_default();
        let mut used_pane_numbers: HashSet<usize> = public_pane_numbers.values().copied().collect();
        let mut next_public_pane_number = prev_meta
            .as_ref()
            .map(|m| m.next_public_pane_number)
            .or_else(|| space_sidecar.map(|s| s.next_public_pane_number))
            .unwrap_or(1)
            .max(1);
        let mut next_public_tab_number = prev_meta
            .as_ref()
            .map(|m| m.next_public_tab_number)
            .or_else(|| space_sidecar.map(|s| s.next_public_tab_number))
            .unwrap_or(1)
            .max(1);

        let mut tabs = Vec::new();
        let mut used_tab_numbers = HashSet::new();

        for (tab_pos, app_tab) in space.tabs.iter().enumerate() {
            let tab_id = if app_tab.id.is_empty() {
                fresh_shared_id("t")
            } else {
                app_tab.id.clone()
            };
            let tab_sidecar = initial_meta.and_then(|m| m.tabs.get(&tab_id));
            let mut panes: HashMap<PaneId, PaneState> = HashMap::new();
            let mut addr_to_pane_in_tab: HashMap<String, PaneId> = HashMap::new();

            let layout_root = build_bsp_from_app_node(
                &app_tab.root,
                app,
                bridge,
                &live_addrs,
                initial_meta,
                &mut old_tiled_by_addr,
                &mut panes,
                &mut new_terminals,
                &mut new_runtimes,
                &mut addr_to_pane_in_tab,
                &mut new_pane_addresses,
                &mut attached_new,
                &mut reused,
                default_rows,
                default_cols,
            )
            .await;

            // 恢复本地或 sidecar 的浮动窗格。
            let mut floating_entries = Vec::new();
            let mut floating_visible = false;
            if let Some(existing_float) = old_floating_by_tab.remove(&tab_id) {
                floating_visible = existing_float.visible;
                for (entry, bundle) in existing_float.panes {
                    if let Some(addr) = bundle.runtime.herdr_core_address().map(str::to_owned) {
                        new_pane_addresses.insert(bundle.pane_id, addr);
                    }
                    panes.insert(bundle.pane_id, bundle.pane_state);
                    new_terminals.insert(bundle.terminal_id.clone(), bundle.terminal_state);
                    new_runtimes.insert(bundle.terminal_id, bundle.runtime);
                    floating_entries.push(entry);
                }
            } else if let Some(tab_meta) = tab_sidecar {
                floating_visible = tab_meta.floating_visible;
                for fm in &tab_meta.floating {
                    let Some(rec) = live_addrs.get(&fm.terminal) else {
                        continue;
                    };
                    if let Some(bundle) = old_tiled_by_addr.remove(&fm.terminal) {
                        let pid = bundle.pane_id;
                        new_pane_addresses.insert(pid, fm.terminal.clone());
                        panes.insert(pid, bundle.pane_state);
                        new_terminals.insert(bundle.terminal_id.clone(), bundle.terminal_state);
                        new_runtimes.insert(bundle.terminal_id, bundle.runtime);
                        floating_entries.push(FloatingPane {
                            id: pid,
                            rect: FloatingRect::new(fm.x, fm.y, fm.width, fm.height),
                            pinned: fm.pinned,
                        });
                        reused += 1;
                    } else if let Ok(bundle) = attach_new_bundle(
                        app,
                        bridge,
                        rec,
                        initial_meta.and_then(|m| m.terminals.get(&fm.terminal)),
                        default_rows,
                        default_cols,
                    )
                    .await
                    {
                        let pid = bundle.pane_id;
                        new_pane_addresses.insert(pid, fm.terminal.clone());
                        panes.insert(pid, bundle.pane_state);
                        new_terminals.insert(bundle.terminal_id.clone(), bundle.terminal_state);
                        new_runtimes.insert(bundle.terminal_id, bundle.runtime);
                        floating_entries.push(FloatingPane {
                            id: pid,
                            rect: FloatingRect::new(fm.x, fm.y, fm.width, fm.height),
                            pinned: fm.pinned,
                        });
                        attached_new += 1;
                    }
                }
            }

            let Some(root_node) = layout_root else {
                // 如果一个 tab 里既没有存活平铺窗格也没有浮窗，跳过它以免破坏 Workspace 不变量。
                for (_, ps) in panes {
                    if let Some(rt) = new_runtimes.remove(&ps.attached_terminal_id) {
                        rt.detach();
                    }
                    new_terminals.remove(&ps.attached_terminal_id);
                }
                continue;
            };

            let tiled_ids = collect_bsp_pane_ids(&root_node);
            let Some(root_pane) = tiled_ids.first().copied() else {
                continue;
            };
            let focused_addr = old_tab_focused_addr
                .get(&tab_id)
                .map(String::as_str)
                .or_else(|| tab_sidecar.and_then(|t| t.focused_terminal.as_deref()));
            let focus = focused_addr
                .and_then(|addr| addr_to_pane_in_tab.get(addr).copied())
                .filter(|pid| tiled_ids.contains(pid))
                .unwrap_or(root_pane);
            let zoomed = old_tab_zoomed
                .get(&tab_id)
                .copied()
                .or_else(|| tab_sidecar.map(|t| t.zoomed))
                .unwrap_or(false);

            let tab_number = prev_meta
                .as_ref()
                .and_then(|m| m.tab_numbers.get(&tab_id).copied())
                .or_else(|| space_sidecar.and_then(|s| s.public_tab_numbers.get(tab_pos).copied()))
                .filter(|n| *n > 0 && used_tab_numbers.insert(*n))
                .unwrap_or_else(|| {
                    let n = next_public_tab_number;
                    next_public_tab_number += 1;
                    used_tab_numbers.insert(n);
                    n
                });
            next_public_tab_number = next_public_tab_number.max(tab_number + 1);

            assign_public_pane_numbers(
                &panes,
                &new_pane_addresses,
                space_sidecar.map(|s| &s.public_pane_numbers),
                &mut public_pane_numbers,
                &mut used_pane_numbers,
                &mut next_public_pane_number,
            );

            new_tab_to_shared_id.insert((ws_id.clone(), tab_number), tab_id.clone());
            tabs.push(Tab {
                custom_name: (!app_tab.name.is_empty()).then(|| app_tab.name.clone()),
                number: tab_number,
                root_pane,
                layout: TileLayout::from_saved(root_node, focus),
                panes,
                #[cfg(test)]
                runtimes: HashMap::new(),
                zoomed,
                floating: FloatingLayer::from_saved(floating_entries, floating_visible),
                events: app.event_tx.clone(),
                render_notify: app.render_notify.clone(),
                render_dirty: app.render_dirty.clone(),
            });
        }

        if tabs.is_empty() {
            continue;
        }

        let target_active_tab_id = prev_meta
            .as_ref()
            .and_then(|m| m.active_tab_shared_id.as_deref())
            .or_else(|| space_sidecar.and_then(|s| s.active_tab_id.as_deref()));
        let active_tab = target_active_tab_id
            .and_then(|tid| {
                tabs.iter().position(|t| {
                    new_tab_to_shared_id
                        .get(&(ws_id.clone(), t.number))
                        .map(String::as_str)
                        == Some(tid)
                })
            })
            .unwrap_or(0);

        new_ws_to_space_id.insert(ws_id.clone(), space_id.clone());
        new_workspaces.push(Workspace {
            id: ws_id,
            custom_name: (!space.name.is_empty()).then(|| space.name.clone()),
            identity_cwd: identity_cwd.clone(),
            cached_identity_cwd: identity_cwd.clone(),
            cached_auto_label: fallback_label_from_cwd(&identity_cwd),
            cached_git_status_key: identity_cwd,
            cached_git_branch: prev_meta.as_ref().and_then(|m| m.cached_git_branch.clone()),
            cached_git_ahead_behind: prev_meta.as_ref().and_then(|m| m.cached_git_ahead_behind),
            cached_git_space: prev_meta.as_ref().and_then(|m| m.cached_git_space.clone()),
            worktree_space: prev_meta
                .as_ref()
                .and_then(|m| m.worktree_space.clone())
                .or_else(|| space_sidecar.and_then(|s| s.worktree_space.clone())),
            metadata_tokens: prev_meta
                .as_ref()
                .map(|m| m.metadata_tokens.clone())
                .unwrap_or_default(),
            metadata_token_sequences: prev_meta
                .as_ref()
                .map(|m| m.metadata_token_sequences.clone())
                .unwrap_or_default(),
            public_pane_numbers,
            next_public_pane_number,
            next_public_tab_number,
            tabs,
            active_tab,
            #[cfg(test)]
            test_runtimes: HashMap::new(),
        });
    }

    // 所有未在新布局中被复用的旧窗格仅 detach（绝不 kill）。
    let mut detached = 0usize;
    for (addr, bundle) in old_tiled_by_addr {
        bridge.unregister_pane(bundle.pane_id);
        bundle.runtime.detach();
        detached += 1;
        info!(address = %addr, pane = bundle.pane_id.raw(), "共享布局移除窗格，已 detach 保留远端终端");
    }
    for (_, existing_float) in old_floating_by_tab {
        for (_, bundle) in existing_float.panes {
            bridge.unregister_pane(bundle.pane_id);
            bundle.runtime.detach();
            detached += 1;
        }
    }
    for rt in old_unmapped_runtimes {
        rt.detach();
        detached += 1;
    }
    for (_, rt) in remaining_runtimes.drain() {
        rt.detach();
        detached += 1;
    }

    index.ws_to_space_id = new_ws_to_space_id;
    index.tab_to_shared_id = new_tab_to_shared_id;

    app.state.workspaces = new_workspaces;
    app.state.terminals = new_terminals;
    for (tid, rt) in new_runtimes {
        app.terminal_runtimes.insert(tid, rt);
    }

    for (pane_id, addr) in new_pane_addresses {
        bridge.register_pane(pane_id, addr);
    }

    let ws_count = app.state.workspaces.len();
    app.state.active = prev_active_space_id
        .as_deref()
        .and_then(|sid| {
            app.state
                .workspaces
                .iter()
                .position(|ws| index.space_shared_id(&ws.id) == Some(sid))
        })
        .or_else(|| (ws_count > 0).then_some(0));
    app.state.selected = prev_selected_space_id
        .as_deref()
        .and_then(|sid| {
            app.state
                .workspaces
                .iter()
                .position(|ws| index.space_shared_id(&ws.id) == Some(sid))
        })
        .unwrap_or_else(|| app.state.active.unwrap_or(0));
    if ws_count == 0 {
        app.state.mode = Mode::Navigate;
    }
    app.state.session_dirty = false;
    app.session_save_deadline = None;

    Ok(ReconcileOutcome {
        attached_new,
        reused,
        detached,
    })
}

#[allow(clippy::too_many_arguments)]
async fn attach_new_bundle(
    app: &App,
    bridge: &CoreBridge,
    record: &herdr_core_client::TerminalRecord,
    term_meta: Option<&TuiTerminalMeta>,
    rows: u16,
    cols: u16,
) -> Result<ExistingPaneBundle, String> {
    let pane_id = PaneId::alloc();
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
        bridge.client().clone(),
        &record.address,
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
    .map_err(|err| format!("attach 终端 {} 失败: {err}", record.address))?;

    let terminal_id = TerminalId::alloc();
    let mut terminal_state = TerminalState::new(terminal_id.clone(), cwd)
        .with_remote_machine(runtime.herdr_core_machine().map(str::to_owned));
    if let Some(meta) = term_meta {
        if let Some(label) = meta.manual_label.as_ref() {
            terminal_state.manual_label = Some(label.clone());
        }
        if let Some(argv) = meta.launch_argv.as_ref() {
            terminal_state.launch_argv = Some(argv.clone());
        }
        if let (Some(name), Some(kind)) = (
            meta.agent_name.as_ref(),
            meta.managed_agent_kind
                .as_deref()
                .and_then(parse_agent_label),
        ) {
            terminal_state.restore_managed_agent(name.clone(), kind);
        } else if let Some(name) = meta.agent_name.as_ref() {
            terminal_state.set_agent_name(name.clone());
        }
        if let Some(session) = meta.agent_session.as_ref() {
            terminal_state.set_persisted_agent_session(PersistedAgentSession {
                source: session.source.clone(),
                agent: session.agent.clone(),
                session_ref: AgentSessionRef {
                    kind: session.kind,
                    value: session.value.clone(),
                },
            });
        }
        if let Some(resume) = meta.agent_resume.as_ref() {
            terminal_state.restore_reported_resume(ReportedAgentResume {
                source: resume.source.clone(),
                agent: resume.agent.clone(),
                argv: resume.argv.clone(),
            });
        }
    }
    Ok(ExistingPaneBundle {
        pane_id,
        terminal_id: terminal_id.clone(),
        pane_state: PaneState::new(terminal_id),
        terminal_state,
        runtime,
    })
}

#[allow(clippy::too_many_arguments)]
fn build_bsp_from_app_node<'a>(
    node: &'a HerdrAppNode,
    app: &'a App,
    bridge: &'a CoreBridge,
    live_addrs: &'a HashMap<String, herdr_core_client::TerminalRecord>,
    initial_meta: Option<&'a TuiSidecarMeta>,
    old_tiled_by_addr: &'a mut HashMap<String, ExistingPaneBundle>,
    panes: &'a mut HashMap<PaneId, PaneState>,
    new_terminals: &'a mut HashMap<TerminalId, TerminalState>,
    new_runtimes: &'a mut HashMap<TerminalId, TerminalRuntime>,
    addr_to_pane_in_tab: &'a mut HashMap<String, PaneId>,
    new_pane_addresses: &'a mut HashMap<PaneId, String>,
    attached_new: &'a mut usize,
    reused: &'a mut usize,
    rows: u16,
    cols: u16,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<Node>> + 'a>> {
    Box::pin(async move {
        if let Some(addr) = node.terminal_address() {
            if let Some(bundle) = old_tiled_by_addr.remove(addr) {
                let pid = bundle.pane_id;
                addr_to_pane_in_tab.insert(addr.to_owned(), pid);
                new_pane_addresses.insert(pid, addr.to_owned());
                panes.insert(pid, bundle.pane_state);
                new_terminals.insert(bundle.terminal_id.clone(), bundle.terminal_state);
                new_runtimes.insert(bundle.terminal_id, bundle.runtime);
                *reused += 1;
                return Some(Node::Pane(pid));
            }
            let Some(rec) = live_addrs.get(addr) else {
                warn!(address = %addr, "共享布局引用的终端已不存在或已结束，跳过该窗格");
                return None;
            };
            match attach_new_bundle(
                app,
                bridge,
                rec,
                initial_meta.and_then(|m| m.terminals.get(addr)),
                rows,
                cols,
            )
            .await
            {
                Ok(bundle) => {
                    let pid = bundle.pane_id;
                    addr_to_pane_in_tab.insert(addr.to_owned(), pid);
                    new_pane_addresses.insert(pid, addr.to_owned());
                    panes.insert(pid, bundle.pane_state);
                    new_terminals.insert(bundle.terminal_id.clone(), bundle.terminal_state);
                    new_runtimes.insert(bundle.terminal_id, bundle.runtime);
                    *attached_new += 1;
                    return Some(Node::Pane(pid));
                }
                Err(err) => {
                    warn!(address = %addr, error = %err, "对账共享布局时 attach 新终端失败");
                    return None;
                }
            }
        }

        if !matches!(node.kind.as_str(), "row" | "column") {
            return None;
        }
        let direction = if node.kind == "column" {
            Direction::Vertical
        } else {
            Direction::Horizontal
        };

        let mut built_children: Vec<(f32, Node)> = Vec::new();
        for child in &node.children {
            let weight = child.weight();
            if let Some(sub) = build_bsp_from_app_node(
                child,
                app,
                bridge,
                live_addrs,
                initial_meta,
                old_tiled_by_addr,
                panes,
                new_terminals,
                new_runtimes,
                addr_to_pane_in_tab,
                new_pane_addresses,
                attached_new,
                reused,
                rows,
                cols,
            )
            .await
            {
                built_children.push((weight, sub));
            }
        }

        fold_weighted_children(direction, built_children)
    })
}

fn fold_weighted_children(direction: Direction, mut children: Vec<(f32, Node)>) -> Option<Node> {
    if children.is_empty() {
        return None;
    }
    if children.len() == 1 {
        return children.pop().map(|(_, node)| node);
    }
    let (first_w, first_node) = children.remove(0);
    let rest_w: f32 = children.iter().map(|(w, _)| *w).sum();
    let total = first_w + rest_w;
    let ratio = if total.is_finite() && total > 0.0 {
        (first_w / total).clamp(0.05, 0.95)
    } else {
        0.5
    };
    let second_node = fold_weighted_children(direction, children)?;
    Some(Node::Split {
        direction,
        ratio,
        first: Box::new(first_node),
        second: Box::new(second_node),
    })
}

fn collect_bsp_pane_ids(node: &Node) -> Vec<PaneId> {
    let mut out = Vec::new();
    fn visit(node: &Node, out: &mut Vec<PaneId>) {
        match node {
            Node::Pane(id) => out.push(*id),
            Node::Split { first, second, .. } => {
                visit(first, out);
                visit(second, out);
            }
        }
    }
    visit(node, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sidecar_name_maps_herdr_app_and_custom_docs() {
        assert_eq!(sidecar_meta_doc_name("herdr-app"), "herdr-tui-meta");
        assert_eq!(sidecar_meta_doc_name("win2"), "win2-tui-meta");
    }

    #[test]
    fn parses_and_preserves_unknown_rest_and_non_terminal_nodes() {
        let raw = json!({
            "version_hint": 2,
            "spaces": [{
                "id": "s1",
                "name": "work",
                "folder": "/tmp/w",
                "color": "teal",
                "tabs": [{
                    "id": "t1",
                    "name": "main",
                    "floating": [{ "pane": { "id": "q1" } }],
                    "root": {
                        "id": "t1",
                        "type": "row",
                        "children": [
                            { "id": "p1", "type": "block", "size": { "weight": 0.4 }, "content": { "terminal": "t1" } },
                            { "id": "files", "type": "block", "size": { "px": 220 }, "content": { "mod": "files" } },
                            { "id": "p2", "type": "block", "size": { "weight": 0.6 }, "content": { "terminal": "t2" } }
                        ]
                    }
                }]
            }]
        });
        let doc: HerdrAppDoc = serde_json::from_value(raw.clone()).unwrap();
        assert_eq!(doc.rest.get("version_hint"), Some(&json!(2)));
        assert_eq!(doc.spaces[0].rest.get("color"), Some(&json!("teal")));
        assert_eq!(
            doc.spaces[0].tabs[0].rest.get("floating"),
            Some(&json!([{ "pane": { "id": "q1" } }]))
        );
        let mut idx = SharedLayoutIndex::default();
        idx.record_from_doc(&doc);
        let preserved = idx.tab_id_non_terminal_nodes.get("t1").unwrap();
        assert_eq!(preserved.len(), 1);
        assert_eq!(preserved[0].id, "files");

        let reencoded = serde_json::to_value(&doc).unwrap();
        let redecoded: HerdrAppDoc = serde_json::from_value(reencoded.clone()).unwrap();
        assert_eq!(redecoded, doc);
        assert_eq!(reencoded["version_hint"], json!(2));
        assert_eq!(reencoded["spaces"][0]["color"], json!("teal"));
        assert_eq!(
            reencoded["spaces"][0]["tabs"][0]["floating"],
            json!([{ "pane": { "id": "q1" } }])
        );
        assert_eq!(
            reencoded["spaces"][0]["tabs"][0]["root"]["children"][1]["size"]["px"].as_f64(),
            Some(220.0)
        );
    }

    #[test]
    fn fold_weighted_children_handles_three_way_row() {
        let p1 = PaneId::alloc();
        let p2 = PaneId::alloc();
        let p3 = PaneId::alloc();
        let folded = fold_weighted_children(
            Direction::Horizontal,
            vec![
                (1.0, Node::Pane(p1)),
                (1.0, Node::Pane(p2)),
                (2.0, Node::Pane(p3)),
            ],
        )
        .unwrap();
        match folded {
            Node::Split {
                direction: Direction::Horizontal,
                ratio,
                first,
                second,
            } => {
                assert!((ratio - 0.25).abs() < 0.01);
                assert!(matches!(*first, Node::Pane(id) if id == p1));
                match *second {
                    Node::Split { ratio: r2, .. } => {
                        assert!((r2 - (1.0 / 3.0)).abs() < 0.01);
                    }
                    _ => panic!("期望二级 split"),
                }
            }
            _ => panic!("期望水平 split"),
        }
    }

    #[test]
    fn merge_keeps_concurrent_space_tab_and_split_edits_and_rest() {
        let base: HerdrAppDoc = serde_json::from_value(json!({
            "spaces": [{
                "id": "s1",
                "name": "work",
                "folder": "/w",
                "tabs": [{
                    "id": "t1",
                    "name": "",
                    "root": {
                        "id": "t1",
                        "type": "row",
                        "children": [
                            { "id": "p1", "type": "block", "content": { "terminal": "t1" } }
                        ]
                    }
                }]
            }]
        }))
        .unwrap();

        let mut local = base.clone();
        local.spaces[0].name = "work-renamed".into();
        local.spaces[0].tabs[0]
            .root
            .append_terminal_node(HerdrAppNode::terminal_block(
                "p_local".into(),
                "t_local".into(),
                Some(1.0),
            ));

        let mut remote = base.clone();
        remote.spaces[0].rest.insert("color".into(), json!("teal"));
        remote.spaces[0].tabs[0]
            .root
            .append_terminal_node(HerdrAppNode::terminal_block(
                "p_remote".into(),
                "t_remote".into(),
                Some(1.0),
            ));
        remote.spaces.push(HerdrAppSpace {
            id: "s2".into(),
            name: "remote-space".into(),
            folder: "/r".into(),
            tabs: vec![],
            rest: Map::new(),
        });

        let merged = merge_herdr_app_docs(&base, &local, &remote);
        assert_eq!(merged.spaces.len(), 2);
        assert_eq!(merged.spaces[0].name, "work-renamed");
        assert_eq!(merged.spaces[0].rest.get("color"), Some(&json!("teal")));
        let mut terms = Vec::new();
        merged.spaces[0].tabs[0].root.collect_terminals(&mut terms);
        terms.sort();
        assert_eq!(terms, vec!["t1", "t_local", "t_remote"]);
        assert_eq!(merged.spaces[1].id, "s2");
    }

    #[test]
    fn sidecar_meta_round_trips_tui_only_fields() {
        let meta = TuiSidecarMeta {
            version: 1,
            active_space_id: Some("s1".into()),
            selected_space_id: Some("s1".into()),
            sidebar_width: Some(28),
            sidebar_section_split: Some(0.45),
            collapsed_space_keys: vec!["repo-a".into()],
            spaces: BTreeMap::new(),
            tabs: BTreeMap::from([(
                "t1".into(),
                TuiTabMeta {
                    zoomed: true,
                    focused_terminal: Some("t2".into()),
                    floating: vec![TuiFloatingPaneMeta {
                        terminal: "t3".into(),
                        x: 100,
                        y: 100,
                        width: 600,
                        height: 600,
                        pinned: true,
                    }],
                    floating_visible: true,
                },
            )]),
            terminals: BTreeMap::from([(
                "t2".into(),
                TuiTerminalMeta {
                    manual_label: Some("reviewer".into()),
                    ..Default::default()
                },
            )]),
        };
        let encoded = serde_json::to_value(&meta).unwrap();
        let decoded: TuiSidecarMeta = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, meta);
    }

    #[test]
    fn capture_bsp_node_uses_deterministic_split_container_ids() {
        let p1 = PaneId::alloc();
        let p2 = PaneId::alloc();
        let p3 = PaneId::alloc();
        let node = Node::Split {
            direction: Direction::Horizontal,
            ratio: 0.5,
            first: Box::new(Node::Pane(p1)),
            second: Box::new(Node::Split {
                direction: Direction::Vertical,
                ratio: 0.5,
                first: Box::new(Node::Pane(p2)),
                second: Box::new(Node::Pane(p3)),
            }),
        };
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let tab = Tab {
            custom_name: None,
            number: 1,
            root_pane: p1,
            layout: TileLayout::from_saved(node, p1),
            panes: HashMap::new(),
            runtimes: HashMap::new(),
            zoomed: false,
            floating: FloatingLayer::default(),
            events: tx,
            render_notify: std::sync::Arc::new(tokio::sync::Notify::new()),
            render_dirty: std::sync::Arc::new(crate::render_signal::RenderSignal::default()),
        };
        let runtimes = TerminalRuntimeRegistry::new();
        let mut idx = SharedLayoutIndex::default();
        // 空 runtimes 下直接校验路径 ID 规则本身稳定无随机值
        let doc1 = build_app_root_for_tab("t1", &tab, &runtimes, &mut idx);
        let doc2 = build_app_root_for_tab("t1", &tab, &runtimes, &mut idx);
        assert_eq!(doc1, doc2);
        assert_eq!(doc1.id, "t1");
    }

    #[test]
    fn sidecar_space_meta_public_pane_numbers_backward_compatible_and_round_trips() {
        let legacy_json = json!({
            "active_tab_id": "t1",
            "public_tab_numbers": [1],
            "next_public_tab_number": 2,
            "next_public_pane_number": 47
        });
        let legacy: TuiSpaceMeta = serde_json::from_value(legacy_json).unwrap();
        assert!(legacy.public_pane_numbers.is_empty());
        let reencoded = serde_json::to_value(&legacy).unwrap();
        assert!(
            reencoded.get("public_pane_numbers").is_none(),
            "空 public_pane_numbers 应省略序列化字段"
        );

        let meta = TuiSpaceMeta {
            public_pane_numbers: BTreeMap::from([("t76".into(), 46), ("t9".into(), 52)]),
            next_public_pane_number: 53,
            ..legacy
        };
        let decoded: TuiSpaceMeta =
            serde_json::from_value(serde_json::to_value(&meta).unwrap()).unwrap();
        assert_eq!(decoded, meta);
    }

    #[test]
    fn assign_public_pane_numbers_restores_saved_ids_avoids_collisions_and_is_deterministic() {
        let p_saved = PaneId::alloc();
        let p_dup = PaneId::alloc();
        let p_new_a = PaneId::alloc();
        let p_new_b = PaneId::alloc();

        let panes = HashMap::from([
            (p_saved, PaneState::new(TerminalId::alloc())),
            (p_dup, PaneState::new(TerminalId::alloc())),
            (p_new_a, PaneState::new(TerminalId::alloc())),
            (p_new_b, PaneState::new(TerminalId::alloc())),
        ]);
        let addrs = HashMap::from([
            (p_saved, "t76".to_owned()),
            (p_dup, "t77".to_owned()),
            (p_new_a, "t80".to_owned()),
            (p_new_b, "t81".to_owned()),
        ]);
        // t76 与 t77 异常重复映射为 46，t76 按字典序先恢复 46，t77 必须顺延避撞。
        let saved = BTreeMap::from([("t76".to_owned(), 46), ("t77".to_owned(), 46)]);
        let mut public_pane_numbers = HashMap::new();
        let mut used_pane_numbers = HashSet::new();
        let mut next_public_pane_number = 53;

        assign_public_pane_numbers(
            &panes,
            &addrs,
            Some(&saved),
            &mut public_pane_numbers,
            &mut used_pane_numbers,
            &mut next_public_pane_number,
        );

        assert_eq!(public_pane_numbers[&p_saved], 46);
        assert_eq!(public_pane_numbers[&p_dup], 53);
        assert_eq!(public_pane_numbers[&p_new_a], 54);
        assert_eq!(public_pane_numbers[&p_new_b], 55);
        assert_eq!(next_public_pane_number, 56);
    }
}
