# 08. Agent Transports: MCP (2026-07-28), Localhost NFSv3 VFS, and CLI

Different coding agents interact with environments differently: modern harnesses speak **Model Context Protocol (MCP)**, legacy/general CLI agents expect **filesystem read/write tools**, and CI/automation scripts invoke **CLIs**. Facet exposes identical MVCC/lens semantics across all three surfaces without duplicating business logic.

---

## 1. Primary Transport: Model Context Protocol (`facet-mcp`)

`facet-mcp` implements the **MCP 2026-07-28 specification** (Linux Foundation / AAIF), supporting both local **stdio** (for IDE/CLI agents like Claude Code, Cursor, Codex, Windsurf, Antigravity) and **Streamable HTTP** (for cloud sandboxes and multi-agent orchestrators).

### 1.1 Protocol Compliance Highlights
- **Stateless Core Alignment:** Supports `server/discover` capability advertisement and explicit per-request `_meta` context (`io.facet/workspace`, `io.facet/agentRole`, `io.facet/txId`) rather than relying on fragile protocol-level sticky sessions—allowing `facet-mcp` HTTP endpoints to sit behind standard load balancers.
- **Typed `outputSchema` & `structuredContent`:** Every Facet tool declares both `inputSchema` and `outputSchema` (JSON Schema Draft 2020-12) and returns **both** machine-typed `structuredContent` (for programmatic harnesses and Code Mode pipelines) and a compact human/LLM-optimized `content[].text` block fallback.
- **Real-Time Push via `subscriptions/listen`:** Agents (or their host harness) subscribe to active slice resource URIs (`facet://slice/<slice_id>`) via `subscriptions/listen`. Upon receiving `notifications/subscriptions/acknowledged` (with `io.modelcontextprotocol/subscriptionId` in `_meta`), `facetd` pushes `notifications/resources/updated` whenever:
  - A peer agent commits a contract change hitting the slice's `SIREAD` boundary,
  - A human edits an overlapping physical file on disk, or
  - Background verification detects a newly broken external contract.

### 1.2 Complete MCP Tool Catalog

| Tool Name | Purpose | Idempotent | Mutates Disk? |
| :--- | :--- | :--- | :--- |
| `facet_query` | Discover routes, symbols, tables, policies, and blast-radius metrics without mounting code bodies | Yes | No |
| `facet_mount` | Open an MVCC transaction (`tx_id`), acquire `SIREAD` locks, and compile a Virtual Slice within `token_budget` | No (allocates `tx_id`) | No |
| `facet_expand` | Pull additional `@anchor` nodes, callers, callees, or layers into an existing `tx_id` | Yes | No |
| `facet_stage` | Apply surgical (`replace`) or full (`new_body`) anchor edits and optional whole-file `file_ops` into `tx_id`'s overlay + run putback & verify. Staging is cumulative (each call adds to what is staged; `reset: true` starts over); set `auto_commit: true` for a 1-call happy-path commit. Responses carry `next_step` and a `diff` preview | An exact repeat of the last call is applied once | Only if `auto_commit: true` and all gates pass |
| `facet_patch` | 1-call shorthand for small edits: mounts target anchor, applies surgical/full edit, verifies, checks SSI, and commits atomically. An ambiguous target lists its candidates and changes nothing; the transaction stays open only when follow-up is needed (expansion or conflict). `compiler_check: true` (also on `facet_stage` and `facet_edit`) compiles the staged result first and reports what ran in `compiler_check` | No | **Yes (atomic when clean)** |
| `facet_edit` | Whole-file transactional operations (`create`, `write`, `replace`, `delete`, `rename`) under policy gates, Cahill SSI, audit, and selective undo—either standalone or appended to an existing `tx_id` | No | **Yes (when `auto_commit: true`)** |
| `facet_test` | Execute causally linked `TESTS_SUBJECT` tests against `tx_id`'s staged overlay in an ephemeral shadow workspace without touching disk; returns condensed anchor-addressed assertion diffs | Yes | No |
| `facet_commit` | Run Cahill SSI validation + policy check $\to$ atomically flush CST patches to physical files. Refused while the last stage failed verification | No | **Yes (atomic)** |
| `facet_rebase` | Advance `tx_id.snapshot_lsn` to `HEAD`, auto-merging disjoint edits and refreshing stale boundary anchors | Yes | No |
| `facet_abort` | Release all `SIREAD` locks and discard staged overlay for `tx_id` | Yes | No |
| `facet_undo` | Selectively revert a committed transaction's anchor edits, file operations, and synthesized migrations while preserving later disjoint peer commits | No | **Yes (atomic)** |
| `facet_audit` | Inspect the BLAKE3 hash-chained transaction audit ledger and verify chain integrity | Yes | No |
| `facet_status` | Inspect active slices, `SIREAD` lock graph, `rw`-edges, and daemon index health | Yes | No |

### 1.3 Core Tool Schemas (Key Contracts)

#### `facet_mount` Input & Output Schema
```json
{
  "name": "facet_mount",
  "description": "Compile a writable, cross-layer Virtual Slice for a route, symbol, table, or anchor within an isolated MVCC/SSI transaction.",
  "inputSchema": {
    "type": "object",
    "required": ["target"],
    "properties": {
      "target": {
        "type": "string",
        "description": "Entrypoint query: HTTP route ('POST /v1/invoices'), symbol ('createInvoice'), SQL table ('sql:billing.invoices'), or exact AnchorUri."
      },
      "depth": { "type": "integer", "minimum": 0, "maximum": 5, "default": 2 },
      "token_budget": { "type": "integer", "minimum": 500, "maximum": 32000, "default": 4000 },
      "include": {
        "type": "array",
        "items": { "enum": ["schema", "policy", "types", "i18n", "env", "tests", "callers", "callees"] },
        "default": ["schema", "policy", "types", "i18n", "tests", "callees"]
      },
      "mode": { "enum": ["interactive", "strict"], "default": "interactive" }
    }
  },
  "outputSchema": {
    "type": "object",
    "required": ["tx_id", "slice_id", "slice_uri", "snapshot_lsn", "tokens_used", "anchors", "slice_document"],
    "properties": {
      "tx_id": { "type": "string" },
      "slice_id": { "type": "string" },
      "slice_uri": { "type": "string", "format": "uri" },
      "snapshot_lsn": { "type": "integer" },
      "tokens_used": { "type": "integer" },
      "tokens_saved_estimate": { "type": "integer" },
      "predicates_locked": { "type": "array", "items": { "type": "string" } },
      "omitted_frontier": {
        "type": "array",
        "items": {
          "type": "object",
          "properties": {
            "anchor": { "type": "string" },
            "reason": { "type": "string" },
            "token_cost": { "type": "integer" }
          }
        }
      },
      "omitted_more": {
        "type": "object",
        "properties": { "count": { "type": "integer" }, "tokens": { "type": "integer" } }
      },
      "anchors": {
        "type": "array",
        "items": {
          "type": "object",
          "required": ["id", "anchor", "access_mode"],
          "properties": {
            "id": { "type": "string" },
            "anchor": { "type": "string" },
            "access_mode": { "enum": ["writable", "writable:additive", "readonly:boundary", "readonly:policy"] }
          }
        }
      },
      "slice_document": { "type": "string" }
    }
  }
}
```

#### `facet_stage` Input & Output Schema
```json
{
  "name": "facet_stage",
  "description": "Stage surgical or full-block anchor edits into the transaction overlay, run lossless CST putback, import reconciliation, incremental type verification, optional scoped tests, and optional 1-call auto_commit.",
  "inputSchema": {
    "type": "object",
    "required": ["tx_id"],
    "properties": {
      "tx_id": { "type": "string" },
      "patches": {
        "type": "array",
        "description": "Delta anchor edits bound server-side to tx_id (no manual hash echoing required). Provide either surgical `replace` pairs, `new_body`, or `delete: true`.",
        "items": {
          "type": "object",
          "required": ["id"],
          "properties": {
            "id": { "type": "string" },
            "replace": {
              "type": "array",
              "description": "Intra-anchor surgical search/replace pairs (preferred for large functions).",
              "items": {
                "type": "object",
                "required": ["old", "new"],
                "properties": {
                  "old": { "type": "string" },
                  "new": { "type": "string" }
                }
              }
            },
            "new_body": { "type": "string" },
            "delete": { "type": "boolean", "default": false },
            "expected_hash": {
              "type": "string",
              "description": "Optional optimistic guard for stateless callers; omitted by default inside stateful tx_id."
            }
          }
        }
      },
      "new_blocks": {
        "type": "array",
        "items": {
          "type": "object",
          "required": ["anchor", "body"],
          "properties": {
            "anchor": { "type": "string" },
            "insert_after": { "type": "string" },
            "body": { "type": "string" }
          }
        }
      },
      "verify": { "type": "boolean", "default": true },
      "run_tests": { "type": "boolean", "default": false },
      "auto_commit": {
        "type": "boolean",
        "default": false,
        "description": "1-call happy path: if verify, tests, policy, and SSI all succeed, atomically commit immediately; otherwise keep tx_id open with zero disk writes."
      },
      "idempotency_key": { "type": "string" }
    }
  },
  "outputSchema": {
    "type": "object",
    "required": ["status", "tx_id", "physical_files_impacted", "diagnostics"],
    "properties": {
      "status": {
        "enum": ["COMMITTED", "READY_TO_COMMIT", "EXPANSION_REQUIRED", "VERIFY_FAILED", "TEST_FAILED", "SSI_CONFLICT", "POLICY_VIOLATION", "ANCHOR_CORRUPTED", "BLAST_RADIUS_EXCEEDED"]
      },
      "tx_id": { "type": "string" },
      "commit_lsn": { "type": "integer" },
      "physical_files_impacted": {
        "type": "array",
        "items": {
          "type": "object",
          "properties": {
            "path": { "type": "string" },
            "change_kind": { "enum": ["modified", "synthesized_migration", "created"] },
            "imports_reconciled": { "type": "integer" }
          }
        }
      },
      "diagnostics": { "type": "array", "items": { "type": "object" } },
      "test_summary": { "type": "object" },
      "auto_expanded_anchors": { "type": "array", "items": { "type": "object" } },
      "conflict_witness": { "type": "object" }
    }
  }
}
```

#### `facet_test` Input & Output Schema
```json
{
  "name": "facet_test",
  "description": "Run the transaction's tests against its staged result in a temporary copy, without touching the working tree: the tests of the mounted target and of the code it changes, the test files it creates or edits, and the project's QA scripts (`verify.qa_scripts`) that reach the slice. Tests of code the slice only shows as context are not run. Each language runs under its own runner (`bun test`, `pytest`, `cargo test`) and the results are added up. `NO_LINKED_TESTS` means none were found; `NO_RUNNER` means the ones found are in a language no runner here covers, and `not_run` lists such files.",
  "inputSchema": {
    "type": "object",
    "required": ["tx_id"],
    "properties": {
      "tx_id": { "type": "string" },
      "filter": { "type": "string", "description": "Optional test-name or anchor-id filter narrowing execution further." },
      "timeout_ms": { "type": "integer", "default": 30000 }
    }
  },
  "outputSchema": {
    "type": "object",
    "required": ["status", "tx_id", "passed", "failed", "duration_ms", "failures"],
    "properties": {
      "status": { "enum": ["TEST_PASSED", "TEST_FAILED", "NO_LINKED_TESTS", "RUNNER_TIMEOUT", "NO_RUNNER"] },
      "not_run": { "type": "array", "items": { "type": "string" }, "description": "Linked test files in a language no runner here covers." },
      "tx_id": { "type": "string" },
      "runner": { "type": "string" },
      "passed": { "type": "integer" },
      "failed": { "type": "integer" },
      "duration_ms": { "type": "integer" },
      "failures": {
        "type": "array",
        "items": {
          "type": "object",
          "properties": {
            "anchor_id": { "type": "string" },
            "test_name": { "type": "string" },
            "offset_line": { "type": "integer" },
            "expected": { "type": "string" },
            "received": { "type": "string" },
            "error": { "type": "string" },
            "origin_anchor": { "type": "string" }
          }
        }
      }
    }
  }
}
```

### 1.4 MCP Resources & Push Subscription Example
Resources exposed by `facet-mcp`:
- `facet://slice/<slice_id>` — Current Virtual Slice IR document (`text/x-facet-slice`)
- `facet://slice/<slice_id>/diff` — Preview of exact physical `git diff` synthesized by staged CST putback (`text/x-diff`)
- `facet://tx/<tx_id>/conflicts` — Live SSI conflict edges and `ConflictWitness` payloads (`application/json`)
- `facet://graph/entrypoints` — Catalog of indexed HTTP routes, SQL tables, and top-level modules (`application/json`)

Client subscription handshake (2026-07-28 spec):
```json
{
  "jsonrpc": "2.0",
  "id": 42,
  "method": "subscriptions/listen",
  "params": {
    "_meta": {
      "io.modelcontextprotocol/protocolVersion": "2026-07-28",
      "io.modelcontextprotocol/clientCapabilities": {}
    },
    "notifications": {
      "resourceSubscriptions": [
        "facet://slice/slc_9f3a2c",
        "facet://tx/tx_01JFX9K2/conflicts"
      ]
    }
  }
}
```
The request stays open. The server acknowledges it with a `notifications/subscriptions/acknowledged` notification whose `_meta["io.modelcontextprotocol/subscriptionId"]` is the request's id (`42`) and whose `notifications` lists what it will send, then emits `notifications/resources/updated` with the same id whenever a concurrent commit invalidates a boundary anchor in `slc_9f3a2c`.

---

## 2. Secondary Transport: Zero-Kext Virtual Filesystem (`facet-vfs`)

Some coding agents and sandboxed harnesses only possess generic file tools (`read_file`, `write_file`, `sed`, `rg`) and do not yet speak custom MCP tools. `facet-vfs` projects active slices into a standard OS directory mount so **any file-based agent can work inside Facet slices with zero SDK integration**.

### 2.1 Why Localhost NFSv3 (`nfsserve`) Over FUSE?
Traditional FUSE requires third-party kernel drivers (`macFUSE` on macOS, `WinFsp`/`Dokan` on Windows), which trigger enterprise MDM blocks and OS upgrade breakages.

`facet-vfs` uses **`nfsserve`**, a pure-Rust Tokio user-space **RFC 1813 NFSv3 server** bound strictly to `127.0.0.1`:
- **Zero kernel extensions required** on Linux, macOS, and Windows Pro/Enterprise (uses each OS's built-in NFS client!).
- **Automatic platform fallbacks:** On Linux headless containers without `mount.nfs` privileges, falls back cleanly to **FUSE3 (`fuser`)**; on Windows Home editions (which omit the native NFS client), falls back to **WinFsp** or CLI/MCP mode.
- **Security hardening:** Bound exclusively to `127.0.0.1` with an ephemeral high port and per-mount credential/UID check; never exposed on non-loopback interfaces.

### 2.2 Virtual Mount Directory Layout

When mounted at `.facet/mnt/` (e.g., `facet vfs mount .facet/mnt`):

```text
.facet/mnt/
├── entrypoints.json                   # [ro] Indexed HTTP routes, SQL tables, modules
├── new/                               # Write a query string to create a slice
└── slices/
    └── slc_9f3a2c/
        ├── slice.facet                # [rw] The Virtual Slice IR document!
        ├── diff.patch                 # [ro] Live physical git-diff preview of staged CST edits
        ├── status.json                # [ro] tx_id, lsn, status, diagnostics, auto_expanded_anchors
        ├── expand.req                 # [wo] Write anchor URIs to expand the slice dynamically
        └── commit.trigger             # [wo] Write "commit" (or touch) to execute facet_commit
```

**Execution Semantics:**
- Writing and closing `slice.facet` synchronously executes `facet_stage`, updating `status.json` and `diff.patch` immediately.
- If `facet_stage` triggers `EXPANSION_REQUIRED`, `slice.facet` automatically appends the newly expanded anchors (tagged `@reason(expanded:diagnostic)`) and reports the status in `status.json`.
- Writing to `commit.trigger` executes `facet_commit`; if SSI or verification fails, `write()` returns `EIO` (with the exact structured `ConflictWitness` readable immediately from `status.json`).

---

## 3. CLI Reference (`facet`)

The `facet` binary communicates with `facetd` over local IPC and supports `--json` on every subcommand for deterministic agent/script consumption.

```bash
# Zero-config setup & instant read-only utility
facet [--ref-root alias=path] install [--global] [--command <bin>] [--no-rules] [--no-gitignore] [--no-warm]
                                        # 1-command onboarding: facet.toml, .gitignore, MCP configs, agent rules, index pre-warm
facet uninstall [--global]              # Cleanly remove Facet MCP entries, agent rule blocks, and .gitignore block
facet [--ref-root alias=path] init [--force]
                                        # Write auto-detected facet.toml, merge --ref-root entries, or regenerate with --force
facet slice "POST /v1/invoices" [--html out.html]  # Instant zero-risk slice preview + token compression breakdown
facet bench [--top 10] [--json]         # 5-second local coupling, SNR, and hotspot scorecard on current repo
facet ui [--port 7421]                  # Launch embedded live Slice Fold & Swarm SSI HUD (127.0.0.1); a running daemon serves it, sessions stay connected
facet demo                              # Six agents in a repository Facet brings along, shown in the city in the browser
facet demo swarm [--ui] [--no-open] [--port 7421]  # The same story at once in the terminal, or with --ui in the city

# Daemon, indexing & distributed coordinator
facet daemon start|stop|status          # Manage local facetd background service
facet coord start --db <postgres_url>   # Start distributed multi-machine SSI swarm coordinator
facet index [--scip <path>]             # Inspect or force-refresh polyglot hypergraph

# Agent transactional slice workflow
facet query "invoices" --kind route,table --json
facet mount "POST /v1/invoices" --depth 2 --budget 4000 --json
facet expand <tx_id> --add "ts:packages/billing/src/cron.ts#runRecurringBilling"
facet stage <tx_id> --patch-file edits.json --verify [--test] [--auto-commit]
facet patch <anchor_uri> --old "..." --new "..." [--auto-commit]  # 1-call fast path for small edits
facet test <tx_id> [--filter "..."]     # Run slice-linked tests on uncommitted shadow overlay
facet diff <tx_id>                      # Preview exact physical CST diff before touching disk
facet commit <tx_id> [--idempotency-key <key>]
facet rebase <tx_id>
facet abort <tx_id>
facet undo <tx_id> [--force]            # Selective inverse-CST rollback (preserves later disjoint peer commits)

# Transport servers
facet mcp serve [--stdio | --http 127.0.0.1:7420]
facet vfs mount .facet/mnt [--backend nfs|fuse]
facet vfs unmount .facet/mnt

# Diagnostics & governance
facet locks                             # Visualize active transactions, SIREAD locks, and rw-edges
facet audit tail [--tx <tx_id>]         # Inspect immutable anchor-level audit trail
facet doctor                            # Verify CST parsers, LSP drivers, and policy integrity
```

### Standard CLI Exit Codes
| Code | Meaning |
| :---: | :--- |
| `0` | Success (`COMMITTED`, `READY_TO_COMMIT`, query OK) |
| `10` | `EXPANSION_REQUIRED` (stdout contains expansion pack JSON) |
| `11` | `SSI_CONFLICT` (stdout contains `ConflictWitness` JSON) |
| `12` | `VERIFY_FAILED` / `TEST_FAILED` (stdout contains condensed intra-slice diagnostics or assertion diffs) |
| `13` | `POLICY_VIOLATION` (attempted edit to readonly/forbidden/destructive boundary) |
| `14` | `ANCHOR_CORRUPTED` (hash mismatch, unknown anchor, or CST syntax error) |
| `15` | `UNDO_CONFLICT` (a later commit modified the same anchor; pass `--force` or inspect diff) |
| `20` | Daemon/LSP transport unavailable (`facet doctor` recommended) |
