use super::*;

/// Runs the thin client and enters the main event loop.
pub fn run_client() -> io::Result<()> {
    run_client_with_mode(None, None, None, None, "connecting to server")
}

/// Runs the thin client over an already-connected local stream (used by the core TUI host).
/// `logical_endpoint_path` is only used as a stable local preferences key and log context.
pub(crate) fn run_client_with_stream(
    stream: crate::ipc::LocalStream,
    logical_endpoint_path: std::path::PathBuf,
) -> io::Result<()> {
    run_client_with_mode(
        None,
        None,
        Some(logical_endpoint_path),
        Some(stream),
        "connecting to core tui host",
    )
}

#[cfg(unix)]
pub fn run_terminal_attach(terminal_id: String, takeover: bool) -> io::Result<()> {
    run_client_with_mode(
        Some((terminal_id, takeover)),
        Some(AttachEscapeState::default()),
        None,
        None,
        "attaching to terminal",
    )
}

#[cfg(windows)]
pub fn run_terminal_attach(_terminal_id: String, _takeover: bool) -> io::Result<()> {
    debug_assert!(!crate::platform::capabilities().direct_terminal_attach);
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "direct terminal attach is not supported on Windows yet",
    ))
}
