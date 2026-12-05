//! When a rebase cannot replay the staged edits onto `HEAD`, the caller must be told, and a
//! commit must not report success for edits that were dropped.

use facet_core::{AnchorPatch, OutcomeStatus, SliceMode, TextReplace};
use facet_graph::{PolyglotGraph, SliceRequest};
use facet_mvcc::MvccCoordinator;
use facet_policy::{FacetConfig, PolicyEngine};
use std::collections::BTreeMap;

const PATH: &str = "src/math.ts";

fn coordinator() -> MvccCoordinator {
    let mut files = BTreeMap::new();
    files.insert(
        PATH.to_owned(),
        "export function one(): number {\n  return 1;\n}\n".to_owned(),
    );
    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
    let graph = PolyglotGraph::build_from_files(files, &policy).expect("graph");
    MvccCoordinator::in_memory(graph, policy)
}

fn mount(coord: &mut MvccCoordinator, agent: &str) -> String {
    coord
        .mount(
            &SliceRequest {
                target: "one".to_owned(),
                depth: 0,
                token_budget: 4000,
                ..SliceRequest::default()
            },
            agent,
            SliceMode::Interactive,
        )
        .expect("mount")
        .tx_id
        .clone()
}

fn replace(coord: &MvccCoordinator, tx: &str, old: &str, new: &str) -> AnchorPatch {
    let id = coord
        .get_transaction(tx)
        .expect("transaction")
        .projected
        .manifest
        .values()
        .find(|m| m.anchor.selector() == "one")
        .expect("anchor")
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

/// Two agents edit the same line; the first commits, so the second's edit no longer applies.
fn loser_after_rebase() -> (MvccCoordinator, String, facet_mvcc::RebaseResult) {
    let mut coord = coordinator();
    let winner = mount(&mut coord, "agent-a");
    let loser = mount(&mut coord, "agent-b");

    let win = replace(&coord, &winner, "return 1;", "return 11;");
    assert_eq!(
        coord.stage(&winner, vec![win], vec![], true).status,
        OutcomeStatus::Committed
    );

    let lose = replace(&coord, &loser, "return 1;", "return 111;");
    assert_eq!(
        coord.stage(&loser, vec![lose], vec![], true).status,
        OutcomeStatus::SsiConflict
    );

    let rebased = coord.rebase(&loser).expect("rebase");
    (coord, loser, rebased)
}

#[test]
fn rebase_reports_staged_edits_that_no_longer_apply() {
    let (_, _, rebased) = loser_after_rebase();

    assert_eq!(rebased.preserved_staged_patches, 0);
    let reason = rebased
        .dropped_staged_edits
        .expect("the caller must learn that its staged edit was dropped");
    assert!(reason.contains("not found"), "reason: {reason}");
    assert!(rebased.updated_slice_document.contains("return 11;"));
}

#[test]
fn commit_after_a_failed_replay_does_not_claim_success() {
    let (mut coord, loser, _) = loser_after_rebase();

    let resp = coord.commit(&loser);

    assert_ne!(resp.status, OutcomeStatus::Committed, "{resp:?}");
    assert!(
        resp.message.unwrap_or_default().contains("stage"),
        "the message must tell the caller to stage again"
    );
}

#[test]
fn staging_against_the_refreshed_slice_commits_normally() {
    let (mut coord, loser, _) = loser_after_rebase();

    let retry = replace(&coord, &loser, "return 11;", "return 111;");
    let resp = coord.stage(&loser, vec![retry], vec![], true);

    assert_eq!(resp.status, OutcomeStatus::Committed, "{resp:?}");
    assert!(coord
        .head_graph()
        .read_file_text(PATH)
        .expect("source")
        .contains("return 111;"));
}
