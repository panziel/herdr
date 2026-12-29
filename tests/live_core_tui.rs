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

    fn spawn_tui_in_pty_with_doc_and_capture(
        &self,
        layout_doc: &str,
    ) -> (SpawnedTui, Arc<std::sync::Mutex<Vec<u8>>>) {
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
        let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured_reader = captured.clone();
        // 持续排空 PTY 输出并留存字节流，供视图切换断言检查。
        let drain = std::thread::spawn(move || {
            let _master = pair.master;
            let mut buf = [0u8; 4096];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 {
                    break;
                }
                output_bytes_reader.fetch_add(n, Ordering::Relaxed);
                let mut guard = captured_reader.lock().unwrap();
                guard.extend_from_slice(&buf[..n]);
            }
        });
        (
            SpawnedTui {
                child,
                writer,
                drain,
                output_bytes,
            },
            captured,
        )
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

fn wait_for_pty_rendered(output_bytes: &AtomicUsize, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while output_bytes.load(Ordering::Relaxed) == 0 {
        assert!(Instant::now() < deadline, "等待 TUI 首帧 PTY 输出超时");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn send_detach(writer: &mut (dyn Write + Send), output_bytes: &AtomicUsize) {
    wait_for_pty_rendered(output_bytes, Duration::from_secs(10));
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
        output_bytes: bytes1,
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
    send_detach(writer1.as_mut(), bytes1.as_ref());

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
        output_bytes: bytes2,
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

    send_detach(writer2.as_mut(), bytes2.as_ref());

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
        output_bytes: bytes1,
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
    send_detach(writer1.as_mut(), bytes1.as_ref());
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
    send_detach(writer2.as_mut(), bytes2.as_ref());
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
        output_bytes: bytes3,
    } = env.spawn_tui_in_pty_with_doc("shared-doc");
    let ls3 = env.wait_for_ls(Duration::from_secs(15));
    assert_eq!(
        collect_pane_terminals(&ls3),
        addrs2,
        "重开窗口 3 应恢复完全相同的 2 个终端地址，实际 ls: {ls3}"
    );
    send_detach(writer3.as_mut(), bytes3.as_ref());
    let status3 =
        wait_for_exit(child3.as_mut(), Duration::from_secs(10)).expect("窗口 3 应在 detach 后退出");
    assert!(status3.success(), "窗口 3 退出状态异常: {status3:?}");
    drop(writer3);
    let _ = drain3.join();
    wait_for_path_removed(&env.sock, Duration::from_secs(5));
    wait_for_path_removed(&env.client_sock(), Duration::from_secs(5));
}

fn hc_rpc_call(env: &IsolatedEnv, method: &str, params: serde_json::Value) -> serde_json::Value {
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
        let req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": method,
            "params": params,
        });
        writeln!(stdin, "{req}").unwrap();
        stdin.flush().unwrap();
    }
    let out = conn.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let line = stdout
        .lines()
        .find(|line| line.contains(r#""id":2"#))
        .unwrap_or_else(|| panic!("RPC {method} 未返回 id:2，stdout={stdout}"));
    serde_json::from_str(line).unwrap()
}

fn wait_for_ls_addresses(env: &IsolatedEnv, expected: &[String], timeout: Duration) {
    let mut want = expected.to_vec();
    want.sort();
    let deadline = Instant::now() + timeout;
    loop {
        let ls = env.wait_for_ls(Duration::from_secs(3));
        let got = collect_pane_terminals(&ls);
        if got == want {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "等待 herdr ls 同步为 {want:?} 超时，最后状态: {got:?}, ls={ls}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn wait_for_doc_terminal_count(
    env: &IsolatedEnv,
    doc_name: &str,
    expected_count: usize,
    timeout: Duration,
) -> (serde_json::Value, u64) {
    let deadline = Instant::now() + timeout;
    loop {
        let resp = hc_rpc_call(env, "doc.get", serde_json::json!({ "name": doc_name }));
        let value = resp["result"]["value"].clone();
        let version = resp["result"]["version"].as_u64().unwrap_or(0);
        let text = value.to_string();
        let count = text.matches("\"terminal\"").count();
        if count == expected_count {
            return (value, version);
        }
        assert!(
            Instant::now() < deadline,
            "等待文档 {doc_name} 终端数量变为 {expected_count} 超时，最后数量={count}，value={value}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn live_core_tui_shared_herdr_app_doc_sync_smoke() {
    let Some(env) = IsolatedEnv::new() else {
        return;
    };

    // 1. 启动窗口并验证写入标准 herdr-app 共享文档格式
    let SpawnedTui {
        child: mut child1,
        writer: mut writer1,
        drain: drain1,
        output_bytes: bytes1,
    } = env.spawn_tui_in_pty_with_doc("herdr-app");
    let ls1 = env.wait_for_ls(Duration::from_secs(15));
    let addrs1 = collect_pane_terminals(&ls1);
    assert_eq!(addrs1.len(), 1, "首次启动应有 1 个终端，实际 ls: {ls1}");
    let addr1 = addrs1[0].clone();

    let (mut doc_val, doc_ver) =
        wait_for_doc_terminal_count(&env, "herdr-app", 1, Duration::from_secs(5));
    assert!(
        doc_val["spaces"].is_array(),
        "herdr-app 应包含 spaces 数组: {doc_val}"
    );
    assert!(
        doc_val["spaces"][0]["tabs"][0]["root"]["type"].as_str() == Some("row"),
        "herdr-app root.type 应为 row: {doc_val}"
    );

    // 2. 外部模拟 herdr-app：新建 t2 并连同未知字段 color=teal 写入共享文档
    let run_out = env
        .hc_cmd()
        .args(["run", "--bg", "--json", "--", "sh", "-c", "sleep 60"])
        .output()
        .unwrap();
    assert!(
        run_out.status.success(),
        "hc run 失败: {}",
        String::from_utf8_lossy(&run_out.stderr)
    );
    let run_json: Value = serde_json::from_slice(&run_out.stdout).unwrap();
    let addr2 = run_json["address"].as_str().unwrap().to_owned();

    doc_val["spaces"][0]["color"] = serde_json::json!("teal");
    doc_val["spaces"][0]["tabs"][0]["root"]["children"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({
            "id": "p_ext_2",
            "type": "block",
            "size": { "weight": 1.0 },
            "content": { "terminal": addr2 }
        }));
    let set_resp = hc_rpc_call(
        &env,
        "doc.set",
        serde_json::json!({
            "name": "herdr-app",
            "version": doc_ver,
            "value": doc_val,
        }),
    );
    assert!(
        set_resp["result"]["version"].is_u64(),
        "doc.set 失败: {set_resp}"
    );

    // 运行中的 herdr 应收到 DocChanged 后实时出现 t2
    wait_for_ls_addresses(
        &env,
        &[addr1.clone(), addr2.clone()],
        Duration::from_secs(8),
    );

    // 3. TUI 侧分屏新增第 3 个终端，验证共享文档变为 3 个终端且保留 color=teal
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
        "pane.split 失败: {}",
        String::from_utf8_lossy(&split_out.stderr)
    );
    let ls_after_split = env.wait_for_ls(Duration::from_secs(5));
    let addrs_after_split = collect_pane_terminals(&ls_after_split);
    assert_eq!(
        addrs_after_split.len(),
        3,
        "分屏后应有 3 个终端: {ls_after_split}"
    );

    let (doc_after_split, doc_ver2) =
        wait_for_doc_terminal_count(&env, "herdr-app", 3, Duration::from_secs(8));
    assert_eq!(
        doc_after_split["spaces"][0]["color"].as_str(),
        Some("teal"),
        "TUI 写回共享文档时必须保留未知字段 color=teal: {doc_after_split}"
    );

    // 4. 外部模拟 herdr-app 移除 t2：TUI 应实时移除 t2，且 t2 在 hc 中保持存活（仅 detach）
    let mut trimmed = doc_after_split;
    fn strip_terminal(node: &mut Value, target: &str) {
        if let Some(children) = node.get_mut("children").and_then(Value::as_array_mut) {
            children.retain(|c| {
                c.get("content")
                    .and_then(|ct| ct.get("terminal"))
                    .and_then(Value::as_str)
                    != Some(target)
            });
            for child in children {
                strip_terminal(child, target);
            }
        }
    }
    strip_terminal(&mut trimmed["spaces"][0]["tabs"][0]["root"], &addr2);
    let rm_resp = hc_rpc_call(
        &env,
        "doc.set",
        serde_json::json!({
            "name": "herdr-app",
            "version": doc_ver2,
            "value": trimmed,
        }),
    );
    assert!(
        rm_resp["result"]["version"].is_u64(),
        "移除 t2 的 doc.set 失败: {rm_resp}"
    );

    let expected_remaining: Vec<String> = addrs_after_split
        .iter()
        .filter(|a| *a != &addr2)
        .cloned()
        .collect();
    wait_for_ls_addresses(&env, &expected_remaining, Duration::from_secs(8));

    let hc_live = env.hc_live_terminals();
    assert!(
        hc_live
            .iter()
            .any(|t| t["address"].as_str() == Some(addr2.as_str())),
        "从共享文档移除 t2 后只能 detach，t2 必须在 hc 中继续存活: {hc_live:?}"
    );

    // 5. 退出并重启，验证从共享文档 + sidecar 恢复完全相同的剩余终端
    send_detach(writer1.as_mut(), bytes1.as_ref());
    let status1 =
        wait_for_exit(child1.as_mut(), Duration::from_secs(10)).expect("窗口 1 应在 detach 后退出");
    assert!(status1.success());
    drop(writer1);
    let _ = drain1.join();
    wait_for_path_removed(&env.sock, Duration::from_secs(5));
    wait_for_path_removed(&env.client_sock(), Duration::from_secs(5));

    let SpawnedTui {
        child: mut child2,
        writer: mut writer2,
        drain: drain2,
        output_bytes: bytes2,
    } = env.spawn_tui_in_pty_with_doc("herdr-app");
    wait_for_ls_addresses(&env, &expected_remaining, Duration::from_secs(15));
    send_detach(writer2.as_mut(), bytes2.as_ref());
    let status2 =
        wait_for_exit(child2.as_mut(), Duration::from_secs(10)).expect("窗口 2 应在 detach 后退出");
    assert!(status2.success());
    drop(writer2);
    let _ = drain2.join();
    wait_for_path_removed(&env.sock, Duration::from_secs(5));
    wait_for_path_removed(&env.client_sock(), Duration::from_secs(5));
}

fn do_cmd(env: &IsolatedEnv, cmd: &str, args_json: &str) -> Value {
    let out = env
        .herdr_cmd()
        .args([
            "do",
            cmd,
            "--control-socket",
            &env.sock.to_string_lossy(),
            args_json,
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "herdr do {cmd} {args_json} 失败: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(parsed["ok"], true, "herdr do {cmd} 返回非 ok: {parsed}");
    parsed
}

fn wait_for_pty_contains(
    captured: &Arc<std::sync::Mutex<Vec<u8>>>,
    needle: &str,
    timeout: Duration,
) {
    let deadline = Instant::now() + timeout;
    loop {
        if String::from_utf8_lossy(&captured.lock().unwrap()).contains(needle) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "等待 PTY 输出包含 {needle:?} 超时"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn pane_id_by_terminal(ls: &Value) -> std::collections::BTreeMap<String, String> {
    let mut map = std::collections::BTreeMap::new();
    for space in ls["spaces"].as_array().into_iter().flatten() {
        for tab in space["tabs"].as_array().into_iter().flatten() {
            for pane in tab["panes"].as_array().into_iter().flatten() {
                if let (Some(addr), Some(pid)) =
                    (pane["terminal"].as_str(), pane["pane_id"].as_str())
                {
                    map.insert(addr.to_owned(), pid.to_owned());
                }
            }
        }
    }
    map
}

#[test]
fn live_core_tui_control_focus_sync_and_pane_id_persist() {
    let Some(env) = IsolatedEnv::new() else {
        return;
    };
    let doc_name = "focus-persist-doc";
    let (
        SpawnedTui {
            child: mut child1,
            writer: mut writer1,
            drain: drain1,
            output_bytes: bytes1,
        },
        captured1,
    ) = env.spawn_tui_in_pty_with_doc_and_capture(doc_name);
    let ls1 = env.wait_for_ls(Duration::from_secs(15));
    let w1_id = ls1["spaces"][0]["id"].as_str().unwrap().to_owned();
    let w1_t1_id = ls1["spaces"][0]["tabs"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    wait_for_pty_rendered(&bytes1, Duration::from_secs(10));
    std::thread::sleep(Duration::from_millis(300));

    let trigger_w2 = env.root.join("w2.msg");
    let trigger_w3 = env.root.join("w3.msg");
    let trigger_t2 = env.root.join("t2.msg");
    let wait_script = |path: &Path| {
        format!(
            "while [ ! -f '{0}' ]; do sleep 0.05; done; cat '{0}'; rm -f '{0}'; while [ ! -f '{0}' ]; do sleep 0.05; done; cat '{0}'; sleep 30",
            path.display()
        )
    };

    // 1. space.new (focus=true) 应切换客户端主视图，目标终端输出可见。
    let w2 = do_cmd(
        &env,
        "space.new",
        &serde_json::json!({
            "focus": true,
            "argv": ["sh", "-c", wait_script(&trigger_w2)]
        })
        .to_string(),
    );
    let w2_p1 = w2["pane"].as_str().unwrap().to_owned();
    std::thread::sleep(Duration::from_millis(300));
    std::fs::write(&trigger_w2, "TOKEN_W2_FG\n").unwrap();
    wait_for_pty_contains(&captured1, "TOKEN_W2_FG", Duration::from_secs(8));

    // 2. space.new (focus=false) 不应抢占客户端主视图。
    let w3 = do_cmd(
        &env,
        "space.new",
        &serde_json::json!({
            "focus": false,
            "argv": ["sh", "-c", wait_script(&trigger_w3)]
        })
        .to_string(),
    );
    let w3_id = w3["space"].as_str().unwrap().to_owned();
    std::thread::sleep(Duration::from_millis(200));
    std::fs::write(&trigger_w3, "TOKEN_W3_BG\n").unwrap();
    std::thread::sleep(Duration::from_millis(600));
    assert!(
        !String::from_utf8_lossy(&captured1.lock().unwrap()).contains("TOKEN_W3_BG"),
        "focus=false 的 space.new 不应把客户端切到 w3"
    );

    // 3. space.select 应把客户端主视图切到 w3。
    do_cmd(
        &env,
        "space.select",
        &serde_json::json!({ "id": w3_id }).to_string(),
    );
    std::thread::sleep(Duration::from_millis(250));
    std::fs::write(&trigger_w3, "TOKEN_W3_FG\n").unwrap();
    wait_for_pty_contains(&captured1, "TOKEN_W3_FG", Duration::from_secs(8));

    // 4. 在 w1 新建 tab2，先停在 tab1，再单独调用 pane.focus 跨空间+跨 tab 切换。
    let w1_t2 = do_cmd(
        &env,
        "tab.new",
        &serde_json::json!({
            "space": w1_id,
            "focus": false,
            "argv": ["sh", "-c", wait_script(&trigger_t2)]
        })
        .to_string(),
    );
    let w1_t2_pane = w1_t2["pane"].as_str().unwrap().to_owned();
    do_cmd(
        &env,
        "tab.select",
        &serde_json::json!({ "id": w1_t1_id }).to_string(),
    );
    std::thread::sleep(Duration::from_millis(200));
    do_cmd(
        &env,
        "pane.focus",
        &serde_json::json!({ "pane": w1_t2_pane }).to_string(),
    );
    std::thread::sleep(Duration::from_millis(250));
    std::fs::write(&trigger_t2, "TOKEN_T2_FG\n").unwrap();
    wait_for_pty_contains(&captured1, "TOKEN_T2_FG", Duration::from_secs(8));

    // 5. 在 w2 制造编号空洞（创建 p2、p3 后关闭 p1、p2），重启验证原终端保持 p3 编号。
    let w2_p2 = do_cmd(
        &env,
        "pane.split",
        &serde_json::json!({
            "pane": w2_p1,
            "direction": "right",
            "argv": ["sh", "-c", "sleep 60"]
        })
        .to_string(),
    )["pane"]
        .as_str()
        .unwrap()
        .to_owned();
    let w2_p3_resp = do_cmd(
        &env,
        "pane.split",
        &serde_json::json!({
            "pane": w2_p2,
            "direction": "right",
            "argv": ["sh", "-c", "sleep 60"]
        })
        .to_string(),
    );
    let w2_p3_term = w2_p3_resp["terminal"].as_str().unwrap().to_owned();
    let w2_p3_pane = w2_p3_resp["pane"].as_str().unwrap().to_owned();
    assert!(
        w2_p3_pane.ends_with(":p3"),
        "预期第三个窗格编号为 :p3，实际: {w2_p3_pane}"
    );
    do_cmd(
        &env,
        "pane.close",
        &serde_json::json!({ "pane": w2_p1 }).to_string(),
    );
    do_cmd(
        &env,
        "pane.close",
        &serde_json::json!({ "pane": w2_p2 }).to_string(),
    );
    let ls_before = env.wait_for_ls(Duration::from_secs(5));
    let before_map = pane_id_by_terminal(&ls_before);
    assert_eq!(
        before_map.get(&w2_p3_term).map(String::as_str),
        Some(w2_p3_pane.as_str())
    );

    // 确认 w2_p3_term 仍在运行后 detach，等待布局文档和 sidecar 落盘并退出。
    std::thread::sleep(Duration::from_millis(1200));
    send_detach(writer1.as_mut(), bytes1.as_ref());
    let status1 =
        wait_for_exit(child1.as_mut(), Duration::from_secs(10)).expect("窗口 1 应在 detach 后退出");
    assert!(status1.success());
    drop(writer1);
    let _ = drain1.join();
    wait_for_path_removed(&env.sock, Duration::from_secs(5));
    wait_for_path_removed(&env.client_sock(), Duration::from_secs(5));

    // 重启后验证所有存活终端的 pane_id 与重启前一致（含保留空洞后的 :p3）。
    let SpawnedTui {
        child: mut child2,
        writer: mut writer2,
        drain: drain2,
        output_bytes: bytes2,
    } = env.spawn_tui_in_pty_with_doc(doc_name);
    let expected_addrs: Vec<String> = before_map.keys().cloned().collect();
    wait_for_ls_addresses(&env, &expected_addrs, Duration::from_secs(15));
    let ls_after = env.wait_for_ls(Duration::from_secs(5));
    let after_map = pane_id_by_terminal(&ls_after);
    assert_eq!(
        after_map, before_map,
        "重启重新收编 hc 终端后 pane_id 必须保持不变"
    );

    send_detach(writer2.as_mut(), bytes2.as_ref());
    let status2 =
        wait_for_exit(child2.as_mut(), Duration::from_secs(10)).expect("窗口 2 应在 detach 后退出");
    assert!(status2.success());
    drop(writer2);
    let _ = drain2.join();
    wait_for_path_removed(&env.sock, Duration::from_secs(5));
    wait_for_path_removed(&env.client_sock(), Duration::from_secs(5));
}
