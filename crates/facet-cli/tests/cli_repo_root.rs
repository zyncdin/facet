//! A repository path that is not a directory is a mistake in the command. Facet refuses it
//! and never creates the directory.

use std::path::Path;
use std::process::{Command, Output};

fn facet(repo: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_facet"))
        .arg("--repo")
        .arg(repo)
        .args(args)
        .output()
        .expect("run facet")
}

#[test]
fn a_repository_path_that_does_not_exist_is_refused_and_not_created() {
    let parent = tempfile::tempdir().expect("tempdir");
    let missing = parent.path().join("no-such-repo");
    let commands: [&[&str]; 4] = [
        &["query", "total"],
        &["slice", "total"],
        &["doctor"],
        &["mcp", "serve", "--stdio", "--standalone"],
    ];

    for args in commands {
        let output = facet(&missing, args);

        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !output.status.success(),
            "`facet {args:?}` succeeded: {stderr}"
        );
        assert!(
            stderr.contains("does not exist"),
            "`facet {args:?}`: {stderr}"
        );
        assert!(
            stderr.contains("no-such-repo"),
            "`facet {args:?}`: {stderr}"
        );
        assert!(!missing.exists(), "`facet {args:?}` created the directory");
    }
}

#[test]
fn a_repository_path_that_is_a_file_is_refused() {
    let parent = tempfile::tempdir().expect("tempdir");
    let file = parent.path().join("notes.txt");
    std::fs::write(&file, "not a repository\n").expect("write file");

    let output = facet(&file, &["query", "total"]);

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(stderr.contains("is not a directory"), "{stderr}");
}
