//! Lines inside a string that spans lines are part of what the string says. Reading an anchor
//! and writing it back leaves them exactly as they are, however deep the anchor is indented.

use facet_core::{AnchorPatch, OutcomeStatus, SliceMode, TextReplace};
use facet_graph::SliceRequest;
use facet_mvcc::MvccCoordinator;
use facet_policy::{FacetConfig, PolicyEngine};

const RUST: &str = "pub struct Report;\n\nimpl Report {\n    pub fn text(&self) -> String {\n        let header = \"Title\nline at column zero\n  two spaces\n            twelve spaces\";\n        format!(\"{header} v1\")\n    }\n}\n";

const TYPESCRIPT: &str = "export class Report {\n  text(): string {\n    const header = `Title\nline at column zero\n      six spaces ${1 +\n 2}`\n    return header + ' v1'\n  }\n}\n";

const PYTHON: &str = "class Report:\n    def text(self):\n        header = \"\"\"Title\nline at column zero\n          ten spaces\"\"\"\n        return header + ' v1'\n";

/// A repository holding one file.
struct Repo {
    dir: tempfile::TempDir,
    coord: MvccCoordinator,
    path: &'static str,
}

impl Repo {
    fn holding(path: &'static str, text: &str) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        // Keeps the index cache inside the temporary repository.
        std::fs::create_dir_all(dir.path().join(".facet")).expect("mkdir .facet");
        let file = dir.path().join(path);
        std::fs::create_dir_all(file.parent().expect("parent")).expect("mkdir");
        std::fs::write(file, text).expect("write file");
        let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
        let coord =
            MvccCoordinator::open_repo(dir.path().to_path_buf(), policy).expect("open_repo");
        Self { dir, coord, path }
    }

    /// Mounts `Report.text` and returns the transaction, the slice id of the method and what
    /// the slice shows for it.
    fn mount(&mut self) -> (String, String, String) {
        let request = SliceRequest {
            target: "Report.text".to_owned(),
            depth: 0,
            token_budget: 4000,
            include_callers: false,
            include_tests: false,
            agent_role: None,
        };
        let tx = self
            .coord
            .mount(&request, "agent", SliceMode::Interactive)
            .expect("mount Report.text");
        let meta = tx
            .projected
            .manifest
            .values()
            .find(|meta| meta.anchor.selector() == "Report.text")
            .expect("Report.text in the slice");
        (tx.tx_id.clone(), meta.id.clone(), meta.current_body.clone())
    }

    /// Commits `patch` to `Report.text` and returns the transaction and the file as written.
    fn commit(
        &mut self,
        replace: Option<(&str, &str)>,
        new_body: Option<&str>,
    ) -> (String, String) {
        let (tx_id, id, _) = self.mount();
        let patch = AnchorPatch {
            id,
            replace: replace.map(|(old, new)| {
                vec![TextReplace {
                    old: old.to_owned(),
                    new: new.to_owned(),
                    all: false,
                }]
            }),
            new_body: new_body.map(ToOwned::to_owned),
            delete: false,
            expected_hash: None,
        };
        let staged = self.coord.stage(&tx_id, vec![patch], Vec::new(), true);
        assert_eq!(
            staged.status,
            OutcomeStatus::Committed,
            "{:?}",
            staged.message
        );
        (tx_id, self.file())
    }

    fn file(&self) -> String {
        std::fs::read_to_string(self.dir.path().join(self.path)).expect("read file")
    }
}

#[test]
fn editing_a_method_leaves_the_lines_of_its_strings_alone() {
    for (path, text) in [
        ("src/lib.rs", RUST),
        ("src/report.ts", TYPESCRIPT),
        ("src/report.py", PYTHON),
    ] {
        let mut repo = Repo::holding(path, text);

        let (_, written) = repo.commit(Some(("v1", "v2")), None);

        assert_eq!(written, text.replace("v1", "v2"), "{path}");
    }
}

#[test]
fn a_slice_shows_the_lines_of_a_string_as_the_file_has_them() {
    let mut repo = Repo::holding("src/lib.rs", RUST);

    let (_, _, shown) = repo.mount();

    assert_eq!(
        shown,
        "pub fn text(&self) -> String {\n    let header = \"Title\nline at column zero\n  two spaces\n            twelve spaces\";\n    format!(\"{header} v1\")\n}"
    );
}

#[test]
fn a_string_an_agent_writes_is_stored_as_written() {
    let mut repo = Repo::holding("src/lib.rs", RUST);
    let body = "pub fn text(&self) -> String {\n    let header = \"Title\nflush left\n  two spaces\";\n    header.to_owned()\n}";

    let (_, written) = repo.commit(None, Some(body));

    assert_eq!(
        written,
        "pub struct Report;\n\nimpl Report {\n    pub fn text(&self) -> String {\n        let header = \"Title\nflush left\n  two spaces\";\n        header.to_owned()\n    }\n}\n"
    );
}

#[test]
fn undoing_an_edit_restores_the_strings_exactly() {
    for (path, text) in [
        ("src/lib.rs", RUST),
        ("src/report.ts", TYPESCRIPT),
        ("src/report.py", PYTHON),
    ] {
        let mut repo = Repo::holding(path, text);
        let (tx_id, _) = repo.commit(Some(("v1", "v2")), None);

        repo.coord.undo(&tx_id, false).expect("undo");

        assert_eq!(repo.file(), text, "{path}");
    }
}
