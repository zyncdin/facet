//! A target can be written the way anchors print their selector.

use facet_graph::PolyglotGraph;
use facet_policy::{FacetConfig, PolicyEngine};
use std::collections::BTreeMap;

#[test]
fn a_method_is_found_by_its_type_and_name() {
    let mut files = BTreeMap::new();
    files.insert(
        "crates/core/src/ledger.rs".to_owned(),
        concat!(
            "pub struct Ledger;\n\nimpl Ledger {\n",
            "    pub fn post(&self, amount: u64) -> u64 {\n        amount\n    }\n}\n\n",
            "pub struct Queue;\n\nimpl Queue {\n",
            "    pub fn post(&self, job: u64) -> u64 {\n        job\n    }\n}\n",
        )
        .to_owned(),
    );
    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
    let graph = PolyglotGraph::build_from_files(files, &policy).expect("graph");

    let seeds: Vec<String> = graph
        .resolve_target_seeds("Ledger.post")
        .iter()
        .map(ToString::to_string)
        .collect();

    assert_eq!(seeds, vec!["rs:crates/core/src/ledger.rs#Ledger.post"]);
}
