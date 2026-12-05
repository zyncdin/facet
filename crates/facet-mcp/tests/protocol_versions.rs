//! Which protocol revision the server speaks, and how a client finds out.
//!
//! A client that opens with `initialize` speaks a revision that has that handshake (up to
//! `2025-11-25`), and is answered in a revision it can speak. A client of revision
//! `2026-07-28` sends no handshake: every request names its revision in `_meta`, and
//! `server/discover` says which revisions the server speaks.

use facet_graph::PolyglotGraph;
use facet_mcp::FacetMcpHandler;
use facet_mvcc::MvccCoordinator;
use facet_policy::{FacetConfig, PolicyEngine};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

fn handler() -> FacetMcpHandler {
    let files: BTreeMap<String, String> = BTreeMap::from([(
        "src/cart.ts".to_owned(),
        "export function total(n: number) {\n  return n + 1\n}\n".to_owned(),
    )]);
    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
    let graph = PolyglotGraph::build_from_files(files, &policy).expect("graph");
    let coord = Arc::new(Mutex::new(MvccCoordinator::in_memory(graph, policy)));
    FacetMcpHandler::new(PathBuf::from("."), coord)
}

/// The result of an `initialize` request for `requested`, or with no version when `None`.
fn initialize(handler: &FacetMcpHandler, requested: Option<&str>) -> Value {
    let mut params = json!({
        "capabilities": {},
        "clientInfo": { "name": "test-client", "version": "1.0.0" }
    });
    if let Some(version) = requested {
        params["protocolVersion"] = json!(version);
    }
    let response = handler
        .handle_rpc(&json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": params }))
        .expect("a response");
    assert!(response.get("error").is_none(), "{response}");
    response["result"].clone()
}

#[test]
fn initialize_is_answered_in_the_revision_the_client_asked_for() {
    let handler = handler();

    for version in ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"] {
        let result = initialize(&handler, Some(version));

        assert_eq!(result["protocolVersion"], version);
        assert_eq!(result["serverInfo"]["name"], "facet");
        assert!(result["capabilities"]["tools"].is_object(), "{result}");
    }
}

#[test]
fn initialize_for_a_revision_without_that_handshake_is_answered_in_the_newest_that_has_it() {
    let handler = handler();

    // `2026-07-28` has no `initialize`; a client that sends one is speaking an older revision.
    for requested in [Some("2026-07-28"), Some("2099-01-01"), Some("1.0.0"), None] {
        let result = initialize(&handler, requested);

        assert_eq!(
            result["protocolVersion"], "2025-11-25",
            "asked for {requested:?}"
        );
    }
}

#[test]
fn tools_are_listed_and_called_after_initialize_without_per_request_metadata() {
    let handler = handler();
    initialize(&handler, Some("2025-11-25"));

    let listed = handler
        .handle_rpc(&json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }))
        .expect("a response");
    let called = handler
        .handle_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "facet_query", "arguments": { "pattern": "total" } }
        }))
        .expect("a response");

    assert!(listed["result"]["tools"]
        .as_array()
        .is_some_and(|tools| !tools.is_empty()));
    assert_eq!(called["result"]["isError"], false, "{called}");
}

#[test]
fn initialize_carries_instructions_for_the_model() {
    let result = initialize(&handler(), Some("2025-11-25"));

    let instructions = result["instructions"].as_str().expect("instructions");
    assert!(instructions.contains("facet_mount"), "{instructions}");
    assert!(instructions.contains("facet_patch"), "{instructions}");
}

const VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
const CLIENT_INFO: &str = "io.modelcontextprotocol/clientInfo";
const SERVER_INFO: &str = "io.modelcontextprotocol/serverInfo";
const SUBSCRIPTION_ID: &str = "io.modelcontextprotocol/subscriptionId";

/// The `_meta` a client of `revision` puts on every request.
fn meta(revision: &str) -> Value {
    json!({
        VERSION: revision,
        CAPABILITIES: {},
        CLIENT_INFO: { "name": "test-client", "version": "1.0.0" }
    })
}

/// Sends `method` the way a client of revision 2026-07-28 does, with its `_meta`.
fn stateless(handler: &FacetMcpHandler, method: &str, mut params: Value) -> Value {
    params["_meta"] = meta("2026-07-28");
    handler
        .handle_rpc(&json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params }))
        .expect("a response")
}

#[test]
fn discover_names_the_revisions_the_server_speaks() {
    let response = stateless(&handler(), "server/discover", json!({}));

    let result = &response["result"];
    assert_eq!(result["resultType"], "complete", "{response}");
    assert_eq!(result["supportedVersions"], json!(["2026-07-28"]));
    assert!(result["capabilities"]["tools"].is_object(), "{result}");
    assert_eq!(result["capabilities"]["resources"]["subscribe"], true);
    assert_eq!(result["_meta"][SERVER_INFO]["name"], "facet");
    assert!(result["instructions"]
        .as_str()
        .is_some_and(|text| text.contains("facet_mount")));
    assert!(
        result["ttlMs"].as_u64().is_some_and(|ttl| ttl > 0),
        "{result}"
    );
    assert_eq!(result["cacheScope"], "public");
    assert!(
        result.get("protocolVersion").is_none(),
        "that field belongs to `initialize`"
    );
}

#[test]
fn a_request_for_a_revision_the_server_does_not_speak_is_refused_with_the_ones_it_does() {
    let handler = handler();

    for method in ["server/discover", "tools/list"] {
        let response = handler
            .handle_rpc(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": method,
                "params": { "_meta": meta("2027-01-01") }
            }))
            .expect("a response");

        let error = &response["error"];
        assert_eq!(error["code"], -32022, "{method}: {response}");
        assert_eq!(error["data"]["requested"], "2027-01-01");
        let supported = error["data"]["supported"].as_array().expect("supported");
        assert!(supported.contains(&json!("2026-07-28")), "{supported:?}");
        assert!(supported.contains(&json!("2025-11-25")), "{supported:?}");
    }
}

#[test]
fn a_stateless_request_without_its_required_metadata_is_malformed() {
    let handler = handler();
    let no_metadata = json!({ "jsonrpc": "2.0", "id": 1, "method": "server/discover" });
    let no_capabilities = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/list",
        "params": { "_meta": { VERSION: "2026-07-28" } }
    });

    for request in [no_metadata, no_capabilities] {
        let response = handler.handle_rpc(&request).expect("a response");

        assert_eq!(response["error"]["code"], -32602, "{request}: {response}");
    }
}

#[test]
fn stateless_results_say_they_are_complete_and_how_long_they_stay_fresh() {
    let handler = handler();

    let listed = stateless(&handler, "tools/list", json!({}));
    let called = stateless(
        &handler,
        "tools/call",
        json!({ "name": "facet_query", "arguments": { "pattern": "total" } }),
    );
    let resources = stateless(&handler, "resources/list", json!({}));

    let tools = &listed["result"];
    assert_eq!(tools["resultType"], "complete", "{listed}");
    assert!(tools["tools"]
        .as_array()
        .is_some_and(|tools| !tools.is_empty()));
    assert!(tools["ttlMs"].as_u64().is_some_and(|ttl| ttl > 0));
    assert_eq!(tools["cacheScope"], "public");
    assert_eq!(tools["_meta"][SERVER_INFO]["name"], "facet");

    let call = &called["result"];
    assert_eq!(call["resultType"], "complete", "{called}");
    assert_eq!(call["isError"], false);
    assert!(call["structuredContent"].is_object());
    assert!(
        call.get("ttlMs").is_none(),
        "a tool result is not cacheable"
    );

    // A resource is one transaction's state: stale at once, and not to be shared.
    assert_eq!(resources["result"]["resultType"], "complete", "{resources}");
    assert_eq!(resources["result"]["ttlMs"], 0);
    assert_eq!(resources["result"]["cacheScope"], "private");
}

#[test]
fn a_result_after_initialize_keeps_the_older_shape() {
    let handler = handler();
    initialize(&handler, Some("2025-11-25"));

    let listed = handler
        .handle_rpc(&json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }))
        .expect("a response");

    assert!(listed["result"].get("resultType").is_none(), "{listed}");
    assert!(listed["result"].get("ttlMs").is_none(), "{listed}");
}

#[test]
fn a_subscription_is_acknowledged_by_a_notification_that_carries_the_request_id() {
    let handler = handler();
    let session = Arc::new(facet_mcp::SessionCtx::new());
    let request = json!({
        "jsonrpc": "2.0",
        "id": 7,
        "method": "subscriptions/listen",
        "params": {
            "_meta": meta("2026-07-28"),
            "notifications": {
                "toolsListChanged": true,
                "resourceSubscriptions": ["facet://slice/slc_one"]
            }
        }
    });

    let message = handler
        .handle_rpc_in_session(&request, &session)
        .expect("the acknowledgment");

    // The request stays open: what comes back is a notification, not its response.
    assert_eq!(
        message["method"], "notifications/subscriptions/acknowledged",
        "{message}"
    );
    assert!(
        message.get("id").is_none() && message.get("result").is_none(),
        "{message}"
    );
    assert_eq!(message["params"]["_meta"][SUBSCRIPTION_ID], 7);
    // Only what the server will actually send is acknowledged.
    assert_eq!(
        message["params"]["notifications"],
        json!({ "resourceSubscriptions": ["facet://slice/slc_one"] })
    );
    assert_eq!(
        session.subscriptions(),
        [("facet://slice/slc_one".to_owned(), json!(7))]
    );
}

#[test]
fn a_message_without_an_id_is_neither_answered_nor_run() {
    let handler = handler();
    let transactions = |handler: &FacetMcpHandler| {
        let status = handler
            .handle_rpc(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": { "name": "facet_status", "arguments": {} }
            }))
            .expect("a response");
        status["result"]["structuredContent"]["active_transactions"].clone()
    };
    let before = transactions(&handler);

    // A mount opens a transaction. Without an id it is a notification, whatever it names.
    let answer = handler.handle_rpc(&json!({
        "jsonrpc": "2.0",
        "method": "tools/call",
        "params": { "name": "facet_mount", "arguments": { "target": "total" } }
    }));

    assert!(answer.is_none(), "{answer:?}");
    assert_eq!(transactions(&handler), before);
}

#[test]
fn the_stateless_revision_has_neither_a_handshake_nor_a_ping() {
    let handler = handler();

    for method in ["initialize", "ping"] {
        let response = stateless(&handler, method, json!({}));

        assert_eq!(response["error"]["code"], -32601, "`{method}`: {response}");
    }
}

#[test]
fn a_resource_is_subscribed_to_and_unsubscribed_from_after_initialize() {
    let handler = handler();
    let offered = initialize(&handler, Some("2025-11-25"));
    assert_eq!(offered["capabilities"]["resources"]["subscribe"], true);
    let request = |method: &str, params: Value| {
        handler
            .handle_rpc(&json!({ "jsonrpc": "2.0", "id": 2, "method": method, "params": params }))
            .expect("a response")
    };

    for method in ["resources/subscribe", "resources/unsubscribe"] {
        let done = request(method, json!({ "uri": "facet://graph/entrypoints" }));
        assert_eq!(done["result"], json!({}), "`{method}`: {done}");

        let no_resource = request(method, json!({}));
        assert_eq!(
            no_resource["error"]["code"], -32602,
            "`{method}`: {no_resource}"
        );
    }
}

#[test]
fn a_batch_is_answered_with_the_answers_of_its_requests() {
    let handler = handler();
    let session = Arc::new(facet_mcp::SessionCtx::new());
    let initialized = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });

    // Revision 2025-03-26 let a client send several messages as one array.
    let answers = handler
        .handle_message_in_session(
            &json!([
                { "jsonrpc": "2.0", "id": 1, "method": "ping" },
                initialized,
                { "jsonrpc": "2.0", "id": 2, "method": "tools/list" }
            ]),
            &session,
        )
        .expect("the answers");

    let ids: Vec<&Value> = answers
        .as_array()
        .expect("an array of answers")
        .iter()
        .map(|answer| &answer["id"])
        .collect();
    assert_eq!(ids, [&json!(1), &json!(2)]);
    assert!(answers[1]["result"]["tools"].is_array(), "{answers}");

    let nothing_to_answer = handler.handle_message_in_session(&json!([initialized]), &session);
    assert!(nothing_to_answer.is_none(), "{nothing_to_answer:?}");
    let empty = handler
        .handle_message_in_session(&json!([]), &session)
        .expect("an error");
    assert_eq!(empty["error"]["code"], -32600, "{empty}");
}
