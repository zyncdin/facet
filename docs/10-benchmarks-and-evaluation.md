# 10. Benchmarks, Verification, and Evaluation Methodology

Because Facet introduces a new cognitive substrate for AI coding agents, its value must be proven **quantitatively** on real multi-file and multi-agent software engineering benchmarks—not anecdotal demos—alongside exhaustive formal verification of its bidirectional lens laws and SSI concurrency engine.

---

## 1. Engine Correctness Verification (Deterministic Suites)

Before evaluating LLM pass rates, the Rust core must pass two continuous deterministic verification suites on every commit:

### 1.1 Bidirectional Lens Law Property Suite (`tests/lens-laws/`)
Uses `proptest` to generate randomized slice queries and randomized valid/invalid CST mutations over a corpus of real open-source repositories (TypeScript/React/Next.js, PostgreSQL migrations, Rust workspaces, Python FastAPI apps, JSONC i18n catalogues) and asserts **all four formal laws** from [04-bidirectional-lens-engine.md](./04-bidirectional-lens-engine.md):

1. **Strict Hippocraticness (`PutGet`):** `put(s, get(s)) == Ok(s)` — byte-for-byte zero diff across 100% of mounted slices.
2. **Quotient Consistency (`Quotient GetPut`):** `get(put(s, v')?) ~_V v'` — re-mounting after commit yields structurally identical normalized blocks.
3. **Strong Retentiveness:** Every byte outside the mutated anchor spans (plus reconciled import declarations) in every physical file is byte-for-byte identical before and after `putback()`.
4. **Additive Monotonicity:** Applying `migrations/0001..k.sql` plus Facet's synthesized `migrations/(k+1).sql` to an ephemeral real PostgreSQL instance produces the **exact** catalog schema (`pg_attribute`, `pg_constraint`, `pg_policy`) matching the edited virtual table—while `sha256(0001..k.sql)` remains unchanged.
5. **Escaping Bijection:** Files containing adversarial `/// @anchor`, `/// @end`, CRLF/LF mixed endings, Unicode/emoji identifiers, BOM headers, and deep nested JSX/generics round-trip losslessly.

### 1.2 Deterministic SSI Concurrency Fuzzer (`tests/ssi-schedules/`)
Inspired by FoundationDB and PostgreSQL SSI stress harnesses, `tests/ssi-schedules/` executes **100,000+ randomized concurrent multi-agent schedules** over an in-memory multiversion CST forest:
- Randomly interleaves `mount`, `expand`, `stage`, `rebase`, `commit`, `abort`, and `tx_external` (simulated human edits) across 2 to 16 concurrent virtual agents.
- Includes explicit write-skew generators (enum additions vs. exhaustive switch statements, SQL column renames vs. ORM queries, interface property additions vs. strict DTO constructors, i18n key deletions vs. translation call sites).
- **Oracle Assertion (1-Copy Serializability):** For every completed schedule of committed transactions $\{T_{c_1}, \dots, T_{c_m}\}$, verifies that there exists at least one serial execution order producing the identical final CST forest and zero post-commit type/contract violations—and verifies that **disjoint-anchor edits inside the same physical file achieve a 0% false-abort rate**.

### 1.3 Incremental Graph Delta Equivalence Gate (`crates/facet-graph/tests/incremental_relink.rs`)
To guarantee that incremental commits (`PolyglotGraph::apply_file_deltas`) never drift from a cold from-scratch rebuild, `incremental_relink.rs` executes a **300-step seeded randomized polyglot mutation sequence** over a fixture exercising all 12 `EdgeKind`s (TS calls/imports, DI member calls, HTTP routes, UI API calls, Prisma models + `@@map`, SQL migrations + RLS policies, i18n JSON, events, jobs, GraphQL schema + resolver, Python, enums, and tests). After every step it asserts bit-exact equality against `PolyglotGraph::build_from_files` across `nodes`, sorted `forward`/`reverse` adjacency lists, all 8 secondary indexes, `predicates`, `file_stats`, totals, and edge provenance refcounts (`edge_owners`/`edge_refs`).

### 1.4 Synthetic MVCC Commit Latency Microbenchmark (`facet bench commit`)
Measures pure in-memory commit latency (**in-memory engine, excludes disk `fsync`**) on a generated `2,000 files × 100 functions` TypeScript repository (`200,000` symbols, `199,900` cross-file call edges, `30` commits per scenario) with both `pinned_readers=0` (in-place head unwrap via `take_or_clone_head`) and `pinned_readers=4` (concurrent transactions pinned at `HEAD`, exercising copy-on-write cloning backed by persistent `imbl` `OrdMap`/`HashMap` snapshots):

```bash
facet bench commit --files 2000 --fns 100 --commits 30 --pinned 4
```

| Stage | `pinned_readers=0` P50 / P95 / Max | `pinned_readers=4` P50 / P95 / Max | Index Time |
| :--- | :--- | :--- | :--- |
| Baseline (full graph rebuild) | `1438.95` / `1607.35` / `1764.76 ms` | `899.73` / `1032.13` / `1101.83 ms` | `872` / `918 ms` |
| After `Arc` sharing | `661.69` / `727.33` / `734.57 ms` | `482.64` / `523.33` / `523.49 ms` | `632` / `608 ms` |
| **Final (incremental delta + `imbl`)** | **`1.30` / `1.39` / `1.40 ms`** | **`2.53` / `3.10` / `3.18 ms`** | `870` / `838 ms` |

Read-path sanity check on this repository (pre-`imbl` vs. post-`imbl` release builds): warm `facet bench --top 5 --json` `36.9 ms → 38.9 ms`; warm `facet slice "PolyglotGraph" --json` `22 ms → 25 ms`.

---

## 2. Agent-Level Benchmark Matrix

To isolate the causal impact of Facet's architecture from underlying LLM strength, evaluations hold the **model, temperature, system prompt budget, and test harness strictly constant** across three controlled arms:

| Arm | Code Interface Provided to Agent | Concurrency Mechanism |
| :--- | :--- | :--- |
| **Arm A (Baseline)** | Standard physical file tools (`read_file`, `grep`, `glob`, `edit_file`, `bash`) | Git worktrees + standard line-based Git merge |
| **Arm B (Read-Only Graph)** | Baseline + read-only AST/graph lookup MCP (representative of 2026 read-only symbol indexers) | Git worktrees + standard Git merge |
| **Arm C (Facet Full)** | Facet MCP (`facet_query`, `facet_mount`, `facet_expand`, `facet_stage` w/ surgical `replace` + `auto_commit`, `facet_patch`, `facet_test`, `facet_commit`, `facet_rebase`) | `facet-mvcc` AST-level Cahill SSI |

### 2.1 Evaluation Suites and Target KPIs

| Benchmark Suite | What It Stresses | Primary Metrics | Target Impact (Arm C vs. Arm A) |
| :--- | :--- | :--- | :--- |
| **SWE-bench Pro** (Scale AI, multi-file enterprise tasks, avg ~4 files / ~107 LOC) | Multi-file navigation, edit accuracy, context efficiency | Resolve rate (`Pass@1`), total input+output tokens per resolved task, tool turns per task, malformed-patch retries | **-55% to -75% input tokens**, **-40% tool turns**, **+8 to +15 pp Pass@1** on >=4-file tasks |
| **FeatureLoop** (Multi-turn evolving requirements & feedback loops) | Preventing regressions across turns; recovery after failure (2026 baseline: only 15.4% recover within 2 turns) | Cumulative pass rate across all evolution turns; **Regression Rate** (previously passing checks broken by later turns); **2-Turn Recovery Rate** | **>=50% reduction in cross-turn regressions**; **>=2x lift in 2-turn recovery rate** via Demand-Driven Contract Expansion |
| **ParallACT** (Decentralized parallel multi-agent complementary & contradictory tasks) | Concurrent edits without central chat orchestrator (2026 baseline collapses 62% $\to$ 16% on contradictory pairs) | Joint task resolution rate on complementary & contradictory pairs; silent post-merge build breakage rate; wasted tokens on dead branches | **0% silent semantic write-skew merges**; **>=2.5x recovery on contradictory parallel pairs** via SSI `ConflictWitness` + `facet_rebase` |
| **Facet Polyglot Vertical-Slice Suite** *(Open Reference Suite)* | Full-stack coupling: TypeScript API + Postgres numbered migrations + forced RLS + JSON i18n + Vitest | **Cross-File Omission Rate** (forgetting 1 of 6 coupled layers); **Immutable Migration Violation Rate**; **RLS Weakening Rate** | **<2% cross-file omission rate** (vs. ~25–40% baseline); **0% immutable migration mutations**; **0% unauthorized RLS mutations** |

---

## 3. Measuring Token & Context Efficiency Rigorously

Token reduction numbers are easy to game if you only measure a single read call while forcing 10 follow-up reads. Facet measures **End-to-End Task Token Accounting**:

1. **Gross Input Tokens per Resolved Task (`T_in`):** Total prompt + tool-response tokens consumed across the entire agent loop from initial task prompt to final passing test suite (including any `facet_query`, `facet_expand`, `facet_stage`, and `facet_rebase` responses).
2. **Gross Output Tokens per Resolved Task (`T_out`):** Measures output savings from delta anchor patching vs. full-file rewrites.
3. **Signal-to-Noise Ratio (`SNR`):**
   $$\text{SNR} = \frac{\text{Tokens belonging to files/symbols causally touched or referenced in reference patch}}{\text{Total source-code tokens ingested during episode}}$$
   Physical file agents typically operate at `SNR = 0.08–0.18` (82–92% irrelevant sibling code). Facet targets `SNR >= 0.65`.
4. **External Caller Catch Rate (`ECCR`):** Percentage of broken out-of-slice call sites surfaced automatically during `facet_stage` (`EXPANSION_REQUIRED`) before the agent ever invokes a full repository build/test command.

### 3.1 What a mount costs, measured (2026-12-04)

Measured with Facet's own token estimator on the monorepo the README quotes (a snapshot of its last commit, mounted through the MCP server), at the default 4,000-token budget. "Whole files" is every file the slice draws from, read whole: the cost of the physical-file baseline for the same code, and an upper bound on it, since a careful reader does not read every file whole.

| Target | Whole files | Slice document | Whole `facet_mount` answer |
| :--- | ---: | ---: | ---: |
| `DELETE /account/tax-ids/:id` | 72,398 | 3,799 | 5,627 |
| `job:billing.tax-id-verify` | 114,194 | 3,773 | 6,342 |
| `useCreateRefund` | 75,268 | 3,826 | 5,900 |
| `event:tenancy.tenant.deleted` | 43,450 | 3,818 | 5,505 |
| **All four** | 305,310 | 15,216 (`20.1x` denser) | 23,374 (`13.1x` denser) |

Four rules keep these figures honest, and each is enforced by a test:

1. **The budget bounds what is sent.** It counts the code, the lines that frame each anchor (every key of a message catalogue is named on its catalogue's line), and the lines that open the document. Counting the code alone let a 4,000-token budget produce slice documents of 7,000 tokens on average (`crates/facet-mvcc/tests/slice_budget.rs`).
2. **A slice states its true size.** `tokens_used` is the size of the slice document as sent.
3. **The answer stays close to the document.** It lists the twelve closest anchors that did not fit and counts the rest (`omitted_more`), and its anchor list carries the id, address and access mode only. Before, one answer carried a list of 370 omitted anchors: 10,617 tokens next to a slice counted as 4,000 (`crates/facet-mcp/tests/mcp_read_path.rs`).

4. **The baseline is what would have been read.** For a table that is the migrations from the one that creates it to the last one that changes it. Counting every migration in the directory, as before, added files nobody would have opened: in the demo's repository it turned 7 files into 15 (`crates/facet-graph/tests/physical_footprint.rs`). And where files are small there is nothing to save: a slice of a ten-line file costs more than the file, because of the lines that frame it.

Before these rules the same four mounts answered with 57,482 tokens (`9.6x` denser than their files). The price of honest counting is that a budget buys fewer anchors than it used to: ask for a larger `token_budget` when a slice leaves out too much.

In two recorded agent sessions on this repository (16 mounts, before these rules), mounts drew from 352,816 tokens of whole files and arrived as 56,574 tokens (`6.2x` denser); the slices alone were counted as 25,625.

The agent-level targets of section 2 (input tokens per resolved task against the physical-file arm) are not measured by any of this: they need the controlled runs that section describes.

### 3.2 Reproducible Public-Repository Benchmarks (2026-12-04)

Measured with a release build of `facet` (`cargo build --release --bin facet`) at the default 4,000-token budget on shallow clones of three public open-source repositories. Every row can be reproduced locally with `git clone --depth 1 <url> && facet --repo <dir> slice "<target>" --json` (or `facet --repo <dir> bench --top 10 --json`):

| Repository & Commit | Scale | Target | Files / Lines | Whole Files (tok) | Slice Doc (tok) | Density | Cold / Warm |
| :--- | :--- | :--- | ---: | ---: | ---: | ---: | :--- |
| `dubinc/dub` `@d491d09` | 251,082 LOC · 2,274 files · 5,681 symbols | `GET /api/links/info` | 15 / 3,280 | 27,112 | 3,834 | `7.1x` | `163 ms` / `60 ms` |
| `dubinc/dub` `@d491d09` | *(18 split `.prisma` schemas + Next.js)* | `GET /api/domains` | 13 / 2,929 | 24,157 | 3,800 | `6.4x` | `163 ms` / `64 ms` |
| `dubinc/dub` `@d491d09` | *(Prisma model -> TS callers)* | `model:Link` | 11 / 1,081 | 9,416 | 3,839 | `2.5x` | `163 ms` / `66 ms` |
| `fastapi/fastapi` `@0ff563d` | 145,198 LOC · 1,292 files · 6,001 symbols | `fastapi/routing.py#APIRoute` | 8 / 10,710 | 115,794 | 3,785 | `30.6x` | `100 ms` / `96 ms` |
| `fastapi/fastapi` `@0ff563d` | *(Tree-sitter Python)* | `solve_dependencies` | 6 / 3,047 | 30,721 | 3,782 | `8.1x` | `100 ms` / `55 ms` |
| `fastapi/fastapi` `@0ff563d` | *(Tree-sitter Python)* | `get_dependant` | 5 / 2,496 | 25,045 | 3,821 | `6.6x` | `100 ms` / `63 ms` |
| `tokio-rs/axum` `@42236ec` | 51,707 LOC · 399 files · 2,778 symbols | `axum/src/routing/mod.rs#Router` | 9 / 5,212 | 46,338 | 3,908 | `11.9x` | `90 ms` / `58 ms` |
| `tokio-rs/axum` `@42236ec` | *(Native Rust `syn 2.0`)* | `axum/src/extract/path/mod.rs#Path` | 3 / 3,362 | 30,401 | 3,922 | `7.8x` | `90 ms` / `45 ms` |

`facet bench --top 10` averages on the same commits: `dubinc/dub` `3.6x` (`12,962 -> 3,586 tok`, `306 ms` cold), `fastapi/fastapi` `13.4x` (`8,068 -> 602 tok`, `139 ms` cold), `tokio-rs/axum` `8.7x` (`34,168 -> 3,928 tok`, `210 ms` cold).

---

## 4. Reproducible Eval Harness Architecture

All benchmark runs execute inside deterministic containerized environments with:
- Frozen Git commits and pinned language-server versions (`tsc` 7.0, `pyrefly` 1.0, `rust-analyzer`, `pg_query`),
- OpenTelemetry trace capture recording every MCP call latency, token count, `facet_stage` outcome, and SSI conflict event,
- Strict separation of grading oracles via `[forbidden]` rules in `facet.toml` plus OS read-only bind mounts on the evaluation harness so Arm C is guaranteed zero oracle leakage.
