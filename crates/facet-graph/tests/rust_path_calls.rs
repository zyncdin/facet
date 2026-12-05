//! Rust calls written with a path (`module::run(..)`, `Type::new(..)`, `Self::helper(..)`) are
//! part of the call graph, and the path decides which symbol is meant.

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

/// What `caller` (a selector) calls, as `path#selector`, sorted.
fn callees(graph: &PolyglotGraph, caller: &str) -> Vec<String> {
    let mut out: Vec<String> = graph
        .forward
        .iter()
        .filter(|(from, _)| from.selector() == caller)
        .flat_map(|(_, edges)| edges.iter())
        .filter(|e| e.kind == EdgeKind::Calls)
        .map(|e| format!("{}#{}", e.to.path(), e.to.selector()))
        .collect();
    out.sort();
    out.dedup();
    out
}

const INSTALL: &str = "use std::path::Path;\n\npub fn install_harnesses(root: &Path) -> bool {\n    root.exists()\n}\n";

#[test]
fn a_module_qualified_call_is_linked() {
    let graph = graph(&[
        ("crates/cli/src/install.rs", INSTALL),
        (
            "crates/cli/src/main.rs",
            concat!(
                "mod install;\n\nuse std::path::Path;\n\n",
                "fn run(root: &Path) -> bool {\n    install::install_harnesses(root)\n}\n",
            ),
        ),
    ]);

    assert_eq!(
        callees(&graph, "run"),
        vec!["crates/cli/src/install.rs#install_harnesses"]
    );
}

#[test]
fn a_crate_qualified_call_is_linked() {
    let graph = graph(&[
        (
            "crates/facet-cst/src/lib.rs",
            "pub fn parse_file(path: &str) -> usize {\n    path.len()\n}\n",
        ),
        (
            "crates/app/src/main.rs",
            concat!(
                "use std::path::Path;\n\n",
                "fn index(path: &Path) -> usize {\n    facet_cst::parse_file(\"a.rs\")\n}\n",
            ),
        ),
    ]);

    assert_eq!(
        callees(&graph, "index"),
        vec!["crates/facet-cst/src/lib.rs#parse_file"]
    );
}

const COORDINATOR: &str = concat!(
    "pub struct Coordinator;\n\n",
    "impl Coordinator {\n",
    "    pub fn open_repo(root: &str) -> Self {\n        Coordinator\n    }\n",
    "}\n",
);

const OTHER_WITH_SAME_METHOD: &str = concat!(
    "pub struct SubCoordinator;\n\n",
    "impl SubCoordinator {\n",
    "    pub fn open_repo(root: &str) -> Self {\n        SubCoordinator\n    }\n",
    "}\n",
);

#[test]
fn an_associated_function_call_is_linked_to_the_type_it_names() {
    let graph = graph(&[
        ("crates/core/src/coordinator.rs", COORDINATOR),
        ("crates/core/src/sub.rs", OTHER_WITH_SAME_METHOD),
        (
            "crates/app/src/main.rs",
            concat!(
                "use core::coordinator::Coordinator;\n\n",
                "fn start() {\n    let coord = Coordinator::open_repo(\".\");\n    drop(coord);\n}\n",
            ),
        ),
    ]);

    assert_eq!(
        callees(&graph, "start"),
        vec!["crates/core/src/coordinator.rs#Coordinator.open_repo"]
    );
}

#[test]
fn a_call_through_self_is_linked_to_the_same_type() {
    let graph = graph(&[(
        "crates/core/src/shapes.rs",
        concat!(
            "pub struct Circle;\n\nimpl Circle {\n",
            "    fn unit() -> f64 {\n        1.0\n    }\n}\n\n",
            "pub struct Square;\n\nimpl Square {\n",
            "    fn unit() -> f64 {\n        2.0\n    }\n\n",
            "    pub fn area() -> f64 {\n        Self::unit() * Self::unit()\n    }\n}\n",
        ),
    )]);

    // Not `Circle.unit`, which merely shares the name and comes first in the file.
    assert_eq!(
        callees(&graph, "Square.area"),
        vec!["crates/core/src/shapes.rs#Square.unit"]
    );
}

#[test]
fn a_standard_library_call_is_not_linked_to_a_project_type_with_a_similar_name() {
    let graph = graph(&[
        (
            "crates/core/src/search.rs",
            concat!(
                "pub struct SearchIndex;\n\nimpl SearchIndex {\n",
                "    pub fn new(size: usize) -> Self {\n        SearchIndex\n    }\n}\n",
            ),
        ),
        (
            "crates/app/src/main.rs",
            concat!(
                "use std::sync::Arc;\n\n",
                "fn share() -> Arc<u8> {\n    Arc::new(1)\n}\n",
            ),
        ),
    ]);

    assert_eq!(callees(&graph, "share"), Vec::<String>::new());
}

#[test]
fn a_path_call_named_only_in_a_comment_or_string_is_not_a_call() {
    let graph = graph(&[
        ("crates/core/src/coordinator.rs", COORDINATOR),
        (
            "crates/app/src/main.rs",
            concat!(
                "use std::path::Path;\n\n",
                "/// Unlike `Coordinator::open_repo(root)`, this opens nothing.\n",
                "fn describe() -> &'static str {\n",
                "    // Coordinator::open_repo(\".\") would touch the disk.\n",
                "    \"call Coordinator::open_repo(root) first\"\n}\n",
            ),
        ),
    ]);

    assert_eq!(callees(&graph, "describe"), Vec::<String>::new());
}
