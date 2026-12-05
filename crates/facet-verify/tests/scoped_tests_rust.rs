//! `facet_test` runs the Rust tests linked to a transaction with `cargo test`, in the shadow
//! workspace compiler checks keep: only the package and the targets that hold those tests,
//! with the transaction's edits applied and the repository left as it is.

use facet_core::{
    AnchorPatch, OutcomeStatus, SliceMode, TestRunResponse, TestRunStatus, TextReplace,
};
use facet_graph::SliceRequest;
use facet_mvcc::MvccCoordinator;
use facet_policy::{FacetConfig, PolicyEngine};
use facet_verify::{run_scoped_tests, TxVerifyContext};

const MANIFEST: &str = "[package]\nname = \"shop\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";

const LIB: &str = "pub mod pricing;\n";

const PRICING: &str = "pub fn price(n: u32) -> u32 {\n    n * 2\n}\n\n#[cfg(test)]\nmod tests {\n    use super::price;\n\n    #[test]\n    fn price_doubles() {\n        assert_eq!(price(2), 4);\n    }\n}\n";

/// A module whose own unit test fails.
const BROKEN: &str = "#[cfg(test)]\nmod tests {\n    #[test]\n    fn always_fails() {\n        panic!(\"not linked to the function under test\");\n    }\n}\n";

/// A Rust package with `price` mounted in a transaction.
struct Repo {
    dir: tempfile::TempDir,
    /// Where the shadow workspace of this repository is kept.
    shadow: tempfile::TempDir,
    coord: MvccCoordinator,
    tx_id: String,
}

impl Repo {
    /// The package holding `files` next to its manifest.
    fn open(files: &[(&str, &str)]) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let shadow = tempfile::tempdir().expect("shadow tempdir");
        // Keeps the index cache inside the temporary repository.
        std::fs::create_dir_all(dir.path().join(".facet")).expect("mkdir .facet");
        for (rel, content) in [("Cargo.toml", MANIFEST)].iter().chain(files) {
            let path = dir.path().join(rel);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            std::fs::write(path, content).expect("write fixture file");
        }
        let mut config = FacetConfig::default();
        config.verify.shadow_dir = Some(shadow.path().to_string_lossy().into_owned());
        let policy = PolicyEngine::new(config).expect("policy");
        let mut coord =
            MvccCoordinator::open_repo(dir.path().to_path_buf(), policy).expect("open_repo");
        let request = SliceRequest {
            target: "price".to_owned(),
            depth: 1,
            token_budget: 4000,
            include_callers: false,
            include_tests: true,
            agent_role: None,
        };
        let tx_id = coord
            .mount(&request, "agent", SliceMode::Interactive)
            .expect("mount price")
            .tx_id
            .clone();
        Self {
            dir,
            shadow,
            coord,
            tx_id,
        }
    }

    /// Stages a change to `price` without committing it.
    fn change_price(&mut self, old: &str, new: &str) {
        let id = self
            .coord
            .get_transaction(&self.tx_id)
            .expect("transaction")
            .projected
            .manifest
            .values()
            .find(|meta| meta.anchor.selector() == "price")
            .expect("price in the slice")
            .id
            .clone();
        let patch = AnchorPatch {
            id,
            replace: Some(vec![TextReplace {
                old: old.to_owned(),
                new: new.to_owned(),
                all: false,
            }]),
            new_body: None,
            delete: false,
            expected_hash: None,
        };
        let staged = self
            .coord
            .stage(&self.tx_id, vec![patch], Vec::new(), false);
        assert_eq!(
            staged.status,
            OutcomeStatus::ReadyToCommit,
            "{:?}",
            staged.message
        );
    }

    fn run_tests(&self) -> TestRunResponse {
        let ctx = TxVerifyContext::capture(&self.coord, &self.tx_id).expect("verify context");
        run_scoped_tests(self.dir.path(), &ctx, None)
    }
}

#[test]
fn the_unit_tests_linked_to_a_mounted_function_are_run() {
    let repo = Repo::open(&[("src/lib.rs", LIB), ("src/pricing.rs", PRICING)]);

    let run = repo.run_tests();

    assert_eq!(run.status, TestRunStatus::TestPassed, "{:?}", run.failures);
    assert_eq!(run.runner, "cargo-test");
    assert_eq!(run.passed, 1);
    assert!(
        !repo.dir.path().join("target").exists(),
        "the build went into the repository"
    );
    // The build is kept next to the mirrored sources, not among them.
    assert!(repo.shadow.path().join("target").is_dir());
    assert!(!repo.shadow.path().join("workspace/target").exists());
}

#[test]
fn a_staged_edit_that_breaks_a_unit_test_fails_the_run_and_names_the_test() {
    let mut repo = Repo::open(&[("src/lib.rs", LIB), ("src/pricing.rs", PRICING)]);
    repo.change_price("n * 2", "n * 3");

    let run = repo.run_tests();

    assert_eq!(run.status, TestRunStatus::TestFailed);
    assert_eq!(run.failures.len(), 1, "{:?}", run.failures);
    assert_eq!(run.failures[0].test_name, "pricing::tests::price_doubles");
    assert!(
        run.failures[0].error.contains("left: 6"),
        "{:?}",
        run.failures
    );
    // The edit is only staged: the repository still holds the code that passes.
    let on_disk = std::fs::read_to_string(repo.dir.path().join("src/pricing.rs")).expect("read");
    assert_eq!(on_disk, PRICING);
}

#[test]
fn tests_in_a_module_cargo_knows_by_another_name_are_still_run() {
    // `src/pricing.rs` is the module `costs` here, so no test is named `pricing::…`.
    let lib = "#[path = \"pricing.rs\"]\npub mod costs;\n";
    let mut repo = Repo::open(&[("src/lib.rs", lib), ("src/pricing.rs", PRICING)]);
    repo.change_price("n * 2", "n * 3");

    let run = repo.run_tests();

    assert_eq!(
        run.status,
        TestRunStatus::TestFailed,
        "a run that selected no test must not pass"
    );
}

#[test]
fn only_the_test_target_that_holds_the_linked_tests_is_run() {
    // The unit test of another module fails, but nothing links it to `price`.
    let pricing = "pub fn price(n: u32) -> u32 {\n    n * 2\n}\n";
    let api = "use shop::pricing::price;\n\n#[test]\nfn price_is_public() {\n    assert_eq!(price(1), 2);\n}\n";
    let repo = Repo::open(&[
        ("src/lib.rs", "pub mod broken;\npub mod pricing;\n"),
        ("src/pricing.rs", pricing),
        ("src/broken.rs", BROKEN),
        ("tests/api.rs", api),
    ]);

    let run = repo.run_tests();

    assert_eq!(run.status, TestRunStatus::TestPassed, "{:?}", run.failures);
    assert_eq!(run.passed, 1);
}

#[test]
fn the_unit_tests_of_other_modules_are_left_out_of_the_run() {
    // `broken` fails its own unit test, and nothing links that test to `price`.
    let repo = Repo::open(&[
        ("src/lib.rs", "pub mod broken;\npub mod pricing;\n"),
        ("src/pricing.rs", PRICING),
        ("src/broken.rs", BROKEN),
    ]);

    let run = repo.run_tests();

    assert_eq!(run.status, TestRunStatus::TestPassed, "{:?}", run.failures);
    assert_eq!(run.passed, 1);
}

#[test]
fn code_that_does_not_build_is_reported_with_the_compilers_error() {
    let mut repo = Repo::open(&[("src/lib.rs", LIB), ("src/pricing.rs", PRICING)]);
    repo.change_price("n * 2", "n * missing");

    let run = repo.run_tests();

    assert_eq!(run.status, TestRunStatus::TestFailed);
    assert!(
        run.failures[0]
            .error
            .contains("cannot find value `missing`"),
        "{:?}",
        run.failures
    );
}
