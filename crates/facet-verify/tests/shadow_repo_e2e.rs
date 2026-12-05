use facet_core::{AnchorPatch, OutcomeStatus, SliceMode, TestRunStatus, TextReplace};
use facet_graph::SliceRequest;
use facet_mvcc::MvccCoordinator;
use facet_policy::{FacetConfig, PolicyEngine};
use facet_verify::{run_scoped_tests, TxVerifyContext};
use std::path::Path;
use std::process::Command;

fn run_git(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(repo)
        .output()
        .expect("git invocation");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn seed_real_monorepo(root: &Path) {
    for rel in [
        "modules/billing/db/migrations",
        "modules/billing/messages",
        "modules/billing/api/services",
        "modules/billing/api/routes",
        "modules/billing/test",
    ] {
        std::fs::create_dir_all(root.join(rel)).expect("mkdir");
    }

    std::fs::write(root.join(".gitignore"), ".facet/\n").expect("gitignore");
    std::fs::write(
        root.join("modules/billing/db/migrations/0001_init.sql"),
        r#"CREATE TABLE billing.tax_ids (
  id uuid PRIMARY KEY,
  tenant_id uuid NOT NULL,
  value text NOT NULL
);
ALTER TABLE billing.tax_ids ENABLE ROW LEVEL SECURITY;
ALTER TABLE billing.tax_ids FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON billing.tax_ids
  USING (tenant_id = current_setting('app.tenant_id', true)::uuid);
"#,
    )
    .expect("sql");

    std::fs::write(
        root.join("modules/billing/messages/en.json"),
        r#"{
  "billing": {
    "errors": {
      "account": {
        "blocked": "Account is blocked."
      },
      "tax_id": {
        "exists": "Tax ID already exists.",
        "not_found": "Tax ID not found."
      }
    }
  }
}
"#,
    )
    .expect("i18n");

    std::fs::write(
        root.join("modules/billing/api/services/accounts.ts"),
        r#"export function createAccountsService(runtime: { db?: any }) {
  return {
    async addTaxId(value: string) {
      const normalized = value.trim().toUpperCase()
      if (runtime.db) {
        await runtime.db.insertInto('tax_ids').values({ value: normalized }).execute()
      }
      return { value: normalized, status: 'pending' }
    },
    async deleteTaxId(id: string) {
      if (runtime.db) {
        await runtime.db.deleteFrom('tax_ids').where('id', '=', id).execute()
      }
      return { deleted: id }
    },
  }
}
"#,
    )
    .expect("service");

    std::fs::write(
        root.join("modules/billing/api/routes/console.ts"),
        r#"import { createAccountsService } from '../services/accounts'

export const consoleRoutes = {
  get(_p: string, fn: any, _o?: any) { return this },
  post(_p: string, fn: any, _o?: any) { return this },
  delete(_p: string, fn: any, _o?: any) { return this },
}
  .get(
    '/health',
    async () => ({ ok: true }),
  )
  .post(
    '/account/tax-ids',
    async ({ body, services }: any) => services.accounts.addTaxId(body.value),
    { errors: routeErrors('billing.tax_id.exists') },
  )
  .delete(
    '/account/tax-ids/:id',
    async ({ params, services }: any) => services.accounts.deleteTaxId(params.id),
    { errors: routeErrors('billing.tax_id.not_found') },
  )

function routeErrors(..._codes: string[]) { return _codes }
export { createAccountsService }
"#,
    )
    .expect("routes");

    std::fs::write(
        root.join("modules/billing/test/accounts.test.ts"),
        r#"import { expect, test } from 'bun:test'
import { createAccountsService } from '../api/services/accounts'

test('addTaxId normalizes value to uppercase', async () => {
  const svc = createAccountsService({})
  const res = await svc.addTaxId(' de123456 ')
  expect(res.value).toBe('DE123456')
  expect(res.status).toBe('pending')
})
"#,
    )
    .expect("test file");

    run_git(root, &["init"]);
    run_git(root, &["config", "user.email", "agent@facet.local"]);
    run_git(root, &["config", "user.name", "Facet Test"]);
    run_git(root, &["add", "."]);
    run_git(root, &["commit", "-m", "chore: initial fixture"]);
}

#[test]
fn real_disk_concurrent_chained_routes_shadow_bun_test_commit_and_selective_undo() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    seed_real_monorepo(root);

    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
    let mut coord = MvccCoordinator::open_repo(root.to_path_buf(), policy).expect("open_repo");

    // 1. Mount TWO concurrent agents on two DIFFERENT routes inside the SAME `consoleRoutes` chain!
    let tx_post = coord
        .mount(
            &SliceRequest {
                target: "POST /account/tax-ids".to_owned(),
                depth: 2,
                token_budget: 4000,
                include_callers: false,
                include_tests: true,
                agent_role: None,
            },
            "agent-post",
            SliceMode::Interactive,
        )
        .expect("mount post")
        .tx_id
        .clone();

    let tx_del = coord
        .mount(
            &SliceRequest {
                target: "DELETE /account/tax-ids/:id".to_owned(),
                depth: 2,
                token_budget: 4000,
                include_callers: false,
                include_tests: true,
                agent_role: None,
            },
            "agent-delete",
            SliceMode::Interactive,
        )
        .expect("mount delete")
        .tx_id
        .clone();

    let tx_health = coord
        .mount(
            &SliceRequest {
                target: "GET /health".to_owned(),
                depth: 0,
                token_budget: 4000,
                include_callers: false,
                include_tests: false,
                agent_role: None,
            },
            "agent-health",
            SliceMode::Interactive,
        )
        .expect("mount health")
        .tx_id
        .clone();

    let post_manifest = coord
        .get_transaction(&tx_post)
        .expect("tx_post")
        .projected
        .manifest
        .clone();
    let add_method_id = post_manifest
        .values()
        .find(|m| m.anchor.selector() == "createAccountsService.addTaxId")
        .expect("addTaxId method in slice")
        .id
        .clone();
    let sql_table_id = post_manifest
        .values()
        .find(|m| m.sql_table_name.as_deref() == Some("billing.tax_ids"))
        .expect("folded billing.tax_ids table in slice")
        .id
        .clone();
    let i18n_id = post_manifest
        .values()
        .find(|m| !m.grouped_i18n_keys.is_empty())
        .expect("nested i18n block in slice")
        .id
        .clone();

    // 2. Stage a deliberately BUGGY edit to `addTaxId` (toLowerCase instead of toUpperCase)
    //    WITHOUT committing -> run REAL `bun test` in `.facet/shadow/<tx_id>/`!
    let buggy_stage = coord.stage(
        &tx_post,
        vec![AnchorPatch {
            id: add_method_id.clone(),
            replace: Some(vec![TextReplace {
                old: "toUpperCase()".to_owned(),
                new: "toLowerCase()".to_owned(),
                all: false,
            }]),
            new_body: None,
            delete: false,
            expected_hash: None,
        }],
        vec![],
        false,
    );
    assert_eq!(buggy_stage.status, OutcomeStatus::ReadyToCommit);

    // Physical repo MUST still be 100% untouched during staging!
    assert_eq!(run_git(root, &["status", "--porcelain"]).trim(), "");

    let bun_available = Command::new("bun").arg("--version").output().is_ok();
    if bun_available {
        let ctx = TxVerifyContext::capture(&coord, &tx_post).expect("verify context");
        let failed_run = run_scoped_tests(root, &ctx, None);
        assert_eq!(
            failed_run.status,
            TestRunStatus::TestFailed,
            "shadow bun test must catch the staged bug before commit"
        );
        assert!(!failed_run.failures.is_empty());
    }

    // 3. Discard the buggy edit (staging is cumulative), then fix `addTaxId` + add SQL column +
    //    update nested i18n key -> shadow `bun test` PASSES -> commit!
    coord.reset_staged(&tx_post).expect("reset staged edits");
    let ok_stage = coord.stage(
        &tx_post,
        vec![
            AnchorPatch {
                id: add_method_id,
                replace: Some(vec![TextReplace {
                    old: "status: 'pending'".to_owned(),
                    new: "status: 'pending', verified: false".to_owned(),
                    all: false,
                }]),
                new_body: None,
                delete: false,
                expected_hash: None,
            },
            AnchorPatch {
                id: sql_table_id,
                replace: Some(vec![TextReplace {
                    old: "  value TEXT NOT NULL".to_owned(),
                    new: "  value TEXT NOT NULL,\n  verified BOOLEAN NOT NULL DEFAULT false"
                        .to_owned(),
                    all: false,
                }]),
                new_body: None,
                delete: false,
                expected_hash: None,
            },
            AnchorPatch {
                id: i18n_id,
                replace: Some(vec![TextReplace {
                    old: "\"Tax ID already exists.\"".to_owned(),
                    new: "\"Tax registration ID already exists.\"".to_owned(),
                    all: false,
                }]),
                new_body: None,
                delete: false,
                expected_hash: None,
            },
        ],
        vec![],
        false,
    );
    assert_eq!(ok_stage.status, OutcomeStatus::ReadyToCommit);

    if bun_available {
        let ctx = TxVerifyContext::capture(&coord, &tx_post).expect("verify context");
        let passed_run = run_scoped_tests(root, &ctx, None);
        assert_eq!(
            passed_run.status,
            TestRunStatus::TestPassed,
            "shadow bun test should pass after fix: {:?}",
            passed_run.failures
        );
    }

    let c_post = coord.commit(&tx_post);
    assert_eq!(c_post.status, OutcomeStatus::Committed);

    // Verify synthesized migration landed in the EXACT module directory `modules/billing/db/migrations/0002_*`!
    let synth_path = root.join("modules/billing/db/migrations/0002_alter_billing_tax_ids.sql");
    assert!(
        synth_path.is_file(),
        "expected synthesized module migration on disk"
    );
    let synth_sql = std::fs::read_to_string(&synth_path).expect("read synth");
    assert!(synth_sql.contains(
        "ALTER TABLE billing.tax_ids ADD COLUMN verified BOOLEAN NOT NULL DEFAULT false;"
    ));
    // Original 0001_init.sql MUST be untouched!
    assert_eq!(
        run_git(
            root,
            &["diff", "--", "modules/billing/db/migrations/0001_init.sql"]
        )
        .trim(),
        ""
    );
    // Nested i18n sibling `"account": { "blocked": ... }` MUST be preserved verbatim!
    let i18n_disk =
        std::fs::read_to_string(root.join("modules/billing/messages/en.json")).expect("i18n");
    assert!(i18n_disk.contains("\"blocked\": \"Account is blocked.\""));
    assert!(i18n_disk.contains("\"exists\": \"Tax registration ID already exists.\""));

    // 4a. Disjoint Agent C (still on lsn=1!) edits `.get('/health', ...)` inside the EXACT SAME
    //     `consoleRoutes` chain -> commits immediately with ZERO conflict!
    let health_route_id = coord
        .get_transaction(&tx_health)
        .expect("tx_health")
        .projected
        .manifest
        .values()
        .find(|m| m.anchor.selector() == "consoleRoutes[GET /health]")
        .expect("health route anchor")
        .id
        .clone();
    let c_health = coord.stage(
        &tx_health,
        vec![AnchorPatch {
            id: health_route_id,
            replace: Some(vec![TextReplace {
                old: "{ ok: true }".to_owned(),
                new: "{ ok: true, version: 2 }".to_owned(),
                all: false,
            }]),
            new_body: None,
            delete: false,
            expected_hash: None,
        }],
        vec![],
        true,
    );
    assert_eq!(c_health.status, OutcomeStatus::Committed);

    // 4b. Agent B (still on lsn=1, holding SIREAD on `table_columns(billing.tax_ids)`) tries to
    //     commit `.delete('/account/tax-ids/:id', ...)` -> CAUGHT by Cahill SSI because Agent A
    //     added column `verified` to `billing.tax_ids`! Rebase refreshes `lsn` and commits cleanly!
    let del_route_id = coord
        .get_transaction(&tx_del)
        .expect("tx_del")
        .projected
        .manifest
        .values()
        .find(|m| m.anchor.selector() == "consoleRoutes[DELETE /account/tax-ids/:id]")
        .expect("delete route anchor")
        .id
        .clone();

    let c_del_skew = coord.stage(
        &tx_del,
        vec![AnchorPatch {
            id: del_route_id,
            replace: Some(vec![TextReplace {
                old: "services.accounts.deleteTaxId(params.id)".to_owned(),
                new: "services.accounts.deleteTaxId(params.id.trim())".to_owned(),
                all: false,
            }]),
            new_body: None,
            delete: false,
            expected_hash: None,
        }],
        vec![],
        true,
    );
    assert_eq!(c_del_skew.status, OutcomeStatus::SsiConflict);
    let witness = c_del_skew
        .conflict_witness
        .expect("conflict witness on billing.tax_ids schema change");
    assert!(witness
        .violated_predicates
        .iter()
        .any(|p| p.added_members.iter().any(|m| m == "verified")));

    // Rebase preserves Agent B's staged patch while advancing lsn -> commit succeeds!
    let rebased = coord.rebase(&tx_del).expect("rebase tx_del");
    assert_eq!(rebased.preserved_staged_patches, 1);
    let c_del = coord.commit(&tx_del);
    assert_eq!(c_del.status, OutcomeStatus::Committed);

    let routes_diff = run_git(
        root,
        &["diff", "--", "modules/billing/api/routes/console.ts"],
    );
    assert!(routes_diff.contains("version: 2"));
    assert!(routes_diff.contains("deleteTaxId(params.id.trim())"));
    assert!(!routes_diff.contains("addTaxId"));

    // 5. Selective inverse-CST undo of `tx_post` removes synthesized `0002_*` and reverts `accounts.ts`
    //    + `en.json` while keeping Agent B's `console.ts` commit 100% intact on disk!
    let undo_res = coord.undo(&tx_post, false).expect("selective undo");
    assert!(
        !synth_path.exists(),
        "synthesized migration should be deleted on undo"
    );
    assert!(undo_res
        .removed_synthesized_files
        .iter()
        .any(|p| p.ends_with("0002_alter_billing_tax_ids.sql")));

    let routes_after_undo =
        std::fs::read_to_string(root.join("modules/billing/api/routes/console.ts"))
            .expect("routes");
    assert!(
        routes_after_undo.contains("deleteTaxId(params.id.trim())"),
        "peer agent B's commit inside console.ts must remain intact!"
    );
    assert_eq!(
        run_git(
            root,
            &["diff", "--", "modules/billing/api/services/accounts.ts"]
        )
        .trim(),
        "",
        "accounts.ts must return byte-identical to HEAD after selective undo!"
    );
}
