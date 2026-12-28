//! 真实编译出的 `herdr` 二进制 + 真实 PTY 的单进程 `herdr-core` TUI 冒烟测试。
//! 严格使用短路径隔离目录与独立 `HC_SESSION`，绝不接触用户默认运行的 `hc` 或 `herdr`。

#![cfg(unix)]

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use portable_pty::{native_pty_system, CommandBuilder, PtySize};
use serde_json::Value;

static COUNTER: AtomicU32 = AtomicU32::new(1);

struct IsolatedEnv {
    root: PathBuf,
    session: String,
    sock: PathBuf,
    config_path: PathBuf,
    env: Vec<(String, String)>,
}

struct SpawnedTui {
    child: Box<dyn portable_pty::Child + Send + Sync>,
    writer: Box<dyn Write + Send>,
    drain: std::thread::JoinHandle<()>,
    output_bytes: Arc<AtomicUsize>,
}

impl IsolatedEnv {
    fn new() -> Option<Self> {
        let probe = Command::new("hc").arg("--version").output();
        if !matches!(probe, Ok(out) if out.status.success()) {
            eprintln!("未在 PATH 中找到 hc，跳过 live_core_tui 冒烟测试");
            return None;
        }
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = PathBuf::from(format!("/tmp/hct3b-{}-{seq}", std::process::id()));
        let state = root.join("s");
        let config_dir = root.join("c");
        let runtime = root.join("r");
        let work = root.join("w");
        let sock = root.join("tui.sock");
        let config_path = root.join("herdr.toml");
        for dir in [&state, &config_dir, &runtime, &work] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(&config_path, "onboarding = false\n").unwrap();

        let session = format!("p{seq}");
        let env = vec![
            ("HC_SESSION".into(), session.clone()),
            (
                "XDG_STATE_HOME".into(),
                state.to_string_lossy().into_owned(),
            ),
            (
                "XDG_CONFIG_HOME".into(),
                config_dir.to_string_lossy().into_owned(),
            ),
            (
                "XDG_RUNTIME_DIR".into(),
                runtime.to_string_lossy().into_owned(),
            ),
            (
                "HERDR_CONFIG_PATH".into(),
                config_path.to_string_lossy().into_owned(),
            ),
            ("TERM".into(), "xterm-256color".into()),
        ];
        Some(Self {
            root,
            session,
            sock,
            config_path,
            env,
        })
    }

    fn herdr_cmd(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_herdr"));
        cmd.env_remove("HC_SOCKET")
            .env_remove("HERDR_ENV")
            .env_remove("HERDR_SOCKET_PATH")
            .env_remove("HERDR_CLIENT_SOCKET_PATH")
            .env_remove("HERDR_SESSION")
            .env_remove("HERDR_LEGACY_DAEMON");
        for (k, v) in &self.env {
            cmd.env(k, v);
        }
        cmd
    }

    fn hc_cmd(&self) -> Command {
        let mut cmd = Command::new("hc");
        cmd.env_remove("HC_SOCKET");
        for (k, v) in &self.env {
            cmd.env(k, v);
        }
        cmd
    }

    fn spawn_tui_in_pty(&self) -> SpawnedTui {
        self.spawn_tui_in_pty_with_doc("custom-tui-doc")
    }

    fn spawn_tui_in_pty_with_doc(&self, layout_doc: &str) -> SpawnedTui {
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: 30,
                cols: 100,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_herdr"));
        // 直接启动默认裸 `herdr` 入口并传入自定义布局文档名。
        cmd.args([
            "--hc-session",
            &self.session,
            "--control-socket",
            &self.sock.to_string_lossy(),
            "--layout-doc",
            layout_doc,
        ]);
        cmd.cwd(self.root.join("w"));
        cmd.env_remove("HC_SOCKET");
        cmd.env_remove("HERDR_ENV");
        cmd.env_remove("HERDR_SOCKET_PATH");
        cmd.env_remove("HERDR_CLIENT_SOCKET_PATH");
        cmd.env_remove("HERDR_SESSION");
        cmd.env_remove("HERDR_LEGACY_DAEMON");
        for (k, v) in &self.env {
            cmd.env(k, v);
        }
        let child = pair.slave.spawn_command(cmd).unwrap();
        let mut reader = pair.master.try_clone_reader().unwrap();
        let writer = pair.master.take_writer().unwrap();
        let output_bytes = Arc::new(AtomicUsize::new(0));
        let output_bytes_reader = output_bytes.clone();
        // 持续排空 PTY 输出，防止内核写缓冲填满阻塞 TUI 渲染。
        let drain = std::thread::spawn(move || {
            let _master = pair.master;
            let mut buf = [0u8; 4096];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 {
                    break;
                }
                output_bytes_reader.fetch_add(n, Ordering::Relaxed);
            }
        });
        SpawnedTui {
            child,
            writer,
            drain,
            output_bytes,
        }
    }

    fn client_sock(&self) -> PathBuf {
        self.root.join("tui-client.sock")
    }

    fn wait_for_ls(&self, timeout: Duration) -> Value {
        let deadline = Instant::now() + timeout;
        loop {
            let out = self
                .herdr_cmd()
                .args(["ls", "--control-socket", &self.sock.to_string_lossy()])
                .output()
                .unwrap();
            if out.status.success() {
                if let Ok(json) = serde_json::from_slice::<Value>(&out.stdout) {
                    if json.get("spaces").is_some() {
                        return json;
                    }
                }
            }
            assert!(
                Instant::now() < deadline,
                "等待 herdr ls 就绪超时，最近 stderr: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn hc_live_terminals(&self) -> Vec<Value> {
        let out = self.hc_cmd().args(["ls", "--json"]).output().unwrap();
        assert!(
            out.status.success(),
            "hc ls 失败: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let parsed: Value = serde_json::from_slice(&out.stdout).unwrap();
        parsed
            .get("terminals")
            .and_then(Value::as_array)
            .cloned()
            .or_else(|| parsed.as_array().cloned())
            .unwrap_or_default()
    }
}

impl Drop for IsolatedEnv {
    fn drop(&mut self) {
        let mut cmd = Command::new("hc");
        cmd.args(["server", "stop"]).env_remove("HC_SOCKET");
        for (k, v) in &self.env {
            cmd.env(k, v);
        }
        let _ = cmd.output();
        let _ = std::fs::remove_file(&self.config_path);
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn collect_pane_terminals(ls: &Value) -> Vec<String> {
    let mut out = Vec::new();
    for space in ls["spaces"].as_array().into_iter().flatten() {
        for tab in space["tabs"].as_array().into_iter().flatten() {
            for pane in tab["panes"].as_array().into_iter().flatten() {
                if let Some(addr) = pane["terminal"].as_str() {
                    out.push(addr.to_owned());
                }
            }
        }
    }
    out.sort();
    out
}

fn wait_for_exit(
    child: &mut (dyn portable_pty::Child + Send + Sync),
    timeout: Duration,
) -> Option<portable_pty::ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            return Some(status);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            return None;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn wait_for_path_removed(path: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while path.exists() {
        assert!(
            Instant::now() < deadline,
            "等待 socket 文件 {} 清理超时",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn send_detach(writer: &mut (dyn Write + Send)) {
    std::thread::sleep(Duration::from_millis(300));
    writer.write_all(b"\x02").unwrap();
    writer.flush().unwrap();
    std::thread::sleep(Duration::from_millis(100));
    writer.write_all(b"q").unwrap();
    writer.flush().unwrap();
}

#[test]
fn live_single_process_core_tui_pty_smoke() {
    let Some(env) = IsolatedEnv::new() else {
        return;
    };

    // 1. 首次启动单进程 herdr tui
    let SpawnedTui {
        child: mut child1,
        writer: mut writer1,
        drain: drain1,
        ..
    } = env.spawn_tui_in_pty();
    let ls1 = env.wait_for_ls(Duration::from_secs(15));
    let addrs1 = collect_pane_terminals(&ls1);
    assert_eq!(addrs1.len(), 1, "首次启动应有 1 个终端，实际 ls: {ls1}");
    let addr1 = addrs1[0].clone();
    let config_herdr_dir = env.root.join("c").join("herdr");
    if let Ok(entries) = std::fs::read_dir(&config_herdr_dir) {
        let inproc_files: Vec<_> = entries
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("herdr-inproc-"))
            .collect();
        assert!(
            inproc_files.is_empty(),
            "Unix 单进程模式应使用匿名 socketpair，不应创建磁盘回环 socket: {inproc_files:?}"
        );
    }

    // 2. 通过真实 CLI `herdr do pane.split` 右侧分屏
    let split_out = env
        .herdr_cmd()
        .args([
            "do",
            "pane.split",
            "--control-socket",
            &env.sock.to_string_lossy(),
            "--direction",
            "right",
        ])
        .output()
        .unwrap();
    assert!(
        split_out.status.success(),
        "herdr do pane.split 失败: stdout={} stderr={}",
        String::from_utf8_lossy(&split_out.stdout),
        String::from_utf8_lossy(&split_out.stderr)
    );

    let ls2 = env.wait_for_ls(Duration::from_secs(5));
    let addrs2 = collect_pane_terminals(&ls2);
    assert_eq!(addrs2.len(), 2, "分屏后应有 2 个终端，实际 ls: {ls2}");
    assert!(addrs2.contains(&addr1));

    let hc_live_before = env.hc_live_terminals();
    for addr in &addrs2 {
        assert!(
            hc_live_before
                .iter()
                .any(|t| t["address"].as_str() == Some(addr.as_str())),
            "隔离 hc 中应看到存活终端 {addr}: {hc_live_before:?}"
        );
    }

    // 3. 发送默认 detach 快捷键 Ctrl+B q 退出 TUI
    std::thread::sleep(Duration::from_millis(300));
    writer1.write_all(b"\x02").unwrap();
    writer1.flush().unwrap();
    std::thread::sleep(Duration::from_millis(100));
    writer1.write_all(b"q").unwrap();
    writer1.flush().unwrap();

    let status1 = wait_for_exit(child1.as_mut(), Duration::from_secs(10))
        .expect("首次 herdr tui 应在收到 Ctrl+B q 后退出");
    assert!(status1.success(), "首次退出状态异常: {status1:?}");
    drop(writer1);
    let _ = drain1.join();
    wait_for_path_removed(&env.sock, Duration::from_secs(5));
    wait_for_path_removed(&env.client_sock(), Duration::from_secs(5));

    // 4. 验证退出后两个终端在隔离 hc 中依然存活
    let hc_after_exit = env.hc_live_terminals();
    for addr in &addrs2 {
        assert!(
            hc_after_exit
                .iter()
                .any(|t| t["address"].as_str() == Some(addr.as_str())),
            "退出 TUI 后终端 {addr} 应仍在 hc 中存活: {hc_after_exit:?}"
        );
    }

    // 5. 第二次启动裸 herdr，验证从自定义布局文档恢复完全相同的两个终端地址
    let SpawnedTui {
        child: mut child2,
        writer: mut writer2,
        drain: drain2,
        ..
    } = env.spawn_tui_in_pty();
    let ls3 = env.wait_for_ls(Duration::from_secs(15));
    let addrs3 = collect_pane_terminals(&ls3);
    assert_eq!(
        addrs3, addrs2,
        "重开 TUI 应恢复完全相同的终端地址，实际 ls: {ls3}"
    );

    // 通过 hc connect 直接读取 custom-tui-doc，验证确实写入了自定义布局文档而非默认文档。
    let mut conn = env
        .hc_cmd()
        .arg("connect")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    {
        let stdin = conn.stdin.as_mut().unwrap();
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":1,"method":"hello","params":{{"version":"0.1.23","features":[]}}}}"#
        )
        .unwrap();
        writeln!(
            stdin,
            r#"{{"jsonrpc":"2.0","id":2,"method":"doc.get","params":{{"name":"custom-tui-doc"}}}}"#
        )
        .unwrap();
        stdin.flush().unwrap();
    }
    let out = conn.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let doc_line = stdout
        .lines()
        .find(|line| line.contains(r#""id":2"#))
        .expect("doc.get 应返回 id:2 响应");
    assert!(
        doc_line.contains(&addr1),
        "custom-tui-doc 应包含 {addr1}，实际: {doc_line}"
    );
    assert!(
        doc_line.contains(&addrs2[1]),
        "custom-tui-doc 应包含 {}，实际: {doc_line}",
        addrs2[1]
    );

    std::thread::sleep(Duration::from_millis(300));
    writer2.write_all(b"\x02").unwrap();
    writer2.flush().unwrap();
    std::thread::sleep(Duration::from_millis(100));
    writer2.write_all(b"q").unwrap();
    writer2.flush().unwrap();

    let status2 = wait_for_exit(child2.as_mut(), Duration::from_secs(10))
        .expect("第二次 herdr tui 应在收到 Ctrl+B q 后退出");
    assert!(status2.success(), "第二次退出状态异常: {status2:?}");
    drop(writer2);
    let _ = drain2.join();
}

#[test]
fn live_core_tui_multi_window_shared_attach_smoke() {
    let Some(env) = IsolatedEnv::new() else {
        return;
    };

    // 1. 启动窗口 1，等待就绪并确认有 1 个终端
    let SpawnedTui {
        child: mut child1,
        writer: mut writer1,
        drain: drain1,
        ..
    } = env.spawn_tui_in_pty_with_doc("shared-doc");
    let ls1 = env.wait_for_ls(Duration::from_secs(15));
    let addrs1 = collect_pane_terminals(&ls1);
    assert_eq!(addrs1.len(), 1, "窗口 1 启动应有 1 个终端，实际 ls: {ls1}");

    // 2. 用完全相同的参数启动窗口 2，确认成功附着到同一宿主并收到渲染帧
    let SpawnedTui {
        child: mut child2,
        writer: mut writer2,
        drain: drain2,
        output_bytes: bytes2,
    } = env.spawn_tui_in_pty_with_doc("shared-doc");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(Some(status)) = child2.try_wait() {
            panic!("窗口 2 应附着到现有宿主而不是提前退出: {status:?}");
        }
        if bytes2.load(Ordering::Relaxed) > 0 {
            break;
        }
        assert!(Instant::now() < deadline, "等待窗口 2 收到渲染输出超时");
        std::thread::sleep(Duration::from_millis(50));
    }
    // 稍作等待确保握手和首帧渲染完全稳定
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        child2.try_wait().unwrap().is_none(),
        "窗口 2 收到首帧后应保持运行"
    );

    // 3. 分屏后应变为 2 个终端
    let split_out = env
        .herdr_cmd()
        .args([
            "do",
            "pane.split",
            "--control-socket",
            &env.sock.to_string_lossy(),
            "--direction",
            "right",
        ])
        .output()
        .unwrap();
    assert!(
        split_out.status.success(),
        "herdr do pane.split 失败: stdout={} stderr={}",
        String::from_utf8_lossy(&split_out.stdout),
        String::from_utf8_lossy(&split_out.stderr)
    );
    let ls2 = env.wait_for_ls(Duration::from_secs(5));
    let addrs2 = collect_pane_terminals(&ls2);
    assert_eq!(addrs2.len(), 2, "分屏后应有 2 个终端，实际 ls: {ls2}");

    // 4. detach 窗口 1，窗口 2 与宿主应继续存活且保持 2 个终端
    send_detach(writer1.as_mut());
    let status1 =
        wait_for_exit(child1.as_mut(), Duration::from_secs(10)).expect("窗口 1 应在 detach 后退出");
    assert!(status1.success(), "窗口 1 退出状态异常: {status1:?}");
    drop(writer1);
    let _ = drain1.join();

    std::thread::sleep(Duration::from_millis(300));
    assert!(
        child2.try_wait().unwrap().is_none(),
        "窗口 1 退出后窗口 2 仍应保持运行"
    );
    let ls_after_first_detach = env.wait_for_ls(Duration::from_secs(5));
    assert_eq!(
        collect_pane_terminals(&ls_after_first_detach),
        addrs2,
        "窗口 1 退出后宿主应仍保持完全相同的 2 个终端"
    );

    // 5. detach 窗口 2，宿主应刷盘并清理控制 socket 和客户端 socket，底层终端依然存活
    send_detach(writer2.as_mut());
    let status2 =
        wait_for_exit(child2.as_mut(), Duration::from_secs(10)).expect("窗口 2 应在 detach 后退出");
    assert!(status2.success(), "窗口 2 退出状态异常: {status2:?}");
    drop(writer2);
    let _ = drain2.join();

    wait_for_path_removed(&env.sock, Duration::from_secs(5));
    wait_for_path_removed(&env.client_sock(), Duration::from_secs(5));

    let hc_after_exit = env.hc_live_terminals();
    for addr in &addrs2 {
        assert!(
            hc_after_exit
                .iter()
                .any(|t| t["address"].as_str() == Some(addr.as_str())),
            "两个窗口全部退出后终端 {addr} 应仍在 hc 中存活: {hc_after_exit:?}"
        );
    }

    // 6. 重开窗口 3 验证从 shared-doc 恢复完全相同的 2 个终端地址
    let SpawnedTui {
        child: mut child3,
        writer: mut writer3,
        drain: drain3,
        ..
    } = env.spawn_tui_in_pty_with_doc("shared-doc");
    let ls3 = env.wait_for_ls(Duration::from_secs(15));
    assert_eq!(
        collect_pane_terminals(&ls3),
        addrs2,
        "重开窗口 3 应恢复完全相同的 2 个终端地址，实际 ls: {ls3}"
    );
    send_detach(writer3.as_mut());
    let status3 =
        wait_for_exit(child3.as_mut(), Duration::from_secs(10)).expect("窗口 3 应在 detach 后退出");
    assert!(status3.success(), "窗口 3 退出状态异常: {status3:?}");
    drop(writer3);
    let _ = drain3.join();
    wait_for_path_removed(&env.sock, Duration::from_secs(5));
    wait_for_path_removed(&env.client_sock(), Duration::from_secs(5));
}
