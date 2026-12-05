//! A request its client no longer waits for is stopped. Over a line transport the client says
//! so with `notifications/cancelled`; what the request runs ends, and it is not answered.

use facet_mcp::{serve_lines, FacetMcpHandler, SessionCtx};
use facet_mvcc::MvccCoordinator;
use facet_policy::{FacetConfig, PolicyEngine};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, ReadHalf, WriteHalf};

const CART: &str = "export function total(n: number) {\n  return n + 1\n}\n";

/// A server over a TypeScript project on disk whose only test writes `started`, waits three
/// seconds and writes `finished`. `None` (with a note) where `bun` is not installed.
fn slow_project(markers: &Path) -> Option<(tempfile::TempDir, FacetMcpHandler)> {
    if std::process::Command::new("bun")
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("skipped: `bun` is not installed");
        return None;
    }
    let marker = |name: &str| {
        serde_json::to_string(&markers.join(name).to_string_lossy()).expect("a string literal")
    };
    let test = format!(
        concat!(
            "import {{ expect, test }} from 'bun:test'\n",
            "import {{ writeFileSync }} from 'node:fs'\n",
            "import {{ total }} from '../src/cart'\n",
            "\n",
            "test('total', async () => {{\n",
            "  writeFileSync({started}, '')\n",
            "  await new Promise((resolve) => setTimeout(resolve, 3000))\n",
            "  writeFileSync({finished}, '')\n",
            "  expect(total(2)).toBe(3)\n",
            "}}, 60000)\n",
        ),
        started = marker("started"),
        finished = marker("finished"),
    );
    let repo = tempfile::tempdir().expect("repo tempdir");
    for (path, text) in [("src/cart.ts", CART), ("test/cart.test.ts", test.as_str())] {
        let file = repo.path().join(path);
        std::fs::create_dir_all(file.parent().expect("parent")).expect("mkdir");
        std::fs::write(file, text).expect("write fixture file");
    }
    std::fs::create_dir_all(repo.path().join(".facet")).expect("mkdir .facet");
    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
    let coord = MvccCoordinator::open_repo(repo.path().to_path_buf(), policy).expect("open_repo");
    let handler = FacetMcpHandler::new(repo.path().to_path_buf(), Arc::new(Mutex::new(coord)));
    Some((repo, handler))
}

/// One client connection served by `serve_lines` over an in-memory pipe.
struct Client {
    reader: BufReader<ReadHalf<DuplexStream>>,
    writer: WriteHalf<DuplexStream>,
}

impl Client {
    fn connect(handler: &FacetMcpHandler) -> Self {
        let (client_side, server_side) = tokio::io::duplex(256 * 1024);
        let (server_read, server_write) = tokio::io::split(server_side);
        let (client_read, client_write) = tokio::io::split(client_side);
        let handler = handler.clone();
        tokio::spawn(async move {
            let session = Arc::new(SessionCtx::new());
            let _ = serve_lines(server_read, server_write, handler, session, None).await;
        });
        Self {
            reader: BufReader::new(client_read),
            writer: client_write,
        }
    }

    async fn send(&mut self, message: Value) {
        let line = format!("{message}\n");
        self.writer.write_all(line.as_bytes()).await.expect("write");
        self.writer.flush().await.expect("flush");
    }

    async fn next_message(&mut self, wait: Duration) -> Option<Value> {
        let mut line = String::new();
        match tokio::time::timeout(wait, self.reader.read_line(&mut line)).await {
            Ok(Ok(read)) if read > 0 => Some(serde_json::from_str(line.trim()).expect("json line")),
            _ => None,
        }
    }

    fn call(id: u64, tool: &str, arguments: Value) -> Value {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": tool, "arguments": arguments }
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancelled_request_stops_what_it_runs_and_is_not_answered() {
    let markers = tempfile::tempdir().expect("markers tempdir");
    let Some((_repo, handler)) = slow_project(markers.path()) else {
        return;
    };
    let mut client = Client::connect(&handler);
    client
        .send(Client::call(1, "facet_mount", json!({ "target": "total" })))
        .await;
    let mounted = client
        .next_message(Duration::from_secs(30))
        .await
        .expect("the mount is answered");
    let tx_id = mounted["result"]["structuredContent"]["tx_id"].clone();

    client
        .send(Client::call(2, "facet_test", json!({ "tx_id": tx_id })))
        .await;
    let waiting_since = Instant::now();
    while !markers.path().join("started").exists() {
        assert!(
            waiting_since.elapsed() < Duration::from_secs(60),
            "the test run never started"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    client
        .send(json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": { "requestId": 2, "reason": "the user interrupted the call" }
        }))
        .await;

    let answer = client.next_message(Duration::from_millis(4500)).await;
    assert!(
        answer.is_none(),
        "a cancelled request is not answered: {answer:?}"
    );
    assert!(
        !markers.path().join("finished").exists(),
        "the test run went on after its request was cancelled"
    );

    // The connection goes on serving.
    client
        .send(Client::call(3, "facet_status", json!({})))
        .await;
    let status = client
        .next_message(Duration::from_secs(30))
        .await
        .expect("a later request is answered");
    assert_eq!(status["id"], 3, "{status}");
    assert_eq!(status["result"]["isError"], false, "{status}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelling_a_request_that_is_not_running_changes_nothing() {
    let markers = tempfile::tempdir().expect("markers tempdir");
    let Some((_repo, handler)) = slow_project(markers.path()) else {
        return;
    };
    let mut client = Client::connect(&handler);

    client
        .send(json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": { "requestId": 2 }
        }))
        .await;
    client
        .send(Client::call(2, "facet_status", json!({})))
        .await;

    let status = client
        .next_message(Duration::from_secs(30))
        .await
        .expect("a request sent after the notification is answered");
    assert_eq!(status["id"], 2, "{status}");
}
