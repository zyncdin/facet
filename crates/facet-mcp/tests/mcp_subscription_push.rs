//! `subscriptions/listen` must lead to real `notifications/resources/updated` pushes when a
//! peer commit invalidates something the subscribed slice read.

use facet_graph::PolyglotGraph;
use facet_mcp::{serve_lines, FacetMcpHandler, SessionCtx};
use facet_mvcc::MvccCoordinator;
use facet_policy::{FacetConfig, PolicyEngine};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, ReadHalf, WriteHalf};

fn handler() -> FacetMcpHandler {
    let mut files = BTreeMap::new();
    files.insert(
        "src/status.ts".to_owned(),
        "export type InvoiceStatus = \"draft\" | \"paid\";\n".to_owned(),
    );
    files.insert(
        "src/report.ts".to_owned(),
        concat!(
            "import type { InvoiceStatus } from \"./status.js\";\n",
            "\n",
            "export function formatStatus(status: InvoiceStatus): string {\n",
            "  switch (status) {\n",
            "    case \"draft\": return \"Draft\";\n",
            "    case \"paid\": return \"Paid\";\n",
            "  }\n",
            "}\n",
        )
        .to_owned(),
    );
    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
    let graph = PolyglotGraph::build_from_files(files, &policy).expect("graph");
    let coord = Arc::new(Mutex::new(MvccCoordinator::in_memory(graph, policy)));
    FacetMcpHandler::new(PathBuf::from("."), coord)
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
            let _ = serve_lines(
                server_read,
                server_write,
                handler,
                Arc::new(SessionCtx::new()),
                None,
            )
            .await;
        });
        Self {
            reader: BufReader::new(client_read),
            writer: client_write,
        }
    }

    async fn next_message(&mut self, wait: Duration) -> Option<Value> {
        let mut line = String::new();
        match tokio::time::timeout(wait, self.reader.read_line(&mut line)).await {
            Ok(Ok(n)) if n > 0 => Some(serde_json::from_str(line.trim()).expect("json line")),
            _ => None,
        }
    }

    async fn request(&mut self, id: u64, method: &str, params: Value) -> Value {
        let req = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        let payload = format!("{}\n", serde_json::to_string(&req).expect("serialize"));
        self.writer
            .write_all(payload.as_bytes())
            .await
            .expect("write");
        self.writer.flush().await.expect("flush");
        loop {
            let msg = self
                .next_message(Duration::from_secs(10))
                .await
                .unwrap_or_else(|| panic!("no response to `{method}`"));
            if msg["id"] == json!(id) {
                return msg;
            }
        }
    }

    async fn tool(&mut self, id: u64, name: &str, arguments: Value) -> Value {
        let resp = self
            .request(
                id,
                "tools/call",
                json!({ "name": name, "arguments": arguments }),
            )
            .await;
        assert!(resp.get("error").is_none(), "`{name}` failed: {resp}");
        resp["result"]["structuredContent"].clone()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_peer_commit_that_invalidates_a_subscribed_slice_is_pushed_to_the_subscriber() {
    let handler = handler();
    let mut reader_agent = Client::connect(&handler);
    let mut bystander = Client::connect(&handler);
    let mut writer_agent = Client::connect(&handler);

    // The reader mounts `formatStatus`, which reads the members of `InvoiceStatus`.
    let mount = reader_agent
        .tool(
            1,
            "facet_mount",
            json!({ "target": "formatStatus", "depth": 1 }),
        )
        .await;
    let slice_uri = mount["slice_uri"].as_str().expect("slice_uri").to_owned();
    let reader_tx = mount["tx_id"].as_str().expect("tx_id").to_owned();

    let ack = reader_agent
        .request(
            2,
            "subscriptions/listen",
            json!({ "notifications": { "resourceSubscriptions": [slice_uri] } }),
        )
        .await;
    let subscription_id = ack["result"]["_meta"]["io.modelcontextprotocol/subscriptionId"]
        .as_str()
        .expect("subscription id")
        .to_owned();

    // A peer adds an enum member and commits.
    let peer_mount = writer_agent
        .tool(
            1,
            "facet_mount",
            json!({ "target": "InvoiceStatus", "depth": 0 }),
        )
        .await;
    let status_id = peer_mount["anchors"]
        .as_array()
        .expect("anchors")
        .iter()
        .find(|a| {
            a["anchor"]
                .as_str()
                .unwrap_or("")
                .ends_with("#InvoiceStatus")
        })
        .and_then(|a| a["id"].as_str())
        .expect("InvoiceStatus id")
        .to_owned();
    let committed = writer_agent
        .tool(
            2,
            "facet_stage",
            json!({
                "tx_id": peer_mount["tx_id"],
                "patches": [{
                    "id": status_id,
                    "replace": [{ "old": "\"paid\";", "new": "\"paid\" | \"disputed\";" }]
                }],
                "verify": false,
                "auto_commit": true
            }),
        )
        .await;
    assert_eq!(committed["status"], "COMMITTED", "{committed}");

    let pushed = reader_agent
        .next_message(Duration::from_secs(5))
        .await
        .expect("the subscriber must be told that its slice went stale");
    assert_eq!(
        pushed["method"], "notifications/resources/updated",
        "{pushed}"
    );
    assert!(
        pushed.get("id").is_none(),
        "a notification carries no id: {pushed}"
    );
    assert_eq!(pushed["params"]["uri"], json!(slice_uri));
    assert_eq!(
        pushed["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"],
        json!(subscription_id)
    );
    assert_eq!(pushed["params"]["_meta"]["io.facet/txId"], json!(reader_tx));

    // A connection that never subscribed stays quiet.
    assert!(
        bystander
            .next_message(Duration::from_millis(600))
            .await
            .is_none(),
        "unsubscribed connections must not receive pushes"
    );
}

/// A peer adds a member to `InvoiceStatus` and commits, which makes stale what every slice
/// that read the type had seen.
async fn peer_adds_a_member(peer: &mut Client) {
    let mount = peer
        .tool(
            1,
            "facet_mount",
            json!({ "target": "InvoiceStatus", "depth": 0 }),
        )
        .await;
    let committed = peer
        .tool(
            2,
            "facet_stage",
            json!({
                "tx_id": mount["tx_id"],
                "patches": [{
                    "id": "InvoiceStatus",
                    "replace": [{ "old": "\"paid\";", "new": "\"paid\" | \"disputed\";" }]
                }],
                "verify": false,
                "auto_commit": true
            }),
        )
        .await;
    assert_eq!(committed["status"], "COMMITTED", "{committed}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_resource_subscribed_to_after_initialize_is_pushed_until_it_is_unsubscribed_from() {
    let handler = handler();
    let mut subscriber = Client::connect(&handler);
    let mut leaver = Client::connect(&handler);
    let mut peer = Client::connect(&handler);

    // Both mount `formatStatus`, which reads the members of `InvoiceStatus`, and subscribe to
    // their slice the way the revisions with a handshake do.
    let mut slices = Vec::new();
    for client in [&mut subscriber, &mut leaver] {
        let mount = client
            .tool(
                1,
                "facet_mount",
                json!({ "target": "formatStatus", "depth": 1 }),
            )
            .await;
        let slice_uri = mount["slice_uri"].as_str().expect("slice_uri").to_owned();
        let subscribed = client
            .request(2, "resources/subscribe", json!({ "uri": slice_uri }))
            .await;
        assert_eq!(subscribed["result"], json!({}), "{subscribed}");
        slices.push(slice_uri);
    }
    let left = leaver
        .request(3, "resources/unsubscribe", json!({ "uri": slices[1] }))
        .await;
    assert_eq!(left["result"], json!({}), "{left}");

    peer_adds_a_member(&mut peer).await;

    let pushed = subscriber
        .next_message(Duration::from_secs(5))
        .await
        .expect("the subscriber must be told that its slice went stale");
    assert_eq!(
        pushed["method"], "notifications/resources/updated",
        "{pushed}"
    );
    assert_eq!(pushed["params"]["uri"], json!(slices[0]));
    assert!(
        leaver
            .next_message(Duration::from_millis(600))
            .await
            .is_none(),
        "a resource that was unsubscribed from must stay quiet"
    );
}
