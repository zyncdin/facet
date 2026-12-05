# 02. System Architecture Overview

> This document describes the target architecture. Several components named here (`facet-vfs`, `facet-coord`, `facet-plugin`, a separate `facet-daemon` crate, the LSP verifier pool, SQLite storage) are not built yet. See [Implementation Status](./README.md#implementation-status) for what exists today.

## 1. High-Level Architecture

Facet is architected as a **deterministic, local-first Rust engine (`facetd`)** that mounts over any standard Git repository, with an optional **distributed coordination server (`facet-coord`)** for multi-machine agent swarms and enterprise governance.

The architecture strictly separates five concerns:
1. **Indexing & Graph Layer (`facet-graph`, `facet-cst`)** — Maintains an always-warm, incrementally updated multiversion Concrete Syntax Tree (CST) forest and polyglot dependency hypergraph.
2. **Bidirectional Lens Layer (`facet-lens`)** — Executes `get()` (causal slicing + formatting into the Virtual Slice IR) and `putback()` (anchored CST splicing, import reconciliation, additive migration synthesis).
3. **Concurrency & Isolation Layer (`facet-mvcc`)** — Runs every active agent slice inside an MVCC snapshot transaction governed by Cahill's Serializable Snapshot Isolation (SSI).
4. **Verification & Policy Layer (`facet-verify`, `facet-policy`)** — Enforces access-mode rules, anchor integrity, and fast incremental type-checking with demand-driven contract expansion.
5. **Transport & Visual Layer (`facet-mcp`, `facet-vfs`, `facet-cli`, `facet-ui`)** — Exposes identical transactional semantics over MCP (2026-07-28 spec), localhost NFSv3 (`nfsserve`), CLI, and an embedded local real-time HUD (`facet ui`) all bundled inside the single `facet` binary.

```mermaid
flowchart TB
    subgraph Clients["Agent Harnesses & Swarms"]
        CC["Claude Code / Codex / Cursor"]
        SW["Autonomous Agent Fleet"]
        CI["CI / Eval Runner"]
    end

    subgraph Transports["Transport & Visual Adapters"]
        MCP["facet-mcp\n(stdio / Streamable HTTP\nMCP 2026-07-28)"]
        VFS["facet-vfs\n(nfsserve localhost NFSv3\n/ optional FUSE3)"]
        CLI["facet-cli\n(install / slice / bench / undo)"]
        UI["facet-ui\n(Embedded Live Swarm HUD\n127.0.0.1:7421)"]
    end

    subgraph Daemon["facetd (Single-Binary Rust Daemon)"]
        TX["facet-mvcc\nMVCC CST Forest\nCahill SSI Lock Manager\nConflict Witness Builder"]
        POL["facet-policy\nAccess Modes & Sealing\nOracle Isolation\nAudit Log"]
        LENS["facet-lens\nProjector (get)\nPutback Compiler (put)\nImport Reconciler\nSQL Migration Folder"]
        GRAPH["facet-graph\nSCIP + Polyglot Hypergraph\nCausal Slicer\nToken Budgeter"]
        CST["facet-cst\nbiome_rowan (TS/JS)\njsonc-parser (JSON/C)\npg_query + spans (SQL)\ntoml_edit / tree-sitter"]
        VER["facet-verify\nLSP Pool Manager\n(TS 7.0 tsc, pyrefly/ty,\nrust-analyzer, gopls)\nContract Expander"]
        WATCH["File Watcher (notify)\nIncremental Re-indexer"]
    end

    subgraph Storage["Local Persistence"]
        DB["SQLite WAL / redb\n(Graph Cache, TX Log,\nSIREAD Table, Audit)"]
        DISK["Physical Git Working Tree"]
    end

    subgraph Cloud["Optional Team / Swarm Control Plane"]
        COORD["facet-coord (PostgreSQL)\nCross-Machine SSI Coordinator\nCentral Policy & Audit"]
    end

    CC & SW & CI --> MCP & VFS & CLI
    MCP & VFS & CLI --> TX
    TX -- "SSE events" --> UI
    TX <--> POL
    TX <--> LENS
    LENS <--> GRAPH
    LENS <--> CST
    LENS <--> VER
    GRAPH <--> CST
    WATCH --> CST & GRAPH
    TX <--> DB
    LENS -- "atomic flush on commit" --> DISK
    WATCH -- "fs events" --> DISK
    TX <-. "gRPC / SSE (swarm mode)" .-> COORD
```

---

## 2. Workspace Crate Topology

Facet is structured as a Cargo workspace with strict acyclic dependency boundaries so that core parsing, lens mathematics, and SSI concurrency logic can be embedded independently or tested deterministically in memory.

```text
facet/
├── Cargo.toml
├── crates/
│   ├── facet-core/        # Zero-I/O core types: AnchorUri, AccessMode, SliceDoc, PatchOp, ErrorCode, TokenEstimator
│   ├── facet-cst/         # Lossless CST adapters, trivia-preserving splicers, BLAKE3 structural hashing
│   ├── facet-graph/       # Polyglot dependency hypergraph, SCIP loader, cross-layer linkers, causal slicer
│   ├── facet-lens/        # get() projector, putback() compiler, import reconciler, SQL additive synthesizer
│   ├── facet-verify/      # Incremental LSP client pool, diagnostic-to-anchor mapper, contract expansion planner
│   ├── facet-mvcc/        # Multiversion CST snapshots, Cahill SSI engine, SIREAD locks, rebase planner
│   ├── facet-policy/      # facet.toml parser, rule matcher, anchor HMAC/BLAKE3 sealing, audit emitter
│   ├── facet-plugin/      # WASM (wasmtime) & JSON-RPC custom linker plugin host
│   ├── facet-mcp/         # MCP 2026-07-28 server (server/discover, structuredContent, subscriptions/listen)
│   ├── facet-vfs/         # nfsserve localhost NFSv3 VFS + optional fuser FUSE3 backend
│   ├── facet-ui/          # Embedded local web HUD (rust-embed assets + SSE stream for slice fold & SSI radar)
│   ├── facet-daemon/      # facetd engine runtime: Tokio, SQLite WAL store, notify watcher, OTel telemetry
│   ├── facet-cli/         # Unified single-binary CLI entrypoint (bundles daemon, UI, coord, install/bench/undo/demo)
│   └── facet-coord/       # Distributed swarm coordinator library/subcommand (PostgreSQL SSI state + gRPC/SSE)
└── tests/
    ├── lens-laws/         # Property-based tests for PutGet, Quotient GetPut, and Retentiveness
    ├── ssi-schedules/     # Deterministic schedule fuzzer verifying 1-copy serializability
    └── fixtures/          # Polyglot monorepo test fixtures (TS + Postgres SQL + JSON i18n + Rust + Python)
```

### Dependency Discipline
- `facet-core` has zero async runtime or filesystem dependencies.
- `facet-cst`, `facet-lens`, and `facet-mvcc` operate strictly against an abstract `VirtualRepo` trait (in-memory snapshots), allowing 100% deterministic unit and fuzz testing without touching OS disks or network sockets.
- Only `facet-daemon`, `facet-verify`, `facet-vfs`, and `facet-coord` perform OS process/file/network I/O.

---

## 3. End-to-End Request Lifecycle

### 3.1 Mount Flow (`facet_mount`)

```mermaid
sequenceDiagram
    autonumber
    participant Agent
    participant MCP as facet-mcp
    participant MVCC as facet-mvcc
    participant Graph as facet-graph
    participant Policy as facet-policy
    participant Lens as facet-lens

    Agent->>MCP: facet_mount(target="POST /v1/invoices", depth=2, budget=4000)
    MCP->>MVCC: begin_tx() -> (tx_id, snapshot_lsn)
    MVCC->>Graph: causal_slice(snapshot_lsn, target, depth, budget)
    Graph-->>MVCC: Ordered SlicePlan (anchors + boundary symbols + predicates)
    MVCC->>Policy: evaluate_plan(agent_role, SlicePlan)
    Policy-->>MVCC: Filtered Plan (strips [forbidden], tags [readonly:policy] / [writable:additive])
    MVCC->>MVCC: acquire SIREAD locks on all [readonly:boundary] & wildcard predicates
    MVCC->>Lens: project(snapshot_lsn, Filtered Plan)
    Lens-->>MVCC: SliceDocument (IR text + anchor manifest + BLAKE3 hashes)
    MVCC-->>MCP: MountResponse (tx_id, slice_uri, structuredContent, text)
    MCP-->>Agent: Slice Document + active subscription URI
```

### 3.2 Stage, Test & Commit Flow (`facet_stage` / `facet_test` → `facet_commit`, or 1-Call `auto_commit`)

1. **Stage (`facet_stage`, or 1-call `facet_patch`):**
   - Agent submits surgical intra-anchor replacements (`{ id, replace: [{ old, new }] }`), full block replacements (`{ id, new_body }`), or a VFS slice buffer against `tx_id`—with anchor hashes bound server-side (zero manual hash echoing in MCP).
   - `facet-policy` validates every modified `@anchor`: mutations to `[readonly:boundary]`, `[readonly:policy]`, or `[forbidden]` anchors are rejected immediately with `POLICY_VIOLATION`.
   - `facet-lens` executes `putback()` against the transaction's **in-memory MVCC CST overlay**—physical disk is **not** modified yet.
   - `facet-cst` verifies lossless syntax validity on every affected physical file CST.
   - `facet-verify` feeds the modified virtual files to the warm language server (`textDocument/didChange` on an isolated LSP workspace overlay) and collects incremental diagnostics.
   - If diagnostics surface **out-of-slice broken callers**, `facet-verify` classifies the result as `EXPANSION_REQUIRED` and returns the exact minimal anchors needed to fix the breakage.
2. **Scoped Pre-Commit Runtime Testing (`facet_test`, optional or gated):**
   - Materializes only the staged modified files into an ephemeral CoW/symlink shadow directory (<50 ms), executes strictly the `TESTS_SUBJECT` tests causally linked to the slice, and returns condensed anchor-addressed assertion diffs without dirtying disk.
3. **Commit (`facet_commit`, or fused via `auto_commit: true`):**
   - `facet-mvcc` runs **Cahill SSI commit validation**: checks for direct write-write anchor conflicts and dangerous structures ($T_1 \xrightarrow{rw} T_2 \xrightarrow{rw} T_3$).
   - If a conflict exists, commit aborts safely and returns `SSI_CONFLICT` with a machine-readable `ConflictWitness` (no files touched; `tx_id` remains open for `facet_rebase`).
   - If SSI, policy, verifier, and test gates all pass, `facet-daemon` flushes all patched physical files atomically (write-to-temp + `fsync` + rename in deterministic order, guarded by a brief repository commit mutex), increments `repo_lsn`, emits `notifications/resources/updated` to any subscribed peer transactions whose `[readonly:boundary]` set was touched, and writes an immutable entry to the audit log.
   - **1-Call Happy Path:** Passing `auto_commit: true` on `facet_stage` (or using `facet_patch`) fuses steps 1–3 into a single agent tool turn whenever verification and SSI are clean, falling back to an open `tx_id` only when intervention is genuinely required.

---

## 4. Deployment Topologies

### 4.1 Local Single-Developer / Local Swarm Mode (`facet daemon`)
Runs as a shared background daemon per repository (`facet daemon run`, auto-started on first `facet mcp serve --stdio` connection with configurable idle shutdown).

- **IPC:** Authenticated loopback TCP (`127.0.0.1:<ephemeral-port>`) discovered via `.facet/daemon.json`, with `facet mcp serve --stdio` acting as a lightweight stdio proxy so parallel MCP clients share one coordinator and one Cahill SSI lock table. *(Unix domain sockets / Windows named pipes are roadmap.)*
- **Persistence:** `.facet/index.redb` (two-tier incremental parse/graph cache) and `.facet/state.redb` (`redb` transaction undo & audit store). *(SQLite WAL backend is roadmap.)*
- **Live HUD & watcher:** `facet ui` hosts the embedded HUD alongside the shared daemon with a `notify` OS file watcher. A daemon that already runs starts serving the HUD when asked (`facet/ui` over its loopback IPC), so the sessions connected to it are not dropped.

### 4.2 Distributed Team / Cloud Swarm Mode (`facet-coord`, *roadmap*)
Used when autonomous agents execute across isolated cloud sandboxes (e.g., microVMs, CI runners, parallel containers) targeting the same branch/repository.

- Each sandbox runs a local `facetd` instance in **coordinator-attached mode** (`coordinator.url` in `facet.toml`).
- `facet-coord` maintains the authoritative global `repo_lsn`, distributed `SIREAD` predicate table, TTL transaction leases, and serialized commit queue in **PostgreSQL**.
- Instead of pushing raw Git commits concurrently and fighting merge queues, agents commit CST patches to `facet-coord`, which validates SSI globally, applies the serialized patch to the integration branch, and streams boundary-invalidation events to all active sandbox `facetd` instances over gRPC/SSE.

---

## 5. Latency & Resource Budgets

Because coding agents execute dozens of read/edit/verify cycles per task, Facet targets **sub-human-perceptible latency** so projection overhead never slows the agent loop:

| Operation | P50 Target (100k LOC) | P95 Target (500k LOC) | Dominant Cost Driver |
| :--- | :--- | :--- | :--- |
| Cold repository initial index | < 2.5 s | < 12 s | Parallel `rayon` CST parse + SCIP/linker extraction |
| Incremental file change re-index | < 15 ms | < 45 ms | Single-file CST re-parse + localized graph edge delta |
| `facet_query` (symbol/route discovery) | < 10 ms | < 30 ms | In-memory FST + CSR adjacency lookup |
| `facet_mount` (compile vertical slice) | < 35 ms | < 120 ms | Weighted BFS causal slicer + CST pretty-slicing + `SIREAD` insert |
| `facet_stage` (CST putback + parse check) | < 20 ms | < 60 ms | Red-green CST node splice + import reconciliation |
| `facet_stage` + incremental LSP verify | < 150 ms | < 450 ms | TS 7.0 / `pyrefly` / `ty` / `rust-analyzer` incremental check |
| `facet_commit` (SSI check + atomic flush) | < 25 ms | < 80 ms | Local SSI graph check + temp-file atomic rename |

---

## 6. External Human Edits & Working Tree Coexistence

A human engineer may edit files in VS Code or run `git checkout` while agents hold active Facet slices. `facetd` treats external filesystem writes as **implicit external transactions (`tx_external`)**:

1. The `notify` file watcher debounces external disk events (50 ms window) and re-parses modified files into new CST snapshots, advancing `repo_lsn`.
2. Diffing the old vs. new CST identifies the exact `@anchor` nodes mutated by the human.
3. Those anchors are recorded as committed writes by `tx_external` in `facet-mvcc`.
4. Any active agent slice whose `[writable]` or `[readonly:boundary]` anchors overlap with the human's edits receives an immediate MCP `notifications/resources/updated` alert and transitions to `NEEDS_REBASE`—guaranteeing an agent **never silently overwrites a human's concurrent edit**.
