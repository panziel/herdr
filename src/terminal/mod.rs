mod core_backend;
mod history_read;
mod id;
mod runtime;
mod runtime_registry;
pub mod state;
mod title;

pub(crate) use core_backend::{
    active_herdr_core_backend, active_host_cell_size, build_run_params, current_target_machine,
    herdr_core_address_machine, install_herdr_core_backend, with_target_machine, HerdrCoreBackend,
    HERDR_TUI_SOCKET_ENV, REMOTE_TERMINAL_BADGE,
};
pub(crate) use history_read::{merge_scrolled_up, snapshot_text, ScreenSnapshot, UpwardMerge};
pub use id::TerminalId;
pub use runtime::TerminalRuntime;
pub(crate) use runtime_registry::TerminalRuntimeRegistry;
pub use state::{
    AgentMetadataReport, EffectivePresentation, EffectiveStateChange, TerminalState,
    TerminalStateMutation,
};
pub(crate) use title::stripped_terminal_title;
