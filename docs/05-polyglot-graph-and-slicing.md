# 05. Polyglot Dependency Hypergraph and Causal Slicing

A Bidirectional Lens can only project a minimal, semantically closed Virtual Slice if the engine knows **how symbols, routes, tables, policies, translations, and tests depend on one another across languages**. `facet-graph` builds and incrementally maintains this **Polyglot Dependency Hypergraph** and executes token-budgeted causal slicing in milliseconds.

---

## 1. Unified Hypergraph Data Model

Unlike single-language call graphs (which stop at a language boundary—e.g., an ORM call `.insertInto("billing.invoices")` or `throw new ValidationError("invoice.invalid_amount")`), Facet models the entire repository as a single typed multigraph $G = (V, E, P)$:

- **Vertices ($V$):** Canonical `@anchor` entities across all schemes (`ts`, `py`, `rs`, `go`, `sql`, `i18n`, `json`, `toml`, `http`, `env`, `text`), each carrying:
  - `anchor_uri: AnchorUri` (immutable structural identity)
  - `scip_symbol: Option<String>` (aligned with SCIP `<scheme> <manager> <pkg> <ver> <descriptor>*`)
  - `file_path: RelPath`, `byte_span: Range<usize>`, `blake3_hash: [u8; 32]`
  - `token_cost_full: u32` (exact body token estimate) and `token_cost_stub: u32` (read-only signature stub token estimate)
  - `kind: NodeKind` (`Function`, `Method`, `Type`, `Schema`, `Table`, `Policy`, `Route`, `I18nKey`, `TestCase`, `EnvVar`, `ConfigKey`)
- **Typed Directed Edges ($E$):** Every edge carries an explicit semantic kind, confidence tier (`CompilerExact`, `StaticResolved`, `HeuristicLinked`), and traversal weight:

| Edge Kind | Example Source $\to$ Target | Confidence | Default Traversal Weight |
| :--- | :--- | :--- | :--- |
| `CALLS` | `postInvoice` $\to$ `createInvoice` | `CompilerExact` (SCIP/LSP) | `1.0` |
| `REFERENCES_TYPE` | `postInvoice` $\to$ `CreateInvoiceDTO` | `CompilerExact` | `0.8` |
| `IMPLEMENTS` | `StripeGateway` $\to$ `PaymentPort` | `CompilerExact` | `1.2` |
| `HANDLES_ROUTE` | `http:POST /v1/invoices` $\to$ `postInvoice` | `StaticResolved` (Router Linker) | `0.5` |
| `QUERIES_TABLE` | `createInvoice` $\to$ `sql:billing.invoices` | `StaticResolved` (SQL/ORM Linker) | `0.9` |
| `GOVERNS_TABLE` | `sql:policy:tenant_isolation` $\to$ `sql:billing.invoices` | `CompilerExact` (`pg_query`) | `0.4` (always co-projected!) |
| `USES_I18N_KEY` | `postInvoice` $\to$ `i18n:invoice.invalid_amount` | `StaticResolved` (i18n Linker) | `0.9` |
| `READS_ENV` | `verifyWebhook` $\to$ `env:STRIPE_WEBHOOK_SECRET` | `StaticResolved` (Env Linker) | `1.1` |
| `TESTS_SUBJECT` | `test:creates_invoice` $\to$ `postInvoice` | `StaticResolved` (Test Linker) | `1.0` |
| `GENERATED_FROM` | `ts:db.generated.ts#Invoices` $\to$ `sql:billing.invoices` | `StaticResolved` | `1.5` |

- **Predicate Index ($P$):** Maps structural wildcard predicates (e.g., `table_columns(billing.invoices)`, `enum_members(InvoiceStatus)`, `i18n_prefix(invoice.*)`) to their current member anchor sets—used directly by `facet-mvcc` for `SIREAD` phantom-read detection (see [07-multi-agent-mvcc-and-ssi.md](./07-multi-agent-mvcc-and-ssi.md)).

### Memory Layout
In `facetd`, the hot graph is stored as **Compressed Sparse Row (CSR)** forward and reverse adjacency arrays with interned `u32` `NodeId`s and a **Finite State Transducer (`fst`)** prefix/substring index for sub-10ms `facet_query` lookups. Cold persistence lives in `.facet/state.db` (SQLite WAL) so daemon restarts warm-load in <200ms without reparsing unchanged files.

---

## 2. Two-Tier Symbol Ingestion (Fast CST + Compiler-Exact SCIP/LSP)

Waiting 30 seconds for a full compiler build on startup breaks developer ergonomics. Facet uses a **two-tier progressive indexing pipeline**:

1. **Tier 1 — Immediate Structural CST Pass (< 2.5 s for 100k LOC):**
   Parallel `rayon` worker pool parses every tracked file via `facet-cst`, builds `@anchor` vertices, extracts module imports/exports, and runs all built-in polyglot linkers. Within ~2 seconds of `facetd` startup, slicing is already operational.
2. **Tier 2 — Compiler-Exact Refinement (Background SCIP / LSP):**
   - If a `.scip` index exists (e.g., from CI artifacts or `scip-typescript` / `rust-analyzer scip` / `scip-pyrefly`), `facet-graph` ingests `scip.proto` documents and upgrades intra-language edges to `CompilerExact`, resolving dynamic dispatch, generic instantiations, re-export barrels, and cross-package monorepo aliases.
   - When no `.scip` file is present, `facet-verify`'s warm language servers refine edges lazily on demand whenever a symbol is mounted or queried, caching resolved call/reference edges keyed by `(file_blake3, tsconfig_blake3)`.

---

## 3. Built-In Polyglot Cross-Layer Linkers

Cross-layer linkers are deterministic, read-only CST visitors that synthesize virtual nodes and cross-language edges. Every linker can be configured or extended in `facet.toml` (or via WASM/JSON-RPC plugins; see [11-configuration-and-operations.md](./11-configuration-and-operations.md)).

### 3.1 HTTP Route Linker (`linkers.http`)
Extracts virtual `http:<METHOD> <PATH>` entrypoint anchors and connects them to handler functions, middleware chains, and request/response schemas:
- **Next.js App Router:** Maps filesystem conventions (`app/api/v1/invoices/route.ts` exporting `POST`) to `http:POST /api/v1/invoices`.
- **Elysia / Hono / Express / Fastify:** Tracks fluent router chains (`app.group("/v1", ...).post("/invoices", handler, { body: CreateInvoiceSchema })`) by resolving literal string path prefixes through CST call chains and router mount variables.
- **FastAPI / Axum / Go `net/http`:** Matches decorator literals (`@router.post("/v1/invoices")`), Rust `.route("/v1/invoices", post(handler))`, and Go `mux.HandleFunc("POST /v1/invoices", ...)`.

### 3.2 SQL, Migration & ORM Linker (`linkers.sql`)
1. **Migration Folding:** Parses numbered SQL migration chains with `pg_query.rs` to construct virtual `sql:<dir>#table:<schema>.<table>` and `sql:<dir>#policy:<schema>.<table>.<name>` anchors. Automatically emits high-priority `GOVERNS_TABLE` edges from every RLS policy, trigger, and check constraint to its table so **security policies are never silently omitted when a table is projected**.
2. **ORM & Query Builder Linking:**
   - **Kysely:** Extracts table string literals in `.selectFrom("t")`, `.insertInto("t")`, `.updateTable("t")`, `.deleteFrom("t")`.
   - **Drizzle:** Links `pgTable("invoices", ...)` schema variable bindings to `.select().from(invoices)` / `.insert(invoices)` usages and to SQL migration tables by table name.
   - **Prisma:** Parses `schema.prisma` `model` blocks (handling `@@map("...")`) and links `prisma.invoice.*` calls to both the Prisma model and SQL DDL.
   - **Raw SQL / SQLx / `psycopg`:** Detects tagged template literals (``sql`SELECT ... FROM billing.invoices` ``) and SQL string literals, parses them with `pg_query.rs`, and links referenced relations and columns.

### 3.3 Localization / i18n Linker (`linkers.i18n`)
- Scans configured locale catalogues (`messages/en.json`, `locales/*.json`) using `jsonc-parser` CSTs.
- Links calls matching configured translation functions (`t("invoice.created")`, `new ValidationError("invoice.invalid_amount")`, `useTranslations("invoice")`)—including namespace prefix concatenation—directly to exact key slices in the primary locale file.
- When multiple locales are configured, secondary locale files can be flagged via `@stale_locales(...)` metadata or included on demand with `--include=i18n:all`.

### 3.4 Test-to-Subject Linker (`linkers.tests`)
Connects test files (`*.test.ts`, `*.spec.ts`, `*_test.go`, `test_*.py`, Rust `#[cfg(test)]` modules) to production symbols by scoring:
1. Direct `CALLS` edges from an individual `it(...)` / `test(...)` / `#[test]` block to production functions (highest precision).
2. Route string matches (`request(app).post("/v1/invoices")`) linking integration tests to `http:` virtual anchors.
3. Co-located suite imports when no per-test call edge resolves directly.

Crucially, **test paths marked `[forbidden]` in `facet.toml`** (such as held-out evaluation oracles) are skipped entirely during linking so agents cannot discover or mutate evaluation tests.

---

## 4. Token-Budgeted Causal Slicing Algorithm

When an agent invokes `facet_mount(target, depth, token_budget, include_layers)`, `facet-graph` runs a **Weighted Priority-Queue Causal Slicer** that guarantees **semantic closure first, noise minimization second, and hard token-budget compliance always**.

```mermaid
flowchart LR
    T["Resolve Target Seed(s)\n(route, symbol, table, or file#sym)"]
    BFS["Weighted Priority Traversal\n(Dijkstra over edge weights +\nlayer filter + depth cap)"]
    POL["Policy Filter\n(drop [forbidden],\ntag [readonly:policy] /\n[writable:additive])"]
    PACK["Budget Packer\n1. Mandatory Core + Policies\n2. Direct Writable Layer\n3. Boundary Stub Conversion\n4. Overflow Summary"]
    ORDER["Topological Render Order\nSchema -> Policy -> i18n -> Types\n-> Entrypoint -> Callees -> Boundary -> Tests"]

    T --> BFS --> POL --> PACK --> ORDER
```

### 4.1 Priority Scoring & Mode Assignment
Every candidate node $u$ reached from seed set $S_0$ gets a causal distance score:

$$\text{dist}(u) = \min_{p: S_0 \leadsto u} \left( \sum_{e \in p} w(e) \right) + \text{layer\_penalty}(u)$$

Based on $\text{dist}(u)$, `depth`, and `facet.toml` module boundaries, each node is assigned an initial projection role:
- **Seed & Core Vertical Slice (`dist <= depth`, inside writable scope):** Projected as full body with `[writable]` (or `[writable:additive]` for folded SQL tables).
- **Mandatory Governance Attachments (`GOVERNS_TABLE` RLS policies, auth guards on seed route):** Always elevated into the slice as `[readonly:policy]` regardless of depth cap, ensuring the agent never edits code blind to active security invariants.
- **Boundary Dependencies (`dist > depth`, external packages, or cross-module internal callees):** Projected as compact **`[readonly:boundary]` signature stubs** (type declaration / function header / docstring invariant summary, stripping implementation body).

### 4.2 Graceful Token Budget Packing (Never Silent Truncation)
The budget bounds the slice document as it is sent: the bodies, the two lines that frame each anchor (address, mode, hash, id, reason, lines, folded migrations, callers), and the lines that open the document. If total tokens of the candidate set exceed `token_budget` (default `4000` tokens):
1. **Tier A (Reserved):** Seed target(s) + mandatory `[readonly:policy]` invariants are always included.
2. **Tier B (Writable Vertical Layers):** Directly linked SQL table, request/response DTOs, direct callees, referenced i18n keys, and matched unit tests are packed in ascending `dist(u)` order.
3. **Tier C (Automatic Stub Downgrade):** Once remaining budget drops below `25%`, non-seed callees and helpers are **downgraded from full `[writable]` body to `[readonly:boundary]` signature stub** (saving 70–90% tokens while preserving type closure!).
4. **Tier D (Explicit Frontier Manifest):** Any connected nodes that still cannot fit are **never silently dropped**—the closest are listed with their `@anchor` URIs and token costs (eight in the slice header `/// NOTES: omitted_frontier=[...]`, twelve in the mount answer's `omitted_frontier`) and the rest are counted (`(+N more)` in the header, `omitted_more` in the answer). The agent pulls one with a `facet_expand` call, or mounts again with a larger `token_budget` to see further.

### 4.3 Canonical Render Ordering (Attention-Optimal Layout)
Blocks inside a slice are rendered in **bottom-up data-to-behavior order**:
1. Data Schema (`sql` tables) $\to$ 2. Security Policies (`readonly:policy`) $\to$ 3. Static Assets (`i18n`, `env`, `config`) $\to$ 4. Shared Types/DTOs $\to$ 5. Entrypoint / Target $\to$ 6. Writable Callees $\to$ 7. Read-Only Boundary Stubs $\to$ 8. Tests.

Placing data schemas, invariants, and types *before* imperative logic aligns with autoregressive causal attention: every downstream function the model reads or edits attends backward to its exact column names, RLS constraints, and type signatures.

---

## 5. Incremental Graph Invalidation

Whenever a file changes (via `facet_commit` or an external human edit detected by `notify`):
1. Re-parse **only** the modified file's CST (`< 5 ms`).
2. Diff old vs. new exported anchor signatures and outgoing raw references for that file.
3. **Body-Only Optimization:** If an anchor's body changed *without* adding/removing outgoing references or changing its exported signature/type, update only its `blake3_hash` and `token_cost_full` in O(1)—**zero global graph rebuild and zero downstream boundary invalidation**.
4. **Edge/Signature Delta:** If references or signatures changed, replace only that file's outgoing edges in the CSR delta buffer (compacted asynchronously) and emit targeted invalidation events to `facet-mvcc` for any active transaction holding a `SIREAD` lock on the modified anchor or matching wildcard predicate.
