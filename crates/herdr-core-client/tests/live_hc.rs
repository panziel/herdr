//! 隔离环境下的真实 `hc` 集成测试。
//! 使用独立短路径 XDG 目录与 HC_SESSION，绝不接触用户默认运行中的 `hc` 服务。

use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use herdr_core_client::{
    seen_label_map, where_label_map, AttachParams, ConnectConfig, CoreDocLayoutStore, EventKind,
    HerdrCoreClient, InitialSize, RunParams, SaveOutcome, StreamEvent, SubscribeParams,
    VersionedLayout, PROTOCOL_GENERATION, SEEN_LABEL_KEY, WHERE_LABEL_KEY,
};
use serde::{Deserialize, Serialize};

static COUNTER: AtomicU32 = AtomicU32::new(1);

struct IsolatedHc {
    root: PathBuf,
    session: String,
    env: Vec<(String, String)>,
}

impl IsolatedHc {
    fn new() -> Option<Self> {
        let probe = Command::new("hc").arg("--version").output();
        if !matches!(probe, Ok(out) if out.status.success()) {
            eprintln!("未在 PATH 中找到 hc，跳过 live_hc 集成测试");
            return None;
        }
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = PathBuf::from(format!("/tmp/hct-{}-{seq}", std::process::id()));
        let state = root.join("s");
        let config = root.join("c");
        let runtime = root.join("r");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&config).unwrap();
        std::fs::create_dir_all(&runtime).unwrap();

        let session = format!("t{seq}");
        let env = vec![
            ("HC_SESSION".into(), session.clone()),
            (
                "XDG_STATE_HOME".into(),
                state.to_string_lossy().into_owned(),
            ),
            (
                "XDG_CONFIG_HOME".into(),
                config.to_string_lossy().into_owned(),
            ),
            (
                "XDG_RUNTIME_DIR".into(),
                runtime.to_string_lossy().into_owned(),
            ),
        ];
        Some(Self { root, session, env })
    }

    fn connect_config(&self) -> ConnectConfig {
        ConnectConfig {
            hc_binary: PathBuf::from("hc"),
            session: Some(self.session.clone()),
            extra_env: self.env.clone(),
            remove_env: vec!["HC_SOCKET".into()],
            call_timeout: Duration::from_secs(15),
        }
    }
}

impl Drop for IsolatedHc {
    fn drop(&mut self) {
        let mut cmd = Command::new("hc");
        cmd.args(["server", "stop"]).env_remove("HC_SOCKET");
        for (k, v) in &self.env {
            cmd.env(k, v);
        }
        let _ = cmd.output();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct TestLayout {
    active_workspace: String,
    tabs: Vec<String>,
}

async fn read_until(
    stream: &mut herdr_core_client::AttachStream,
    buf: &mut Vec<u8>,
    needle: &[u8],
    timeout: Duration,
) {
    let deadline = Instant::now() + timeout;
    loop {
        if buf.windows(needle.len()).any(|w| w == needle) {
            return;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(
            !remaining.is_zero(),
            "等待输出 {:?} 超时，已收到: {:?}",
            String::from_utf8_lossy(needle),
            String::from_utf8_lossy(buf)
        );
        match tokio::time::timeout(remaining, stream.recv()).await {
            Ok(Some(StreamEvent::Data(data))) => buf.extend_from_slice(&data),
            Ok(Some(StreamEvent::Resize { .. } | StreamEvent::SizeControl { .. })) => {}
            Ok(Some(other)) => panic!("等待输出时流提前结束: {other:?}"),
            Ok(None) => panic!("等待输出时流返回 None"),
            Err(_) => panic!(
                "等待输出 {:?} 超时，已收到: {:?}",
                String::from_utf8_lossy(needle),
                String::from_utf8_lossy(buf)
            ),
        }
    }
}

#[tokio::test]
async fn live_hc_end_to_end_protocol_and_layout_store() {
    let Some(env) = IsolatedHc::new() else {
        return;
    };

    let client = HerdrCoreClient::connect_subprocess(env.connect_config())
        .await
        .expect("connect_subprocess 应成功握手");
    let hello = client.hello_info();
    assert_eq!(hello.generation, PROTOCOL_GENERATION);
    assert!(hello.framed);

    let mut events = client
        .events_subscribe(&SubscribeParams::default())
        .await
        .expect("events.subscribe 应返回 framed channel");
    assert!(events.channel() > 0);

    let created = client
        .terminal_run(&RunParams {
            argv: vec![
                "sh".into(),
                "-c".into(),
                r#"printf "BOOT_OK\n"; IFS= read -r line; printf "ECHO:%s\n" "$line"; sleep 30"#
                    .into(),
            ],
            keep: Some(false),
            size: Some(InitialSize { cols: 80, rows: 24 }),
            no_parent: Some(true),
            ..Default::default()
        })
        .await
        .expect("terminal.run 应启动测试终端");
    assert!(created.is_live());
    let addr = created.address.clone();

    let mut stream = client
        .terminal_attach(AttachParams::new(&addr, 80, 24))
        .await
        .expect("terminal.attach 应成功建立流");

    let mut output = Vec::new();
    read_until(
        &mut stream,
        &mut output,
        b"BOOT_OK",
        Duration::from_secs(10),
    )
    .await;
    stream.send_input(b"ping42\n").expect("send_input 应成功");
    read_until(
        &mut stream,
        &mut output,
        b"ECHO:ping42",
        Duration::from_secs(10),
    )
    .await;

    let mut labels = where_label_map("work", "tab1");
    labels.extend(seen_label_map(7));
    client
        .terminal_label(&addr, &labels)
        .await
        .expect("terminal.label 应写入标签");
    let fetched = client
        .terminal_get(&addr)
        .await
        .expect("terminal.get 应成功");
    assert_eq!(
        fetched.labels.get(WHERE_LABEL_KEY).map(String::as_str),
        Some("work / tab1")
    );
    assert_eq!(
        fetched.labels.get(SEEN_LABEL_KEY).map(String::as_str),
        Some("7")
    );

    let store = CoreDocLayoutStore::tui_default(client.clone());
    let empty: VersionedLayout<TestLayout> = store.load().await.expect("空文档读取应成功");
    assert_eq!(empty.value, None);
    assert_eq!(empty.version, 0);

    let layout_v1 = TestLayout {
        active_workspace: "work".into(),
        tabs: vec!["tab1".into()],
    };
    assert_eq!(
        store.save(&layout_v1, 0).await.expect("首次写入应成功"),
        SaveOutcome::Saved { version: 1 }
    );
    match store
        .save(&layout_v1, 0)
        .await
        .expect("过期版本写入应返回 Conflict")
    {
        SaveOutcome::Conflict {
            current_version, ..
        } => assert_eq!(current_version, 1),
        other => panic!("期望 Conflict，实际: {other:?}"),
    }

    let layout_v2 = TestLayout {
        active_workspace: "work".into(),
        tabs: vec!["tab1".into(), "tab2".into()],
    };
    assert_eq!(
        store.save(&layout_v2, 1).await.expect("基于 v1 写入应成功"),
        SaveOutcome::Saved { version: 2 }
    );
    let reloaded: VersionedLayout<TestLayout> = store.load().await.expect("重读文档应成功");
    assert_eq!(reloaded.value, Some(layout_v2));
    assert_eq!(reloaded.version, 2);

    // 验证小文件 terminal.put 与 > 256 KiB 分片 terminal.put_bytes。
    let small_bytes = b"herdr-put-small-payload";
    let small_res = client
        .terminal_put(&addr, "small.txt", small_bytes)
        .await
        .expect("terminal.put 应成功");
    assert_eq!(small_res.bytes as usize, small_bytes.len());
    assert_eq!(std::fs::read(&small_res.path).unwrap(), small_bytes);

    let chunked_bytes: Vec<u8> = (0..(300 * 1024)).map(|i| (i % 251) as u8).collect();
    let chunked_res = client
        .terminal_put_bytes(&addr, "chunked.bin", &chunked_bytes)
        .await
        .expect("分片 terminal.put_bytes 应成功");
    assert_eq!(chunked_res.bytes as usize, chunked_bytes.len());
    assert_eq!(std::fs::read(&chunked_res.path).unwrap(), chunked_bytes);

    stream.close();
    client
        .terminal_kill(&addr)
        .await
        .expect("terminal.kill 应成功");

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut saw_finished = false;
    while !saw_finished {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "等待终端 finished 事件超时");
        let batch = tokio::time::timeout(remaining, events.next_batch())
            .await
            .expect("events.next_batch 超时")
            .expect("events.next_batch 失败");
        if batch
            .events
            .iter()
            .any(|ev| matches!(ev, EventKind::Finished { address, .. } if address == &addr))
        {
            saw_finished = true;
        }
    }

    events.close();
    client.shutdown().await;
}
