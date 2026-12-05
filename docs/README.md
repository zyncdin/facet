# Facet Documentation

**Facet** is a bidirectional, writable codebase projection engine built specifically for AI coding agents.

Human developers continue working in standard Git repositories with normal files, directories, formatters, and IDEs. AI coding agents never read or edit physical files directly. Instead, Facet compiles a task-scoped, cross-language **Virtual Slice** (`get`), lets the agent reason and edit across coupled layers inside a single dense surface, and deterministically projects those edits back onto the underlying physical files (`putback`) with lossless formatting preservation, demand-driven contract expansion, and AST-level Serializable Snapshot Isolation (SSI) for concurrent agent swarms.

---

## Documentation Map

| Document | Domain | What It Covers |
| :--- | :--- | :--- |
| [01-vision-and-thesis.md](./01-vision-and-thesis.md) | Vision & Thesis | Why physical files are a human-only abstraction, empirical 2026 failure evidence (`ParallACT`, `FeatureLoop`, `SWE-bench Pro`), agent-native design principles, anti-goals, and competitive positioning |
| [02-architecture-overview.md](./02-architecture-overview.md) | System Architecture | End-to-end dataflow, Rust crate topology (`facetd`, `facet-coord`), single-machine vs. swarm deployments, incremental indexing, and latency budgets |
| [03-slice-format-and-grammar.md](./03-slice-format-and-grammar.md) | Slice IR Specification | Formal EBNF grammar of the Virtual Slice IR, `@anchor` URI scheme (SCIP + polyglot schemes), access modes, inline metadata directives, patch protocol, and worked cross-layer examples |
| [04-bidirectional-lens-engine.md](./04-bidirectional-lens-engine.md) | Bidirectional Lens Engine | Formal Quotient, Retentive, and Additive lens laws; lossless CST splicing (`biome_rowan`, `jsonc-parser`, `pg_query` + spans, `toml_edit`); automatic import/export reconciliation; SQL migration folding & synthesis |
| [05-polyglot-graph-and-slicing.md](./05-polyglot-graph-and-slicing.md) | Graph & Slicing | Unified polyglot dependency hypergraph, SCIP/LSP ingestion, cross-layer linkers (HTTP routes, SQL/ORM, i18n, env, tests), causal slicing algorithm, token budgeting, and incremental invalidation |
| [06-contract-expansion-and-verification.md](./06-contract-expansion-and-verification.md) | Verification, Tests & Expansion | Pre-commit verification pipeline, TypeScript 7.0 (`tsc` LSP) / `pyrefly` / `ty` / `rust-analyzer` / `gopls` drivers, Demand-Driven Contract Expansion, pre-commit scoped `facet_test`, and 1-call `auto_commit` |
| [07-multi-agent-mvcc-and-ssi.md](./07-multi-agent-mvcc-and-ssi.md) | Concurrency & Swarm Isolation | Multiversion CST forest, Cahill Serializable Snapshot Isolation (`SIREAD` predicate locks, `rw-antidependency` edges, dangerous-structure detection), wildcard predicates, conflict witnesses, and partial slice rebasing |
| [08-protocol-mcp-vfs-cli.md](./08-protocol-mcp-vfs-cli.md) | Agent Transports | Model Context Protocol (2026-07-28 revision: stateless discovery, `outputSchema`/`structuredContent`, `subscriptions/listen`), zero-kext localhost NFSv3 VFS (`nfsserve`), and `facet` CLI reference |
| [09-policy-security-and-governance.md](./09-policy-security-and-governance.md) | Security & Governance | Access-mode enforcement, `[forbidden]` oracle isolation against reward hacking, BLAKE3/HMAC anchor sealing, prompt-injection containment, and enterprise audit trails |
| [10-benchmarks-and-evaluation.md](./10-benchmarks-and-evaluation.md) | Evaluation & Benchmarks | Quantitative evaluation harness, core metrics (token reduction, cross-file omission rate, `ParallACT` conflict recovery, `FeatureLoop` regression rate, putback latency), and automated lens-law property testing |
| [11-configuration-and-operations.md](./11-configuration-and-operations.md) | Configuration & Operations | `facet.toml` schema reference, custom linker plugin SDK (WASM/JSON-RPC), daemon lifecycle, OpenTelemetry instrumentation, failure recovery, and deployment guides |
| [12-developer-experience-and-ux.md](./12-developer-experience-and-ux.md) | Developer Experience & HUD | Single-binary zero-config onboarding (`facet install`), instant utilities (`facet slice`, `facet bench`), selective inverse-CST rollback (`facet undo`), embedded live HUD (`facet ui`), two-tier universal language support, and `facet demo swarm` |

---

## Implementation Status

These documents are the engineering specification. They describe the target system, and parts of it are not built yet. The root [`README.md`](../README.md) describes what the code does today; where the two disagree, the code and the root README win.

**Built (the 10 crates in `crates/`):** `facet-core`, `facet-cst`, `facet-graph`, `facet-lens`, `facet-mvcc`, `facet-verify`, `facet-policy`, `facet-mcp`, `facet-ui`, `facet-cli`.

**Specified here, not built yet:**

| Area | Specified in | What exists today |
| :--- | :--- | :--- |
| `facet-vfs` (NFSv3 / FUSE mount) | 02, 08 | Not built. Transports are MCP over stdio, the per-repo daemon's loopback TCP, and stateless `POST /mcp`. |
| `facet-coord` (distributed coordinator, PostgreSQL) | 02, 07, 11 | Not built. One coordinator per repository, shared through the local daemon. |
| `facet-plugin` (WASM / JSON-RPC linker plugins) | 02, 11 | Not built. Linkers are compiled in. |
| Separate `facet-daemon` crate, SQLite WAL store | 02 | The daemon lives in `facet-mcp` and `facet-cli`; state is in `redb` (`.facet/state.redb`, `.facet/index.redb`). |
| CST backends `biome_rowan`, `pg_query`, `ra_ap_syntax` | 02, 04, 11 | `oxc_parser` (TS/JS), `syn` (Rust), `sqlparser` (SQL), `jsonc-parser`, `toml_edit`, hand-written Prisma/GraphQL/Protobuf/OpenAPI scanners, and tree-sitter grammars for 14 more languages. |
| SCIP / LSP graph ingestion | 05 | The graph is built from Facet's own parsers and heuristic linkers. |
| LSP verifier pool (`tsc` LSP, `pyrefly`, `ty`, `rust-analyzer`, `gopls`) | 06 | Static contract checks (arity, exhaustive `switch`), plus the real compiler when a write asks for `compiler_check` (`cargo check` on a shadow copy, or the project's own TypeScript in place), plus the scoped test runner (`bun`, `pytest`, `cargo test`). |
| Lock escalation (`ModuleExportLock`), `interface_fields` predicates | 07 | Locks taken today: boundary and policy anchors, `enum_members`, `table_columns`, `i18n_prefix`, `route_table`. |
| Textbook Cahill pivot rule | 07 | Stricter: a transaction that writes is rejected as soon as a concurrent commit changed anything it read, so one stale read is enough. Set `ssi.enabled = false` for plain snapshot isolation. |
| HMAC anchor sealing | 09 | Not applied. MCP binds anchors to `(tx_id, id)` on the server; the sealing helper exists for a future stateless transport. |
| `idempotency_key` on stage and commit | 08 | Not implemented. An exact repeat of the edits staged last is applied once, which covers a retried `facet_stage`. |
| Events, jobs and i18n links outside TypeScript | 05 | TypeScript/JavaScript only. The tree-sitter languages get symbols, imports, routes, SQL table references and outbound HTTP calls; an API test is linked to the route it calls as a test of that route. |
| OpenTelemetry, Git-notes audit | 11 | Not built. The audit ledger is the BLAKE3 hash chain in `.facet/state.redb`. |

**Write path, as an agent sees it.** `facet_stage` is cumulative (each call adds to what is staged; `reset: true` starts over), a patch can name its anchor by slice id, anchor URI or selector, and every write response carries `next_step` and a `diff` preview. A new symbol is added with `new_blocks: [{ anchor, insert_after, body }]`: it is written right after the anchor `insert_after` names, at that anchor's indentation and in the file's line endings, or at the end of the file when it names none. When an edit breaks callers outside the slice they are added to the transaction and reported under `EXPANSION_REQUIRED`; a caller that is in the slice but still unfixed fails with `VERIFY_FAILED`. The same check runs on signature changes made with whole-file ops (`facet_edit`); a broken caller in a file the transaction rewrites is reported with `VERIFY_FAILED` and fixed with another file op. The `facet patch` command runs the `facet_patch` tool whether or not a daemon is up. A commit is refused while the last stage failed verification, and `facet_rebase` reports staged edits it had to discard.

**Compiler check.** `compiler_check: true` on `facet_patch`, `facet_stage` or `facet_edit` (`facet patch --compiler-check` on the command line) compiles the staged result before anything is written, and the response carries a `compiler_check` report: `outcome` (`passed`, `failed`, `not_applicable`, `unavailable`), the compiler, the time taken, the error count and a `detail`.

- **Rust.** `cargo check --workspace --all-targets --offline` runs from the workspace of the nearest `Cargo.toml`, so tests, examples and a project in a subdirectory are covered. It runs on a copy of the repository that is updated in place between checks and has its own build directory, so the project's `target/` is never touched. The first check of a repository compiles its dependencies; later ones are incremental.
- **TypeScript.** The project's own `typescript` package type-checks in place with the staged files overlaid in memory: through the compiler API up to version 6, through the native compiler's API server from version 7. Nothing is copied. The projects checked are the nearest `tsconfig.json` of each staged file (a solution-style config stands for the projects it references) and up to four more whose code references the edited anchors.
- **What counts.** Errors that are there without the edit are subtracted, so an edit is judged only on what it adds. An error inside the slice is `VERIFY_FAILED`; one in an anchor outside it is `EXPANSION_REQUIRED` with that anchor added to the transaction; one on a line that belongs to no anchor is reported against its file. Lines of a file the transaction changes are resolved in its staged text.
- **When it cannot run.** A missing toolchain, unresolved dependencies or a crashed compiler gives `unavailable`: nothing is committed, and the caller can fix the cause or commit without the check. Files no supported compiler covers give `not_applicable` and are committed.
- **Where it works.** In `verify.shadow_dir`, or by default in a per-repository directory of the user's cache (`<cache>/facet/cache/<hash>/shadow-check`). Removing that directory only costs the next check a full compile.

**Protocol revisions.** The MCP server speaks two generations of the protocol on the same connection, and the client's first message picks one. A request that names its revision in `_meta` is served statelessly as revision `2026-07-28` defines: `server/discover` lists the supported revisions, every result carries `resultType`, the cacheable ones (`server/discover`, `tools/list`, `resources/list`, `resources/read`) carry `ttlMs` and `cacheScope`, an unsupported revision is refused with error `-32022` and the list of supported ones, and `subscriptions/listen` is acknowledged by a notification that carries the request's id. A client that opens with `initialize` is answered in the revision it asks for (`2025-11-25`, `2025-06-18`, `2025-03-26` or `2024-11-05`; the newest of these for anything else) and gets results in that older shape. Both answers carry `instructions`, a short description of how to use the tools that clients pass on to the model. Checked against the official client in its default, `auto` and pinned modes over stdio; the HTTP endpoint serves the same handler but does not yet apply the `2026-07-28` header rules.

**Tasks.** A tool call that may run a compiler or tests (`facet_test`, and `facet_patch`, `facet_stage` or `facet_edit` with `compiler_check` or `run_tests`) is answered directly when it finishes within `verify.task_after_ms` (20 s by default). When it takes longer and the client declared the `io.modelcontextprotocol/tasks` extension on that request, the answer is a task (`resultType: "task"`) and the call goes on running: `tasks/get` reports its status and, once it has ended, carries the tool result (or the JSON-RPC error of a call that failed); `tasks/cancel` stops the compiler or test runner and nothing is committed afterwards; `tasks/update` is acknowledged, since no call waits for input. A client that did not declare the extension, or that opened with `initialize`, always gets the result itself. Tasks are kept in the server process for an hour: they can be read from another connection to the same daemon, and are lost when the daemon stops. A write whose client disconnects is not committed, because its transaction closes with the connection. The messages are checked against the validators of the official extension library.

**Scoped tests.** `facet_test` (or `run_tests: true` on `facet_stage`) runs a transaction's tests against the repository as the transaction leaves it, in a temporary copy under `.facet/shadow/<tx_id>/`.

- **Which tests.** The tests of the mounted target and of the code the transaction changes or removes, the tests that newly reach code it creates, and every test file it creates or edits. The rest of a slice is context: nothing about it changed, so its tests are not run. They are looked up in the committed index and in the index with the staged changes applied, so a test written in the same transaction is run. `NO_LINKED_TESTS` means none were found.
- **What the copy holds.** The indexed files with the staged edits applied; a file the transaction deletes is absent, and a test file it deletes is not run.
- **Runners.** Each language gets its own runner over its own files: one `bun test` for the TypeScript and JavaScript tests (every extension, `.tsx` included), one `pytest` for the Python tests, one `cargo test` when a Rust file is among them, and a `bun run` or `python` of its own for each QA script. The response adds up what passed, lists every failure and names the runners used; `verify.test_timeout_ms` bounds each runner. Test files in a language none of these covers are listed in `not_run`, and when nothing else could run the status is `NO_RUNNER`.
- **QA scripts.** A project can name programs that check it as a whole in `verify.qa_scripts` (globs such as `"**/check-*.ts"`). A file they name counts as a test of the code it refers to, is run as a program instead of through a test runner, and is run when it reaches anything in the slice, context included. No file is a QA script unless the project names it, and a `*.test.*` or `*.spec.*` file never is.
- **Rust.** Items of an inline module are indexed as `module.item`, so the tests in a `mod tests` block are found and linked to the functions they call.

**Read path.** A mount states how complete it is: `files` (what else each file contains), `omitted_frontier`, `unresolved_refs`, and `unresolved_unchecked` (files whose references could not be checked). The same report is produced from a warm-cache graph as from a cold one. When the budget cannot hold everything, a slice keeps what sits closest to the target: after the target, its policies and the tables, schemas and i18n keys it touches, direct dependencies come before transitive ones and the target's own file before its package before the rest of the repository; what is left out is listed in `omitted_frontier`. An `intent` phrase is matched lexically (BM25 over names, signatures and bodies, plus graph proximity) and seeds callable code ahead of type declarations and test helpers; it does not bridge vocabulary the code does not use.

**Call graph.** TypeScript/JavaScript calls are resolved through imports and member calls. Rust calls are resolved for direct calls, `value.method(..)`, and path calls (`Type::new(..)`, `module::run(..)`, `crate_name::run(..)`, `Self::helper(..)`), and items declared `pub(crate)` count as visible to other files of their crate. The contract check uses these edges for functions and for methods; a `value.method(..)` call is blamed only when every call of that name in the caller is too short, because the receiver's type is not known.

**Push notifications.** `subscriptions/listen` delivers `notifications/resources/updated` on stdio and daemon connections when a peer commit or a human edit invalidates something a subscribed slice read. The stateless HTTP endpoint has no stream to push on.

**`facet.toml` fields.** Enforced: `workspace.*`, `slicing.*`, `linkers.sql.migrations_dir`, `linkers.i18n.primary_locale`, `verify.max_auto_expand`, `verify.test_timeout_ms`, `verify.shadow_dir`, `ssi.enabled`, `ssi.lock_body_reads`, `ssi.tx_lease_ttl_secs`, `policy.forbidden`, `policy.readonly_policy`, `policy.additive_only`, `policy.sql_migrations.*`, and per-role `allow_policy_edit`, `allow_destructive_sql`, `writable_only`. Parsed but not enforced yet: `verify.syntax`, `verify.typecheck`, `verify.tests`, `ssi.predicate_escalation_limit`, `linkers.sql.enabled`, `linkers.sql.migration_naming`, `linkers.sql.always_attach_rls_policies`, `linkers.i18n.enabled`, `linkers.i18n.key_functions`, `policy.seal_anchors_hmac`, `roles.*.inherits_base_policy`, `transport.*`. Sections in [11-configuration-and-operations.md](./11-configuration-and-operations.md) that the list above does not name (`languages.*`, `linkers.http`, `linkers.tests`, `audit`, `coordinator`, `transport.vfs`) are ignored.

---

## Reading Paths by Role

### AI Agent / Harness Integrator
1. [01-vision-and-thesis.md](./01-vision-and-thesis.md) — Mental model of vertical slices vs. physical files
2. [12-developer-experience-and-ux.md](./12-developer-experience-and-ux.md) — 10-second `facet install`, `facet slice`, `facet bench`, and `facet ui`
3. [03-slice-format-and-grammar.md](./03-slice-format-and-grammar.md) — Exact IR grammar and anchor semantics
4. [08-protocol-mcp-vfs-cli.md](./08-protocol-mcp-vfs-cli.md) — MCP tool contracts, subscriptions, and VFS mounts

### Core Compiler / Systems Engineer
1. [02-architecture-overview.md](./02-architecture-overview.md) — Crate boundaries and execution pipeline
2. [04-bidirectional-lens-engine.md](./04-bidirectional-lens-engine.md) — Quotient/Retentive/Additive lens laws and CST splicing
3. [05-polyglot-graph-and-slicing.md](./05-polyglot-graph-and-slicing.md) — Hypergraph construction and token-bounded slicing
4. [06-contract-expansion-and-verification.md](./06-contract-expansion-and-verification.md) — Incremental LSP verification and contract expansion
5. [07-multi-agent-mvcc-and-ssi.md](./07-multi-agent-mvcc-and-ssi.md) — CST MVCC and Cahill SSI implementation

### Platform / Security / DevEx Engineer
1. [02-architecture-overview.md](./02-architecture-overview.md) — Local daemon (`facetd`) vs. distributed swarm coordinator (`facet-coord`)
2. [09-policy-security-and-governance.md](./09-policy-security-and-governance.md) — Access boundaries, reward-hacking prevention, and auditing
3. [10-benchmarks-and-evaluation.md](./10-benchmarks-and-evaluation.md) — Measuring ROI on internal repositories
4. [11-configuration-and-operations.md](./11-configuration-and-operations.md) — `facet.toml`, custom linkers, and production operations

---

## System Snapshot

```mermaid
flowchart LR
    subgraph Agents["AI Coding Agents / Swarms"]
        A1["Agent 1 (Slice: POST /invoices)"]
        A2["Agent 2 (Slice: GET /ledger)"]
        A3["Agent N (Slice: Webhook Retry)"]
    end

    subgraph Transport["Agent Transport & Visual Layer"]
        MCP["MCP Server (2026-07-28 Spec)"]
        VFS["Localhost NFSv3 VFS (nfsserve)"]
        CLI["facet CLI (slice / bench / undo)"]
        UI["facet ui (Live Swarm SSI HUD)"]
    end

    subgraph Engine["facetd Core Engine (Rust)"]
        MVCC["AST MVCC & Cahill SSI Coordinator"]
        LENS["Bidirectional Lens Engine (get / putback)"]
        GRAPH["Polyglot Hypergraph (SCIP + Linkers)"]
        VERIFY["Incremental Verifier & Contract Expander"]
        POLICY["Policy & Integrity Gate"]
    end

    subgraph Repo["Human Git Repository (Unmodified)"]
        TS["TypeScript / Rust / Python / Go"]
        SQL["Numbered SQL Migrations + RLS"]
        CFG["i18n JSON / TOML / Config"]
    end

    A1 & A2 & A3 --> MCP & VFS & CLI
    MCP & VFS & CLI --> MVCC
    MVCC --> UI
    MVCC <--> LENS
    LENS <--> GRAPH
    LENS <--> VERIFY
    LENS --> POLICY
    POLICY <--> TS & SQL & CFG
```

---

## Core Invariants (Non-Negotiables)

1. **Zero Human Friction:** Adopting Facet never alters Git history structure, repository folder layout, coding conventions, or human editor workflows.
2. **Hippocraticness (`PutGet`):** Committing an unmodified slice produces a byte-for-byte identical working tree (`git diff` is guaranteed empty).
3. **Strong Retentiveness:** Editing symbol $A$ in a physical file leaves every untouched sibling symbol $B$, along with its comments and whitespace trivia, byte-for-byte intact.
4. **Fail-Closed Policy Enforcement:** `[readonly:boundary]`, `[readonly:policy]`, and `[forbidden]` boundaries are enforced deterministically by the Rust engine—never delegated to prompt instructions.
5. **1-Copy Semantic Serializability:** Concurrent agents operating on overlapping symbol graphs are guaranteed serializable commit histories via AST-level `SIREAD` predicate locks and Cahill dangerous-structure detection.
