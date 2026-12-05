use facet_graph::PolyglotGraph;
use facet_mcp::{FacetMcpHandler, SessionCtx};
use facet_mvcc::MvccCoordinator;
use facet_policy::{FacetConfig, PolicyEngine};
use serde_json::json;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

fn sample_handler() -> FacetMcpHandler {
    let mut files = BTreeMap::new();
    files.insert(
        "src/billing.ts".to_owned(),
        concat!(
            "// Billing module\n",
            "export function charge(amount: number): number {\n",
            "  return amount;\n",
            "}\n",
        )
        .to_owned(),
    );
    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
    let graph = PolyglotGraph::build_from_files(files, &policy).expect("graph");
    let coord = Arc::new(Mutex::new(MvccCoordinator::in_memory(graph, policy)));
    FacetMcpHandler::new(PathBuf::from("."), coord)
}

#[test]
fn mcp_edit_audit_undo_mount_lines_and_tx_ownership() {
    let handler = sample_handler();

    // 1. tools/list reports all 13 MCP tools including facet_edit, facet_undo, facet_audit.
    let tools_resp = handler
        .handle_rpc(&json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }))
        .expect("tools/list");
    let tools = tools_resp["result"]["tools"]
        .as_array()
        .expect("tools array");
    assert_eq!(tools.len(), 13);

    // 2. facet_edit creates `src/new.ts` with auto-commit -> COMMITTED.
    let edit_resp = handler
        .handle_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "facet_edit",
                "arguments": {
                    "file_ops": [{
                        "op": "create",
                        "path": "src/new.ts",
                        "content": "export function made(): number { return 7; }\n"
                    }],
                    "auto_commit": true
                }
            }
        }))
        .expect("facet_edit");
    let edit_sc = &edit_resp["result"]["structuredContent"];
    assert_eq!(edit_sc["status"], "COMMITTED");
    let created_tx = edit_sc["tx_id"].as_str().expect("tx_id").to_owned();

    // 3. facet_audit verifies chain integrity and lists the committed tx_id.
    let audit_resp = handler
        .handle_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "facet_audit", "arguments": { "limit": 20 } }
        }))
        .expect("facet_audit");
    let audit_sc = &audit_resp["result"]["structuredContent"];
    assert_eq!(audit_sc["chain_valid"], true);
    let entries = audit_sc["entries"].as_array().expect("entries");
    assert!(entries
        .iter()
        .any(|e| e["tx_id"].as_str() == Some(created_tx.as_str())));

    // 4. facet_undo selectively removes `src/new.ts`, and `facet_query "made"` finds nothing.
    let undo_resp = handler
        .handle_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "facet_undo",
                "arguments": { "tx_id": created_tx }
            }
        }))
        .expect("facet_undo");
    assert_eq!(undo_resp["result"]["structuredContent"]["status"], "UNDONE");

    let query_resp = handler
        .handle_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": { "name": "facet_query", "arguments": { "pattern": "made" } }
        }))
        .expect("facet_query");
    let hits = query_resp["result"]["structuredContent"]["hits"]
        .as_array()
        .expect("hits");
    assert!(hits.is_empty(), "expected no hits after undo, got {hits:?}");

    // 5. facet_mount includes `file` and `lines` metadata on anchors + `@lines(...)` in slice doc.
    let s1 = std::sync::Arc::new(SessionCtx::new());
    let s2 = std::sync::Arc::new(SessionCtx::new());
    let mount_resp = handler
        .handle_rpc_in_session(
            &json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "tools/call",
                "params": { "name": "facet_mount", "arguments": { "target": "charge" } }
            }),
            &s1,
        )
        .expect("mount s1");
    let mount_sc = &mount_resp["result"]["structuredContent"];
    let tx_s1 = mount_sc["tx_id"].as_str().expect("tx_s1").to_owned();
    let anchors = mount_sc["anchors"].as_array().expect("anchors");
    assert!(!anchors.is_empty());
    let first = anchors[0]["anchor"].as_str().expect("an anchor");
    assert!(first.contains(":src/billing.ts#"), "{first}");
    // The lines of an anchor are said once, where the slice document opens it.
    assert!(anchors[0].get("lines").is_none(), "{}", anchors[0]);
    let slice_doc = mount_sc["slice_document"].as_str().expect("slice_doc");
    let said = slice_doc
        .split("@lines(")
        .nth(1)
        .expect("the lines of an anchor");
    let (start, end) = said
        .split_once(')')
        .and_then(|(range, _)| range.split_once('-'))
        .expect("a range of lines");
    let (start, end): (u64, u64) = (start.parse().expect("start"), end.parse().expect("end"));
    assert!(start >= 1 && end >= start, "{start}-{end}");

    // 6. Transaction ownership: s2 cannot commit s1's tx without supplying s1's agent_id.
    let denied = handler
        .handle_rpc_in_session(
            &json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": "tools/call",
                "params": { "name": "facet_commit", "arguments": { "tx_id": tx_s1 } }
            }),
            &s2,
        )
        .expect("denied commit");
    let err_msg = denied["error"]["message"]
        .as_str()
        .expect("JSON-RPC error message");
    assert!(
        err_msg.contains("owned by"),
        "expected ownership error containing `owned by`, got `{err_msg}`"
    );

    // Inspect owning agent_id via facet_status, then explicitly take over from s2.
    let status = handler
        .handle_rpc_in_session(
            &json!({
                "jsonrpc": "2.0",
                "id": 8,
                "method": "tools/call",
                "params": { "name": "facet_status", "arguments": {} }
            }),
            &s2,
        )
        .expect("status");
    let owner_agent = status["result"]["structuredContent"]["active_transactions"][0]["agent_id"]
        .as_str()
        .expect("owner agent_id")
        .to_owned();

    let takeover = handler
        .handle_rpc_in_session(
            &json!({
                "jsonrpc": "2.0",
                "id": 9,
                "method": "tools/call",
                "params": {
                    "name": "facet_commit",
                    "arguments": { "tx_id": tx_s1, "agent_id": owner_agent }
                }
            }),
            &s2,
        )
        .expect("takeover commit");
    assert!(
        takeover.get("error").is_none(),
        "expected no ownership error with matching agent_id, got {takeover}"
    );
    assert_eq!(
        takeover["result"]["structuredContent"]["status"],
        "COMMITTED"
    );
}
