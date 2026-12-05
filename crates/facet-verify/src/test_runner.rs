use crate::compiler::{cargo_program, first_error_text, COMPILER_TIMEOUT};
use crate::context::TxVerifyContext;
use crate::shadow::{indexed_files, ShadowWorkspace};
use facet_core::{AnchorUri, PhysicalChangeKind, TestFailureItem, TestRunResponse, TestRunStatus};
use facet_cst::SymbolKind;
use facet_graph::{EdgeKind, PolyglotGraph};
use facet_lens::PutbackOutput;
use facet_policy::PolicyEngine;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// First-class pre-commit scoped runtime test execution (`facet_test`):
/// materializes ONLY the transaction's uncommitted CST overlay inside `.facet/shadow/<tx_id>/`,
/// runs strictly the causally linked `TESTS_SUBJECT` test files (never exposing `[forbidden]` oracles),
/// and condenses raw runner output into compact anchor-addressed assertion diffs.
pub fn run_scoped_tests(
    repo_root: &Path,
    ctx: &TxVerifyContext,
    filter: Option<&str>,
) -> TestRunResponse {
    let started = Instant::now();
    let _cancel = CancelScope::enter(ctx.cancel.clone());
    let tx_id = ctx.tx.tx_id.as_str();
    let mut test_files = linked_test_files(ctx);

    if let Some(f) = filter {
        let lower = f.to_ascii_lowercase();
        test_files.retain(|p| p.to_ascii_lowercase().contains(&lower));
    }

    let nothing_ran = |status: TestRunStatus, runner: &str, not_run: Vec<String>| TestRunResponse {
        status,
        tx_id: tx_id.to_owned(),
        runner: runner.to_owned(),
        passed: 0,
        failed: 0,
        duration_ms: started.elapsed().as_millis() as u64,
        failures: Vec::new(),
        not_run,
    };
    if test_files.is_empty() {
        return nothing_ran(TestRunStatus::NoLinkedTests, "auto", Vec::new());
    }
    let (runs, not_run) = plan_runs(
        &test_files,
        &ctx.policy,
        &BunPackages::of(ctx),
        &CargoPackages::of(ctx),
    );
    if runs.is_empty() {
        return nothing_ran(TestRunStatus::NoRunner, "none", not_run);
    }

    // Materialize ephemeral shadow workspace (physical repo stays 100% untouched!).
    let shadow_root = repo_root.join(".facet").join("shadow").join(tx_id);
    let _ = std::fs::remove_dir_all(&shadow_root);
    // A run that builds has the shadow workspace instead; see below.
    let copy_needed = runs.iter().any(|run| run.build.is_empty());
    let copied = match copy_needed {
        true => materialize_shadow_workspace(repo_root, &shadow_root, ctx),
        false => Ok(()),
    };
    if let Err(e) = copied {
        return TestRunResponse {
            status: TestRunStatus::TestFailed,
            tx_id: tx_id.to_owned(),
            runner: "shadow".to_owned(),
            passed: 0,
            failed: 1,
            duration_ms: started.elapsed().as_millis() as u64,
            failures: vec![TestFailureItem {
                anchor_id: None,
                test_name: "shadow_setup".to_owned(),
                offset_line: 0,
                expected: None,
                received: None,
                error: e,
                origin_anchor: None,
            }],
            not_run,
        };
    }

    // `verify.test_timeout_ms` bounds each runner; 0 means no limit.
    let timeout_ms = ctx.policy.config().verify.test_timeout_ms;
    // A run that builds happens in the shadow workspace compiler checks keep: it holds the
    // whole repository, and its build directory stays warm from one call to the next.
    let mut workspace: Option<Result<ShadowWorkspace, String>> = None;
    let outcomes: Vec<RunOutcome> = runs
        .iter()
        .map(|run| {
            if run.build.is_empty() {
                return run.execute(&shadow_root, timeout_ms, None);
            }
            let opened = workspace.get_or_insert_with(|| {
                let workspace = ShadowWorkspace::open(repo_root, &ctx.policy)?;
                workspace.mirror(repo_root, ctx, true)?;
                Ok(workspace)
            });
            match opened {
                Ok(workspace) => {
                    run.execute(&workspace.root, timeout_ms, Some(&workspace.target_dir))
                }
                Err(reason) => run.not_run(
                    format!("the build workspace could not be prepared: {reason}"),
                    false,
                ),
            }
        })
        .collect();
    drop(workspace);
    let _ = std::fs::remove_dir_all(&shadow_root);

    summarize(
        tx_id,
        &outcomes,
        not_run,
        started.elapsed().as_millis() as u64,
    )
}

/// How the JavaScript packages of a project run their tests: for every directory that holds a
/// `package.json`, the files its test scripts hand to `bun test --preload`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct BunPackages {
    /// Package directory (empty for the repository root) to its preload files, spelled as the
    /// scripts spell them: relative to that directory.
    preloads: BTreeMap<String, Vec<String>>,
}

impl BunPackages {
    /// The packages of the repository as the transaction leaves it.
    pub(crate) fn of(ctx: &TxVerifyContext) -> Self {
        let manifests = indexed_files(ctx, true)
            .filter(|(path, _)| *path == "package.json" || path.ends_with("/package.json"));
        Self::from_manifests(manifests)
    }

    /// Reads the packages from the `(path, text)` of their `package.json` files.
    pub(crate) fn from_manifests<'a>(
        manifests: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Self {
        let preloads = manifests
            .into_iter()
            .map(|(path, text)| {
                let dir = path
                    .strip_suffix("package.json")
                    .unwrap_or(path)
                    .trim_end_matches('/');
                (dir.to_owned(), preload_files(text))
            })
            .collect();
        Self { preloads }
    }

    /// The directory of the package `file` belongs to (the nearest one above it, else the
    /// repository root) and the files that package preloads.
    pub(crate) fn package_of(&self, file: &str) -> (&str, &[String]) {
        let mut inside = file;
        while let Some((parent, _)) = inside.rsplit_once('/') {
            if let Some((dir, preloads)) = self.preloads.get_key_value(parent) {
                return (dir, preloads);
            }
            inside = parent;
        }
        match self.preloads.get_key_value("") {
            Some((dir, preloads)) => (dir, preloads),
            None => ("", &[]),
        }
    }
}

/// The files a `package.json` hands to `bun test --preload` in any of its scripts.
fn preload_files(manifest: &str) -> Vec<String> {
    let Ok(manifest) = serde_json::from_str::<serde_json::Value>(manifest) else {
        return Vec::new();
    };
    let scripts = manifest
        .get("scripts")
        .and_then(serde_json::Value::as_object);
    let mut files: Vec<String> = Vec::new();
    for script in scripts
        .into_iter()
        .flat_map(|scripts| scripts.values())
        .filter_map(serde_json::Value::as_str)
    {
        // A script can chain commands; only its `bun test` ones say how tests are run.
        for command in script.split("&&") {
            let words: Vec<&str> = command.split_whitespace().collect();
            if !words.windows(2).any(|pair| pair == ["bun", "test"]) {
                continue;
            }
            let mut words = words.into_iter();
            while let Some(word) = words.next() {
                let file = match word.strip_prefix("--preload=") {
                    Some(file) => Some(file),
                    None if word == "--preload" => words.next(),
                    None => None,
                };
                if let Some(file) = file.filter(|file| !files.iter().any(|known| known == file)) {
                    files.push(file.to_owned());
                }
            }
        }
    }
    files
}

/// The Rust packages of a project: every directory that holds a `Cargo.toml`, and what it
/// builds from its `src` directory.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct CargoPackages {
    /// Package directory (empty for the repository root) to what it builds.
    dirs: BTreeMap<String, CargoTargets>,
}

/// What a Rust package builds from its `src` directory, and so where its unit tests live.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CargoTargets {
    /// It has a `src/lib.rs`.
    pub library: bool,
    /// It has a `src/main.rs`.
    pub program: bool,
}

impl CargoPackages {
    /// The packages of the repository as the transaction leaves it.
    pub(crate) fn of(ctx: &TxVerifyContext) -> Self {
        Self::from_files(indexed_files(ctx, true).map(|(path, _)| path))
    }

    /// Reads the packages from the paths of a project's files.
    pub(crate) fn from_files<'a>(paths: impl IntoIterator<Item = &'a str>) -> Self {
        // The directory of `path` when it is the file `name` of a directory.
        let dir_of = |path: &'a str, name: &str| -> Option<&'a str> {
            let dir = path.strip_suffix(name)?;
            (dir.is_empty() || dir.ends_with('/')).then(|| dir.trim_end_matches('/'))
        };
        let mut dirs: BTreeMap<String, CargoTargets> = BTreeMap::new();
        let mut roots: Vec<(&str, bool)> = Vec::new();
        for path in paths {
            if let Some(dir) = dir_of(path, "Cargo.toml") {
                dirs.entry(dir.to_owned()).or_default();
            } else if let Some(dir) = dir_of(path, "src/lib.rs") {
                roots.push((dir, true));
            } else if let Some(dir) = dir_of(path, "src/main.rs") {
                roots.push((dir, false));
            }
        }
        for (dir, is_library) in roots {
            if let Some(targets) = dirs.get_mut(dir) {
                targets.library |= is_library;
                targets.program |= !is_library;
            }
        }
        Self { dirs }
    }

    /// The directory of the package `file` belongs to (the nearest one above it, else the
    /// repository root) and what that package builds.
    pub(crate) fn package_of(&self, file: &str) -> (&str, CargoTargets) {
        let mut inside = file;
        while let Some((parent, _)) = inside.rsplit_once('/') {
            if let Some((dir, targets)) = self.dirs.get_key_value(parent) {
                return (dir, *targets);
            }
            inside = parent;
        }
        match self.dirs.get_key_value("") {
            Some((dir, targets)) => (dir, *targets),
            None => ("", CargoTargets::default()),
        }
    }
}

/// One invocation of a test runner and the test files it covers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlannedRun {
    pub runner: &'static str,
    pub program: &'static str,
    /// Where it runs, from the root of the copy; empty for the root itself.
    pub dir: String,
    pub args: Vec<String>,
    pub files: Vec<String>,
    /// The arguments that build what `args` runs; empty for a runner that builds nothing. A
    /// run that builds happens in the shadow workspace compiler checks keep, where builds stay
    /// warm, and its build is not held to the test timeout.
    pub build: Vec<String>,
    /// Test names that narrow the run to the linked files. They are a guess from the paths of
    /// those files: where they match no test, the run is repeated without them.
    pub filters: Vec<String>,
}

/// What one planned run came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RunOutcome {
    pub runner: &'static str,
    /// Test files of a run that succeeded.
    pub passed: usize,
    pub failures: Vec<TestFailureItem>,
    pub timed_out: bool,
}

/// Splits the linked test files into the runner invocations that cover them, and the files no
/// runner covers: a `bun test` for the TypeScript and JavaScript tests of each package, run
/// from that package the way its own test scripts run them, one `pytest` for the Python tests,
/// a `cargo test` for the Rust tests of each package, run from that package for the targets
/// that hold them, and a `bun run` or `python` of its own for each of the project's QA scripts
/// (`verify.qa_scripts`).
pub(crate) fn plan_runs(
    test_files: &BTreeSet<String>,
    policy: &PolicyEngine,
    packages: &BunPackages,
    crates: &CargoPackages,
) -> (Vec<PlannedRun>, Vec<String>) {
    let mut bun_tests: Vec<String> = Vec::new();
    let mut bun_scripts: Vec<String> = Vec::new();
    let mut python_tests: Vec<String> = Vec::new();
    let mut python_scripts: Vec<String> = Vec::new();
    let mut rust_files: Vec<String> = Vec::new();
    let mut not_run: Vec<String> = Vec::new();

    for file in test_files {
        let lower = file.to_ascii_lowercase();
        let extension = lower
            .rsplit_once('.')
            .map_or("", |(_, extension)| extension);
        let (tests, scripts) = match extension {
            "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs" => {
                (&mut bun_tests, Some(&mut bun_scripts))
            }
            "py" => (&mut python_tests, Some(&mut python_scripts)),
            "rs" => (&mut rust_files, None),
            _ => (&mut not_run, None),
        };
        match scripts {
            Some(scripts) if policy.is_qa_script(file) => scripts.push(file.clone()),
            _ => tests.push(file.clone()),
        }
    }

    let at_root =
        |runner: &'static str, program: &'static str, args: Vec<String>, files| PlannedRun {
            runner,
            program,
            dir: String::new(),
            args,
            files,
            build: Vec::new(),
            filters: Vec::new(),
        };
    let with_files = |first: &str, files: &[String]| -> Vec<String> {
        std::iter::once(first.to_owned())
            .chain(files.iter().cloned())
            .collect()
    };
    let mut runs: Vec<PlannedRun> = Vec::new();

    // A package's tests run from its own directory, where its `bunfig.toml` applies, with the
    // files its test scripts preload.
    let mut by_package: BTreeMap<&str, Vec<&String>> = BTreeMap::new();
    for file in &bun_tests {
        by_package
            .entry(packages.package_of(file).0)
            .or_default()
            .push(file);
    }
    for (dir, files) in by_package {
        let (_, preloads) = packages.package_of(files[0]);
        let mut args = vec!["test".to_owned()];
        for preload in preloads {
            args.extend(["--preload".to_owned(), preload.clone()]);
        }
        let inside = |file: &String| {
            file.strip_prefix(dir)
                .map_or(file.as_str(), |rest| rest.trim_start_matches('/'))
                .to_owned()
        };
        args.extend(files.iter().copied().map(inside));
        runs.push(PlannedRun {
            runner: "bun-test",
            program: "bun",
            dir: dir.to_owned(),
            args,
            files: files.into_iter().cloned().collect(),
            build: Vec::new(),
            filters: Vec::new(),
        });
    }
    for script in bun_scripts {
        let args = vec!["run".to_owned(), script.clone()];
        runs.push(at_root("bun-qa", "bun", args, vec![script]));
    }
    if !python_tests.is_empty() {
        let args = with_files("-q", &python_tests);
        runs.push(at_root("pytest", "pytest", args, python_tests));
    }
    for script in python_scripts {
        runs.push(at_root(
            "python-qa",
            "python",
            vec![script.clone()],
            vec![script],
        ));
    }
    let mut by_crate: BTreeMap<&str, Vec<&String>> = BTreeMap::new();
    for file in &rust_files {
        by_crate
            .entry(crates.package_of(file).0)
            .or_default()
            .push(file);
    }
    for (dir, files) in by_crate {
        let (_, targets) = crates.package_of(files[0]);
        runs.extend(cargo_runs(dir, targets, &files));
    }
    (runs, not_run)
}

/// The `cargo test` runs that cover `files` of the package in `dir`: one for the unit tests in
/// its sources, narrowed to the modules of those files, and one for the integration tests
/// among them. A file that is neither (a helper the integration tests share, a benchmark)
/// makes it a single run of the whole package.
fn cargo_runs(dir: &str, targets: CargoTargets, files: &[&String]) -> Vec<PlannedRun> {
    let within = |file: &'_ String| -> String {
        file.strip_prefix(dir)
            .map_or(file.as_str(), |rest| rest.trim_start_matches('/'))
            .to_owned()
    };
    let mut unit: Vec<&String> = Vec::new();
    let mut integration: Vec<(&String, String)> = Vec::new();
    let mut whole_package = false;
    for file in files {
        let rel = within(file);
        let test_target = rel
            .strip_prefix("tests/")
            .and_then(|rest| rest.strip_suffix(".rs"))
            .filter(|name| !name.contains('/'));
        match test_target {
            Some(name) => integration.push((file, name.to_owned())),
            None if rel.starts_with("src/") && (targets.library || targets.program) => {
                unit.push(file);
            }
            None => whole_package = true,
        }
    }

    let run = |selection: Vec<String>, filters: Vec<String>, files: Vec<String>| {
        let with = |first: &[&str]| -> Vec<String> {
            first
                .iter()
                .map(|arg| (*arg).to_owned())
                .chain(selection.iter().cloned())
                .collect()
        };
        PlannedRun {
            runner: "cargo-test",
            program: "cargo",
            dir: dir.to_owned(),
            args: with(&["test", "--offline"]),
            files,
            build: with(&["test", "--no-run", "--offline"]),
            filters,
        }
    };
    if whole_package {
        let files = files.iter().map(|file| (*file).clone()).collect();
        return vec![run(Vec::new(), Vec::new(), files)];
    }

    let mut runs = Vec::new();
    if !unit.is_empty() {
        let in_a_program = unit.iter().any(|file| within(file).starts_with("src/bin/"));
        let mut selection = Vec::new();
        if targets.library {
            selection.push("--lib".to_owned());
        }
        if targets.program || in_a_program {
            selection.push("--bins".to_owned());
        }
        // A file whose tests have no module of their own leaves the run as wide as its target.
        let filters: Option<Vec<String>> = unit
            .iter()
            .map(|file| module_filter(&within(file)))
            .collect();
        let files = unit.iter().map(|file| (*file).clone()).collect();
        runs.push(run(selection, filters.unwrap_or_default(), files));
    }
    if !integration.is_empty() {
        let selection = integration
            .iter()
            .flat_map(|(_, name)| ["--test".to_owned(), name.clone()])
            .collect();
        let files = integration
            .iter()
            .map(|(file, _)| (*file).clone())
            .collect();
        runs.push(run(selection, Vec::new(), files));
    }
    runs
}

/// What the names of the tests in the source file `rel` start with (`src/a/b.rs` holds
/// `a::b::…`). `None` for a file whose tests carry no module of their own: a crate root, or a
/// program of `src/bin/`.
fn module_filter(rel: &str) -> Option<String> {
    let module = rel.strip_prefix("src/")?.strip_suffix(".rs")?;
    let module = module.strip_suffix("/mod").unwrap_or(module);
    let rootless = matches!(module, "lib" | "main" | "mod") || module.starts_with("bin/");
    (!rootless).then(|| format!("{}::", module.replace('/', "::")))
}

impl PlannedRun {
    /// Runs the invocation in its directory under `root`, stopping it after `timeout_ms` (0 for
    /// no limit). A run that builds first does so within the compiler's own limit and keeps its
    /// build output in `build_dir`.
    fn execute(&self, root: &Path, timeout_ms: u64, build_dir: Option<&Path>) -> RunOutcome {
        let runner = self.runner;
        let timeout = if timeout_ms == 0 {
            Duration::from_secs(24 * 60 * 60)
        } else {
            Duration::from_millis(timeout_ms)
        };
        let command = |args: &[String], filters: &[String]| {
            let mut cmd = Command::new(program_path(self.program));
            cmd.args(args).current_dir(root.join(&self.dir));
            if !filters.is_empty() {
                cmd.arg("--").args(filters);
            }
            if let Some(dir) = build_dir {
                cmd.env("CARGO_TARGET_DIR", dir);
            }
            cmd
        };

        if !self.build.is_empty() {
            match run_with_timeout(command(&self.build, &[]), COMPILER_TIMEOUT) {
                Ok(out) if out.status.success() => {}
                Ok(out) => {
                    let said = first_error_text(&String::from_utf8_lossy(&out.stderr));
                    return self.not_run(format!("the tests do not build: {said}"), false);
                }
                Err(failure) => {
                    let limit = COMPILER_TIMEOUT.as_secs();
                    return self.unfinished(
                        failure,
                        format!(
                            "`{runner}` did not finish building within {limit} s and was stopped"
                        ),
                    );
                }
            }
        }

        let mut result = run_with_timeout(command(&self.args, &self.filters), timeout);
        // The filters are a guess at how the runner names the tests of these files. Where they
        // match nothing, the selection is run whole: a run that tested nothing must not pass.
        let matched_nothing = |out: &Output| {
            out.status.success() && ran_no_tests(&String::from_utf8_lossy(&out.stdout))
        };
        if !self.filters.is_empty() && result.as_ref().is_ok_and(matched_nothing) {
            result = run_with_timeout(command(&self.args, &[]), timeout);
        }
        match result {
            Ok(out) if out.status.success() => RunOutcome {
                runner,
                passed: self.files.len(),
                failures: Vec::new(),
                timed_out: false,
            },
            Ok(out) => {
                let combined = format!(
                    "{}\n{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
                let first_file = self.files.first().map_or("", String::as_str);
                RunOutcome {
                    runner,
                    passed: 0,
                    failures: condense_test_failures(&combined, first_file),
                    timed_out: false,
                }
            }
            Err(failure) => self.unfinished(
                failure,
                format!(
                    "`{runner}` did not finish within {timeout_ms} ms and was stopped (verify.test_timeout_ms)"
                ),
            ),
        }
    }

    /// The outcome of a run that could not be carried out, for the reason `error` gives.
    fn not_run(&self, error: String, timed_out: bool) -> RunOutcome {
        RunOutcome {
            runner: self.runner,
            passed: 0,
            failures: vec![TestFailureItem {
                anchor_id: None,
                test_name: self.files.first().cloned().unwrap_or_default(),
                offset_line: 0,
                expected: None,
                received: None,
                error,
                origin_anchor: None,
            }],
            timed_out,
        }
    }

    /// The outcome of a step that produced no result; `ran_out_of_time` is what to say when it
    /// was stopped at its limit.
    fn unfinished(&self, failure: RunFailure, ran_out_of_time: String) -> RunOutcome {
        let runner = self.runner;
        match failure {
            RunFailure::TimedOut => self.not_run(ran_out_of_time, true),
            RunFailure::Launch(e) => {
                self.not_run(format!("failed to launch `{runner}`: {e}"), false)
            }
            RunFailure::Cancelled => self.not_run(
                format!("`{runner}` was stopped: the call was cancelled"),
                false,
            ),
        }
    }
}

/// Folds the outcomes of every run into one response: failed if any run failed, timed out if
/// the only trouble was a runner that did not finish, passed otherwise.
pub(crate) fn summarize(
    tx_id: &str,
    outcomes: &[RunOutcome],
    not_run: Vec<String>,
    duration_ms: u64,
) -> TestRunResponse {
    let failures: Vec<TestFailureItem> = outcomes
        .iter()
        .flat_map(|outcome| outcome.failures.iter().cloned())
        .collect();
    let failed = |outcome: &&RunOutcome| !outcome.failures.is_empty();
    let status = if outcomes.iter().filter(failed).any(|o| !o.timed_out) {
        TestRunStatus::TestFailed
    } else if outcomes.iter().any(|outcome| outcome.timed_out) {
        TestRunStatus::RunnerTimeout
    } else {
        TestRunStatus::TestPassed
    };
    let mut runners: Vec<&str> = Vec::new();
    for outcome in outcomes {
        if !runners.contains(&outcome.runner) {
            runners.push(outcome.runner);
        }
    }
    TestRunResponse {
        status,
        tx_id: tx_id.to_owned(),
        runner: runners.join(" + "),
        passed: outcomes.iter().map(|outcome| outcome.passed).sum(),
        failed: failures.len(),
        duration_ms,
        failures,
        not_run,
    }
}

/// The test files `facet_test` runs for the transaction, as repository-relative paths: the
/// tests of the mounted targets and of the code the transaction changes, the test files it
/// wrote, and the project's QA scripts that reach anything in the slice.
///
/// The rest of a slice is context. Nothing about it changed, so its tests are not run; a QA
/// script checks the project as a whole, so it is.
///
/// Tests are looked up in the committed index and in the index as the transaction would leave
/// it. The first knows the tests of code the transaction removes, the second the tests it adds.
pub(crate) fn linked_test_files(ctx: &TxVerifyContext) -> BTreeSet<String> {
    let tx = &ctx.tx;
    let staged = tx.staged_output.as_ref();
    let staged_graph = staged.and_then(|staged| staged_graph(ctx, staged));
    let graphs = [Some(&*ctx.head_graph), staged_graph.as_ref()];

    let changed: BTreeSet<&AnchorUri> = staged
        .into_iter()
        .flat_map(|staged| {
            let patched = staged.mutated_anchors.iter().map(|entry| &entry.anchor);
            staged.contract_mutated.keys().chain(patched)
        })
        .collect();

    let mut test_files: BTreeSet<String> = BTreeSet::new();
    for graph in graphs.into_iter().flatten() {
        for meta in tx.projected.manifest.values() {
            let under_test =
                meta.reason == facet_core::SliceReason::Target || changed.contains(&meta.anchor);
            collect_tests_of(
                graph,
                &meta.anchor,
                &ctx.policy,
                !under_test,
                &mut test_files,
            );
        }
        for anchor in &changed {
            collect_tests_of(graph, anchor, &ctx.policy, false, &mut test_files);
        }
    }

    if let Some(staged) = staged {
        // A file the transaction wrote that holds tests is run even where nothing links them
        // to a subject.
        if let Some(graph) = &staged_graph {
            for path in staged.file_changes.keys() {
                if holds_tests(graph, path) && !ctx.policy.is_path_forbidden(path) {
                    test_files.insert(path.clone());
                }
            }
        }
        // A test file the transaction deletes has nothing left to run.
        test_files.retain(|path| {
            staged
                .file_changes
                .get(path)
                .is_none_or(|fc| fc.change_kind != PhysicalChangeKind::Deleted)
        });
    }
    test_files
}

/// The index as the transaction would leave it: the committed index with the staged file
/// changes applied the way a commit applies them. `None` when no file changes or the index
/// could not be updated.
fn staged_graph(ctx: &TxVerifyContext, staged: &PutbackOutput) -> Option<PolyglotGraph> {
    if staged.file_changes.is_empty() {
        return None;
    }
    let mut graph = PolyglotGraph::clone(&ctx.head_graph);
    graph
        .apply_file_deltas(staged.file_deltas(&ctx.policy), &ctx.policy)
        .ok()?;
    Some(graph)
}

/// Adds the file of `subject` when it is itself a test, and the files of the tests that
/// exercise it: all of them, or with `only_qa_scripts` just the project's QA scripts.
fn collect_tests_of(
    graph: &PolyglotGraph,
    subject: &AnchorUri,
    policy: &PolicyEngine,
    only_qa_scripts: bool,
    test_files: &mut BTreeSet<String>,
) {
    let mut add = |file: &str| {
        if !policy.is_path_forbidden(file) {
            test_files.insert(file.to_owned());
        }
    };
    if let Some(node) = graph.nodes.get(subject) {
        if node.kind == SymbolKind::TestCase {
            add(&node.file_path);
        }
    }
    let Some(dependents) = graph.reverse.get(subject) else {
        return;
    };
    for edge in dependents.iter() {
        if edge.kind != EdgeKind::TestsSubject {
            continue;
        }
        if let Some(test) = graph.nodes.get(&edge.from) {
            if !only_qa_scripts || policy.is_qa_script(&test.file_path) {
                add(&test.file_path);
            }
        }
    }
}

/// Whether the file at `path` declares a test, or (a QA script) exercises a subject.
fn holds_tests(graph: &PolyglotGraph, path: &str) -> bool {
    graph.parsed_files.get(path).is_some_and(|file| {
        file.symbols.iter().any(|symbol| {
            symbol.kind == SymbolKind::TestCase
                || graph.forward.get(&symbol.anchor).is_some_and(|edges| {
                    edges.iter().any(|edge| edge.kind == EdgeKind::TestsSubject)
                })
        })
    })
}

/// Why a runner produced no usable output.
#[derive(Debug)]
pub(crate) enum RunFailure {
    Launch(std::io::Error),
    TimedOut,
    /// The call the command ran for was cancelled; see [`CancelScope`].
    Cancelled,
}

thread_local! {
    /// The cancellation flag of the call this thread is serving, if it has one.
    static CANCEL: RefCell<Option<Arc<AtomicBool>>> = const { RefCell::new(None) };
}

/// While it lives, every command this thread runs through [`run_with_timeout`] is stopped as
/// soon as the flag is raised. A verification call takes one for its own duration, so that
/// cancelling the call stops the compiler or test runner it is waiting for.
pub(crate) struct CancelScope {
    previous: Option<Arc<AtomicBool>>,
}

impl CancelScope {
    pub(crate) fn enter(flag: Option<Arc<AtomicBool>>) -> Self {
        let previous = CANCEL.with(|cell| cell.replace(flag));
        Self { previous }
    }
}

impl Drop for CancelScope {
    fn drop(&mut self) {
        let previous = self.previous.take();
        CANCEL.with(|cell| cell.replace(previous));
    }
}

fn cancel_requested() -> bool {
    CANCEL.with(|cell| {
        cell.borrow()
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
    })
}

/// Runs `cmd` to completion and captures its output, but kills it and returns
/// [`RunFailure::TimedOut`] if it is still running after `timeout`, or with
/// [`RunFailure::Cancelled`] as soon as the call this thread serves is cancelled.
pub(crate) fn run_with_timeout(mut cmd: Command, timeout: Duration) -> Result<Output, RunFailure> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if cancel_requested() {
        return Err(RunFailure::Cancelled);
    }
    let mut child = cmd.spawn().map_err(RunFailure::Launch)?;

    // Drain both pipes on their own threads so a chatty runner cannot stall on a full pipe.
    let stdout = child.stdout.take().map(drain_pipe);
    let stderr = child.stderr.take().map(drain_pipe);

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if cancel_requested() => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(RunFailure::Cancelled);
            }
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(RunFailure::TimedOut);
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => return Err(RunFailure::Launch(e)),
        }
    };

    let collect = |pipe: Option<JoinHandle<Vec<u8>>>| {
        pipe.and_then(|handle| handle.join().ok())
            .unwrap_or_default()
    };
    Ok(Output {
        status,
        stdout: collect(stdout),
        stderr: collect(stderr),
    })
}

fn drain_pipe<R: Read + Send + 'static>(mut pipe: R) -> JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = pipe.read_to_end(&mut buf);
        buf
    })
}

pub(crate) fn materialize_shadow_workspace(
    repo_root: &Path,
    shadow_root: &Path,
    ctx: &TxVerifyContext,
) -> Result<(), String> {
    std::fs::create_dir_all(shadow_root).map_err(|e| e.to_string())?;

    // The indexed files as the transaction leaves them. A file it deletes is left out: an
    // empty file in its place would still be found by imports and test runners.
    for (rel, text) in indexed_files(ctx, true) {
        let dest = shadow_root.join(rel);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        std::fs::write(&dest, text).map_err(|e| e.to_string())?;
    }

    // Copy root package/config manifests the index does not hold. One the transaction staged
    // was written, or deleted, above.
    let staged = ctx.tx.staged_output.as_ref();
    for manifest in [
        "package.json",
        "tsconfig.json",
        "pyproject.toml",
        "Cargo.toml",
    ] {
        let src = repo_root.join(manifest);
        let dst = shadow_root.join(manifest);
        let is_staged = staged.is_some_and(|s| s.file_changes.contains_key(manifest));
        if !is_staged && src.is_file() && !dst.exists() {
            let _ = std::fs::copy(&src, &dst);
        }
    }

    link_changed_packages(shadow_root, ctx);
    Ok(())
}

/// Makes each package of the repository that the transaction changes resolvable by its name
/// in the test workspace: `node_modules/<name>` there leads to the copy that holds the staged
/// files. Without it, a test of another package that imports the package finds it further up,
/// as it is installed: the working tree, without the edit under test.
///
/// A link that cannot be made leaves the package to be found as before.
fn link_changed_packages(shadow_root: &Path, ctx: &TxVerifyContext) {
    let Some(staged) = ctx.tx.staged_output.as_ref() else {
        return;
    };
    // The directory of every package below the root, with the name its manifest gives it.
    let named: BTreeMap<&str, String> = indexed_files(ctx, true)
        .filter_map(|(path, text)| {
            let dir = path.strip_suffix("/package.json")?;
            let manifest: serde_json::Value = serde_json::from_str(text).ok()?;
            let name = manifest.get("name")?.as_str()?;
            is_package_name(name).then(|| (dir, name.to_owned()))
        })
        .collect();
    let mut changed: BTreeMap<&str, &str> = BTreeMap::new();
    for path in staged.file_changes.keys() {
        let mut inside = path.as_str();
        while let Some((parent, _)) = inside.rsplit_once('/') {
            if let Some((dir, name)) = named.get_key_value(parent) {
                changed.insert(dir, name);
                break;
            }
            inside = parent;
        }
    }
    let below = |root: PathBuf, rel: &str| rel.split('/').fold(root, |path, part| path.join(part));
    for (dir, name) in changed {
        let link = below(shadow_root.join("node_modules"), name);
        let target = below(shadow_root.to_path_buf(), dir);
        if link.exists() || !target.is_dir() {
            continue;
        }
        if let Some(parent) = link.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = link_directory(&target, &link);
    }
}

/// Whether `name` is spelled as a package name, `name` or `@scope/name`, with each part a
/// plain directory name: what is joined to a path has to stay below it.
fn is_package_name(name: &str) -> bool {
    let plain = |part: &str| {
        !part.is_empty()
            && !part.starts_with('.')
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~'))
    };
    let parts: Vec<&str> = name.split('/').collect();
    match parts.as_slice() {
        [name] => plain(name),
        [scope, name] => scope.strip_prefix('@').is_some_and(plain) && plain(name),
        _ => false,
    }
}

/// Makes `link` a directory that leads to `target`.
#[cfg(unix)]
fn link_directory(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

/// Makes `link` a directory that leads to `target`: a symbolic link where the account may
/// make one, else a junction, which needs no privilege.
#[cfg(windows)]
fn link_directory(target: &Path, link: &Path) -> std::io::Result<()> {
    if std::os::windows::fs::symlink_dir(target, link).is_ok() {
        return Ok(());
    }
    // `mklink` reads a forward slash as the start of a switch.
    let spelled = |path: &Path| path.to_string_lossy().replace('/', "\\");
    let made = Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(spelled(link))
        .arg(spelled(target))
        .stdin(Stdio::null())
        .output()?;
    if made.status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other(
            String::from_utf8_lossy(&made.stderr).into_owned(),
        ))
    }
}

/// No way is known here to make a directory lead to another.
#[cfg(not(any(unix, windows)))]
fn link_directory(_target: &Path, _link: &Path) -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}

/// Condenses verbose runner stdout/stderr into compact ~25-token assertion failure items.
fn condense_test_failures(raw: &str, fallback_file: &str) -> Vec<TestFailureItem> {
    // A Rust test binary names every test that failed.
    let named = libtest_failures(raw);
    if !named.is_empty() {
        return named;
    }
    let mut expected = None;
    let mut received = None;
    let mut error_line = None;

    for line in raw.lines() {
        let t = line.trim();
        if let Some(v) = t
            .strip_prefix("Expected:")
            .or_else(|| t.strip_prefix("expected:"))
        {
            expected = Some(v.trim().to_owned());
        } else if let Some(v) = t
            .strip_prefix("Received:")
            .or_else(|| t.strip_prefix("received:"))
        {
            received = Some(v.trim().to_owned());
        } else if error_line.is_none()
            && (t.contains("Error:") || t.contains("AssertionError") || t.starts_with("error:"))
        {
            error_line = Some(t.chars().take(160).collect());
        }
    }

    vec![TestFailureItem {
        anchor_id: None,
        test_name: fallback_file.to_owned(),
        offset_line: 1,
        expected,
        received,
        error: error_line.unwrap_or_else(|| {
            raw.lines()
                .rev()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("test runner exited non-zero")
                .trim()
                .chars()
                .take(160)
                .collect()
        }),
        origin_anchor: None,
    }]
}

/// The program to start for a runner: `cargo` wherever rustup put it, the others by name.
fn program_path(program: &str) -> PathBuf {
    match program {
        "cargo" => cargo_program(),
        other => PathBuf::from(other),
    }
}

/// Whether the Rust test binaries that printed `output` ran no test at all.
fn ran_no_tests(output: &str) -> bool {
    let ran = |line: &str| -> Option<usize> {
        let count = line.trim().strip_prefix("running ")?.split(' ').next()?;
        count.parse().ok()
    };
    output.lines().filter_map(ran).sum::<usize>() == 0
}

/// The tests a Rust test binary reports as failed, each with where it panicked and why.
fn libtest_failures(raw: &str) -> Vec<TestFailureItem> {
    const MOST: usize = 20;
    let mut failures: Vec<TestFailureItem> = Vec::new();
    let mut lines = raw.lines().map(str::trim).peekable();
    while let Some(line) = lines.next() {
        let name = line
            .strip_prefix("---- ")
            .and_then(|rest| rest.strip_suffix(" stdout ----"));
        let Some(name) = name else {
            continue;
        };
        let mut place: Option<(String, usize)> = None;
        let mut said: Vec<&str> = Vec::new();
        while let Some(next) =
            lines.next_if(|next| !next.starts_with("---- ") && *next != "failures:")
        {
            if next.is_empty() || next.starts_with("note: ") {
                continue;
            }
            match next.split_once(" panicked at ") {
                Some((_, at)) if place.is_none() && next.starts_with("thread '") => {
                    place = panic_place(at);
                }
                _ => said.push(next),
            }
        }
        let why = said.join("; ");
        let (error, offset_line) = match place {
            Some((file, line)) => (format!("{file}:{line}: {why}"), line),
            None => (why, 0),
        };
        failures.push(TestFailureItem {
            anchor_id: None,
            test_name: name.to_owned(),
            offset_line,
            expected: None,
            received: None,
            error: error.chars().take(240).collect(),
            origin_anchor: None,
        });
        if failures.len() == MOST {
            break;
        }
    }
    failures
}

/// The file and line a panic names, as in `src/lib.rs:10:9:`.
fn panic_place(at: &str) -> Option<(String, usize)> {
    let mut parts = at.trim_end_matches(':').rsplitn(3, ':');
    let _column = parts.next()?;
    let line = parts.next()?.parse().ok()?;
    Some((parts.next()?.replace('\\', "/"), line))
}

#[cfg(test)]
mod tests {
    use super::{condense_test_failures, ran_no_tests};
    use super::{
        linked_test_files, materialize_shadow_workspace, run_scoped_tests, run_with_timeout,
        summarize, PlannedRun, RunFailure, RunOutcome,
    };
    use super::{BunPackages, CancelScope, CargoPackages};
    use crate::context::TxVerifyContext;
    use facet_core::{
        FileOp, OutcomeStatus, SliceMode, TestFailureItem, TestRunStatus, TextReplace,
    };
    use facet_graph::SliceRequest;
    use facet_mvcc::MvccCoordinator;
    use facet_policy::{FacetConfig, PolicyEngine};
    use std::collections::BTreeSet;
    use std::process::Command;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    /// A repository on disk with one open transaction.
    struct Fixture {
        repo: tempfile::TempDir,
        coord: MvccCoordinator,
        tx_id: String,
    }

    impl Fixture {
        /// A repository holding `files`, with a transaction that has no slice.
        fn new(files: &[(&str, &str)], config: FacetConfig) -> Self {
            let (repo, mut coord) = Self::open(files, config);
            let tx_id = coord.begin_transaction("agent", None).expect("begin");
            Self { repo, coord, tx_id }
        }

        /// A repository holding `files`, with `target` mounted in a transaction.
        fn mounted(files: &[(&str, &str)], target: &str) -> Self {
            Self::mounted_with_scripts(files, target, &[])
        }

        /// Like [`Self::mounted`], in a project whose `verify.qa_scripts` holds `globs`.
        fn mounted_with_scripts(files: &[(&str, &str)], target: &str, globs: &[&str]) -> Self {
            let mut config = FacetConfig::default();
            config.verify.qa_scripts = globs.iter().map(|glob| (*glob).to_owned()).collect();
            let (repo, mut coord) = Self::open(files, config);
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
            Self { repo, coord, tx_id }
        }

        fn open(
            files: &[(&str, &str)],
            config: FacetConfig,
        ) -> (tempfile::TempDir, MvccCoordinator) {
            let repo = tempfile::tempdir().expect("repo tempdir");
            // Keeps the index cache inside the temporary repository.
            std::fs::create_dir_all(repo.path().join(".facet")).expect("mkdir .facet");
            for (rel, content) in files {
                let path = repo.path().join(rel);
                std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
                std::fs::write(path, content).expect("write fixture file");
            }
            let policy = PolicyEngine::new(config).expect("policy");
            let coord =
                MvccCoordinator::open_repo(repo.path().to_path_buf(), policy).expect("open_repo");
            (repo, coord)
        }

        fn stage(mut self, ops: Vec<FileOp>) -> Self {
            let staged =
                self.coord
                    .stage_with_file_ops(&self.tx_id, Vec::new(), Vec::new(), ops, false);
            assert_eq!(
                staged.status,
                OutcomeStatus::ReadyToCommit,
                "{:?}",
                staged.message
            );
            self
        }

        fn ctx(&self) -> TxVerifyContext {
            TxVerifyContext::capture(&self.coord, &self.tx_id).expect("verify context")
        }

        /// The test files `facet_test` would run for the transaction.
        fn selected(&self) -> Vec<String> {
            linked_test_files(&self.ctx()).into_iter().collect()
        }
    }

    /// The test workspace built for a transaction that has staged `ops`.
    struct Materialized {
        _fixture: Fixture,
        shadow: tempfile::TempDir,
    }

    impl Materialized {
        fn new(files: &[(&str, &str)], config: FacetConfig, ops: Vec<FileOp>) -> Self {
            let fixture = Fixture::new(files, config).stage(ops);
            let shadow = tempfile::tempdir().expect("shadow tempdir");
            materialize_shadow_workspace(fixture.repo.path(), shadow.path(), &fixture.ctx())
                .expect("materialize");
            Self {
                _fixture: fixture,
                shadow,
            }
        }

        fn has(&self, rel: &str) -> bool {
            self.shadow.path().join(rel).exists()
        }

        fn read(&self, rel: &str) -> String {
            std::fs::read_to_string(self.shadow.path().join(rel)).expect("read shadow file")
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

    fn write(path: &str, content: &str) -> FileOp {
        FileOp::Write {
            path: path.to_owned(),
            content: content.to_owned(),
        }
    }

    fn replace(path: &str, old: &str, new: &str) -> FileOp {
        FileOp::Replace {
            path: path.to_owned(),
            replace: vec![TextReplace {
                old: old.to_owned(),
                new: new.to_owned(),
                all: false,
            }],
        }
    }

    const PACKAGE_JSON: &str = "{ \"name\": \"fixture\", \"private\": true }\n";

    const CART: &str = "export function total(n: number) {\n  return n + 1\n}\n";

    const CART_TEST: &str = "import { expect, test } from 'bun:test'
import { total } from '../src/cart'

test('total adds one', () => {
  expect(total(2)).toBe(3)
})
";

    const DISCOUNT: &str = "export function discount(n: number) {\n  return n - 10\n}\n";

    const DISCOUNT_TEST: &str = "import { expect, test } from 'bun:test'
import { discount } from '../src/discount'

test('discount takes ten off', () => {
  expect(discount(100)).toBe(90)
})
";

    const SETUP_TEST: &str = "import { expect, test } from 'bun:test'

test('arithmetic still works', () => {
  expect(1 + 1).toBe(2)
})
";

    const RUST_LIB: &str = "pub fn double(n: i32) -> i32 {\n    n * 2\n}\n";

    #[test]
    fn a_test_file_the_transaction_creates_is_selected() {
        let fixture = Fixture::mounted(
            &[("src/cart.ts", CART), ("test/cart.test.ts", CART_TEST)],
            "total",
        )
        .stage(vec![create("test/cart-more.test.ts", CART_TEST)]);

        assert_eq!(
            fixture.selected(),
            ["test/cart-more.test.ts", "test/cart.test.ts"]
        );
    }

    #[test]
    fn a_transaction_without_a_slice_selects_the_test_file_it_creates() {
        let fixture = Fixture::new(&[("src/cart.ts", CART)], FacetConfig::default())
            .stage(vec![create("test/cart.test.ts", CART_TEST)]);

        assert_eq!(fixture.selected(), ["test/cart.test.ts"]);
    }

    #[test]
    fn a_python_test_file_the_transaction_creates_is_selected() {
        let fixture = Fixture::new(
            &[("app/pricing.py", "def price(n):\n    return n * 2\n")],
            FacetConfig::default(),
        )
        .stage(vec![create(
            "tests/test_pricing.py",
            "from app.pricing import price\n\n\ndef test_price():\n    assert price(2) == 4\n",
        )]);

        assert_eq!(fixture.selected(), ["tests/test_pricing.py"]);
    }

    #[test]
    fn a_transaction_without_a_slice_selects_the_tests_of_the_code_it_changes() {
        let fixture = Fixture::new(
            &[("src/cart.ts", CART), ("test/cart.test.ts", CART_TEST)],
            FacetConfig::default(),
        )
        .stage(vec![replace("src/cart.ts", "n + 1", "n + 2")]);

        assert_eq!(fixture.selected(), ["test/cart.test.ts"]);
    }

    #[test]
    fn a_transaction_without_a_slice_selects_the_tests_of_the_code_it_removes() {
        let fixture = Fixture::new(
            &[("src/cart.ts", CART), ("test/cart.test.ts", CART_TEST)],
            FacetConfig::default(),
        )
        .stage(vec![write("src/cart.ts", "export const empty = true\n")]);

        assert_eq!(fixture.selected(), ["test/cart.test.ts"]);
    }

    #[test]
    fn the_tests_of_mounted_code_stay_selected_when_the_transaction_removes_it() {
        let fixture = Fixture::mounted(
            &[("src/cart.ts", CART), ("test/cart.test.ts", CART_TEST)],
            "total",
        )
        .stage(vec![write("src/cart.ts", "export const empty = true\n")]);

        assert_eq!(fixture.selected(), ["test/cart.test.ts"]);
    }

    #[test]
    fn a_committed_test_is_selected_when_the_transaction_creates_the_code_it_tests() {
        let fixture = Fixture::new(
            &[
                ("src/cart.ts", CART),
                ("test/discount.test.ts", DISCOUNT_TEST),
            ],
            FacetConfig::default(),
        )
        .stage(vec![create("src/discount.ts", DISCOUNT)]);

        assert_eq!(fixture.selected(), ["test/discount.test.ts"]);
    }

    #[test]
    fn a_test_file_edited_outside_any_test_is_selected() {
        // Only the import line changes, so no test case and no subject is among the changes.
        let fixture = Fixture::new(
            &[("src/cart.ts", CART), ("test/setup.test.ts", SETUP_TEST)],
            FacetConfig::default(),
        )
        .stage(vec![replace(
            "test/setup.test.ts",
            "{ expect, test }",
            "{ test, expect }",
        )]);

        assert_eq!(fixture.selected(), ["test/setup.test.ts"]);
    }

    #[test]
    fn a_rust_integration_test_the_transaction_creates_is_selected() {
        let fixture =
            Fixture::new(&[("src/lib.rs", RUST_LIB)], FacetConfig::default()).stage(vec![create(
                "tests/doubling.rs",
                "#[test]\nfn doubles() {\n    assert_eq!(fixture::double(2), 4);\n}\n",
            )]);

        assert_eq!(fixture.selected(), ["tests/doubling.rs"]);
    }

    #[test]
    fn a_changed_file_without_tests_is_not_selected() {
        let fixture = Fixture::new(&[("src/cart.ts", CART)], FacetConfig::default())
            .stage(vec![replace("src/cart.ts", "n + 1", "n + 2")]);

        assert!(fixture.selected().is_empty(), "{:?}", fixture.selected());
    }

    const PRICED_CART: &str = "import { price } from './pricing'\n\nexport function total(n: number) {\n  return price(n) + 1\n}\n";

    const PRICING: &str = "export function price(n: number) {\n  return n * 2\n}\n";

    const PRICING_TEST: &str = "import { expect, test } from 'bun:test'\nimport { price } from '../src/pricing'\n\ntest('price doubles', () => {\n  expect(price(2)).toBe(4)\n})\n";

    const CHECK_PRICES: &str = "import { price } from '../src/pricing'\n\nexport function checkPrices() {\n  return price(1) === 2\n}\n";

    /// `total` calls `price`; each has a test file of its own.
    const PRICED: [(&str, &str); 4] = [
        ("src/cart.ts", PRICED_CART),
        ("src/pricing.ts", PRICING),
        ("test/cart.test.ts", CART_TEST),
        ("test/pricing.test.ts", PRICING_TEST),
    ];

    #[test]
    fn the_tests_of_code_a_slice_only_shows_as_context_are_not_selected() {
        let fixture = Fixture::mounted(&PRICED, "total");

        let in_slice = |selector: &str| {
            let ctx = fixture.ctx();
            let found = ctx
                .tx
                .projected
                .manifest
                .values()
                .any(|meta| meta.anchor.selector() == selector);
            found
        };
        assert!(in_slice("price"), "`price` is context of `total`");
        assert_eq!(fixture.selected(), ["test/cart.test.ts"]);
    }

    #[test]
    fn the_tests_of_context_code_are_selected_once_the_transaction_changes_it() {
        let fixture = Fixture::mounted(&PRICED, "total").stage(vec![replace(
            "src/pricing.ts",
            "n * 2",
            "n * 3",
        )]);

        assert_eq!(
            fixture.selected(),
            ["test/cart.test.ts", "test/pricing.test.ts"]
        );
    }

    #[test]
    fn a_qa_script_linked_to_context_code_is_selected_with_the_tests_of_the_target() {
        let mut files = PRICED.to_vec();
        files.push(("tools/check-prices.ts", CHECK_PRICES));

        let fixture = Fixture::mounted_with_scripts(&files, "total", &["tools/check-*.ts"]);

        assert_eq!(
            fixture.selected(),
            ["test/cart.test.ts", "tools/check-prices.ts"]
        );
    }

    #[test]
    fn a_test_file_the_transaction_deletes_is_not_selected() {
        let fixture = Fixture::mounted(
            &[("src/cart.ts", CART), ("test/cart.test.ts", CART_TEST)],
            "total",
        )
        .stage(vec![delete("test/cart.test.ts")]);

        assert!(fixture.selected().is_empty(), "{:?}", fixture.selected());
    }

    #[test]
    fn the_inline_tests_of_a_rust_function_the_transaction_changes_are_selected() {
        let lib = "pub fn double(n: i32) -> i32 {\n    n * 2\n}\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n\n    #[test]\n    fn doubles() {\n        assert_eq!(double(2), 4);\n    }\n}\n";
        let fixture = Fixture::new(&[("src/lib.rs", lib)], FacetConfig::default())
            .stage(vec![replace("src/lib.rs", "n * 2", "n + n")]);

        assert_eq!(fixture.selected(), ["src/lib.rs"]);
    }

    #[test]
    fn a_packages_preload_files_are_read_from_its_bun_test_scripts() {
        let packages = BunPackages::from_manifests([
            (
                "package.json",
                r#"{ "scripts": { "test": "turbo run test" } }"#,
            ),
            (
                "packages/ui/package.json",
                r#"{ "scripts": { "test": "bun test --preload ./test/setup.ts --coverage" } }"#,
            ),
            (
                "extensions/auth/package.json",
                r#"{ "scripts": {
                    "test": "bun run test:unit && bun run test:ui",
                    "test:unit": "bun test ./test/unit",
                    "test:ui": "bun test --preload=./test/support/dom.ts ./test/ui",
                    "lint": "biome check --preload ./not-a-test-flag.ts"
                } }"#,
            ),
            ("packages/plain/package.json", r#"{ "name": "plain" }"#),
            ("packages/broken/package.json", "{ not json"),
        ]);

        let package_of = |file: &str| {
            let (dir, preloads) = packages.package_of(file);
            (dir.to_owned(), preloads.to_vec())
        };
        assert_eq!(
            package_of("packages/ui/src/a.test.tsx"),
            ("packages/ui".to_owned(), vec!["./test/setup.ts".to_owned()])
        );
        assert_eq!(
            package_of("extensions/auth/test/ui/b.test.tsx"),
            (
                "extensions/auth".to_owned(),
                vec!["./test/support/dom.ts".to_owned()]
            )
        );
        assert_eq!(
            package_of("packages/plain/src/c.test.ts"),
            ("packages/plain".to_owned(), Vec::new())
        );
        assert_eq!(
            package_of("packages/broken/src/d.test.ts"),
            ("packages/broken".to_owned(), Vec::new())
        );
        // A file outside every package belongs to the root one.
        assert_eq!(package_of("scripts/e.test.ts"), (String::new(), Vec::new()));
    }

    #[test]
    fn typescript_tests_run_from_their_own_package_with_its_preload_files() {
        let packages = BunPackages::from_manifests([
            ("package.json", "{}"),
            (
                "packages/ui/package.json",
                r#"{ "scripts": { "test": "bun test --preload ./test/setup.ts --coverage" } }"#,
            ),
            (
                "packages/core/package.json",
                r#"{ "scripts": { "test": "bun test ./src" } }"#,
            ),
        ]);
        let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");

        let (runs, not_run) = super::plan_runs(
            &files(&[
                "packages/core/src/a.test.ts",
                "packages/ui/src/b.test.tsx",
                "packages/ui/src/c.test.tsx",
                "scripts/d.test.ts",
            ]),
            &policy,
            &packages,
            &CargoPackages::default(),
        );

        let planned: Vec<(&str, Vec<&str>)> = runs
            .iter()
            .map(|run| {
                (
                    run.dir.as_str(),
                    run.args.iter().map(String::as_str).collect(),
                )
            })
            .collect();
        assert_eq!(
            planned,
            [
                ("", vec!["test", "scripts/d.test.ts"]),
                ("packages/core", vec!["test", "src/a.test.ts"]),
                (
                    "packages/ui",
                    vec![
                        "test",
                        "--preload",
                        "./test/setup.ts",
                        "src/b.test.tsx",
                        "src/c.test.tsx"
                    ]
                ),
            ]
        );
        // What a run covers is still named from the repository root.
        assert_eq!(
            runs[2].files,
            ["packages/ui/src/b.test.tsx", "packages/ui/src/c.test.tsx"]
        );
        assert!(not_run.is_empty(), "{not_run:?}");
    }

    /// The runs planned for `test_files` in a project that names no QA scripts.
    fn plan_runs(test_files: &BTreeSet<String>) -> (Vec<PlannedRun>, Vec<String>) {
        plan_runs_with_scripts(test_files, &[])
    }

    /// The runs planned for `test_files` in a project whose `verify.qa_scripts` holds `globs`.
    fn plan_runs_with_scripts(
        test_files: &BTreeSet<String>,
        globs: &[&str],
    ) -> (Vec<PlannedRun>, Vec<String>) {
        let mut config = FacetConfig::default();
        config.verify.qa_scripts = globs.iter().map(|glob| (*glob).to_owned()).collect();
        let policy = PolicyEngine::new(config).expect("policy");
        super::plan_runs(
            test_files,
            &policy,
            &BunPackages::default(),
            &CargoPackages::default(),
        )
    }

    fn files(paths: &[&str]) -> BTreeSet<String> {
        paths.iter().map(|path| (*path).to_owned()).collect()
    }

    /// Each planned run as `(runner, program, args)`.
    fn invocations(runs: &[PlannedRun]) -> Vec<(&str, &str, Vec<&str>)> {
        runs.iter()
            .map(|run| {
                let args = run.args.iter().map(String::as_str).collect();
                (run.runner, run.program, args)
            })
            .collect()
    }

    /// Each planned run as `(dir, args, filters)`.
    fn placed(runs: &[PlannedRun]) -> Vec<(&str, Vec<&str>, Vec<&str>)> {
        runs.iter()
            .map(|run| {
                (
                    run.dir.as_str(),
                    run.args.iter().map(String::as_str).collect(),
                    run.filters.iter().map(String::as_str).collect(),
                )
            })
            .collect()
    }

    /// The runs planned for the Rust `test_files` of a project that holds `project_files`.
    fn plan_rust_runs(project_files: &[&str], test_files: &[&str]) -> Vec<PlannedRun> {
        let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
        let crates = CargoPackages::from_files(project_files.iter().copied());
        let (runs, not_run) = super::plan_runs(
            &files(test_files),
            &policy,
            &BunPackages::default(),
            &crates,
        );
        assert!(not_run.is_empty(), "{not_run:?}");
        runs
    }

    /// A workspace with a library crate and a program crate.
    const WORKSPACE: &[&str] = &[
        "Cargo.toml",
        "crates/core/Cargo.toml",
        "crates/core/src/lib.rs",
        "crates/core/src/parse.rs",
        "crates/core/src/net/mod.rs",
        "crates/core/src/net/http.rs",
        "crates/core/tests/api.rs",
        "crates/core/tests/cli.rs",
        "crates/core/tests/common/mod.rs",
        "crates/tool/Cargo.toml",
        "crates/tool/src/main.rs",
        "crates/tool/src/args.rs",
    ];

    #[test]
    fn rust_tests_run_from_their_own_package_and_only_the_targets_that_hold_them() {
        let runs = plan_rust_runs(
            WORKSPACE,
            &[
                "crates/core/src/parse.rs",
                "crates/core/tests/api.rs",
                "crates/core/tests/cli.rs",
                "crates/tool/src/args.rs",
            ],
        );

        assert_eq!(
            placed(&runs),
            [
                (
                    "crates/core",
                    vec!["test", "--offline", "--lib"],
                    vec!["parse::"]
                ),
                (
                    "crates/core",
                    vec!["test", "--offline", "--test", "api", "--test", "cli"],
                    vec![]
                ),
                (
                    "crates/tool",
                    vec!["test", "--offline", "--bins"],
                    vec!["args::"]
                ),
            ]
        );
        assert_eq!(runs[0].runner, "cargo-test");
        assert_eq!(runs[0].program, "cargo");
        assert_eq!(
            runs[1].files,
            ["crates/core/tests/api.rs", "crates/core/tests/cli.rs"]
        );
    }

    #[test]
    fn unit_tests_are_narrowed_to_the_modules_of_the_linked_files() {
        let runs = plan_rust_runs(
            WORKSPACE,
            &[
                "crates/core/src/net/http.rs",
                "crates/core/src/net/mod.rs",
                "crates/core/src/parse.rs",
            ],
        );

        assert_eq!(
            placed(&runs),
            [(
                "crates/core",
                vec!["test", "--offline", "--lib"],
                vec!["net::http::", "net::", "parse::"]
            )]
        );
    }

    #[test]
    fn unit_tests_of_a_crate_root_are_not_narrowed() {
        // Tests in `lib.rs` have no module of their own to select them by.
        let runs = plan_rust_runs(
            WORKSPACE,
            &["crates/core/src/lib.rs", "crates/core/src/parse.rs"],
        );

        assert_eq!(
            placed(&runs),
            [("crates/core", vec!["test", "--offline", "--lib"], vec![])]
        );
    }

    #[test]
    fn a_rust_file_that_is_no_target_of_its_own_runs_its_whole_package() {
        // `tests/common/mod.rs` is shared by integration tests; which ones, its path does not say.
        let runs = plan_rust_runs(
            WORKSPACE,
            &[
                "crates/core/src/parse.rs",
                "crates/core/tests/common/mod.rs",
            ],
        );

        assert_eq!(
            placed(&runs),
            [("crates/core", vec!["test", "--offline"], vec![])]
        );
        assert_eq!(
            runs[0].files,
            [
                "crates/core/src/parse.rs",
                "crates/core/tests/common/mod.rs"
            ]
        );
    }

    #[test]
    fn only_a_file_named_cargo_toml_makes_its_directory_a_package() {
        // `vendor/notCargo.toml` ends like a manifest and is not one.
        let runs = plan_rust_runs(
            &["Cargo.toml", "src/lib.rs", "vendor/notCargo.toml"],
            &["vendor/not/tests/api.rs"],
        );

        assert_eq!(placed(&runs), [("", vec!["test", "--offline"], vec![])]);
    }

    #[test]
    fn a_cargo_run_builds_what_it_selected_before_it_runs_it() {
        let runs = plan_rust_runs(WORKSPACE, &["crates/core/tests/api.rs"]);

        assert_eq!(
            runs[0].build,
            ["test", "--no-run", "--offline", "--test", "api"]
        );
    }

    #[test]
    fn a_build_step_is_not_held_to_the_test_timeout() {
        if Command::new("bun").arg("--version").output().is_err() {
            eprintln!("skipped: `bun` is not installed");
            return;
        }
        // bun stands in for a compiler: the build takes longer than the tests are allowed.
        let dir = tempfile::tempdir().expect("tempdir");
        let run = PlannedRun {
            runner: "bun-test",
            program: "bun",
            dir: String::new(),
            args: vec!["-e".to_owned(), "0".to_owned()],
            files: vec!["a.test.ts".to_owned()],
            build: vec!["-e".to_owned(), "await Bun.sleep(2500)".to_owned()],
            filters: Vec::new(),
        };

        let outcome = run.execute(dir.path(), 2000, None);

        assert!(!outcome.timed_out, "{outcome:?}");
        assert_eq!(outcome.passed, 1, "{outcome:?}");
    }

    #[test]
    fn a_build_that_fails_is_reported_and_its_tests_are_not_run() {
        if Command::new("bun").arg("--version").output().is_err() {
            eprintln!("skipped: `bun` is not installed");
            return;
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let run = PlannedRun {
            runner: "bun-test",
            program: "bun",
            dir: String::new(),
            args: vec![
                "-e".to_owned(),
                "require('fs').writeFileSync('ran.txt', '')".to_owned(),
            ],
            files: vec!["a.test.ts".to_owned()],
            build: vec![
                "-e".to_owned(),
                "console.error('error[E0425]: cannot find value `total`'); process.exit(1)"
                    .to_owned(),
            ],
            filters: Vec::new(),
        };

        let outcome = run.execute(dir.path(), 0, None);

        assert_eq!(outcome.passed, 0, "{outcome:?}");
        assert!(
            outcome.failures[0]
                .error
                .contains("cannot find value `total`"),
            "{outcome:?}"
        );
        assert!(!dir.path().join("ran.txt").exists(), "the tests ran");
    }

    #[test]
    fn each_failed_rust_test_is_reported_with_where_and_why_it_panicked() {
        let output = "
    running 2 tests
    test pricing::tests::free_is_free ... ok
    test pricing::tests::price_doubles ... FAILED

    failures:

    ---- pricing::tests::price_doubles stdout ----

    thread 'pricing::tests::price_doubles' (4242) panicked at src/pricing.rs:11:9:
    assertion `left == right` failed
      left: 6
     right: 4
    note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace


    failures:
        pricing::tests::price_doubles

    test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s

    error: test failed, to rerun pass `--lib`
    ";

        let failures = condense_test_failures(output, "src/pricing.rs");

        assert_eq!(failures.len(), 1, "{failures:?}");
        assert_eq!(failures[0].test_name, "pricing::tests::price_doubles");
        assert_eq!(failures[0].offset_line, 11);
        assert_eq!(
            failures[0].error,
            "src/pricing.rs:11: assertion `left == right` failed; left: 6; right: 4"
        );
    }

    #[test]
    fn a_rust_run_that_selected_no_test_is_told_from_one_that_ran_some() {
        assert!(ran_no_tests(
            "running 0 tests\n\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 4 filtered out\n"
        ));
        assert!(ran_no_tests(""));
        assert!(!ran_no_tests(
            "running 0 tests\n\nrunning 3 tests\ntest a ... ok\n"
        ));
        assert!(!ran_no_tests("running 1 test\ntest a ... ok\n"));
    }

    #[test]
    fn every_typescript_and_javascript_extension_is_run_by_bun() {
        let (runs, not_run) = plan_runs(&files(&[
            "test/a.test.tsx",
            "test/b.spec.mts",
            "test/c.test.jsx",
            "test/d.test.cjs",
        ]));

        assert_eq!(
            invocations(&runs),
            [(
                "bun-test",
                "bun",
                vec![
                    "test",
                    "test/a.test.tsx",
                    "test/b.spec.mts",
                    "test/c.test.jsx",
                    "test/d.test.cjs"
                ]
            )]
        );
        assert!(not_run.is_empty(), "{not_run:?}");
    }

    #[test]
    fn each_language_gets_its_own_runner_and_only_its_own_files() {
        let (runs, not_run) = plan_runs(&files(&[
            "src/lib.rs",
            "test/cart.test.ts",
            "tests/doubling.rs",
            "tests/test_pricing.py",
        ]));

        assert_eq!(
            invocations(&runs),
            [
                ("bun-test", "bun", vec!["test", "test/cart.test.ts"]),
                ("pytest", "pytest", vec!["-q", "tests/test_pricing.py"]),
                ("cargo-test", "cargo", vec!["test", "--offline"]),
            ]
        );
        assert_eq!(runs[2].files, ["src/lib.rs", "tests/doubling.rs"]);
        assert!(not_run.is_empty(), "{not_run:?}");
    }

    #[test]
    fn a_file_named_like_a_check_script_goes_to_the_test_runner_unless_the_project_names_it() {
        let (runs, _) = plan_runs(&files(&["qa/check-a-spatial.ts", "test/cart.test.ts"]));

        assert_eq!(
            invocations(&runs),
            [(
                "bun-test",
                "bun",
                vec!["test", "qa/check-a-spatial.ts", "test/cart.test.ts"]
            )]
        );
    }

    #[test]
    fn every_qa_script_is_run_as_a_program_of_its_own() {
        let (runs, _) = plan_runs_with_scripts(
            &files(&[
                "qa/check-a-spatial.ts",
                "qa/check-b-spatial.ts",
                "qa/check_c_quality.py",
                "test/cart.test.ts",
            ]),
            &["qa/check*"],
        );

        assert_eq!(
            invocations(&runs),
            [
                ("bun-test", "bun", vec!["test", "test/cart.test.ts"]),
                ("bun-qa", "bun", vec!["run", "qa/check-a-spatial.ts"]),
                ("bun-qa", "bun", vec!["run", "qa/check-b-spatial.ts"]),
                ("python-qa", "python", vec!["qa/check_c_quality.py"]),
            ]
        );
    }

    #[test]
    fn a_test_file_no_runner_covers_is_set_aside_instead_of_handed_to_another_runner() {
        let (runs, not_run) = plan_runs(&files(&["pkg/billing_test.go", "test/cart.test.ts"]));

        assert_eq!(
            invocations(&runs),
            [("bun-test", "bun", vec!["test", "test/cart.test.ts"])]
        );
        assert_eq!(not_run, ["pkg/billing_test.go"]);
    }

    #[test]
    fn a_transaction_whose_only_tests_have_no_runner_says_so() {
        let fixture = Fixture::new(
            &[("pkg/billing.go", "package pkg\n\nfunc Charge() int {\n\treturn 1\n}\n")],
            FacetConfig::default(),
        )
        .stage(vec![create(
            "pkg/billing_test.go",
            "package pkg\n\nimport \"testing\"\n\nfunc TestCharge(t *testing.T) {\n\tif Charge() != 1 {\n\t\tt.Fatal(\"wrong\")\n\t}\n}\n",
        )]);

        let run = run_scoped_tests(fixture.repo.path(), &fixture.ctx(), None);

        assert_eq!(run.status, TestRunStatus::NoRunner);
        assert_eq!(run.not_run, ["pkg/billing_test.go"]);
        assert_eq!((run.passed, run.failed), (0, 0));
    }

    fn outcome(
        runner: &'static str,
        passed: usize,
        error: Option<&str>,
        timed_out: bool,
    ) -> RunOutcome {
        RunOutcome {
            runner,
            passed,
            failures: error
                .map(|error| TestFailureItem {
                    anchor_id: None,
                    test_name: "test/file".to_owned(),
                    offset_line: 0,
                    expected: None,
                    received: None,
                    error: error.to_owned(),
                    origin_anchor: None,
                })
                .into_iter()
                .collect(),
            timed_out,
        }
    }

    #[test]
    fn runs_that_all_pass_add_up_under_both_runner_names() {
        let outcomes = [
            outcome("bun-test", 2, None, false),
            outcome("cargo-test", 1, None, false),
        ];

        let run = summarize("tx", &outcomes, Vec::new(), 7);

        assert_eq!(run.status, TestRunStatus::TestPassed);
        assert_eq!(run.runner, "bun-test + cargo-test");
        assert_eq!((run.passed, run.failed), (3, 0));
    }

    #[test]
    fn one_failing_runner_fails_the_run_and_keeps_what_the_others_passed() {
        let outcomes = [
            outcome("bun-test", 2, None, false),
            outcome("pytest", 0, Some("AssertionError"), false),
        ];

        let run = summarize("tx", &outcomes, Vec::new(), 7);

        assert_eq!(run.status, TestRunStatus::TestFailed);
        assert_eq!((run.passed, run.failed), (2, 1));
        assert_eq!(run.failures[0].error, "AssertionError");
    }

    #[test]
    fn a_runner_that_did_not_finish_is_a_timeout_unless_another_one_failed() {
        let slow = outcome("pytest", 0, Some("did not finish"), true);
        let passing = outcome("bun-test", 2, None, false);
        let failing = outcome("bun-test", 0, Some("AssertionError"), false);

        let only_slow = summarize("tx", &[passing, slow.clone()], Vec::new(), 7);
        let slow_and_failing = summarize("tx", &[failing, slow], Vec::new(), 7);

        assert_eq!(only_slow.status, TestRunStatus::RunnerTimeout);
        assert_eq!((only_slow.passed, only_slow.failed), (2, 1));
        assert_eq!(slow_and_failing.status, TestRunStatus::TestFailed);
        assert_eq!(slow_and_failing.failed, 2);
    }

    #[test]
    fn a_runner_used_for_several_scripts_is_named_once() {
        let outcomes = [
            outcome("bun-qa", 1, None, false),
            outcome("bun-test", 1, None, false),
            outcome("bun-qa", 1, None, false),
        ];

        assert_eq!(
            summarize("tx", &outcomes, Vec::new(), 7).runner,
            "bun-qa + bun-test"
        );
    }

    #[test]
    fn a_file_the_transaction_deleted_is_absent_from_the_test_workspace() {
        let workspace = Materialized::new(
            &[
                ("src/kept.ts", "export const kept = 1\n"),
                ("src/gone.ts", "export const gone = 1\n"),
                ("notes.txt", "not indexed\n"),
            ],
            FacetConfig::default(),
            vec![delete("src/gone.ts"), delete("notes.txt")],
        );

        assert_eq!(workspace.read("src/kept.ts"), "export const kept = 1\n");
        assert!(!workspace.has("src/gone.ts"), "an indexed file was deleted");
        assert!(!workspace.has("notes.txt"), "an unindexed file was deleted");
    }

    #[test]
    fn a_file_moved_into_a_directory_leaves_nothing_at_its_old_path() {
        let workspace = Materialized::new(
            &[("src/pricing.ts", "export const price = 2\n")],
            FacetConfig::default(),
            vec![FileOp::Rename {
                from: "src/pricing.ts".to_owned(),
                to: "src/pricing/index.ts".to_owned(),
            }],
        );

        assert_eq!(
            workspace.read("src/pricing/index.ts"),
            "export const price = 2\n"
        );
        assert!(!workspace.has("src/pricing.ts"));
    }

    #[test]
    fn a_root_manifest_the_transaction_deleted_is_not_copied_back() {
        // Too large for the index by this limit, so only the manifest copy could bring it in.
        let mut config = FacetConfig::default();
        config.workspace.max_json_bytes = 8;

        let workspace = Materialized::new(
            &[
                ("package.json", PACKAGE_JSON),
                ("src/kept.ts", "export const kept = 1\n"),
            ],
            config,
            vec![delete("package.json")],
        );

        assert!(!workspace.has("package.json"));
    }

    #[test]
    fn a_root_manifest_the_index_does_not_hold_is_still_copied() {
        let mut config = FacetConfig::default();
        config.workspace.max_json_bytes = 8;

        let workspace = Materialized::new(
            &[
                ("package.json", PACKAGE_JSON),
                ("src/kept.ts", "export const kept = 1\n"),
                ("src/gone.ts", "export const gone = 1\n"),
            ],
            config,
            vec![delete("src/gone.ts")],
        );

        assert_eq!(workspace.read("package.json"), PACKAGE_JSON);
    }

    #[test]
    fn a_package_the_transaction_changes_is_found_by_name_as_it_is_staged() {
        let workspace = Materialized::new(
            &[
                (
                    "package.json",
                    "{ \"name\": \"shop\", \"private\": true }\n",
                ),
                (
                    "packages/money/package.json",
                    "{ \"name\": \"@shop/money\" }\n",
                ),
                ("packages/money/src/index.ts", "export const CENTS = 100\n"),
                (
                    "packages/cart/package.json",
                    "{ \"name\": \"@shop/cart\" }\n",
                ),
                ("packages/cart/src/index.ts", "export const LIMIT = 10\n"),
                (
                    "packages/evil/package.json",
                    "{ \"name\": \"../../escaped\" }\n",
                ),
                ("packages/evil/src/index.ts", "export const EVIL = 0\n"),
            ],
            FacetConfig::default(),
            vec![
                write("packages/money/src/index.ts", "export const CENTS = 1000\n"),
                write("packages/evil/src/index.ts", "export const EVIL = 1\n"),
            ],
        );

        // A test of another package imports `@shop/money` and finds it through `node_modules`:
        // there it is the copy that holds the staged edit, not the installed one.
        assert_eq!(
            workspace.read("node_modules/@shop/money/src/index.ts"),
            "export const CENTS = 1000\n"
        );
        // A package the transaction leaves alone is found as it is installed.
        assert!(!workspace.has("node_modules/@shop/cart"));
        // A name that is no package name makes no link, least of all outside the workspace.
        assert!(!workspace.has("node_modules/../../escaped"));
        assert!(!workspace.has("../escaped"));
    }

    /// A command that keeps running for several seconds on every platform.
    fn slow_command() -> Command {
        if cfg!(windows) {
            let mut cmd = Command::new("ping");
            cmd.args(["-n", "8", "127.0.0.1"]);
            cmd
        } else {
            let mut cmd = Command::new("sleep");
            cmd.arg("8");
            cmd
        }
    }

    #[test]
    fn a_runner_that_outlives_its_timeout_is_killed_and_reported() {
        let started = Instant::now();
        let outcome = run_with_timeout(slow_command(), Duration::from_millis(300));

        assert!(matches!(outcome, Err(RunFailure::TimedOut)), "{outcome:?}");
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "the caller must get control back near the timeout, took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn a_runner_is_stopped_when_the_call_it_runs_for_is_cancelled() {
        let flag = Arc::new(AtomicBool::new(false));
        let raise = Arc::clone(&flag);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            raise.store(true, Ordering::Relaxed);
        });
        let _scope = CancelScope::enter(Some(flag));
        let started = Instant::now();

        let outcome = run_with_timeout(slow_command(), Duration::from_secs(30));

        assert!(matches!(outcome, Err(RunFailure::Cancelled)), "{outcome:?}");
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "the runner must stop near the cancellation, took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn a_cancellation_does_not_outlive_the_call_it_was_for() {
        let flag = Arc::new(AtomicBool::new(true));
        drop(CancelScope::enter(Some(flag)));
        let mut cmd = Command::new(env!("CARGO"));
        cmd.arg("--version");

        let outcome = run_with_timeout(cmd, Duration::from_secs(30));

        assert!(outcome.is_ok(), "{outcome:?}");
    }

    #[test]
    fn a_runner_that_finishes_in_time_returns_its_output() {
        let mut cmd = Command::new(env!("CARGO"));
        cmd.arg("--version");

        let output = run_with_timeout(cmd, Duration::from_secs(30)).expect("cargo --version");

        assert!(output.status.success());
        assert!(String::from_utf8_lossy(&output.stdout).contains("cargo"));
    }
}
