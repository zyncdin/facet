use facet_graph::PolyglotGraph;
use facet_mcp::FacetMcpHandler;
use facet_mvcc::MvccCoordinator;
use facet_policy::{FacetConfig, PolicyEngine};
use serde_json::json;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

#[test]
fn hook_context_returns_finest_read_anchors_ranked_search_hits_and_keeps_tool_list_unchanged() {
    let mut files = BTreeMap::new();
    files.insert(
        "src/service.ts".to_owned(),
        r#"export function alphaHelper(x: number): number {
  return x + 1;
}

export function computeInvoiceTotal(subtotal: number, tax: number): number {
  return alphaHelper(subtotal) + tax;
}

export class BillingLedger {
  recordCharge(amount: number): number {
    return computeInvoiceTotal(amount, 5);
  }

  refundCharge(amount: number): number {
    return -amount;
  }
}

export function finalizeLedger(total: number): string {
  return `total=${total}`;
}
"#
        .to_owned(),
    );
    files.insert(
        "src/caller.ts".to_owned(),
        r#"import { computeInvoiceTotal } from "./service";

export function runCheckout(price: number): number {
  return computeInvoiceTotal(price, 10);
}

export function computeInvoiceTotalAudit(price: number): number {
  return runCheckout(price);
}
"#
        .to_owned(),
    );

    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
    let graph = PolyglotGraph::build_from_files(files, &policy).expect("graph");
    let coord = MvccCoordinator::in_memory(graph, policy);
    let handler = FacetMcpHandler::new(PathBuf::from("."), Arc::new(Mutex::new(coord)));

    // 1. Read context returns finest anchors (no containing class wrapper), sorted with line ranges.
    let read_resp = handler
        .handle_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "facet/hookContext",
            "params": { "kind": "read", "path": "src/service.ts" }
        }))
        .expect("read response");
    let read_res = read_resp.get("result").expect("read result");
    assert_eq!(read_res["path"], "src/service.ts");
    assert!(read_res["file_lines"].as_u64().unwrap_or(0) >= 20);
    assert!(read_res["file_tokens"].as_u64().unwrap_or(0) > 0);

    let anchors = read_res["anchors"].as_array().expect("anchors array");
    assert!(
        anchors.len() >= 4,
        "expected multiple fine anchors, got {anchors:?}"
    );

    let selectors: Vec<&str> = anchors
        .iter()
        .filter_map(|a| a["selector"].as_str())
        .collect();
    assert!(
        selectors.contains(&"alphaHelper"),
        "selectors={selectors:?}"
    );
    assert!(
        selectors.contains(&"computeInvoiceTotal"),
        "selectors={selectors:?}"
    );
    assert!(
        selectors.contains(&"BillingLedger.recordCharge"),
        "selectors={selectors:?}"
    );
    assert!(
        selectors.contains(&"BillingLedger.refundCharge"),
        "selectors={selectors:?}"
    );
    assert!(
        !selectors.contains(&"BillingLedger"),
        "containing parent class must be filtered out: {selectors:?}"
    );

    // Check line ranges on known functions (1-based inclusive).
    let alpha = anchors
        .iter()
        .find(|a| a["selector"] == "alphaHelper")
        .expect("alphaHelper");
    assert_eq!(alpha["start_line"], 1);
    assert_eq!(alpha["end_line"], 3);

    let compute = anchors
        .iter()
        .find(|a| a["selector"] == "computeInvoiceTotal")
        .expect("computeInvoiceTotal");
    assert_eq!(compute["start_line"], 5);
    assert_eq!(compute["end_line"], 7);

    // Verify ascending start_line order.
    let starts: Vec<u64> = anchors
        .iter()
        .filter_map(|a| a["start_line"].as_u64())
        .collect();
    assert!(
        starts.windows(2).all(|w| w[0] <= w[1]),
        "unsorted: {starts:?}"
    );

    // 2. Search context ranks exact match first ahead of substring matches.
    let search_resp = handler
        .handle_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "facet/hookContext",
            "params": { "kind": "search", "pattern": "computeInvoiceTotal" }
        }))
        .expect("search response");
    let hits = search_resp["result"]["hits"]
        .as_array()
        .expect("hits array");
    assert!(!hits.is_empty(), "expected search hits");
    assert_eq!(hits[0]["name"], "computeInvoiceTotal");
    assert_eq!(hits[0]["file_path"], "src/service.ts");
    assert_eq!(hits[0]["start_line"], 5);
    assert_eq!(hits[0]["end_line"], 7);
    assert!(
        hits[0]["callers"].as_u64().unwrap_or(0) >= 1,
        "expected callers >= 1, got {}",
        hits[0]
    );

    // 3. Unknown kind returns JSON-RPC invalid params (-32602).
    let bad_resp = handler
        .handle_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "facet/hookContext",
            "params": { "kind": "bogus" }
        }))
        .expect("bad response");
    assert_eq!(bad_resp["error"]["code"], -32602);

    // 4. Internal RPC does NOT alter tools/list (still 13 public MCP tools).
    let tools_resp = handler
        .handle_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/list",
            "params": {}
        }))
        .expect("tools/list");
    let tools = tools_resp["result"]["tools"]
        .as_array()
        .expect("tools array");
    assert_eq!(tools.len(), 13);
    assert!(!tools
        .iter()
        .any(|t| t["name"].as_str() == Some("facet/hookContext")));
}
