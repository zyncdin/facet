//! The rw-antidependency edge list is diagnostic state shown by `facet_status` and the HUD.
//! It must describe live transactions only, not grow for the lifetime of the daemon.

use facet_core::{AnchorPatch, OutcomeStatus, SliceMode, TextReplace};
use facet_graph::{PolyglotGraph, SliceRequest};
use facet_mvcc::MvccCoordinator;
use facet_policy::{FacetConfig, PolicyEngine};
use std::collections::BTreeMap;

fn coordinator() -> MvccCoordinator {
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
    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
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

/// Agent A adds an enum member while agent B still holds a stale `enum_members` read.
/// Returns `(writer_tx, stale_reader_tx)` with the reader's commit already rejected once.
fn stale_reader_scenario(coord: &mut MvccCoordinator) -> (String, String) {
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

    let stale = patch(
        coord,
        &reader,
        "formatStatus",
        "\"Draft\"",
        "\"Draft Invoice\"",
    );
    assert_eq!(
        coord.stage(&reader, vec![stale], vec![], true).status,
        OutcomeStatus::SsiConflict
    );
    (writer, reader)
}

fn edges_between(coord: &MvccCoordinator, reader: &str, writer: &str) -> usize {
    coord
        .ssi_table()
        .edges
        .iter()
        .filter(|e| e.reader_tx == reader && e.writer_tx == writer)
        .count()
}

#[test]
fn retrying_a_rejected_commit_does_not_duplicate_its_rw_edge() {
    let mut coord = coordinator();
    let (writer, reader) = stale_reader_scenario(&mut coord);
    assert_eq!(edges_between(&coord, &reader, &writer), 1);

    assert_eq!(coord.commit(&reader).status, OutcomeStatus::SsiConflict);
    assert_eq!(coord.commit(&reader).status, OutcomeStatus::SsiConflict);

    assert_eq!(edges_between(&coord, &reader, &writer), 1);
}

#[test]
fn rw_edges_are_dropped_once_their_transactions_are_gone() {
    let mut coord = coordinator();
    let (_, reader) = stale_reader_scenario(&mut coord);
    assert!(!coord.ssi_table().edges.is_empty());

    coord.abort(&reader).expect("abort");

    assert!(
        coord.ssi_table().edges.is_empty(),
        "no transaction is active, yet edges remain: {:?}",
        coord.ssi_table().edges
    );
}

#[test]
fn rebasing_clears_the_stale_read_edges_of_that_transaction() {
    let mut coord = coordinator();
    let (writer, reader) = stale_reader_scenario(&mut coord);

    coord.rebase(&reader).expect("rebase");

    assert_eq!(edges_between(&coord, &reader, &writer), 0);
}
