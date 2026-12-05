//! A stage that fails a verification gate must not be committable through any other tool.

use facet_graph::PolyglotGraph;
use facet_mcp::FacetMcpHandler;
use facet_mvcc::MvccCoordinator;
use facet_policy::{FacetConfig, PolicyEngine};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

const BILLING: &str = concat!(
    "export function charge(amount: number): number {\n",
    "  return amount;\n",
    "}\n",
);

const CHECKOUT: &str = concat!(
    "import { charge } from \"./billing\";\n",
    "\n",
    "export function checkout(total: number): number {\n",
    "  return charge(total);\n",
    "}\n",
);

const BREAKING_CHARGE: &str = concat!(
    "export function charge(amount: number, currency: string): number {\n",
    "  return amount;\n",
    "}",
);

const COMPATIBLE_CHARGE: &str = concat!(
    "export function charge(amount: number, currency?: string): number {\n",
    "  return amount;\n",
    "}",
);

fn fixture() -> (FacetMcpHandler, Arc<Mutex<MvccCoordinator>>) {
    let mut files = BTreeMap::new();
    files.insert("src/billing.ts".to_owned(), BILLING.to_owned());
    files.insert("src/checkout.ts".to_owned(), CHECKOUT.to_owned());
    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
    let graph = PolyglotGraph::build_from_files(files, &policy).expect("graph");
    let coord = Arc::new(Mutex::new(MvccCoordinator::in_memory(graph, policy)));
    (
        FacetMcpHandler::new(PathBuf::from("."), Arc::clone(&coord)),
        coord,
    )
}

fn call(handler: &FacetMcpHandler, tool: &str, arguments: Value) -> Value {
    let resp = handler
        .handle_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": tool, "arguments": arguments }
        }))
        .expect("rpc response");
    assert!(
        resp.get("error").is_none(),
        "`{tool}` returned a JSON-RPC error: {resp}"
    );
    resp["result"]["structuredContent"].clone()
}

/// Mounts `charge` without its caller and stages a signature change that breaks the caller.
fn mount_and_stage_breaking_change(handler: &FacetMcpHandler) -> (String, String) {
    let mount = call(
        handler,
        "facet_mount",
        json!({ "target": "charge", "depth": 0, "include_tests": false }),
    );
    let tx_id = mount["tx_id"].as_str().expect("tx_id").to_owned();
    let anchors = mount["anchors"].as_array().expect("anchors");
    assert!(
        anchors
            .iter()
            .all(|a| !a["anchor"].as_str().unwrap_or("").ends_with("#checkout")),
        "the caller must stay outside the slice for this scenario: {anchors:?}"
    );
    let charge_id = anchors
        .iter()
        .find(|a| a["anchor"].as_str().unwrap_or("").ends_with("#charge"))
        .and_then(|a| a["id"].as_str())
        .expect("charge anchor id")
        .to_owned();

    let staged = call(
        handler,
        "facet_stage",
        json!({
            "tx_id": tx_id,
            "patches": [{ "id": charge_id, "new_body": BREAKING_CHARGE }]
        }),
    );
    assert_eq!(staged["status"], "EXPANSION_REQUIRED", "stage: {staged}");
    (tx_id, charge_id)
}

fn head_billing_source(coord: &Arc<Mutex<MvccCoordinator>>) -> String {
    let guard = coord.lock().expect("coordinator lock");
    guard
        .head_graph()
        .read_file_text("src/billing.ts")
        .expect("billing source")
        .into_owned()
}

#[test]
fn commit_is_refused_after_stage_reports_expansion_required() {
    let (handler, coord) = fixture();
    let (tx_id, _) = mount_and_stage_breaking_change(&handler);

    let committed = call(&handler, "facet_commit", json!({ "tx_id": tx_id }));

    assert_eq!(
        committed["status"], "EXPANSION_REQUIRED",
        "commit: {committed}"
    );
    assert!(committed["commit_lsn"].is_null(), "commit: {committed}");
    assert_eq!(head_billing_source(&coord), BILLING);
}

#[test]
fn restaging_a_clean_edit_lifts_the_commit_block() {
    let (handler, coord) = fixture();
    let (tx_id, charge_id) = mount_and_stage_breaking_change(&handler);

    let restaged = call(
        &handler,
        "facet_stage",
        json!({
            "tx_id": tx_id,
            "patches": [{ "id": charge_id, "new_body": COMPATIBLE_CHARGE }]
        }),
    );
    assert_eq!(restaged["status"], "READY_TO_COMMIT", "restage: {restaged}");

    let committed = call(&handler, "facet_commit", json!({ "tx_id": tx_id }));
    assert_eq!(committed["status"], "COMMITTED", "commit: {committed}");
    assert!(head_billing_source(&coord).contains("currency?: string"));
}

#[test]
fn facet_edit_on_a_blocked_transaction_does_not_commit_the_rejected_patch() {
    let (handler, coord) = fixture();
    let (tx_id, _) = mount_and_stage_breaking_change(&handler);

    let edited = call(
        &handler,
        "facet_edit",
        json!({
            "tx_id": tx_id,
            "file_ops": [{
                "op": "create",
                "path": "src/notes.ts",
                "content": "export const note = 1;\n"
            }]
        }),
    );

    // The broken caller joined the transaction when expansion was reported; it is still
    // unfixed, so verification fails instead of asking for the expansion again.
    assert_eq!(edited["status"], "VERIFY_FAILED", "edit: {edited}");
    assert_eq!(head_billing_source(&coord), BILLING);
}
