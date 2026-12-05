//! The write path as an agent experiences it: every response says what to do next, the
//! anchors a response mentions are immediately usable, and one-call edits hit the right code.

use facet_graph::PolyglotGraph;
use facet_mcp::FacetMcpHandler;
use facet_mvcc::{CheckKind, CheckOutcome, EventKind, MvccCoordinator};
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

struct Fixture {
    handler: FacetMcpHandler,
    coord: Arc<Mutex<MvccCoordinator>>,
}

impl Fixture {
    fn new(files: &[(&str, &str)]) -> Self {
        let files: BTreeMap<String, String> = files
            .iter()
            .map(|(path, source)| ((*path).to_owned(), (*source).to_owned()))
            .collect();
        let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
        let graph = PolyglotGraph::build_from_files(files, &policy).expect("graph");
        let coord = Arc::new(Mutex::new(MvccCoordinator::in_memory(graph, policy)));
        Self {
            handler: FacetMcpHandler::new(PathBuf::from("."), Arc::clone(&coord)),
            coord,
        }
    }

    fn billing() -> Self {
        Self::new(&[("src/billing.ts", BILLING), ("src/checkout.ts", CHECKOUT)])
    }

    fn rpc(&self, tool: &str, arguments: Value) -> Value {
        self.handler
            .handle_rpc(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": { "name": tool, "arguments": arguments }
            }))
            .expect("rpc response")
    }

    fn call(&self, tool: &str, arguments: Value) -> Value {
        let resp = self.rpc(tool, arguments);
        assert!(resp.get("error").is_none(), "`{tool}` failed: {resp}");
        resp["result"]["structuredContent"].clone()
    }

    fn source(&self, path: &str) -> String {
        self.coord
            .lock()
            .expect("lock")
            .head_graph()
            .read_file_text(path)
            .unwrap_or_else(|| panic!("no `{path}`"))
            .into_owned()
    }

    fn active_transactions(&self) -> usize {
        self.coord.lock().expect("lock").active_transactions().len()
    }

    /// Mounts `charge` alone and returns `(tx_id, anchor id of charge)`.
    fn mount_charge(&self) -> (String, String) {
        let mount = self.call(
            "facet_mount",
            json!({ "target": "charge", "depth": 0, "include_tests": false }),
        );
        let id = mount["anchors"]
            .as_array()
            .expect("anchors")
            .iter()
            .find(|a| a["anchor"].as_str().unwrap_or("").ends_with("#charge"))
            .and_then(|a| a["id"].as_str())
            .expect("charge id")
            .to_owned();
        (mount["tx_id"].as_str().expect("tx_id").to_owned(), id)
    }
}

#[test]
fn callers_reported_by_expansion_required_can_be_patched_right_away() {
    let fx = Fixture::billing();
    let (tx_id, charge_id) = fx.mount_charge();

    let staged = fx.call(
        "facet_stage",
        json!({ "tx_id": tx_id, "patches": [{ "id": charge_id, "new_body": BREAKING_CHARGE }] }),
    );
    assert_eq!(staged["status"], "EXPANSION_REQUIRED", "{staged}");
    let caller_id = staged["auto_expanded_anchors"][0]["id"]
        .as_str()
        .expect("expanded caller id")
        .to_owned();

    // The caller is now part of the transaction, so its id works in the very next call.
    let fixed = fx.call(
        "facet_stage",
        json!({
            "tx_id": tx_id,
            "patches": [{
                "id": caller_id,
                "replace": [{ "old": "charge(total)", "new": "charge(total, \"USD\")" }]
            }]
        }),
    );
    assert_eq!(fixed["status"], "READY_TO_COMMIT", "{fixed}");

    let committed = fx.call("facet_commit", json!({ "tx_id": tx_id }));
    assert_eq!(committed["status"], "COMMITTED", "{committed}");
    assert!(fx.source("src/billing.ts").contains("currency: string"));
    assert!(fx
        .source("src/checkout.ts")
        .contains("charge(total, \"USD\")"));
}

#[test]
fn write_responses_say_what_to_do_next() {
    let fx = Fixture::billing();
    let (tx_id, charge_id) = fx.mount_charge();

    let ready = fx.call(
        "facet_stage",
        json!({
            "tx_id": tx_id,
            "patches": [{ "id": charge_id, "replace": [{ "old": "return amount;", "new": "return amount * 1;" }] }]
        }),
    );
    assert_eq!(ready["status"], "READY_TO_COMMIT", "{ready}");
    assert!(
        ready["next_step"]
            .as_str()
            .unwrap_or("")
            .contains("facet_commit"),
        "{ready}"
    );

    let blocked = fx.call(
        "facet_stage",
        json!({ "tx_id": tx_id, "patches": [{ "id": charge_id, "new_body": BREAKING_CHARGE }] }),
    );
    assert_eq!(blocked["status"], "EXPANSION_REQUIRED", "{blocked}");
    let caller_id = blocked["auto_expanded_anchors"][0]["id"]
        .as_str()
        .expect("id");
    let next = blocked["next_step"].as_str().unwrap_or("");
    assert!(next.contains("facet_stage"), "{blocked}");
    assert!(next.contains(caller_id), "{blocked}");

    let committed = fx.call(
        "facet_stage",
        json!({ "tx_id": tx_id, "reset": true, "auto_commit": true,
                "patches": [{ "id": charge_id, "replace": [{ "old": "return amount;", "new": "return amount + 0;" }] }] }),
    );
    assert_eq!(committed["status"], "COMMITTED", "{committed}");
    assert!(
        committed["next_step"]
            .as_str()
            .unwrap_or("")
            .contains("facet_undo"),
        "{committed}"
    );
}

#[test]
fn stage_responses_preview_the_diff_that_would_be_written() {
    let fx = Fixture::billing();
    let (tx_id, charge_id) = fx.mount_charge();

    let staged = fx.call(
        "facet_stage",
        json!({
            "tx_id": tx_id,
            "patches": [{ "id": charge_id, "replace": [{ "old": "return amount;", "new": "return amount * 2;" }] }]
        }),
    );

    let diff = staged["diff"]
        .as_str()
        .unwrap_or_else(|| panic!("no diff: {staged}"));
    assert!(diff.contains("-  return amount;"), "{diff}");
    assert!(diff.contains("+  return amount * 2;"), "{diff}");
    assert!(diff.contains("src/billing.ts"), "{diff}");
}

#[test]
fn reset_discards_edits_staged_earlier_in_the_transaction() {
    let fx = Fixture::billing();
    let (tx_id, charge_id) = fx.mount_charge();

    fx.call(
        "facet_stage",
        json!({
            "tx_id": tx_id,
            "patches": [{ "id": charge_id, "replace": [{ "old": "return amount;", "new": "return 0;" }] }]
        }),
    );
    let committed = fx.call(
        "facet_stage",
        json!({
            "tx_id": tx_id,
            "reset": true,
            "auto_commit": true,
            "patches": [{ "id": charge_id, "replace": [{ "old": "return amount;", "new": "return amount * 3;" }] }]
        }),
    );

    assert_eq!(committed["status"], "COMMITTED", "{committed}");
    assert!(fx.source("src/billing.ts").contains("return amount * 3;"));
}

#[test]
fn a_patch_can_name_its_anchor_by_uri_or_by_selector() {
    let fx = Fixture::billing();
    let (tx_id, _) = fx.mount_charge();

    let by_uri = fx.call(
        "facet_stage",
        json!({
            "tx_id": tx_id,
            "patches": [{ "id": "ts:src/billing.ts#charge", "replace": [{ "old": "return amount;", "new": "return amount + 1;" }] }]
        }),
    );
    assert_eq!(by_uri["status"], "READY_TO_COMMIT", "{by_uri}");

    let by_selector = fx.call(
        "facet_stage",
        json!({
            "tx_id": tx_id,
            "auto_commit": true,
            "patches": [{ "id": "charge", "replace": [{ "old": "amount + 1", "new": "amount + 2" }] }]
        }),
    );
    assert_eq!(by_selector["status"], "COMMITTED", "{by_selector}");
    assert!(fx.source("src/billing.ts").contains("return amount + 2;"));
}

/// A whole-file op that gives `charge` a second required parameter.
fn widen_charge_signature() -> Value {
    json!({
        "op": "replace",
        "path": "src/billing.ts",
        "replace": [{
            "old": "charge(amount: number)",
            "new": "charge(amount: number, currency: string)"
        }]
    })
}

#[test]
fn a_signature_change_made_with_a_file_op_is_checked_against_its_callers() {
    let fx = Fixture::billing();

    let blocked = fx.call(
        "facet_edit",
        json!({ "file_ops": [widen_charge_signature()] }),
    );

    assert_eq!(blocked["status"], "EXPANSION_REQUIRED", "{blocked}");
    assert_eq!(fx.source("src/billing.ts"), BILLING);
    let caller = &blocked["auto_expanded_anchors"][0];
    assert_eq!(caller["anchor"], "ts:src/checkout.ts#checkout", "{blocked}");

    // The caller joined the transaction, so fixing it by id completes the change.
    let committed = fx.call(
        "facet_stage",
        json!({
            "tx_id": blocked["tx_id"],
            "auto_commit": true,
            "patches": [{
                "id": caller["id"],
                "replace": [{ "old": "charge(total)", "new": "charge(total, \"USD\")" }]
            }]
        }),
    );
    assert_eq!(committed["status"], "COMMITTED", "{committed}");
    assert!(fx.source("src/billing.ts").contains("currency: string"));
    assert!(fx
        .source("src/checkout.ts")
        .contains("charge(total, \"USD\")"));
}

#[test]
fn file_ops_that_update_the_callers_too_commit_in_one_call() {
    let fx = Fixture::billing();

    let committed = fx.call(
        "facet_edit",
        json!({ "file_ops": [
            widen_charge_signature(),
            {
                "op": "replace",
                "path": "src/checkout.ts",
                "replace": [{ "old": "charge(total)", "new": "charge(total, \"USD\")" }]
            }
        ] }),
    );

    assert_eq!(committed["status"], "COMMITTED", "{committed}");
    assert!(fx
        .source("src/checkout.ts")
        .contains("charge(total, \"USD\")"));
}

#[test]
fn a_caller_left_broken_in_a_file_the_transaction_rewrites_blocks_the_commit() {
    let fx = Fixture::billing();

    // The caller's file is rewritten too, but its call still passes one argument.
    let blocked = fx.call(
        "facet_edit",
        json!({ "file_ops": [
            widen_charge_signature(),
            {
                "op": "replace",
                "path": "src/checkout.ts",
                "replace": [{
                    "old": "return charge(total);",
                    "new": "const paid = charge(total);\n  return paid;"
                }]
            }
        ] }),
    );

    assert_eq!(blocked["status"], "VERIFY_FAILED", "{blocked}");
    assert_eq!(fx.source("src/billing.ts"), BILLING);
    assert_eq!(fx.source("src/checkout.ts"), CHECKOUT);
    let diagnostic = &blocked["diagnostics"][0];
    assert_eq!(diagnostic["code"], "CONTRACT_ARITY_MISMATCH", "{blocked}");
    assert_eq!(
        diagnostic["anchor"], "ts:src/checkout.ts#checkout",
        "{blocked}"
    );

    // One more file op on the same transaction fixes the call and lets it through.
    let committed = fx.call(
        "facet_edit",
        json!({
            "tx_id": blocked["tx_id"],
            "file_ops": [{
                "op": "replace",
                "path": "src/checkout.ts",
                "replace": [{ "old": "charge(total)", "new": "charge(total, \"USD\")" }]
            }]
        }),
    );
    assert_eq!(committed["status"], "COMMITTED", "{committed}");
    assert!(fx
        .source("src/checkout.ts")
        .contains("const paid = charge(total, \"USD\");"));
}

const TOTAL_A: &str = "export function total(): number {\n  return 1;\n}\n";
const TOTAL_B: &str = "export function total(): number {\n  return 2;\n}\n";

#[test]
fn facet_patch_edits_the_anchor_that_contains_the_text() {
    let fx = Fixture::new(&[("src/a.ts", TOTAL_A), ("src/b.ts", TOTAL_B)]);

    let patched = fx.call(
        "facet_patch",
        json!({ "target": "total", "replace": [{ "old": "return 2;", "new": "return 22;" }] }),
    );

    assert_eq!(patched["status"], "COMMITTED", "{patched}");
    assert_eq!(fx.source("src/a.ts"), TOTAL_A);
    assert!(fx.source("src/b.ts").contains("return 22;"));
}

#[test]
fn facet_patch_refuses_an_ambiguous_target_and_names_the_candidates() {
    let fx = Fixture::new(&[("src/a.ts", TOTAL_A), ("src/b.ts", TOTAL_B)]);

    let resp = fx.rpc(
        "facet_patch",
        json!({ "target": "total", "replace": [{ "old": "return", "new": "return 0 +" }] }),
    );

    let message = resp["error"]["message"]
        .as_str()
        .unwrap_or_else(|| panic!("expected an error: {resp}"));
    assert!(message.contains("ts:src/a.ts#total"), "{message}");
    assert!(message.contains("ts:src/b.ts#total"), "{message}");
    assert_eq!(fx.source("src/a.ts"), TOTAL_A);
    assert_eq!(fx.source("src/b.ts"), TOTAL_B);
    assert_eq!(
        fx.active_transactions(),
        0,
        "a refused patch must not leave a transaction open"
    );
}

#[test]
fn facet_patch_edits_a_signature_and_its_caller_in_one_call() {
    let fx = Fixture::billing();

    let patched = fx.call(
        "facet_patch",
        json!({ "edits": [
            { "target": "charge", "new_body": BREAKING_CHARGE },
            {
                "target": "checkout",
                "replace": [{ "old": "return charge(total);", "new": "return charge(total, \"USD\");" }]
            }
        ] }),
    );

    assert_eq!(patched["status"], "COMMITTED", "{patched}");
    assert!(fx.source("src/billing.ts").contains("currency: string"));
    assert!(fx
        .source("src/checkout.ts")
        .contains("return charge(total, \"USD\");"));
    assert_eq!(fx.active_transactions(), 0);
}

#[test]
fn facet_patch_with_edits_writes_nothing_when_one_edit_cannot_be_applied() {
    let fx = Fixture::billing();

    let patched = fx.call(
        "facet_patch",
        json!({ "edits": [
            { "target": "charge", "replace": [{ "old": "return amount;", "new": "return amount * 2;" }] },
            { "target": "checkout", "replace": [{ "old": "no such text", "new": "x" }] }
        ] }),
    );

    assert_eq!(patched["status"], "ANCHOR_CORRUPTED", "{patched}");
    assert_eq!(patched["transaction_closed"], true, "{patched}");
    assert_eq!(fx.source("src/billing.ts"), BILLING);
    assert_eq!(fx.source("src/checkout.ts"), CHECKOUT);
    assert_eq!(fx.active_transactions(), 0);
}

#[test]
fn facet_patch_takes_a_target_or_edits_but_not_both() {
    let fx = Fixture::billing();

    let resp = fx.rpc(
        "facet_patch",
        json!({
            "target": "charge",
            "edits": [{ "target": "checkout", "new_body": "x" }]
        }),
    );

    assert!(resp["error"]["message"].is_string(), "{resp}");
    assert_eq!(fx.source("src/billing.ts"), BILLING);
    assert_eq!(fx.active_transactions(), 0);
}

#[test]
fn a_run_of_tests_shows_in_the_events_even_when_there_is_nothing_to_run() {
    let fx = Fixture::billing();
    let (tx_id, charge_id) = fx.mount_charge();

    let run = fx.call("facet_test", json!({ "tx_id": tx_id }));
    assert_eq!(run["status"], "NO_LINKED_TESTS", "{run}");
    // Tests asked for as a gate of a stage are a check like any other.
    let staged = fx.call(
        "facet_stage",
        json!({
            "tx_id": tx_id,
            "run_tests": true,
            "patches": [{ "id": charge_id, "replace": [{ "old": "return amount;", "new": "return amount * 1;" }] }]
        }),
    );
    assert_eq!(staged["status"], "READY_TO_COMMIT", "{staged}");

    let coord = fx.coord.lock().expect("lock");
    let checks: Vec<_> = coord
        .events()
        .iter()
        .filter(|event| event.tx_id == tx_id)
        .filter_map(|event| {
            event
                .check
                .map(|check| (event.kind, check.kind, check.outcome))
        })
        .collect();
    assert_eq!(
        checks,
        [
            (EventKind::CheckStarted, CheckKind::Tests, None),
            (
                EventKind::CheckFinished,
                CheckKind::Tests,
                Some(CheckOutcome::NotRun)
            ),
            (EventKind::CheckStarted, CheckKind::Tests, None),
            (
                EventKind::CheckFinished,
                CheckKind::Tests,
                Some(CheckOutcome::NotRun)
            ),
        ]
    );
}

const TALLY: &str = concat!(
    "export function tally(items: number[]): number {\n",
    "  let sum = 0;\n",
    "  for (const item of items) sum = sum + item;\n",
    "  return sum;\n",
    "}\n",
);

#[test]
fn a_replace_changes_every_occurrence_when_it_says_all() {
    let fx = Fixture::new(&[("src/tally.ts", TALLY)]);

    // `sum` is written four times: an edit of one is refused, and says what to pass.
    let once = fx.rpc(
        "facet_patch",
        json!({ "target": "tally", "replace": [{ "old": "sum", "new": "total" }] }),
    );
    let refused = once.to_string();
    assert!(refused.contains("matched 4 times"), "{refused}");
    assert!(refused.contains("all: true"), "{refused}");
    assert_eq!(fx.source("src/tally.ts"), TALLY);

    let patched = fx.call(
        "facet_patch",
        json!({ "target": "tally", "replace": [{ "old": "sum", "new": "total", "all": true }] }),
    );
    assert_eq!(patched["status"], "COMMITTED", "{patched}");
    assert_eq!(fx.source("src/tally.ts"), TALLY.replace("sum", "total"));

    // A `replace` on a file takes it too.
    let edited = fx.call(
        "facet_edit",
        json!({ "file_ops": [{
            "op": "replace",
            "path": "src/tally.ts",
            "replace": [{ "old": "total", "new": "sum", "all": true }]
        }] }),
    );
    assert_eq!(edited["status"], "COMMITTED", "{edited}");
    assert_eq!(fx.source("src/tally.ts"), TALLY);
}

#[test]
fn every_replace_a_tool_takes_offers_all() {
    let fx = Fixture::billing();
    let listed = fx
        .handler
        .handle_rpc(&json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }))
        .expect("the tools");
    let input_of = |tool: &str| {
        listed["result"]["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .find(|listed| listed["name"] == tool)
            .unwrap_or_else(|| panic!("no `{tool}`"))["inputSchema"]["properties"]
            .clone()
    };
    let replaces = [
        input_of("facet_patch")["replace"].clone(),
        input_of("facet_stage")["patches"]["items"]["properties"]["replace"].clone(),
        input_of("facet_stage")["file_ops"]["items"]["properties"]["replace"].clone(),
        input_of("facet_edit")["file_ops"]["items"]["properties"]["replace"].clone(),
    ];

    for replace in replaces {
        assert_eq!(
            replace["items"]["properties"]["all"]["type"], "boolean",
            "{replace}"
        );
    }
}

#[test]
fn a_file_the_call_creates_or_deletes_is_named_in_the_diff_and_not_repeated() {
    const REFUND: &str = "export function refund(amount: number): number {\n  return -amount;\n}\n";
    let fx = Fixture::billing();
    let staged = fx.call(
        "facet_edit",
        json!({ "auto_commit": false, "file_ops": [
            { "op": "create", "path": "src/refund.ts", "content": REFUND },
            { "op": "delete", "path": "src/checkout.ts" },
            {
                "op": "replace",
                "path": "src/billing.ts",
                "replace": [{ "old": "return amount;", "new": "return amount * 1;" }]
            }
        ] }),
    );
    let diff = staged["diff"].as_str().expect("a diff").to_owned();

    // A change to a file that stays is shown line by line.
    assert!(diff.contains("+  return amount * 1;"), "{diff}");
    // The file the call sent and the one it removes are named, with their sizes.
    assert!(
        diff.contains("--- /dev/null\n+++ b/src/refund.ts\n@@ new file, 3 lines @@\n"),
        "{diff}"
    );
    assert!(
        diff.contains("--- a/src/checkout.ts\n+++ /dev/null\n@@ deleted file, 5 lines @@\n"),
        "{diff}"
    );
    assert!(!diff.contains("return -amount;"), "{diff}");
    assert!(!diff.contains("return charge(total);"), "{diff}");

    // The diff in full stays one read away.
    let tx_id = staged["tx_id"].as_str().expect("tx_id");
    let read = fx
        .handler
        .handle_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "resources/read",
            "params": { "uri": format!("facet://tx/{tx_id}/diff") }
        }))
        .expect("the resource");
    let whole = read["result"]["contents"][0]["text"]
        .as_str()
        .expect("the whole diff");
    assert!(whole.contains("+  return -amount;"), "{whole}");
    assert!(whole.contains("-  return charge(total);"), "{whole}");
}

#[test]
fn rust_new_blocks_without_insert_after_land_before_cfg_test_module() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    std::fs::create_dir_all(root.join("src")).expect("mkdir src");
    std::fs::write(
        root.join("src/lib.rs"),
        concat!(
            "pub fn base() -> i32 {\n",
            "    1\n",
            "}\n",
            "\n",
            "#[cfg(test)]\n",
            "mod tests {\n",
            "    use super::base;\n",
            "\n",
            "    #[test]\n",
            "    fn base_is_one() {\n",
            "        assert_eq!(base(), 1);\n",
            "    }\n",
            "}\n",
        ),
    )
    .expect("write lib.rs");

    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
    let coord = MvccCoordinator::open_repo(root.to_path_buf(), policy).expect("open_repo");
    let handler = FacetMcpHandler::new(root.to_path_buf(), Arc::new(Mutex::new(coord)));

    let mounted = handler
        .handle_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "facet_mount", "arguments": { "target": "base", "depth": 0 } }
        }))
        .expect("mount");
    let tx_id = mounted["result"]["structuredContent"]["tx_id"]
        .as_str()
        .expect("tx_id");

    let staged = handler
        .handle_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "facet_stage",
                "arguments": {
                    "tx_id": tx_id,
                    "auto_commit": true,
                    "new_blocks": [
                        {
                            "anchor": "rs:src/lib.rs#added_one",
                            "body": "pub fn added_one() -> i32 {\n    2\n}"
                        },
                        {
                            "anchor": "rs:src/lib.rs#added_two",
                            "body": "pub fn added_two() -> i32 {\n    3\n}"
                        }
                    ]
                }
            }
        }))
        .expect("stage");
    assert_eq!(
        staged["result"]["structuredContent"]["status"], "COMMITTED",
        "{staged}"
    );

    let after = std::fs::read_to_string(root.join("src/lib.rs")).expect("read lib.rs");
    let one_pos = after.find("pub fn added_one").expect("added_one written");
    let two_pos = after.find("pub fn added_two").expect("added_two written");
    let cfg_test_pos = after.find("#[cfg(test)]").expect("cfg(test) preserved");
    assert!(
        one_pos < two_pos && two_pos < cfg_test_pos,
        "new items must appear before #[cfg(test)]:\n{after}"
    );
}

#[test]
fn rust_new_block_appends_at_eof_when_no_cfg_test_or_when_adding_test_module() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    std::fs::create_dir_all(root.join("src")).expect("mkdir src");
    std::fs::write(
        root.join("src/lib.rs"),
        "pub fn base() -> i32 {\n    1\n}\n",
    )
    .expect("write lib.rs");

    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
    let coord = MvccCoordinator::open_repo(root.to_path_buf(), policy).expect("open_repo");
    let handler = FacetMcpHandler::new(root.to_path_buf(), Arc::new(Mutex::new(coord)));

    let mounted = handler
        .handle_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "facet_mount", "arguments": { "target": "base", "depth": 0 } }
        }))
        .expect("mount");
    let tx_id = mounted["result"]["structuredContent"]["tx_id"]
        .as_str()
        .expect("tx_id");

    let staged = handler
        .handle_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "facet_stage",
                "arguments": {
                    "tx_id": tx_id,
                    "auto_commit": true,
                    "new_blocks": [
                        {
                            "anchor": "rs:src/lib.rs#helper",
                            "body": "pub fn helper() -> i32 {\n    2\n}"
                        },
                        {
                            "anchor": "rs:src/lib.rs#tests",
                            "body": "#[cfg(test)]\nmod tests {\n    #[test]\n    fn ok() {\n        assert_eq!(1, 1);\n    }\n}"
                        }
                    ]
                }
            }
        }))
        .expect("stage");
    assert_eq!(
        staged["result"]["structuredContent"]["status"], "COMMITTED",
        "{staged}"
    );

    let after = std::fs::read_to_string(root.join("src/lib.rs")).expect("read lib.rs");
    let base_pos = after.find("pub fn base").expect("base");
    let helper_pos = after.find("pub fn helper").expect("helper");
    let tests_pos = after.find("#[cfg(test)]").expect("tests");
    assert!(
        base_pos < helper_pos && helper_pos < tests_pos,
        "expected base < helper < #[cfg(test)]:\n{after}"
    );
}
