//! `compiler_check` on TypeScript: the project's own `typescript` type-checks the staged result
//! in place, so an edit is committed only if it adds no type error anywhere that uses it.
//!
//! Every test runs against TypeScript 5 (the JavaScript compiler) and TypeScript 7 (the native
//! one), which are driven through different APIs. The packages are installed once with `bun`
//! under the build directory; a version that cannot be installed here is reported and skipped.

use facet_mcp::FacetMcpHandler;
use facet_mvcc::MvccCoordinator;
use facet_policy::{FacetConfig, PolicyEngine};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};

const TYPESCRIPT_VERSIONS: [&str; 2] = ["5", "7"];

const TSCONFIG: &str = r#"{
  "compilerOptions": {
    "strict": true,
    "noEmit": true,
    "target": "ES2020",
    "module": "ESNext",
    "moduleResolution": "Bundler",
    "skipLibCheck": true
  },
  "include": ["src"]
}
"#;

const BILLING: &str = "export function charge(amount: number): number {\n  return amount;\n}\n";

const CHECKOUT: &str = concat!(
    "import { charge } from \"./billing\";\n",
    "\n",
    "export function checkout(total: number): number {\n",
    "  const fee: number = charge(total);\n",
    "  return fee;\n",
    "}\n",
);

/// A `node_modules` directory holding `typescript` at `major`, or `None` (after saying so)
/// where it cannot be installed.
fn typescript_modules(major: &'static str) -> Option<&'static Path> {
    static INSTALLED: [OnceLock<Option<PathBuf>>; 2] = [OnceLock::new(), OnceLock::new()];
    let slot = TYPESCRIPT_VERSIONS
        .iter()
        .position(|known| *known == major)
        .expect("a known TypeScript version");
    let modules = INSTALLED[slot]
        .get_or_init(|| {
            let home = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("typescript-{major}"));
            let modules = home.join("node_modules");
            if !modules.join("typescript").join("package.json").is_file() {
                std::fs::create_dir_all(&home).ok()?;
                std::fs::write(
                    home.join("package.json"),
                    "{ \"name\": \"typescript-toolchain\", \"private\": true }\n",
                )
                .ok()?;
                let installed = Command::new("bun")
                    .args(["add", "--dev", &format!("typescript@{major}")])
                    .current_dir(&home)
                    .output()
                    .ok()?;
                if !installed.status.success()
                    || !modules.join("typescript").join("package.json").is_file()
                {
                    return None;
                }
            }
            Some(modules)
        })
        .as_deref();
    if modules.is_none() {
        eprintln!("skipped TypeScript {major}: `bun add typescript@{major}` is not possible here");
    }
    modules
}

/// Makes `link` a directory that shows the contents of `target`.
fn link_dir(target: &Path, link: &Path) {
    #[cfg(windows)]
    {
        let made = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .expect("run mklink");
        assert!(made.status.success(), "mklink failed: {made:?}");
    }
    #[cfg(not(windows))]
    std::os::unix::fs::symlink(target, link).expect("symlink");
}

/// A repository on disk, served by the same handler the daemon uses.
struct Repo {
    handler: FacetMcpHandler,
    root: PathBuf,
    _dir: tempfile::TempDir,
    _shadow_dir: tempfile::TempDir,
}

impl Repo {
    /// Writes `files`, makes `node_modules` (when given) the project's own, and opens the
    /// repository.
    fn new(files: &[(&str, &str)], node_modules: Option<&Path>) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().to_path_buf();
        for (rel, content) in files {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            std::fs::write(&path, content).expect("write fixture");
        }
        if let Some(modules) = node_modules {
            link_dir(modules, &root.join("node_modules"));
        }
        // The check keeps its scratch files in a directory of its own, outside the repository.
        let shadow = tempfile::tempdir().expect("shadow tempdir");
        let mut config = FacetConfig::default();
        config.verify.shadow_dir = Some(shadow.path().to_string_lossy().into_owned());
        let policy = PolicyEngine::new(config).expect("policy");
        let coord = MvccCoordinator::open_repo(root.clone(), policy).expect("open repo");
        Self {
            handler: FacetMcpHandler::new(root.clone(), Arc::new(Mutex::new(coord))),
            root,
            _dir: dir,
            _shadow_dir: shadow,
        }
    }

    /// The billing project plus `extra` files, type-checked by TypeScript `major`.
    fn billing(major: &'static str, extra: &[(&str, &str)]) -> Option<Self> {
        let modules = typescript_modules(major)?;
        let mut files = vec![
            ("tsconfig.json", TSCONFIG),
            ("src/billing.ts", BILLING),
            ("src/checkout.ts", CHECKOUT),
        ];
        files.extend_from_slice(extra);
        Some(Self::new(&files, Some(modules)))
    }

    fn call(&self, tool: &str, arguments: Value) -> Value {
        let resp = self
            .handler
            .handle_rpc(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": { "name": tool, "arguments": arguments }
            }))
            .expect("rpc response");
        assert!(resp.get("error").is_none(), "`{tool}` failed: {resp}");
        resp["result"]["structuredContent"].clone()
    }

    fn on_disk(&self, rel: &str) -> String {
        std::fs::read_to_string(self.root.join(rel)).expect("read file")
    }
}

/// `charge` starts returning a string: every call still passes one argument, so only the type
/// checker can see that `checkout` no longer compiles.
fn charge_returns_a_string() -> Value {
    json!({
        "target": "charge",
        "replace": [{
            "old": "): number {\n  return amount;",
            "new": "): string {\n  return String(amount);"
        }],
        "compiler_check": true
    })
}

/// An edit to `charge` that changes no type.
fn charge_adds_zero() -> Value {
    json!({
        "target": "charge",
        "replace": [{ "old": "return amount;", "new": "return amount + 0;" }],
        "compiler_check": true
    })
}

#[test]
fn an_edit_the_type_checker_rejects_is_not_committed() {
    for major in TYPESCRIPT_VERSIONS {
        let Some(repo) = Repo::billing(major, &[]) else {
            continue;
        };

        let resp = repo.call("facet_patch", charge_returns_a_string());

        assert_eq!(
            resp["status"], "EXPANSION_REQUIRED",
            "TypeScript {major}: {resp}"
        );
        assert_eq!(resp["compiler_check"]["outcome"], "failed", "{resp}");
        assert_eq!(resp["compiler_check"]["compiler"], "tsc", "{resp}");
        assert_eq!(
            resp["auto_expanded_anchors"][0]["anchor"], "ts:src/checkout.ts#checkout",
            "TypeScript {major}: {resp}"
        );
        assert_eq!(repo.on_disk("src/billing.ts"), BILLING);
    }
}

#[test]
fn an_edit_the_type_checker_accepts_is_committed() {
    for major in TYPESCRIPT_VERSIONS {
        let Some(repo) = Repo::billing(major, &[]) else {
            continue;
        };

        let resp = repo.call("facet_patch", charge_adds_zero());

        assert_eq!(resp["status"], "COMMITTED", "TypeScript {major}: {resp}");
        assert_eq!(resp["compiler_check"]["outcome"], "passed", "{resp}");
        assert_eq!(resp["compiler_check"]["compiler"], "tsc", "{resp}");
        assert!(repo
            .on_disk("src/billing.ts")
            .contains("return amount + 0;"));
    }
}

#[test]
fn type_errors_that_were_there_before_the_edit_are_not_held_against_it() {
    let legacy = ("src/legacy.ts", "export const count: number = \"three\";\n");
    for major in TYPESCRIPT_VERSIONS {
        let Some(repo) = Repo::billing(major, &[legacy]) else {
            continue;
        };

        let resp = repo.call("facet_patch", charge_adds_zero());

        assert_eq!(resp["status"], "COMMITTED", "TypeScript {major}: {resp}");
        assert_eq!(resp["compiler_check"]["outcome"], "passed", "{resp}");
        let detail = resp["compiler_check"]["detail"].as_str().unwrap_or("");
        assert!(
            detail.contains("1 error(s) that are there without this edit"),
            "TypeScript {major}: {resp}"
        );
    }
}

#[test]
fn an_error_is_reported_on_its_own_line_even_after_non_ascii_text() {
    // The comment holds characters that take several bytes, ahead of the broken line.
    let notes = (
        "src/notes.ts",
        concat!(
            "// Füße — 日本語 — 🙂\n",
            "export function describe(total: number): string {\n",
            "  return `total ${total}`;\n",
            "}\n",
        ),
    );
    for major in TYPESCRIPT_VERSIONS {
        let Some(repo) = Repo::billing(major, &[notes]) else {
            continue;
        };

        let resp = repo.call(
            "facet_patch",
            json!({
                "target": "describe",
                "replace": [{ "old": "return `total ${total}`;", "new": "return total;" }],
                "compiler_check": true
            }),
        );

        assert_eq!(
            resp["status"], "VERIFY_FAILED",
            "TypeScript {major}: {resp}"
        );
        let diagnostic = &resp["diagnostics"][0];
        assert_eq!(diagnostic["code"], "TS2322", "TypeScript {major}: {resp}");
        // The anchor starts at its comment, so `return total;` is its third line.
        assert_eq!(diagnostic["offset_line"], 3, "TypeScript {major}: {resp}");
    }
}

#[test]
fn a_type_error_in_a_file_the_transaction_creates_is_caught() {
    for major in TYPESCRIPT_VERSIONS {
        let Some(repo) = Repo::billing(major, &[]) else {
            continue;
        };

        let resp = repo.call(
            "facet_edit",
            json!({
                "file_ops": [{
                    "op": "create",
                    "path": "src/refunds/refund.ts",
                    "content": "export const refund: number = \"none\";\n"
                }],
                "compiler_check": true
            }),
        );

        assert_ne!(resp["status"], "COMMITTED", "TypeScript {major}: {resp}");
        assert_eq!(
            resp["compiler_check"]["outcome"], "failed",
            "TypeScript {major}: {resp}"
        );
        assert!(
            resp["diagnostics"]
                .to_string()
                .contains("src/refunds/refund.ts"),
            "TypeScript {major}: {resp}"
        );
        assert!(!repo.root.join("src/refunds").exists());
    }
}

#[test]
fn deleting_a_file_that_is_still_imported_is_caught() {
    for major in TYPESCRIPT_VERSIONS {
        let Some(repo) = Repo::billing(major, &[]) else {
            continue;
        };

        let resp = repo.call(
            "facet_edit",
            json!({
                "file_ops": [{ "op": "delete", "path": "src/billing.ts" }],
                "compiler_check": true
            }),
        );

        assert_ne!(resp["status"], "COMMITTED", "TypeScript {major}: {resp}");
        assert_eq!(
            resp["compiler_check"]["outcome"], "failed",
            "TypeScript {major}: {resp}"
        );
        assert!(repo.root.join("src/billing.ts").is_file());
    }
}

#[test]
fn a_file_outside_the_typescript_project_is_reported_as_unchecked() {
    let tool = (
        "scripts/tool.ts",
        "export function run(): number {\n  return 1;\n}\n",
    );
    for major in TYPESCRIPT_VERSIONS {
        let Some(repo) = Repo::billing(major, &[tool]) else {
            continue;
        };

        let resp = repo.call(
            "facet_patch",
            json!({
                "target": "run",
                "replace": [{ "old": "return 1;", "new": "return 2;" }],
                "compiler_check": true
            }),
        );

        assert_eq!(resp["status"], "COMMITTED", "TypeScript {major}: {resp}");
        assert_eq!(
            resp["compiler_check"]["outcome"], "not_applicable",
            "TypeScript {major}: {resp}"
        );
        let detail = resp["compiler_check"]["detail"].as_str().unwrap_or("");
        assert!(
            detail.contains("scripts/tool.ts"),
            "TypeScript {major}: {resp}"
        );
    }
}

#[test]
fn a_project_elsewhere_that_uses_the_edited_code_is_type_checked_too() {
    let app_tsconfig = TSCONFIG.replace(
        "\"include\": [\"src\"]",
        "\"include\": [\"src\", \"../lib/src\"]",
    );
    let app_checkout = CHECKOUT.replace("./billing", "../../lib/src/billing");
    for major in TYPESCRIPT_VERSIONS {
        let Some(modules) = typescript_modules(major) else {
            continue;
        };
        let repo = Repo::new(
            &[
                ("packages/lib/tsconfig.json", TSCONFIG),
                ("packages/lib/src/billing.ts", BILLING),
                ("packages/app/tsconfig.json", &app_tsconfig),
                ("packages/app/src/checkout.ts", &app_checkout),
            ],
            Some(modules),
        );

        // `packages/lib` still type-checks on its own; only `packages/app` breaks.
        let resp = repo.call("facet_patch", charge_returns_a_string());

        assert_eq!(
            resp["status"], "EXPANSION_REQUIRED",
            "TypeScript {major}: {resp}"
        );
        assert_eq!(
            resp["auto_expanded_anchors"][0]["anchor"], "ts:packages/app/src/checkout.ts#checkout",
            "TypeScript {major}: {resp}"
        );
    }
}

#[test]
fn a_solution_style_config_stands_for_the_projects_it_references() {
    let solution =
        "{\n  \"files\": [],\n  \"references\": [{ \"path\": \"./tsconfig.app.json\" }]\n}\n";
    for major in TYPESCRIPT_VERSIONS {
        let Some(modules) = typescript_modules(major) else {
            continue;
        };
        let repo = Repo::new(
            &[
                ("tsconfig.json", solution),
                ("tsconfig.app.json", TSCONFIG),
                ("src/billing.ts", BILLING),
                ("src/checkout.ts", CHECKOUT),
            ],
            Some(modules),
        );

        let resp = repo.call("facet_patch", charge_returns_a_string());

        assert_eq!(
            resp["status"], "EXPANSION_REQUIRED",
            "TypeScript {major}: {resp}"
        );
        assert_eq!(
            resp["compiler_check"]["outcome"], "failed",
            "TypeScript {major}: {resp}"
        );
    }
}

#[test]
fn without_typescript_installed_nothing_is_committed_on_an_unrun_check() {
    let repo = Repo::new(
        &[
            ("tsconfig.json", TSCONFIG),
            ("src/billing.ts", BILLING),
            ("src/checkout.ts", CHECKOUT),
        ],
        None,
    );

    let resp = repo.call("facet_patch", charge_adds_zero());

    assert_eq!(resp["status"], "READY_TO_COMMIT", "{resp}");
    assert_eq!(resp["compiler_check"]["outcome"], "unavailable", "{resp}");
    let detail = resp["compiler_check"]["detail"].as_str().unwrap_or("");
    assert!(detail.contains("TypeScript is not installed"), "{resp}");
    assert_eq!(repo.on_disk("src/billing.ts"), BILLING);
}
