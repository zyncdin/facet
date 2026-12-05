//! A class anchor spans the anchors of its methods. Edits to an enclosing anchor and to an
//! anchor nested inside it must never silently overwrite each other.

use facet_core::{AnchorPatch, ConflictKind, OutcomeStatus, SliceMode, StageResponse, TextReplace};
use facet_graph::{PolyglotGraph, SliceRequest};
use facet_mvcc::MvccCoordinator;
use facet_policy::{FacetConfig, PolicyEngine};
use std::collections::BTreeMap;

const LEDGER_PATH: &str = "src/ledger.ts";
const CLASS: &str = "ts:src/ledger.ts#Ledger";
const OPEN_METHOD: &str = "ts:src/ledger.ts#Ledger.open";

const LEDGER: &str = r#"export class Ledger {
  open(): string {
    return "open";
  }

  close(): string {
    return "closed";
  }
}
"#;

/// Whole-class rewrite authored against the original snapshot: only `close` changes.
const CLASS_REWRITE: &str = r#"export class Ledger {
  open(): string {
    return "open";
  }

  close(): string {
    return "sealed";
  }
}"#;

fn coordinator() -> MvccCoordinator {
    let mut files = BTreeMap::new();
    files.insert(LEDGER_PATH.to_owned(), LEDGER.to_owned());
    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
    let graph = PolyglotGraph::build_from_files(files, &policy).expect("graph");
    MvccCoordinator::in_memory(graph, policy)
}

fn mount(coord: &mut MvccCoordinator, target: &str, agent: &str) -> String {
    coord
        .mount(
            &SliceRequest {
                target: target.to_owned(),
                depth: 0,
                token_budget: 4000,
                include_callers: false,
                include_tests: false,
                agent_role: None,
            },
            agent,
            SliceMode::Interactive,
        )
        .expect("mount")
        .tx_id
        .clone()
}

fn anchor_id(coord: &MvccCoordinator, tx_id: &str, anchor: &str) -> String {
    coord
        .get_transaction(tx_id)
        .expect("transaction")
        .projected
        .manifest
        .values()
        .find(|m| m.anchor.to_string() == anchor)
        .unwrap_or_else(|| panic!("anchor `{anchor}` not mounted in `{tx_id}`"))
        .id
        .clone()
}

fn replace(id: String, old: &str, new: &str) -> AnchorPatch {
    AnchorPatch {
        id,
        replace: Some(vec![TextReplace {
            old: old.to_owned(),
            new: new.to_owned(),
            all: false,
        }]),
        new_body: None,
        delete: false,
        expected_hash: None,
    }
}

fn full_body(id: String, body: &str) -> AnchorPatch {
    AnchorPatch {
        id,
        replace: None,
        new_body: Some(body.to_owned()),
        delete: false,
        expected_hash: None,
    }
}

fn head_ledger(coord: &MvccCoordinator) -> String {
    coord
        .head_graph()
        .read_file_text(LEDGER_PATH)
        .expect("ledger source")
        .into_owned()
}

fn assert_write_write_conflict(resp: &StageResponse) {
    assert_eq!(
        resp.status,
        OutcomeStatus::SsiConflict,
        "response: {resp:?}"
    );
    let witness = resp.conflict_witness.as_ref().expect("conflict witness");
    assert_eq!(witness.conflict_kind, ConflictKind::WriteWrite);
}

#[test]
fn staging_an_anchor_and_one_nested_inside_it_names_both_anchors() {
    let mut coord = coordinator();
    let tx = mount(&mut coord, &format!("{CLASS}, {OPEN_METHOD}"), "agent-a");
    let class_id = anchor_id(&coord, &tx, CLASS);
    let method_id = anchor_id(&coord, &tx, OPEN_METHOD);

    let resp = coord.stage(
        &tx,
        vec![
            replace(class_id, "return \"closed\";", "return \"sealed\";"),
            replace(method_id, "return \"open\";", "return \"OPEN\";"),
        ],
        vec![],
        false,
    );

    assert_eq!(
        resp.status,
        OutcomeStatus::AnchorCorrupted,
        "response: {resp:?}"
    );
    let message = resp.message.expect("message");
    assert!(
        !message.contains("internal error"),
        "the agent needs an actionable message, got: {message}"
    );
    assert!(message.contains(CLASS), "message: {message}");
    assert!(message.contains(OPEN_METHOD), "message: {message}");
}

#[test]
fn whole_class_rewrite_conflicts_with_a_concurrent_method_commit() {
    let mut coord = coordinator();
    let tx_method = mount(&mut coord, OPEN_METHOD, "agent-method");
    let tx_class = mount(&mut coord, CLASS, "agent-class");

    let method_id = anchor_id(&coord, &tx_method, OPEN_METHOD);
    let committed = coord.stage(
        &tx_method,
        vec![replace(method_id, "return \"open\";", "return \"OPEN\";")],
        vec![],
        true,
    );
    assert_eq!(committed.status, OutcomeStatus::Committed);

    let class_id = anchor_id(&coord, &tx_class, CLASS);
    let resp = coord.stage(
        &tx_class,
        vec![full_body(class_id, CLASS_REWRITE)],
        vec![],
        true,
    );

    assert_write_write_conflict(&resp);
    assert!(
        head_ledger(&coord).contains("return \"OPEN\";"),
        "the committed method edit must survive: {}",
        head_ledger(&coord)
    );
}

#[test]
fn method_edit_conflicts_with_a_concurrent_whole_class_rewrite() {
    let mut coord = coordinator();
    let tx_class = mount(&mut coord, CLASS, "agent-class");
    let tx_method = mount(&mut coord, OPEN_METHOD, "agent-method");

    let class_id = anchor_id(&coord, &tx_class, CLASS);
    let committed = coord.stage(
        &tx_class,
        vec![full_body(class_id, CLASS_REWRITE)],
        vec![],
        true,
    );
    assert_eq!(committed.status, OutcomeStatus::Committed);

    let method_id = anchor_id(&coord, &tx_method, OPEN_METHOD);
    let resp = coord.stage(
        &tx_method,
        vec![replace(method_id, "return \"open\";", "return \"OPEN\";")],
        vec![],
        true,
    );

    assert_write_write_conflict(&resp);
}

#[test]
fn class_header_edit_merges_with_a_concurrent_method_commit() {
    let mut coord = coordinator();
    let tx_method = mount(&mut coord, OPEN_METHOD, "agent-method");
    let tx_class = mount(&mut coord, CLASS, "agent-class");

    let method_id = anchor_id(&coord, &tx_method, OPEN_METHOD);
    let method_commit = coord.stage(
        &tx_method,
        vec![replace(method_id, "return \"open\";", "return \"OPEN\";")],
        vec![],
        true,
    );
    assert_eq!(method_commit.status, OutcomeStatus::Committed);

    let class_id = anchor_id(&coord, &tx_class, CLASS);
    let class_commit = coord.stage(
        &tx_class,
        vec![replace(
            class_id,
            "export class Ledger {",
            "export class Ledger extends Object {",
        )],
        vec![],
        true,
    );

    assert_eq!(
        class_commit.status,
        OutcomeStatus::Committed,
        "response: {class_commit:?}"
    );
    let merged = head_ledger(&coord);
    assert!(
        merged.contains("export class Ledger extends Object {"),
        "{merged}"
    );
    assert!(merged.contains("return \"OPEN\";"), "{merged}");
}
