//! A slice must say what it could not resolve, whichever way the graph was loaded. A graph
//! restored from the warm cache carries no parse records, and that must not turn into a
//! header that looks complete.

use facet_graph::{index_directory_cached, plan_slice, CacheHitKind, SliceRequest};
use facet_policy::{FacetConfig, PolicyEngine};
use std::collections::BTreeSet;

const ORCHESTRATOR: &str = r#"import { missingHelper } from './missing_helper'

export async function runOrchestrator(db: any) {
  missingHelper()
  await db.selectFrom('legacy_audit_log').execute()
}
"#;

fn request() -> SliceRequest {
    SliceRequest {
        target: "runOrchestrator".to_owned(),
        depth: 1,
        token_budget: 4000,
        include_callers: false,
        include_tests: false,
        agent_role: None,
    }
}

#[test]
fn a_warm_cache_slice_reports_the_same_unresolved_references_as_a_cold_one() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    std::fs::create_dir_all(root.join("src/ui")).expect("mkdir");
    // Keeps the index cache inside the temp repository.
    std::fs::create_dir_all(root.join(".facet")).expect("mkdir .facet");
    std::fs::write(root.join("src/ui/orchestrator.ts"), ORCHESTRATOR).expect("write");
    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");

    let (cold_graph, cold_stats) = index_directory_cached(root, &policy, false).expect("cold");
    assert_eq!(cold_stats.kind, CacheHitKind::ColdBuild);
    let cold: BTreeSet<(String, String)> = plan_slice(&cold_graph, &policy, &request())
        .unresolved_refs
        .into_iter()
        .map(|u| (u.kind, u.target))
        .collect();
    assert!(
        cold.contains(&("table".to_owned(), "legacy_audit_log".to_owned())),
        "fixture must have an unresolved table: {cold:?}"
    );

    let (warm_graph, warm_stats) = index_directory_cached(root, &policy, false).expect("warm");
    assert_eq!(warm_stats.kind, CacheHitKind::SnapshotHit);
    let warm_plan = plan_slice(&warm_graph, &policy, &request());
    let warm: BTreeSet<(String, String)> = warm_plan
        .unresolved_refs
        .into_iter()
        .map(|u| (u.kind, u.target))
        .collect();

    assert_eq!(warm, cold);
    assert!(warm_plan.unresolved_unchecked.is_empty());
}

#[test]
fn a_file_that_can_no_longer_be_read_is_reported_as_unchecked() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    std::fs::create_dir_all(root.join("src/ui")).expect("mkdir");
    std::fs::create_dir_all(root.join(".facet")).expect("mkdir .facet");
    let source = root.join("src/ui/orchestrator.ts");
    std::fs::write(&source, ORCHESTRATOR).expect("write");
    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");

    index_directory_cached(root, &policy, false).expect("cold");
    let (warm_graph, _) = index_directory_cached(root, &policy, false).expect("warm");
    // The file disappears after the snapshot was loaded.
    std::fs::remove_file(&source).expect("remove");

    let plan = plan_slice(&warm_graph, &policy, &request());

    assert_eq!(
        plan.unresolved_unchecked,
        vec!["src/ui/orchestrator.ts".to_owned()]
    );

    // The slice header carries the same warning, so a reader of the text alone sees it.
    let rendered = facet_lens::project_slice(
        &warm_graph,
        &plan,
        "tx_1",
        1,
        facet_core::SliceMode::Interactive,
    )
    .document
    .render();
    assert!(
        rendered.contains("unresolved_unchecked=[src/ui/orchestrator.ts]"),
        "{rendered}"
    );
}

#[test]
fn file_outlines_list_what_else_lives_beside_the_sliced_anchors() {
    let mut files = std::collections::BTreeMap::new();
    files.insert(
        "src/math.ts".to_owned(),
        concat!(
            "export function one(): number {\n  return 1;\n}\n\n",
            "export function two(): number {\n  return 2;\n}\n\n",
            "export function three(): number {\n  return 3;\n}\n",
        )
        .to_owned(),
    );
    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
    let graph = facet_graph::PolyglotGraph::build_from_files(files, &policy).expect("graph");
    let plan = plan_slice(
        &graph,
        &policy,
        &SliceRequest {
            target: "two".to_owned(),
            depth: 0,
            token_budget: 4000,
            include_callers: false,
            include_tests: false,
            agent_role: None,
        },
    );

    let outlines = facet_graph::file_outlines(&graph, &plan, 12);

    assert_eq!(outlines.len(), 1);
    let outline = &outlines[0];
    assert_eq!(outline.path, "src/math.ts");
    assert_eq!(outline.lines, 11);
    assert_eq!(outline.in_slice, vec!["two".to_owned()]);
    assert_eq!(
        outline.not_in_slice,
        vec!["one".to_owned(), "three".to_owned()]
    );
    assert_eq!(outline.not_in_slice_total, 2);
}

#[test]
fn file_outlines_cap_long_sibling_lists_but_keep_the_total() {
    let mut source = String::new();
    for i in 0..20 {
        source.push_str(&format!(
            "export function f{i}(): number {{\n  return {i};\n}}\n\n"
        ));
    }
    let mut files = std::collections::BTreeMap::new();
    files.insert("src/many.ts".to_owned(), source);
    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
    let graph = facet_graph::PolyglotGraph::build_from_files(files, &policy).expect("graph");
    let plan = plan_slice(
        &graph,
        &policy,
        &SliceRequest {
            target: "f0".to_owned(),
            depth: 0,
            token_budget: 4000,
            include_callers: false,
            include_tests: false,
            agent_role: None,
        },
    );

    let outline = &facet_graph::file_outlines(&graph, &plan, 5)[0];

    assert_eq!(outline.not_in_slice.len(), 5);
    assert_eq!(outline.not_in_slice_total, 19);
}
