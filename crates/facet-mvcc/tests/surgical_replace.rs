//! A surgical replace that cannot be applied says which anchor it looked in and why it found
//! nothing there.

use facet_core::{AnchorPatch, OutcomeStatus, SliceMode, StageResponse, TextReplace};
use facet_graph::{PolyglotGraph, SliceRequest};
use facet_mvcc::MvccCoordinator;
use facet_policy::{FacetConfig, PolicyEngine};
use std::collections::BTreeMap;

const PATH: &str = "src/counter.rs";
const SOURCE: &str = concat!(
    "pub struct Counter {\n",
    "    hits: u32,\n",
    "}\n",
    "\n",
    "impl Counter {\n",
    "    pub fn bump(&mut self) -> u32 {\n",
    "        self.hits += 1;\n",
    "        self.hits += 1;\n",
    "        self.hits\n",
    "    }\n",
    "}\n",
);

/// A coordinator with `Counter.bump` mounted, the transaction, and the method's slice id.
fn mounted() -> (MvccCoordinator, String, String) {
    let mut files = BTreeMap::new();
    files.insert(PATH.to_owned(), SOURCE.to_owned());
    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
    let graph = PolyglotGraph::build_from_files(files, &policy).expect("graph");
    let mut coord = MvccCoordinator::in_memory(graph, policy);
    let request = SliceRequest {
        target: "Counter.bump".to_owned(),
        depth: 0,
        token_budget: 4000,
        ..SliceRequest::default()
    };
    let tx = coord
        .mount(&request, "agent-a", SliceMode::Interactive)
        .expect("mount");
    let id = tx
        .projected
        .manifest
        .values()
        .find(|meta| meta.anchor.selector() == "Counter.bump")
        .expect("the method in the slice")
        .id
        .clone();
    let tx_id = tx.tx_id.clone();
    (coord, tx_id, id)
}

/// Stages one replace on the method.
fn replace(old: &str, new: &str) -> (StageResponse, String) {
    let (mut coord, tx, id) = mounted();
    let patch = AnchorPatch {
        id: id.clone(),
        replace: Some(vec![TextReplace {
            old: old.to_owned(),
            new: new.to_owned(),
            all: false,
        }]),
        new_body: None,
        delete: false,
        expected_hash: None,
    };
    (coord.stage(&tx, vec![patch], vec![], false), id)
}

#[test]
fn a_replace_that_finds_nothing_names_the_anchor_it_looked_in() {
    let (staged, id) = replace("self.misses", "self.hits");

    assert_eq!(staged.status, OutcomeStatus::AnchorCorrupted);
    let said = staged.message.expect("why the edit was refused");
    assert!(said.contains("rs:src/counter.rs#Counter.bump"), "{said}");
    assert!(said.contains(&id), "{said}");
}

#[test]
fn text_copied_with_the_indentation_of_the_file_is_told_from_text_that_is_not_there() {
    // In the file these lines are indented eight and four columns; the method is shown, and
    // edited, without the four of the `impl` it sits in.
    let (as_in_the_file, _) = replace("        self.hits\n    }", "        self.hits + 1\n    }");

    let said = as_in_the_file.message.expect("why the edit was refused");
    assert!(said.contains("4 columns deeper"), "{said}");

    let (not_there, _) = replace("        self.misses\n    }", "");
    let said = not_there.message.expect("why the edit was refused");
    assert!(!said.contains("deeper"), "{said}");
}

#[test]
fn text_written_twice_is_replaced_everywhere_only_when_the_edit_says_all() {
    // `self.hits += 1;` is written twice in the method.
    let (one, _) = replace("self.hits += 1;", "self.hits += 2;");
    assert_eq!(one.status, OutcomeStatus::AnchorCorrupted);
    let said = one.message.expect("why the edit was refused");
    assert!(said.contains("matched 2 times"), "{said}");
    assert!(said.contains("`all: true`"), "{said}");

    let (mut coord, tx, id) = mounted();
    let every = AnchorPatch {
        id,
        replace: Some(vec![TextReplace {
            old: "self.hits += 1;".to_owned(),
            new: "self.hits += 2;".to_owned(),
            all: true,
        }]),
        new_body: None,
        delete: false,
        expected_hash: None,
    };
    let staged = coord.stage(&tx, vec![every], vec![], false);
    assert_eq!(staged.status, OutcomeStatus::ReadyToCommit, "{staged:?}");
    assert_eq!(coord.commit(&tx).status, OutcomeStatus::Committed);

    let source = coord
        .head_graph()
        .read_file_text(PATH)
        .expect("source")
        .into_owned();
    assert_eq!(
        source.matches("        self.hits += 2;\n").count(),
        2,
        "{source}"
    );
    assert!(!source.contains("self.hits += 1;"), "{source}");
}
