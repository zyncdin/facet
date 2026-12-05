//! What a mount tells the agent beyond the slice text: what else lives in the files it drew
//! from, and whether its unresolved-reference report is complete.

use facet_graph::PolyglotGraph;
use facet_mcp::FacetMcpHandler;
use facet_mvcc::MvccCoordinator;
use facet_policy::{FacetConfig, PolicyEngine};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

fn mount(arguments: Value) -> Value {
    let mut files = BTreeMap::new();
    files.insert(
        "src/math.ts".to_owned(),
        concat!(
            "export function one(): number {\n  return 1;\n}\n\n",
            "export function two(): number {\n  return 2;\n}\n\n",
            "export function three(): number {\n  return 3;\n}\n",
        )
        .to_owned(),
    );
    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
    let graph = PolyglotGraph::build_from_files(files, &policy).expect("graph");
    let coord = Arc::new(Mutex::new(MvccCoordinator::in_memory(graph, policy)));
    let handler = FacetMcpHandler::new(PathBuf::from("."), coord);
    let resp = handler
        .handle_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "facet_mount", "arguments": arguments }
        }))
        .expect("rpc response");
    assert!(resp.get("error").is_none(), "mount failed: {resp}");
    resp["result"]["structuredContent"].clone()
}

#[test]
fn mount_outlines_each_file_the_slice_draws_from() {
    let mounted = mount(json!({ "target": "two", "depth": 0 }));

    let files = mounted["files"]
        .as_array()
        .unwrap_or_else(|| panic!("no files: {mounted}"));
    assert_eq!(files.len(), 1, "{mounted}");
    assert_eq!(files[0]["path"], "src/math.ts");
    assert_eq!(files[0]["in_slice"], json!(["two"]));
    assert_eq!(files[0]["not_in_slice"], json!(["one", "three"]));
    assert_eq!(files[0]["not_in_slice_total"], 2);
}

#[test]
fn mount_lists_its_anchors_in_slice_order() {
    let source: String = (1..=12)
        .map(|n| format!("export function step{n}(): number {{\n  return {n};\n}}\n\n"))
        .collect();
    let mut files = BTreeMap::new();
    files.insert("src/steps.ts".to_owned(), source);
    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
    let graph = PolyglotGraph::build_from_files(files, &policy).expect("graph");
    let coord = Arc::new(Mutex::new(MvccCoordinator::in_memory(graph, policy)));
    let handler = FacetMcpHandler::new(PathBuf::from("."), coord);
    let resp = handler
        .handle_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "facet_mount", "arguments": { "target": "file:src/steps.ts", "depth": 0 } }
        }))
        .expect("rpc response");
    let mounted = &resp["result"]["structuredContent"];

    let ids: Vec<&str> = mounted["anchors"]
        .as_array()
        .unwrap_or_else(|| panic!("no anchors: {resp}"))
        .iter()
        .filter_map(|a| a["id"].as_str())
        .collect();
    let expected: Vec<String> = (1..=12).map(|n| format!("a{n}")).collect();
    assert_eq!(ids, expected, "a10 must follow a9, not a1");
}

#[test]
fn mount_states_whether_its_unresolved_reference_report_is_complete() {
    let mounted = mount(json!({ "target": "two", "depth": 0 }));

    assert_eq!(mounted["unresolved_refs"], json!([]));
    assert_eq!(mounted["unresolved_unchecked"], json!([]));
}

#[test]
fn an_outline_shows_signatures_read_only_for_fewer_tokens() {
    let full = mount(json!({ "target": "file:src/math.ts", "depth": 0 }));
    let outline = mount(json!({ "target": "file:src/math.ts", "depth": 0, "outline": true }));

    let document = outline["slice_document"].as_str().expect("document");
    assert!(document.contains("mode=outline"), "{document}");
    for name in ["one", "two", "three"] {
        assert!(
            document.contains(&format!("function {name}()")),
            "{document}"
        );
    }
    assert!(
        !document.contains("return 2;"),
        "bodies are left out: {document}"
    );
    let anchors = outline["anchors"].as_array().expect("anchors");
    assert_eq!(anchors.len(), 3, "{outline}");
    assert!(
        anchors
            .iter()
            .all(|a| a["access_mode"] == "readonly:boundary"),
        "an outline is read-only: {outline}"
    );
    assert!(
        outline["tokens_used"].as_u64() < full["tokens_used"].as_u64(),
        "outline {} vs full {}",
        outline["tokens_used"],
        full["tokens_used"]
    );
}

#[test]
fn the_anchor_list_of_a_mount_is_kept_short() {
    let mounted = mount(json!({ "target": "two", "depth": 0 }));

    // The slice document says the rest (lines, hash) on the line that opens each anchor.
    assert_eq!(
        mounted["anchors"],
        json!([{ "id": "a1", "anchor": "ts:src/math.ts#two", "access_mode": "writable" }])
    );
}

#[test]
fn what_did_not_fit_is_listed_by_its_closest_with_a_count_of_the_rest() {
    // One function that calls forty small ones.
    let calls: Vec<String> = (0..40).map(|n| format!("step{n}()")).collect();
    let mut source = format!(
        "export function hub(): number {{\n  return {};\n}}\n",
        calls.join(" + ")
    );
    for n in 0..40 {
        source.push_str(&format!(
            "\nexport function step{n}(x: number = {n}): number {{\n  const doubled = x * 2;\n  return doubled * doubled + {n};\n}}\n"
        ));
    }
    let mut files = BTreeMap::new();
    files.insert("src/hub.ts".to_owned(), source);
    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
    let graph = PolyglotGraph::build_from_files(files, &policy).expect("graph");
    let coord = Arc::new(Mutex::new(MvccCoordinator::in_memory(graph, policy)));
    let handler = FacetMcpHandler::new(PathBuf::from("."), coord);
    let mount = |budget: u64| {
        let resp = handler
            .handle_rpc(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "facet_mount",
                    "arguments": { "target": "hub", "depth": 1, "token_budget": budget }
                }
            }))
            .expect("rpc response");
        assert!(resp.get("error").is_none(), "mount failed: {resp}");
        resp["result"]["structuredContent"].clone()
    };
    let count = |list: &Value| list.as_array().map_or(0, Vec::len);

    // Little fits a small budget. The closest of what did not are listed, the rest counted.
    let tight = mount(600);
    assert_eq!(count(&tight["omitted_frontier"]), 12, "{tight}");
    let more = &tight["omitted_more"];
    let uncounted = more["count"].as_u64().expect("a count of the rest") as usize;
    assert!(uncounted > 0, "{more}");
    assert!(more["tokens"].as_u64().expect("their size") > 0, "{more}");
    // Every step is in the slice, listed as left out, or counted.
    let in_slice = count(&tight["anchors"]) - 1;
    assert_eq!(in_slice + 12 + uncounted, 40, "{tight}");

    // A slice that leaves nothing out says so, and counts nothing.
    let roomy = mount(20_000);
    assert_eq!(roomy["omitted_frontier"], json!([]), "{roomy}");
    assert!(roomy.get("omitted_more").is_none(), "{roomy}");
}

#[test]
fn of_what_did_not_fit_the_ones_listed_are_the_closest() {
    // One function calls twenty, and each of those calls one more.
    let calls: Vec<String> = (0..20).map(|n| format!("near{n}()")).collect();
    let mut source = format!(
        "export function hub(): number {{\n  return {};\n}}\n",
        calls.join(" + ")
    );
    for n in 0..20 {
        source.push_str(&format!(
            "\nexport function near{n}(): number {{\n  return far{n}() + {n};\n}}\n\nexport function far{n}(): number {{\n  const doubled = {n} * 2;\n  return doubled * doubled;\n}}\n"
        ));
    }
    let mut files = BTreeMap::new();
    files.insert("src/hub.ts".to_owned(), source);
    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
    let graph = PolyglotGraph::build_from_files(files, &policy).expect("graph");
    let coord = Arc::new(Mutex::new(MvccCoordinator::in_memory(graph, policy)));
    let handler = FacetMcpHandler::new(PathBuf::from("."), coord);

    let resp = handler
        .handle_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "facet_mount",
                "arguments": { "target": "hub", "depth": 2, "token_budget": 600 }
            }
        }))
        .expect("rpc response");
    assert!(resp.get("error").is_none(), "mount failed: {resp}");
    let mounted = &resp["result"]["structuredContent"];

    // More than twelve of the functions `hub` calls did not fit, so the twelve listed are
    // all among them: what those call in turn is farther away, and only counted.
    let listed: Vec<&str> = mounted["omitted_frontier"]
        .as_array()
        .expect("what did not fit")
        .iter()
        .filter_map(|left_out| left_out["anchor"].as_str())
        .collect();
    assert_eq!(listed.len(), 12, "{mounted}");
    assert!(
        listed
            .iter()
            .all(|anchor| anchor.starts_with("ts:src/hub.ts#near")),
        "{listed:?}"
    );
    assert!(
        mounted["omitted_more"]["count"].as_u64().expect("a count") >= 20,
        "{mounted}"
    );
}

#[test]
fn an_expansion_sends_only_what_it_adds() {
    let mut files = BTreeMap::new();
    files.insert(
        "src/math.ts".to_owned(),
        concat!(
            "export function one(): number {\n  return 1;\n}\n\n",
            "export function two(): number {\n  return 2;\n}\n\n",
            "export function three(): number {\n  return 3;\n}\n",
        )
        .to_owned(),
    );
    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
    let graph = PolyglotGraph::build_from_files(files, &policy).expect("graph");
    let coord = Arc::new(Mutex::new(MvccCoordinator::in_memory(graph, policy)));
    let handler = FacetMcpHandler::new(PathBuf::from("."), coord);
    let call = |tool: &str, arguments: Value| {
        let resp = handler
            .handle_rpc(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": { "name": tool, "arguments": arguments }
            }))
            .expect("rpc response");
        assert!(resp.get("error").is_none(), "`{tool}` failed: {resp}");
        resp["result"]["structuredContent"].clone()
    };
    let mounted = call("facet_mount", json!({ "target": "two", "depth": 0 }));
    let tx_id = mounted["tx_id"].as_str().expect("tx_id");

    let expanded = call(
        "facet_expand",
        json!({
            "tx_id": tx_id,
            "anchors": ["ts:src/math.ts#three", "ts:src/math.ts#two", "ts:src/math.ts#four"]
        }),
    );

    // `three` is new to the slice: its block is sent, under the next id.
    let document = expanded["slice_document"].as_str().expect("slice_document");
    assert!(
        document.contains("@anchor(ts:src/math.ts#three)"),
        "{document}"
    );
    assert!(document.contains("return 3;"), "{document}");
    assert_eq!(
        expanded["added"],
        json!([{ "id": "a2", "anchor": "ts:src/math.ts#three" }])
    );
    // `two` is what the caller mounted, and holds already: it is not sent again.
    assert!(!document.contains("return 2;"), "{document}");
    // What was asked for and not added is said, with the reason.
    assert_eq!(
        expanded["not_added"],
        json!([
            { "anchor": "ts:src/math.ts#two", "reason": "already in the slice as `a1`" },
            { "anchor": "ts:src/math.ts#four", "reason": "no such anchor, or none this agent may see" }
        ])
    );
}

#[test]
fn a_query_that_few_names_match_also_searches_the_text_of_the_code() {
    let mut files = BTreeMap::new();
    files.insert(
        "src/cart.ts".to_owned(),
        concat!(
            "export interface Cart {\n",
            "  couponCode?: string;\n",
            "}\n",
            "\n",
            "export function coupon(cart: Cart): string {\n",
            "  return cart.couponCode ?? '';\n",
            "}\n",
        )
        .to_owned(),
    );
    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
    let graph = PolyglotGraph::build_from_files(files, &policy).expect("graph");
    let coord = Arc::new(Mutex::new(MvccCoordinator::in_memory(graph, policy)));
    let handler = FacetMcpHandler::new(PathBuf::from("."), coord);
    let query = |arguments: Value| {
        let resp = handler
            .handle_rpc(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": { "name": "facet_query", "arguments": arguments }
            }))
            .expect("rpc response");
        assert!(resp.get("error").is_none(), "query failed: {resp}");
        resp["result"]["structuredContent"].clone()
    };

    // `couponCode` names no symbol: the lines that write it are found instead.
    let found = query(json!({ "pattern": "couponCode" }));
    assert_eq!(found["hits"], json!([]));
    assert_eq!(
        found["text_hits"],
        json!([
            {
                "anchor": "ts:src/cart.ts#Cart",
                "file_path": "src/cart.ts",
                "line": 2,
                "text": "couponCode?: string;"
            },
            {
                "anchor": "ts:src/cart.ts#coupon",
                "file_path": "src/cart.ts",
                "line": 6,
                "text": "return cart.couponCode ?? '';"
            }
        ])
    );

    // Names come first: text only fills what they leave of the limit.
    let named = query(json!({ "pattern": "coupon", "limit": 1 }));
    assert_eq!(named["hits"].as_array().map(Vec::len), Some(1), "{named}");
    assert!(named.get("text_hits").is_none(), "{named}");

    // Explicit `mode: "text"` searches code text even when symbol names would fill `limit`.
    let text_only = query(json!({ "pattern": "coupon", "mode": "text", "limit": 2 }));
    assert_eq!(text_only["hits"], json!([]));
    assert_eq!(
        text_only["text_hits"].as_array().map(Vec::len),
        Some(2),
        "{text_only}"
    );

    // Explicit `mode: "symbols"` skips code-text search even when no symbol matches.
    let symbols_only = query(json!({ "pattern": "couponCode", "mode": "symbols" }));
    assert_eq!(symbols_only["hits"], json!([]));
    assert!(symbols_only.get("text_hits").is_none(), "{symbols_only}");

    // Unknown `mode` is rejected with JSON-RPC -32602.
    let bad = handler
        .handle_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "facet_query",
                "arguments": { "pattern": "coupon", "mode": "bogus" }
            }
        }))
        .expect("rpc response");
    assert_eq!(bad["error"]["code"], -32602, "{bad}");
}
