//! `ssi.enabled = false` downgrades commits to plain snapshot isolation: stale reads no longer
//! abort a commit, but two transactions still cannot overwrite the same anchor.

use facet_core::{AnchorPatch, ConflictKind, OutcomeStatus, SliceMode, TextReplace};
use facet_graph::{PolyglotGraph, SliceRequest};
use facet_mvcc::MvccCoordinator;
use facet_policy::{FacetConfig, PolicyEngine};
use std::collections::BTreeMap;

fn coordinator(ssi_enabled: bool) -> MvccCoordinator {
    let mut files = BTreeMap::new();
    files.insert(
        "src/status.ts".to_owned(),
        "export type InvoiceStatus = \"draft\" | \"paid\";\n".to_owned(),
    );
    files.insert(
        "src/report.ts".to_owned(),
        concat!(
            "import type { InvoiceStatus } from \"./status.js\";\n",
            "\n",
            "export function formatStatus(status: InvoiceStatus): string {\n",
            "  switch (status) {\n",
            "    case \"draft\": return \"Draft\";\n",
            "    case \"paid\": return \"Paid\";\n",
            "  }\n",
            "}\n",
        )
        .to_owned(),
    );
    let mut config = FacetConfig::default();
    config.ssi.enabled = ssi_enabled;
    let policy = PolicyEngine::new(config).expect("policy");
    let graph = PolyglotGraph::build_from_files(files, &policy).expect("graph");
    MvccCoordinator::in_memory(graph, policy)
}

fn mount(coord: &mut MvccCoordinator, target: &str, agent: &str) -> String {
    coord
        .mount(
            &SliceRequest {
                target: target.to_owned(),
                depth: 1,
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

fn patch(
    coord: &MvccCoordinator,
    tx_id: &str,
    selector: &str,
    old: &str,
    new: &str,
) -> AnchorPatch {
    let id = coord
        .get_transaction(tx_id)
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

/// Agent A widens the enum while agent B, who read the old members, edits `formatStatus`.
fn commit_after_stale_read(coord: &mut MvccCoordinator) -> OutcomeStatus {
    let writer = mount(coord, "InvoiceStatus", "agent-a");
    let reader = mount(coord, "formatStatus", "agent-b");
    let widen = patch(
        coord,
        &writer,
        "InvoiceStatus",
        "\"paid\";",
        "\"paid\" | \"disputed\";",
    );
    assert_eq!(
        coord.stage(&writer, vec![widen], vec![], true).status,
        OutcomeStatus::Committed
    );
    let edit = patch(
        coord,
        &reader,
        "formatStatus",
        "\"Draft\"",
        "\"Draft Invoice\"",
    );
    coord.stage(&reader, vec![edit], vec![], true).status
}

#[test]
fn stale_reads_abort_the_commit_when_ssi_is_enabled() {
    let mut coord = coordinator(true);
    assert_eq!(
        commit_after_stale_read(&mut coord),
        OutcomeStatus::SsiConflict
    );
}

#[test]
fn stale_reads_do_not_abort_the_commit_when_ssi_is_disabled() {
    let mut coord = coordinator(false);
    assert_eq!(
        commit_after_stale_read(&mut coord),
        OutcomeStatus::Committed
    );
}

#[test]
fn write_write_conflicts_are_still_rejected_when_ssi_is_disabled() {
    let mut coord = coordinator(false);
    let first = mount(&mut coord, "InvoiceStatus", "agent-a");
    let second = mount(&mut coord, "InvoiceStatus", "agent-b");

    let a = patch(
        &coord,
        &first,
        "InvoiceStatus",
        "\"paid\";",
        "\"paid\" | \"void\";",
    );
    assert_eq!(
        coord.stage(&first, vec![a], vec![], true).status,
        OutcomeStatus::Committed
    );

    let b = patch(
        &coord,
        &second,
        "InvoiceStatus",
        "\"paid\";",
        "\"paid\" | \"late\";",
    );
    let resp = coord.stage(&second, vec![b], vec![], true);

    assert_eq!(resp.status, OutcomeStatus::SsiConflict, "{resp:?}");
    assert_eq!(
        resp.conflict_witness.expect("witness").conflict_kind,
        ConflictKind::WriteWrite
    );
}
