use facet_mcp::{
    connect_daemon, daemon_info_path, daemon_registry_dir, daemon_request, read_daemon_info,
    run_daemon, DaemonOptions, FacetMcpHandler,
};
use facet_mvcc::MvccCoordinator;
use facet_policy::{FacetConfig, PolicyEngine};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};

async fn send_rpc(
    reader: &mut BufReader<OwnedReadHalf>,
    writer: &mut OwnedWriteHalf,
    req: &Value,
) -> Value {
    let payload = format!("{}\n", serde_json::to_string(req).expect("serialize req"));
    writer
        .write_all(payload.as_bytes())
        .await
        .expect("write rpc");
    writer.flush().await.expect("flush rpc");

    let mut line = String::new();
    let n = tokio::time::timeout(Duration::from_secs(10), reader.read_line(&mut line))
        .await
        .expect("rpc timeout")
        .expect("read rpc line");
    assert!(n > 0, "daemon closed connection unexpectedly");
    serde_json::from_str(line.trim()).expect("parse rpc response")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shared_daemon_handles_parallel_disjoint_commits_ssi_conflicts_and_disconnect_reaping() {
    let dir = tempfile::tempdir().expect("tempdir");
    let reg_dir = tempfile::tempdir().expect("registry tempdir");
    std::env::set_var("FACET_DAEMON_REGISTRY_DIR", reg_dir.path());
    let root = dir.path();
    let src_dir = root.join("src");
    std::fs::create_dir_all(&src_dir).expect("mkdir src");
    let billing_path = src_dir.join("billing.ts");
    std::fs::write(
        &billing_path,
        concat!(
            "export function f1(): number { return 1; }\n",
            "export function f2(): number { return 2; }\n",
            "export function f3(): number { return 3; }\n",
            "export function f4(): number { return 4; }\n",
        ),
    )
    .expect("write billing.ts");

    let policy = PolicyEngine::new(FacetConfig::auto_detect(root)).expect("policy");
    let coord = Arc::new(Mutex::new(
        MvccCoordinator::open_repo(root.to_path_buf(), policy).expect("open_repo"),
    ));
    let handler = FacetMcpHandler::new(root.to_path_buf(), coord);

    let daemon_root = root.to_path_buf();
    let daemon_task = tokio::spawn(async move {
        run_daemon(
            daemon_root,
            handler,
            DaemonOptions {
                idle_timeout: None,
                ui_addr: None,
            },
        )
        .await
    });

    // Wait for daemon.json to be published (<= 5s).
    let info = {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(d) = read_daemon_info(root) {
                break d;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for daemon.json"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    let registry_file = daemon_registry_dir().join(format!("{}.json", info.pid));
    assert!(
        registry_file.is_file(),
        "expected daemon registry file at {}",
        registry_file.display()
    );

    // 1. Four parallel agents edit disjoint functions in the SAME file concurrently.
    let mut handles = Vec::new();
    for i in 1..=4usize {
        let daemon_info = info.clone();
        handles.push(tokio::spawn(async move {
            let (mut reader, mut writer, _session) =
                connect_daemon(&daemon_info).await.expect("connect");

            let init = send_rpc(
                &mut reader,
                &mut writer,
                &json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "initialize",
                    "params": {
                        "clientInfo": { "name": format!("agent{i}") }
                    }
                }),
            )
            .await;
            assert!(init.get("result").is_some(), "initialize failed: {init}");

            let patch = send_rpc(
                &mut reader,
                &mut writer,
                &json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "tools/call",
                    "params": {
                        "name": "facet_patch",
                        "arguments": {
                            "target": format!("f{i}"),
                            "replace": [{
                                "old": format!("return {i};"),
                                "new": format!("return {i}0;")
                            }],
                            "auto_commit": true
                        }
                    }
                }),
            )
            .await;
            let status = patch["result"]["structuredContent"]["status"]
                .as_str()
                .unwrap_or("");
            assert_eq!(
                status, "COMMITTED",
                "agent{i} disjoint parallel commit failed: {patch}"
            );
        }));
    }
    for h in handles {
        h.await.expect("parallel task panicked");
    }

    let after_parallel = std::fs::read_to_string(&billing_path).expect("read billing.ts");
    for i in 1..=4usize {
        assert!(
            after_parallel.contains(&format!("return {i}0;")),
            "missing return {i}0; in:\n{after_parallel}"
        );
    }

    // 2. Write-write SSI conflict between two concurrent sessions targeting `f1`.
    {
        let (mut r_a, mut w_a, _) = connect_daemon(&info).await.expect("connect A");
        let (mut r_b, mut w_b, _) = connect_daemon(&info).await.expect("connect B");

        send_rpc(
            &mut r_a,
            &mut w_a,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": { "clientInfo": { "name": "agentA" } }
            }),
        )
        .await;
        send_rpc(
            &mut r_b,
            &mut w_b,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": { "clientInfo": { "name": "agentB" } }
            }),
        )
        .await;

        let mount_a = send_rpc(
            &mut r_a,
            &mut w_a,
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": { "name": "facet_mount", "arguments": { "target": "f1" } }
            }),
        )
        .await;
        let mount_b = send_rpc(
            &mut r_b,
            &mut w_b,
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": { "name": "facet_mount", "arguments": { "target": "f1" } }
            }),
        )
        .await;

        let tx_a = mount_a["result"]["structuredContent"]["tx_id"]
            .as_str()
            .expect("tx_a")
            .to_owned();
        let anchor_a = mount_a["result"]["structuredContent"]["anchors"]
            .as_array()
            .expect("anchors a")[0]["id"]
            .as_str()
            .expect("anchor_a id")
            .to_owned();
        let tx_b = mount_b["result"]["structuredContent"]["tx_id"]
            .as_str()
            .expect("tx_b")
            .to_owned();
        let anchor_b = mount_b["result"]["structuredContent"]["anchors"]
            .as_array()
            .expect("anchors b")[0]["id"]
            .as_str()
            .expect("anchor_b id")
            .to_owned();

        let stage_a = send_rpc(
            &mut r_a,
            &mut w_a,
            &json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "facet_stage",
                    "arguments": {
                        "tx_id": tx_a,
                        "patches": [{
                            "id": anchor_a,
                            "replace": [{ "old": "return 10;", "new": "return 100;" }]
                        }],
                        "verify": false,
                        "auto_commit": false
                    }
                }
            }),
        )
        .await;
        assert_eq!(
            stage_a["result"]["structuredContent"]["status"],
            "READY_TO_COMMIT"
        );

        let stage_b = send_rpc(
            &mut r_b,
            &mut w_b,
            &json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "facet_stage",
                    "arguments": {
                        "tx_id": tx_b,
                        "patches": [{
                            "id": anchor_b,
                            "replace": [{ "old": "return 10;", "new": "return 999;" }]
                        }],
                        "verify": false,
                        "auto_commit": false
                    }
                }
            }),
        )
        .await;
        assert_eq!(
            stage_b["result"]["structuredContent"]["status"],
            "READY_TO_COMMIT"
        );

        let commit_a = send_rpc(
            &mut r_a,
            &mut w_a,
            &json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": { "name": "facet_commit", "arguments": { "tx_id": tx_a } }
            }),
        )
        .await;
        assert_eq!(
            commit_a["result"]["structuredContent"]["status"],
            "COMMITTED"
        );

        let commit_b = send_rpc(
            &mut r_b,
            &mut w_b,
            &json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": { "name": "facet_commit", "arguments": { "tx_id": tx_b } }
            }),
        )
        .await;
        assert_eq!(
            commit_b["result"]["structuredContent"]["status"], "SSI_CONFLICT",
            "expected SSI_CONFLICT on overlapping anchor commit: {commit_b}"
        );
    }

    // Wait for B's disconnected tx to drain before testing Client C cleanly.
    wait_for_zero_active_txs(&info).await;

    // 3. Session identity + disconnect reaping: Client C mounts `f2` without `agent_id` and drops.
    {
        let (mut r_c, mut w_c, _) = connect_daemon(&info).await.expect("connect C");
        send_rpc(
            &mut r_c,
            &mut w_c,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": { "clientInfo": { "name": "agent9" } }
            }),
        )
        .await;
        let mount_c = send_rpc(
            &mut r_c,
            &mut w_c,
            &json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": { "name": "facet_mount", "arguments": { "target": "f2" } }
            }),
        )
        .await;
        assert!(mount_c["result"]["structuredContent"]["tx_id"].is_string());

        // Inspect active tx via facet_status to verify per-session agent identity.
        let status = daemon_request(
            &info,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": { "name": "facet_status", "arguments": {} }
            }),
        )
        .await
        .expect("facet_status");
        let active = status["result"]["structuredContent"]["active_transactions"]
            .as_array()
            .expect("active_transactions array");
        assert_eq!(active.len(), 1);
        let agent_id = active[0]["agent_id"].as_str().expect("agent_id");
        assert!(
            agent_id.starts_with("agent9-"),
            "expected session-derived agent_id starting with `agent9-`, got `{agent_id}`"
        );
        assert_ne!(agent_id, "mcp-agent");

        // Drop Client C without committing or aborting.
        drop((r_c, w_c));
    }

    wait_for_zero_active_txs(&info).await;

    // 4. Clean shutdown removes daemon.json and terminates daemon task.
    let shut = daemon_request(
        &info,
        &json!({ "jsonrpc": "2.0", "id": 99, "method": "facet/shutdown", "params": {} }),
    )
    .await
    .expect("shutdown request");
    assert_eq!(shut["result"]["status"], "shutting_down");

    let daemon_res = tokio::time::timeout(Duration::from_secs(5), daemon_task)
        .await
        .expect("daemon should exit within 5s")
        .expect("daemon task join");
    assert!(daemon_res.is_ok(), "daemon returned error: {daemon_res:?}");
    assert!(
        !daemon_info_path(root).exists(),
        "daemon.json should be removed on clean shutdown"
    );
    assert!(
        !registry_file.exists(),
        "daemon registry entry should be removed on clean shutdown"
    );
    std::env::remove_var("FACET_DAEMON_REGISTRY_DIR");
}

async fn wait_for_zero_active_txs(info: &facet_mcp::DaemonInfo) {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let status = daemon_request(
            info,
            &json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": { "name": "facet_status", "arguments": {} }
            }),
        )
        .await
        .expect("facet_status");
        let active = status["result"]["structuredContent"]["active_transactions"]
            .as_array()
            .expect("active_transactions");
        if active.is_empty() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for disconnected session txs to reap; remaining: {active:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}
