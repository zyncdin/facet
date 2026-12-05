# 06. Incremental Verification and Demand-Driven Contract Expansion

Editing a vertical slice in isolation introduces a classic distributed-editing risk: **what if the agent changes the signature, return type, or error contract of an exported symbol inside its slice and silently breaks a caller outside the slice?**

Traditional coding agents discover this 5 turns later when they run a full `tsc` or `cargo test`, wade through 400 lines of noisy stderr, open 4 new files, and burn tens of thousands of tokens. Facet turns verification into an **immediate, anchor-addressed, self-expanding feedback loop** integrated directly into `facet_stage` and `facet_commit`.

---

## 1. Multi-Language Incremental Verifier Pool (`facet-verify`)

`facet-verify` maintains a managed pool of warm, long-lived language servers and fast compiler frontends—selecting modern, sub-second incremental tooling per ecosystem:

| Language / Layer | Primary Verification Driver (2026) | Integration Interface | Typical Incremental Latency |
| :--- | :--- | :--- | :--- |
| **TypeScript / JS** | **TypeScript 7.0 native Go `tsc` LSP** (fallback: TS 5.x `tsserver`) | Standard LSP (`textDocument/didChange`, `textDocument/diagnostic`, `workspace/diagnostic`) + CLI `--noEmit` fallback. Deliberately avoids legacy JS-only programmatic compiler internals that are staggered until TS 7.1 | 40–180 ms |
| **Python** | **Meta `pyrefly` 1.0** (~1.85M LOC/s, <10ms rechecks) or **Astral `ty` 1.0** | Native LSP (`didChange` + pull diagnostics) | 10–60 ms |
| **Rust** | **`rust-analyzer` LSP** + optional `cargo check --message-format=json` | Native LSP + structured JSON compiler diagnostics | 50–300 ms |
| **Go** | **`gopls`** | Native LSP | 30–120 ms |
| **PostgreSQL SQL** | **`pg_query.rs`** (syntax & catalog validation) + optional ephemeral shadow Postgres check | In-process Rust FFI (`< 2 ms`) + optional DB dry-run | 2–80 ms |
| **JSON / i18n / TOML** | `facet-cst` parser + ICU MessageFormat validator + JSON Schema check | In-process Rust | < 5 ms |

### 1.1 Zero-Disk-Pollution Overlay Verification (`facet_stage`)
During `facet_stage`, physical files on disk are **never modified**. To verify staged CST putback patches safely across multiple concurrent agent transactions:
- Each active verification check projects its modified physical file strings into the language server via LSP **in-memory unsaved document overlays** (`textDocument/didOpen` / `textDocument/didChange` serialized per LSP worker slot, followed by `didClose` / revert to disk snapshot after diagnostics are collected).
- For concurrent swarms running >4 simultaneous stages on the same language, `facet-verify` uses a small bounded pool of warm LSP workers (default `min(4, num_cpus / 2)`) or isolated shadow workspaces so transactions never leak overlays into one another.

---

## 2. Diagnostic Classification & Baseline Subtraction

Real enterprise repositories often carry pre-existing warnings or unrelated type errors in untouched modules. A naive verifier would reject an agent's commit because of a broken test file two packages away.

`facet-verify` eliminates false positives through **Baseline Diagnostic Subtraction**:
1. At `snapshot_lsn`, `facet-verify` caches the set of pre-existing diagnostic fingerprints `D_base` (keyed by `(file_path, anchor_uri, diagnostic_code, normalized_message)`).
2. After applying transaction `tx`'s staged putback patches in memory, it collects `D_staged` across all touched files **and** all reverse-dependent files (1-hop callers in `facet-graph` whose imported signatures changed).
3. It computes the **strictly introduced diagnostic delta**:
   $$\Delta D = D_{\text{staged}} \setminus D_{\text{base}}$$
4. Every diagnostic $d \in \Delta D$ is mapped from `(file_path, line, col)` back to its owning `@anchor` via `facet-cst` and classified into one of four buckets:

| Classification | Condition | Resulting Engine Action |
| :--- | :--- | :--- |
| **`INTRA_SLICE_ERROR`** | Owning `@anchor` is already `[writable]` inside the current slice | Return `VERIFY_FAILED` with compact anchor-scoped diagnostics so agent fixes its own logic |
| **`OUT_OF_SLICE_BREAKAGE`** | Owning `@anchor` is **outside** the current slice (e.g., an unprojected caller `cron.ts:51` missing a newly required argument) | Trigger **Demand-Driven Contract Expansion** (`EXPANSION_REQUIRED`) |
| **`BOUNDARY_POLICY_BREAKAGE`** | Owning `@anchor` is outside the slice AND marked `[readonly:policy]` or `[forbidden]` | Reject with `POLICY_VIOLATION`—the agent broke an immutable contract and must restore backward compatibility inside its own slice |
| **`WARNING_ONLY`** | Non-blocking severity (unused hint, deprecation) unless `strict_warnings = true` | Attach as concise advisory note in `StageResponse`; do not block commit |

---

## 3. Demand-Driven Contract Expansion Algorithm

This is one of Facet's defining agent-native behaviors: **instead of reporting broken external callers as opaque text errors and forcing the agent to manually search and read 4 new files, Facet automatically computes and packages the exact missing anchors needed to restore global type soundness.**

```mermaid
flowchart TD
    STAGE["Agent calls facet_stage(tx, edits)"]
    PUT["Dry-run CST Putback\n(in-memory MVCC overlay)"]
    LSP["Incremental LSP Check\n(touched files + reverse-dep callers)"]
    DELTA{"Delta Diagnostics\nDelta_D empty?"}
    CLASS{"Any OUT_OF_SLICE\nerrors?"}
    OK["StageResponse: status=READY_TO_COMMIT"]
    INTRA["StageResponse: status=VERIFY_FAILED\n(condensed intra-slice anchor errors)"]
    CAP{"Broken external anchors\n<= max_auto_expand (default 8)\nAND all permitted by policy?"}
    EXP["Compile Expansion Pack\n(exact broken caller anchors + SIREAD locks)\nStageResponse: status=EXPANSION_REQUIRED"]
    BLAST["Blast Radius Guard Triggered\n(e.g., 47 external callers broken)\nRecommend backward-compatible overload\nor optional param instead of mass expansion"]

    STAGE --> PUT --> LSP --> DELTA
    DELTA -- "Yes" --> OK
    DELTA -- "No" --> CLASS
    CLASS -- "No (all intra-slice)" --> INTRA
    CLASS -- "Yes" --> CAP
    CAP -- "Yes" --> EXP
    CAP -- "No (> threshold or policy blocked)" --> BLAST
```

### 3.1 Concrete Walkthrough
Suppose inside `POST /v1/invoices`, the agent changes `createInvoice` (`a6`) to require a new `currency: CurrencyCode` parameter:

```ts
export async function createInvoice(
  db: DB,
  tenantId: string,
  input: CreateInvoiceDTO,
  currency: CurrencyCode // <-- newly required!
)
```

1. The agent updates `postInvoice` (`a5`) and `invoice.test.ts` (`a8`) and calls `facet_stage`.
2. `facet-verify` runs TypeScript 7.0 incremental diagnostics over `service.ts`, `routes.ts`, `invoice.test.ts`, and `service.ts`'s reverse dependency `packages/billing/src/cron.ts`.
3. `tsc` reports: `TS2554: Expected 4 arguments, but got 3` at `packages/billing/src/cron.ts:51:12`.
4. `facet-cst` resolves `cron.ts:51:12` to `@anchor(ts:packages/billing/src/cron.ts#runRecurringBilling)`.
5. Rather than failing with raw text, `facet_stage` returns `status: "EXPANSION_REQUIRED"` containing the **ready-to-adopt projected block** (`@id(a9)`, `@reason(expanded:diagnostic)`) directly in the response:

```json
{
  "status": "EXPANSION_REQUIRED",
  "tx_id": "tx_01JFX9K2",
  "reason": "Signature change on a6 (createInvoice) broke 1 external caller",
  "auto_expanded_anchors": [
    {
      "id": "a9",
      "anchor": "ts:packages/billing/src/cron.ts#runRecurringBilling",
      "access_mode": "writable",
      "hash": "4f881a0e92bc",
      "diagnostic": {
        "code": "TS2554",
        "offset_line": 7,
        "message": "Expected 4 arguments, but got 3 (missing 'currency: CurrencyCode')"
      },
      "slice_block": "/// @anchor(ts:packages/billing/src/cron.ts#runRecurringBilling) [writable] @hash(4f881a0e92bc) @id(a9) @reason(expanded:diagnostic)\nexport async function runRecurringBilling(db: DB) { ... }\n/// @end(a9)"
    }
  ]
}
```

The agent immediately sees the exact 14-line function `runRecurringBilling`, stages an edit for `a9` (passing `sub.currency`), and commits atomically—**zero grep calls, zero full-file reads, zero forgotten callers**.

### 3.2 Blast-Radius Guard (Preventing Context Explosion)
If an agent makes a breaking change to a heavily-used core utility that breaks **47 external callers**, blindly expanding all 47 anchors would blow out the agent's context window.
- When `broken_external_anchors.len() > config.verify.max_auto_expand` (default `8`), Facet **refuses automatic expansion** and returns a `BLAST_RADIUS_EXCEEDED` summary listing the top 10 affected files and caller count, explicitly advising the agent to either:
  1. Preserve backward compatibility (optional parameter / default value / overload), or
  2. Explicitly request a batched multi-slice refactor via `facet_expand(mode="batch")`.

---

## 4. Diagnostic Condensation Format

Raw compiler output is notoriously token-hostile (verbose file paths, ANSI color codes, duplicated overload traces, `node_modules` internal stack frames). `facet-verify` normalizes every diagnostic into a strict **1-line anchor-relative format**:

- **Raw `tsc` / `cargo` output (~280 tokens):**
  `packages/billing/src/service.ts(142,19): error TS2345: Argument of type '{ tenant_id: string; amount_cents: number; currency: string; }' is not assignable to parameter of type 'InsertObject<DB, "billing.invoices">'. Object literal may only specify known properties, and 'currency' does not exist in type ...`
- **Facet condensed diagnostic (~28 tokens):**
  `[a6:+5] TS2345: property 'currency' does not exist on InsertObject<DB, "billing.invoices"> (hint: add column 'currency' to a1)`

Notice the **cross-layer hint**: when an ORM type error references a missing column on a table already projected in the active slice (`a1`), `facet-verify` links the TS error directly to the SQL anchor `a1`!

---

## 5. First-Class Pre-Commit Scoped Runtime Testing (`facet_test`)

Static type-checking catches contract and signature drift, but **half of production bugs pass `tsc` or `rust-analyzer` cleanly and fail only at runtime** (wrong SQL predicate, off-by-one arithmetic, wrong HTTP status code, missing RLS session variable).

Facet treats **pre-commit scoped runtime execution (`facet_test`)** as a first-class verification primitive rather than forcing agents to flush dirty files to disk and parse 800 lines of raw test runner stdout.

### 5.1 Zero-Disk-Pollution Shadow Execution
When an agent invokes `facet_test(tx_id)` (or enables `run_tests: true` on `facet_stage(..., auto_commit: true)`):
1. **Ephemeral CoW / Symlink Shadow Overlay (< 50 ms):** `facet-verify` materializes *only* the transaction's staged modified files (plus any newly synthesized SQL migration) inside `.facet/shadow/<tx_id>/`, hardlinking/symlinking untouched source directories and heavy dependency trees (`node_modules`, `target`, `.venv`) read-only so zero disk writes touch the working tree.
2. **Causal Test Selection:** Queries `facet-graph`'s `TESTS_SUBJECT` reverse edges from all anchors mutated in `tx_id` (plus any newly added test anchors in the slice) to build the minimal exact test filter list (e.g., `vitest run -t "..." --reporter=json`, `bun test`, `pytest -k "..." --json-report`, `cargo test <filter>`, `go test -run <regex> -json`).
3. **Structured Assertion Condensation (~25 tokens per failure):** Parses the native runner's JSON output, strips runner banners, ANSI codes, and internal framework stack frames, and maps every failure line directly back to its slice `@anchor`:

```json
{
  "status": "TEST_FAILED",
  "tx_id": "tx_01JFX9K2",
  "runner": "vitest",
  "passed": 3,
  "failed": 1,
  "duration_ms": 410,
  "failures": [
    {
      "anchor_id": "a8",
      "test_name": "POST /v1/invoices > rejects invalid currency",
      "offset_line": 4,
      "expected": "400",
      "received": "500",
      "error": "ValidationError: invoice.invalid_currency",
      "origin_anchor": "a5:+6"
    }
  ]
}
```

4. **Oracle Isolation Guarantee:** Tests residing in `[forbidden]` paths (held-out grading suites) are **never** revealed in `facet_test` output. When enterprise `verify.tests = "strict"` executes held-out tests as a final `facet_commit` gate, it returns only an opaque `ORACLE_GATE_FAILED` count without leaking held-out test source code or assertions.

---

## 6. Verification Gates, Fast-Path Auto-Commit & Rollback Atomicity

`facet_commit` (and `facet_stage(..., auto_commit: true)` / `facet_patch(..., auto_commit: true)`) enforces configurable commit gates in `facet.toml`:
- `syntax = "required"` (always enforced; cannot be disabled—corrupt CSTs never touch disk).
- `typecheck = "required" | "advisory" | "off"` (default `"required"` when a language driver is available).
- `tests = "off" | "targeted" | "strict"` (`"targeted"` executes `facet_test` on causally linked slice tests before flushing to disk; `"strict"` additionally runs hidden `[forbidden]` oracle suites).

If **any** gate fails—or if `auto_commit: true` hits `EXPANSION_REQUIRED`, `VERIFY_FAILED`, `TEST_FAILED`, or `SSI_CONFLICT`:
- Physical files on disk remain **100% untouched**.
- The transaction stays open in `STAGED_FAILED` state (returning its `tx_id`) so the agent can inspect the condensed diagnostic/assertion diff, refine its staged edits, and retry without losing its slice or `SIREAD` locks.
