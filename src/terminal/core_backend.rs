//! 进程级可切换的 `herdr-core` 终端后端路由。
//! 未安装后端时，`TerminalRuntime::spawn*` 继续使用原有本地 PTY 路径；
//! 安装后，所有新建终端均路由至 `herdr-core` 并支持通过 `attach_herdr_core` 重连恢复。

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{OnceLock, RwLock};

use herdr_core_client::{HerdrCoreClient, InitialSize, RunParams};

pub(crate) const HERDR_TUI_SOCKET_ENV: &str = "HERDR_TUI_SOCKET";

thread_local! {
    static TARGET_MACHINE: RefCell<Option<String>> = const { RefCell::new(None) };
}

pub(crate) fn with_target_machine<R>(machine: Option<String>, f: impl FnOnce() -> R) -> R {
    struct TargetMachineGuard(Option<String>);
    impl Drop for TargetMachineGuard {
        fn drop(&mut self) {
            TARGET_MACHINE.with(|slot| {
                *slot.borrow_mut() = self.0.take();
            });
        }
    }
    let normalized = machine.filter(|name| !name.is_empty());
    let previous =
        TARGET_MACHINE.with(|slot| std::mem::replace(&mut *slot.borrow_mut(), normalized));
    let _guard = TargetMachineGuard(previous);
    f()
}

pub(crate) fn current_target_machine() -> Option<String> {
    TARGET_MACHINE.with(|slot| slot.borrow().clone())
}

#[derive(Clone)]
pub(crate) struct HerdrCoreBackend {
    pub(crate) client: HerdrCoreClient,
    pub(crate) rt: tokio::runtime::Handle,
    pub(crate) tui_socket: Option<PathBuf>,
    pub(crate) default_keep: bool,
}

impl HerdrCoreBackend {
    pub(crate) fn new(
        client: HerdrCoreClient,
        rt: tokio::runtime::Handle,
        tui_socket: Option<PathBuf>,
        default_keep: bool,
    ) -> Self {
        Self {
            client,
            rt,
            tui_socket,
            default_keep,
        }
    }
}

fn backend_slot() -> &'static RwLock<Option<HerdrCoreBackend>> {
    static SLOT: OnceLock<RwLock<Option<HerdrCoreBackend>>> = OnceLock::new();
    SLOT.get_or_init(|| RwLock::new(None))
}

pub(crate) fn active_herdr_core_backend() -> Option<HerdrCoreBackend> {
    backend_slot()
        .read()
        .unwrap_or_else(|poison| poison.into_inner())
        .clone()
}

pub(crate) fn set_active_herdr_core_backend(backend: Option<HerdrCoreBackend>) {
    *backend_slot()
        .write()
        .unwrap_or_else(|poison| poison.into_inner()) = backend;
}

pub(crate) struct ActiveBackendGuard {
    previous: Option<HerdrCoreBackend>,
}

impl Drop for ActiveBackendGuard {
    fn drop(&mut self) {
        set_active_herdr_core_backend(self.previous.take());
    }
}

pub(crate) fn install_herdr_core_backend(backend: HerdrCoreBackend) -> ActiveBackendGuard {
    let previous = backend_slot()
        .write()
        .unwrap_or_else(|poison| poison.into_inner())
        .replace(backend);
    ActiveBackendGuard { previous }
}

// 统一封装 RunParams 构造，避免四个 spawn 入口各自拼装字段。
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_run_params(
    cwd: Option<&Path>,
    argv: Vec<String>,
    line: Option<String>,
    extra_env: &[(String, String)],
    keep: bool,
    rows: u16,
    cols: u16,
    tui_socket: Option<&Path>,
) -> RunParams {
    let mut env = BTreeMap::new();
    for (key, value) in extra_env {
        env.insert(key.clone(), value.clone());
    }
    let target_machine = current_target_machine();
    if target_machine.is_none() {
        if let Some(sock) = tui_socket {
            env.insert(
                HERDR_TUI_SOCKET_ENV.to_owned(),
                sock.to_string_lossy().into_owned(),
            );
        }
    }

    let cwd = cwd
        .filter(|path| !path.as_os_str().is_empty())
        .map(|path| path.to_string_lossy().into_owned());

    RunParams {
        argv,
        line,
        cwd,
        on: target_machine,
        env,
        keep: Some(keep),
        size: Some(InitialSize {
            cols: cols.max(1),
            rows: rows.max(1),
        }),
        no_parent: Some(true),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_run_params_injects_socket_and_preserves_env() {
        let params = build_run_params(
            Some(Path::new("/tmp/demo")),
            vec!["sh".into(), "-c".into(), "echo hi".into()],
            None,
            &[("FOO".into(), "bar".into())],
            true,
            30,
            100,
            Some(Path::new("/tmp/tui.sock")),
        );
        assert_eq!(params.cwd.as_deref(), Some("/tmp/demo"));
        assert_eq!(params.argv, vec!["sh", "-c", "echo hi"]);
        assert_eq!(params.line, None);
        assert_eq!(params.keep, Some(true));
        assert_eq!(params.no_parent, Some(true));
        assert_eq!(params.size.map(|s| (s.cols, s.rows)), Some((100, 30)));
        assert_eq!(params.env.get("FOO").map(String::as_str), Some("bar"));
        assert_eq!(
            params.env.get(HERDR_TUI_SOCKET_ENV).map(String::as_str),
            Some("/tmp/tui.sock")
        );
    }

    #[test]
    fn build_run_params_omits_local_tui_socket_for_remote_machine() {
        let params = with_target_machine(Some("box".into()), || {
            build_run_params(
                Some(Path::new("/srv/app")),
                Vec::new(),
                None,
                &[],
                true,
                24,
                80,
                Some(Path::new("/tmp/local-tui.sock")),
            )
        });
        assert_eq!(params.on.as_deref(), Some("box"));
        assert!(!params.env.contains_key(HERDR_TUI_SOCKET_ENV));
    }
}
