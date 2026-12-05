use facet_graph::PolyglotGraph;
use facet_mcp::FacetMcpHandler;
use facet_mvcc::MvccCoordinator;
use facet_policy::{FacetConfig, PolicyEngine};
use serde_json::json;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

fn polyglot_fixture() -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();
    files.insert(
        ".env".to_owned(),
        "SECRET_KEY=super_secret_do_not_expose\n".to_owned(),
    );
    files.insert(
        "db/migrations/0001_init.sql".to_owned(),
        r#"CREATE TABLE billing.invoices (
  id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
  tenant_id uuid NOT NULL,
  amount_cents integer NOT NULL
);
ALTER TABLE billing.invoices ENABLE ROW LEVEL SECURITY;
ALTER TABLE billing.invoices FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON billing.invoices
  USING (tenant_id = current_setting('app.tenant_id', true)::uuid);
"#
        .to_owned(),
    );
    files.insert(
        "db/migrations/0002_status.sql".to_owned(),
        "ALTER TABLE billing.invoices ADD COLUMN status text NOT NULL DEFAULT 'draft';\n"
            .to_owned(),
    );
    files.insert(
        "messages/en.json".to_owned(),
        "{\n  // keep comment\n  \"auth.login\": \"Sign in\",\n  \"invoice.invalid_amount\": \"Amount must be > 0\"\n}\n"
            .to_owned(),
    );
    files.insert(
        "packages/billing/src/service.ts".to_owned(),
        r#"export async function createInvoice(db: any, tenantId: string, amount: number) {
  return db.insertInto("billing.invoices").values({ tenant_id: tenantId, amount_cents: amount }).execute();
}

// Untouched sibling helper
export function siblingHelper(): number {
  return 99;
}
"#
        .to_owned(),
    );
    files.insert(
        "packages/billing/src/routes.ts".to_owned(),
        r#"import { createInvoice } from "./service.js";

export async function postInvoice(amount: number, ctx: any) {
  if (amount <= 0) {
    throw new ValidationError("invoice.invalid_amount");
  }
  return createInvoice(ctx.db, ctx.tenantId, amount);
}

router.post("/v1/invoices", postInvoice);
"#
        .to_owned(),
    );
    files
}

#[test]
fn mcp_protocol_full_lifecycle_enforces_policy_and_auto_commits() {
    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
    let graph = PolyglotGraph::build_from_files(polyglot_fixture(), &policy).expect("graph");
    assert!(!graph.files.contains_key(".env") || policy.is_path_forbidden(".env"));

    let coord = Arc::new(Mutex::new(MvccCoordinator::in_memory(graph, policy)));
    let handler = FacetMcpHandler::new(PathBuf::from("."), coord.clone());

    // 1. Stateless MCP 2026-07-28 discovery.
    let disc = handler
        .handle_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "server/discover",
            "params": { "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientCapabilities": {}
            } }
        }))
        .expect("resp");
    assert_eq!(disc["result"]["supportedVersions"], json!(["2026-07-28"]));

    // 2. Tools catalog includes typed outputSchema on every tool.
    let tools_resp = handler
        .handle_rpc(&json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }))
        .expect("resp");
    let tools = tools_resp["result"]["tools"]
        .as_array()
        .expect("tools array");
    assert!(tools.len() >= 10);
    for t in tools {
        assert!(
            t.get("outputSchema").is_some(),
            "missing outputSchema on {t}"
        );
    }

    // 3. Subscriptions acknowledgment conforms to 2026-07-28 `_meta` contract.
    let sub = handler
        .handle_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "subscriptions/listen",
            "params": { "notifications": { "resourceSubscriptions": ["facet://graph/entrypoints"] } }
        }))
        .expect("sub");
    assert_eq!(
        sub["result"]["method"],
        "notifications/subscriptions/acknowledged"
    );
    assert!(sub["result"]["_meta"]["io.modelcontextprotocol/subscriptionId"].is_string());

    // 4. Mount POST /v1/invoices -> verify RLS policy attached & .env never leaked.
    let mount = handler
        .handle_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "facet_mount",
                "arguments": { "target": "POST /v1/invoices", "depth": 2 }
            }
        }))
        .expect("mount");
    let sc = &mount["result"]["structuredContent"];
    let tx_id = sc["tx_id"].as_str().expect("tx_id").to_owned();
    let doc = sc["slice_document"].as_str().expect("slice_document");
    assert!(doc.contains("tenant_isolation"));
    assert!(doc.contains("billing.invoices"));
    assert!(doc.contains("invoice.invalid_amount"));
    assert!(!doc.contains("super_secret_do_not_expose"));

    // 5. Attempt to mutate [readonly:policy] RLS anchor -> blocked fail-closed with POLICY_VIOLATION.
    let anchors = sc["anchors"].as_array().expect("anchors");
    let rls_id = anchors
        .iter()
        .find(|a| a["access_mode"] == "readonly:policy")
        .expect("rls anchor")["id"]
        .as_str()
        .expect("id");

    let evil_stage = handler
        .handle_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "facet_stage",
                "arguments": {
                    "tx_id": tx_id,
                    "patches": [{ "id": rls_id, "new_body": "DROP POLICY tenant_isolation;" }],
                    "auto_commit": true
                }
            }
        }))
        .expect("evil");
    assert_eq!(
        evil_stage["result"]["structuredContent"]["status"],
        "POLICY_VIOLATION"
    );

    // 6. Legitimate surgical edit + folded SQL column addition with 1-call `auto_commit: true` (ZERO hash echoing!).
    let sql_id = anchors
        .iter()
        .find(|a| a["access_mode"] == "writable:additive")
        .expect("sql anchor")["id"]
        .as_str()
        .expect("sql id");
    let route_id = anchors
        .iter()
        .find(|a| a["anchor"].as_str().unwrap_or("").ends_with("#postInvoice"))
        .expect("route anchor")["id"]
        .as_str()
        .expect("route id");

    let ok_commit = handler
        .handle_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "facet_stage",
                "arguments": {
                    "tx_id": tx_id,
                    "patches": [
                        {
                            "id": sql_id,
                            "replace": [{
                                "old": "  status TEXT NOT NULL DEFAULT 'draft'",
                                "new": "  status TEXT NOT NULL DEFAULT 'draft',\n  currency TEXT NOT NULL DEFAULT 'USD'"
                            }]
                        },
                        {
                            "id": route_id,
                            "replace": [{
                                "old": "if (amount <= 0)",
                                "new": "if (amount <= 0 || !Number.isInteger(amount))"
                            }]
                        }
                    ],
                    "auto_commit": true
                }
            }
        }))
        .expect("commit");
    assert_eq!(
        ok_commit["result"]["structuredContent"]["status"],
        "COMMITTED"
    );

    // 7. Verify Additive Monotonicity & Strong Retentiveness on HEAD graph!
    let guard = coord.lock().expect("lock");
    let head = guard.head_graph();
    assert!(head
        .files
        .contains_key("db/migrations/0003_alter_billing_invoices.sql"));
    assert_eq!(
        head.files
            .get("db/migrations/0001_init.sql")
            .map(std::sync::Arc::as_ref),
        polyglot_fixture()
            .get("db/migrations/0001_init.sql")
            .map(String::as_str)
    );
    let svc_src = head
        .files
        .get("packages/billing/src/service.ts")
        .expect("svc");
    assert!(svc_src.contains("// Untouched sibling helper"));
    assert!(guard.audit_ledger().verify_chain());
}

#[test]
fn mcp_intent_mount_edits_prisma_schema_and_route_atomically() {
    let mut files = BTreeMap::new();
    files.insert(
        "prisma/schema.prisma".to_owned(),
        r#"/// Keep untouched User model verbatim
model User {
  id    String @id @default(uuid())
  email String @unique
}

model TaxId {
  id       String @id @default(uuid())
  value    String
  country  String
}
"#
        .to_owned(),
    );
    files.insert(
        "src/lib/currency.ts".to_owned(),
        r#"export function validateTaxIdCurrency(currency: string): boolean {
  return currency === "USD" || currency === "EUR";
}
"#
        .to_owned(),
    );
    files.insert(
        "src/app/api/tax-ids/route.ts".to_owned(),
        r#"import { validateTaxIdCurrency } from "../../../lib/currency";

export async function POST(req: any, prisma: any) {
  if (!validateTaxIdCurrency(req.currency)) {
    throw new Error("invalid currency");
  }
  return prisma.taxId.create({ data: { value: req.value, country: req.country } });
}
"#
        .to_owned(),
    );
    files.insert(
        "src/unrelated/format.ts".to_owned(),
        "export function formatCurrencyLabel(n: number) { return `$${n}`; }\n".to_owned(),
    );

    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
    let graph = PolyglotGraph::build_from_files(files, &policy).expect("graph");
    let coord = Arc::new(Mutex::new(MvccCoordinator::in_memory(graph, policy)));
    let handler = FacetMcpHandler::new(PathBuf::from("."), coord.clone());

    // Single-round-trip intent mount (no prior facet_query needed!).
    let mount = handler
        .handle_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": {
                "name": "facet_mount",
                "arguments": {
                    "intent": "validate currency on tax IDs",
                    "max_seeds": 3,
                    "depth": 2
                }
            }
        }))
        .expect("mount");
    let sc = &mount["result"]["structuredContent"];
    let tx_id = sc["tx_id"].as_str().expect("tx_id").to_owned();
    let intent_seeds = sc["intent_seeds"].as_array().expect("intent_seeds");
    assert!(!intent_seeds.is_empty());

    let anchors = sc["anchors"].as_array().expect("anchors");
    let prisma_id = anchors
        .iter()
        .find(|a| a["anchor"].as_str().unwrap_or("").ends_with("#model:TaxId"))
        .expect("Prisma model:TaxId in slice")["id"]
        .as_str()
        .expect("prisma id");
    let validator_id = anchors
        .iter()
        .find(|a| {
            a["anchor"]
                .as_str()
                .unwrap_or("")
                .ends_with("#validateTaxIdCurrency")
        })
        .expect("validateTaxIdCurrency in slice")["id"]
        .as_str()
        .expect("validator id");

    // Mutate BOTH `prisma/schema.prisma` (`model TaxId`) AND `src/lib/currency.ts` atomically!
    let stage = handler
        .handle_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": {
                "name": "facet_stage",
                "arguments": {
                    "tx_id": tx_id,
                    "patches": [
                        {
                            "id": prisma_id,
                            "replace": [{
                                "old": "  country  String\n}",
                                "new": "  country  String\n  currency String @default(\"USD\")\n}"
                            }]
                        },
                        {
                            "id": validator_id,
                            "replace": [{
                                "old": "currency === \"EUR\"",
                                "new": "currency === \"EUR\" || currency === \"GBP\""
                            }]
                        }
                    ],
                    "auto_commit": true
                }
            }
        }))
        .expect("stage");
    assert_eq!(
        stage["result"]["structuredContent"]["status"], "COMMITTED",
        "stage response: {stage}"
    );

    let guard = coord.lock().expect("lock");
    let head = guard.head_graph();
    let prisma_after = head.files.get("prisma/schema.prisma").expect("prisma file");
    assert!(prisma_after.contains("currency String @default(\"USD\")"));
    assert!(
        prisma_after.contains("/// Keep untouched User model verbatim\nmodel User {"),
        "untouched sibling Prisma model must survive verbatim"
    );
    let ts_after = head.files.get("src/lib/currency.ts").expect("ts file");
    assert!(ts_after.contains("currency === \"GBP\""));
}

#[test]
fn mcp_procedural_section_putback_and_readonly_external_root_enforcement() {
    let mut files = BTreeMap::new();
    // Simulated read-only external shared engine library (`@ext/engine/...`)
    files.insert(
        "@ext/engine/kit/palette.ts".to_owned(),
        "export const SHARED_STONE: [number, number, number] = [0.80, 0.79, 0.76];\n".to_owned(),
    );

    // Large procedural 3D builder with 2 architectural sections + shared local preamble
    let mut builder = String::from(
        r#"import { SHARED_STONE } from "D:/alfo/kit/palette";

export function buildPavilionWorks() {
  const out: Array<{ what: string; h: number; tone: [number, number, number] }> = [];
  const add = (what: string, h: number, tone: [number, number, number]) => out.push({ what, h, tone });

  // =====================================================================
  // 1. PALE-LIMESTONE SCORED POOL TERRACE APRON
  // =====================================================================
"#,
    );
    for i in 0..30 {
        builder.push_str(&format!("  add('deck_tile_{i}', 0.56, SHARED_STONE);\n"));
    }
    builder.push_str(
        r#"
  // =====================================================================
  // 2. SCULPTED ROCK-ARMORED LIMESTONE BOULDER SEAWALL
  // =====================================================================
"#,
    );
    for i in 0..30 {
        builder.push_str(&format!(
            "  add('seawall_boulder_{i}', 1.25, SHARED_STONE);\n"
        ));
    }
    builder.push_str("  return out;\n}\n");
    files.insert("scene/tooling/refine-beach-club.ts".to_owned(), builder);

    let mut cfg = FacetConfig::default();
    cfg.workspace
        .extra_roots
        .push(facet_policy::ExternalRootConfig {
            alias: "engine".to_owned(),
            path: "D:/alfo".to_owned(),
            readonly: true,
        });
    let policy = PolicyEngine::new(cfg).expect("policy");
    let graph = PolyglotGraph::build_from_files(files, &policy).expect("graph");
    let coord = Arc::new(Mutex::new(MvccCoordinator::in_memory(graph, policy)));
    let handler = FacetMcpHandler::new(PathBuf::from("."), coord.clone());

    // 1. Intent mount for ONLY the boulder seawall -> mounts section 2 + preamble + readonly SHARED_STONE!
    let mount = handler
        .handle_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 20,
            "method": "tools/call",
            "params": {
                "name": "facet_mount",
                "arguments": {
                    "intent": "rock armored boulder seawall",
                    "max_seeds": 1,
                    "depth": 2
                }
            }
        }))
        .expect("mount");
    let sc = &mount["result"]["structuredContent"];
    let tx_id = sc["tx_id"].as_str().expect("tx_id").to_owned();
    let anchors = sc["anchors"].as_array().expect("anchors");

    let seawall = anchors
        .iter()
        .find(|a| {
            a["anchor"]
                .as_str()
                .unwrap_or("")
                .contains("buildPavilionWorks::2_sculpted_rock_armored")
        })
        .expect("seawall section anchor");
    let preamble = anchors
        .iter()
        .find(|a| {
            a["anchor"]
                .as_str()
                .unwrap_or("")
                .ends_with("#buildPavilionWorks::preamble")
        })
        .expect("preamble anchor automatically attached");
    let ext_palette = anchors
        .iter()
        .find(|a| {
            a["anchor"]
                .as_str()
                .unwrap_or("")
                .starts_with("ts:@ext/engine/")
        })
        .expect("external read-only palette anchor attached");
    assert_eq!(ext_palette["access_mode"], "readonly:boundary");
    assert!(preamble["id"].is_string());

    // 2. Attempting to mutate the external `@ext/engine/` library is blocked fail-closed!
    let blocked = handler
        .handle_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 21,
            "method": "tools/call",
            "params": {
                "name": "facet_stage",
                "arguments": {
                    "tx_id": tx_id,
                    "patches": [{
                        "id": ext_palette["id"].as_str().expect("ext id"),
                        "new_body": "export const SHARED_STONE = [0, 0, 0];"
                    }],
                    "auto_commit": true
                }
            }
        }))
        .expect("blocked");
    assert_eq!(
        blocked["result"]["structuredContent"]["status"],
        "POLICY_VIOLATION"
    );

    // 3. Surgical patch ONLY inside the boulder seawall section commits losslessly!
    let ok = handler
        .handle_rpc(&json!({
            "jsonrpc": "2.0",
            "id": 22,
            "method": "tools/call",
            "params": {
                "name": "facet_stage",
                "arguments": {
                    "tx_id": tx_id,
                    "patches": [{
                        "id": seawall["id"].as_str().expect("seawall id"),
                        "replace": [{
                            "old": "add('seawall_boulder_0', 1.25, SHARED_STONE);",
                            "new": "add('seawall_boulder_0', 1.48, SHARED_STONE);"
                        }]
                    }],
                    "auto_commit": true
                }
            }
        }))
        .expect("ok");
    assert_eq!(
        ok["result"]["structuredContent"]["status"], "COMMITTED",
        "response: {ok}"
    );

    let guard = coord.lock().expect("lock");
    let after = guard
        .head_graph()
        .files
        .get("scene/tooling/refine-beach-club.ts")
        .expect("updated builder");
    assert!(after.contains("add('seawall_boulder_0', 1.48, SHARED_STONE);"));
    assert!(after.contains("add('deck_tile_0', 0.56, SHARED_STONE);"));
}
