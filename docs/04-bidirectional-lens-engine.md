# 04. Bidirectional Lens Engine

The Bidirectional Lens Engine (`facet-lens` + `facet-cst`) is Facet's primary technical moat. It translates bidirectionally between a physical Git repository state $S$ and a projected Virtual Slice view $V$, guaranteeing **zero formatting corruption**, **automatic import consistency**, and **safe handling of append-only artifacts**.

---

## 1. Formal Lens Semantics

Facet's projection engine is grounded in bidirectional programming theory—specifically combining **Quotient Lenses** (Foster, Pilkiewicz, Pierce, *ICFP 2008*) and **Retentive Lenses** (Zhu, Yang, Ko, Hu, *2020*)—adapted for multi-file Concrete Syntax Trees.

Let $\mathcal{S}$ be the set of physical repository states (maps from relative file paths to lossless CSTs), and $\mathcal{V}$ be the set of Virtual Slice documents for a given slice plan $P$. A Facet projection defines a parameterized lens $L_P = (\text{get}_P, \text{put}_P)$:

$$\text{get}_P : \mathcal{S} \to \mathcal{V}$$
$$\text{put}_P : \mathcal{S} \times \mathcal{V}' \to \text{Result}\langle \mathcal{S}', \text{PutError} \rangle$$

### 1.1 The Four Formal Laws Enforced by Facet

1. **Strict Hippocraticness (`PutGet`):**
   $$\text{put}_P(s, \text{get}_P(s)) = \text{Ok}(s)$$
   Putting back an unmodified slice produces a **byte-for-byte identical** repository state $s$. Zero formatting churn, zero timestamp or whitespace diffs.

2. **Quotient Consistency (`Quotient GetPut`):**
   $$\text{put}_P(s, v') = \text{Ok}(s') \implies \text{get}_P(s') \sim_V v'$$
   Re-projecting the repository after a successful putback yields a view equivalent to $v'$ modulo canonical normalization $\sim_V$ (updated `@hash` digests, normalized line endings, and repository formatter canonization).

3. **Strong Retentiveness (Locality of Mutation):**
   For every physical file $f \in s$ and every CST node $n \in f$ such that $n \notin \text{ModifiedAnchors}(v')$:
   $$\text{bytes}(s'[f], n) = \text{bytes}(s[f], n) \quad \land \quad \text{trivia}(s'[f], n) = \text{trivia}(s[f], n)$$
   Mutating `postInvoice` inside a 1,400-line `routes.ts` guarantees that all other 29 routes, every banner comment, every blank line, and every formatting quirk outside `postInvoice` (and the reconciled import block) remain **byte-for-byte identical**.

4. **Additive Monotonicity (For `[writable:additive]` Lenses):**
   For any append-only artifact family $M = [m_1, \dots, m_k]$ (e.g., released SQL migrations) folded into effective state $E = \text{fold}(M)$:
   $$\forall i \in \{1 \dots k\} : s'[m_i] = s[m_i] \quad \land \quad \text{fold}(s'[M \mathbin{\Vert} m_{k+1}]) \equiv_{\text{schema}} v'$$
   Released artifacts $m_1 \dots m_k$ are **never mutated**; putback synthesizes $m_{k+1}$ whose application reaches the exact effective schema edited in the slice.

All four laws are continuously verified by property-based fuzz tests in `tests/lens-laws/` across randomized edits on real polyglot repositories.

---

## 2. Lossless CST Architecture (`facet-cst`)

Traditional ASTs discard **trivia** (whitespace, indentation, line breaks, comments, trailing commas, quote styles). Reprinting an AST back to source destroys human formatting and pollutes Git diffs.

Facet uses a **two-tier lossless Concrete Syntax Tree (CST) strategy** (detailed in [12-developer-experience-and-ux.md](./12-developer-experience-and-ux.md#5-two-tier-language-coverage-matrix-universal-day-1-utility)): **Tier-1** languages use compiler-grade red-green CSTs with automatic import reconciliation, while **Tier-2** languages use universal Tree-sitter structural anchoring with reverse-offset byte-span splicing so virtually any repository works out of the box.

| Tier | Language / Format | Parser & CST Backend | Lossless Fidelity | Putback Strategy |
| :--- | :--- | :--- | :--- | :--- |
| **Tier 1** | **TypeScript / JS / JSX / TSX** | `biome_js_parser` (`biome_rowan` red-green CST) | 100% lossless (every token & trivia in green nodes) | Direct red-green CST node replacement + trivia inheritance + CST import reconciliation |
| **Tier 1** | **JSON / JSONC** (i18n, `package.json`, `tsconfig.json`) | `jsonc-parser` (`cst` feature) | 100% lossless (preserves `//`, `/* */`, trailing commas, indent width) | Key-level CST splice; preserves key insertion ordering and existing comments |
| **Tier 1** | **PostgreSQL SQL** (DDL, migrations, RLS) | `pg_query.rs` / `pg_raw_parse` (upstream PG parser) + byte-span index | 100% PG grammar fidelity + lossless untouched-statement retention | Statement-span splicing for `[writable]`; schema-diff migration synthesis for `[writable:additive]` |
| **Tier 1** | **Rust** | `ra_ap_syntax` (`rowan` CST from `rust-analyzer`) | 100% lossless | Direct red-green CST node replacement + `use` tree reconciliation |
| **Tier 1** | **Python** | `ruff_python_parser` + token/trivia span map | Lossless outside mutated block | Span-anchored CST splice with automatic indent-level rebasing |
| **Tier 2** | **TOML** (`Cargo.toml`, `facet.toml`) | `toml_edit` (format-preserving TOML CST) | 100% lossless | Table/key CST mutation preserving inline comments and section spacing |
| **Tier 2** | **Go, Java, C#, C/C++, Ruby, PHP, Kotlin, Swift, YAML** | `tree-sitter` (Rust runtime) + byte-span trivia side-table | Lossless outside mutated node range | Range-sorted reverse-offset splice validated by incremental Tree-sitter re-parse; explicit `#imports` block when import reconciler absent |

### 2.1 Trivia Attachment & Indentation Rebasing Algorithm

When an agent edits a projected block, two subtle formatting hazards arise:
1. **Attached leading/trailing doc comments** (e.g., JSDoc `/** ... */` or `// eslint-disable-next-line` directly preceding a function).
2. **Indentation shift** (e.g., a class method indented 2 or 4 spaces inside a class body, projected at column 0 inside a slice to save tokens and reduce indent errors).

Facet resolves both deterministically:

```text
GET(physical_node):
  1. Split trivia:
     - Separate "outer leading trivia" (blank lines, unrelated section banners)
       from "owned leading trivia" (adjacent doc-comments/annotations with 0 blank lines).
     - Retain outer trivia ONLY in the physical CST parent; project owned doc-comments with the block.
  2. Detect base_indent = leading whitespace of physical_node's first token line.
  3. Dedent block body by base_indent (storing base_indent + newline_style CRLF/LF in AnchorMeta).

PUTBACK(physical_cst, anchor_meta, new_block_body):
  1. Parse new_block_body with the target language's CST parser in the exact grammar production
     (e.g., ClassMember, Statement, ModuleItem). Fail with ANCHOR_CORRUPTED if syntax errors exist.
  2. Re-indent every non-empty line of new_block_body by anchor_meta.base_indent
     and normalize line endings to anchor_meta.newline_style.
  3. Re-attach physical_node's original outer leading trivia and trailing newline trivia.
  4. Splice new green subtree into physical_cst at anchor's structural path (bottom-up if
     multiple anchors in the same physical file changed).
  5. Verify byte-for-byte retention of all untouched sibling green nodes (zero diff outside splice).
```

---

## 3. Automatic Import & Export Reconciliation

Because a Virtual Slice strips physical file import blocks (which frequently consume 15–30% of file tokens and are pure plumbing), the agent writes code referencing symbols visible in its slice—or newly imported package symbols—without manually curating `import` headers across 6 files.

On `putback()`, Facet runs a deterministic **Import Reconciliation Pass** on every mutated physical file:

### Step 1: Unbound Identifier Collection
Run a fast scope analysis (`oxc_semantic` / `biome_js_semantic` for TS/JS, `ruff` semantic model for Python, `ra_ap_syntax` for Rust) on the spliced CST to compute:
- `U_new`: Free (unbound) value and type identifiers referenced inside the mutated anchors.
- `I_existing`: Existing import specifiers in the physical file and whether each is still referenced anywhere in the file.

### Step 2: Deterministic Symbol Resolution Order
For each unbound identifier `sym ∈ U_new`, resolve its canonical source module in strict priority order:
1. **Active Slice Provenance (Highest Priority):** Was `sym` projected in the current Virtual Slice (either `[writable]` or `[readonly:boundary]`)? If yes, Facet already knows its exact physical file path, export kind (`named`, `default`, `type-only`), and workspace package alias (`@acme/payments` vs. relative `./service.js`).
2. **Existing File Namespace:** Is `sym` exported by a module already imported in this file?
3. **Unique Workspace Export Index:** Does the repository SCIP/export graph contain a **unique** unambiguous export matching `sym` (respecting `tsconfig.json` `paths`, `package.json` `exports`, and module boundary rules)?
4. **Ambiguity Fail-Closed Rule:** If `sym` matches **zero** or **multiple** candidate modules (e.g., two different `User` types in different packages), Facet **never guesses silently**. It returns a structured `AMBIGUOUS_IMPORT` diagnostic listing the exact candidate modules so the agent can specify an explicit import directive (`/// @use(ts:packages/auth/src/types.ts#User)`).

### Step 3: Lossless Import Block Patching
- **Type-only awareness (TS):** Emits `import type { Foo }` when `sym` is referenced exclusively in type positions (respecting `verbatimModuleSyntax`).
- **Style matching:** Detects the file's quote style (`'` vs. `"`), semicolon usage, `.js` ESM extension convention, and import grouping/sorting order (matching existing Biome/Prettier/ESLint style).
- **Unused import pruning:** Removes import specifiers that were referenced *exclusively* by the previous version of a mutated anchor and are now dead, while **never touching** unused imports belonging to untouched sibling anchors (Strict Retentiveness!).
- **Automatic export promotion:** If an agent writes code in anchor `A` (in `routes.ts`) that calls a previously non-exported helper `B` (in `service.ts`) that was also projected in the same slice, Facet automatically promotes `B` to `export` (or `pub(crate)` in Rust) if permitted by module boundary policy.

---

## 4. Additive Lens Engine: SQL Migration Folding & Synthesis

In real production repositories, database schemas are defined across dozens of **immutable, numbered SQL migration files** (`0001_init.sql` … `0042_add_indexes.sql`). Asking an AI agent to reconstruct the effective columns, constraints, and RLS policies of `billing.invoices` forces it to read 42 files—and worse, agents occasionally edit an already-released migration file, breaking production deployments.

Facet solves this with a **Folded Additive Lens**:

### 4.1 Forward Pass (`get`): Migration Folding
1. `facet-graph` scans the configured migration directory (`[linkers.sql] migrations_dir = "db/migrations"`), parses every migration file in lexicographical/version order using `pg_query.rs` (upstream PostgreSQL parser), and replays DDL statements (`CREATE TABLE`, `ALTER TABLE`, `CREATE INDEX`, `CREATE POLICY`, `ALTER TABLE ... ENABLE/FORCE ROW LEVEL SECURITY`, `CREATE TYPE`, `DROP ...`) into an in-memory **Effective Catalog**.
2. When a slice requests `sql:db/migrations#table:billing.invoices`, `get()` synthesizes a single clean, canonical `CREATE TABLE` + inline index/RLS summary annotated with:
   - `[writable:additive]`
   - `@folded(db/migrations/001_init.sql..db/migrations/014_invoices.sql)`
3. Security policies (`CREATE POLICY ...`) are projected as separate `[readonly:policy]` anchors unless the agent role holds explicit policy-edit privileges.

### 4.2 Backward Pass (`putback`): Migration Synthesis & Safety Gate
When the agent modifies the virtual `CREATE TABLE billing.invoices (...)` block:
1. Parse the edited virtual DDL with `pg_query.rs` into target table state $T_{\text{target}}$.
2. Compute a structural schema diff $\Delta = \text{diff}(T_{\text{baseline}}, T_{\text{target}})$:
   - Added columns $\to$ `ALTER TABLE billing.invoices ADD COLUMN ...;`
   - Added `CHECK` / `UNIQUE` / `FOREIGN KEY` constraints $\to$ `ALTER TABLE ... ADD CONSTRAINT ...;`
   - Added indexes $\to$ `CREATE INDEX CONCURRENTLY ...;` (configurable per `facet.toml`)
   - Changed defaults / nullable relaxation $\to$ `ALTER TABLE ... ALTER COLUMN ...;`
3. **Destructive Change Policy Gate:**
   - Operations classified as destructive or lock-hazardous (`DROP TABLE`, `DROP COLUMN`, `ALTER COLUMN ... TYPE` rewrite, `ADD COLUMN ... NOT NULL` without `DEFAULT`) are checked against `facet.toml`'s `[policy.sql_migrations]` rules.
   - Under default zero-downtime policy (`expand_contract = true`), destructive mutations fail closed with `POLICY_VIOLATION` and an actionable hint (e.g., *"Use expand/contract: add nullable column or supply DEFAULT; destructive drops require human review or `allow_destructive` role"*).
4. **Atomic File Synthesis:**
   - Facet allocates the next sequential migration filename matching the repo's exact naming convention (detected automatically: timestamp `YYYYMMDDHHMMSS_<slug>.sql` or zero-padded integer `0015_<slug>.sql`), writes the synthesized SQL migration file, and leaves `0001..0014.sql` **100% untouched**.
   - If the transaction already synthesized a draft migration file in an earlier `facet_stage` call *within the same uncommitted transaction*, subsequent stages update that same draft file cleanly instead of multiplying migration files!

---

## 5. Edge Cases & Hard Failure Modes

| Edge Case | Concrete Scenario | Facet's Deterministic Resolution |
| :--- | :--- | :--- |
| **Overlapping Nested Anchors** | A slice projects both `class InvoiceService` and its method `InvoiceService.create` | **Disjointness invariant:** `get()` forbids overlapping writable anchors in the same slice. Either the method is projected individually with class fields as `[readonly:boundary]`, or the whole class is projected once. |
| **Anonymous / Default Exports & Closures** | Arrow functions assigned to `router.post('/invoices', async (req, res) => ...)` without a named symbol | Anchored by **structural path selector** (`ts:routes.ts#call:router.post["/invoices"]/arg[1]`), resolved stably via CST node kind + route literal rather than fragile line numbers. |
| **Macro / Codegen / Generated Files** | `*.generated.ts`, Prisma client, Kysely `db.d.ts`, Protobuf stubs | Automatically tagged `[readonly:boundary]` (or excluded from write) via `facet.toml` generated-file rules. Agents can inspect generated types, never mutate them; post-commit hooks can regenerate them deterministically. |
| **Multi-Key JSON Slices with Reordered Keys** | Agent edits 2 keys out of 2,000 in `messages/en.json` and adds 1 new key | `jsonc-parser` CST updates the 2 keys strictly in place (preserving comments/neighbors) and inserts the new key using the file's detected sort order (alphabetical or sibling-prefix adjacency). |
| **Symbol Rename Inside a Slice** | Agent renames `createInvoice` → `issueInvoice` inside anchor `a6` | Detected by comparing old vs. new declared symbol name at anchor `a6`. Triggers rename propagation across all in-slice references and runs Contract Expansion (§06) to pull in any out-of-slice callers referencing the old name. |
| **Partial Syntax Error Mid-Edit** | Agent drops a closing brace `}` inside one block | `biome_rowan` / `tree-sitter` pinpoints the exact syntax error span *relative to `@anchor(a5)`*, rejects `facet_stage` with `ANCHOR_CORRUPTED`, and leaves the MVCC snapshot clean. |
| **Selective Post-Commit Undo (`facet undo`)** | User reverts `tx_A` after peer `tx_B` committed disjoint edits to the same physical file | Because every committed anchor stores `(before_cst_bytes, after_hash, synthesized_files)`, Facet splices `tx_A`'s anchors back to `before_cst_bytes` on `HEAD`'s CST (preserving `tx_B` byte-for-byte) and refuses with `UNDO_CONFLICT` if `HEAD`'s anchor hash no longer matches `tx_A.after_hash`. |
