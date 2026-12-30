//! herdr-core 事件流纯状态机：跨帧 JSONL 拼接、seq 去重、missed 重同步与 herdr.seen 水位提取。

use std::collections::HashMap;

use serde_json::Value;
use tracing::warn;

use crate::types::{TerminalForeground, TerminalRecord, TerminalStatus};

pub const SEEN_LABEL_KEY: &str = "herdr.seen";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocChange {
    pub name: String,
    pub version: Option<u64>,
    pub machine: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum EventKind {
    Created {
        address: String,
    },
    Updated {
        address: String,
    },
    Status {
        address: String,
    },
    Restarted {
        address: String,
    },
    Finished {
        address: String,
        exit_code: Option<i32>,
        reason: Option<String>,
    },
    Removed {
        address: String,
    },
    Doc(DocChange),
    Heartbeat,
    Other {
        kind: String,
        address: Option<String>,
    },
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct EventBatch {
    pub resynced: bool,
    pub docs_changed: bool,
    pub terminals_changed: bool,
    pub doc_changes: Vec<DocChange>,
    pub events: Vec<EventKind>,
}

#[derive(Debug, Default)]
pub struct EventLines {
    pending: Vec<u8>,
    seq: u64,
    terminals: Vec<TerminalRecord>,
    seen: HashMap<String, u64>,
    resynced: bool,
}

impl EventLines {
    pub fn from_snapshot(seq: u64, terminals: Vec<TerminalRecord>) -> Self {
        Self {
            pending: Vec::new(),
            seq,
            terminals,
            seen: HashMap::new(),
            resynced: true,
        }
    }

    pub fn seq(&self) -> u64 {
        self.seq
    }

    pub fn terminals(&self) -> &[TerminalRecord] {
        &self.terminals
    }

    pub fn live_terminals(&self) -> Vec<&TerminalRecord> {
        self.terminals.iter().filter(|t| t.is_live()).collect()
    }

    pub fn get(&self, address: &str) -> Option<&TerminalRecord> {
        self.terminals.iter().find(|t| t.address == address)
    }

    /// 返回自上次调用以来观测到的每个终端最高 `herdr.seen` 值，以及是否发生了快照重置。
    pub fn take_seen_updates(&mut self) -> (HashMap<String, u64>, bool) {
        (
            std::mem::take(&mut self.seen),
            std::mem::take(&mut self.resynced),
        )
    }

    pub fn push_bytes(&mut self, bytes: &[u8]) -> EventBatch {
        self.pending.extend_from_slice(bytes);
        let mut consumed = 0;
        let mut lines = Vec::new();
        for (idx, byte) in self.pending.iter().enumerate() {
            if *byte == b'\n' {
                lines.push(self.pending[consumed..idx].to_vec());
                consumed = idx + 1;
            }
        }
        self.pending.drain(..consumed);

        let mut batch = EventBatch::default();
        for line in lines {
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            let parsed: Value = match serde_json::from_slice(&line) {
                Ok(value) => value,
                Err(err) => {
                    warn!(error = %err, "忽略无法解析的 herdr-core 事件行");
                    continue;
                }
            };
            self.apply_message(&parsed, &mut batch);
        }
        batch
    }

    fn apply_message(&mut self, message: &Value, batch: &mut EventBatch) {
        let params = message.get("params").unwrap_or(&Value::Null);
        match message.get("method").and_then(Value::as_str) {
            Some("missed") => {
                if let Some(seq) = params.get("seq").and_then(Value::as_u64) {
                    self.seq = seq;
                }
                let terminals = params
                    .get("terminals")
                    .and_then(|v| serde_json::from_value::<Vec<TerminalRecord>>(v.clone()).ok())
                    .unwrap_or_default();
                self.terminals = terminals;
                self.resynced = true;
                // 丢弃同批中先于 missed 入队的旧事件，避免 Resynced 后重放过期状态。
                batch.events.clear();
                batch.doc_changes.clear();
                batch.resynced = true;
                batch.docs_changed = true;
                batch.terminals_changed = true;
            }
            Some("event") => {
                let incoming_seq = params.get("seq").and_then(Value::as_u64);
                if let Some(seq) = incoming_seq {
                    if seq <= self.seq {
                        return;
                    }
                    self.seq = seq;
                }
                self.apply_event(params, batch);
            }
            _ => {}
        }
    }

    fn apply_event(&mut self, params: &Value, batch: &mut EventBatch) {
        let event_type = params
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let data = params.get("data").unwrap_or(&Value::Null);
        let address = params
            .get("terminal")
            .and_then(Value::as_str)
            .or_else(|| data.get("address").and_then(Value::as_str))
            .map(str::to_owned);

        match event_type {
            "heartbeat" => {
                batch.events.push(EventKind::Heartbeat);
            }
            "doc" => {
                let name = data
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let version = data.get("version").and_then(Value::as_u64);
                let machine = params
                    .get("machine")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let change = DocChange {
                    name,
                    version,
                    machine,
                };
                batch.docs_changed = true;
                batch.doc_changes.push(change.clone());
                batch.events.push(EventKind::Doc(change));
            }
            "created" => {
                if let Some(record) = parse_record(data, address.as_deref()) {
                    let addr = record.address.clone();
                    self.note_seen(&addr, &record.labels);
                    self.upsert(record);
                    batch.terminals_changed = true;
                    batch.events.push(EventKind::Created { address: addr });
                }
            }
            "removed" => {
                if let Some(addr) = address {
                    self.terminals.retain(|t| t.address != addr);
                    batch.terminals_changed = true;
                    batch.events.push(EventKind::Removed { address: addr });
                }
            }
            "updated" | "status" | "turn" | "title" | "labels" | "size" | "keep" | "foreground"
            | "lost" | "restarted" | "finished" => {
                let Some(addr) = address else {
                    return;
                };
                let changed = self.apply_terminal_update(event_type, &addr, data);
                batch.terminals_changed |= changed;
                let event = match event_type {
                    "status" => EventKind::Status { address: addr },
                    "restarted" => EventKind::Restarted { address: addr },
                    "finished" => {
                        let rec = self.terminals.iter().find(|t| t.address == addr);
                        let exit_code = rec.and_then(|r| r.exit_code).or_else(|| {
                            data.get("exit_code")
                                .and_then(Value::as_i64)
                                .map(|v| v as i32)
                        });
                        let reason = rec.and_then(|r| r.reason.clone()).or_else(|| {
                            data.get("reason")
                                .and_then(Value::as_str)
                                .map(str::to_owned)
                        });
                        EventKind::Finished {
                            address: addr,
                            exit_code,
                            reason,
                        }
                    }
                    "updated" | "turn" | "title" | "labels" | "size" | "keep" | "foreground"
                    | "lost" => EventKind::Updated { address: addr },
                    other => EventKind::Other {
                        kind: other.to_owned(),
                        address: Some(addr),
                    },
                };
                batch.events.push(event);
            }
            other => {
                batch.events.push(EventKind::Other {
                    kind: other.to_owned(),
                    address,
                });
            }
        }
    }

    fn apply_terminal_update(&mut self, event_type: &str, address: &str, data: &Value) -> bool {
        if let Some(obj) = data.as_object() {
            let labels_obj = obj
                .get("labels")
                .and_then(Value::as_object)
                .or_else(|| (event_type == "labels").then_some(obj));
            if let Some(labels) = labels_obj {
                if let Some(seen) = labels
                    .get(SEEN_LABEL_KEY)
                    .and_then(Value::as_str)
                    .and_then(|s| s.parse::<u64>().ok())
                {
                    let high = self.seen.entry(address.to_owned()).or_default();
                    *high = (*high).max(seen);
                }
            }
        }

        // 仅在生命周期类事件且包含完整快照特征字段时直接替换整条记录，避免增量事件抹掉既有字段。
        let looks_like_full_snapshot =
            matches!(event_type, "created" | "updated" | "restarted" | "finished")
                && (event_type == "created"
                    || (data.get("address").is_some()
                        && data.get("state").is_some()
                        && (data.get("created_ms").is_some()
                            || data.get("argv").is_some()
                            || data.get("cwd").is_some())));
        if looks_like_full_snapshot {
            if let Some(record) = parse_record(data, Some(address)) {
                self.upsert(record);
                return true;
            }
        }

        let Some(existing) = self.terminals.iter_mut().find(|t| t.address == address) else {
            return false;
        };

        if event_type == "status" && data.is_null() {
            existing.status = None;
            return true;
        }

        if event_type == "foreground" {
            if data.is_null() {
                existing.foreground = None;
                return true;
            }
            if let Ok(parsed) = serde_json::from_value::<TerminalForeground>(data.clone()) {
                existing.foreground = Some(parsed);
                return true;
            }
            return false;
        }

        let Some(obj) = data.as_object() else {
            return false;
        };

        if event_type == "restarted" {
            existing.exit_code = None;
            existing.signal = None;
            existing.reason = None;
            existing.finished_ms = None;
        }

        // 仅生命周期类事件允许更新终端 state（"live"/"finished"）；
        // status / turn 等事件的 data.state 表示 Agent 状态（如 "done"/"idle"），不能覆写终端存活状态。
        if matches!(event_type, "updated" | "finished" | "restarted" | "lost") {
            if let Some(state) = obj.get("state").and_then(Value::as_str) {
                existing.state = state.to_owned();
            } else if event_type == "finished" {
                existing.state = "finished".to_owned();
            } else if event_type == "restarted" {
                existing.state = "live".to_owned();
            }
        }

        if let Some(name) = obj.get("name") {
            existing.name = name.as_str().map(str::to_owned);
        }
        if event_type != "status" {
            if let Some(title) = obj.get("title").and_then(Value::as_str) {
                existing.title = title.to_owned();
            }
        }
        if let Some(labels) = obj.get("labels") {
            if let Ok(parsed) =
                serde_json::from_value::<std::collections::BTreeMap<String, String>>(labels.clone())
            {
                existing.labels = parsed;
            }
        } else if event_type == "labels" {
            if let Ok(parsed) =
                serde_json::from_value::<std::collections::BTreeMap<String, String>>(data.clone())
            {
                existing.labels = parsed;
            }
        }
        if let Some(status) = obj.get("status") {
            if status.is_null() {
                existing.status = None;
            } else if let Ok(parsed) = serde_json::from_value::<TerminalStatus>(status.clone()) {
                existing.status = Some(parsed);
            }
        } else if event_type == "status" {
            if obj.get("state").is_some_and(Value::is_null) {
                if let Some(id) = obj.get("id").and_then(Value::as_str) {
                    existing.records.remove(id);
                } else {
                    existing.status = None;
                }
            } else if obj.get("state").is_some() {
                if let Ok(parsed) = serde_json::from_value::<TerminalStatus>(data.clone()) {
                    if let Some(id) = obj.get("id").and_then(Value::as_str) {
                        existing.records.insert(id.to_owned(), parsed);
                    } else {
                        existing.status = Some(parsed);
                    }
                }
            }
        }
        if let Some(records) = obj.get("records") {
            if let Ok(parsed) = serde_json::from_value::<
                std::collections::BTreeMap<String, TerminalStatus>,
            >(records.clone())
            {
                existing.records = parsed;
            }
        }
        if let Some(cols) = obj
            .get("cols")
            .and_then(Value::as_u64)
            .and_then(|v| u16::try_from(v).ok())
        {
            existing.cols = cols;
        }
        if let Some(rows) = obj
            .get("rows")
            .and_then(Value::as_u64)
            .and_then(|v| u16::try_from(v).ok())
        {
            existing.rows = rows;
        }
        if let Some(turn) = obj.get("turn").and_then(Value::as_u64) {
            existing.turn = turn;
        }
        if let Some(status_ms) = obj.get("status_ms") {
            existing.status_ms = status_ms.as_u64();
        }
        if let Some(exit_code) = obj.get("exit_code") {
            existing.exit_code = exit_code.as_i64().map(|v| v as i32);
        }
        if let Some(signal) = obj.get("signal") {
            existing.signal = signal.as_i64().map(|v| v as i32);
        }
        if let Some(reason) = obj.get("reason") {
            existing.reason = reason.as_str().map(str::to_owned);
        }
        if let Some(finished_ms) = obj.get("finished_ms") {
            existing.finished_ms = finished_ms.as_u64();
        }
        if let Some(keep) = obj.get("keep").and_then(Value::as_bool) {
            existing.keep = keep;
        }
        if let Some(pid) = obj.get("pid") {
            existing.pid = pid.as_u64().map(|v| v as u32);
        }
        if let Some(last_cwd) = obj.get("last_cwd") {
            existing.last_cwd = last_cwd.as_str().map(str::to_owned);
        }
        if let Some(fg) = obj.get("foreground") {
            if fg.is_null() {
                existing.foreground = None;
            } else if let Ok(parsed) = serde_json::from_value(fg.clone()) {
                existing.foreground = Some(parsed);
            }
        }
        if let Some(reported) = obj.get("reported").and_then(Value::as_bool) {
            existing.reported = reported;
        }

        true
    }

    fn note_seen(&mut self, address: &str, labels: &std::collections::BTreeMap<String, String>) {
        if let Some(seen) = labels
            .get(SEEN_LABEL_KEY)
            .and_then(|s| s.parse::<u64>().ok())
        {
            let high = self.seen.entry(address.to_owned()).or_default();
            *high = (*high).max(seen);
        }
    }

    fn upsert(&mut self, record: TerminalRecord) {
        if let Some(slot) = self
            .terminals
            .iter_mut()
            .find(|t| t.address == record.address)
        {
            *slot = record;
        } else {
            self.terminals.push(record);
        }
    }
}

fn parse_record(data: &Value, fallback_address: Option<&str>) -> Option<TerminalRecord> {
    let mut record = serde_json::from_value::<TerminalRecord>(data.clone()).ok()?;
    if record.address.is_empty() {
        record.address = fallback_address?.to_owned();
    }
    Some(record)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_split_json_lines_and_stale_seq() {
        let mut lines = EventLines::from_snapshot(
            10,
            vec![TerminalRecord {
                address: "t1".into(),
                state: "live".into(),
                ..Default::default()
            }],
        );
        let (_, resynced) = lines.take_seen_updates();
        assert!(resynced);

        let line1 = br#"{"jsonrpc":"2.0","method":"event","params":{"seq":9,"type":"removed","terminal":"t1"}}"#;
        let line2 = br#"{"jsonrpc":"2.0","method":"event","params":{"seq":11,"type":"status","terminal":"t1","data":{"status":{"state":"working","app":"claude"},"turn":2}}}"#;
        let mut combined = Vec::new();
        combined.extend_from_slice(line1);
        combined.push(b'\n');
        combined.extend_from_slice(&line2[..30]);

        let batch1 = lines.push_bytes(&combined);
        assert!(!batch1.terminals_changed);
        assert_eq!(lines.seq(), 10);
        assert!(lines.get("t1").is_some());

        let batch2 = lines.push_bytes(&[&line2[30..], b"\n"].concat());
        assert!(batch2.terminals_changed);
        assert_eq!(lines.seq(), 11);
        let t1 = lines.get("t1").unwrap();
        assert_eq!(t1.turn, 2);
        assert_eq!(t1.active_status().unwrap().state, "working");
    }

    #[test]
    fn handles_created_seen_high_water_doc_and_missed() {
        let mut lines = EventLines::from_snapshot(1, vec![]);
        let _ = lines.take_seen_updates();

        let events = concat!(
            r#"{"jsonrpc":"2.0","method":"event","params":{"seq":2,"type":"created","terminal":"t2","data":{"address":"t2","state":"live","labels":{"herdr.seen":"5"}}}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","method":"event","params":{"seq":3,"type":"updated","terminal":"t2","data":{"labels":{"herdr.seen":"3"}}}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","method":"event","params":{"seq":4,"type":"doc","machine":"box","data":{"name":"herdr-tui","version":9}}}"#,
            "\n"
        );
        let batch = lines.push_bytes(events.as_bytes());
        assert!(batch.terminals_changed);
        assert!(batch.docs_changed);
        assert_eq!(
            batch.doc_changes,
            vec![DocChange {
                name: "herdr-tui".into(),
                version: Some(9),
                machine: Some("box".into()),
            }]
        );
        let (seen, resynced) = lines.take_seen_updates();
        assert!(!resynced);
        assert_eq!(seen.get("t2"), Some(&5));

        let missed = br#"{"jsonrpc":"2.0","method":"missed","params":{"seq":42,"terminals":[{"address":"t9","state":"live"}]}}"#;
        let batch = lines.push_bytes(&[&missed[..], b"\n"].concat());
        assert!(batch.resynced);
        assert!(batch.docs_changed);
        assert_eq!(lines.seq(), 42);
        assert!(lines.get("t2").is_none());
        assert!(lines.get("t9").is_some());
    }

    #[test]
    fn handles_hc_0_1_23_wire_event_types() {
        let mut lines = EventLines::from_snapshot(0, vec![]);
        let _ = lines.take_seen_updates();

        let events = concat!(
            r#"{"jsonrpc":"2.0","method":"event","params":{"seq":1,"terminal":"t1","type":"created","data":{"address":"t1","state":"live","cols":80,"rows":24,"labels":{}}}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","method":"event","params":{"seq":2,"terminal":"t1","type":"title","data":{"title":"mytitle"}}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","method":"event","params":{"seq":3,"terminal":"t1","type":"keep","data":{"keep":true}}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","method":"event","params":{"seq":4,"terminal":"t1","type":"labels","data":{"labels":{"herdr.seen":"9","where":"ws/t1"}}}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","method":"event","params":{"seq":5,"terminal":"t1","type":"foreground","data":{"argv":["sh"],"cwd":"/tmp","name":"sh","pid":42}}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","method":"event","params":{"seq":6,"terminal":"t1","type":"size","data":{"cols":120,"rows":36}}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","method":"event","params":{"seq":7,"terminal":"t1","type":"turn","data":{"turn":3}}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","method":"event","params":{"seq":8,"terminal":"t1","type":"status","data":{"state":"working","app":"claude"}}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","method":"event","params":{"seq":9,"terminal":"t1","type":"lost","data":{"reason":"holder_lost"}}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","method":"event","params":{"seq":10,"terminal":"t1","type":"finished","data":{"exit_code":null,"finished_ms":99,"reason":"killed","signal":1}}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","method":"event","params":{"seq":11,"terminal":"t1","type":"doc","data":{"name":"herdr-tui","version":2}}}"#,
            "\n"
        );
        let batch = lines.push_bytes(events.as_bytes());
        assert!(batch.terminals_changed);
        assert!(batch.docs_changed);
        assert!(
            !batch
                .events
                .iter()
                .any(|ev| matches!(ev, EventKind::Other { .. })),
            "不应出现未识别的 Other 事件: {:?}",
            batch.events
        );

        let t1 = lines.get("t1").unwrap();
        assert_eq!(t1.title, "mytitle");
        assert!(t1.keep);
        assert_eq!(t1.labels.get("where").map(String::as_str), Some("ws/t1"));
        assert_eq!(t1.labels.get("herdr.seen").map(String::as_str), Some("9"));
        assert_eq!(t1.foreground.as_ref().unwrap().cwd, "/tmp");
        assert_eq!(t1.foreground.as_ref().unwrap().pid, Some(42));
        assert_eq!(t1.cols, 120);
        assert_eq!(t1.rows, 36);
        assert_eq!(t1.turn, 3);
        assert_eq!(t1.active_status().unwrap().state, "working");
        assert_eq!(t1.state, "finished");
        assert_eq!(t1.reason.as_deref(), Some("killed"));
        assert_eq!(t1.signal, Some(1));

        let (seen, _) = lines.take_seen_updates();
        assert_eq!(seen.get("t1"), Some(&9));

        let rm = br#"{"jsonrpc":"2.0","method":"event","params":{"seq":12,"terminal":"t1","type":"removed","data":{}}}"#;
        lines.push_bytes(&[&rm[..], b"\n"].concat());
        assert!(lines.get("t1").is_none());
    }

    #[test]
    fn preserves_finished_exit_info_when_removed_in_same_batch() {
        let mut lines = EventLines::from_snapshot(
            0,
            vec![TerminalRecord {
                address: "t1".into(),
                state: "live".into(),
                title: "keep-me".into(),
                ..Default::default()
            }],
        );
        let _ = lines.take_seen_updates();

        let batch_raw = concat!(
            r#"{"jsonrpc":"2.0","method":"event","params":{"seq":1,"terminal":"t1","type":"finished","data":{"address":"t1","state":"finished","exit_code":7,"reason":"exited"}}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","method":"event","params":{"seq":2,"terminal":"t1","type":"removed","data":{}}}"#,
            "\n"
        );
        let batch = lines.push_bytes(batch_raw.as_bytes());
        assert!(lines.get("t1").is_none());
        assert!(batch.events.iter().any(|ev| matches!(
            ev,
            EventKind::Finished {
                address,
                exit_code: Some(7),
                reason: Some(reason),
            } if address == "t1" && reason == "exited"
        )));
    }

    #[test]
    fn missed_clears_earlier_events_in_same_batch() {
        let mut lines = EventLines::from_snapshot(
            0,
            vec![TerminalRecord {
                address: "t1".into(),
                state: "live".into(),
                ..Default::default()
            }],
        );
        let _ = lines.take_seen_updates();

        let batch_raw = concat!(
            r#"{"jsonrpc":"2.0","method":"event","params":{"seq":1,"terminal":"t1","type":"removed","data":{}}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","method":"event","params":{"seq":2,"type":"doc","data":{"name":"old","version":1}}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","method":"missed","params":{"seq":10,"terminals":[{"address":"t1","state":"live"}]}}"#,
            "\n"
        );
        let batch = lines.push_bytes(batch_raw.as_bytes());
        assert!(batch.resynced);
        assert!(batch.events.is_empty());
        assert!(batch.doc_changes.is_empty());
        assert!(lines.get("t1").is_some());
    }

    #[test]
    fn status_clear_and_restarted_reset_exit_fields() {
        let mut lines = EventLines::from_snapshot(
            0,
            vec![TerminalRecord {
                address: "t1".into(),
                state: "live".into(),
                title: "shell".into(),
                status: Some(TerminalStatus {
                    state: "working".into(),
                    ..Default::default()
                }),
                ..Default::default()
            }],
        );
        let _ = lines.take_seen_updates();

        // status 带 address 与 state 时不得覆盖 record.state 或清空 title。
        let status_ev = concat!(
            r#"{"jsonrpc":"2.0","method":"event","params":{"seq":1,"terminal":"t1","type":"status","data":{"address":"t1","state":"blocked"}}}"#,
            "\n"
        );
        lines.push_bytes(status_ev.as_bytes());
        let t1 = lines.get("t1").unwrap();
        assert_eq!(t1.state, "live");
        assert_eq!(t1.title, "shell");
        assert_eq!(t1.active_status().unwrap().state, "blocked");

        // status null 应清空 status。
        let clear_ev = concat!(
            r#"{"jsonrpc":"2.0","method":"event","params":{"seq":2,"terminal":"t1","type":"status","data":null}}"#,
            "\n"
        );
        lines.push_bytes(clear_ev.as_bytes());
        assert!(lines.get("t1").unwrap().status.is_none());

        // finished 后 restarted 应清空退出码、信号、原因与结束时间。
        let fin_and_restart = concat!(
            r#"{"jsonrpc":"2.0","method":"event","params":{"seq":3,"terminal":"t1","type":"finished","data":{"exit_code":1,"signal":9,"reason":"killed","finished_ms":123}}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","method":"event","params":{"seq":4,"terminal":"t1","type":"restarted","data":{}}}"#,
            "\n"
        );
        lines.push_bytes(fin_and_restart.as_bytes());
        let t1 = lines.get("t1").unwrap();
        assert_eq!(t1.state, "live");
        assert_eq!(t1.exit_code, None);
        assert_eq!(t1.signal, None);
        assert_eq!(t1.reason, None);
        assert_eq!(t1.finished_ms, None);
    }

    #[test]
    fn turn_and_status_events_never_clobber_terminal_live_state() {
        let mut lines = EventLines::from_snapshot(
            0,
            vec![TerminalRecord {
                address: "t82".into(),
                state: "live".into(),
                name: Some("worker".into()),
                title: "codex".into(),
                pid: Some(100),
                ..Default::default()
            }],
        );
        let _ = lines.take_seen_updates();

        // hc 0.1.23 的 turn 事件会在 data 中携带 Agent 轮次状态（如 "done"），不能覆盖终端的 "live" 生命周期状态。
        let events = concat!(
            r#"{"jsonrpc":"2.0","method":"event","params":{"seq":1,"terminal":"t82","type":"status","data":{"records":{},"reported":true,"status":{"app":"codex","state":"done","title":"agent-title"},"status_ms":1000}}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","method":"event","params":{"seq":2,"terminal":"t82","type":"turn","data":{"state":"done","turn":32}}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","method":"event","params":{"seq":3,"terminal":"t82","type":"status","data":{"state":"idle","title":"flat-status-title"}}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","method":"event","params":{"seq":4,"terminal":"t82","type":"foreground","data":{"name":"child","pid":"bad-type"}}}"#,
            "\n"
        );
        let batch = lines.push_bytes(events.as_bytes());
        assert!(batch.terminals_changed);

        let rec = lines.get("t82").unwrap();
        assert!(
            rec.is_live(),
            "turn/status 事件后终端仍应为 live，实际: {}",
            rec.state
        );
        assert_eq!(rec.state, "live");
        assert_eq!(rec.turn, 32);
        assert_eq!(rec.title, "codex");
        assert_eq!(rec.name.as_deref(), Some("worker"));
        assert_eq!(rec.pid, Some(100));
    }
}
