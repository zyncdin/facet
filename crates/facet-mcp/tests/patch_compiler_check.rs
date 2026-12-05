//! `facet_patch` with `compiler_check`: the one-call edit runs the real compiler on the staged
//! result, commits only what it accepts, and always says whether the compiler actually ran.

use facet_mcp::FacetMcpHandler;
use facet_mvcc::MvccCoordinator;
use facet_policy::{FacetConfig, PolicyEngine};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

const CRATE_MANIFEST: &str = r#"[package]
name = "shadow_demo"
version = "0.1.0"
edition = "2021"
"#;

const STATUS_LIB: &str = r#"pub enum InvoiceStatus {
    Draft,
    Paid,
}

pub fn format_status(s: InvoiceStatus) -> &'static str {
    match s {
        InvoiceStatus::Draft => "draft",
        InvoiceStatus::Paid => "paid",
    }
}
"#;

/// Adds a variant to `InvoiceStatus` without touching the `match` that must cover it.
fn add_disputed_variant(compiler_check: bool) -> Value {
    json!({
        "target": "InvoiceStatus",
        "replace": [{ "old": "    Paid,", "new": "    Paid,\n    Disputed," }],
        "compiler_check": compiler_check
    })
}

/// A repository on disk, served by the same handler the daemon uses.
struct Repo {
    handler: FacetMcpHandler,
    coord: Arc<Mutex<MvccCoordinator>>,
    root: PathBuf,
    /// Where the compiler check keeps its copy of the sources and its build output.
    shadow: PathBuf,
    _dir: tempfile::TempDir,
    _shadow_dir: tempfile::TempDir,
}

impl Repo {
    fn new(files: &[(&str, &str)]) -> Self {
        Self::open(files, None, false)
    }

    fn with_shadow_dir(files: &[(&str, &str)], shadow_dir: &str) -> Self {
        Self::open(files, Some(shadow_dir), false)
    }

    /// A git repository, so that its `.gitignore` rules take effect.
    fn in_git(files: &[(&str, &str)]) -> Self {
        Self::open(files, None, true)
    }

    /// Opens a repository holding `files`. The compiler check works in `shadow_dir`, taken
    /// from the repository root when relative, or in a directory of its own outside it.
    fn open(files: &[(&str, &str)], shadow_dir: Option<&str>, git: bool) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let outside = tempfile::tempdir().expect("shadow tempdir");
        let root = dir.path().to_path_buf();
        for (rel, content) in files {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            std::fs::write(&path, content).expect("write fixture");
        }
        if git {
            let init = std::process::Command::new("git")
                .args(["init", "--quiet"])
                .current_dir(&root)
                .output()
                .expect("run git");
            assert!(init.status.success(), "git init failed: {init:?}");
        }
        let shadow = match shadow_dir {
            Some(inside) => root.join(inside),
            None => outside.path().to_path_buf(),
        };
        let mut config = FacetConfig::default();
        config.verify.shadow_dir = Some(match shadow_dir {
            Some(inside) => inside.to_owned(),
            None => shadow.to_string_lossy().into_owned(),
        });
        let policy = PolicyEngine::new(config).expect("policy");
        let coord = MvccCoordinator::open_repo(root.clone(), policy).expect("open repo");
        let coord = Arc::new(Mutex::new(coord));
        Self {
            handler: FacetMcpHandler::new(root.clone(), Arc::clone(&coord)),
            coord,
            root,
            shadow,
            _dir: dir,
            _shadow_dir: outside,
        }
    }

    fn single_crate() -> Self {
        Self::new(&[("Cargo.toml", CRATE_MANIFEST), ("src/lib.rs", STATUS_LIB)])
    }

    fn rpc(&self, method: &str, params: Value) -> Value {
        self.handler
            .handle_rpc(&json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params }))
            .expect("rpc response")
    }

    fn call(&self, tool: &str, arguments: Value) -> Value {
        let resp = self.rpc(
            "tools/call",
            json!({ "name": tool, "arguments": arguments }),
        );
        assert!(resp.get("error").is_none(), "`{tool}` failed: {resp}");
        resp["result"]["structuredContent"].clone()
    }

    fn on_disk(&self, rel: &str) -> String {
        std::fs::read_to_string(self.root.join(rel)).expect("read file")
    }
}

#[test]
fn facet_patch_advertises_the_compiler_check() {
    let repo = Repo::single_crate();
    let listed = repo.rpc("tools/list", json!({}));
    let tools = listed["result"]["tools"].as_array().expect("tools");
    let patch = tools
        .iter()
        .find(|tool| tool["name"] == "facet_patch")
        .expect("facet_patch");
    assert_eq!(
        patch["inputSchema"]["properties"]["compiler_check"]["type"], "boolean",
        "{patch}"
    );
}

#[test]
fn without_the_compiler_check_an_edit_only_the_compiler_can_fault_is_committed() {
    let repo = Repo::single_crate();
    let resp = repo.call("facet_patch", add_disputed_variant(false));
    assert_eq!(resp["status"], "COMMITTED", "{resp}");
    assert!(resp.get("compiler_check").is_none(), "{resp}");
    assert!(repo.on_disk("src/lib.rs").contains("Disputed"));
}

#[test]
fn an_edit_the_compiler_rejects_is_not_committed() {
    let repo = Repo::single_crate();
    let resp = repo.call("facet_patch", add_disputed_variant(true));

    assert_eq!(resp["status"], "EXPANSION_REQUIRED", "{resp}");
    assert_eq!(
        resp["auto_expanded_anchors"][0]["anchor"], "rs:src/lib.rs#format_status",
        "{resp}"
    );
    assert_eq!(resp["compiler_check"]["outcome"], "failed", "{resp}");
    assert_eq!(resp["compiler_check"]["compiler"], "cargo check", "{resp}");
    assert!(!repo.on_disk("src/lib.rs").contains("Disputed"));
}

#[test]
fn the_code_the_compiler_names_can_be_fixed_and_compiled_again_in_the_same_transaction() {
    let repo = Repo::single_crate();
    let rejected = repo.call("facet_patch", add_disputed_variant(true));
    assert_eq!(rejected["status"], "EXPANSION_REQUIRED", "{rejected}");
    let next_step = rejected["next_step"].as_str().unwrap_or("");
    assert!(next_step.contains("compiler_check: true"), "{rejected}");

    let fixed = repo.call(
        "facet_stage",
        json!({
            "tx_id": rejected["tx_id"],
            "patches": [{
                "id": rejected["auto_expanded_anchors"][0]["id"],
                "replace": [{
                    "old": "        InvoiceStatus::Paid => \"paid\",",
                    "new": "        InvoiceStatus::Paid => \"paid\",\n        InvoiceStatus::Disputed => \"disputed\","
                }]
            }],
            "compiler_check": true,
            "auto_commit": true
        }),
    );

    assert_eq!(fixed["status"], "COMMITTED", "{fixed}");
    assert_eq!(fixed["compiler_check"]["outcome"], "passed", "{fixed}");
    let lib = repo.on_disk("src/lib.rs");
    assert!(lib.contains("    Disputed,"), "{lib}");
    assert!(
        lib.contains("InvoiceStatus::Disputed => \"disputed\""),
        "{lib}"
    );
}

#[test]
fn a_file_edit_can_ask_for_the_compiler_check_too() {
    let repo = Repo::single_crate();
    let broken = STATUS_LIB.replace("    Paid,\n}", "    Paid,\n    Disputed,\n}");

    let resp = repo.call(
        "facet_edit",
        json!({
            "file_ops": [{ "op": "write", "path": "src/lib.rs", "content": broken }],
            "compiler_check": true
        }),
    );

    assert_ne!(resp["status"], "COMMITTED", "{resp}");
    assert_eq!(resp["compiler_check"]["outcome"], "failed", "{resp}");
    assert_eq!(repo.on_disk("src/lib.rs"), STATUS_LIB);
}

#[test]
fn an_edit_the_compiler_accepts_is_committed_and_says_the_compiler_ran() {
    let repo = Repo::single_crate();
    let resp = repo.call(
        "facet_patch",
        json!({
            "target": "format_status",
            "replace": [{ "old": "\"draft\"", "new": "\"DRAFT\"" }],
            "compiler_check": true
        }),
    );

    assert_eq!(resp["status"], "COMMITTED", "{resp}");
    assert_eq!(resp["compiler_check"]["outcome"], "passed", "{resp}");
    assert_eq!(resp["compiler_check"]["compiler"], "cargo check", "{resp}");
    assert!(repo.on_disk("src/lib.rs").contains("\"DRAFT\""));
}

#[test]
fn the_compiler_check_shows_in_the_events_as_it_starts_and_as_it_ends() {
    let repo = Repo::single_crate();
    let accepted = repo.call(
        "facet_patch",
        json!({
            "target": "format_status",
            "replace": [{ "old": "\"draft\"", "new": "\"DRAFT\"" }],
            "compiler_check": true
        }),
    );
    assert_eq!(accepted["status"], "COMMITTED", "{accepted}");
    let rejected = repo.call("facet_patch", add_disputed_variant(true));
    assert_eq!(
        rejected["compiler_check"]["outcome"], "failed",
        "{rejected}"
    );

    let coord = repo.coord.lock().expect("lock");
    // What happened in a transaction, in order, with how each check ended.
    let story = |tx: &Value| -> Vec<String> {
        let tx = tx.as_str().expect("tx_id");
        let events = coord.events().iter().filter(|event| event.tx_id == tx);
        events
            .map(|event| match event.check.and_then(|check| check.outcome) {
                Some(outcome) => format!("{:?} {outcome:?}", event.kind),
                None => format!("{:?}", event.kind),
            })
            .collect()
    };
    assert_eq!(
        story(&accepted["tx_id"]),
        [
            "TxMounted",
            "TxStaged",
            "CheckStarted",
            "CheckFinished Passed",
            "TxCommitted"
        ]
    );
    assert_eq!(
        story(&rejected["tx_id"])[..4],
        [
            "TxMounted",
            "TxStaged",
            "CheckStarted",
            "CheckFinished Failed"
        ]
    );
}

#[test]
fn the_compiler_check_covers_every_crate_of_a_workspace() {
    let repo = Repo::new(&[
        (
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/core\", \"crates/app\"]\nresolver = \"2\"\n",
        ),
        (
            "crates/core/Cargo.toml",
            "[package]\nname = \"demo_core\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        (
            "crates/core/src/lib.rs",
            "pub enum InvoiceStatus {\n    Draft,\n    Paid,\n}\n",
        ),
        (
            "crates/app/Cargo.toml",
            concat!(
                "[package]\nname = \"demo_app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n",
                "[dependencies]\ndemo_core = { path = \"../core\" }\n",
            ),
        ),
        (
            "crates/app/src/lib.rs",
            concat!(
                "use demo_core::InvoiceStatus;\n\n",
                "pub fn describe(s: InvoiceStatus) -> &'static str {\n",
                "    match s {\n",
                "        InvoiceStatus::Draft => \"draft\",\n",
                "        InvoiceStatus::Paid => \"paid\",\n",
                "    }\n",
                "}\n",
            ),
        ),
    ]);

    let resp = repo.call("facet_patch", add_disputed_variant(true));

    assert_eq!(resp["status"], "EXPANSION_REQUIRED", "{resp}");
    assert_eq!(
        resp["auto_expanded_anchors"][0]["anchor"], "rs:crates/app/src/lib.rs#describe",
        "{resp}"
    );
    assert!(!repo.on_disk("crates/core/src/lib.rs").contains("Disputed"));
}

#[test]
fn a_compiler_error_outside_every_anchor_still_blocks_the_commit() {
    let repo = Repo::new(&[
        ("Cargo.toml", CRATE_MANIFEST),
        ("src/lib.rs", "mod shapes;\n\npub use shapes::area;\n"),
        (
            "src/shapes.rs",
            "pub fn area(w: u32, h: u32) -> u32 {\n    w * h\n}\n",
        ),
    ]);

    // Renaming `area` breaks the re-export in `lib.rs`, a line that belongs to no function.
    let resp = repo.call(
        "facet_patch",
        json!({
            "target": "area",
            "replace": [{ "old": "pub fn area(", "new": "pub fn surface(" }],
            "compiler_check": true
        }),
    );

    assert_ne!(resp["status"], "COMMITTED", "{resp}");
    assert_eq!(resp["compiler_check"]["outcome"], "failed", "{resp}");
    let reported = resp["diagnostics"].to_string();
    assert!(reported.contains("src/lib.rs"), "{resp}");
    assert!(repo.on_disk("src/shapes.rs").contains("pub fn area("));
}

#[test]
fn a_compiler_check_that_could_not_run_commits_nothing() {
    // The dependency is in no local registry, so `cargo check --offline` stops before compiling.
    let manifest =
        format!("{CRATE_MANIFEST}\n[dependencies]\nfacet-test-crate-that-does-not-exist = \"1\"\n");
    let repo = Repo::new(&[("Cargo.toml", &manifest), ("src/lib.rs", STATUS_LIB)]);

    let resp = repo.call(
        "facet_patch",
        json!({
            "target": "format_status",
            "replace": [{ "old": "\"draft\"", "new": "\"DRAFT\"" }],
            "compiler_check": true
        }),
    );

    assert_eq!(resp["status"], "READY_TO_COMMIT", "{resp}");
    assert_eq!(resp["compiler_check"]["outcome"], "unavailable", "{resp}");
    let detail = resp["compiler_check"]["detail"].as_str().unwrap_or("");
    assert!(
        detail.contains("facet-test-crate-that-does-not-exist"),
        "{resp}"
    );
    assert!(!repo.on_disk("src/lib.rs").contains("\"DRAFT\""));
    let next_step = resp["next_step"].as_str().unwrap_or("");
    assert!(next_step.contains("could not run"), "{resp}");

    // The caller may still decide to commit without the check.
    let committed = repo.call("facet_commit", json!({ "tx_id": resp["tx_id"] }));
    assert_eq!(committed["status"], "COMMITTED", "{committed}");
    assert!(repo.on_disk("src/lib.rs").contains("\"DRAFT\""));
}

#[test]
fn files_no_compiler_covers_are_committed_and_reported_as_unchecked() {
    let repo = Repo::new(&[(
        "tools/report.py",
        "def total(items):\n    return sum(items)\n",
    )]);

    let resp = repo.call(
        "facet_patch",
        json!({
            "target": "total",
            "replace": [{ "old": "sum(items)", "new": "sum(items, 0)" }],
            "compiler_check": true
        }),
    );

    assert_eq!(resp["status"], "COMMITTED", "{resp}");
    assert_eq!(
        resp["compiler_check"]["outcome"], "not_applicable",
        "{resp}"
    );
    assert!(repo.on_disk("tools/report.py").contains("sum(items, 0)"));
}

const AREA_LIB: &str = "pub fn area(w: u32, h: u32) -> u32 {\n    w * h\n}\n";

/// A harmless edit to `format_status`, compiled before it is committed.
fn uppercase_draft() -> Value {
    json!({
        "target": "format_status",
        "replace": [{ "old": "\"draft\"", "new": "\"DRAFT\"" }],
        "compiler_check": true
    })
}

#[test]
fn a_crate_that_embeds_a_file_the_index_skips_still_compiles() {
    let lib = format!("#![doc = include_str!(\"../README.md\")]\n\n{STATUS_LIB}");
    let repo = Repo::new(&[
        ("Cargo.toml", CRATE_MANIFEST),
        ("README.md", "# Shadow demo\n"),
        ("src/lib.rs", &lib),
    ]);

    let resp = repo.call("facet_patch", uppercase_draft());

    assert_eq!(resp["status"], "COMMITTED", "{resp}");
    assert_eq!(resp["compiler_check"]["outcome"], "passed", "{resp}");
    // Nothing had to be written off as an error that was already there.
    assert!(resp["compiler_check"].get("detail").is_none(), "{resp}");
}

#[test]
fn deleting_a_module_file_that_is_still_declared_is_caught() {
    let repo = Repo::new(&[
        ("Cargo.toml", CRATE_MANIFEST),
        (
            "src/lib.rs",
            "mod extra;\n\npub fn one() -> u32 {\n    1\n}\n",
        ),
        ("src/extra.rs", "pub fn spare() -> u32 {\n    2\n}\n"),
    ]);

    let resp = repo.call(
        "facet_edit",
        json!({
            "file_ops": [{ "op": "delete", "path": "src/extra.rs" }],
            "compiler_check": true
        }),
    );

    assert_ne!(resp["status"], "COMMITTED", "{resp}");
    assert_eq!(resp["compiler_check"]["outcome"], "failed", "{resp}");
    assert!(repo.root.join("src/extra.rs").is_file());
}

#[test]
fn the_compiler_check_leaves_the_projects_own_build_directory_alone() {
    let repo = Repo::single_crate();
    std::fs::create_dir_all(repo.root.join("target")).expect("target dir");

    let resp = repo.call("facet_patch", uppercase_draft());

    assert_eq!(resp["compiler_check"]["outcome"], "passed", "{resp}");
    let written: Vec<_> = std::fs::read_dir(repo.root.join("target"))
        .expect("read target")
        .flatten()
        .map(|entry| entry.file_name())
        .collect();
    assert!(
        written.is_empty(),
        "the check wrote into target/: {written:?}"
    );
}

#[test]
fn an_edit_the_compiler_rejected_does_not_leak_into_the_next_check() {
    let repo = Repo::single_crate();
    let rejected = repo.call("facet_patch", add_disputed_variant(true));
    assert_eq!(rejected["status"], "EXPANSION_REQUIRED", "{rejected}");
    repo.call("facet_abort", json!({ "tx_id": rejected["tx_id"] }));

    let resp = repo.call("facet_patch", uppercase_draft());

    assert_eq!(resp["status"], "COMMITTED", "{resp}");
    assert_eq!(resp["compiler_check"]["outcome"], "passed", "{resp}");
}

#[test]
fn a_file_an_abandoned_transaction_created_does_not_leak_into_the_next_check() {
    let repo = Repo::single_crate();
    let rejected = repo.call(
        "facet_edit",
        json!({
            "file_ops": [{
                "op": "create",
                "path": "src/bin/broken.rs",
                "content": "fn main() {\n    let n: u32 = \"not a number\";\n}\n"
            }],
            "compiler_check": true
        }),
    );
    assert_eq!(
        rejected["compiler_check"]["outcome"], "failed",
        "{rejected}"
    );
    repo.call("facet_abort", json!({ "tx_id": rejected["tx_id"] }));

    let resp = repo.call("facet_patch", uppercase_draft());

    assert_eq!(resp["status"], "COMMITTED", "{resp}");
    assert_eq!(resp["compiler_check"]["outcome"], "passed", "{resp}");
}

#[test]
fn a_test_that_calls_the_changed_code_is_compiled_too() {
    let repo = Repo::new(&[
        ("Cargo.toml", CRATE_MANIFEST),
        ("src/lib.rs", AREA_LIB),
        (
            "tests/area.rs",
            "#[test]\nfn area_of_a_rectangle() {\n    assert_eq!(shadow_demo::area(2, 3), 6);\n}\n",
        ),
    ]);

    let resp = repo.call(
        "facet_patch",
        json!({
            "target": "area",
            "replace": [
                { "old": "w: u32, h: u32", "new": "w: u32, h: u32, depth: u32" },
                { "old": "w * h", "new": "w * h * depth" }
            ],
            "compiler_check": true
        }),
    );

    assert_ne!(resp["status"], "COMMITTED", "{resp}");
    assert_eq!(resp["compiler_check"]["outcome"], "failed", "{resp}");
    assert!(resp.to_string().contains("tests/area.rs"), "{resp}");
    assert_eq!(repo.on_disk("src/lib.rs"), AREA_LIB);
}

#[test]
fn a_rust_project_in_a_subdirectory_is_compiled_from_its_own_manifest() {
    let repo = Repo::new(&[
        ("package.json", "{ \"name\": \"desktop-app\" }\n"),
        ("backend/Cargo.toml", CRATE_MANIFEST),
        ("backend/src/lib.rs", STATUS_LIB),
    ]);

    let resp = repo.call("facet_patch", add_disputed_variant(true));

    assert_eq!(resp["status"], "EXPANSION_REQUIRED", "{resp}");
    assert_eq!(
        resp["auto_expanded_anchors"][0]["anchor"], "rs:backend/src/lib.rs#format_status",
        "{resp}"
    );
}

#[test]
fn errors_that_were_there_before_the_edit_are_not_held_against_it() {
    let lib = format!("mod legacy;\n\n{STATUS_LIB}");
    let repo = Repo::new(&[
        ("Cargo.toml", CRATE_MANIFEST),
        ("src/lib.rs", &lib),
        (
            "src/legacy.rs",
            "pub fn count() -> u32 {\n    \"three\"\n}\n",
        ),
    ]);

    let resp = repo.call("facet_patch", uppercase_draft());

    assert_eq!(resp["status"], "COMMITTED", "{resp}");
    assert_eq!(resp["compiler_check"]["outcome"], "passed", "{resp}");
    let detail = resp["compiler_check"]["detail"].as_str().unwrap_or("");
    assert!(
        detail.contains("1 error(s) that are there without this edit"),
        "{resp}"
    );
}

#[test]
fn only_the_errors_an_edit_adds_are_reported_when_the_code_was_already_broken() {
    let lib = format!("mod legacy;\n\n{STATUS_LIB}");
    let repo = Repo::new(&[
        ("Cargo.toml", CRATE_MANIFEST),
        ("src/lib.rs", &lib),
        (
            "src/legacy.rs",
            "pub fn count() -> u32 {\n    \"three\"\n}\n",
        ),
    ]);

    let resp = repo.call("facet_patch", add_disputed_variant(true));

    assert_eq!(resp["status"], "EXPANSION_REQUIRED", "{resp}");
    assert_eq!(resp["compiler_check"]["errors"], 1, "{resp}");
    let named: Vec<&str> = resp["auto_expanded_anchors"]
        .as_array()
        .expect("expanded anchors")
        .iter()
        .filter_map(|a| a["anchor"].as_str())
        .collect();
    assert_eq!(named, ["rs:src/lib.rs#format_status"], "{resp}");
}

#[test]
fn an_error_below_an_edit_that_adds_lines_is_blamed_on_the_right_function() {
    let repo = Repo::new(&[
        ("Cargo.toml", CRATE_MANIFEST),
        (
            "src/lib.rs",
            concat!(
                "pub fn width() -> u32 {\n    4\n}\n\n",
                "pub fn first() -> u32 {\n    1\n}\n\n",
                "pub fn doubled() -> u32 {\n    width() * 2\n}\n\n",
                "pub fn last() -> u32 {\n    3\n}\n",
            ),
        ),
    ]);

    // `width` grows by four lines and now returns a `u64`, which breaks `doubled` below it.
    let resp = repo.call(
        "facet_patch",
        json!({
            "target": "width",
            "new_body": concat!(
                "pub fn width() -> u64 {\n",
                "    let a: u64 = 1;\n",
                "    let b: u64 = 1;\n",
                "    let c: u64 = 1;\n",
                "    let d: u64 = 1;\n",
                "    a + b + c + d\n",
                "}",
            ),
            "compiler_check": true
        }),
    );

    assert_eq!(resp["status"], "EXPANSION_REQUIRED", "{resp}");
    assert_eq!(
        resp["auto_expanded_anchors"][0]["anchor"], "rs:src/lib.rs#doubled",
        "{resp}"
    );
}

#[test]
fn two_checks_at_the_same_time_each_judge_their_own_edit() {
    let repo = Repo::single_crate();
    let (rejected, accepted) = std::thread::scope(|scope| {
        let breaking = scope.spawn(|| repo.call("facet_patch", add_disputed_variant(true)));
        let harmless = scope.spawn(|| {
            repo.call(
                "facet_patch",
                json!({
                    "target": "format_status",
                    "replace": [{ "old": "\"paid\"", "new": "\"PAID\"" }],
                    "compiler_check": true,
                    "auto_commit": false
                }),
            )
        });
        (
            breaking.join().expect("join"),
            harmless.join().expect("join"),
        )
    });

    assert_eq!(
        rejected["compiler_check"]["outcome"], "failed",
        "{rejected}"
    );
    assert_eq!(
        accepted["compiler_check"]["outcome"], "passed",
        "{accepted}"
    );
    assert_eq!(accepted["status"], "READY_TO_COMMIT", "{accepted}");
}

#[test]
fn the_copy_the_compiler_reads_is_kept_outside_the_repository() {
    let repo = Repo::single_crate();

    let resp = repo.call("facet_patch", uppercase_draft());

    assert_eq!(resp["compiler_check"]["outcome"], "passed", "{resp}");
    assert!(repo.shadow.join("workspace/src/lib.rs").is_file());
    assert!(!repo.root.join(".facet/shadow-check").exists());
}

#[test]
fn a_shadow_directory_inside_the_repository_is_not_copied_into_itself() {
    let repo = Repo::with_shadow_dir(
        &[("Cargo.toml", CRATE_MANIFEST), ("src/lib.rs", STATUS_LIB)],
        ".shadow",
    );

    let first = repo.call("facet_patch", uppercase_draft());
    assert_eq!(first["compiler_check"]["outcome"], "passed", "{first}");
    let second = repo.call(
        "facet_patch",
        json!({
            "target": "format_status",
            "replace": [{ "old": "\"paid\"", "new": "\"PAID\"" }],
            "compiler_check": true
        }),
    );

    assert_eq!(second["compiler_check"]["outcome"], "passed", "{second}");
    assert!(repo.shadow.join("workspace/src/lib.rs").is_file());
    assert!(!repo.shadow.join("workspace/.shadow").exists());
}

#[test]
fn cargo_configuration_the_repository_does_not_track_still_applies() {
    // The crate compiles only with the `--cfg` its untracked `.cargo/config.toml` passes.
    let lib = format!(
        "#[cfg(not(shadow_probe))]\ncompile_error!(\"the cargo configuration was not applied\");\n\n{STATUS_LIB}"
    );
    let repo = Repo::in_git(&[
        ("Cargo.toml", CRATE_MANIFEST),
        (".gitignore", "/.cargo/\n"),
        (
            ".cargo/config.toml",
            "[build]\nrustflags = [\"--cfg\", \"shadow_probe\"]\n",
        ),
        ("src/lib.rs", &lib),
    ]);

    let resp = repo.call("facet_patch", uppercase_draft());

    assert_eq!(resp["status"], "COMMITTED", "{resp}");
    assert_eq!(resp["compiler_check"]["outcome"], "passed", "{resp}");
    // Nothing had to be written off as an error that was already there.
    assert!(resp["compiler_check"].get("detail").is_none(), "{resp}");
}
