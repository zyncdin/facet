use facet_core::{AnchorPatch, OutcomeStatus, SliceMode, TextReplace};
use facet_graph::SliceRequest;
use facet_mvcc::{spawn_workspace_watcher, EventKind, MvccCoordinator};
use facet_policy::{FacetConfig, PolicyEngine};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[test]
fn live_os_file_watcher_detects_human_save_and_trips_cahill_ssi_on_active_agent() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    std::fs::create_dir_all(root.join("src")).expect("mkdir src");
    std::fs::write(
        root.join("src/status.ts"),
        "export type InvoiceStatus = \"draft\" | \"paid\";\n",
    )
    .expect("write status");
    std::fs::write(
        root.join("src/report.ts"),
        r#"import type { InvoiceStatus } from "./status.js";

export function formatStatus(status: InvoiceStatus): string {
  switch (status) {
    case "draft": return "Draft";
    case "paid": return "Paid";
  }
}
"#,
    )
    .expect("write report");

    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
    let coord = Arc::new(Mutex::new(
        MvccCoordinator::open_repo(root.to_path_buf(), policy).expect("open_repo"),
    ));

    // Active agent mounts `formatStatus` at lsn=1 -> locks `SIREAD(enum_members(InvoiceStatus))`!
    let (tx_id, report_anchor_id) = {
        let mut c = coord.lock().expect("lock");
        let tx = c
            .mount(
                &SliceRequest {
                    target: "formatStatus".to_owned(),
                    depth: 1,
                    token_budget: 4000,
                    include_callers: false,
                    include_tests: false,
                    agent_role: None,
                },
                "agent-reports",
                SliceMode::Interactive,
            )
            .expect("mount");
        let id = tx
            .projected
            .manifest
            .values()
            .find(|m| m.anchor.selector() == "formatStatus")
            .expect("formatStatus anchor")
            .id
            .clone();
        (tx.tx_id.clone(), id)
    };

    // Start the real OS file watcher!
    let _watcher = spawn_workspace_watcher(root.to_path_buf(), coord.clone()).expect("watcher");
    std::thread::sleep(Duration::from_millis(60));

    // Human edits `src/status.ts` directly in their editor (adds `"disputed"`) and saves!
    std::fs::write(
        root.join("src/status.ts"),
        "export type InvoiceStatus = \"draft\" | \"paid\" | \"disputed\";\n",
    )
    .expect("human save");

    // Wait up to 3s for OS watcher + 40ms debounce to ingest the edit incrementally.
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut detected = false;
    while Instant::now() < deadline {
        {
            let c = coord.lock().expect("lock");
            if c.current_lsn() >= 2 {
                detected = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        detected,
        "live OS file watcher should have incrementally ingested human edit and advanced lsn"
    );

    let mut c = coord.lock().expect("lock");
    assert!(c
        .events()
        .iter()
        .any(|e| e.kind == EventKind::ExternalHumanEdit));
    assert!(c
        .events()
        .iter()
        .any(|e| e.kind == EventKind::BoundaryInvalidated && e.tx_id == tx_id));

    // Agent's stale commit attempt MUST be intercepted by Cahill SSI with exact enum diff!
    let res = c.stage(
        &tx_id,
        vec![AnchorPatch {
            id: report_anchor_id,
            replace: Some(vec![TextReplace {
                old: "\"Draft\"".to_owned(),
                new: "\"Draft Invoice\"".to_owned(),
                all: false,
            }]),
            new_body: None,
            delete: false,
            expected_hash: None,
        }],
        vec![],
        true,
    );
    assert_eq!(res.status, OutcomeStatus::SsiConflict);
    let witness = res.conflict_witness.expect("conflict witness");
    assert!(witness
        .violated_predicates
        .iter()
        .any(|p| p.added_members.iter().any(|m| m == "disputed")));
}
