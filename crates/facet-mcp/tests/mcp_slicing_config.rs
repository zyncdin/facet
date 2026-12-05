//! `[slicing]` in `facet.toml` sets the defaults and ceiling `facet_mount` applies.

use facet_graph::PolyglotGraph;
use facet_mcp::FacetMcpHandler;
use facet_mvcc::MvccCoordinator;
use facet_policy::{FacetConfig, PolicyEngine};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

fn handler_with_budgets(default_budget: usize, max_budget: usize) -> FacetMcpHandler {
    let mut files = BTreeMap::new();
    files.insert(
        "src/a.ts".to_owned(),
        "export function alpha(): number {\n  return 1;\n}\n".to_owned(),
    );
    let mut config = FacetConfig::default();
    config.slicing.default_token_budget = default_budget;
    config.slicing.max_token_budget = max_budget;
    let policy = PolicyEngine::new(config).expect("policy");
    let graph = PolyglotGraph::build_from_files(files, &policy).expect("graph");
    let coord = Arc::new(Mutex::new(MvccCoordinator::in_memory(graph, policy)));
    FacetMcpHandler::new(PathBuf::from("."), coord)
}

/// Mounts `alpha` and returns the token budget printed in the slice header (`tokens=<used>/<budget>`).
fn mounted_budget(handler: &FacetMcpHandler, arguments: Value) -> usize {
    let resp = handler
        .handle_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "facet_mount", "arguments": arguments }
        }))
        .expect("rpc response");
    let doc = resp["result"]["structuredContent"]["slice_document"]
        .as_str()
        .unwrap_or_else(|| panic!("no slice document: {resp}"));
    let header = doc.lines().next().expect("header line");
    let tokens = header
        .split_whitespace()
        .find_map(|part| part.strip_prefix("tokens="))
        .unwrap_or_else(|| panic!("no tokens field in `{header}`"));
    tokens
        .split('/')
        .nth(1)
        .and_then(|budget| budget.parse().ok())
        .unwrap_or_else(|| panic!("no budget in `{header}`"))
}

#[test]
fn mount_without_a_budget_uses_the_configured_default() {
    let handler = handler_with_budgets(777, 9000);
    assert_eq!(mounted_budget(&handler, json!({ "target": "alpha" })), 777);
}

#[test]
fn mount_cannot_exceed_the_configured_maximum_budget() {
    let handler = handler_with_budgets(777, 900);
    assert_eq!(
        mounted_budget(
            &handler,
            json!({ "target": "alpha", "token_budget": 50000 })
        ),
        900
    );
}

#[test]
fn an_explicit_budget_within_the_maximum_is_honoured() {
    let handler = handler_with_budgets(777, 9000);
    assert_eq!(
        mounted_budget(&handler, json!({ "target": "alpha", "token_budget": 1234 })),
        1234
    );
}
