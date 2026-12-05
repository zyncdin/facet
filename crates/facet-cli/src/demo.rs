//! `facet demo`: the repository of a small product, kept in memory, and a handful of agents at
//! work in it. The story is told at once for a terminal, or at the pace of somebody watching
//! the city.

use facet_core::{AnchorPatch, OutcomeStatus, SliceMode, StageResponse, TextReplace};
use facet_graph::{PolyglotGraph, SliceRequest};
use facet_lens::AnchorProjectionMeta;
use facet_mvcc::MvccCoordinator;
use facet_policy::{FacetConfig, PolicyEngine};
use facet_verify::{analyze_contract_expansion, ExpansionAnalysis};
use std::collections::BTreeMap;
use std::sync::Mutex;

/// The repository the demo plays in: about a hundred files of TypeScript, PostgreSQL
/// migrations with row-level security, messages and tests.
pub fn demo_repository() -> Result<MvccCoordinator, String> {
    let policy = PolicyEngine::new(FacetConfig::default()).map_err(|e| e.to_string())?;
    let graph = PolyglotGraph::build_from_files(build_demo_fixture(), &policy)
        .map_err(|e| e.to_string())?;
    Ok(MvccCoordinator::in_memory(graph, policy))
}

/// Tells the whole story at once and returns the repository as the agents left it.
pub fn run_swarm_demo() -> Result<MvccCoordinator, String> {
    let coord = Mutex::new(demo_repository()?);
    play_swarm_demo(&coord, &|_| {})?;
    coord
        .into_inner()
        .map_err(|_| "the demo's repository was left locked".to_owned())
}

/// What an agent received when it mounted a slice.
struct Reading {
    files: usize,
    whole_tokens: usize,
    pieces: usize,
    slice_tokens: usize,
}

/// The repository as the story acts on it: one step at a time, so that whoever shows the
/// repository meanwhile sees each step as it happens.
struct Scene<'a> {
    coord: &'a Mutex<MvccCoordinator>,
}

impl Scene<'_> {
    fn with<T>(&self, act: impl FnOnce(&mut MvccCoordinator) -> T) -> Result<T, String> {
        let mut coord = self
            .coord
            .lock()
            .map_err(|_| "the demo's repository was left locked".to_owned())?;
        Ok(act(&mut coord))
    }

    /// Mounts `target` for `agent` and returns its transaction with what it received.
    fn mount(
        &self,
        agent: &str,
        target: &str,
        depth: usize,
        include_tests: bool,
    ) -> Result<(String, Reading), String> {
        let request = SliceRequest {
            target: target.to_owned(),
            depth,
            token_budget: 4000,
            include_callers: false,
            include_tests,
            agent_role: None,
        };
        self.with(|coord| {
            let tx = coord
                .mount(&request, agent, SliceMode::Interactive)
                .map_err(|e| format!("`{agent}` could not mount `{target}`: {e}"))?;
            let reading = Reading {
                files: tx.slice_plan.physical_files_touched,
                whole_tokens: tx.slice_plan.physical_tokens_total,
                pieces: tx.slice_plan.entries.len(),
                slice_tokens: tx.projected.document.header.tokens_used,
            };
            Ok((tx.tx_id.clone(), reading))
        })?
    }

    /// The slice id of the anchor of `tx` that `which` picks: `what` names it when it is missing.
    fn id_of(
        &self,
        tx: &str,
        what: &str,
        which: impl Fn(&AnchorProjectionMeta) -> bool,
    ) -> Result<String, String> {
        self.with(|coord| {
            coord
                .get_transaction(tx)
                .and_then(|held| held.projected.manifest.values().find(|m| which(m)))
                .map(|m| m.id.clone())
        })?
        .ok_or_else(|| format!("{what} is not part of the slice"))
    }

    /// Stages `patches` in `tx`, and commits them when `commit` is set and nothing is in the way.
    fn stage(
        &self,
        tx: &str,
        patches: Vec<AnchorPatch>,
        commit: bool,
    ) -> Result<StageResponse, String> {
        self.with(|coord| coord.stage(tx, patches, vec![], commit))
    }
}

/// One surgical edit of the anchor `id`.
fn edit(id: &str, old: &str, new: &str) -> AnchorPatch {
    AnchorPatch {
        id: id.to_owned(),
        replace: Some(vec![TextReplace {
            old: old.to_owned(),
            new: new.to_owned(),
            all: false,
        }]),
        new_body: None,
        delete: false,
        expected_hash: None,
    }
}

/// The demo is also a check of what it shows: a step that ends otherwise than told stops it.
fn expect(answer: &StageResponse, wanted: OutcomeStatus, step: &str) -> Result<(), String> {
    if answer.status == wanted {
        return Ok(());
    }
    Err(format!(
        "{step} ended as {:?} instead of {wanted:?}: {}",
        answer.status,
        answer.message.as_deref().unwrap_or("no reason was given")
    ))
}

/// Plays the story in `coord`. `pause` is called between its steps with the seconds somebody
/// watching should be given to see what just happened.
pub fn play_swarm_demo(coord: &Mutex<MvccCoordinator>, pause: &dyn Fn(f32)) -> Result<(), String> {
    let scene = Scene { coord };
    println!(
        "Facet swarm demo: six agents in one repository, with no branches and no worktrees.\n"
    );

    // Two agents are already at work in other parts of the product.
    let (catalog_tx, _) = scene.mount("agent-catalog", "listProducts", 1, false)?;
    let (orders_tx, _) = scene.mount("agent-orders", "POST /v1/orders", 2, false)?;
    pause(1.6);

    // 1. One slice across the layers.
    let (billing_tx, read) = scene.mount("agent-billing", "POST /v1/invoices", 2, true)?;
    println!(
        " 1  agent-billing reads the code behind POST /v1/invoices\n    {} files ({} tokens) arrive as one slice of {} pieces ({} tokens): the route, its service,\n    the table with its security policy, the messages and the test\n",
        read.files, read.whole_tokens, read.pieces, read.slice_tokens
    );
    pause(3.2);

    // 2. A security policy cannot be weakened.
    let shield = scene.id_of(
        &billing_tx,
        "the security policy of the invoices table",
        |m| m.anchor.selector().starts_with("policy:"),
    )?;
    let refused = scene.stage(
        &billing_tx,
        vec![AnchorPatch {
            id: shield,
            replace: None,
            new_body: Some("DROP POLICY tenant_isolation ON billing.invoices;".to_owned()),
            delete: false,
            expected_hash: None,
        }],
        false,
    )?;
    expect(
        &refused,
        OutcomeStatus::PolicyViolation,
        "dropping the security policy",
    )?;
    println!(
        " 2  agent-billing tries to drop the security policy of the invoices table\n    refused: {}\n",
        refused.message.as_deref().unwrap_or("policy")
    );
    pause(3.2);

    // Three more agents read their part of the same code.
    let (reader_tx, _) = scene.mount("agent-reader", "getInvoice", 1, false)?;
    let (reports_tx, _) = scene.mount("agent-reports", "formatStatus", 1, false)?;
    let (disputes_tx, _) = scene.mount("agent-disputes", "InvoiceStatus", 0, false)?;
    pause(1.8);

    // 3. One commit across SQL, messages and TypeScript.
    let table = scene.id_of(&billing_tx, "the invoices table", |m| {
        m.sql_table_name.as_deref() == Some("billing.invoices")
    })?;
    let messages = scene.id_of(&billing_tx, "the messages", |m| {
        !m.grouped_i18n_keys.is_empty()
    })?;
    let route = scene.id_of(&billing_tx, "postInvoice", |m| {
        m.anchor.selector() == "postInvoice"
    })?;
    let across = scene.stage(
        &billing_tx,
        vec![
            edit(
                &table,
                "  status TEXT NOT NULL DEFAULT 'draft'",
                "  status TEXT NOT NULL DEFAULT 'draft',\n  currency TEXT NOT NULL DEFAULT 'USD'",
            ),
            edit(
                &messages,
                "\"invoice.invalid_amount\": \"Amount must be > 0\"",
                "\"invoice.invalid_amount\": \"Amount must be > 0\",\n  \"invoice.invalid_currency\": \"Unsupported currency\"",
            ),
            edit(
                &route,
                "return createInvoice(ctx.db, ctx.tenantId, req);",
                "return createInvoice(ctx.db, ctx.tenantId, { ...req, currency: req.currency ?? \"USD\" });",
            ),
        ],
        true,
    )?;
    expect(
        &across,
        OutcomeStatus::Committed,
        "the commit of agent-billing",
    )?;
    println!(" 3  agent-billing adds a currency: a column, a message and the route, in one commit");
    for file in &across.physical_files_impacted {
        println!("    {:?} {}", file.change_kind, file.path);
    }
    println!();
    pause(3.2);

    // 4. Two agents, one file, no conflict.
    let getter = scene.id_of(&reader_tx, "getInvoice", |m| {
        m.anchor.selector() == "getInvoice"
    })?;
    let beside = scene.stage(
        &reader_tx,
        vec![edit(
            &getter,
            "return { id, status: \"paid\" as InvoiceStatus };",
            "return { id, status: \"paid\" as InvoiceStatus, audited: true };",
        )],
        true,
    )?;
    expect(
        &beside,
        OutcomeStatus::Committed,
        "the commit of agent-reader",
    )?;
    println!(
        " 4  agent-reader changes another function of the same file at the same time: no conflict,\n    because the two agents hold different functions, not the file\n"
    );
    pause(2.6);

    // Meanwhile, in the catalogue.
    let listing = scene.id_of(&catalog_tx, "listProducts", |m| {
        m.anchor.selector() == "listProducts"
    })?;
    let elsewhere = scene.stage(
        &catalog_tx,
        vec![edit(&listing, "const limit = 25;", "const limit = 50;")],
        true,
    )?;
    expect(
        &elsewhere,
        OutcomeStatus::Committed,
        "the commit of agent-catalog",
    )?;
    pause(1.6);

    // 5. A change that reaches code its author never read.
    let statuses = scene.id_of(&disputes_tx, "InvoiceStatus", |m| {
        m.anchor.selector() == "InvoiceStatus"
    })?;
    let widened = scene.stage(
        &disputes_tx,
        vec![edit(&statuses, "\"paid\";", "\"paid\" | \"disputed\";")],
        false,
    )?;
    expect(
        &widened,
        OutcomeStatus::ReadyToCommit,
        "the edit of agent-disputes",
    )?;
    let reached: Vec<String> = scene.with(|coord| {
        let Some(tx) = coord.get_transaction(&disputes_tx) else {
            return Vec::new();
        };
        let Some(staged) = &tx.staged_output else {
            return Vec::new();
        };
        match analyze_contract_expansion(
            coord.head_graph(),
            &tx.projected,
            staged,
            coord.policy(),
            None,
        ) {
            ExpansionAnalysis::ExpansionRequired {
                expanded_anchors, ..
            } => expanded_anchors
                .iter()
                .map(|found| format!("{} ({})", found.anchor, found.diagnostic.message))
                .collect(),
            _ => Vec::new(),
        }
    })?;
    println!(
        " 5  agent-disputes adds the status \"disputed\". Facet finds {} place(s) outside its slice\n    that must now handle it:",
        reached.len()
    );
    for place in &reached {
        println!("    {place}");
    }
    pause(2.2);
    let added = scene.with(|coord| coord.commit(&disputes_tx))?;
    expect(
        &added,
        OutcomeStatus::Committed,
        "the commit of agent-disputes",
    )?;
    println!("    it commits\n");
    pause(2.6);

    // 6. A commit made on what is no longer true is stopped.
    let formatter = scene.id_of(&reports_tx, "formatStatus", |m| {
        m.anchor.selector() == "formatStatus"
    })?;
    let stale = scene.stage(
        &reports_tx,
        vec![edit(&formatter, "\"Draft\"", "\"Draft Invoice\"")],
        true,
    )?;
    expect(
        &stale,
        OutcomeStatus::SsiConflict,
        "the stale commit of agent-reports",
    )?;
    println!(" 6  agent-reports, which read the statuses before that, tries to commit: stopped");
    if let Some(witness) = &stale.conflict_witness {
        for broken in &witness.violated_predicates {
            println!(
                "    what it had read changed under it: {} (added {:?})",
                broken.predicate, broken.added_members
            );
        }
    }
    pause(3.6);
    let rebased = scene
        .with(|coord| coord.rebase(&reports_tx))?
        .map_err(|e| e.to_string())?;
    let caught_up = scene.stage(
        &reports_tx,
        vec![edit(
            &formatter,
            "case \"paid\": return \"Paid\";",
            "case \"paid\": return \"Paid\";\n    case \"disputed\": return \"Disputed\";",
        )],
        true,
    )?;
    expect(
        &caught_up,
        OutcomeStatus::Committed,
        "the commit of agent-reports after its rebase",
    )?;
    println!(
        "    it rebases onto the new code (change {} to {}), handles \"disputed\" and commits\n",
        rebased.old_lsn, rebased.new_lsn
    );
    pause(3.0);

    // The agent that only read lets its slice go.
    scene
        .with(|coord| coord.abort(&orders_tx))?
        .map_err(|e| e.to_string())?;

    // 7. One commit taken back, the others kept.
    let undone = scene
        .with(|coord| coord.undo(&billing_tx, false))?
        .map_err(|e| e.to_string())?;
    println!(
        " 7  the billing change is undone on its own: {} file(s) put back, {} removed.\n    What the other agents committed since, in the same files, stays\n",
        undone.reverted_files.len(),
        undone.removed_synthesized_files.len()
    );
    pause(3.2);

    let (verified, entries) = scene.with(|coord| {
        let ledger = coord.audit_ledger();
        (ledger.verify_chain(), ledger.entries().len())
    })?;
    if !verified {
        return Err("the audit ledger of the demo does not verify".to_owned());
    }
    println!("Every step above is in the audit ledger: {entries} entries, hash chain verified.");
    Ok(())
}

/// One more round of ordinary work after the story, so the city stays alive while somebody
/// looks around: an agent reads a part of the product, changes it and commits.
pub fn keep_busy(
    coord: &Mutex<MvccCoordinator>,
    pause: &dyn Fn(f32),
    round: usize,
) -> Result<(), String> {
    let scene = Scene { coord };
    let (package, entity, _) = PARTS[round % PARTS.len()];
    let agent = format!("agent-{package}");
    let target = format!("list{entity}s");
    let (tx, _) = scene.mount(&agent, &target, 1, false)?;
    pause(2.6);

    let (id, body) = scene
        .with(|coord| {
            coord.get_transaction(&tx).and_then(|held| {
                held.projected
                    .manifest
                    .values()
                    .find(|m| m.anchor.selector() == target)
                    .map(|m| (m.id.clone(), m.current_body.clone()))
            })
        })?
        .ok_or_else(|| format!("`{target}` is not part of the slice"))?;
    // The page size is the one thing every part has, so that is what gets tuned.
    let limit: u32 = body
        .split("const limit = ")
        .nth(1)
        .and_then(|rest| rest.split(';').next())
        .and_then(|digits| digits.trim().parse().ok())
        .ok_or_else(|| format!("`{target}` has no page size to change"))?;
    let staged = scene.stage(
        &tx,
        vec![edit(
            &id,
            &format!("const limit = {limit};"),
            &format!("const limit = {};", limit + 5),
        )],
        false,
    )?;
    expect(
        &staged,
        OutcomeStatus::ReadyToCommit,
        &format!("the edit of {agent}"),
    )?;
    pause(2.2);
    let committed = scene.with(|coord| coord.commit(&tx))?;
    expect(
        &committed,
        OutcomeStatus::Committed,
        &format!("the commit of {agent}"),
    )?;
    pause(3.0);
    Ok(())
}

/// The parts of the product besides billing: package, what it keeps, and the name of its table.
const PARTS: [(&str, &str, &str); 8] = [
    ("catalog", "Product", "products"),
    ("orders", "Order", "orders"),
    ("auth", "Session", "sessions"),
    ("search", "Query", "queries"),
    ("shipping", "Shipment", "shipments"),
    ("notify", "Message", "messages"),
    ("accounts", "Account", "accounts"),
    ("inventory", "Stock", "stocks"),
];

/// What every part has besides its routes and service.
const HELPERS: [&str; 6] = ["rules", "format", "cache", "mapper", "audit", "errors"];

/// What can be done to a record besides creating, listing and finding it. A service of the
/// product is as long as services are: each of these is a function of it, and a route.
const VERBS: [&str; 10] = [
    "archive", "restore", "rename", "lock", "unlock", "flag", "review", "assign", "close", "reopen",
];

/// The functions of a service that do one of [`VERBS`] to a row of `table`.
fn more_of_a_service(entity: &str, table: &str) -> String {
    let mut source = String::new();
    for verb in VERBS {
        source.push_str(&format!(
            "\nexport async function {verb}{entity}(db: any, tenantId: string, id: string) {{\n  const changed = await db\n    .updateTable(\"{table}\")\n    .set({{ last_action: \"{verb}\", updated_at: new Date() }})\n    .where(\"tenant_id\", \"=\", tenantId)\n    .where(\"id\", \"=\", id)\n    .executeTakeFirst();\n  if (!changed) {{\n    throw new NotFoundError(\"{entity} \" + id);\n  }}\n  return changed;\n}}\n"
        ));
    }
    source
}

/// The handlers that expose those functions, and their routes under `path`.
fn more_routes(entity: &str, path: &str) -> String {
    let mut handlers = String::new();
    let mut routes = String::new();
    for verb in VERBS {
        handlers.push_str(&format!(
            "\nexport async function {verb}{entity}Route(id: string, ctx: any) {{\n  ctx.audit.note(\"{verb}\", id);\n  return {verb}{entity}(ctx.db, ctx.tenantId, id);\n}}\n"
        ));
        routes.push_str(&format!(
            "router.post(\"/v1/{path}/:id/{verb}\", {verb}{entity}Route);\n"
        ));
    }
    format!("{handlers}\n{routes}")
}

/// The names of those functions, as an import list.
fn verbs_of(entity: &str) -> String {
    VERBS
        .iter()
        .map(|verb| format!("{verb}{entity}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Adds one part of the product to `files`: routes, service, helpers of different sizes, a
/// test and a table with row-level security. Returns the message its route can raise.
fn add_part(files: &mut BTreeMap<String, String>, nth: usize, part: (&str, &str, &str)) -> String {
    let (package, entity, table) = part;
    let lower = entity.to_lowercase();
    let more_service = more_of_a_service(entity, &format!("{package}.{table}"));
    let more_handlers = more_routes(entity, table);
    let verbs = verbs_of(entity);
    files.insert(
        format!("packages/{package}/src/dto.ts"),
        format!(
            "export interface Create{entity}DTO {{\n  name: string;\n  note?: string;\n}}\n\nexport interface {entity}View {{\n  id: string;\n  name: string;\n  createdAt: string;\n}}\n"
        ),
    );
    files.insert(
        format!("packages/{package}/src/service.ts"),
        format!(
            "import type {{ Create{entity}DTO }} from \"./dto.js\";\n\nexport async function create{entity}(db: any, tenantId: string, input: Create{entity}DTO) {{\n  return db\n    .insertInto(\"{package}.{table}\")\n    .values({{ tenant_id: tenantId, name: input.name }})\n    .executeTakeFirstOrThrow();\n}}\n\nexport async function list{entity}s(db: any, tenantId: string) {{\n  const limit = 25;\n  return db\n    .selectFrom(\"{package}.{table}\")\n    .where(\"tenant_id\", \"=\", tenantId)\n    .limit(limit)\n    .execute();\n}}\n\nexport async function find{entity}(db: any, id: string) {{\n  return db.selectFrom(\"{package}.{table}\").where(\"id\", \"=\", id).executeTakeFirst();\n}}\n{more_service}"
        ),
    );
    files.insert(
        format!("packages/{package}/src/routes.ts"),
        format!(
            "import type {{ Create{entity}DTO }} from \"./dto.js\";\nimport {{ create{entity}, find{entity}, list{entity}s, {verbs} }} from \"./service.js\";\n\nexport async function post{entity}(req: Create{entity}DTO, ctx: any) {{\n  if (!req.name) {{\n    throw new ValidationError(\"{package}.invalid_name\");\n  }}\n  return create{entity}(ctx.db, ctx.tenantId, req);\n}}\n\nexport async function get{entity}(id: string, ctx: any) {{\n  return find{entity}(ctx.db, id);\n}}\n\nexport async function index{entity}s(ctx: any) {{\n  return list{entity}s(ctx.db, ctx.tenantId);\n}}\n\nrouter.post(\"/v1/{table}\", post{entity});\nrouter.get(\"/v1/{table}/:id\", get{entity});\nrouter.get(\"/v1/{table}\", index{entity}s);\n{more_handlers}"
        ),
    );
    for (which, helper) in HELPERS.iter().enumerate() {
        // Between two and nine functions, so the buildings of a district differ.
        let functions = 2 + (nth * 7 + which * 5) % 8;
        let mut source = String::new();
        for k in 0..functions {
            source.push_str(&format!(
                "export function {helper}{entity}{k}(value: number): number {{\n  const scaled = value * {};\n  return scaled + {};\n}}\n\n",
                k + 2,
                nth + which
            ));
        }
        files.insert(format!("packages/{package}/src/{helper}.ts"), source);
    }
    files.insert(
        format!("packages/{package}/test/{lower}.test.ts"),
        format!(
            "import {{ post{entity} }} from \"../src/routes.js\";\n\nit(\"creates a {lower} for valid input\", async () => {{\n  const res = await post{entity}({{ name: \"first\" }}, {{ db: mockDb, tenantId: \"t1\" }});\n  expect(res.name).toBe(\"first\");\n}});\n"
        ),
    );
    files.insert(
        format!("db/migrations/{:04}_{package}.sql", 10 + nth),
        format!(
            "CREATE TABLE {package}.{table} (\n  id uuid PRIMARY KEY DEFAULT gen_random_uuid(),\n  tenant_id uuid NOT NULL,\n  name text NOT NULL\n);\nALTER TABLE {package}.{table} ENABLE ROW LEVEL SECURITY;\nALTER TABLE {package}.{table} FORCE ROW LEVEL SECURITY;\nCREATE POLICY {package}_tenant_isolation ON {package}.{table}\n  USING (tenant_id = current_setting('app.tenant_id', true)::uuid);\n"
        ),
    );
    // The messages of the part: the one its route can raise, and one for each thing it does.
    let mut messages = format!("  \"{package}.invalid_name\": \"A name is required\",\n");
    for verb in VERBS {
        messages.push_str(&format!(
            "  \"{package}.{verb}.done\": \"The {lower} was updated ({verb})\",\n"
        ));
    }
    messages
}

fn build_demo_fixture() -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();
    let mut messages_of_parts = String::new();
    for (nth, part) in PARTS.iter().enumerate() {
        messages_of_parts.push_str(&add_part(&mut files, nth, *part));
    }
    files.insert(
        "db/migrations/0001_init.sql".to_owned(),
        r#"CREATE TABLE billing.invoices (
  id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
  tenant_id uuid NOT NULL,
  amount_cents integer NOT NULL CHECK (amount_cents > 0)
);
ALTER TABLE billing.invoices ENABLE ROW LEVEL SECURITY;
ALTER TABLE billing.invoices FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON billing.invoices
  USING (tenant_id = current_setting('app.tenant_id', true)::uuid)
  WITH CHECK (tenant_id = current_setting('app.tenant_id', true)::uuid);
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
        format!(
            "{{\n  // Auth copy — untouched sibling\n  \"auth.login\": \"Sign in\",\n  \"auth.logout\": \"Sign out\",\n{messages_of_parts}  \"invoice.created\": \"Invoice #{{id}} created\",\n  \"invoice.invalid_amount\": \"Amount must be > 0\"\n}}\n"
        ),
    );
    files.insert(
        "packages/billing/src/status.ts".to_owned(),
        "export type InvoiceStatus = \"draft\" | \"paid\";\n".to_owned(),
    );
    files.insert(
        "packages/billing/src/dto.ts".to_owned(),
        "export interface CreateInvoiceDTO {\n  amountCents: number;\n  currency?: string;\n}\n"
            .to_owned(),
    );
    files.insert(
        "packages/billing/src/service.ts".to_owned(),
        r#"import type { CreateInvoiceDTO } from "./dto.js";

export async function createInvoice(db: any, tenantId: string, input: CreateInvoiceDTO) {
  return db
    .insertInto("billing.invoices")
    .values({ tenant_id: tenantId, amount_cents: input.amountCents })
    .executeTakeFirstOrThrow();
}

// Unrelated sibling helper (excluded from POST /v1/invoices slice!)
export function formatReceiptNumber(seq: number): string {
  return `INV-${String(seq).padStart(6, "0")}`;
}
"#
        .to_owned()
            + &more_of_a_service("Invoice", "billing.invoices"),
    );
    files.insert(
        "packages/billing/src/routes.ts".to_owned(),
        r#"import type { CreateInvoiceDTO } from "./dto.js";
import type { InvoiceStatus } from "./status.js";
import { createInvoice } from "./service.js";

export async function postInvoice(req: CreateInvoiceDTO, ctx: any) {
  if (req.amountCents <= 0) {
    throw new ValidationError("invoice.invalid_amount");
  }
  return createInvoice(ctx.db, ctx.tenantId, req);
}

export async function getInvoice(id: string) {
  return { id, status: "paid" as InvoiceStatus };
}

router.post("/v1/invoices", postInvoice);
router.get("/v1/invoices/:id", getInvoice);
"#
        .replace(
            "import { createInvoice } from",
            &format!("import {{ createInvoice, {} }} from", verbs_of("Invoice")),
        ) + &more_routes("Invoice", "invoices"),
    );
    files.insert(
        "packages/billing/src/report.ts".to_owned(),
        r#"import type { InvoiceStatus } from "./status.js";

export function formatStatus(status: InvoiceStatus): string {
  switch (status) {
    case "draft": return "Draft";
    case "paid": return "Paid";
  }
}
"#
        .to_owned(),
    );
    files.insert(
        "packages/billing/test/invoice.test.ts".to_owned(),
        r#"import { postInvoice } from "../src/routes.js";

it("creates an invoice for valid input", async () => {
  const res = await postInvoice({ amountCents: 2500 }, { db: mockDb, tenantId: "t1" });
  expect(res.amount_cents).toBe(2500);
});
"#
        .to_owned(),
    );
    files
}

#[cfg(test)]
mod tests {
    use super::{build_demo_fixture, expect, run_swarm_demo};
    use facet_core::{OutcomeStatus, StageResponse};

    fn ended_as(status: OutcomeStatus, message: Option<&str>) -> StageResponse {
        StageResponse {
            status,
            tx_id: "tx".to_owned(),
            commit_lsn: None,
            physical_files_impacted: Vec::new(),
            diagnostics: Vec::new(),
            test_summary: None,
            auto_expanded_anchors: Vec::new(),
            conflict_witness: None,
            message: message.map(str::to_owned),
        }
    }

    #[test]
    fn a_step_that_ends_otherwise_than_told_stops_the_demo() {
        let committed = ended_as(OutcomeStatus::Committed, None);
        assert_eq!(
            expect(&committed, OutcomeStatus::Committed, "the commit"),
            Ok(())
        );

        let stopped = ended_as(OutcomeStatus::SsiConflict, Some("somebody was first"));
        let said = expect(&stopped, OutcomeStatus::Committed, "the commit")
            .expect_err("a conflict is not a commit");
        assert!(said.contains("the commit"), "{said}");
        assert!(said.contains("SsiConflict"), "{said}");
        assert!(said.contains("somebody was first"), "{said}");
    }

    #[test]
    fn the_demo_plays_in_a_repository_the_size_of_a_small_product() {
        let files = build_demo_fixture();
        assert!(files.len() >= 90, "{} files", files.len());
        // The story changes it and leaves an audit trail that verifies.
        let coord = run_swarm_demo().expect("the demo");
        assert!(coord.audit_ledger().verify_chain());
        assert!(coord.current_lsn() > 5, "change {}", coord.current_lsn());
    }
}
