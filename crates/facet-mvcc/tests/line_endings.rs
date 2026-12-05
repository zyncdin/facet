//! An edit takes the line endings of the file it lands in: one written with `\n` line breaks
//! applies to a file that uses `\r\n`, and every line of that file still ends in `\r\n`.

use facet_core::{AnchorPatch, FileOp, OutcomeStatus, SliceMode, StageResponse, TextReplace};
use facet_graph::SliceRequest;
use facet_mvcc::MvccCoordinator;
use facet_policy::{FacetConfig, PolicyEngine};

const CART: &str = "export function total(n: number) {\n  const base = n + 1\n  return base\n}\n\nexport function other() {\n  return 0\n}\n";

const OLD_LINES: &str = "  const base = n + 1\n  return base\n";
const NEW_LINES: &str = "  const base = n + 2\n  const more = base * 2\n  return more\n";

const CART_AFTER_REPLACE: &str = "export function total(n: number) {\n  const base = n + 2\n  const more = base * 2\n  return more\n}\n\nexport function other() {\n  return 0\n}\n";

fn windows(text: &str) -> String {
    text.replace('\n', "\r\n")
}

/// A repository holding `src/cart.ts` with the given text.
struct Repo {
    dir: tempfile::TempDir,
    coord: MvccCoordinator,
}

impl Repo {
    fn with_cart(text: &str) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        // Keeps the index cache inside the temporary repository.
        std::fs::create_dir_all(dir.path().join(".facet")).expect("mkdir .facet");
        std::fs::create_dir_all(dir.path().join("src")).expect("mkdir src");
        std::fs::write(dir.path().join("src/cart.ts"), text).expect("write cart");
        let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
        let coord =
            MvccCoordinator::open_repo(dir.path().to_path_buf(), policy).expect("open_repo");
        Self { dir, coord }
    }

    /// Mounts `total`, applies `patch` to it and commits.
    fn patch_total(
        &mut self,
        replace: Option<(&str, &str)>,
        new_body: Option<&str>,
    ) -> StageResponse {
        let request = SliceRequest {
            target: "total".to_owned(),
            depth: 0,
            token_budget: 4000,
            include_callers: false,
            include_tests: false,
            agent_role: None,
        };
        let tx = self
            .coord
            .mount(&request, "agent", SliceMode::Interactive)
            .expect("mount total");
        let tx_id = tx.tx_id.clone();
        let id = tx
            .projected
            .manifest
            .values()
            .find(|meta| meta.anchor.selector() == "total")
            .expect("total in the slice")
            .id
            .clone();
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
        self.coord.stage(&tx_id, vec![patch], Vec::new(), true)
    }

    fn cart(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("src/cart.ts")).expect("read cart")
    }
}

#[test]
fn a_multi_line_anchor_replace_with_unix_line_breaks_applies_to_a_windows_file() {
    let mut repo = Repo::with_cart(&windows(CART));

    let staged = repo.patch_total(Some((OLD_LINES, NEW_LINES)), None);

    assert_eq!(
        staged.status,
        OutcomeStatus::Committed,
        "{:?}",
        staged.message
    );
    assert_eq!(repo.cart(), windows(CART_AFTER_REPLACE));
}

#[test]
fn a_new_body_with_unix_line_breaks_leaves_a_windows_file_in_windows_line_endings() {
    let mut repo = Repo::with_cart(&windows(CART));

    let staged = repo.patch_total(
        None,
        Some("export function total(n: number) {\n  return n + 5\n}"),
    );

    assert_eq!(
        staged.status,
        OutcomeStatus::Committed,
        "{:?}",
        staged.message
    );
    assert_eq!(
        repo.cart(),
        windows("export function total(n: number) {\n  return n + 5\n}\n\nexport function other() {\n  return 0\n}\n")
    );
}

#[test]
fn a_multi_line_file_replace_with_unix_line_breaks_applies_to_a_windows_file() {
    let mut repo = Repo::with_cart(&windows(CART));
    let tx_id = repo.coord.begin_transaction("agent", None).expect("begin");

    let staged = repo.coord.stage_with_file_ops(
        &tx_id,
        Vec::new(),
        Vec::new(),
        vec![FileOp::Replace {
            path: "src/cart.ts".to_owned(),
            replace: vec![TextReplace {
                old: OLD_LINES.to_owned(),
                new: NEW_LINES.to_owned(),
                all: false,
            }],
        }],
        true,
    );

    assert_eq!(
        staged.status,
        OutcomeStatus::Committed,
        "{:?}",
        staged.message
    );
    assert_eq!(repo.cart(), windows(CART_AFTER_REPLACE));
}

#[test]
fn an_edit_with_windows_line_breaks_leaves_a_unix_file_in_unix_line_endings() {
    let mut repo = Repo::with_cart(CART);

    let staged = repo.patch_total(Some((&windows(OLD_LINES), &windows(NEW_LINES))), None);

    assert_eq!(
        staged.status,
        OutcomeStatus::Committed,
        "{:?}",
        staged.message
    );
    assert_eq!(repo.cart(), CART_AFTER_REPLACE);
}

#[test]
fn an_edit_with_unix_line_breaks_leaves_a_unix_file_as_it_was_written() {
    let mut repo = Repo::with_cart(CART);

    let staged = repo.patch_total(Some((OLD_LINES, NEW_LINES)), None);

    assert_eq!(
        staged.status,
        OutcomeStatus::Committed,
        "{:?}",
        staged.message
    );
    assert_eq!(repo.cart(), CART_AFTER_REPLACE);
}
