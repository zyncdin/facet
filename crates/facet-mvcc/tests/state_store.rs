//! Undo history and the audit ledger outlive the daemon in `.facet/state.redb`, stored
//! compressed: an undo record carries whole file texts.

use facet_core::{AnchorPatch, FileOp, OutcomeStatus, SliceMode, TextReplace};
use facet_graph::SliceRequest;
use facet_mvcc::MvccCoordinator;
use facet_policy::{FacetConfig, PolicyEngine};
use redb::{Database, ReadableTableMetadata, TableDefinition};
use std::path::Path;

const ALPHA: &str = "export function alpha(): number {\n  return 1;\n}\n";
const UNDO: TableDefinition<&str, &[u8]> = TableDefinition::new("facet_undo_zstd");
const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];

fn open(root: &Path) -> MvccCoordinator {
    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
    MvccCoordinator::open_repo(root.to_path_buf(), policy).expect("open_repo")
}

/// A file of many small functions, the kind of text undo records hold.
fn generated_module() -> String {
    (0..300)
        .map(|n| {
            format!(
                "export function step{n}(input: number): number {{\n  return input + {n};\n}}\n\n"
            )
        })
        .collect()
}

/// Commits an edit of `alpha` plus a new file, and returns the transaction id.
fn commit_edit(coord: &mut MvccCoordinator, created: &str) -> String {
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
    let tx_id = tx.tx_id.clone();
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
    let resp = coord.stage_with_file_ops(
        &tx_id,
        vec![patch],
        vec![],
        vec![FileOp::Create {
            path: "src/steps.ts".to_owned(),
            content: created.to_owned(),
        }],
        true,
    );
    assert_eq!(resp.status, OutcomeStatus::Committed, "{resp:?}");
    assert!(resp
        .message
        .is_none_or(|m| !m.contains("could not be persisted")));
    tx_id
}

#[test]
fn undo_history_and_audit_ledger_survive_a_restart_compressed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    std::fs::create_dir_all(root.join("src")).expect("mkdir src");
    std::fs::write(root.join("src/a.ts"), ALPHA).expect("write a.ts");
    let module = generated_module();

    let (tx_id, audit_len) = {
        let mut coord = open(root);
        let tx_id = commit_edit(&mut coord, &module);
        (tx_id, coord.audit_ledger().entries().len())
    };

    {
        let db = Database::open(root.join(".facet/state.redb")).expect("open store");
        let read = db.begin_read().expect("read");
        let undo = read.open_table(UNDO).expect("compressed undo table");
        assert_eq!(undo.len().expect("len"), 1);
        let row = undo.get(tx_id.as_str()).expect("get").expect("undo row");
        let bytes = row.value();
        assert_eq!(bytes[..4], ZSTD_MAGIC, "rows are zstd frames");
        assert!(
            bytes.len() * 3 < module.len(),
            "a {} byte row for a {} byte file is not compressed",
            bytes.len(),
            module.len()
        );
    }

    let mut coord = open(root);
    assert!(
        coord.undo_records().contains_key(&tx_id),
        "undo record restored"
    );
    assert_eq!(coord.audit_ledger().entries().len(), audit_len);
    assert!(
        coord.audit_ledger().verify_chain(),
        "audit hash chain intact"
    );

    coord.undo(&tx_id, false).expect("undo after restart");
    assert_eq!(
        std::fs::read_to_string(root.join("src/a.ts")).expect("read a.ts"),
        ALPHA
    );
    assert!(!root.join("src/steps.ts").exists(), "created file removed");
}

#[test]
fn opening_a_store_drops_the_uncompressed_tables_of_earlier_versions() {
    const OLD_UNDO: TableDefinition<&str, &str> = TableDefinition::new("facet_undo");
    const OLD_AUDIT: TableDefinition<u64, &str> = TableDefinition::new("facet_audit");
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    std::fs::create_dir_all(root.join(".facet")).expect("mkdir .facet");
    {
        let db = Database::create(root.join(".facet/state.redb")).expect("create store");
        let wtx = db.begin_write().expect("write");
        wtx.open_table(OLD_UNDO)
            .expect("old undo")
            .insert("tx_old", "{}")
            .expect("insert");
        wtx.open_table(OLD_AUDIT)
            .expect("old audit")
            .insert(1, "{}")
            .expect("insert");
        wtx.commit().expect("commit");
    }

    let coord = open(root);
    assert!(coord.undo_records().is_empty(), "old rows are not read");
    drop(coord);

    let db = Database::open(root.join(".facet/state.redb")).expect("open store");
    let read = db.begin_read().expect("read");
    assert!(read.open_table(OLD_UNDO).is_err(), "old undo table dropped");
    assert!(
        read.open_table(OLD_AUDIT).is_err(),
        "old audit table dropped"
    );
}
