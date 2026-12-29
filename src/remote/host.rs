//! Remote-host side of the SSH stdio bridge.

use std::io;
use std::path::PathBuf;
use std::time::Duration;

pub(crate) const REMOTE_CORE_BRIDGE_CHECK_MARKER: &str = "herdr-core-bridge-v1";

#[derive(Debug, PartialEq, Eq)]
enum RemoteCoreBridgeAction {
    Check,
    Run {
        idle_timeout: bool,
        hc_session: Option<String>,
        control_socket: Option<PathBuf>,
        layout_doc: Option<String>,
    },
}

fn take_bridge_flag_value(args: &[String], idx: &mut usize, flag: &str) -> io::Result<String> {
    let token = &args[*idx];
    let prefix = format!("{flag}=");
    if let Some(val) = token.strip_prefix(&prefix) {
        if val.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("参数 {flag} 缺少值"),
            ));
        }
        return Ok(val.to_owned());
    }
    let Some(next) = args.get(*idx + 1) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("参数 {flag} 缺少值"),
        ));
    };
    if next.is_empty() || next.starts_with('-') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("参数 {flag} 需要有效值，实际收到: {next}"),
        ));
    }
    *idx += 1;
    Ok(next.clone())
}

fn parse_remote_core_bridge_args(args: &[String]) -> io::Result<RemoteCoreBridgeAction> {
    if args.len() == 1 && args[0] == "--check" {
        return Ok(RemoteCoreBridgeAction::Check);
    }
    let mut idle_timeout = false;
    let mut hc_session = None;
    let mut control_socket = None;
    let mut layout_doc = None;
    let mut idx = 0;
    while idx < args.len() {
        let arg = &args[idx];
        if arg == "--idle-timeout-v1" && crate::platform::REMOTE_BRIDGE_IDLE_TIMEOUT_SUPPORTED {
            idle_timeout = true;
        } else if arg == "--hc-session" || arg.starts_with("--hc-session=") {
            hc_session = Some(take_bridge_flag_value(args, &mut idx, "--hc-session")?);
        } else if arg == "--control-socket" || arg.starts_with("--control-socket=") {
            control_socket = Some(PathBuf::from(take_bridge_flag_value(
                args,
                &mut idx,
                "--control-socket",
            )?));
        } else if arg == "--layout-doc" || arg.starts_with("--layout-doc=") {
            layout_doc = Some(take_bridge_flag_value(args, &mut idx, "--layout-doc")?);
        } else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("unsupported remote core bridge option: {arg}"),
            ));
        }
        idx += 1;
    }
    Ok(RemoteCoreBridgeAction::Run {
        idle_timeout,
        hc_session,
        control_socket,
        layout_doc,
    })
}

pub(crate) fn run_remote_core_bridge(args: &[String]) -> io::Result<()> {
    match parse_remote_core_bridge_args(args)? {
        RemoteCoreBridgeAction::Check => {
            println!("{REMOTE_CORE_BRIDGE_CHECK_MARKER}");
            Ok(())
        }
        RemoteCoreBridgeAction::Run {
            idle_timeout,
            hc_session,
            control_socket,
            layout_doc,
        } => {
            let (stream, _client_socket_path) = crate::core_tui::connect_or_spawn_core_host(
                hc_session,
                control_socket,
                layout_doc,
            )?;
            #[cfg(unix)]
            let _ssh_agent = super::ssh_agent::Registration::start();
            crate::platform::forward_remote_bridge_stdio(stream, idle_timeout)
        }
    }
}

pub(crate) fn run_remote_client_bridge(args: &[String]) -> io::Result<()> {
    let idle_timeout = match args {
        [] => false,
        [option]
            if option == "--idle-timeout-v1"
                && crate::platform::REMOTE_BRIDGE_IDLE_TIMEOUT_SUPPORTED =>
        {
            true
        }
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "unsupported remote client bridge option",
            ))
        }
    };
    ensure_remote_server_running()?;
    #[cfg(unix)]
    let _ssh_agent = super::ssh_agent::Registration::start();

    let socket_path = crate::server::socket_paths::client_socket_path();
    let stream = crate::ipc::connect_local_stream(&socket_path).map_err(|err| {
        io::Error::new(
            err.kind(),
            format!(
                "failed to connect to remote Herdr client socket {}: {err}",
                socket_path.display()
            ),
        )
    })?;

    crate::platform::forward_remote_bridge_stdio(stream, idle_timeout)
}

fn ensure_remote_server_running() -> io::Result<()> {
    let socket_path = crate::server::socket_paths::client_socket_path();
    if crate::server::autodetect::is_server_listening()? {
        let status = crate::api::read_runtime_status_at(
            &crate::api::socket_path(),
            Duration::from_millis(500),
        )?
        .ok_or_else(|| io::Error::other("remote server status API is unavailable"))?;
        if status
            .capabilities
            .as_ref()
            .and_then(|capabilities| capabilities.endpoint_protocol_generation)
            == Some(crate::protocol::endpoint::ENDPOINT_PROTOCOL_GENERATION)
        {
            return Ok(());
        }
        return Err(io::Error::other(
            "remote herdr server needs one final update before this bridge can attach; rerun `herdr --remote` from an interactive terminal to approve it",
        ));
    }

    crate::server::autodetect::spawn_server_daemon()?;
    crate::server::autodetect::wait_for_server_socket(&socket_path, Duration::from_secs(5))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    #[test]
    fn parse_remote_core_bridge_args_accepts_check_and_core_flags() {
        assert_eq!(
            parse_remote_core_bridge_args(&s(&["--check"])).unwrap(),
            RemoteCoreBridgeAction::Check
        );
        assert_eq!(
            parse_remote_core_bridge_args(&s(&[
                "--hc-session",
                "s1",
                "--control-socket=/tmp/c.sock",
                "--layout-doc",
                "work",
            ]))
            .unwrap(),
            RemoteCoreBridgeAction::Run {
                idle_timeout: false,
                hc_session: Some("s1".into()),
                control_socket: Some(PathBuf::from("/tmp/c.sock")),
                layout_doc: Some("work".into()),
            }
        );
        assert!(parse_remote_core_bridge_args(&s(&["--check", "--hc-session", "s1"])).is_err());
        assert!(parse_remote_core_bridge_args(&s(&["--unknown"])).is_err());
        assert!(parse_remote_core_bridge_args(&s(&["--hc-session"])).is_err());
    }
}
