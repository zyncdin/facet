//! Staging is cumulative: each `stage` call adds to what the transaction already holds, the
//! way successive edits to a file build on each other. Nothing staged earlier is dropped
//! unless the caller resets the transaction.

use facet_core::{AnchorPatch, OutcomeStatus, SliceMode, TextReplace};
use facet_graph::{PolyglotGraph, SliceRequest};
use facet_mvcc::MvccCoordinator;
use facet_policy::{FacetConfig, PolicyEngine};
use std::collections::BTreeMap;

const PATH: &str = "src/math.ts";
const SOURCE: &str = concat!(
    "export function one(): number {\n",
    "  return 1;\n",
    "}\n",
    "\n",
    "export function two(): number {\n",
    "  return 2;\n",
    "}\n",
);

/// A coordinator with one transaction that has both functions mounted.
fn mounted() -> (MvccCoordinator, String) {
    let mut files = BTreeMap::new();
    files.insert(PATH.to_owned(), SOURCE.to_owned());
    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
    let graph = PolyglotGraph::build_from_files(files, &policy).expect("graph");
    let mut coord = MvccCoordinator::in_memory(graph, policy);
    let tx = coord
        .mount(
            &SliceRequest {
                target: "one, two".to_owned(),
                depth: 0,
                token_budget: 4000,
                ..SliceRequest::default()
            },
            "agent-a",
            SliceMode::Interactive,
        )
        .expect("mount")
        .tx_id
        .clone();
    (coord, tx)
}

fn replace(coord: &MvccCoordinator, tx: &str, selector: &str, old: &str, new: &str) -> AnchorPatch {
    let id = coord
        .get_transaction(tx)
        .expect("transaction")
        .projected
        .manifest
        .values()
        .find(|m| m.anchor.selector() == selector)
        .unwrap_or_else(|| panic!("`{selector}` not mounted"))
        .id
        .clone();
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

fn stage(coord: &mut MvccCoordinator, tx: &str, patch: AnchorPatch) -> OutcomeStatus {
    coord.stage(tx, vec![patch], vec![], false).status
}

fn committed_source(coord: &mut MvccCoordinator, tx: &str) -> String {
    let resp = coord.commit(tx);
    assert_eq!(resp.status, OutcomeStatus::Committed, "{resp:?}");
    coord
        .head_graph()
        .read_file_text(PATH)
        .expect("source")
        .into_owned()
}

#[test]
fn edits_staged_in_separate_calls_are_all_committed() {
    let (mut coord, tx) = mounted();
    let first = replace(&coord, &tx, "one", "return 1;", "return 10;");
    let second = replace(&coord, &tx, "two", "return 2;", "return 20;");

    assert_eq!(stage(&mut coord, &tx, first), OutcomeStatus::ReadyToCommit);
    assert_eq!(stage(&mut coord, &tx, second), OutcomeStatus::ReadyToCommit);

    let source = committed_source(&mut coord, &tx);
    assert!(source.contains("return 10;"), "{source}");
    assert!(source.contains("return 20;"), "{source}");
}

#[test]
fn a_later_edit_to_the_same_anchor_builds_on_the_earlier_one() {
    let (mut coord, tx) = mounted();
    let first = replace(&coord, &tx, "one", "return 1;", "return 10;");
    let second = replace(&coord, &tx, "one", "return 10;", "return 100;");

    assert_eq!(stage(&mut coord, &tx, first), OutcomeStatus::ReadyToCommit);
    assert_eq!(stage(&mut coord, &tx, second), OutcomeStatus::ReadyToCommit);

    let source = committed_source(&mut coord, &tx);
    assert!(source.contains("return 100;"), "{source}");
    assert!(source.contains("return 2;"), "{source}");
}

#[test]
fn repeating_an_identical_stage_call_does_not_apply_it_twice() {
    let (mut coord, tx) = mounted();
    let patch = replace(&coord, &tx, "one", "1;", "1 + 1;");

    assert_eq!(
        stage(&mut coord, &tx, patch.clone()),
        OutcomeStatus::ReadyToCommit
    );
    assert_eq!(stage(&mut coord, &tx, patch), OutcomeStatus::ReadyToCommit);

    let source = committed_source(&mut coord, &tx);
    assert!(source.contains("return 1 + 1;"), "{source}");
    assert!(!source.contains("1 + 1 + 1"), "{source}");
}

#[test]
fn a_rejected_stage_call_leaves_earlier_staged_edits_in_place() {
    let (mut coord, tx) = mounted();
    let good = replace(&coord, &tx, "one", "return 1;", "return 10;");
    let bad = replace(&coord, &tx, "two", "no such text", "return 20;");

    assert_eq!(stage(&mut coord, &tx, good), OutcomeStatus::ReadyToCommit);
    assert_eq!(stage(&mut coord, &tx, bad), OutcomeStatus::AnchorCorrupted);

    let source = committed_source(&mut coord, &tx);
    assert!(source.contains("return 10;"), "{source}");
    assert!(source.contains("return 2;"), "{source}");
}

#[test]
fn resetting_a_transaction_discards_everything_staged_so_far() {
    let (mut coord, tx) = mounted();
    let first = replace(&coord, &tx, "one", "return 1;", "return 10;");
    let second = replace(&coord, &tx, "two", "return 2;", "return 20;");

    assert_eq!(stage(&mut coord, &tx, first), OutcomeStatus::ReadyToCommit);
    coord.reset_staged(&tx).expect("reset");
    assert_eq!(stage(&mut coord, &tx, second), OutcomeStatus::ReadyToCommit);

    let source = committed_source(&mut coord, &tx);
    assert!(source.contains("return 1;"), "{source}");
    assert!(source.contains("return 20;"), "{source}");
}
