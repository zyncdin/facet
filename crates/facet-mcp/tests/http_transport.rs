//! The Streamable HTTP transport, spoken to over a real socket.
//!
//! Every JSON-RPC message is its own `POST /mcp`. A request of revision 2026-07-28 mirrors its
//! revision, method and name into headers that the server holds to the body, and a refusal has
//! an HTTP status of its own. `subscriptions/listen` is answered with an event stream that
//! stays open, a connection dropped while a call runs stops the call, and a page of another
//! site is never served.

use facet_graph::PolyglotGraph;
use facet_mcp::{serve_http_on, FacetMcpHandler};
use facet_mvcc::MvccCoordinator;
use facet_policy::{FacetConfig, PolicyEngine};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const MODERN: &str = "2026-07-28";
const PROTOCOL_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const CLIENT_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
const CLIENT_INFO: &str = "io.modelcontextprotocol/clientInfo";
const SUBSCRIPTION_ID: &str = "io.modelcontextprotocol/subscriptionId";

/// A server over two in-memory TypeScript files, one of which reads a type of the other.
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

/// Starts the transport on a free local port.
async fn serve(handler: FacetMcpHandler) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local address");
    tokio::spawn(async move {
        let _ = serve_http_on(listener, handler).await;
    });
    addr
}

/// One POST to the MCP endpoint.
#[derive(Clone)]
struct Post {
    headers: Vec<(String, String)>,
    body: String,
}

impl Post {
    fn new(body: String) -> Self {
        Self {
            headers: Vec::new(),
            body,
        }
        .with("Content-Type", "application/json")
        .with("Accept", "application/json, text/event-stream")
    }

    /// A message of a revision that opens with `initialize`.
    fn legacy(version: &str, message: &Value) -> Self {
        Self::new(message.to_string()).with("MCP-Protocol-Version", version)
    }

    /// A request of revision 2026-07-28, with the headers that mirror its body.
    fn modern(method: &str, mut params: Value) -> Self {
        params["_meta"] = json!({
            PROTOCOL_VERSION: MODERN,
            CLIENT_CAPABILITIES: {},
            CLIENT_INFO: { "name": "test-client", "version": "1.0.0" }
        });
        let name = params
            .get("name")
            .or_else(|| params.get("uri"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let message = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        let post = Self::new(message.to_string())
            .with("MCP-Protocol-Version", MODERN)
            .with("Mcp-Method", method);
        match name {
            Some(name) => post.with("Mcp-Name", &name),
            None => post,
        }
    }

    /// A `tools/call` of revision 2026-07-28.
    fn tool(name: &str, arguments: Value) -> Self {
        Self::modern(
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
        )
    }

    /// Sets a header, in place of one of the same name.
    fn with(self, name: &str, value: &str) -> Self {
        let mut post = self.without(name);
        post.headers.push((name.to_owned(), value.to_owned()));
        post
    }

    fn without(mut self, name: &str) -> Self {
        self.headers
            .retain(|(have, _)| !have.eq_ignore_ascii_case(name));
        self
    }

    /// Changes the message in the body, leaving the headers as they are.
    fn message(mut self, change: impl FnOnce(&mut Value)) -> Self {
        let mut message: Value = serde_json::from_str(&self.body).expect("a JSON body");
        change(&mut message);
        self.body = message.to_string();
        self
    }

    /// Sends the request and leaves the connection open.
    async fn open(&self, addr: SocketAddr) -> TcpStream {
        let mut stream = TcpStream::connect(addr).await.expect("connect");
        let mut head = format!(
            "POST /mcp HTTP/1.1\r\nContent-Length: {}\r\n",
            self.body.len()
        );
        let names_host = |(name, _): &(String, String)| name.eq_ignore_ascii_case("host");
        if !self.headers.iter().any(names_host) {
            head.push_str(&format!("Host: {addr}\r\n"));
        }
        for (name, value) in &self.headers {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        head.push_str("\r\n");
        stream.write_all(head.as_bytes()).await.expect("write head");
        stream
            .write_all(self.body.as_bytes())
            .await
            .expect("write body");
        stream.flush().await.expect("flush");
        stream
    }

    /// Sends the request and reads the whole answer.
    async fn send(&self, addr: SocketAddr) -> Answer {
        let mut stream = self.clone().with("Connection", "close").open(addr).await;
        let mut raw = Vec::new();
        tokio::time::timeout(Duration::from_secs(60), stream.read_to_end(&mut raw))
            .await
            .expect("an answer in time")
            .expect("read the answer");
        Answer::parse(&String::from_utf8_lossy(&raw))
    }
}

/// What the server answered a POST with.
struct Answer {
    status: u16,
    /// Names in lower case.
    headers: Vec<(String, String)>,
    body: String,
}

impl Answer {
    fn parse(raw: &str) -> Self {
        let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((raw, ""));
        let mut lines = head.split("\r\n");
        let status = lines
            .next()
            .and_then(|line| line.split(' ').nth(1))
            .and_then(|code| code.parse().ok())
            .unwrap_or_else(|| panic!("no status line in {raw:?}"));
        let headers = lines
            .filter_map(|line| line.split_once(':'))
            .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_owned()))
            .collect();
        Self {
            status,
            headers,
            body: body.to_owned(),
        }
    }

    fn header(&self, name: &str) -> Option<&str> {
        let found = self.headers.iter().find(|(have, _)| have == name);
        found.map(|(_, value)| value.as_str())
    }

    /// The body as JSON; `Null` where it is none.
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }

    /// The JSON-RPC result of the answer; `Null` where it has none.
    fn result(&self) -> Value {
        self.json()["result"].clone()
    }

    fn error_code(&self) -> Option<i64> {
        self.json()["error"]["code"].as_i64()
    }

    /// The status with the JSON-RPC error code, the two things a refusal is told by.
    fn refusal(&self) -> (u16, Option<i64>) {
        (self.status, self.error_code())
    }
}

/// The event stream a request was answered with.
struct EventStream {
    stream: TcpStream,
    head: Answer,
    /// What was read of the stream and not yet taken as a message.
    unread: String,
}

impl EventStream {
    async fn open(post: &Post, addr: SocketAddr) -> Self {
        let mut stream = post.open(addr).await;
        let mut raw = String::new();
        loop {
            if let Some((head, rest)) = raw.split_once("\r\n\r\n") {
                return Self {
                    head: Answer::parse(head),
                    unread: rest.to_owned(),
                    stream,
                };
            }
            let mut chunk = [0u8; 4096];
            let read = tokio::time::timeout(Duration::from_secs(10), stream.read(&mut chunk))
                .await
                .expect("the head of an answer in time")
                .expect("read the head");
            assert!(read > 0, "the server closed before answering: {raw:?}");
            raw.push_str(&String::from_utf8_lossy(&chunk[..read]));
        }
    }

    /// The next JSON-RPC message of the stream; `None` when none comes within `wait`.
    async fn next_message(&mut self, wait: Duration) -> Option<Value> {
        let deadline = Instant::now() + wait;
        loop {
            if let Some(at) = self.unread.find("data:") {
                if let Some(length) = self.unread[at..].find('\n') {
                    let line: String = self.unread.drain(..=at + length).collect();
                    let data = line[at + "data:".len()..].trim();
                    return Some(serde_json::from_str(data).expect("one JSON message an event"));
                }
            }
            let left = deadline.checked_duration_since(Instant::now())?;
            let mut chunk = [0u8; 4096];
            match tokio::time::timeout(left, self.stream.read(&mut chunk)).await {
                Ok(Ok(read)) if read > 0 => {
                    self.unread
                        .push_str(&String::from_utf8_lossy(&chunk[..read]));
                }
                _ => return None,
            }
        }
    }

    /// Whether the server still holds the stream open.
    async fn is_open(&mut self) -> bool {
        let mut chunk = [0u8; 256];
        let read = tokio::time::timeout(Duration::from_millis(400), self.stream.read(&mut chunk));
        !matches!(read.await, Ok(Ok(0) | Err(_)))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_page_of_another_site_is_not_served() {
    let addr = serve(handler()).await;
    let list = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" });
    let requests = [
        Post::legacy("2025-11-25", &list),
        Post::tool("facet_status", json!({})),
    ];

    for request in requests {
        let foreign = request.clone().with("Origin", "http://evil.example");
        let foreign = foreign.send(addr).await;
        assert_eq!(foreign.status, 403, "{}", foreign.body);
        assert!(foreign.result().is_null(), "{}", foreign.body);

        // DNS rebinding: the page's own name leads to this machine.
        let rebound = request
            .clone()
            .with("Host", "evil.example:8080")
            .with("Origin", "http://evil.example:8080");
        assert_eq!(rebound.send(addr).await.status, 403);
        let renamed = request.clone().with("Host", "evil.example:8080");
        assert_eq!(renamed.send(addr).await.status, 403);

        let own = request.clone().with("Origin", &format!("http://{addr}"));
        let own = own.send(addr).await;
        assert_eq!(own.status, 200, "{}", own.body);
        assert!(!own.result().is_null(), "{}", own.body);

        let no_page = request.send(addr).await;
        assert_eq!(no_page.status, 200, "{}", no_page.body);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_notification_is_accepted_without_an_answer() {
    let addr = serve(handler()).await;
    let initialized = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
    // A message without an id is a notification, whatever its method names.
    let without_id = json!({ "jsonrpc": "2.0", "method": "tools/list" });
    let cancelled = Post::modern("notifications/cancelled", json!({ "requestId": "none" }))
        .message(|message| {
            message.as_object_mut().expect("an object").remove("id");
        });
    let notifications = [
        Post::legacy("2025-11-25", &initialized),
        Post::legacy("2025-11-25", &without_id),
        cancelled,
    ];

    for notification in notifications {
        let answer = notification.send(addr).await;

        assert_eq!((answer.status, answer.body.as_str()), (202, ""));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_response_sent_by_a_client_is_not_answered() {
    let addr = serve(handler()).await;
    let response = json!({ "jsonrpc": "2.0", "id": 77, "result": {} });

    let after_handshake = Post::legacy("2025-11-25", &response).send(addr).await;
    assert_eq!(
        (after_handshake.status, after_handshake.body.as_str()),
        (202, "")
    );

    // In revision 2026-07-28 a server sends no request, so a client has none to answer.
    let stateless = Post::legacy(MODERN, &response).send(addr).await;
    assert_eq!(stateless.status, 400, "{}", stateless.body);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_revision_the_server_does_not_speak_is_a_bad_request_that_lists_the_ones_it_does() {
    let addr = serve(handler()).await;
    let list = json!({ "jsonrpc": "2.0", "id": 78, "method": "tools/list" });

    let after_handshake = Post::legacy("1999-01-01", &list).send(addr).await;
    assert_eq!(after_handshake.status, 400, "{}", after_handshake.body);
    assert!(after_handshake.result().is_null());

    let stateless = Post::modern("tools/list", json!({}))
        .message(|message| message["params"]["_meta"][PROTOCOL_VERSION] = json!("2099-01-01"))
        .with("MCP-Protocol-Version", "2099-01-01")
        .send(addr)
        .await;
    assert_eq!(
        stateless.refusal(),
        (400, Some(-32022)),
        "{}",
        stateless.body
    );
    let supported = stateless.json()["error"]["data"]["supported"].clone();
    assert!(
        supported
            .as_array()
            .is_some_and(|all| all.contains(&json!(MODERN))),
        "{}",
        stateless.body
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_request_of_the_stateless_revision_has_an_http_status_of_its_own() {
    let addr = serve(handler()).await;

    let no_capabilities = Post::modern("tools/list", json!({})).message(|message| {
        let meta = message["params"]["_meta"].as_object_mut().expect("_meta");
        meta.remove(CLIENT_CAPABILITIES);
    });
    let no_capabilities = no_capabilities.send(addr).await;
    assert_eq!(no_capabilities.refusal(), (400, Some(-32602)));

    let needs_tasks = Post::modern("tasks/get", json!({ "taskId": "task_unknown" }));
    let needs_tasks = needs_tasks.send(addr).await;
    assert_eq!(needs_tasks.refusal(), (400, Some(-32021)));
    assert!(
        needs_tasks.json()["error"]["data"]["requiredCapabilities"].is_object(),
        "{}",
        needs_tasks.body
    );

    // The revision has neither a handshake nor a ping.
    for method in ["nope/nothing", "initialize", "ping"] {
        let unknown = Post::modern(method, json!({})).send(addr).await;
        assert_eq!(unknown.refusal(), (404, Some(-32601)), "`{method}`");
    }

    // What a tool refuses is the answer to a request that was served.
    let unknown_tool = Post::tool("facet_nothing", json!({})).send(addr).await;
    assert_eq!(unknown_tool.refusal(), (200, Some(-32602)));

    // The revisions with a handshake have no status for a method the server lacks.
    let unknown = json!({ "jsonrpc": "2.0", "id": 5, "method": "nope/nothing" });
    let after_handshake = Post::legacy("2025-11-25", &unknown).send(addr).await;
    assert_eq!(after_handshake.refusal(), (200, Some(-32601)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_headers_that_mirror_a_request_must_agree_with_its_body() {
    let addr = serve(handler()).await;
    let list = || Post::modern("tools/list", json!({}));
    let status = || Post::tool("facet_status", json!({}));
    let read = || {
        Post::modern(
            "resources/read",
            json!({ "uri": "facet://graph/entrypoints" }),
        )
    };
    let disagreeing = [
        (
            "another revision in the header",
            list().with("MCP-Protocol-Version", "2025-11-25"),
        ),
        ("no revision header", list().without("MCP-Protocol-Version")),
        ("no method header", list().without("Mcp-Method")),
        (
            "another method in the header",
            list().with("Mcp-Method", "resources/list"),
        ),
        (
            "no name header on a tool call",
            status().without("Mcp-Name"),
        ),
        (
            "another tool in the header",
            status().with("Mcp-Name", "facet_audit"),
        ),
        (
            "another tool in the header, encoded",
            status().with("Mcp-Name", "=?base64?ZmFjZXRfYXVkaXQ=?="),
        ),
        (
            "another resource in the header",
            read().with("Mcp-Name", "facet://graph/other"),
        ),
    ];

    for (what, request) in disagreeing {
        let answer = request.send(addr).await;

        assert_eq!(
            answer.refusal(),
            (400, Some(-32020)),
            "{what}: {}",
            answer.body
        );
    }

    // `facet_status`, in the form a name takes when it does not fit a header as it is.
    let encoded = status().with("Mcp-Name", "=?base64?ZmFjZXRfc3RhdHVz?=");
    let encoded = encoded.send(addr).await;
    assert_eq!(encoded.status, 200, "{}", encoded.body);
    assert_eq!(encoded.result()["isError"], false, "{}", encoded.body);

    // A request that names the stateless revision in its header alone is not served as an
    // older one.
    let list = json!({ "jsonrpc": "2.0", "id": 81, "method": "tools/list" });
    let no_meta = Post::legacy(MODERN, &list).with("Mcp-Method", "tools/list");
    assert_eq!(no_meta.send(addr).await.refusal(), (400, Some(-32602)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_body_that_is_not_one_json_rpc_message_is_refused() {
    let addr = serve(handler()).await;

    let unfinished = Post::new("{\"jsonrpc\": \"2.0\", \"id\": 82, \"method\": ".to_owned());
    let unfinished = unfinished.send(addr).await;
    assert_eq!(unfinished.refusal(), (400, Some(-32700)));
    assert_eq!(unfinished.header("content-type"), Some("application/json"));

    // Since revision 2025-06-18 a POST carries one message.
    let batch = json!([{ "jsonrpc": "2.0", "id": 83, "method": "ping" }]);
    let after_handshake = Post::legacy("2025-06-18", &batch).send(addr).await;
    assert_eq!(after_handshake.refusal(), (400, Some(-32600)));
    let stateless = Post::modern("tools/list", json!({}))
        .message(|message| *message = json!([message.clone()]))
        .send(addr)
        .await;
    assert_eq!(stateless.refusal(), (400, Some(-32600)));

    // A browser sends `text/plain` to another site without asking that site first.
    let list = json!({ "jsonrpc": "2.0", "id": 84, "method": "tools/list" });
    let plain = Post::legacy("2025-11-25", &list).with("Content-Type", "text/plain");
    let plain = plain.send(addr).await;
    assert_eq!(plain.status, 415, "{}", plain.body);
    assert!(plain.result().is_null(), "{}", plain.body);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_batch_is_answered_in_the_one_revision_that_had_them() {
    let addr = serve(handler()).await;
    let batch = json!([
        { "jsonrpc": "2.0", "id": 1, "method": "ping" },
        { "jsonrpc": "2.0", "method": "notifications/initialized" },
        { "jsonrpc": "2.0", "id": 2, "method": "tools/list" }
    ]);

    let answer = Post::legacy("2025-03-26", &batch).send(addr).await;

    assert_eq!(answer.status, 200, "{}", answer.body);
    let answers = answer.json();
    let ids: Vec<&Value> = answers
        .as_array()
        .expect("an array of answers")
        .iter()
        .map(|answer| &answer["id"])
        .collect();
    assert_eq!(ids, [&json!(1), &json!(2)]);
    assert!(answers[1]["result"]["tools"].is_array(), "{}", answer.body);

    let notifications = json!([{ "jsonrpc": "2.0", "method": "notifications/initialized" }]);
    let accepted = Post::legacy("2025-03-26", &notifications).send(addr).await;
    assert_eq!((accepted.status, accepted.body.as_str()), (202, ""));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_handshake_client_is_not_offered_the_subscriptions_this_transport_cannot_deliver() {
    let addr = serve(handler()).await;
    let initialize = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": "test-client", "version": "1.0.0" }
        }
    });

    let initialized = Post::legacy("2025-11-25", &initialize).send(addr).await;

    let capabilities = initialized.result()["capabilities"].clone();
    assert_eq!(
        capabilities["resources"]["subscribe"], false,
        "{capabilities}"
    );
    let subscribe = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "resources/subscribe",
        "params": { "uri": "facet://graph/entrypoints" }
    });
    let refused = Post::legacy("2025-11-25", &subscribe).send(addr).await;
    assert_eq!(refused.error_code(), Some(-32601), "{}", refused.body);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn clients_that_name_themselves_do_not_share_their_transactions() {
    let addr = serve(handler()).await;
    let named = |post: Post, name: &'static str| {
        post.message(move |message| message["params"]["_meta"][CLIENT_INFO]["name"] = json!(name))
    };
    let mount = Post::tool(
        "facet_mount",
        json!({ "target": "InvoiceStatus", "depth": 0 }),
    );
    let mounted = named(mount, "alpha").send(addr).await.result()["structuredContent"].clone();
    let stage = || {
        Post::tool(
            "facet_stage",
            json!({
                "tx_id": mounted["tx_id"],
                "patches": [{
                    "id": "InvoiceStatus",
                    "replace": [{ "old": "\"paid\";", "new": "\"paid\" | \"disputed\";" }]
                }],
                "verify": false
            }),
        )
    };

    // No connection tells the two apart: the names they give on every request do.
    let other = named(stage(), "beta").send(addr).await;
    assert_eq!(other.refusal(), (200, Some(-32602)), "{}", other.body);
    assert!(other.body.contains("is owned by agent"), "{}", other.body);

    let owner = named(stage(), "alpha").send(addr).await;
    assert_eq!(
        owner.result()["structuredContent"]["status"],
        "READY_TO_COMMIT",
        "{}",
        owner.body
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_subscription_is_an_event_stream_that_stays_open_and_carries_what_it_subscribed_to() {
    let addr = serve(handler()).await;

    // The reader mounts `formatStatus`, which reads the members of `InvoiceStatus`.
    let mount = Post::tool(
        "facet_mount",
        json!({ "target": "formatStatus", "depth": 1 }),
    );
    let mounted = mount.send(addr).await.result()["structuredContent"].clone();
    let slice_uri = mounted["slice_uri"].as_str().expect("slice_uri").to_owned();

    let listen = Post::modern(
        "subscriptions/listen",
        json!({ "notifications": { "resourceSubscriptions": [slice_uri] } }),
    )
    .message(|message| message["id"] = json!("listen-1"));
    let mut events = EventStream::open(&listen, addr).await;

    assert_eq!(events.head.status, 200);
    assert_eq!(
        events.head.header("content-type"),
        Some("text/event-stream")
    );
    assert_eq!(events.head.header("x-accel-buffering"), Some("no"));
    let acknowledged = events
        .next_message(Duration::from_secs(5))
        .await
        .expect("the subscription is acknowledged first");
    assert_eq!(
        acknowledged["method"],
        "notifications/subscriptions/acknowledged"
    );
    assert_eq!(acknowledged["params"]["_meta"][SUBSCRIPTION_ID], "listen-1");

    // A peer adds a member to the type and commits.
    let peer_mount = Post::tool(
        "facet_mount",
        json!({ "target": "InvoiceStatus", "depth": 0 }),
    );
    let peer = peer_mount.send(addr).await.result()["structuredContent"].clone();
    let commit = Post::tool(
        "facet_stage",
        json!({
            "tx_id": peer["tx_id"],
            "patches": [{
                "id": "InvoiceStatus",
                "replace": [{ "old": "\"paid\";", "new": "\"paid\" | \"disputed\";" }]
            }],
            "verify": false,
            "auto_commit": true
        }),
    );
    let committed = commit.send(addr).await;
    assert_eq!(
        committed.result()["structuredContent"]["status"],
        "COMMITTED",
        "{}",
        committed.body
    );

    let pushed = events
        .next_message(Duration::from_secs(5))
        .await
        .expect("the subscriber is told that its slice went stale");
    assert_eq!(
        pushed["method"], "notifications/resources/updated",
        "{pushed}"
    );
    assert_eq!(pushed["params"]["uri"], json!(slice_uri));
    assert_eq!(pushed["params"]["_meta"][SUBSCRIPTION_ID], "listen-1");
    assert!(
        events.is_open().await,
        "the stream ends only when one side closes it"
    );
}

const CART: &str = "export function total(n: number) {\n  return n + 1\n}\n";

/// A server over a TypeScript project on disk whose only test writes `started`, waits three
/// seconds and writes `finished`. `None` (with a note) where `bun` is not installed.
fn slow_project(markers: &std::path::Path) -> Option<(tempfile::TempDir, FacetMcpHandler)> {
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

/// Starts `facet_test` on the slow project as a client with `capabilities`, drops the
/// connection once the test run has started, and checks that the run did not go on.
async fn a_dropped_call_is_stopped(capabilities: Value) {
    let markers = tempfile::tempdir().expect("markers tempdir");
    let Some((_repo, handler)) = slow_project(markers.path()) else {
        return;
    };
    let addr = serve(handler).await;
    let mount = Post::tool("facet_mount", json!({ "target": "total" }));
    let mounted = mount.send(addr).await.result()["structuredContent"].clone();

    let call = Post::tool("facet_test", json!({ "tx_id": mounted["tx_id"] }))
        .message(|message| message["params"]["_meta"][CLIENT_CAPABILITIES] = capabilities);
    let connection = call.open(addr).await;
    let waiting_since = Instant::now();
    while !markers.path().join("started").exists() {
        assert!(
            waiting_since.elapsed() < Duration::from_secs(60),
            "the test run never started"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    drop(connection);

    tokio::time::sleep(Duration::from_millis(4500)).await;
    assert!(
        !markers.path().join("finished").exists(),
        "the test run went on after its caller had gone"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dropping_the_connection_of_a_running_call_stops_the_call() {
    a_dropped_call_is_stopped(json!({})).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dropping_the_connection_stops_a_call_that_could_still_become_a_task() {
    // The call would be handed back as a task had it outlasted `verify.task_after_ms`. Its
    // client left before that, and with it the only one who could have asked for the task.
    let tasks = json!({ "extensions": { "io.modelcontextprotocol/tasks": {} } });
    a_dropped_call_is_stopped(tasks).await;
}
