# 03. Virtual Slice Format and Grammar Specification

## 1. Design Goals of the Slice Intermediate Representation (IR)

The Facet Virtual Slice IR is the exact textual surface an AI coding agent reads and edits. It is designed around four empirical constraints of LLM tokenizers and attention heads:

1. **Zero Syntactic Ceremony Overhead:** Avoid heavy XML/JSON escaping around source code (which inflates token counts by 30–60% and induces escaping bugs). Code blocks inside a slice remain **native, unescaped source code** in their respective languages.
2. **Unambiguous Block Delimitation:** Delimiters must never collide with valid code inside TypeScript, Rust, Python, Go, SQL, JSON, or Markdown, and must be trivially parseable by a deterministic O(n) single-pass scanner.
3. **Self-Describing Inline Contracts:** Access permissions, cross-file invariants, caller counts, and structural hashes sit directly on the block header line so the agent never has to cross-reference a separate metadata table.
4. **Compact Anchor Stability:** Anchors are structurally addressed (by symbol/selector path, not fragile line numbers), remaining stable even when lines are inserted above or below inside the physical file.

---

## 2. Formal EBNF Grammar

```ebnf
SliceDocument   ::= SliceHeader LF (Block LF)* EOF

SliceHeader     ::= "/// FACET SLICE" SP SliceId SP "lsn=" UInt SP "tx=" TxId
                    SP "target=" QuotedString SP "tokens=" UInt "/" UInt
                    (SP HeaderFlag)* LF
                    ("/// PREDICATES:" SP PredicateList LF)?
                    ("/// NOTES:" SP FreeText LF)?

HeaderFlag      ::= "mode=" ("interactive" | "strict")
                  | "expanded=" UInt
                  | "stale=true"

Block           ::= BlockHeader LF BlockBody LF BlockFooter

BlockHeader     ::= "/// @anchor(" AnchorUri ")" SP "[" AccessMode "]"
                    SP "@hash(" Hex12 ")"
                    (SP MetaTag)*

BlockFooter     ::= "/// @end(" ShortId ")"

BlockBody       ::= (* raw UTF-8 source text; any line starting with "/// @"
                       inside physical source is escaped as "/// @@" on get
                       and unescaped symmetrically on putback *)

AnchorUri       ::= Scheme ":" RelPath "#" Selector
Scheme          ::= "ts" | "js" | "py" | "rs" | "go" | "sql" | "json"
                  | "toml" | "yaml" | "i18n" | "http" | "env" | "text"
RelPath         ::= (* POSIX-normalized workspace-relative path, no "..", no leading "/" *)
Selector        ::= (* Language-specific structural selector; see §3 *)

AccessMode      ::= "writable"
                  | "writable:additive"
                  | "readonly:boundary"
                  | "readonly:policy"

MetaTag         ::= "@id(" ShortId ")"
                  | "@callers(" UInt ("," SampleRefs)? ")"
                  | "@invariants(" QuotedString ")"
                  | "@folded(" RelPath ".." RelPath ")"
                  | "@reason(" SliceReason ")"
                  | "@stale(" StaleReason ")"

SliceReason     ::= "target" | "callee" | "caller" | "type" | "schema"
                  | "policy" | "i18n" | "test" | "expanded:diagnostic"

StaleReason     ::= "peer_commit" | "human_edit" | "signature_changed"

ShortId         ::= [a-z0-9]{4,8}
Hex12           ::= [0-9a-f]{12}
```

### Escaping Law (Guaranteed Collision-Freedom)
If a physical source file literally contains a comment line beginning with `/// @` (for example, a Rust doc-comment discussing Facet itself), `get()` prefixes one additional `@` (`/// @@...`) and `putback()` strips exactly one `@` from any `/// @@` line inside a block body. This makes block framing **100% bijective for arbitrary UTF-8 source text**.

---

## 3. Canonical `@anchor` URI Scheme and Selectors

Every projected block maps deterministically to one or more physical CST nodes via its `AnchorUri`. Where a language has an official SCIP indexer, selectors align directly with SCIP descriptor semantics.

| Scheme | Target Artifact | Selector Syntax | Example `AnchorUri` |
| :--- | :--- | :--- | :--- |
| `ts` / `js` | Top-level function, class, method, type, interface, export const | `<symbol>` / `<Class>.<method>` / `export:<name>` | `ts:packages/billing/src/service.ts#createInvoice` |
| `ts` / `js` | Test case or `describe` block | `test:<suite_path>` | `ts:packages/billing/test/invoice.test.ts#test:POST_/v1/invoices/rejects_negative` |
| `py` | Function, class, method, module constant | `<symbol>` / `<Class>.<method>` | `py:src/billing/service.py#InvoiceService.create` |
| `rs` | `fn`, `struct`, `enum`, `trait`, `impl` item | `<mod>::<item>` / `impl:<Type>:<Trait>::<fn>` | `rs:crates/ledger/src/entry.rs#impl:Ledger::record` |
| `go` | Function, method, type, interface | `<Symbol>` / `(<Recv>).<Method>` | `go:internal/billing/service.go#(*Service).CreateInvoice` |
| `sql` | Single DDL statement or folded effective table | `table:<schema>.<name>` / `policy:<schema>.<table>.<name>` / `fn:<schema>.<name>` | `sql:db/migrations#table:billing.invoices` |
| `json` | Specific JSON/JSONC object keys or subtree | `keys:<glob_or_csv>` / `ptr:<rfc6901_pointer>` | `json:package.json#ptr:/dependencies` |
| `i18n` | Subset of locale translation keys | `keys:<prefix_or_csv>` | `i18n:messages/en.json#keys:invoice.created,invoice.invalid_amount` |
| `toml` / `yaml` | Specific table/section or key path | `path:<dot.path>` | `toml:Cargo.toml#path:workspace.dependencies` |
| `env` | Declared environment variable contract | `var:<NAME>` | `env:.env.example#var:STRIPE_WEBHOOK_SECRET` |

### Structural Content Hash (`@hash`) — Server-Bound by Default
`@hash(<12-hex>)` is the first 48 bits of the **BLAKE3 hash** computed over the canonical CST subtree bytes of that anchor at `snapshot_lsn`.
- **Zero Manual Hash Echoing in MCP:** When an agent edits through `facet_stage` or `facet_patch` inside an active `tx_id`, the daemon **already binds `(tx_id, id) → (anchor_uri, snapshot_lsn, blake3_hash, access_mode)` server-side**. Agents do **not** have to manually copy-paste 12-character hex hashes (eliminating a high-frequency LLM typo failure mode).
- **Full-Buffer & Stateless Verification:** On full slice-buffer writes (e.g., `facet-vfs` NFSv3 writes) or optional stateless optimistic checks where `expected_hash` *is* explicitly supplied, Facet validates `@hash` against the transaction's snapshot hash and rejects mismatches with `ANCHOR_CORRUPTED`.
- Unmodified blocks are omitted entirely when using **delta-staging** (`facet_stage` with anchor patches), minimizing output tokens.

---

## 4. Access Modes and Mutability Semantics

| Access Mode | Agent Can Edit? | Physical Putback Behavior | MVCC / SSI Behavior |
| :--- | :--- | :--- | :--- |
| `[writable]` | Yes | Lossless CST splice into target physical file; auto-reconciles imports | Acquires `WRITE` intent on commit; conflicts on concurrent `WRITE` to same anchor |
| `[writable:additive]` | Yes (additive/compatible edits only) | Diffs virtual view against folded baseline and synthesizes a **new** additive artifact (e.g., `015_*.sql`) without modifying immutable history | Acquires `WRITE` on virtual table/registry anchor + sequence lock on migration index |
| `[readonly:boundary]` | **No** (hard error on edit) | Never written back; projected strictly as type/signature/contract stub | Acquires non-blocking **`SIREAD` predicate lock**; triggers SSI edge if peer mutates this symbol |
| `[readonly:policy]` | **No** (hard error on edit) | Governance-protected code (e.g., auth guards, RLS rules, billing caps); full body or contract shown for reasoning | Acquires **`SIREAD` lock**; modification requires explicit role elevation or human override |
| `[forbidden]` | **Hidden** | Never appears in any slice; invisible to `facet_query`, `facet_mount`, and `facet_expand` | Excluded from agent visibility completely |

---

## 5. Worked Polyglot Example

Below is a complete, realistic Virtual Slice produced by mounting `POST /v1/invoices` on a TypeScript + PostgreSQL + JSON i18n monorepo:

```text
/// FACET SLICE slc_9f3a2c lsn=4821 tx=tx_01JFX9K2 target="POST /v1/invoices" tokens=612/4000 mode=interactive
/// PREDICATES: table_columns(billing.invoices), enum_members(InvoiceStatus), i18n_prefix(invoice.*)

/// @anchor(sql:db/migrations#table:billing.invoices) [writable:additive] @hash(8a4f1c902b11) @id(a1) @folded(db/migrations/001_init.sql..db/migrations/014_invoices.sql) @reason(schema)
CREATE TABLE billing.invoices (
  id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
  tenant_id uuid NOT NULL,
  amount_cents integer NOT NULL CHECK (amount_cents > 0),
  status text NOT NULL DEFAULT 'draft',
  created_at timestamptz NOT NULL DEFAULT now()
);
-- RLS (forced): tenant_id = current_setting('app.tenant_id', true)::uuid
/// @end(a1)

/// @anchor(sql:db/migrations#policy:billing.invoices.tenant_isolation) [readonly:policy] @hash(3c91de04aa72) @id(a2) @reason(policy)
CREATE POLICY tenant_isolation ON billing.invoices
  USING (tenant_id = current_setting('app.tenant_id', true)::uuid)
  WITH CHECK (tenant_id = current_setting('app.tenant_id', true)::uuid);
/// @end(a2)

/// @anchor(i18n:messages/en.json#keys:invoice.created,invoice.invalid_amount) [writable] @hash(55b02e71f809) @id(a3) @reason(i18n)
{
  "invoice.created": "Invoice #{id} created",
  "invoice.invalid_amount": "Invoice amount must be greater than zero"
}
/// @end(a3)

/// @anchor(ts:packages/billing/src/dto.ts#CreateInvoiceSchema) [writable] @hash(11de88a30c4e) @id(a4) @reason(type)
export const CreateInvoiceSchema = z.object({
  amountCents: z.number().int().positive(),
});
export type CreateInvoiceDTO = z.infer<typeof CreateInvoiceSchema>;
/// @end(a4)

/// @anchor(ts:packages/billing/src/routes.ts#postInvoice) [writable] @hash(94cc01b72e10) @id(a5) @reason(target) @callers(1, "apps/api/src/router.ts:88")
export async function postInvoice(req: CreateInvoiceDTO, ctx: AuthCtx) {
  const parsed = CreateInvoiceSchema.safeParse(req);
  if (!parsed.success) {
    throw new ValidationError("invoice.invalid_amount");
  }
  return createInvoice(ctx.db, ctx.tenantId, parsed.data);
}
/// @end(a5)

/// @anchor(ts:packages/billing/src/service.ts#createInvoice) [writable] @hash(7e23fa9910bc) @id(a6) @reason(callee) @callers(2, "routes.ts:14, cron.ts:51")
export async function createInvoice(db: DB, tenantId: string, input: CreateInvoiceDTO) {
  const row = await db
    .insertInto("billing.invoices")
    .values({ tenant_id: tenantId, amount_cents: input.amountCents })
    .returningAll()
    .executeTakeFirstOrThrow();

  await recordLedgerEntry(db, {
    tenantId,
    invoiceId: row.id,
    amountCents: row.amount_cents,
  });
  return row;
}
/// @end(a6)

/// @anchor(ts:packages/payments/src/ledger.ts#recordLedgerEntry) [readonly:boundary] @hash(d04e77b1239a) @id(a7) @reason(callee) @callers(4) @invariants("idempotencyKey recommended for retries")
export declare function recordLedgerEntry(
  db: DB,
  entry: { tenantId: string; invoiceId: string; amountCents: number; currency?: string }
): Promise<{ entryId: string }>;
/// @end(a7)

/// @anchor(ts:packages/billing/test/invoice.test.ts#test:POST_/v1/invoices/creates_invoice) [writable] @hash(61a904fc22d1) @id(a8) @reason(test)
it("creates an invoice for valid input", async () => {
  const res = await postInvoice({ amountCents: 2500 }, testCtx);
  expect(res.amount_cents).toBe(2500);
});
/// @end(a8)
```

### What Happened Here?
- **7 physical files** (totaling ~4,900 lines across 5 directories) collapsed into **~72 lines (~612 tokens)**.
- Every cross-layer dependency—SQL DDL, forced RLS policy, JSON i18n keys, Zod schema, HTTP route, service logic, external ledger boundary signature, and unit test—is visible in **one unified attention window**.
- Note `@anchor(a2)` (`tenant_isolation` RLS policy): the agent can *see* the exact security constraint so it doesn't accidentally omit `tenant_id`, while `[readonly:policy]` prevents the agent from weakening the RLS policy.
- Note `@anchor(a6)`'s `@callers(2, "routes.ts:14, cron.ts:51")`: if the agent changes `createInvoice`'s signature without updating `cron.ts:51`, `facet_stage` will automatically pull `cron.ts`'s caller block into the slice via demand-driven contract expansion!

---

## 6. Delta Patch Format (Output-Token Optimization)

When staging edits via `facet_stage` (or the 1-call `facet_patch` fast path), agents never reprint untouched blocks or manually echo BLAKE3 hashes. Facet accepts four ergonomic input modes:

1. **Intra-Anchor Surgical Search/Replace (Default for Large Functions):**
   `{ id: "a6", replace: [{ old: "...", new: "..." }] }` — uniquely matches `old` strictly inside anchor `a6`'s body (never across unrelated functions in the physical file), avoiding regenerating 120 unchanged lines inside a large function.
2. **Full Anchor Block Replacement (Default for Small Blocks / Rewrites):**
   `{ id: "a5", new_body: "..." }` — replaces the entire body of anchor `a5` cleanly in one shot.
3. **Anchor-Scoped Unified Diff:**
   Standard unified diff hunks scoped to `ShortId` (`a5`, `a6`) for multi-hunk edits inside a single block.
4. **Full Slice Buffer Write (Used by `facet-vfs` NFSv3 transport):**
   Writing the entire virtual slice file directly; Facet parses the `/// @anchor(...) ... /// @end(...)` blocks, validates embedded `@hash` / `@sig` headers against the server-side manifest, and processes only blocks whose body bytes changed.

### Creating New Symbols Inside a Slice
An agent can introduce a brand-new helper function, type, i18n key, or test without leaving the slice:
- **Adding a key to a projected JSON/i18n block (`a3`):** Simply insert `"invoice.invalid_currency": "Unsupported currency"` inside block `a3`; putback inserts the key in alphabetical/file-native order inside `messages/en.json`.
- **Adding a new top-level symbol in an existing file:** Declare a new block header `/// @new(ts:packages/billing/src/service.ts#validateCurrency) [after:a6]` with its body and `/// @end(new1)`.
- **Creating a new physical file:** Declare `/// @new_file(ts:packages/billing/src/currency.ts)` (subject to `facet.toml` path policies).
- **Deleting a symbol:** Submit `delete: true` on an anchor patch (or `/// @delete(a6)`), which fails closed if unprojected external callers still reference that symbol unless expanded and updated in the same transaction.
