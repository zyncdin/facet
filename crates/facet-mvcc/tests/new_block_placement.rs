//! A new block that names a sibling (`insert_after`) is written right after that sibling, at
//! its indentation and in the file's line endings. One that names none goes to the end of the
//! file.

use facet_core::{
    AnchorPatch, AnchorScheme, AnchorUri, NewBlockSpec, OutcomeStatus, SliceMode, StageResponse,
    TextReplace,
};
use facet_graph::SliceRequest;
use facet_mvcc::MvccCoordinator;
use facet_policy::{FacetConfig, PolicyEngine};

const COUNTER: &str = "pub struct Counter {\n    value: u32,\n}\n\nimpl Counter {\n    pub fn get(&self) -> u32 {\n        self.value\n    }\n\n    pub fn reset(&mut self) {\n        self.value = 0;\n    }\n}\n";

const BUMP: &str = "/// Adds one.\npub fn bump(&mut self) {\n    self.value += 1;\n}";

const COUNTER_WITH_BUMP_AFTER_GET: &str = "pub struct Counter {\n    value: u32,\n}\n\nimpl Counter {\n    pub fn get(&self) -> u32 {\n        self.value\n    }\n\n    /// Adds one.\n    pub fn bump(&mut self) {\n        self.value += 1;\n    }\n\n    pub fn reset(&mut self) {\n        self.value = 0;\n    }\n}\n";

/// A repository holding `src/counter.rs` with the given text, and `Counter.get` mounted.
struct Repo {
    dir: tempfile::TempDir,
    coord: MvccCoordinator,
    tx_id: String,
}

impl Repo {
    fn with_counter(text: &str) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        // Keeps the index cache inside the temporary repository.
        std::fs::create_dir_all(dir.path().join(".facet")).expect("mkdir .facet");
        std::fs::create_dir_all(dir.path().join("src")).expect("mkdir src");
        std::fs::write(dir.path().join("src/counter.rs"), text).expect("write counter");
        let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
        let mut coord =
            MvccCoordinator::open_repo(dir.path().to_path_buf(), policy).expect("open_repo");
        let request = SliceRequest {
            target: "Counter.get".to_owned(),
            depth: 0,
            token_budget: 4000,
            include_callers: false,
            include_tests: false,
            agent_role: None,
        };
        let tx_id = coord
            .mount(&request, "agent", SliceMode::Interactive)
            .expect("mount Counter.get")
            .tx_id
            .clone();
        Self { dir, coord, tx_id }
    }

    /// The slice id of `Counter.get`.
    fn get_id(&self) -> String {
        self.coord
            .get_transaction(&self.tx_id)
            .expect("transaction")
            .projected
            .manifest
            .values()
            .find(|meta| meta.anchor.selector() == "Counter.get")
            .expect("Counter.get in the slice")
            .id
            .clone()
    }

    /// Stages `patches` and a new `Counter.bump` placed after `insert_after`, and commits.
    fn add_bump(&mut self, insert_after: Option<&str>, patches: Vec<AnchorPatch>) -> StageResponse {
        let block = NewBlockSpec {
            anchor: AnchorUri::new(AnchorScheme::Rs, "src/counter.rs", "Counter.bump")
                .expect("anchor"),
            insert_after: insert_after.map(ToOwned::to_owned),
            body: BUMP.to_owned(),
        };
        self.coord.stage(&self.tx_id, patches, vec![block], true)
    }

    fn counter(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("src/counter.rs")).expect("read counter")
    }
}

#[test]
fn a_new_method_is_written_after_the_sibling_it_names_at_its_indentation() {
    let mut repo = Repo::with_counter(COUNTER);
    let get = repo.get_id();

    let staged = repo.add_bump(Some(&get), Vec::new());

    assert_eq!(
        staged.status,
        OutcomeStatus::Committed,
        "{:?}",
        staged.message
    );
    assert_eq!(repo.counter(), COUNTER_WITH_BUMP_AFTER_GET);
}

#[test]
fn the_sibling_can_be_named_by_its_selector_or_its_anchor() {
    for sibling in ["Counter.get", "rs:src/counter.rs#Counter.get"] {
        let mut repo = Repo::with_counter(COUNTER);

        let staged = repo.add_bump(Some(sibling), Vec::new());

        assert_eq!(
            staged.status,
            OutcomeStatus::Committed,
            "{sibling}: {:?}",
            staged.message
        );
        assert_eq!(repo.counter(), COUNTER_WITH_BUMP_AFTER_GET, "{sibling}");
    }
}

#[test]
fn a_new_block_takes_the_line_endings_of_its_file() {
    let mut repo = Repo::with_counter(&COUNTER.replace('\n', "\r\n"));

    let staged = repo.add_bump(Some("Counter.get"), Vec::new());

    assert_eq!(
        staged.status,
        OutcomeStatus::Committed,
        "{:?}",
        staged.message
    );
    assert_eq!(
        repo.counter(),
        COUNTER_WITH_BUMP_AFTER_GET.replace('\n', "\r\n")
    );
}

#[test]
fn a_new_block_can_follow_a_sibling_that_the_same_call_edits() {
    let mut repo = Repo::with_counter(COUNTER);
    let get = repo.get_id();
    let edit = AnchorPatch {
        id: get.clone(),
        replace: Some(vec![TextReplace {
            old: "self.value".to_owned(),
            new: "self.value + 0".to_owned(),
            all: false,
        }]),
        new_body: None,
        delete: false,
        expected_hash: None,
    };

    let staged = repo.add_bump(Some(&get), vec![edit]);

    assert_eq!(
        staged.status,
        OutcomeStatus::Committed,
        "{:?}",
        staged.message
    );
    assert_eq!(
        repo.counter(),
        COUNTER_WITH_BUMP_AFTER_GET.replace("        self.value\n", "        self.value + 0\n")
    );
}

#[test]
fn a_sibling_that_is_not_in_the_slice_is_refused_and_nothing_is_written() {
    let mut repo = Repo::with_counter(COUNTER);

    let staged = repo.add_bump(Some("Counter.missing"), Vec::new());

    assert_eq!(staged.status, OutcomeStatus::AnchorCorrupted);
    let message = staged.message.unwrap_or_default();
    assert!(message.contains("insert_after"), "{message}");
    assert!(message.contains("Counter.missing"), "{message}");
    assert_eq!(repo.counter(), COUNTER);
}

#[test]
fn a_new_block_that_names_no_sibling_goes_to_the_end_of_the_file() {
    let mut repo = Repo::with_counter(COUNTER);

    let staged = repo.add_bump(None, Vec::new());

    assert_eq!(
        staged.status,
        OutcomeStatus::Committed,
        "{:?}",
        staged.message
    );
    assert_eq!(repo.counter(), format!("{COUNTER}\n{BUMP}\n"));
}
