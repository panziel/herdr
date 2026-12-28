//! herdr-core JSON-RPC generation 1 边界数据类型。

use std::collections::BTreeMap;
use std::fmt;
use std::io;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::wire::WireError;

pub const PROTOCOL_GENERATION: u32 = 1;
pub const FEATURE_AUTOMATIC_INPUT: &str = "automatic_input";
pub const FEATURE_SIZE_CONTROL: &str = "size_control";
pub const FEATURE_PUT_CHUNKS: &str = "put_chunks";

#[derive(Debug)]
pub enum CoreError {
    Io(io::Error),
    Wire(WireError),
    Json(serde_json::Error),
    Rpc(RpcError),
    Timeout { method: String },
    Disconnected,
    Protocol(String),
}

impl CoreError {
    pub fn rpc_kind(&self) -> Option<&str> {
        match self {
            Self::Rpc(err) => err.kind.as_deref(),
            _ => None,
        }
    }
}

impl fmt::Display for CoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "herdr-core IO 错误: {err}"),
            Self::Wire(err) => write!(f, "herdr-core 帧协议错误: {err}"),
            Self::Json(err) => write!(f, "herdr-core JSON 编解码错误: {err}"),
            Self::Rpc(err) => write!(f, "{err}"),
            Self::Timeout { method } => write!(f, "herdr-core 调用超时: {method}"),
            Self::Disconnected => write!(f, "herdr-core 连接已断开"),
            Self::Protocol(msg) => write!(f, "herdr-core 协议异常: {msg}"),
        }
    }
}

impl std::error::Error for CoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Wire(err) => Some(err),
            Self::Json(err) => Some(err),
            Self::Rpc(err) => Some(err),
            Self::Timeout { .. } | Self::Disconnected | Self::Protocol(_) => None,
        }
    }
}

impl From<io::Error> for CoreError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<WireError> for CoreError {
    fn from(err: WireError) -> Self {
        Self::Wire(err)
    }
}

impl From<serde_json::Error> for CoreError {
    fn from(err: serde_json::Error) -> Self {
        Self::Json(err)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    pub kind: Option<String>,
    pub hint: Option<String>,
    pub data: Option<Value>,
}

impl RpcError {
    pub(crate) fn from_json(value: &Value) -> Self {
        let code = value.get("code").and_then(Value::as_i64).unwrap_or(-32000);
        let message = value
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown rpc error")
            .to_owned();
        let data = value.get("data").cloned();
        let kind = data
            .as_ref()
            .and_then(|d| d.get("kind"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let hint = data
            .as_ref()
            .and_then(|d| d.get("hint"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        Self {
            code,
            message,
            kind,
            hint,
            data,
        }
    }
}

impl fmt::Display for RpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (&self.kind, &self.hint) {
            (Some(kind), Some(hint)) => {
                write!(f, "herdr-core RPC 错误 [{kind}]: {} ({hint})", self.message)
            }
            (Some(kind), None) => write!(f, "herdr-core RPC 错误 [{kind}]: {}", self.message),
            (None, _) => write!(f, "herdr-core RPC 错误 ({}): {}", self.code, self.message),
        }
    }
}

impl std::error::Error for RpcError {}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoreInfo {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelloResult {
    pub generation: u32,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub core: CoreInfo,
    pub framed: bool,
    #[serde(default)]
    pub methods: Vec<String>,
    #[serde(default)]
    pub features: Vec<String>,
}

impl HelloResult {
    pub fn supports_feature(&self, feature: &str) -> bool {
        self.features.iter().any(|item| item == feature)
    }

    pub fn supports_automatic_input(&self) -> bool {
        self.supports_feature(FEATURE_AUTOMATIC_INPUT)
    }

    pub fn supports_size_control(&self) -> bool {
        self.supports_feature(FEATURE_SIZE_CONTROL)
    }

    pub fn supports_put_chunks(&self) -> bool {
        self.supports_feature(FEATURE_PUT_CHUNKS)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HolderInfo {
    #[serde(default)]
    pub pid: u32,
    #[serde(default)]
    pub instance: String,
    #[serde(default)]
    pub current: bool,
    #[serde(default)]
    pub terminals: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusResult {
    #[serde(default)]
    pub core: CoreInfo,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub pid: u32,
    #[serde(default)]
    pub uptime_ms: u64,
    #[serde(default)]
    pub holder: Option<HolderInfo>,
    #[serde(default)]
    pub holders: Vec<HolderInfo>,
    #[serde(default)]
    pub live: usize,
    #[serde(default)]
    pub finished: usize,
    #[serde(default)]
    pub installed_by: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayFacts {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fg: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bg: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cell: Option<[u32; 2]>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalStatus {
    #[serde(default)]
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<u8>,
    #[serde(default)]
    pub app: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub msg: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalForeground {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub pid: Option<i32>,
    #[serde(default)]
    pub argv: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalRecord {
    #[serde(default)]
    pub address: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    pub argv: Vec<String>,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub keep: bool,
    #[serde(default)]
    pub last_cwd: Option<String>,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub signal: Option<i32>,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub created_ms: u64,
    #[serde(default)]
    pub finished_ms: Option<u64>,
    #[serde(default)]
    pub cols: u16,
    #[serde(default)]
    pub rows: u16,
    #[serde(default)]
    pub status: Option<TerminalStatus>,
    #[serde(default)]
    pub status_ms: Option<u64>,
    #[serde(default)]
    pub records: BTreeMap<String, TerminalStatus>,
    #[serde(default)]
    pub turn: u64,
    #[serde(default)]
    pub reported: bool,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub parent: Option<String>,
    #[serde(default)]
    pub template: Option<String>,
    #[serde(default)]
    pub foreground: Option<TerminalForeground>,
}

impl TerminalRecord {
    pub fn is_live(&self) -> bool {
        self.state == "live"
    }

    pub fn active_status(&self) -> Option<&TerminalStatus> {
        self.status
            .as_ref()
            .or_else(|| self.records.values().find(|s| s.state == "blocked"))
    }

    pub fn effective_cwd(&self) -> &str {
        if let Some(fg) = &self.foreground {
            if !fg.cwd.is_empty() {
                return &fg.cwd;
            }
        }
        if let Some(last) = &self.last_cwd {
            if !last.is_empty() {
                return last;
            }
        }
        &self.cwd
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitialSize {
    pub cols: u16,
    pub rows: u16,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RunParams {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub argv: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<InitialSize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<DisplayFacts>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub no_parent: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outlive_parent: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rm: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub no_notify: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttachParams {
    pub terminal: String,
    pub cols: u16,
    pub rows: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observe: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<DisplayFacts>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resize_notifications: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_control: Option<bool>,
}

impl AttachParams {
    pub fn new(terminal: impl Into<String>, cols: u16, rows: u16) -> Self {
        Self {
            terminal: terminal.into(),
            cols,
            rows,
            history: None,
            observe: None,
            display: None,
            resize_notifications: None,
            size_control: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachResult {
    pub channel: u32,
    #[serde(default)]
    pub automatic_input: bool,
    #[serde(default)]
    pub resize_notifications: bool,
    #[serde(default)]
    pub size_control: bool,
    pub terminal: TerminalRecord,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SubscribeParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub children_of: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub docs: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubscribeResult {
    #[serde(default)]
    pub channel: Option<u32>,
    #[serde(default)]
    pub seq: u64,
    #[serde(default)]
    pub terminals: Vec<TerminalRecord>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DocGetResult {
    #[serde(default)]
    pub value: Value,
    #[serde(default)]
    pub version: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocSetResult {
    #[serde(default)]
    pub version: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MachineView {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub session: Option<String>,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub target: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub temporary: bool,
    #[serde(default)]
    pub since_ms: Option<u64>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl MachineView {
    pub fn is_connected(&self) -> bool {
        self.state == "connected"
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListResult {
    #[serde(default)]
    pub terminals: Vec<TerminalRecord>,
    #[serde(default)]
    pub hidden_finished: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MachineListResult {
    #[serde(default)]
    pub machines: Vec<MachineView>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadResult {
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub complete: bool,
    #[serde(default)]
    pub how: String,
    #[serde(default)]
    pub why: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PutResult {
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub bytes: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PutPieceResult {
    #[serde(default)]
    pub bytes: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecResult {
    #[serde(default, alias = "exit_code")]
    pub code: Option<i32>,
    #[serde(default)]
    pub signal: Option<i32>,
    /// base64 编码的标准输出（最多 8 MB）。
    #[serde(default)]
    pub stdout: String,
    /// base64 编码的标准错误（最多 1 MB）。
    #[serde(default)]
    pub stderr: String,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub timed_out: bool,
    #[serde(default)]
    pub ms: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_status_prefers_root_and_falls_back_to_blocked_child() {
        let mut record = TerminalRecord::default();
        assert!(record.active_status().is_none());

        record.records.insert(
            "trust".into(),
            TerminalStatus {
                state: "blocked".into(),
                kind: Some("permission".into()),
                ..Default::default()
            },
        );
        assert_eq!(
            record.active_status().map(|s| s.state.as_str()),
            Some("blocked")
        );

        record.status = Some(TerminalStatus {
            state: "working".into(),
            ..Default::default()
        });
        assert_eq!(
            record.active_status().map(|s| s.state.as_str()),
            Some("working")
        );
    }

    #[test]
    fn effective_cwd_prefers_foreground_then_last_then_launch() {
        let mut record = TerminalRecord {
            cwd: "/launch".into(),
            ..Default::default()
        };
        assert_eq!(record.effective_cwd(), "/launch");
        record.last_cwd = Some("/last".into());
        assert_eq!(record.effective_cwd(), "/last");
        record.foreground = Some(TerminalForeground {
            cwd: "/fg".into(),
            ..Default::default()
        });
        assert_eq!(record.effective_cwd(), "/fg");
    }

    #[test]
    fn attach_params_omits_optional_size_control_when_unset() {
        let params = AttachParams::new("t1", 80, 24);
        let value = serde_json::to_value(params).unwrap();
        assert!(value.get("size_control").is_none());
        assert!(value.get("history").is_none());
    }

    #[test]
    fn deserializes_hc_schema_exec_read_and_machine_views() {
        let exec: ExecResult = serde_json::from_value(serde_json::json!({
            "code": 7,
            "signal": null,
            "stdout": "aGVsbG8K",
            "stderr": "",
            "truncated": true,
            "timed_out": false,
            "ms": 42
        }))
        .unwrap();
        assert_eq!(exec.code, Some(7));
        assert_eq!(exec.signal, None);
        assert_eq!(exec.stdout, "aGVsbG8K");
        assert!(exec.truncated);
        assert!(!exec.timed_out);
        assert_eq!(exec.ms, 42);

        let read: ReadResult = serde_json::from_value(serde_json::json!({
            "text": "screen",
            "complete": false,
            "how": "screen",
            "why": "working"
        }))
        .unwrap();
        assert_eq!(read.text, "screen");
        assert!(!read.complete);
        assert_eq!(read.how, "screen");
        assert_eq!(read.why.as_deref(), Some("working"));

        let machine: MachineView = serde_json::from_value(serde_json::json!({
            "name": "rohan",
            "id": "m1",
            "host": "rohan.local",
            "session": null,
            "state": "connected",
            "target": "user@rohan",
            "version": "0.1.23",
            "temporary": true,
            "since_ms": 1234
        }))
        .unwrap();
        assert!(machine.is_connected());
        assert_eq!(machine.state, "connected");
        assert_eq!(machine.target, "user@rohan");
        assert_eq!(machine.version, "0.1.23");
        assert!(machine.temporary);
        assert_eq!(machine.since_ms, Some(1234));

        let offline: MachineView = serde_json::from_value(serde_json::json!({
            "name": "box",
            "state": "unreachable"
        }))
        .unwrap();
        assert!(!offline.is_connected());
    }
}
