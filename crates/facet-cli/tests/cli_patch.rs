//! `facet patch` run without a daemon edits the same anchor the `facet_patch` tool would: the
//! one that contains the text, never simply the first match.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

const TOTAL_A: &str = "export function total(): number {\n  return 1;\n}\n";
const TOTAL_B: &str = "export function total(): number {\n  return 2;\n}\n";

/// A repository with two files that each define `total`.
fn repo_with_two_totals() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    fs::create_dir_all(dir.path().join("src")).expect("src dir");
    fs::write(dir.path().join("src/a.ts"), TOTAL_A).expect("write a.ts");
    fs::write(dir.path().join("src/b.ts"), TOTAL_B).expect("write b.ts");
    dir
}

fn facet(repo: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_facet"))
        .arg("--repo")
        .arg(repo)
        .args(args)
        .output()
        .expect("run facet")
}

fn read(repo: &Path, rel: &str) -> String {
    fs::read_to_string(repo.join(rel)).unwrap_or_else(|e| panic!("read {rel}: {e}"))
}

fn transcript(out: &Output) -> String {
    format!(
        "exit={:?}\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn patch_edits_the_anchor_that_contains_the_text() {
    let repo = repo_with_two_totals();

    let out = facet(
        repo.path(),
        &[
            "patch",
            "total",
            "--old",
            "return 2;",
            "--new",
            "return 22;",
        ],
    );

    assert!(out.status.success(), "{}", transcript(&out));
    assert_eq!(read(repo.path(), "src/a.ts"), TOTAL_A);
    assert!(read(repo.path(), "src/b.ts").contains("return 22;"));
}

#[test]
fn patch_refuses_an_ambiguous_target_and_names_the_candidates() {
    let repo = repo_with_two_totals();

    let out = facet(
        repo.path(),
        &["patch", "total", "--old", "return", "--new", "return 0 +"],
    );

    assert!(!out.status.success(), "{}", transcript(&out));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("ts:src/a.ts#total"), "{}", transcript(&out));
    assert!(stderr.contains("ts:src/b.ts#total"), "{}", transcript(&out));
    assert_eq!(read(repo.path(), "src/a.ts"), TOTAL_A);
    assert_eq!(read(repo.path(), "src/b.ts"), TOTAL_B);
}

#[test]
fn a_dry_run_prints_the_diff_and_writes_nothing() {
    let repo = repo_with_two_totals();

    let out = facet(
        repo.path(),
        &[
            "patch",
            "total",
            "--old",
            "return 2;",
            "--new",
            "return 22;",
            "--dry-run",
        ],
    );

    assert!(out.status.success(), "{}", transcript(&out));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("-  return 2;"), "{}", transcript(&out));
    assert!(stdout.contains("+  return 22;"), "{}", transcript(&out));
    assert_eq!(read(repo.path(), "src/b.ts"), TOTAL_B);
}

#[test]
fn patch_replaces_every_occurrence_when_told_all() {
    const TALLY: &str = "export function tally(items: number[]): number {\n  let sum = 0;\n  for (const item of items) sum = sum + item;\n  return sum;\n}\n";
    let dir = tempfile::tempdir().expect("tempdir");
    fs::create_dir_all(dir.path().join("src")).expect("src dir");
    fs::write(dir.path().join("src/tally.ts"), TALLY).expect("write tally.ts");
    let patch = |more: &[&str]| {
        let mut args = vec!["patch", "tally", "--old", "sum", "--new", "total"];
        args.extend_from_slice(more);
        facet(dir.path(), &args)
    };

    // `sum` is written four times: replacing one of them is refused.
    let once = patch(&[]);
    assert!(!once.status.success(), "{}", transcript(&once));
    assert!(
        transcript(&once).contains("matched 4 times"),
        "{}",
        transcript(&once)
    );
    assert_eq!(read(dir.path(), "src/tally.ts"), TALLY);

    let every = patch(&["--all"]);
    assert!(every.status.success(), "{}", transcript(&every));
    assert_eq!(
        read(dir.path(), "src/tally.ts"),
        TALLY.replace("sum", "total")
    );
}

const CRATE_MANIFEST: &str =
    "[package]\nname = \"shadow_demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";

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

/// A one-crate Rust project whose `match` must cover every `InvoiceStatus` variant.
struct RustCrate {
    repo: tempfile::TempDir,
    /// Where the compiler check keeps its copy of the sources and its build output.
    _shadow: tempfile::TempDir,
}

impl RustCrate {
    fn path(&self) -> &Path {
        self.repo.path()
    }
}

fn rust_crate(manifest: &str) -> RustCrate {
    let repo = tempfile::tempdir().expect("tempdir");
    let shadow = tempfile::tempdir().expect("shadow tempdir");
    fs::create_dir_all(repo.path().join("src")).expect("src dir");
    fs::write(repo.path().join("Cargo.toml"), manifest).expect("write Cargo.toml");
    fs::write(repo.path().join("src/lib.rs"), STATUS_LIB).expect("write lib.rs");
    fs::write(
        repo.path().join("facet.toml"),
        format!("[verify]\nshadow_dir = '{}'\n", shadow.path().display()),
    )
    .expect("write facet.toml");
    RustCrate {
        repo,
        _shadow: shadow,
    }
}

#[test]
fn compiler_check_refuses_an_edit_the_compiler_rejects_and_names_the_broken_code() {
    let repo = rust_crate(CRATE_MANIFEST);

    let out = facet(
        repo.path(),
        &[
            "patch",
            "InvoiceStatus",
            "--old",
            "    Paid,",
            "--new",
            "    Paid,\n    Disputed,",
            "--compiler-check",
        ],
    );

    assert!(!out.status.success(), "{}", transcript(&out));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("cargo check: failed"),
        "{}",
        transcript(&out)
    );
    assert!(
        stdout.contains("rs:src/lib.rs#format_status"),
        "{}",
        transcript(&out)
    );
    assert_eq!(read(repo.path(), "src/lib.rs"), STATUS_LIB);
}

#[test]
fn compiler_check_commits_an_edit_the_compiler_accepts() {
    let repo = rust_crate(CRATE_MANIFEST);

    let out = facet(
        repo.path(),
        &[
            "patch",
            "format_status",
            "--old",
            "\"draft\"",
            "--new",
            "\"DRAFT\"",
            "--compiler-check",
        ],
    );

    assert!(out.status.success(), "{}", transcript(&out));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("cargo check: passed"),
        "{}",
        transcript(&out)
    );
    assert!(read(repo.path(), "src/lib.rs").contains("\"DRAFT\""));
}

#[test]
fn a_compiler_check_that_could_not_run_fails_the_command_and_writes_nothing() {
    // The dependency is in no local registry, so `cargo check --offline` stops before compiling.
    let manifest =
        format!("{CRATE_MANIFEST}\n[dependencies]\nfacet-test-crate-that-does-not-exist = \"1\"\n");
    let repo = rust_crate(&manifest);

    let out = facet(
        repo.path(),
        &[
            "patch",
            "format_status",
            "--old",
            "\"draft\"",
            "--new",
            "\"DRAFT\"",
            "--compiler-check",
        ],
    );

    assert!(!out.status.success(), "{}", transcript(&out));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("cargo check: unavailable"),
        "{}",
        transcript(&out)
    );
    assert!(
        stdout.contains("nothing was committed"),
        "{}",
        transcript(&out)
    );
    assert_eq!(read(repo.path(), "src/lib.rs"), STATUS_LIB);
}
