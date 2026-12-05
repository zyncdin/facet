use facet_cst::parse_file;
use facet_graph::{index_directory_cached, CacheHitKind, EdgeKind, FileDelta, PolyglotGraph};
use facet_policy::{FacetConfig, PolicyEngine};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

struct Lcg(u64);

impl Lcg {
    fn next_u64(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0
    }

    fn next_usize(&mut self, bound: usize) -> usize {
        (self.next_u64() as usize) % bound
    }
}

fn initial_polyglot_fixture() -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();

    files.insert(
        "db/migrations/0001_init.sql".to_owned(),
        r#"CREATE TABLE public.invoices (
  id uuid PRIMARY KEY,
  amount_cents integer NOT NULL,
  status text NOT NULL
);
ALTER TABLE public.invoices ENABLE ROW LEVEL SECURITY;
CREATE POLICY invoices_tenant_isolation ON public.invoices
  USING (tenant_id = current_setting('app.tenant_id'));
"#
        .to_owned(),
    );

    files.insert(
        "prisma/schema.prisma".to_owned(),
        r#"enum InvoiceState {
  DRAFT
  PAID
}

model Invoice {
  id     String       @id
  status InvoiceState
  @@map("invoices")
}
"#
        .to_owned(),
    );

    files.insert(
        "messages/en.json".to_owned(),
        r#"{
  "auth": {
    "login": "Sign in",
    "logout": "Sign out"
  },
  "billing": {
    "errors": {
      "invalid_amount": "Amount must be positive"
    }
  }
}
"#
        .to_owned(),
    );

    files.insert(
        "src/core/types.ts".to_owned(),
        r#"export type InvoiceStatus = "draft" | "paid" | "void";

export interface InvoiceInput {
  amountCents: number;
  status: InvoiceStatus;
}
"#
        .to_owned(),
    );

    files.insert(
        "src/core/calc.ts".to_owned(),
        r#"export function computeTotal(amount: number): number {
  return amount + 100;
}

export function formatCurrency(amount: number): string {
  return `$${amount}`;
}
"#
        .to_owned(),
    );

    files.insert(
        "src/contracts/events.ts".to_owned(),
        r#"export const billingEvents = {
  'billing.invoice.created': e.v(1, t.object({ id: t.uuid() })),
};
"#
        .to_owned(),
    );

    files.insert(
        "src/jobs/workers.ts".to_owned(),
        r#"export const billingJobs = {
  'billing.send-receipt': job('billing.send-receipt', async (jc) => {
    return jc.db.selectFrom('invoices').selectAll().execute();
  }),
};
"#
        .to_owned(),
    );

    files.insert(
        "src/consumers/billing.ts".to_owned(),
        r#"export function createConsumers() {
  return {
    'billing.invoice.created': consumerOf(billingEvents, 'billing.invoice.created', async (ev, cx) => {
      await cx.enqueueJob('billing.send-receipt', { id: ev.id });
    }),
  };
}
"#
        .to_owned(),
    );

    files.insert(
        "src/services/accounts.ts".to_owned(),
        r#"import { computeTotal } from "../core/calc";
import { InvoiceInput, InvoiceStatus } from "../core/types";

export function createAccountsService(runtime: any) {
  return {
    async createInvoice(ctx: any, input: InvoiceInput): Promise<InvoiceStatus> {
      const total = computeTotal(input.amountCents);
      if (total <= 0) {
        throw new Error(t("auth.login"));
      }
      await runtime.prisma.invoice.findMany({ where: { status: input.status } });
      await runtime.deps.events.publish(ctx, 'billing.invoice.created', { total });
      await runtime.enqueueJob('billing.send-receipt', { total });
      return input.status;
    },
  };
}
"#
        .to_owned(),
    );

    files.insert(
        "src/routes/console.ts".to_owned(),
        r#"export const consoleRoutes = moduleRoutes(manifest, 'console')
  .post('/v1/invoices', async ({ ctx, body, services }) => services.accounts.createInvoice(ctx, body));
"#
        .to_owned(),
    );

    files.insert(
        "src/ui/hooks.ts".to_owned(),
        r#"export async function useCreateInvoice(body: any) {
  const label = t("auth.login");
  return serverApi.post("/v1/invoices", { label, body });
}
"#
        .to_owned(),
    );

    files.insert(
        "api/schema.graphql".to_owned(),
        r#"type Refund {
  id: ID!
}
type Mutation {
  issueRefund(id: ID!): Refund!
}
"#
        .to_owned(),
    );

    files.insert(
        "src/resolvers/refund.ts".to_owned(),
        r#"import { formatCurrency } from "../core/calc";

export function issueRefund(id: string): string {
  return `${id}:${formatCurrency(50)}`;
}
"#
        .to_owned(),
    );

    files.insert(
        "scripts/report.py".to_owned(),
        r#"def format_summary(count: int) -> str:
    return f"total={count}"

def build_report(count: int) -> str:
    return format_summary(count)
"#
        .to_owned(),
    );

    files.insert(
        "src/core/calc.test.ts".to_owned(),
        r#"import { computeTotal } from "./calc";

test("computes invoice total", () => {
  expect(computeTotal(50)).toBe(150);
});
"#
        .to_owned(),
    );

    files
}

fn make_delta(path: &str, content: Option<String>, policy: &PolicyEngine) -> FileDelta {
    match content {
        Some(src) => {
            let parsed = if policy.is_path_forbidden(path) {
                None
            } else {
                parse_file(path, &src).ok().map(Arc::new)
            };
            FileDelta {
                path: path.to_owned(),
                content: Some(Arc::from(src)),
                parsed,
            }
        }
        None => FileDelta {
            path: path.to_owned(),
            content: None,
            parsed: None,
        },
    }
}

fn assert_graphs_equivalent(step: usize, label: &str, inc: &PolyglotGraph, full: &PolyglotGraph) {
    assert_eq!(
        inc.total_files, full.total_files,
        "step {step} ({label}): total_files mismatch"
    );
    assert_eq!(
        inc.total_lines, full.total_lines,
        "step {step} ({label}): total_lines mismatch"
    );
    assert_eq!(
        inc.file_stats, full.file_stats,
        "step {step} ({label}): file_stats mismatch"
    );
    assert_eq!(
        inc.nodes, full.nodes,
        "step {step} ({label}): nodes mismatch"
    );
    assert_eq!(
        inc.forward, full.forward,
        "step {step} ({label}): forward edges mismatch"
    );
    assert_eq!(
        inc.reverse, full.reverse,
        "step {step} ({label}): reverse edges mismatch"
    );
    assert_eq!(
        inc.route_index, full.route_index,
        "step {step} ({label}): route_index mismatch"
    );
    assert_eq!(
        inc.name_index, full.name_index,
        "step {step} ({label}): name_index mismatch"
    );
    assert_eq!(
        inc.method_index, full.method_index,
        "step {step} ({label}): method_index mismatch"
    );
    assert_eq!(
        inc.table_index, full.table_index,
        "step {step} ({label}): table_index mismatch"
    );
    assert_eq!(
        inc.i18n_index, full.i18n_index,
        "step {step} ({label}): i18n_index mismatch"
    );
    assert_eq!(
        inc.event_schema_index, full.event_schema_index,
        "step {step} ({label}): event_schema_index mismatch"
    );
    assert_eq!(
        inc.event_consumer_index, full.event_consumer_index,
        "step {step} ({label}): event_consumer_index mismatch"
    );
    assert_eq!(
        inc.job_index, full.job_index,
        "step {step} ({label}): job_index mismatch"
    );
    assert_eq!(
        inc.predicates, full.predicates,
        "step {step} ({label}): predicates mismatch"
    );

    // The per-file node index agrees with the nodes themselves.
    let mut by_file: BTreeMap<&str, Vec<&facet_core::AnchorUri>> = BTreeMap::new();
    for node in inc.nodes.values() {
        by_file
            .entry(node.file_path.as_str())
            .or_default()
            .push(&node.anchor);
    }
    for (path, anchors) in &by_file {
        let indexed: Vec<&facet_core::AnchorUri> =
            inc.nodes_in_file(path).map(|n| &n.anchor).collect();
        assert_eq!(
            &indexed, anchors,
            "step {step} ({label}): nodes_in_file({path}) mismatch"
        );
    }

    // Verify forward/reverse symmetry.
    let fwd_set: BTreeSet<_> = inc
        .forward
        .values()
        .flat_map(|v| v.iter().map(|e| (e.from.clone(), e.to.clone(), e.kind)))
        .collect();
    let rev_set: BTreeSet<_> = inc
        .reverse
        .values()
        .flat_map(|v| v.iter().map(|e| (e.from.clone(), e.to.clone(), e.kind)))
        .collect();
    assert_eq!(
        fwd_set, rev_set,
        "step {step} ({label}): forward/reverse edge symmetry violated"
    );

    if let Err(err) = inc.verify_edge_provenance() {
        panic!("step {step} ({label}): edge provenance invariant failed: {err}");
    }
}

#[test]
fn incremental_deltas_match_full_rebuild_across_300_polyglot_mutations() {
    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
    let mut files = initial_polyglot_fixture();
    let mut inc_graph = PolyglotGraph::build_from_files(files.clone(), &policy).expect("initial");

    // Verify initial fixture exercises every single EdgeKind in the polyglot linker suite.
    let present_kinds: BTreeSet<EdgeKind> = inc_graph
        .forward
        .values()
        .flat_map(|v| v.iter().map(|e| e.kind))
        .collect();
    let required_kinds = [
        EdgeKind::Calls,
        EdgeKind::ReferencesType,
        EdgeKind::HandlesRoute,
        EdgeKind::QueriesTable,
        EdgeKind::GovernsTable,
        EdgeKind::UsesI18nKey,
        EdgeKind::TestsSubject,
        EdgeKind::PublishesEvent,
        EdgeKind::ConsumesEvent,
        EdgeKind::EnqueuesJob,
        EdgeKind::CallsApi,
        EdgeKind::DefinesContract,
    ];
    for kind in required_kinds {
        assert!(
            present_kinds.contains(&kind),
            "initial fixture missing EdgeKind::{kind:?}; present={present_kinds:?}"
        );
    }
    inc_graph
        .verify_edge_provenance()
        .expect("initial provenance valid");

    let mut rng = Lcg(0x5A3F_06D1_462F_4792);
    let mut extra_counter = 0usize;
    let mut extra_files: Vec<String> = Vec::new();
    let mut calc_fn_name = "computeTotal".to_owned();
    let mut calc_exported = true;
    let mut calc_has_bonus = false;
    let mut has_extra_route = false;
    let mut has_extra_consumer = false;
    let mut has_extra_i18n = false;
    let mut prisma_has_audit = false;
    let mut resolver_exists = true;
    let mut sql_version = 1usize;

    for step in 1..=300 {
        let mut deltas: Vec<FileDelta> = Vec::new();
        let op = rng.next_usize(13);
        let label: String;

        match op {
            0 => {
                // Modify function body only (hot path: zero symbol signature change).
                let addend = 100 + step;
                let exp = if calc_exported { "export " } else { "" };
                let bonus = if calc_has_bonus {
                    format!(
                        "\nexport function calcBonus(x: number): number {{ return x + {step}; }}\n"
                    )
                } else {
                    String::new()
                };
                let src = format!(
                    "{exp}function {calc_fn_name}(amount: number): number {{\n  return amount + {addend};\n}}\n\nexport function formatCurrency(amount: number): string {{\n  return `${{amount}}-{step}`;\n}}\n{bonus}"
                );
                files.insert("src/core/calc.ts".to_owned(), src.clone());
                deltas.push(make_delta("src/core/calc.ts", Some(src), &policy));
                label = "modify_body".to_owned();
            }
            1 => {
                // Toggle adding/removing an exported function in calc.ts.
                calc_has_bonus = !calc_has_bonus;
                let exp = if calc_exported { "export " } else { "" };
                let bonus = if calc_has_bonus {
                    "\nexport function calcBonus(x: number): number { return x * 2; }\n"
                } else {
                    ""
                };
                let src = format!(
                    "{exp}function {calc_fn_name}(amount: number): number {{\n  return amount + {step};\n}}\n\nexport function formatCurrency(amount: number): string {{\n  return `$${{amount}}`;\n}}\n{bonus}"
                );
                files.insert("src/core/calc.ts".to_owned(), src.clone());
                deltas.push(make_delta("src/core/calc.ts", Some(src), &policy));
                label = format!("toggle_bonus_fn({calc_has_bonus})");
            }
            2 => {
                // Flip exported visibility of computeTotal/renamed fn (tests caller relink!).
                calc_exported = !calc_exported;
                let exp = if calc_exported { "export " } else { "" };
                let src = format!(
                    "{exp}function {calc_fn_name}(amount: number): number {{\n  return amount + {step};\n}}\n\nexport function formatCurrency(amount: number): string {{\n  return `$${{amount}}`;\n}}\n"
                );
                files.insert("src/core/calc.ts".to_owned(), src.clone());
                deltas.push(make_delta("src/core/calc.ts", Some(src), &policy));
                label = format!("flip_exported({calc_exported})");
            }
            3 => {
                // Rename function in calc.ts (sometimes also updating accounts.ts in same delta).
                let next_name = if calc_fn_name == "computeTotal" {
                    "computeInvoiceTotal"
                } else {
                    "computeTotal"
                };
                calc_fn_name = next_name.to_owned();
                calc_exported = true;
                let calc_src = format!(
                    "export function {calc_fn_name}(amount: number): number {{\n  return amount + {step};\n}}\n\nexport function formatCurrency(amount: number): string {{\n  return `$${{amount}}`;\n}}\n"
                );
                files.insert("src/core/calc.ts".to_owned(), calc_src.clone());
                deltas.push(make_delta("src/core/calc.ts", Some(calc_src), &policy));

                if rng.next_usize(2) == 0 {
                    let svc_src = format!(
                        r#"import {{ {calc_fn_name} }} from "../core/calc";
import {{ InvoiceInput, InvoiceStatus }} from "../core/types";

export function createAccountsService(runtime: any) {{
  return {{
    async createInvoice(ctx: any, input: InvoiceInput): Promise<InvoiceStatus> {{
      const total = {calc_fn_name}(input.amountCents);
      if (total <= 0) {{
        throw new Error(t("auth.login"));
      }}
      await runtime.prisma.invoice.findMany({{ where: {{ status: input.status }} }});
      await runtime.deps.events.publish(ctx, 'billing.invoice.created', {{ total }});
      await runtime.enqueueJob('billing.send-receipt', {{ total }});
      return input.status;
    }},
  }};
}}
"#
                    );
                    files.insert("src/services/accounts.ts".to_owned(), svc_src.clone());
                    deltas.push(make_delta(
                        "src/services/accounts.ts",
                        Some(svc_src),
                        &policy,
                    ));
                }
                label = format!("rename_fn({calc_fn_name})");
            }
            4 => {
                // Add or remove an HTTP route (tests route_index, @routes edges, and UI CallsApi).
                has_extra_route = !has_extra_route;
                let extra = if has_extra_route {
                    "\n  .get('/v1/health', async ({ services }) => services.accounts.createInvoice(null, { amountCents: 1, status: 'draft' }))"
                } else {
                    ""
                };
                let src = format!(
                    "export const consoleRoutes = moduleRoutes(manifest, 'console')\n  .post('/v1/invoices', async ({{ ctx, body, services }}) => services.accounts.createInvoice(ctx, body)){extra};\n"
                );
                files.insert("src/routes/console.ts".to_owned(), src.clone());
                deltas.push(make_delta("src/routes/console.ts", Some(src), &policy));
                label = format!("toggle_route({has_extra_route})");
            }
            5 => {
                // Add or remove i18n keys & prefix namespaces.
                has_extra_i18n = !has_extra_i18n;
                let src = if has_extra_i18n {
                    format!(
                        r#"{{
  "auth": {{
    "login": "Sign in {step}",
    "logout": "Sign out"
  }},
  "billing": {{
    "errors": {{
      "invalid_amount": "Amount must be positive"
    }}
  }},
  "promo": {{
    "banner": "Save {step}%"
  }}
}}
"#
                    )
                } else {
                    r#"{
  "auth": {
    "logout": "Sign out"
  },
  "billing": {
    "errors": {
      "invalid_amount": "Amount must be positive"
    }
  }
}
"#
                    .to_owned()
                };
                files.insert("messages/en.json".to_owned(), src.clone());
                deltas.push(make_delta("messages/en.json", Some(src), &policy));
                label = format!("toggle_i18n({has_extra_i18n})");
            }
            6 => {
                // Create a brand-new TS file calling existing symbols & routes.
                extra_counter += 1;
                let path = format!("src/extra/mod_{extra_counter}.ts");
                let src = format!(
                    r#"import {{ formatCurrency }} from "../core/calc";

export function extraWorker_{extra_counter}(n: number): string {{
  const msg = t("promo.banner");
  fetch("/v1/health", {{ method: "GET" }});
  return `${{msg}}:${{formatCurrency(n + {step})}}`;
}}
"#
                );
                files.insert(path.clone(), src.clone());
                extra_files.push(path.clone());
                deltas.push(make_delta(&path, Some(src), &policy));
                label = format!("create_file({path})");
            }
            7 => {
                // Delete a previously created extra file (or recreate ui/hooks.ts if none).
                if let Some(path) = extra_files.pop() {
                    files.remove(&path);
                    deltas.push(make_delta(&path, None, &policy));
                    label = format!("delete_file({path})");
                } else if files.contains_key("src/ui/hooks.ts") {
                    files.remove("src/ui/hooks.ts");
                    deltas.push(make_delta("src/ui/hooks.ts", None, &policy));
                    label = "delete_hooks".to_owned();
                } else {
                    let src = r#"export async function useCreateInvoice(body: any) {
  const label = t("auth.login");
  return serverApi.post("/v1/invoices", { label, body });
}
"#
                    .to_owned();
                    files.insert("src/ui/hooks.ts".to_owned(), src.clone());
                    deltas.push(make_delta("src/ui/hooks.ts", Some(src), &policy));
                    label = "recreate_hooks".to_owned();
                }
            }
            8 => {
                // Add or remove an event consumer & job handler (tests ConsumesEvent/PublishesEvent/EnqueuesJob).
                has_extra_consumer = !has_extra_consumer;
                let extra = if has_extra_consumer {
                    ",\n    'billing.invoice.audited': consumerOf(billingEvents, 'billing.invoice.created', async (ev, cx) => {\n      await cx.enqueueJob('billing.send-receipt', { id: ev.id });\n    })"
                } else {
                    ""
                };
                let src = format!(
                    "export function createConsumers() {{\n  return {{\n    'billing.invoice.created': consumerOf(billingEvents, 'billing.invoice.created', async (ev, cx) => {{\n      await cx.enqueueJob('billing.send-receipt', {{ id: ev.id }});\n    }}){extra}\n  }};\n}}\n"
                );
                files.insert("src/consumers/billing.ts".to_owned(), src.clone());
                deltas.push(make_delta("src/consumers/billing.ts", Some(src), &policy));
                label = format!("toggle_event_consumer({has_extra_consumer})");
            }
            9 => {
                // Edit Prisma schema (add/remove model + columns + @@map).
                prisma_has_audit = !prisma_has_audit;
                let src = if prisma_has_audit {
                    format!(
                        r#"enum InvoiceState {{
  DRAFT
  PAID
  VOID
}}

model Invoice {{
  id     String       @id
  status InvoiceState
  note   String?
  @@map("invoices")
}}

model AuditLog {{
  id    String @id
  tag   String
  @@map("audit_logs_{step}")
}}
"#
                    )
                } else {
                    r#"enum InvoiceState {
  DRAFT
  PAID
}

model Invoice {
  id     String       @id
  status InvoiceState
  @@map("invoices")
}
"#
                    .to_owned()
                };
                files.insert("prisma/schema.prisma".to_owned(), src.clone());
                deltas.push(make_delta("prisma/schema.prisma", Some(src), &policy));
                label = format!("edit_prisma({prisma_has_audit})");
            }
            10 => {
                // Toggle GraphQL resolver existence (tests ContractOperation -> Function relinking).
                resolver_exists = !resolver_exists;
                if resolver_exists {
                    let src = format!(
                        r#"import {{ formatCurrency }} from "../core/calc";

export function issueRefund(id: string): string {{
  return `${{id}}:${{formatCurrency({step})}}`;
}}
"#
                    );
                    files.insert("src/resolvers/refund.ts".to_owned(), src.clone());
                    deltas.push(make_delta("src/resolvers/refund.ts", Some(src), &policy));
                } else {
                    files.remove("src/resolvers/refund.ts");
                    deltas.push(make_delta("src/resolvers/refund.ts", None, &policy));
                }
                label = format!("toggle_resolver({resolver_exists})");
            }
            11 => {
                // Edit enum members + Python file simultaneously (multi-file delta).
                let types_src = if step % 2 == 0 {
                    r#"export type InvoiceStatus = "draft" | "paid" | "void" | "refunded";

export interface InvoiceInput {
  amountCents: number;
  status: InvoiceStatus;
}
"#
                    .to_owned()
                } else {
                    r#"export type InvoiceStatus = "draft" | "paid";

export interface InvoiceInput {
  amountCents: number;
  status: InvoiceStatus;
}
"#
                    .to_owned()
                };
                let py_src = format!(
                    "def format_summary(count: int) -> str:\n    return f\"total={{count + {step}}}\"\n\ndef build_report(count: int) -> str:\n    return format_summary(count)\n"
                );
                files.insert("src/core/types.ts".to_owned(), types_src.clone());
                files.insert("scripts/report.py".to_owned(), py_src.clone());
                deltas.push(make_delta("src/core/types.ts", Some(types_src), &policy));
                deltas.push(make_delta("scripts/report.py", Some(py_src), &policy));
                label = "multi_file_enum_and_python".to_owned();
            }
            _ => {
                // Occasionally mutate SQL migration to verify full-rebuild fallback keeps provenance ready.
                sql_version += 1;
                let sql_src = format!(
                    r#"CREATE TABLE public.invoices (
  id uuid PRIMARY KEY,
  amount_cents integer NOT NULL,
  status text NOT NULL,
  rev_{sql_version} integer DEFAULT 0
);
ALTER TABLE public.invoices ENABLE ROW LEVEL SECURITY;
CREATE POLICY invoices_tenant_isolation ON public.invoices
  USING (tenant_id = current_setting('app.tenant_id'));
"#
                );
                files.insert("db/migrations/0001_init.sql".to_owned(), sql_src.clone());
                deltas.push(make_delta(
                    "db/migrations/0001_init.sql",
                    Some(sql_src),
                    &policy,
                ));
                label = format!("sql_fallback(v{sql_version})");
            }
        }

        inc_graph
            .apply_file_deltas(deltas, &policy)
            .unwrap_or_else(|e| panic!("step {step} ({label}) apply_file_deltas failed: {e}"));

        let full_graph = PolyglotGraph::build_from_files(files.clone(), &policy)
            .unwrap_or_else(|e| panic!("step {step} ({label}) full build failed: {e}"));

        assert_graphs_equivalent(step, &label, &inc_graph, &full_graph);
    }
}

#[test]
fn tier1_restored_graph_falls_back_cleanly_on_file_delta() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    std::fs::create_dir_all(root.join(".facet")).expect("mkdir .facet");
    std::fs::create_dir_all(root.join("src")).expect("mkdir src");
    std::fs::write(
        root.join("src/a.ts"),
        "export function alpha(): number { return 1; }\n",
    )
    .expect("write a");

    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
    let (_cold, s1) = index_directory_cached(root, &policy, false).expect("cold");
    assert_eq!(s1.kind, CacheHitKind::ColdBuild);

    let (mut warm, s2) = index_directory_cached(root, &policy, false).expect("warm");
    assert_eq!(s2.kind, CacheHitKind::SnapshotHit);
    assert!(
        warm.verify_edge_provenance().is_err(),
        "Tier-1 restored snapshot must not claim incremental_ready"
    );
    assert!(
        warm.nodes_in_file("src/a.ts").any(|n| n.name == "alpha"),
        "a restored snapshot indexes the nodes of each file"
    );

    let new_src = "export function beta(): number { return 2; }\n".to_owned();
    let delta = make_delta("src/b.ts", Some(new_src), &policy);
    warm.apply_file_deltas(vec![delta], &policy)
        .expect("fallback rebuild");
    assert!(warm.name_index.contains_key("beta"));
    assert!(warm.nodes_in_file("src/b.ts").any(|n| n.name == "beta"));
    warm.verify_edge_provenance()
        .expect("fallback rebuild restores incremental provenance");
}
