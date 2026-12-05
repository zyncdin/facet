//! What a mount saved is counted against what was really sent: the whole response, with the
//! outline and the anchor list that come around the slice.

use facet_graph::PolyglotGraph;
use facet_mcp::FacetMcpHandler;
use facet_mvcc::{EventKind, MvccCoordinator};
use facet_policy::{FacetConfig, PolicyEngine};
use serde_json::json;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

#[test]
fn a_mount_records_the_size_of_the_response_that_carried_its_slice() {
    let mut files = BTreeMap::new();
    files.insert(
        "src/math.ts".to_owned(),
        concat!(
            "export function one(): number {\n  return 1;\n}\n\n",
            "export function two(): number {\n  return 2;\n}\n",
        )
        .to_owned(),
    );
    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
    let graph = PolyglotGraph::build_from_files(files, &policy).expect("graph");
    let coord = Arc::new(Mutex::new(MvccCoordinator::in_memory(graph, policy)));
    let handler = FacetMcpHandler::new(PathBuf::from("."), Arc::clone(&coord));

    let resp = handler
        .handle_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "facet_mount", "arguments": { "target": "two", "depth": 0 } }
        }))
        .expect("rpc response");
    assert!(resp.get("error").is_none(), "mount failed: {resp}");
    let sent = resp["result"]["structuredContent"].to_string();

    let coord = coord.lock().expect("lock");
    let mut events = coord.events().iter();
    let mount = events
        .find(|event| event.kind == EventKind::TxMounted)
        .expect("the mount");
    let tokens = mount.tokens.expect("the tokens of the mount");
    // The response holds the slice and more, and it is the response that is counted.
    let response = tokens.response.expect("the size of the response");
    assert!(response > tokens.slice, "{tokens:?}");
    assert_eq!(response, facet_core::estimate_tokens(&sent), "{tokens:?}");
}
