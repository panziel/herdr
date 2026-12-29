//! 进程级可切换的 `herdr-core` 终端后端路由。
//! 未安装后端时，`TerminalRuntime::spawn*` 继续使用原有本地 PTY 路径；
//! 安装后，所有新建终端均路由至 `herdr-core` 并支持通过 `attach_herdr_core` 重连恢复。

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, OnceLock, RwLock,
};

use herdr_core_client::{DisplayFacts, HerdrCoreClient, InitialSize, RunParams};

pub(crate) const HERDR_TUI_SOCKET_ENV: &str = "HERDR_TUI_SOCKET";
/// 单码点 U+1F310（无变体选择符），在常见终端中稳定占 2 列。
pub(crate) const REMOTE_TERMINAL_BADGE: &str = "🌐";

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

pub(crate) fn herdr_core_address_machine(address: &str) -> Option<&str> {
    let (machine, _) = address.split_once('/')?;
    (!machine.is_empty()).then_some(machine)
}

#[derive(Clone)]
pub(crate) struct HerdrCoreBackend {
    pub(crate) client: HerdrCoreClient,
    pub(crate) rt: tokio::runtime::Handle,
    pub(crate) tui_socket: Option<PathBuf>,
    pub(crate) default_keep: bool,
    host_cell_size: Arc<AtomicU64>,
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
            host_cell_size: Arc::new(AtomicU64::new(0)),
        }
    }

    pub(crate) fn set_host_cell_size(&self, width_px: u32, height_px: u32) -> bool {
        let packed = if width_px > 0 && height_px > 0 {
            (u64::from(width_px) << 32) | u64::from(height_px)
        } else {
            0
        };
        self.host_cell_size.swap(packed, Ordering::AcqRel) != packed
    }

    pub(crate) fn host_cell_size(&self) -> Option<[u32; 2]> {
        let packed = self.host_cell_size.load(Ordering::Acquire);
        let width = (packed >> 32) as u32;
        let height = packed as u32;
        (width > 0 && height > 0).then_some([width, height])
    }
}

pub(crate) fn active_host_cell_size() -> Option<[u32; 2]> {
    active_herdr_core_backend().and_then(|backend| backend.host_cell_size())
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

    let display = active_host_cell_size().map(|cell| DisplayFacts {
        cell: Some(cell),
        ..Default::default()
    });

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
        display,
        no_parent: Some(true),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn herdr_core_address_machine_parses_local_remote_and_empty_prefix() {
        assert_eq!(herdr_core_address_machine("t1"), None);
        assert_eq!(herdr_core_address_machine("/t1"), None);
        assert_eq!(herdr_core_address_machine("box/t82"), Some("box"));
        assert_eq!(
            herdr_core_address_machine("10.189.148.16/t82"),
            Some("10.189.148.16")
        );
    }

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

    #[test]
    fn host_cell_size_round_trips_into_run_params_display() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (client_io, _server_io) = tokio::io::duplex(1024);
        let (cr, cw) = tokio::io::split(client_io);
        let handle = rt.handle().clone();
        // 构建不发网络的占位 backend 验证 host_cell_size 打包逻辑。
        let backend = HerdrCoreBackend {
            client: rt.block_on(async {
                let (c, s) = tokio::io::duplex(4096);
                let (sr, mut sw) = tokio::io::split(s);
                let server = tokio::spawn(async move {
                    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
                    let mut br = BufReader::new(sr);
                    let mut line = String::new();
                    let _ = br.read_line(&mut line).await;
                    let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                    let resp = serde_json::json!({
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
                    });
                    let mut buf = serde_json::to_vec(&resp).unwrap();
                    buf.push(b'\n');
                    let _ = sw.write_all(&buf).await;
                    let _ = sw.flush().await;
                });
                let (ccr, ccw) = tokio::io::split(c);
                let client =
                    HerdrCoreClient::connect_io(ccr, ccw, None, std::time::Duration::from_secs(2))
                        .await
                        .unwrap();
                let _ = server.await;
                client
            }),
            rt: handle,
            tui_socket: None,
            default_keep: true,
            host_cell_size: Arc::new(AtomicU64::new(0)),
        };
        drop((cr, cw));
        let _guard = install_herdr_core_backend(backend);
        assert_eq!(active_host_cell_size(), None);
        if let Some(active) = active_herdr_core_backend() {
            assert!(active.set_host_cell_size(10, 20));
            assert!(!active.set_host_cell_size(10, 20));
        }
        assert_eq!(active_host_cell_size(), Some([10, 20]));
        let params = build_run_params(None, Vec::new(), None, &[], true, 24, 80, None);
        assert_eq!(
            params.display.and_then(|d| d.cell),
            Some([10, 20]),
            "build_run_params 应携带当前宿主机 cell 像素尺寸"
        );
    }
}
