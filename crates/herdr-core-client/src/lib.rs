//! herdr-core（`hc`）帧复用客户端与薄布局存储层。

pub mod client;
pub mod events;
pub mod layout_store;
pub mod types;
pub mod wire;

pub use client::{
    resolve_hc_binary, AttachStream, ConnectConfig, EventSubscription, HerdrCoreClient, StreamEvent,
};
pub use events::{DocChange, EventBatch, EventKind, EventLines, SEEN_LABEL_KEY};
pub use layout_store::{
    format_where_label, seen_label_map, where_label_map, CoreDocLayoutStore, SaveOutcome,
    VersionedLayout, DEFAULT_SHARED_APP_DOC_NAME, DEFAULT_TUI_DOC_NAME, WHERE_LABEL_KEY,
};
pub use types::{
    AttachParams, AttachResult, CoreError, CoreInfo, DisplayFacts, DocGetResult, DocSetResult,
    ExecResult, HelloResult, HolderInfo, InitialSize, ListResult, MachineListResult, MachineView,
    PutPieceResult, PutResult, ReadResult, RpcError, RunParams, StatusResult, SubscribeParams,
    SubscribeResult, TerminalForeground, TerminalRecord, TerminalStatus, FEATURE_AUTOMATIC_INPUT,
    FEATURE_PUT_CHUNKS, FEATURE_SIZE_CONTROL, PROTOCOL_GENERATION,
};
pub use wire::{FrameKind, RawFrame, SizeControl, WireError};
