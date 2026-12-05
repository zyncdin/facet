# 11. Configuration, Plugin SDK, and Operations

This document specifies repository configuration (`facet.toml`), the sandboxed custom linker plugin SDK, local daemon (`facetd`) and distributed coordinator (`facet-coord`) operations, observability, and troubleshooting.

---

## 1. Repository Configuration (`facet.toml`)

> The schema below is the target. The engine reads a subset of it today and ignores the rest; [Implementation Status](./README.md#implementation-status) lists which fields are enforced.

`facet.toml` lives at the repository root (committed to Git so every local developer, CI runner, and autonomous agent shares identical projection, policy, and linker rules). **`facet.toml` is optional on Day 1**: when omitted, `facetd` runs zero-config stack auto-detection (see [12-developer-experience-and-ux.md](./12-developer-experience-and-ux.md#12-zero-config-auto-detection)). Running `facet init` persists the detected configuration as an explicit starter file. That file contains only settings that take effect: fields the engine does not read yet are left out, and so are the SQL and i18n linker sections when the repository has no migrations directory or locale catalogue. Every key is optional; one that is absent keeps its default.

```toml
version = 1

[workspace]
name = "acme-platform"
ignore = ["**/node_modules/**", "**/dist/**", "**/.next/**", "**/target/**", ".facet/**"]
generated_readonly = ["**/*.generated.ts", "**/db.d.ts", "**/*.pb.go"]

# --- Default Slicing Budgets ---
[slicing]
default_depth = 2
default_token_budget = 4000
max_token_budget = 32000
stub_downgrade_threshold = 0.25   # Downgrade non-seed callees to [readonly:boundary] when <25% budget remains
render_order = ["schema", "policy", "i18n", "env", "types", "target", "callees", "boundary", "tests"]

# --- Language CST & Verifier Drivers ---
[languages.typescript]
enabled = true
cst_backend = "biome_rowan"
verifier = "tsc-lsp"              # Uses TypeScript 7.0 native Go tsc LSP when installed
scip_index = ".facet/ts.scip"     # Optional prebuilt SCIP artifact
verbatim_module_syntax = true

[languages.python]
enabled = false
verifier = "pyrefly"              # "pyrefly" | "ty" | "pyright"

[languages.rust]
enabled = false
cst_backend = "ra_ap_syntax"
verifier = "rust-analyzer"

# --- Built-In Polyglot Cross-Layer Linkers ---
[linkers.http]
enabled = true
frameworks = ["nextjs-app-router", "elysia", "hono", "express"]

[linkers.sql]
enabled = true
dialect = "postgres"
migrations_dir = "db/migrations"
migration_naming = "sequential"   # "sequential" (0015_slug.sql) | "timestamp" (YYYYMMDDHHMMSS_slug.sql)
orm_adapters = ["kysely", "drizzle", "prisma", "raw-sql"]
always_attach_rls_policies = true

[linkers.i18n]
enabled = true
primary_locale = "messages/en.json"
additional_locales = ["messages/*.json"]
key_functions = ["t", "useTranslations", "ValidationError", "ProblemDetails"]

[linkers.tests]
enabled = true
patterns = ["**/*.test.ts", "**/*.spec.ts"]

# --- Verification, Pre-Commit Tests & Contract Expansion ---
[verify]
syntax = "required"
typecheck = "required"            # "required" | "advisory" | "off"
tests = "targeted"                # "off" | "targeted" (pre-commit shadow facet_test) | "strict" (+ hidden oracles)
test_shadow_mode = "symlink-cow"  # Materialize staged overlay in .facet/shadow/<tx_id> without touching disk
test_timeout_ms = 30000
task_after_ms = 20000             # A call that runs a compiler or tests longer than this is handed back as a task
                                  # to clients that declared the tasks extension; 0 = at once
# qa_scripts = ["**/check-*.ts"]  # Programs that check the project as a whole: tests of what they refer to,
                                  # run by `facet_test` as programs (default: none)
max_auto_expand = 8               # Trigger BLAST_RADIUS_EXCEEDED above this many broken external callers
# shadow_dir = "../.facet-shadow" # Where `compiler_check` keeps its copy of the sources and its build output
                                  # (default: a per-repository directory in the user's cache)
lsp_worker_pool_size = 2
timeout_ms = 5000

# --- Multi-Agent MVCC / SSI ---
[ssi]
enabled = true
lock_body_reads = false           # true = strict body-level SIREAD; false = contract/signature SIREAD (default)
predicate_escalation_limit = 64   # Escalate fine-grained locks to ModuleExportLock above limit
tx_lease_ttl_secs = 900           # Reap abandoned transactions after 15 minutes

# --- Security, Access Policies & Roles ---
[policy]
seal_anchors_hmac = true          # Bind anchor headers cryptographically to tx_id + snapshot_lsn
forbidden = [
  ".env",
  ".env.*",
  "!**/.env.example",
  "**/*.pem",
  "tests/heldout/**"
]
readonly_policy = [
  "db/migrations#policy:*",
  "packages/auth/src/guards/**"
]
additive_only = ["db/migrations/**"]

[policy.sql_migrations]
expand_contract = true            # Reject DROP COLUMN / NOT NULL without DEFAULT / non-concurrent index
allow_destructive = false

[roles.default_worker]
inherits_base_policy = true

[roles.schema_architect]
inherits = ["default_worker"]
allow_policy_edit = ["db/migrations#policy:*"]

# --- Transports ---
[transport.mcp]
stdio = true
http_bind = "127.0.0.1:7420"      # Streamable HTTP (MCP 2026-07-28); never bind 0.0.0.0 without auth

[transport.vfs]
enabled = false
backend = "nfsserve"              # "nfsserve" (zero-kext NFSv3) | "fuse3" | "winfsp"
mount_path = ".facet/mnt"

[transport.ui]
enabled = true
http_bind = "127.0.0.1:7421"      # Embedded local live Slice Fold & Swarm SSI HUD (`facet ui`)
open_browser = true               # Auto-open default browser when invoking `facet ui`

# --- Audit & Telemetry ---
[audit]
enabled = true
git_notes = false                 # Attach provenance summaries to refs/notes/facet
otel_otlp_endpoint = ""           # Optional OTLP gRPC endpoint (e.g. "http://127.0.0.1:4317")

# --- Optional Team / Cloud Swarm Coordinator ---
[coordinator]
enabled = false
url = ""                          # e.g. "https://facet-coord.internal:8443"
auth_token_env = "FACET_COORD_TOKEN"
```

---

### Bundles and minified builds

A script or a stylesheet whose text is mostly on very long lines packed with statements is code a tool wrote for a machine to run. Facet keeps such a file whole and gives it no anchors, whatever it is named: its one-letter names are no references to the code of the repository, and resolving them took minutes for a single 550 KB bundle. The file still counts as a file: it can be read and replaced whole, but its text is not searched. A long line of data in a file a person wrote, such as an embedded image, does not make it one of these. To leave build output out of the index altogether, list it in `workspace.ignore`; the generated configuration already ignores `**/dist/**` and `**/*.min.js`.

### What keeps one file or one mishap from stalling a daemon

- **Machine-written files** are kept whole, as above. A 900 KB minified stylesheet took ten seconds to index before it was treated that way.
- **Symbols that share a name** in one file are numbered (`.row`, `.row~2`, ...) by finding the first free number directly. Counting up from 2 for each of thousands of namesakes was the cost behind that ten seconds, and it handed out a taken anchor past the 1,024th.
- **The discovery file** (`.facet/daemon.json`) is never removed by a process that wants a daemon: the daemon it names may be alive and only slow to answer. A daemon that finds its discovery file gone or naming another writes it again within two seconds, so a daemon that runs can always be found.
- **A compiler that dies without a word** (as a process does that the system could not start under load) is asked once or twice more where the question is short, and otherwise reported as a program that did not run, with the code it ended with, and not as an error in the code.

## 2. Custom Linker Plugin SDK (`facet-plugin`)

Enterprise codebases rely on internal frameworks—custom RBAC manifests, feature-flag registries, GraphQL/Protobuf schemas, workflow DSLs, or event buses—that built-in linkers cannot anticipate. `facet-plugin` lets teams register custom polyglot linkers without forking `facetd`.

### 2.1 Execution Model: Sandboxed WASM (Default) or Local JSON-RPC
- **WASM Component (`wasmtime`):** Preferred for security and speed. Plugins execute with **zero filesystem, zero network, and deterministic CPU/memory gas limits**, receiving parsed file text/CST summaries and returning virtual anchors and typed edges.
- **JSON-RPC Sidecar:** For rapid prototyping in TypeScript/Python when invoking existing internal parsers.

### 2.2 Plugin Contract (WIT / JSON Interface)

```toml
[[plugins.linkers]]
name = "internal-event-bus"
runtime = "wasm"
path = ".facet/plugins/event_bus_linker.wasm"
file_globs = ["packages/**/events.ts", "packages/**/handlers/**/*.ts"]
```

Input passed per modified file (incremental!):
```json
{
  "file_path": "packages/billing/src/service.ts",
  "language": "typescript",
  "anchors": [
    { "uri": "ts:packages/billing/src/service.ts#createInvoice", "byte_span": [410, 980] }
  ],
  "source_text": "..."
}
```

Output returned by the plugin:
```json
{
  "virtual_nodes": [
    { "uri": "event:billing.invoice.created", "kind": "Event", "label": "billing.invoice.created" }
  ],
  "edges": [
    {
      "from": "ts:packages/billing/src/service.ts#createInvoice",
      "to": "event:billing.invoice.created",
      "kind": "PUBLISHES_EVENT",
      "weight": 0.9
    }
  ],
  "predicates": [
    { "expr": "event_payload(billing.invoice.created)", "anchor": "ts:packages/billing/src/events.ts#InvoiceCreatedEvent" }
  ]
}
```

Because custom linkers run **per file on incremental edits**, adding a custom enterprise linker introduces <2 ms overhead per file save and automatically participates in causal slicing, `facet_query`, and SSI predicate locking!

---

## 3. Daemon Lifecycle & Crash Recovery

### 3.1 `facetd` Process Management
- **Auto-spawn:** Invoking `facet mount` or `facet mcp serve` connects to `~/.facet/sockets/<repo-blake3>.sock` (or Windows Named Pipe `\\.\pipe\facet-<repo-blake3>`). If no daemon is listening, the CLI spawns `facetd` cleanly in the background and waits up to 3 seconds for socket readiness.
- **Idle shutdown:** Local daemons shut down cleanly after `30m` of zero active transactions and zero open MCP/VFS connections (configurable via `--idle-timeout 0` for always-on CI/dev containers).

### 3.2 Crash Safety & Recovery Guarantees
1. **Atomic Physical Commits:** `facet_commit` writes all patched physical files to `.facet/staging/<tx_id>/<file>.tmp`, calls `fsync()`, appends a `COMMIT_PREPARED` WAL record to `.facet/state.db`, performs sequential atomic `rename()` into the working tree, and marks `COMMIT_COMPLETE`.
   - If `facetd` crashes mid-flush, restarting `facetd` replays `COMMIT_PREPARED` from `.facet/state.db` to finish or cleanly roll back incomplete file renames, guaranteeing zero half-applied multi-file commits.
2. **Stale Lock Reaping:** On restart (or lease expiry), all uncommitted transactions older than `tx_lease_ttl_secs` are automatically transitioned to `ABORTED_EXPIRED` and their `SIREAD` locks are freed.
3. **LSP Crash Isolation:** Every language server runs in an isolated child process supervised by `facet-verify`. If `tsc` or `rust-analyzer` OOMs or panics, `facet-verify` restarts it transparently with exponential backoff without dropping active MVCC transactions or CST state.

---

## 4. Observability (OpenTelemetry)

When `audit.otel_otlp_endpoint` is configured, `facetd` and `facet-coord` emit structured OpenTelemetry spans and Prometheus/OTLP metrics:

| Metric Name | Type | Labels | Purpose |
| :--- | :--- | :--- | :--- |
| `facet_mount_duration_ms` | Histogram | `target_kind`, `cache_hit` | Track slice compilation latency |
| `facet_slice_tokens_used` | Histogram | `target_kind` | Monitor agent context footprint |
| `facet_slice_tokens_saved_ratio` | Gauge/Hist | `repo` | Track token compression vs. full physical files |
| `facet_stage_outcome_total` | Counter | `status` (`READY`, `EXPANSION`, `VERIFY_FAILED`, `POLICY_VIOLATION`, `ANCHOR_CORRUPTED`) | Diagnose agent edit quality and contract-expansion frequency |
| `facet_putback_duration_ms` | Histogram | `cst_backend` | Monitor CST splicing & import reconciliation cost |
| `facet_verify_duration_ms` | Histogram | `driver` | Monitor incremental LSP check latency |
| `facet_ssi_conflicts_total` | Counter | `conflict_kind` (`WRITE_WRITE`, `DANGEROUS_STRUCTURE`, `PREDICATE_WRITE_SKEW`) | Measure swarm contention and SSI protection saves |
| `facet_active_transactions` | Gauge | `mode` (`local`, `swarm`) | Track live concurrent agent load |

---

## 5. Production Deployment Topologies

### 5.1 Local Developer & Multi-Agent Laptop Setup
```bash
# 1. Initialize or update facet.toml (persists any --ref-root flags; --force regenerates)
facet [--ref-root alias=path] init [--force]

# 2. Or run one-command onboarding (facet.toml + .gitignore + MCP configs + agent rules + pre-warm)
facet [--ref-root alias=path] install [--global]

# 3. Verify CST parsers, PATH resolution, external tools, and policy rules
facet doctor
```

### 5.2 Cloud Agent Fleet (`facet-coord` + Sandbox Workers)
```mermaid
flowchart LR
    PG[("PostgreSQL 17+\n(SSI Metadata, Leases,\nAudit Ledger)")]
    COORD["facet-coord\n(Stateless gRPC + SSE\nActive/Standby)"]
    W1["Sandbox MicroVM 1\n(facetd + Agent 1)"]
    W2["Sandbox MicroVM 2\n(facetd + Agent 2)"]
    WN["Sandbox MicroVM N\n(facetd + Agent N)"]
    GIT[("Git Remote\n(Protected Branch /\nIntegration Ref)")]

    W1 & W2 & WN <--> COORD
    COORD <--> PG
    COORD -- "serialized clean CST commits" --> GIT
```
- **Operational requirements for `facet-coord`:**
  - PostgreSQL 16+ database (runs SSI metadata checks in `SERIALIZABLE` isolation; < 5 GB storage for 1M transactions).
  - Mutual TLS (mTLS) or short-lived OIDC/JWT workload identities binding each sandbox worker to its `agent_role`.
  - Git push credentials stay **strictly inside `facet-coord`**—individual sandbox agents never need raw Git push tokens!

---

## 6. Troubleshooting & Diagnostics (`facet doctor`)

Running `facet doctor` checks all runtime prerequisites and reports actionable fixes:

| Symptom | Likely Root Cause | Resolution |
| :--- | :--- | :--- |
| `EXPANSION_REQUIRED` fires on pre-existing repo errors | Baseline diagnostic cache stale or missing | Run `facet index --refresh-baseline` or check `tsconfig.json` project references |
| `AMBIGUOUS_IMPORT` during `facet_stage` | Multiple workspace packages export identical symbol name | Add explicit `/// @use(<AnchorUri>)` hint or configure preferred barrel aliases in `facet.toml` |
| `POLICY_VIOLATION` on SQL column edit | Column added `NOT NULL` without `DEFAULT`, or `DROP COLUMN` attempted under `expand_contract = true` | Use nullable/defaulted expand migration, or escalate to human migration PR |
| Slow `facet_stage` (> 1 s on TS monorepo) | Falling back to legacy TS 5.x `tsserver` instead of TS 7.0 native Go `tsc` | Upgrade workspace TypeScript to 7.0+ or increase `verify.lsp_worker_pool_size` |
| `facet vfs mount` fails on Windows Home | Windows Home omits native NFSv3 client (`mount.exe`) | Use primary MCP transport (`facet mcp serve --stdio`), or install `WinFsp` and set `transport.vfs.backend = "winfsp"` |
| High `SSI_CONFLICT` rate in 20-agent swarm | Multiple agents mutating a single shared registry/enum anchor simultaneously | Convert the shared registry to `[writable:additive]` (disjoint key appends do not conflict!) or partition tasks by vertical slice using `facet query --blast-radius` |
