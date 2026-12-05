//! Rust items declared `pub(crate)` are visible to every other file of their crate, so calls
//! to them from another module are part of the call graph.

use facet_graph::{EdgeKind, PolyglotGraph};
use facet_policy::{FacetConfig, PolicyEngine};
use std::collections::BTreeMap;

fn graph(files: &[(&str, &str)]) -> PolyglotGraph {
    let files: BTreeMap<String, String> = files
        .iter()
        .map(|(path, source)| ((*path).to_owned(), (*source).to_owned()))
        .collect();
    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
    PolyglotGraph::build_from_files(files, &policy).expect("graph")
}

/// Files that `caller` (a selector) calls, as `path#selector`.
fn callees(graph: &PolyglotGraph, caller: &str) -> Vec<String> {
    graph
        .forward
        .iter()
        .filter(|(from, _)| from.selector() == caller)
        .flat_map(|(_, edges)| edges.iter())
        .filter(|e| e.kind == EdgeKind::Calls)
        .map(|e| format!("{}#{}", e.to.path(), e.to.selector()))
        .collect()
}

const HOOKS: &str = "pub(crate) fn collect_routes(src: &str) -> usize {\n    src.len()\n}\n";

#[test]
fn a_call_to_a_crate_visible_function_in_another_module_is_linked() {
    let graph = graph(&[
        ("crates/app/src/hooks.rs", HOOKS),
        (
            "crates/app/src/parser.rs",
            concat!(
                "use crate::hooks::{\n    collect_routes,\n};\n\n",
                "pub fn parse(src: &str) -> usize {\n    collect_routes(src)\n}\n",
            ),
        ),
    ]);

    assert_eq!(
        callees(&graph, "parse"),
        vec!["crates/app/src/hooks.rs#collect_routes"]
    );
}

#[test]
fn a_crate_visible_function_is_not_linked_from_another_crate_that_has_its_own() {
    let graph = graph(&[
        ("crates/app/src/hooks.rs", HOOKS),
        ("crates/other/src/hooks.rs", HOOKS),
        (
            "crates/other/src/parser.rs",
            concat!(
                "use crate::hooks::collect_routes;\n\n",
                "pub fn parse(src: &str) -> usize {\n    collect_routes(src)\n}\n",
            ),
        ),
    ]);

    assert_eq!(
        callees(&graph, "parse"),
        vec!["crates/other/src/hooks.rs#collect_routes"]
    );
}
