//! `facet_test` runs a transaction's linked tests against the repository as the transaction
//! leaves it. A file the transaction deletes must be gone from that copy, not present and
//! empty, and a test file the transaction creates must be run.

use facet_core::{FileOp, OutcomeStatus, SliceMode, TestRunResponse, TestRunStatus};
use facet_graph::SliceRequest;
use facet_mvcc::MvccCoordinator;
use facet_policy::{FacetConfig, PolicyEngine};
use facet_verify::{run_scoped_tests, TxVerifyContext};
use std::process::Command;

const PRICING: &str = "export function price(n: number) {\n  return n * 2\n}\n";

const LEGACY: &str = "export const legacyLoaded = true\n";

const CART: &str = "import './legacy'
import { price } from './pricing'

export function total(n: number) {
  return price(n) + 1
}
";

const CART_TEST: &str = "import { expect, test } from 'bun:test'
import { total } from '../src/cart'

test('total adds one to the price', () => {
  expect(total(2)).toBe(5)
})
";

const CART_ZERO_TEST: &str = "import { expect, test } from 'bun:test'
import { total } from '../src/cart'

test('total of nothing is one', () => {
  expect(total(0)).toBe(1)
})
";

const CART_WRONG_TEST: &str = "import { expect, test } from 'bun:test'
import { total } from '../src/cart'

test('total is wrong on purpose', () => {
  expect(total(2)).toBe(99)
})
";

/// A TypeScript project with one open transaction.
struct Repo {
    dir: tempfile::TempDir,
    coord: MvccCoordinator,
    tx_id: String,
}

impl Repo {
    /// The project with `total` mounted in the transaction, or `None` (with a note) where
    /// `bun` is not installed to run its tests.
    fn open(extra_files: &[(&str, &str)]) -> Option<Self> {
        let (dir, mut coord) = Self::seed(extra_files)?;
        let tx_id = coord
            .mount(
                &SliceRequest {
                    target: "total".to_owned(),
                    depth: 1,
                    token_budget: 4000,
                    include_callers: false,
                    include_tests: true,
                    agent_role: None,
                },
                "agent",
                SliceMode::Interactive,
            )
            .expect("mount total")
            .tx_id
            .clone();
        Some(Self { dir, coord, tx_id })
    }

    /// The project with a transaction that has no slice, as `facet_edit` opens one.
    fn open_without_slice(extra_files: &[(&str, &str)]) -> Option<Self> {
        let (dir, mut coord) = Self::seed(extra_files)?;
        let tx_id = coord.begin_transaction("agent", None).expect("begin");
        Some(Self { dir, coord, tx_id })
    }

    fn seed(extra_files: &[(&str, &str)]) -> Option<(tempfile::TempDir, MvccCoordinator)> {
        if Command::new("bun").arg("--version").output().is_err() {
            eprintln!("skipped: `bun` is not installed");
            return None;
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let base = [
            ("src/pricing.ts", PRICING),
            ("src/legacy.ts", LEGACY),
            ("src/cart.ts", CART),
            ("test/cart.test.ts", CART_TEST),
        ];
        // Keeps the index cache inside the temporary repository.
        std::fs::create_dir_all(dir.path().join(".facet")).expect("mkdir .facet");
        for (rel, content) in base.iter().chain(extra_files) {
            let path = dir.path().join(rel);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            std::fs::write(path, content).expect("write fixture file");
        }

        let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
        let coord =
            MvccCoordinator::open_repo(dir.path().to_path_buf(), policy).expect("open_repo");
        Some((dir, coord))
    }

    fn stage(&mut self, ops: Vec<FileOp>) {
        let staged =
            self.coord
                .stage_with_file_ops(&self.tx_id, Vec::new(), Vec::new(), ops, false);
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

fn delete(path: &str) -> FileOp {
    FileOp::Delete {
        path: path.to_owned(),
    }
}

fn create(path: &str, content: &str) -> FileOp {
    FileOp::Create {
        path: path.to_owned(),
        content: content.to_owned(),
    }
}

#[test]
fn a_failing_test_the_transaction_creates_fails_the_run() {
    let Some(mut repo) = Repo::open(&[]) else {
        return;
    };
    repo.stage(vec![create("test/cart-wrong.test.ts", CART_WRONG_TEST)]);

    let run = repo.run_tests();

    assert_eq!(run.status, TestRunStatus::TestFailed);
}

#[test]
fn a_passing_test_the_transaction_creates_is_counted() {
    let Some(mut repo) = Repo::open(&[]) else {
        return;
    };
    repo.stage(vec![create("test/cart-zero.test.ts", CART_ZERO_TEST)]);

    let run = repo.run_tests();

    assert_eq!(run.status, TestRunStatus::TestPassed, "{:?}", run.failures);
    assert_eq!(run.passed, 2);
}

#[test]
fn a_transaction_without_a_slice_runs_the_test_it_creates() {
    let Some(mut repo) = Repo::open_without_slice(&[]) else {
        return;
    };
    repo.stage(vec![create("test/cart-wrong.test.ts", CART_WRONG_TEST)]);

    let run = repo.run_tests();

    assert_eq!(run.status, TestRunStatus::TestFailed);
}

#[test]
fn the_linked_test_passes_before_anything_is_staged() {
    let Some(repo) = Repo::open(&[]) else { return };

    let run = repo.run_tests();

    assert_eq!(run.status, TestRunStatus::TestPassed, "{:?}", run.failures);
    assert_eq!(run.passed, 1);
}

#[test]
fn tests_fail_when_the_code_still_imports_a_file_the_transaction_deleted() {
    let Some(mut repo) = Repo::open(&[]) else {
        return;
    };
    repo.stage(vec![delete("src/legacy.ts")]);

    let run = repo.run_tests();

    assert_eq!(
        run.status,
        TestRunStatus::TestFailed,
        "`src/cart.ts` imports a file that no longer exists"
    );
    assert!(
        run.failures.iter().any(|f| f.error.contains("legacy")),
        "the failure should name the missing module: {:?}",
        run.failures
    );
}

#[test]
fn tests_pass_when_a_module_moves_into_a_directory_of_the_same_name() {
    let Some(mut repo) = Repo::open(&[]) else {
        return;
    };
    repo.stage(vec![FileOp::Rename {
        from: "src/pricing.ts".to_owned(),
        to: "src/pricing/index.ts".to_owned(),
    }]);

    let run = repo.run_tests();

    assert_eq!(run.status, TestRunStatus::TestPassed, "{:?}", run.failures);
}

#[test]
fn a_deleted_test_file_is_not_reported_as_a_passing_test() {
    let Some(mut repo) = Repo::open(&[]) else {
        return;
    };
    repo.stage(vec![delete("test/cart.test.ts")]);

    let run = repo.run_tests();

    assert_eq!(run.status, TestRunStatus::NoLinkedTests);
    assert_eq!(run.passed, 0);
}

#[test]
fn only_the_test_files_that_remain_are_run() {
    let Some(mut repo) = Repo::open(&[("test/cart-zero.test.ts", CART_ZERO_TEST)]) else {
        return;
    };
    repo.stage(vec![delete("test/cart-zero.test.ts")]);

    let run = repo.run_tests();

    assert_eq!(run.status, TestRunStatus::TestPassed, "{:?}", run.failures);
    assert_eq!(
        run.passed, 1,
        "one of the two linked test files was deleted"
    );
}

/// Mounts `target` in a project holding `files` and runs its tests. `None` (with a note)
/// where `bun` is not installed.
fn run_tests_of(files: &[(&str, &str)], target: &str) -> Option<TestRunResponse> {
    if Command::new("bun").arg("--version").output().is_err() {
        eprintln!("skipped: `bun` is not installed");
        return None;
    }
    let dir = tempfile::tempdir().expect("tempdir");
    // Keeps the index cache inside the temporary repository.
    std::fs::create_dir_all(dir.path().join(".facet")).expect("mkdir .facet");
    for (rel, content) in files {
        let path = dir.path().join(rel);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(path, content).expect("write fixture file");
    }
    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
    let mut coord =
        MvccCoordinator::open_repo(dir.path().to_path_buf(), policy).expect("open_repo");
    let request = SliceRequest {
        target: target.to_owned(),
        depth: 1,
        token_budget: 4000,
        include_callers: false,
        include_tests: true,
        agent_role: None,
    };
    let tx_id = coord
        .mount(&request, "agent", SliceMode::Interactive)
        .expect("mount")
        .tx_id
        .clone();
    let ctx = TxVerifyContext::capture(&coord, &tx_id).expect("verify context");
    Some(run_scoped_tests(dir.path(), &ctx, None))
}

#[test]
fn a_packages_tests_run_the_way_its_own_test_script_runs_them() {
    // The package's script preloads a setup file and measures coverage against a threshold
    // that a partial run could never meet.
    let files = [
        (
            "package.json",
            "{ \"name\": \"root\", \"private\": true, \"workspaces\": [\"packages/*\"] }\n",
        ),
        (
            "packages/ui/package.json",
            "{ \"name\": \"ui\", \"scripts\": { \"test\": \"bun test --preload ./test/setup.ts --coverage\" } }\n",
        ),
        (
            "packages/ui/bunfig.toml",
            "[test]\ncoverageThreshold = 0.9\n",
        ),
        (
            "packages/ui/test/setup.ts",
            "Object.assign(globalThis, { UI_READY: true })\n",
        ),
        (
            "packages/ui/src/label.ts",
            "export function label(n: number) {\n  return 'n=' + n\n}\n\nexport function unused(n: number) {\n  if (n > 1) {\n    return 'many'\n  }\n  return 'one'\n}\n",
        ),
        (
            "packages/ui/src/label.test.ts",
            "import { expect, test } from 'bun:test'\nimport { label } from './label'\n\ntest('label needs the setup of its package', () => {\n  expect(Reflect.get(globalThis, 'UI_READY')).toBe(true)\n  expect(label(2)).toBe('n=2')\n})\n",
        ),
    ];

    let Some(run) = run_tests_of(&files, "label") else {
        return;
    };

    assert_eq!(run.status, TestRunStatus::TestPassed, "{:?}", run.failures);
    assert_eq!(run.passed, 1);
}

#[test]
fn a_tsx_test_file_is_run_by_bun() {
    // Sorts ahead of `test/cart.test.ts`, so it is the first linked test file.
    let Some(repo) = Repo::open(&[("test/cart-view.test.tsx", CART_ZERO_TEST)]) else {
        return;
    };

    let run = repo.run_tests();

    assert_eq!(run.runner, "bun-test");
    assert_eq!(run.status, TestRunStatus::TestPassed, "{:?}", run.failures);
    assert_eq!(run.passed, 2);
}
