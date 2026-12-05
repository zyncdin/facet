//! A commit touches disk, the in-memory graph, and the `redb` state store. A failure part-way
//! must not leave some files written, and a failed state write must not pass silently.

use facet_core::{AnchorPatch, FileOp, OutcomeStatus, SliceMode, TextReplace};
use facet_graph::SliceRequest;
use facet_mvcc::MvccCoordinator;
use facet_policy::{FacetConfig, PolicyEngine};
use redb::{Database, TableDefinition};
use std::path::Path;

const ALPHA: &str = "export function alpha(): number {\n  return 1;\n}\n";

fn write_alpha(root: &Path) {
    std::fs::create_dir_all(root.join("src")).expect("mkdir src");
    std::fs::write(root.join("src/a.ts"), ALPHA).expect("write a.ts");
}

fn open(root: &Path) -> MvccCoordinator {
    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
    MvccCoordinator::open_repo(root.to_path_buf(), policy).expect("open_repo")
}

/// Mounts `alpha` and returns `(tx_id, patch)` where the patch changes its return value.
fn mount_alpha_edit(coord: &mut MvccCoordinator) -> (String, AnchorPatch) {
    let tx = coord
        .mount(
            &SliceRequest {
                target: "alpha".to_owned(),
                depth: 0,
                token_budget: 4000,
                ..SliceRequest::default()
            },
            "agent-a",
            SliceMode::Interactive,
        )
        .expect("mount");
    let id = tx
        .projected
        .manifest
        .values()
        .find(|m| m.anchor.selector() == "alpha")
        .expect("alpha anchor")
        .id
        .clone();
    let patch = AnchorPatch {
        id,
        replace: Some(vec![TextReplace {
            old: "return 1;".to_owned(),
            new: "return 2;".to_owned(),
            all: false,
        }]),
        new_body: None,
        delete: false,
        expected_hash: None,
    };
    (tx.tx_id.clone(), patch)
}

#[test]
fn a_failed_multi_file_flush_restores_files_already_written() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    write_alpha(root);
    let mut coord = open(root);

    let (tx_id, patch) = mount_alpha_edit(&mut coord);
    let staged = coord.stage_with_file_ops(
        &tx_id,
        vec![patch],
        vec![],
        vec![FileOp::Create {
            path: "src/b.ts".to_owned(),
            content: "export const beta = 1;\n".to_owned(),
        }],
        false,
    );
    assert_eq!(staged.status, OutcomeStatus::ReadyToCommit, "{staged:?}");

    // Something else claims `src/b.ts` as a non-empty directory before the commit lands, so the
    // second file of the flush cannot be written after `src/a.ts` already was.
    std::fs::create_dir_all(root.join("src/b.ts")).expect("mkdir blocker");
    std::fs::write(root.join("src/b.ts/keep.txt"), "blocker").expect("write blocker");

    let resp = coord.commit(&tx_id);

    assert_ne!(resp.status, OutcomeStatus::Committed, "{resp:?}");
    assert_eq!(
        std::fs::read_to_string(root.join("src/a.ts")).expect("read a.ts"),
        ALPHA,
        "a failed commit must leave every file as it was"
    );
    let leftovers: Vec<String> = std::fs::read_dir(root.join("src"))
        .expect("read src")
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains("facet_tmp"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "temp files left behind: {leftovers:?}"
    );
    assert_eq!(coord.current_lsn(), 1);
}

#[test]
fn commit_reports_when_undo_history_cannot_be_persisted() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    write_alpha(root);

    // A state store whose undo table has an incompatible layout: every undo write will fail.
    std::fs::create_dir_all(root.join(".facet")).expect("mkdir .facet");
    {
        const FOREIGN_UNDO: TableDefinition<u64, u64> = TableDefinition::new("facet_undo_zstd");
        let db = Database::create(root.join(".facet/state.redb")).expect("create state store");
        let wtx = db.begin_write().expect("begin write");
        wtx.open_table(FOREIGN_UNDO)
            .expect("open table")
            .insert(1, 1)
            .expect("insert");
        wtx.commit().expect("commit");
    }

    let mut coord = open(root);
    let (tx_id, patch) = mount_alpha_edit(&mut coord);
    let resp = coord.stage(&tx_id, vec![patch], vec![], true);

    assert_eq!(resp.status, OutcomeStatus::Committed, "{resp:?}");
    let message = resp.message.unwrap_or_default();
    assert!(
        message.contains("could not be persisted"),
        "the caller must learn that undo history was not saved, got: {message:?}"
    );
}
