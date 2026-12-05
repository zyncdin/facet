use facet_core::{AnchorScheme, SliceMode};
use facet_cst::validate_syntax;
use facet_graph::{plan_slice, EdgeKind, PolyglotGraph, SliceRequest};
use facet_lens::project_slice;
use facet_policy::{FacetConfig, PolicyEngine};
use std::collections::{BTreeMap, BTreeSet};

fn has_edge(graph: &PolyglotGraph, from_sel: &str, to_sel: &str, kind: EdgeKind) -> bool {
    graph.forward.iter().any(|(from_uri, edges)| {
        from_uri.selector() == from_sel
            && edges
                .iter()
                .any(|e| e.kind == kind && e.to.selector() == to_sel)
    })
}

fn has_edge_matching_path(
    graph: &PolyglotGraph,
    from_path_suffix: &str,
    from_sel: &str,
    to_path_suffix: &str,
    to_sel: &str,
    kind: EdgeKind,
) -> bool {
    graph.forward.iter().any(|(from_uri, edges)| {
        from_uri.path().ends_with(from_path_suffix)
            && from_uri.selector() == from_sel
            && edges.iter().any(|e| {
                e.kind == kind && e.to.path().ends_with(to_path_suffix) && e.to.selector() == to_sel
            })
    })
}

#[test]
fn polyglot_backend_and_cross_layer_recall() {
    let mut files = BTreeMap::new();

    // --- 1. PostgreSQL migrations (table + forced RLS) ---
    files.insert(
        "modules/billing/db/migrations/0001_init.sql".to_owned(),
        r#"CREATE TABLE billing.tax_ids (
  id uuid PRIMARY KEY,
  tenant_id uuid NOT NULL,
  value text NOT NULL
);
ALTER TABLE billing.tax_ids ENABLE ROW LEVEL SECURITY;
ALTER TABLE billing.tax_ids FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON billing.tax_ids
  USING (tenant_id = current_setting('app.tenant_id', true)::uuid);

CREATE TABLE public.invoices (
  id uuid PRIMARY KEY,
  amount_cents integer NOT NULL
);

CREATE TABLE public.refunds (
  id uuid PRIMARY KEY,
  invoice_id uuid NOT NULL
);
"#
        .to_owned(),
    );

    // --- 2. i18n catalogues (primary en.json vs secondary ar.json) ---
    files.insert(
        "modules/billing/messages/ar.json".to_owned(),
        r#"{ "billing": { "errors": { "tax_id": { "not_found": "غير موجود" } } } }"#.to_owned(),
    );
    files.insert(
        "modules/billing/messages/en.json".to_owned(),
        r#"{ "billing": { "errors": { "tax_id": { "not_found": "Tax ID not found." } } } }"#
            .to_owned(),
    );

    // --- 3. TypeScript full-stack (routes, DI service, events, jobs, Drizzle, UI hook) ---
    files.insert(
        "modules/billing/contracts/events.ts".to_owned(),
        "export const billingEvents = {\n  'billing.account.updated': e.v(1, t.object({ tenantId: t.uuid() })),\n}\n"
            .to_owned(),
    );
    files.insert(
        "modules/billing/api/jobs.ts".to_owned(),
        r#"export const billingJobs = {
  'billing.tax-id-verify': job('billing.tax-id-verify', async (jc) => {
    return jc.db.selectFrom('tax_ids').selectAll().execute()
  }),
}
"#
        .to_owned(),
    );
    files.insert(
        "modules/billing/api/consumers.ts".to_owned(),
        r#"export function createConsumers() {
  return {
    'billing.account.updated': consumerOf(billingEvents, 'billing.account.updated', async (ev, cx) => {
      await cx.enqueueJob('billing.tax-id-verify', { id: ev.id })
    }),
  }
}
"#
        .to_owned(),
    );
    files.insert(
        "modules/billing/api/services/accounts.ts".to_owned(),
        r#"export function createAccountsService(runtime: any) {
  return {
    async addTaxId(ctx: any, body: any) {
      await runtime.deps.events.publish(ctx, 'billing.account.updated', { id: body.id })
      await runtime.enqueueJob('billing.tax-id-verify', { id: body.id })
      return runtime.db.insertInto('tax_ids').values(body).execute()
    },
    async deleteTaxId(ctx: any, id: string) {
      const res = await runtime.db.deleteFrom('tax_ids').where('id', '=', id).execute()
      if (!res) throw billingError('billing.tax_id.not_found')
    },
  }
}
"#
        .to_owned(),
    );
    files.insert(
        "modules/billing/api/routes/console.ts".to_owned(),
        r#"export const consoleRoutes = moduleRoutes(manifest, 'console')
  .post('/account/tax-ids', async ({ ctx, body, services }) => services.accounts.addTaxId(ctx, body))
  .delete(
    '/account/tax-ids/:id',
    async ({ ctx, params, services }) => services.accounts.deleteTaxId(ctx, params.id),
    { errors: routeErrors('billing.tax_id.not_found') },
  )
"#
        .to_owned(),
    );
    files.insert(
        "modules/billing/ui/client/hooks.ts".to_owned(),
        r#"/** Add tax ID (`POST /v1/console/billing/account/tax-ids`). */
export function useAddTaxId() {
  return client.console.account['tax-ids'].post({})
}
"#
        .to_owned(),
    );

    // --- 4. Python FastAPI + Enum + pytest + phantom comment/string guard ---
    files.insert(
        "py_billing/phantom.py".to_owned(),
        r#"def PhantomCommentTarget():
    return 1

def PhantomStringTarget():
    return 2
"#
        .to_owned(),
    );
    files.insert(
        "py_billing/service.py".to_owned(),
        r#"from enum import Enum

class PyInvoiceStatus(Enum):
    DRAFT = "draft"
    PAID = "paid"

class PyBillingService:
    async def archive_tax_id(self, tax_id: str):
        # PhantomCommentTarget must NOT link from a comment
        label = "PhantomStringTarget must NOT link from a string"
        return (tax_id, label, PyInvoiceStatus.PAID)
"#
        .to_owned(),
    );
    files.insert(
        "py_billing/routes.py".to_owned(),
        r#"from py_billing.service import PyBillingService

@router.delete("/py/tax-ids/{tax_id}")
async def handle_archive_tax_id(tax_id: str, billing: PyBillingService):
    return await billing.archive_tax_id(tax_id)

def test_archive_tax_id():
    return handle_archive_tax_id("t1", PyBillingService())
"#
        .to_owned(),
    );

    // --- 5. Go Gin + receiver method + iota enum + SQL + Test ---
    files.insert(
        "pkg/billing/service_test.go".to_owned(),
        r#"package billing

type GoInvoiceStatus int

const (
	GoInvoiceDraft GoInvoiceStatus = iota
	GoInvoicePaid
)

type GoInvoiceRepo struct{}

func (r *GoInvoiceRepo) PersistInvoice(sql string) error {
	_ = sql
	return nil
}

type GoBillingService struct {
	repo *GoInvoiceRepo
}

func (s *GoBillingService) CreateGoInvoice() error {
	q := `SELECT id FROM invoices`
	return s.repo.PersistInvoice(q)
}

func RegisterGoRoutes(r *Router, svc *GoBillingService) {
	r.POST("/v1/invoices", svc.CreateGoInvoice)
}

func TestCreateGoInvoice(t *testing.T) {
	var svc GoBillingService
	_ = svc.CreateGoInvoice()
}
"#
        .to_owned(),
    );

    // --- 6. Java Spring + JPA + service + JUnit @Test ---
    files.insert(
        "java_billing/RefundService.java".to_owned(),
        r#"package com.acme.billing;

public class RefundService {
    public String issueJavaRefund(String id) {
        return id;
    }
}
"#
        .to_owned(),
    );
    files.insert(
        "java_billing/RefundController.java".to_owned(),
        r#"package com.acme.billing;

import com.acme.billing.RefundService;

@RestController
@RequestMapping("/v1/java-billing")
@Table(name = "refunds")
public class RefundController {
    @PostMapping("/payments/{id}/refunds")
    public String createJavaRefund(String id, RefundService refundService) {
        return refundService.issueJavaRefund(id);
    }

    @Test
    public void testCreateJavaRefund() {
        createJavaRefund("123", new RefundService());
    }
}
"#
        .to_owned(),
    );

    // --- 7. C# ASP.NET + repo + xUnit [Fact] ---
    files.insert(
        "dotnet/AccountsRepo.cs".to_owned(),
        r#"namespace Acme.Billing;

public class AccountsRepo
{
    public void RemoveCsharpTaxId(string id)
    {
    }
}
"#
        .to_owned(),
    );
    files.insert(
        "dotnet/TaxIdsController.cs".to_owned(),
        r#"using Acme.Billing;

namespace Acme.Billing;

[Route("api/cs-tax-ids")]
public class TaxIdsController
{
    [HttpDelete("{id}")]
    public void DeleteCsharpTaxId(string id, AccountsRepo accounts)
    {
        accounts.RemoveCsharpTaxId(id);
    }

    [Fact]
    public void RejectsMissingCsharpTaxId()
    {
        DeleteCsharpTaxId("none", new AccountsRepo());
    }
}
"#
        .to_owned(),
    );

    // --- 8. C++ enum class + out-of-line method + GoogleTest ---
    files.insert(
        "cpp/ledger.cpp".to_owned(),
        r#"enum class LedgerState { Open, Closed };

class LedgerEngine {
public:
    void postLedgerEntry(int amount) {
        int x = amount;
        (void)x;
    }
};

void LedgerEngine::reconcileLedger() {
    postLedgerEntry(100);
}

TEST(LedgerSuite, ReconcilesBalance) {
    LedgerEngine eng;
    eng.reconcileLedger();
}
"#
        .to_owned(),
    );

    // --- 9. Ruby Rails model + enum + route + RSpec ---
    files.insert(
        "ruby/app/models/invoice.rb".to_owned(),
        r#"class RubyInvoice < ApplicationRecord
  self.table_name = 'invoices'
  enum :status, { draft: 0, paid: 1 }

  def calculate_ruby_total(tax_rate)
    tax_rate * 100
  end
end

get '/v1/ruby-invoices', to: 'invoices#index'

it 'calculates ruby total' do
  RubyInvoice.new.calculate_ruby_total(0.1)
end
"#
        .to_owned(),
    );

    // --- 10. Rust service + #[test] ---
    files.insert(
        "rust_billing/src/lib.rs".to_owned(),
        r#"pub fn settle_rust_invoice(amount: u64) -> u64 {
    amount
}

#[test]
fn settles_rust_invoice_cleanly() {
    assert_eq!(settle_rust_invoice(42), 42);
}
"#
        .to_owned(),
    );

    // --- 11. Schema & IDL layers (Prisma, GraphQL, Protobuf, OpenAPI YAML) ---
    files.insert(
        "prisma/schema.prisma".to_owned(),
        r#"enum PrismaInvoiceStatus {
  DRAFT
  PAID
}

model PrismaInvoice {
  id     String              @id
  status PrismaInvoiceStatus
  @@map("invoices")
}
"#
        .to_owned(),
    );
    files.insert(
        "api/schema.graphql".to_owned(),
        r#"type GqlRefund {
  id: ID!
}
type Mutation {
  issueJavaRefund(id: ID!): GqlRefund!
}
"#
        .to_owned(),
    );
    files.insert(
        "proto/billing.proto".to_owned(),
        r#"syntax = "proto3";
message VoidRequest { string id = 1; }
message VoidReply { bool ok = 1; }
service BillingRpc {
  rpc CreateGoInvoice(VoidRequest) returns (VoidReply);
}
"#
        .to_owned(),
    );
    files.insert(
        "openapi/billing.yaml".to_owned(),
        r#"openapi: 3.1.0
paths:
  /v1/invoices:
    post:
      operationId: postInvoice
      requestBody:
        content:
          application/json:
            schema:
              $ref: '#/components/schemas/CreateInvoiceBody'
components:
  schemas:
    CreateInvoiceBody:
      type: object
      properties:
        amountCents:
          type: integer
"#
        .to_owned(),
    );

    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
    let graph = PolyglotGraph::build_from_files(files, &policy).expect("polyglot graph");

    // Ground-truth expected edges across all layers & languages.
    let expected_edges: Vec<(&str, &str, EdgeKind)> = vec![
        // TypeScript + SQL + RLS + i18n + Events + Jobs + UI-to-API
        (
            "consoleRoutes[DELETE /account/tax-ids/:id]",
            "createAccountsService.deleteTaxId",
            EdgeKind::Calls,
        ),
        (
            "createAccountsService.deleteTaxId",
            "table:billing.tax_ids",
            EdgeKind::QueriesTable,
        ),
        (
            "table:billing.tax_ids",
            "policy:billing.tax_ids.tenant_isolation",
            EdgeKind::GovernsTable,
        ),
        (
            "createAccountsService.deleteTaxId",
            "key:billing.errors.tax_id.not_found",
            EdgeKind::UsesI18nKey,
        ),
        (
            "createAccountsService.addTaxId",
            "event:billing.account.updated",
            EdgeKind::PublishesEvent,
        ),
        (
            "createAccountsService.addTaxId",
            "consumer:billing.account.updated",
            EdgeKind::PublishesEvent,
        ),
        (
            "createAccountsService.addTaxId",
            "job:billing.tax-id-verify",
            EdgeKind::EnqueuesJob,
        ),
        (
            "useAddTaxId",
            "consoleRoutes[POST /account/tax-ids]",
            EdgeKind::CallsApi,
        ),
        // Python
        (
            "handle_archive_tax_id",
            "PyBillingService.archive_tax_id",
            EdgeKind::Calls,
        ),
        (
            "PyBillingService.archive_tax_id",
            "PyInvoiceStatus",
            EdgeKind::ReferencesType,
        ),
        (
            "test_archive_tax_id",
            "handle_archive_tax_id",
            EdgeKind::TestsSubject,
        ),
        // Go
        (
            "GoBillingService.CreateGoInvoice",
            "GoInvoiceRepo.PersistInvoice",
            EdgeKind::Calls,
        ),
        (
            "GoBillingService.CreateGoInvoice",
            "table:public.invoices",
            EdgeKind::QueriesTable,
        ),
        (
            "TestCreateGoInvoice",
            "GoBillingService.CreateGoInvoice",
            EdgeKind::TestsSubject,
        ),
        // Java
        (
            "RefundController.createJavaRefund",
            "RefundService.issueJavaRefund",
            EdgeKind::Calls,
        ),
        (
            "RefundController",
            "table:public.refunds",
            EdgeKind::QueriesTable,
        ),
        (
            "RefundController.testCreateJavaRefund",
            "RefundController.createJavaRefund",
            EdgeKind::TestsSubject,
        ),
        // C#
        (
            "TaxIdsController.DeleteCsharpTaxId",
            "AccountsRepo.RemoveCsharpTaxId",
            EdgeKind::Calls,
        ),
        (
            "TaxIdsController.RejectsMissingCsharpTaxId",
            "TaxIdsController.DeleteCsharpTaxId",
            EdgeKind::TestsSubject,
        ),
        // C++
        (
            "LedgerEngine.reconcileLedger",
            "LedgerEngine.postLedgerEntry",
            EdgeKind::Calls,
        ),
        (
            "test:LedgerSuite_ReconcilesBalance",
            "LedgerEngine.reconcileLedger",
            EdgeKind::TestsSubject,
        ),
        // Ruby
        (
            "RubyInvoice",
            "table:public.invoices",
            EdgeKind::QueriesTable,
        ),
        (
            "test:calculates_ruby_total",
            "RubyInvoice.calculate_ruby_total",
            EdgeKind::TestsSubject,
        ),
        // Rust
        (
            "settles_rust_invoice_cleanly",
            "settle_rust_invoice",
            EdgeKind::TestsSubject,
        ),
        // Prisma + GraphQL + Protobuf + OpenAPI
        (
            "model:PrismaInvoice",
            "table:public.invoices",
            EdgeKind::DefinesContract,
        ),
        (
            "model:PrismaInvoice",
            "enum:PrismaInvoiceStatus",
            EdgeKind::ReferencesType,
        ),
        (
            "Mutation.issueJavaRefund",
            "RefundService.issueJavaRefund",
            EdgeKind::DefinesContract,
        ),
        (
            "rpc:BillingRpc.CreateGoInvoice",
            "GoBillingService.CreateGoInvoice",
            EdgeKind::DefinesContract,
        ),
        (
            "openapi:POST /v1/invoices",
            "GoBillingService.CreateGoInvoice",
            EdgeKind::DefinesContract,
        ),
        (
            "openapi:POST /v1/invoices",
            "schema:CreateInvoiceBody",
            EdgeKind::Calls,
        ),
    ];

    let mut matched = 0usize;
    let mut missing = Vec::new();
    for &(from_sel, to_sel, kind) in &expected_edges {
        if has_edge(&graph, from_sel, to_sel, kind) {
            matched += 1;
        } else {
            missing.push(format!("{from_sel} --({kind:?})--> {to_sel}"));
        }
    }

    let recall = matched as f64 / expected_edges.len() as f64;
    assert!(
        missing.is_empty(),
        "golden linker recall {matched}/{} ({:.1}%), missing edges:\n  {}",
        expected_edges.len(),
        recall * 100.0,
        missing.join("\n  ")
    );

    // Precision guards: comments, string literals, and secondary locales must NOT produce false edges.
    let mut phantom_edges = Vec::new();
    if has_edge(
        &graph,
        "PyBillingService.archive_tax_id",
        "PhantomCommentTarget",
        EdgeKind::Calls,
    ) {
        phantom_edges.push("PyBillingService.archive_tax_id -> PhantomCommentTarget");
    }
    if has_edge(
        &graph,
        "PyBillingService.archive_tax_id",
        "PhantomStringTarget",
        EdgeKind::Calls,
    ) {
        phantom_edges.push("PyBillingService.archive_tax_id -> PhantomStringTarget");
    }
    if has_edge_matching_path(
        &graph,
        "accounts.ts",
        "createAccountsService.deleteTaxId",
        "ar.json",
        "key:billing.errors.tax_id.not_found",
        EdgeKind::UsesI18nKey,
    ) {
        phantom_edges.push("deleteTaxId -> ar.json (secondary locale)");
    }

    let precision = matched as f64 / (matched + phantom_edges.len()) as f64;
    assert!(
        phantom_edges.is_empty() && precision >= 0.95,
        "phantom edges detected (precision {:.1}%): {phantom_edges:?}",
        precision * 100.0
    );

    println!(
        "golden_linker_recall: {matched}/{} expected edges (recall={:.1}%, precision={:.1}%)",
        expected_edges.len(),
        recall * 100.0,
        precision * 100.0
    );
}

#[test]
fn expanded_treesitter_languages_extract_and_validate() {
    let mut files = BTreeMap::new();

    // C cross-file call
    files.insert(
        "c_src/math_ops.c".to_owned(),
        "int add_pair(int a, int b) {\n    return a + b;\n}\n".to_owned(),
    );
    files.insert(
        "c_src/driver.c".to_owned(),
        "#include \"math_ops.h\"\nint compute_sum(int x) {\n    return add_pair(x, 1);\n}\n"
            .to_owned(),
    );

    // PHP cross-file method call
    files.insert(
        "php_src/Ledger.php".to_owned(),
        "<?php\nclass Ledger {\n  public function recordEntry($amt) { return $amt; }\n}\n"
            .to_owned(),
    );
    files.insert(
        "php_src/InvoiceController.php".to_owned(),
        "<?php\nuse App\\Ledger;\nclass InvoiceController {\n  public function createInvoice($ledger) {\n    return $ledger->recordEntry(10);\n  }\n}\n"
            .to_owned(),
    );

    // Kotlin cross-file method call
    files.insert(
        "kt_src/InvoiceRepo.kt".to_owned(),
        "class InvoiceRepo {\n  fun saveInvoice(id: String) { }\n}\n".to_owned(),
    );
    files.insert(
        "kt_src/BillingService.kt".to_owned(),
        "import com.acme.InvoiceRepo\nclass BillingService {\n  fun chargeCard(repo: InvoiceRepo) {\n    repo.saveInvoice(\"1\")\n  }\n}\n"
            .to_owned(),
    );

    // Swift cross-file method call
    files.insert(
        "swift_src/Gateway.swift".to_owned(),
        "struct PaymentGateway {\n  func capturePayment(id: String) {}\n}\n".to_owned(),
    );
    files.insert(
        "swift_src/InvoiceService.swift".to_owned(),
        "struct InvoiceService {\n  func settleInvoice(gateway: PaymentGateway) {\n    gateway.capturePayment(id: \"1\")\n  }\n}\n"
            .to_owned(),
    );

    // Bash cross-file function call
    files.insert(
        "scripts/common.sh".to_owned(),
        "build_artifact() {\n  echo ok\n}\n".to_owned(),
    );
    files.insert(
        "scripts/deploy.sh".to_owned(),
        "source ./common.sh\ndeploy_service() {\n  build_artifact\n}\n".to_owned(),
    );

    // HCL / Terraform cross-block reference
    files.insert(
        "infra/main.tf".to_owned(),
        "variable \"region\" {\n  default = \"us-east-1\"\n}\nresource \"aws_s3_bucket\" \"assets\" {\n  bucket = var.region\n}\n"
            .to_owned(),
    );

    // HTML & CSS
    files.insert(
        "web/index.html".to_owned(),
        "<html><body><section id=\"hero\"><h1>Facet</h1></section></body></html>\n".to_owned(),
    );
    files.insert(
        "web/styles.css".to_owned(),
        ".btn-primary {\n  color: white;\n}\n".to_owned(),
    );

    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
    let graph = PolyglotGraph::build_from_files(files, &policy).expect("expanded graph");

    // Verify all 8 languages produced expected anchors and cross-file edges.
    assert!(has_edge(&graph, "compute_sum", "add_pair", EdgeKind::Calls));
    assert!(has_edge(
        &graph,
        "InvoiceController.createInvoice",
        "Ledger.recordEntry",
        EdgeKind::Calls
    ));
    assert!(has_edge(
        &graph,
        "BillingService.chargeCard",
        "InvoiceRepo.saveInvoice",
        EdgeKind::Calls
    ));
    assert!(has_edge(
        &graph,
        "InvoiceService.settleInvoice",
        "PaymentGateway.capturePayment",
        EdgeKind::Calls
    ));
    assert!(has_edge(
        &graph,
        "deploy_service",
        "build_artifact",
        EdgeKind::Calls
    ));
    assert!(has_edge(
        &graph,
        "resource:aws_s3_bucket.assets",
        "variable:region",
        EdgeKind::Calls
    ));
    assert!(graph
        .nodes
        .keys()
        .any(|u| u.scheme() == AnchorScheme::Html && u.selector() == "section#hero"));
    assert!(graph
        .nodes
        .keys()
        .any(|u| u.scheme() == AnchorScheme::Css && u.selector() == ".btn-primary"));

    // Verify real Tree-sitter grammar validation rejects malformed syntax in all 8 languages.
    let malformed = [
        ("bad.c", AnchorScheme::C, "int f( { return 1; }\n"),
        (
            "bad.php",
            AnchorScheme::Php,
            "<?php class X { function f( { } }\n",
        ),
        ("bad.kt", AnchorScheme::Kotlin, "class X { fun f( { } }\n"),
        (
            "bad.swift",
            AnchorScheme::Swift,
            "struct X { func f( -> Int { 1 } }\n",
        ),
        (
            "bad.sh",
            AnchorScheme::Bash,
            "if [ 1 = 1 ; then\n  echo hi\n",
        ),
        (
            "bad.tf",
            AnchorScheme::Hcl,
            "resource \"aws_s3_bucket\" \"a\" {\n  bucket =\n",
        ),
        ("bad.css", AnchorScheme::Css, ".broken { color: ;;; {{{ }\n"),
    ];
    for (path, scheme, src) in malformed {
        assert!(
            validate_syntax(path, scheme, src).is_err(),
            "expected validate_syntax error for malformed {path}"
        );
    }
}

#[test]
fn unresolved_references_surfaced_in_plan_and_slice_header() {
    let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");

    // Part A: Intentionally unresolved table, i18n key, outbound API, local import, and ambiguous member call.
    let mut dirty_files = BTreeMap::new();
    dirty_files.insert(
        "src/workers/alpha.ts".to_owned(),
        "export class AlphaWorker {\n  dispatchWork(id: string) { return id }\n}\n".to_owned(),
    );
    dirty_files.insert(
        "src/workers/beta.ts".to_owned(),
        "export class BetaWorker {\n  dispatchWork(id: string) { return id }\n}\n".to_owned(),
    );
    dirty_files.insert(
        "src/ui/orchestrator.ts".to_owned(),
        r#"import { missingHelper } from './missing_helper'

export async function runOrchestrator(db: any, worker: any, serverApi: any) {
  missingHelper()
  worker.dispatchWork('job-1')
  await serverApi.post('/v1/unimplemented', {})
  await db.selectFrom('legacy_audit_log').execute()
  throw billingError('billing.missing_key')
}
"#
        .to_owned(),
    );

    let dirty_graph = PolyglotGraph::build_from_files(dirty_files, &policy).expect("dirty graph");
    let dirty_plan = plan_slice(
        &dirty_graph,
        &policy,
        &SliceRequest {
            target: "runOrchestrator".to_owned(),
            depth: 1,
            token_budget: 4000,
            include_callers: false,
            include_tests: false,
            agent_role: None,
        },
    );

    let summary: BTreeSet<(String, String, String)> = dirty_plan
        .unresolved_refs
        .iter()
        .map(|u| (u.kind.clone(), u.target.clone(), u.reason.clone()))
        .collect();

    assert!(
        summary.contains(&(
            "table".to_owned(),
            "legacy_audit_log".to_owned(),
            "missing_target".to_owned()
        )),
        "missing unresolved table ref: {summary:?}"
    );
    assert!(
        summary.contains(&(
            "i18n".to_owned(),
            "billing.missing_key".to_owned(),
            "missing_target".to_owned()
        )),
        "missing unresolved i18n ref: {summary:?}"
    );
    assert!(
        summary.contains(&(
            "api".to_owned(),
            "POST /v1/unimplemented".to_owned(),
            "missing_target".to_owned()
        )),
        "missing unresolved api ref: {summary:?}"
    );
    assert!(
        summary.contains(&(
            "symbol".to_owned(),
            "missingHelper".to_owned(),
            "missing_target".to_owned()
        )),
        "missing unresolved local import symbol ref: {summary:?}"
    );
    assert!(
        summary.contains(&(
            "member_call".to_owned(),
            "worker.dispatchWork".to_owned(),
            "ambiguous".to_owned()
        )),
        "missing ambiguous member_call ref: {summary:?}"
    );

    let projected = project_slice(
        &dirty_graph,
        &dirty_plan,
        "tx_unresolved",
        1,
        SliceMode::Interactive,
    );
    let rendered = projected.document.render();
    assert!(
        rendered.contains("/// NOTES:") && rendered.contains("unresolved_refs=["),
        "expected unresolved_refs in slice header:\n{rendered}"
    );
    assert!(rendered.contains("table:legacy_audit_log (missing_target)"));
    assert!(rendered.contains("i18n:billing.missing_key (missing_target)"));
    assert!(rendered.contains("api:POST /v1/unimplemented (missing_target)"));
    assert!(rendered.contains("symbol:missingHelper (missing_target)"));
    assert!(rendered.contains("member_call:worker.dispatchWork (ambiguous)"));

    // Part B: Cleanly wired fixture produces ZERO unresolved references (no false positives!).
    let mut clean_files = BTreeMap::new();
    clean_files.insert(
        "db/migrations/0001_init.sql".to_owned(),
        "CREATE TABLE public.invoices (id uuid PRIMARY KEY);\n".to_owned(),
    );
    clean_files.insert(
        "messages/en.json".to_owned(),
        r#"{ "billing": { "errors": { "invalid_amount": "Invalid amount" } } }"#.to_owned(),
    );
    clean_files.insert(
        "src/helper.ts".to_owned(),
        "export function normalizeAmount(n: number) { return Math.max(0, n) }\n".to_owned(),
    );
    clean_files.insert(
        "src/service.ts".to_owned(),
        r#"import { normalizeAmount } from './helper'

export async function recordInvoice(db: any, amount: number) {
  const safe = normalizeAmount(amount)
  if (safe <= 0) throw billingError('billing.invalid_amount')
  return db.insertInto('invoices').values({ amount: safe }).execute()
}
"#
        .to_owned(),
    );

    let clean_graph = PolyglotGraph::build_from_files(clean_files, &policy).expect("clean graph");
    let clean_plan = plan_slice(
        &clean_graph,
        &policy,
        &SliceRequest {
            target: "recordInvoice".to_owned(),
            depth: 2,
            token_budget: 4000,
            include_callers: false,
            include_tests: false,
            agent_role: None,
        },
    );
    assert!(
        clean_plan.unresolved_refs.is_empty(),
        "expected zero false-positive unresolved refs on clean fixture, got: {:?}",
        clean_plan.unresolved_refs
    );
    let clean_projected = project_slice(
        &clean_graph,
        &clean_plan,
        "tx_clean",
        1,
        SliceMode::Interactive,
    );
    assert!(
        clean_projected.document.header.notes.is_none(),
        "expected no header notes on clean slice, got: {:?}",
        clean_projected.document.header.notes
    );
}
