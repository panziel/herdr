//! 基于 herdr-core `doc.get` / `doc.set` 的薄布局文档存储层，以及终端位置与已读标签辅助函数。

use std::collections::BTreeMap;

use serde::de::DeserializeOwned;
use serde::Serialize;

use crate::client::HerdrCoreClient;
use crate::events::SEEN_LABEL_KEY;
use crate::types::CoreError;

pub const DEFAULT_TUI_DOC_NAME: &str = "herdr-tui";
pub const DEFAULT_SHARED_APP_DOC_NAME: &str = "herdr-app";
pub const WHERE_LABEL_KEY: &str = "where";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionedLayout<T> {
    pub value: Option<T>,
    pub version: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveOutcome {
    Saved {
        version: u64,
    },
    Conflict {
        current_version: u64,
        message: String,
    },
}

#[derive(Clone)]
pub struct CoreDocLayoutStore {
    client: HerdrCoreClient,
    doc_name: String,
    machine: Option<String>,
}

impl CoreDocLayoutStore {
    pub fn new(
        client: HerdrCoreClient,
        doc_name: impl Into<String>,
        machine: Option<String>,
    ) -> Self {
        Self {
            client,
            doc_name: doc_name.into(),
            machine,
        }
    }

    pub fn tui_default(client: HerdrCoreClient) -> Self {
        Self::new(client, DEFAULT_TUI_DOC_NAME, None)
    }

    pub fn doc_name(&self) -> &str {
        &self.doc_name
    }

    pub fn machine(&self) -> Option<&str> {
        self.machine.as_deref()
    }

    pub async fn load<T: DeserializeOwned>(&self) -> Result<VersionedLayout<T>, CoreError> {
        let res = self
            .client
            .doc_get(&self.doc_name, self.machine.as_deref())
            .await?;
        let value = if res.value.is_null() {
            None
        } else {
            Some(serde_json::from_value(res.value)?)
        };
        Ok(VersionedLayout {
            value,
            version: res.version,
        })
    }

    pub async fn save<T: Serialize>(
        &self,
        value: &T,
        expected_version: u64,
    ) -> Result<SaveOutcome, CoreError> {
        let json_value = serde_json::to_value(value)?;
        match self
            .client
            .doc_set(
                &self.doc_name,
                &json_value,
                expected_version,
                self.machine.as_deref(),
            )
            .await
        {
            Ok(res) => Ok(SaveOutcome::Saved {
                version: res.version,
            }),
            Err(CoreError::Rpc(rpc)) if rpc.kind.as_deref() == Some("conflict") => {
                let current_version = self
                    .client
                    .doc_get(&self.doc_name, self.machine.as_deref())
                    .await?
                    .version;
                Ok(SaveOutcome::Conflict {
                    current_version,
                    message: rpc.message,
                })
            }
            Err(err) => Err(err),
        }
    }
}

pub fn format_where_label(workspace: &str, tab: &str) -> String {
    let ws = workspace.trim();
    let tb = tab.trim();
    match (ws.is_empty(), tb.is_empty()) {
        (true, true) => String::new(),
        (false, true) => ws.to_owned(),
        (true, false) => tb.to_owned(),
        (false, false) => format!("{ws} / {tb}"),
    }
}

pub fn where_label_map(workspace: &str, tab: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    map.insert(
        WHERE_LABEL_KEY.to_owned(),
        format_where_label(workspace, tab),
    );
    map
}

pub fn seen_label_map(seen_seq: u64) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    map.insert(SEEN_LABEL_KEY.to_owned(), seen_seq.to_string());
    map
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::{encode_frame, FrameKind};
    use serde::Deserialize;
    use serde_json::{json, Value};
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    struct DummyLayout {
        tabs: Vec<String>,
    }

    #[test]
    fn formats_where_and_seen_labels() {
        assert_eq!(format_where_label("herdr", "review"), "herdr / review");
        assert_eq!(format_where_label("herdr", ""), "herdr");
        assert_eq!(format_where_label("", "tab1"), "tab1");
        assert_eq!(
            where_label_map("work", "main").get(WHERE_LABEL_KEY),
            Some(&"work / main".to_owned())
        );
        assert_eq!(
            seen_label_map(12).get(SEEN_LABEL_KEY),
            Some(&"12".to_owned())
        );
    }

    #[tokio::test]
    async fn load_save_and_conflict_flow() {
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

            let mut current_val = Value::Null;
            let mut current_ver = 0u64;
            while let Some(frame) = crate::wire::read_frame(&mut sbr).await.unwrap() {
                let req: Value = serde_json::from_slice(&frame.payload).unwrap();
                let resp = match req["method"].as_str() {
                    Some("doc.get") => json!({
                        "jsonrpc": "2.0",
                        "id": req["id"],
                        "result": { "value": current_val, "version": current_ver }
                    }),
                    Some("doc.set") => {
                        let expected = req["params"]["version"].as_u64().unwrap();
                        if expected != current_ver {
                            json!({
                                "jsonrpc": "2.0",
                                "id": req["id"],
                                "error": {
                                    "code": -32000,
                                    "message": format!("version mismatch: current is {current_ver}"),
                                    "data": { "kind": "conflict" }
                                }
                            })
                        } else {
                            current_val = req["params"]["value"].clone();
                            current_ver += 1;
                            json!({
                                "jsonrpc": "2.0",
                                "id": req["id"],
                                "result": { "version": current_ver }
                            })
                        }
                    }
                    other => panic!("意外的 RPC 方法: {other:?}"),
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
        let store = CoreDocLayoutStore::tui_default(client);

        let empty: VersionedLayout<DummyLayout> = store.load().await.unwrap();
        assert_eq!(empty.value, None);
        assert_eq!(empty.version, 0);

        let v1 = DummyLayout {
            tabs: vec!["one".into()],
        };
        assert_eq!(
            store.save(&v1, 0).await.unwrap(),
            SaveOutcome::Saved { version: 1 }
        );

        match store.save(&v1, 0).await.unwrap() {
            SaveOutcome::Conflict {
                current_version, ..
            } => assert_eq!(current_version, 1),
            other => panic!("期望冲突结果，实际: {other:?}"),
        }

        let loaded: VersionedLayout<DummyLayout> = store.load().await.unwrap();
        assert_eq!(loaded.value, Some(v1));
        assert_eq!(loaded.version, 1);

        drop(store);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn save_propagates_error_when_conflict_refetch_fails() {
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

            let set_frame = crate::wire::read_frame(&mut sbr).await.unwrap().unwrap();
            let set_req: Value = serde_json::from_slice(&set_frame.payload).unwrap();
            let conflict_resp = serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": set_req["id"],
                "error": {
                    "code": -32000,
                    "message": "version mismatch",
                    "data": { "kind": "conflict" }
                }
            }))
            .unwrap();
            sw.write_all(&encode_frame(0, FrameKind::DATA, &conflict_resp).unwrap())
                .await
                .unwrap();
            sw.flush().await.unwrap();

            let get_frame = crate::wire::read_frame(&mut sbr).await.unwrap().unwrap();
            let get_req: Value = serde_json::from_slice(&get_frame.payload).unwrap();
            let get_err = serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": get_req["id"],
                "error": {
                    "code": -32001,
                    "message": "backend unavailable"
                }
            }))
            .unwrap();
            sw.write_all(&encode_frame(0, FrameKind::DATA, &get_err).unwrap())
                .await
                .unwrap();
            sw.flush().await.unwrap();
        });

        let (cr, cw) = tokio::io::split(client_io);
        let client = HerdrCoreClient::connect_io(cr, cw, None, Duration::from_secs(5))
            .await
            .unwrap();
        let store = CoreDocLayoutStore::tui_default(client);
        let err = store
            .save(&DummyLayout { tabs: vec![] }, 0)
            .await
            .unwrap_err();
        assert!(matches!(err, CoreError::Rpc(_)));
        drop(store);
        server.await.unwrap();
    }
}
