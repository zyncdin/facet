//! Long tool calls as tasks: the `io.modelcontextprotocol/tasks` extension of protocol
//! revision 2026-07-28.
//!
//! A call that may run a compiler or tests is answered directly when it finishes within
//! `verify.task_after_ms`. When it does not, and the client declared the extension on that
//! request, the answer is a task: the call keeps running, `tasks/get` reports on it and
//! carries its result once it is done, and `tasks/cancel` stops it.

use facet_graph::PolyglotGraph;
use facet_mcp::FacetMcpHandler;
use facet_mvcc::MvccCoordinator;
use facet_policy::{FacetConfig, PolicyEngine};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const TASKS: &str = "io.modelcontextprotocol/tasks";

/// A server over one in-memory TypeScript file, with `verify.task_after_ms` set.
fn handler(task_after_ms: Option<u64>) -> FacetMcpHandler {
    let files: BTreeMap<String, String> = BTreeMap::from([(
        "src/cart.ts".to_owned(),
        "export function total(n: number) {\n  return n + 1\n}\n".to_owned(),
    )]);
    let mut config = FacetConfig::default();
    if let Some(threshold) = task_after_ms {
        config.verify.task_after_ms = threshold;
    }
    let policy = PolicyEngine::new(config).expect("policy");
    let graph = PolyglotGraph::build_from_files(files, &policy).expect("graph");
    let coord = Arc::new(Mutex::new(MvccCoordinator::in_memory(graph, policy)));
    FacetMcpHandler::new(PathBuf::from("."), coord)
}

/// The `_meta` of a 2026-07-28 request from a client that does or does not handle tasks.
fn meta(with_tasks: bool) -> Value {
    let capabilities = if with_tasks {
        json!({ "extensions": { TASKS: {} } })
    } else {
        json!({})
    };
    json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": capabilities,
        "io.modelcontextprotocol/clientInfo": { "name": "test-client", "version": "1.0.0" }
    })
}

/// Sends `method` with `params` as a client of revision 2026-07-28.
fn send(handler: &FacetMcpHandler, method: &str, mut params: Value, with_tasks: bool) -> Value {
    params["_meta"] = meta(with_tasks);
    handler
        .handle_rpc(&json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params }))
        .expect("a response")
}

fn call(handler: &FacetMcpHandler, tool: &str, arguments: Value, with_tasks: bool) -> Value {
    send(
        handler,
        "tools/call",
        json!({ "name": tool, "arguments": arguments }),
        with_tasks,
    )
}

/// Mounts `total` and returns the transaction to run `facet_test` on. The fixture has no
/// tests, so `facet_test` answers `NO_LINKED_TESTS` without starting a runner.
fn mounted_tx(handler: &FacetMcpHandler) -> String {
    let mounted = call(handler, "facet_mount", json!({ "target": "total" }), false);
    mounted["result"]["structuredContent"]["tx_id"]
        .as_str()
        .unwrap_or_else(|| panic!("no tx_id in {mounted}"))
        .to_owned()
}

/// Polls `tasks/get` until the task leaves `working`, and returns its last report.
fn settled(handler: &FacetMcpHandler, task_id: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let report = send(handler, "tasks/get", json!({ "taskId": task_id }), true);
        let status = report["result"]["status"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        if status != "working" {
            return report;
        }
        assert!(
            Instant::now() < deadline,
            "the task never settled: {report}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_long_tool_call_becomes_a_task_whose_result_is_read_with_tasks_get() {
    let handler = handler(Some(0));
    let tx_id = mounted_tx(&handler);

    let created = call(&handler, "facet_test", json!({ "tx_id": tx_id }), true);

    let task = &created["result"];
    assert_eq!(task["resultType"], "task", "{created}");
    assert_eq!(task["status"], "working");
    let task_id = task["taskId"].as_str().expect("taskId");
    assert!(
        task_id.len() >= 32,
        "a task id must not be guessable: {task_id}"
    );
    for timestamp in ["createdAt", "lastUpdatedAt"] {
        let text = task[timestamp].as_str().expect(timestamp);
        assert!(
            text.ends_with('Z') && text.contains('T'),
            "{timestamp}: {text}"
        );
    }
    assert!(task["ttlMs"].as_u64().is_some_and(|ttl| ttl > 0), "{task}");
    assert!(
        task["pollIntervalMs"].as_u64().is_some_and(|ms| ms > 0),
        "{task}"
    );

    let done = settled(&handler, task_id);
    let report = &done["result"];
    assert_eq!(report["resultType"], "complete", "{done}");
    assert_eq!(report["status"], "completed");
    assert_eq!(report["taskId"], task_id);
    assert_eq!(report["result"]["isError"], false);
    // The result a task carries is a result like any other, and says so.
    assert_eq!(report["result"]["resultType"], "complete", "{done}");
    assert_eq!(
        report["result"]["structuredContent"]["status"],
        "NO_LINKED_TESTS"
    );
}

#[test]
fn a_call_that_finishes_within_the_threshold_is_answered_directly() {
    // The default threshold is far longer than this call takes.
    let handler = handler(None);
    let tx_id = mounted_tx(&handler);

    let answered = call(&handler, "facet_test", json!({ "tx_id": tx_id }), true);

    let result = &answered["result"];
    assert_eq!(result["resultType"], "complete", "{answered}");
    assert!(result.get("taskId").is_none(), "{answered}");
    assert_eq!(result["structuredContent"]["status"], "NO_LINKED_TESTS");
}

#[test]
fn a_client_that_did_not_declare_tasks_never_gets_one() {
    let handler = handler(Some(0));
    let tx_id = mounted_tx(&handler);

    let stateless = call(&handler, "facet_test", json!({ "tx_id": tx_id }), false);
    let after_handshake = handler
        .handle_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "facet_test", "arguments": { "tx_id": tx_id } }
        }))
        .expect("a response");

    for answered in [stateless, after_handshake] {
        assert!(answered["result"].get("taskId").is_none(), "{answered}");
        assert_eq!(
            answered["result"]["structuredContent"]["status"],
            "NO_LINKED_TESTS"
        );
    }
}

#[test]
fn a_tool_that_cannot_run_long_is_never_a_task() {
    let handler = handler(Some(0));

    let answered = call(&handler, "facet_query", json!({ "pattern": "total" }), true);

    assert_eq!(answered["result"]["resultType"], "complete", "{answered}");
    assert!(answered["result"].get("taskId").is_none(), "{answered}");
}

#[test]
fn discover_declares_the_tasks_extension() {
    let discovered = send(&handler(None), "server/discover", json!({}), false);

    assert!(
        discovered["result"]["capabilities"]["extensions"][TASKS].is_object(),
        "{discovered}"
    );
}

#[test]
fn the_task_methods_are_refused_to_a_client_that_did_not_declare_the_extension() {
    let handler = handler(Some(0));

    for method in ["tasks/get", "tasks/update", "tasks/cancel"] {
        let refused = send(&handler, method, json!({ "taskId": "task_x" }), false);

        assert_eq!(refused["error"]["code"], -32021, "{method}: {refused}");
        assert!(
            refused["error"]["data"]["requiredCapabilities"]["extensions"][TASKS].is_object(),
            "{method}: {refused}"
        );
    }
}

#[test]
fn a_task_that_does_not_exist_is_an_invalid_parameter() {
    let handler = handler(Some(0));

    for method in ["tasks/get", "tasks/update", "tasks/cancel"] {
        let refused = send(&handler, method, json!({ "taskId": "task_unknown" }), true);

        assert_eq!(refused["error"]["code"], -32602, "{method}: {refused}");
    }
}

#[test]
fn a_call_that_ends_in_a_protocol_error_is_a_failed_task_that_carries_the_error() {
    let handler = handler(Some(0));

    // `facet_test` without its transaction is an invalid call.
    let created = call(&handler, "facet_test", json!({}), true);
    let task_id = created["result"]["taskId"]
        .as_str()
        .expect("taskId")
        .to_owned();
    let done = settled(&handler, &task_id);

    assert_eq!(done["result"]["status"], "failed", "{done}");
    assert_eq!(done["result"]["error"]["code"], -32602);
    assert!(done["result"].get("result").is_none(), "{done}");
}

#[test]
fn tasks_update_is_acknowledged_for_a_task_that_waits_for_nothing() {
    let handler = handler(Some(0));
    let tx_id = mounted_tx(&handler);
    let created = call(&handler, "facet_test", json!({ "tx_id": tx_id }), true);
    let task_id = created["result"]["taskId"].as_str().expect("taskId");

    let acknowledged = send(
        &handler,
        "tasks/update",
        json!({ "taskId": task_id, "inputResponses": {} }),
        true,
    );

    assert_eq!(
        acknowledged["result"]["resultType"], "complete",
        "{acknowledged}"
    );
}

const CRATE_MANIFEST: &str =
    "[package]\nname = \"task_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
const CRATE_LIB: &str = "pub fn double(n: i32) -> i32 {\n    n * 2\n}\n";

#[test]
fn a_cancelled_compiler_check_stops_and_commits_nothing() {
    let repo = tempfile::tempdir().expect("repo tempdir");
    let shadow = tempfile::tempdir().expect("shadow tempdir");
    std::fs::create_dir_all(repo.path().join(".facet")).expect("mkdir .facet");
    std::fs::create_dir_all(repo.path().join("src")).expect("mkdir src");
    std::fs::write(repo.path().join("Cargo.toml"), CRATE_MANIFEST).expect("manifest");
    std::fs::write(repo.path().join("src/lib.rs"), CRATE_LIB).expect("lib");
    let mut config = FacetConfig::default();
    config.verify.task_after_ms = 0;
    config.verify.shadow_dir = Some(shadow.path().to_string_lossy().into_owned());
    let policy = PolicyEngine::new(config).expect("policy");
    let coord = MvccCoordinator::open_repo(repo.path().to_path_buf(), policy).expect("open_repo");
    let handler = FacetMcpHandler::new(repo.path().to_path_buf(), Arc::new(Mutex::new(coord)));

    let created = call(
        &handler,
        "facet_patch",
        json!({
            "target": "double",
            "replace": [{ "old": "n * 2", "new": "n + n" }],
            "compiler_check": true
        }),
        true,
    );
    let task_id = created["result"]["taskId"]
        .as_str()
        .unwrap_or_else(|| panic!("not a task: {created}"))
        .to_owned();
    let cancelled = send(&handler, "tasks/cancel", json!({ "taskId": task_id }), true);
    let done = settled(&handler, &task_id);

    assert_eq!(cancelled["result"]["resultType"], "complete", "{cancelled}");
    assert_eq!(done["result"]["status"], "cancelled", "{done}");
    assert!(done["result"].get("result").is_none(), "{done}");
    assert_eq!(
        std::fs::read_to_string(repo.path().join("src/lib.rs")).expect("read lib"),
        CRATE_LIB,
        "a cancelled call must not write"
    );
    let status = call(&handler, "facet_status", json!({}), false);
    assert_eq!(
        status["result"]["structuredContent"]["active_transactions"]
            .as_array()
            .map(Vec::len),
        Some(0),
        "the transaction the call opened must be closed: {status}"
    );
}

const CART: &str = "export function total(n: number) {\n  return n + 1\n}\n";

/// A test that would run for a minute if nothing stopped it.
const SLOW_TEST: &str = "import { expect, test } from 'bun:test'
import { total } from '../src/cart'

test('total, eventually', async () => {
  await new Promise((resolve) => setTimeout(resolve, 60000))
  expect(total(2)).toBe(3)
}, 120000)
";

/// A server over a TypeScript project on disk whose only test takes a minute, with every long
/// call handed back as a task at once. `None` (with a note) where `bun` is not installed.
fn slow_project() -> Option<(tempfile::TempDir, FacetMcpHandler)> {
    if std::process::Command::new("bun")
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("skipped: `bun` is not installed");
        return None;
    }
    let repo = tempfile::tempdir().expect("repo tempdir");
    for (path, text) in [("src/cart.ts", CART), ("test/cart.test.ts", SLOW_TEST)] {
        let file = repo.path().join(path);
        std::fs::create_dir_all(file.parent().expect("parent")).expect("mkdir");
        std::fs::write(file, text).expect("write fixture file");
    }
    std::fs::create_dir_all(repo.path().join(".facet")).expect("mkdir .facet");
    let mut config = FacetConfig::default();
    config.verify.task_after_ms = 0;
    let policy = PolicyEngine::new(config).expect("policy");
    let coord = MvccCoordinator::open_repo(repo.path().to_path_buf(), policy).expect("open_repo");
    let handler = FacetMcpHandler::new(repo.path().to_path_buf(), Arc::new(Mutex::new(coord)));
    Some((repo, handler))
}

/// Cancels the task once its runner has had time to start, and returns how the task ended
/// with the time that took.
fn cancel_and_settle(handler: &FacetMcpHandler, created: &Value) -> (Value, Duration) {
    let task_id = created["result"]["taskId"]
        .as_str()
        .unwrap_or_else(|| panic!("not a task: {created}"))
        .to_owned();
    std::thread::sleep(Duration::from_millis(1500));
    let cancelled_at = Instant::now();
    send(handler, "tasks/cancel", json!({ "taskId": task_id }), true);
    let done = settled(handler, &task_id);
    (done, cancelled_at.elapsed())
}

#[test]
fn cancelling_a_test_run_stops_the_runner() {
    let Some((_repo, handler)) = slow_project() else {
        return;
    };
    let tx_id = mounted_tx(&handler);

    let created = call(&handler, "facet_test", json!({ "tx_id": tx_id }), true);
    let (done, took) = cancel_and_settle(&handler, &created);

    assert_eq!(done["result"]["status"], "cancelled", "{done}");
    assert!(
        took < Duration::from_secs(15),
        "the runner must stop near the cancellation, took {took:?}"
    );
}

#[test]
fn cancelling_a_stage_that_is_running_tests_commits_nothing() {
    let Some((repo, handler)) = slow_project() else {
        return;
    };
    let tx_id = mounted_tx(&handler);

    let created = call(
        &handler,
        "facet_stage",
        json!({
            "tx_id": tx_id,
            "patches": [{ "id": "total", "replace": [{ "old": "n + 1", "new": "n + 2" }] }],
            "run_tests": true,
            "auto_commit": true
        }),
        true,
    );
    let (done, took) = cancel_and_settle(&handler, &created);

    assert_eq!(done["result"]["status"], "cancelled", "{done}");
    assert!(took < Duration::from_secs(15), "took {took:?}");
    assert_eq!(
        std::fs::read_to_string(repo.path().join("src/cart.ts")).expect("read cart"),
        CART,
        "a cancelled call must not write"
    );
}
