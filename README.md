# Facet

**Run several AI coding agents in one repository at the same time, with no branches, no worktrees and no merge conflicts. And watch them work.**

![Six agents at work in one repository, shown as a city: each agent's light stands on the files it holds, a refused edit and a conflict show in red, commits send a wave across the ground](docs/assets/facet-demo.webp)

That is `facet demo`, recorded as it ran: six agents in a repository of about a hundred files. One reads the code behind a route as a single slice. It tries to drop a security policy and is refused. Two agents change the same file at once without a conflict. One commits on code that changed under it, is stopped, rebases and commits. One commit is undone on its own.

## See it in 30 seconds

```bash
# macOS / Linux
curl -fsSL https://github.com/zyncdin/facet/releases/latest/download/install.sh | sh
```

```powershell
# Windows
irm https://github.com/zyncdin/facet/releases/latest/download/install.ps1 | iex
```

```bash
facet demo
```

`facet demo` needs nothing set up: it brings its own repository, opens the city in your browser and tells the story in the terminal as it happens.

## What it does

- **Agents read a slice, not files.** An agent asks for a route, a function, a job or a task in plain words, and gets the code that belongs to it across the layers: the handler, the service it calls, the table with its security policies, the messages, the tests. On a 2-million-line monorepo that is about 4,000 tokens where the files hold 55,000 to 125,000.
- **Agents edit functions, not files.** Two agents can change two functions of the same file at the same moment. Each edit is checked before it is written: against policy (a security rule cannot be weakened), against the code that calls what changed, and on request by the compiler and the tests.
- **A commit made on what is no longer true is stopped.** Facet knows what each agent read. When another agent changes it first, the late one is told exactly what changed, rebases and goes on. Nothing is merged afterwards, so nothing conflicts afterwards.
- **Any one commit can be taken back** without touching what other agents committed since, in the same files.
- **You see all of it.** `facet ui` shows your own repository as a city, with every agent's light on the files it holds.

It works with Claude Code, Cursor and VS Code Copilot out of the box, and with Codex CLI, Gemini CLI, Antigravity, Windsurf and Zed through `facet install --global`. It is deepest for TypeScript, PostgreSQL and Rust, and also reads Python, Go, Java, C#, C, C++, Ruby, PHP, Kotlin and Swift, along with Prisma, GraphQL, Protobuf, OpenAPI, Terraform, Bash, HTML and CSS.

## Use it in your repository

```bash
cd your-repo
facet install     # wires your agents to Facet; reload the agent afterwards
facet ui          # optional: your repository as a city, live
```

The steps in detail, and how to remove it again, are under [Installation & Onboarding](#installation--onboarding-60-seconds).

## What it saves, measured

**Reproducible public repositories** (measured on 2026-12-04 with the default 4,000-token budget):

| Repository (pinned commit) | Target | Whole files | Slice document | Density | Cold / Warm |
| :--- | :--- | :--- | :--- | ---: | :--- |
| **[`dubinc/dub`](https://github.com/dubinc/dub)** `@d491d09` *(TS + Next.js + Prisma)* | `GET /api/links/info` | 15 files (`~27,112` tok) | 17 pieces (`~3,834` tok) | **`7.1x`** | `163 ms` / `60 ms` |
| **[`dubinc/dub`](https://github.com/dubinc/dub)** `@d491d09` *(TS + Next.js + Prisma)* | `GET /api/domains` *(incl. API test)* | 13 files (`~24,157` tok) | 15 pieces (`~3,800` tok) | **`6.4x`** | `163 ms` / `64 ms` |
| **[`fastapi/fastapi`](https://github.com/fastapi/fastapi)** `@0ff563d` *(Python)* | `fastapi/routing.py#APIRoute` | 8 files (`~115,794` tok) | 20 pieces (`~3,785` tok) | **`30.6x`** | `100 ms` / `96 ms` |
| **[`fastapi/fastapi`](https://github.com/fastapi/fastapi)** `@0ff563d` *(Python)* | `solve_dependencies` | 6 files (`~30,721` tok) | 15 pieces (`~3,782` tok) | **`8.1x`** | `100 ms` / `55 ms` |
| **[`tokio-rs/axum`](https://github.com/tokio-rs/axum)** `@42236ec` *(Rust)* | `axum/src/routing/mod.rs#Router` | 9 files (`~46,338` tok) | 37 pieces (`~3,908` tok) | **`11.9x`** | `90 ms` / `58 ms` |
| **[`tokio-rs/axum`](https://github.com/tokio-rs/axum)** `@42236ec` *(Rust)* | `axum/src/extract/path/mod.rs#Path` | 3 files (`~30,401` tok) | 22 pieces (`~3,922` tok) | **`7.8x`** | `90 ms` / `45 ms` |

Reproduce any row locally (read-only, zero mutations to the cloned repo):

```bash
git clone --depth 1 https://github.com/dubinc/dub.git && facet --repo dub slice "GET /api/links/info"
git clone --depth 1 https://github.com/fastapi/fastapi.git && facet --repo fastapi slice "solve_dependencies"
git clone --depth 1 https://github.com/tokio-rs/axum.git && facet --repo axum slice "axum/src/routing/mod.rs#Router"
```

```text
Private 2.06M-line TypeScript + PostgreSQL monorepo (9,731 files, 191,503 symbols):
  DELETE /account/tax-ids/:id
    7 files (7,186 lines, ~72,398 tokens)  ->  one slice of 22 pieces, ~3,792 tokens   [19.1x denser]
  job:billing.tax-id-verify
    14 files (~124,947 tokens)             ->  ~3,847 tokens                           [32.5x denser]
  useCreateRefund   (React hook, API client, route, service, SQL, messages)
    9 files (~75,268 tokens)               ->  ~3,903 tokens                           [19.3x denser]
  event:tenancy.tenant.deleted   (event, its consumers, tables and policies)
    6 files (~55,524 tokens)               ->  ~3,926 tokens                           [14.1x denser]
```

Three things keep these figures honest:

- The size of a slice is the size of the document that is sent: the code and the lines that frame each piece of it. The whole answer to an agent adds file outlines and short lists, 5,500 to 6,300 tokens for the four above, which is 13.1x denser than the files.
- The comparison is with reading those files whole, which is more than a careful reader would spend. For a table, the files are the migrations that make it, not every migration in the directory.
- On small files there is nothing to save, and a slice can cost more than the file it comes from.

The method and the per-target table are in [docs/10-benchmarks-and-evaluation.md](docs/10-benchmarks-and-evaluation.md).

## How it works, in one paragraph

Facet keeps a graph of the repository at the level of symbols: functions, routes, tables, policies, message keys, tests, and what refers to what across languages. A slice is a projection of that graph that an agent can write back to: edits are spliced into the files without disturbing anything around them (bidirectional, lossless). Every agent works in a transaction on a snapshot, and commits go through serializable snapshot isolation at the level of symbols (Cahill SSI), which is what catches a commit made on stale reading. The engineering is specified in [`docs/`](./docs/README.md).

## Installation & Onboarding (60 seconds)

### Step 1 — Install the `facet` binary

**Prebuilt binary (no Rust toolchain required):**

```bash
# macOS / Linux (x86_64 & arm64)
curl -fsSL https://github.com/zyncdin/facet/releases/latest/download/install.sh | sh
```

```powershell
# Windows (PowerShell)
irm https://github.com/zyncdin/facet/releases/latest/download/install.ps1 | iex
```

The installers check the download against its SHA-256 sum, and upgrade in place while Facet is running: sessions that are open keep the version they started with until they are restarted. Set `FACET_INSTALL_DIR` to choose where it goes, `FACET_VERSION` to pin a release, `FACET_BASE_URL` to download from a mirror, and `FACET_NO_MODIFY_PATH=1` (Windows) to leave your `PATH` alone. You can also download the archives from [GitHub Releases](https://github.com/zyncdin/facet/releases/latest).

**From source (Rust toolchain + C/C++ compiler for bundled Tree-sitter grammars):**

```bash
cargo install --path crates/facet-cli --locked
# Ensure ~/.cargo/bin (or %USERPROFILE%\.cargo\bin on Windows) is on your PATH
```

Verify the binary is available:

```bash
facet --version
```

### Step 2 — Onboard your repository (single command)

```bash
cd your-repo
facet install
```

One command handles everything (and is idempotent on re-run):
- Auto-initializes `facet.toml` (auto-detecting referenced sibling shared roots, SQL migrations, i18n catalogues, and common build/cache ignores) or losslessly merges new `--ref-root` entries into an existing `facet.toml`.
- Adds `.facet/` to `.gitignore` when inside a Git repository.
- Wires MCP server configs for **Claude Code** (`.mcp.json`), **Cursor** (`.cursor/mcp.json`), and **VS Code / Copilot** (`.vscode/mcp.json`), automatically falling back to the absolute `facet` binary path if `facet` isn't globally resolvable on `PATH`. Also detects installed global clients (Codex CLI, Gemini CLI, Antigravity, Windsurf, Zed) and reports them so you can re-run with `--global`.
- Wires fail-open **Claude Code** hooks (`PreToolUse` / `PostToolUse`) into `.claude/settings.json` (`facet hook-augment`: context-only, `≤ 1.5s` hard deadline, never blocks) to surface matching anchors on `Grep`/`Glob`/`Bash` searches and large `Read` calls (opt out with `--no-hooks`).
- Injects marker-delimited agent rules (`<!-- facet:start --> ... <!-- facet:end -->`) into `AGENTS.md`, `CLAUDE.md`, and `.cursor/rules/facet.mdc` so agents prefer Facet slices over reading full files.
- Pre-warms `.facet/index.redb` and runs an in-process MCP smoke check so the first agent turn is instant.

**Common options:**

```bash
facet --ref-root engine=../shared-engine install   # Persist read-only external reference roots (@ext/engine/...)
facet install --global                             # Also wire Codex CLI, Gemini CLI, Antigravity, Windsurf, and Zed
facet install --command /abs/path/to/facet         # Pin an explicit binary path (for GUI hosts without shell PATH)
facet install --no-hooks                           # Skip wiring Claude Code hooks in .claude/settings.json
facet install --no-rules                           # Skip AGENTS.md / CLAUDE.md / .cursor/rules/facet.mdc
facet install --no-gitignore                       # Skip editing .gitignore
facet install --no-warm                            # Skip index pre-warming & MCP smoke check
```

### Step 3 — Reload your editor / agent

| Client | How to reload & verify |
| :--- | :--- |
| **Claude Code** | Restart the session, approve the project MCP server prompt, and run `/mcp` |
| **Cursor** | Open **Settings → MCP**, enable `facet`, or run **Developer: Reload Window** |
| **VS Code / Copilot** | Run **MCP: List Servers** from the Command Palette and start `facet` |
| **Codex CLI** (`--global`) | Restart `codex` |
| **Gemini CLI** (`--global`) | Restart the session and run `/mcp` |
| **Antigravity** (`--global`) | Restart the session |
| **Windsurf** (`--global`) | Reload Windsurf or refresh MCP servers |
| **Zed** (`--global`) | Reload Zed (`context_servers.facet` in `settings.json`) |

All agent sessions in a repo share one background Facet daemon automatically (started on first MCP connection, exits when idle, and restarts automatically after a binary upgrade); manage with `facet daemon status`, `facet daemon stop`, or `facet daemon stop --all` (invoked automatically by `install.sh` / `install.ps1` before replacing the binary). A session's connection outlives its daemon: when the daemon is stopped or replaced, a call still running is answered with an error that says to call again, and the next call starts a new daemon, so the client keeps its tools.

**Verify:**

```bash
facet doctor
facet slice "<symbol or route>"
# Then ask your agent to call `facet_status`
```

**Remove cleanly:**

```bash
facet uninstall [--global]
```

Reverses every MCP server entry, Claude Code hook entry, injected rules block, and `.gitignore` block via lossless CST edits (`facet.toml` and `.facet/` are kept — delete them manually to purge local config and cache).

## Real-World Benchmarks (Pure-Rust Core + Bundled Tree-sitter, Zero External DB)

| Codebase | Scale | Index Time (Cold / Warm) | Avg Vertical Compression (`bench --top 10`) | Cross-Layer Details |
| :--- | :--- | :--- | :--- | :--- |
| **[`dubinc/dub`](https://github.com/dubinc/dub)** (`@d491d09`) | 251,082 LOC · 2,274 files · 5,681 symbols | `163 ms` cold / **`60 ms` warm** | **`3.6x` denser** (`12,962 → 3,586 tok`, up to `15.4x`) | Next.js App Router, 18 split `.prisma` schemas, Playwright API tests |
| **[`fastapi/fastapi`](https://github.com/fastapi/fastapi)** (`@0ff563d`) | 145,198 LOC · 1,292 files · 6,001 symbols | `100 ms` cold / **`55 ms` warm** | **`13.4x` denser** (`8,068 → 602 tok`, up to `30.6x` on `APIRoute`) | Tree-sitter Python (`def`, `class`, FastAPI decorators, `pytest`) |
| **[`tokio-rs/axum`](https://github.com/tokio-rs/axum)** (`@42236ec`) | 51,707 LOC · 399 files · 2,778 symbols | `90 ms` cold / **`58 ms` warm** | **`8.7x` denser** (`34,168 → 3,928 tok`, up to `18.1x`) | Native Rust (`syn 2.0`), Axum routes, extractors, `#[test]` links |
| **Enterprise TS/PG Monorepo** *(private)* | 2,059,394 LOC · 9,731 files · 191,503 symbols | `2.98s` cold / **`0.82s` warm** (`SnapshotHit`) | **`14.9x` denser** (`47,133 → 3,163 tok`, up to `59.5x`) | `119` migrations → `560` tables, `2,477` RLS policies |
| **Facet Self-Dogfood (Rust)** | 62,831 LOC · 149 files · 2,366 AST symbols | **`0.13s` cold** (`syn 2.0`) | **`10.6x` denser** (`39,755 → 3,740 tok`) | Native Rust `enum`, `impl`, `#[test]`, Axum routes |

> In always-on MCP / HUD mode (`facet mcp serve` / `facet ui`), the hypergraph stays resident in RAM with a live OS filesystem watcher (`notify`) — hot queries and slice mounts return in **`< 15ms`** and human editor saves (`Ctrl+S`) incrementally re-parse only the modified file and push live `SIREAD` boundary invalidations to active agents.

### Swarm Commit Latency (200,000 Symbols · In-Memory Engine, Excludes Disk `fsync`)

Synthetic benchmark (`2,000` TypeScript files × `100` functions = `200,000` symbols, `199,900` call edges, `30` commits per scenario; persistent `imbl` maps keep pinned-snapshot clones O(1) while `apply_file_deltas` relinks only touched files and dependents):

| Stage | `pinned_readers=0` P50 / P95 / Max | `pinned_readers=4` P50 / P95 / Max | Index Time |
| :--- | :--- | :--- | :--- |
| Baseline (full graph rebuild) | `1438.95` / `1607.35` / `1764.76 ms` | `899.73` / `1032.13` / `1101.83 ms` | `872` / `918 ms` |
| After `Arc` sharing | `661.69` / `727.33` / `734.57 ms` | `482.64` / `523.33` / `523.49 ms` | `632` / `608 ms` |
| **Final (incremental delta + `imbl`)** | **`1.30` / `1.39` / `1.40 ms`** (`1,156×` faster P95) | **`2.53` / `3.10` / `3.18 ms`** (`333×` faster P95) | `870` / `838 ms` |

Reproduce locally:

```bash
facet bench commit --files 2000 --fns 100 --commits 30 --pinned 4
```

## Try It

```bash
# 1. Watch six agents in one repository: a slice across the layers, a refused policy edit,
#    two agents in one file, a stopped stale commit, a rebase and a selective undo
facet demo                 # in the city, in your browser
facet demo swarm           # the same story at once, in the terminal

# 2. Measure any repository's coupling, token compression & swarm hotspots (read-only, zero repo mutations)
facet bench --top 10
facet bench --html scorecard.html     # Zero-CDN interactive dark-mode HTML report
facet bench --markdown                # Copy-pasteable GitHub README scorecard

# 3. Inspect vertical slices from natural-language intent, routes, Prisma/Drizzle/OpenAPI/GraphQL/Protobuf, events, jobs, UI hooks, or git diff
facet slice "prevent self approval on billing refund"          # BM25 + graph-proximity multi-seed intent slice!
facet slice --intent "validate currency on tax IDs"            # Explicit intent mode (top 3 connected seeds)
facet slice "DELETE /account/tax-ids/:id" --html slice.html
facet slice "model:Invoice"                                    # Prisma / Drizzle model slice
facet slice "graphql:Mutation.createRefund"                    # GraphQL SDL operation -> resolver + types
facet slice "rpc:BillingService.CreateInvoice"                 # Protobuf RPC -> Go/Rust/Java handler + messages
facet slice "openapi:POST /v1/invoices"                        # OpenAPI YAML/JSON op -> backend route + schemas
facet slice "event:tenancy.tenant.deleted"
facet slice "job:billing.tax-id-verify"
facet slice "useCreateRefund"
facet slice "scene:works/the_beach_club_s_terrace"              # Single named 3D scene entity out of 35k-line JSON
facet --ref-root engine=../shared-engine slice "P12_PALETTE"   # Cross-repo read-only reference root (`@ext/engine/`)
facet slice --diff                                             # Only CST symbols touched by your working tree (+ RLS shields)
facet slice --diff origin/main                                 # PR / branch review slice
facet slice "job:billing.tax-id-verify" --also "modules/billing/api/routes/console.ts#consoleRoutes[DELETE /account/tax-ids/:id]"

# 4. Launch the live Slice Graph & Swarm SSI HUD with OS file watcher.
#    A daemon that already runs (your agents' sessions use it) serves the HUD itself:
#    nothing is stopped and no session is dropped.
facet ui
```

## Key Capabilities

- **Every write inside SSI:** `facet_edit` file operations (create/write/replace/delete/rename) get the same policy gates, write-write/SSI conflict detection, audit, and selective undo as anchor edits; slices show `@lines(start-end)`.
- **Multi-Seed Intent Slicing (BM25 + 2-Hop Graph Proximity):** Pass a natural-language task phrase (`facet slice "prevent self approval on billing refund"` or MCP `facet_mount(intent: "...")`) and Facet ranks field-weighted code-tokenized Okapi BM25 scores + 2-hop graph-proximity synergy across 190k+ symbols to auto-select the top 2–3 cohesive connected seeds in **1 single tool call** (`58,270 → 3,914 tok`, `14.9x` denser on 2.06M LOC).
- **First-Class Schema & IDL Layers Beyond Raw SQL:** Lossless CST anchors, SSI column/enum locks, and cross-layer linking for **Prisma** (`schema.prisma` `model`/`enum`/`@@map` + `prisma.<model>.*` queries), **Drizzle** (`pgTable`/`mysqlTable`/`sqliteTable`/`pgEnum` + `db.select().from(...)` / `db.query.*`), **OpenAPI 3.x / Swagger** (YAML & JSON operations + `$ref` schemas), **GraphQL SDL** (per-operation `Query`/`Mutation` fields + types/enums), and **Protobuf** (`service`/`rpc`/`message`/`enum`), alongside folded PostgreSQL migrations + forced RLS policies.
- **24-Language CST Engine (Native Rust Parsers + Declarative Tree-sitter `LangSpec`):** Combines compiler-grade pure-Rust parsers where they excel for lossless writes (**TypeScript/JS** via `oxc_parser`, **Rust** via `syn 2.0`, **PostgreSQL SQL** via `sqlparser`, **JSONC/i18n** via `jsonc-parser`, **TOML** via `toml_edit`) with a unified declarative **Tree-sitter `LangSpec`** extractor and real grammar syntax validation (`root_node().has_error()`) across 18 languages (**Python** [FastAPI/Flask, `Enum`, `pytest`, `::section` splitting], **Go** [receiver methods, `iota` enums, Gin/Echo/Fiber/Chi routes, GORM/SQL], **Java** [Spring, JPA, `@Test`], **C#** [ASP.NET, EF Core, `[Fact]`], **C**, **C++** [`enum class`, `Class::method`, GoogleTest], **Ruby/Rails** [ActiveRecord, routes, RSpec], **PHP**, **Kotlin**, **Swift**, **Bash**, **HCL/Terraform**, **HTML**, **CSS**, **Prisma**, **GraphQL SDL**, **Protobuf**, and **YAML/OpenAPI**). Prebuilt release binaries require zero local C toolchain; building from source requires a C/C++ compiler.
- **Explicit Graph-Miss Surfacing:** Every slice header (`/// NOTES: omitted_frontier=[...]; unresolved_refs=[...]`) and MCP `facet_mount` response explicitly reports unresolved tables, i18n keys, events, jobs, outbound API calls, missing local imports, and ambiguous member calls so agents never silently assume an incomplete slice is exhaustive.
- **A Slice Says How Complete It Is:** `facet_mount` also returns `files` (what else lives in each file the slice draws from) and `unresolved_unchecked` (files whose references could not be checked); the report is identical whether the graph came from a cold index or the warm cache.
- **A Write Path Agents Can Follow:** `facet_stage` is cumulative (`reset: true` starts over), patches address anchors by slice id, anchor URI or selector, and every write response carries `next_step` and a `diff` preview. Callers broken by an edit are added to the transaction automatically, a rejected stage cannot be committed, and `facet_patch` picks the anchor that contains the text or lists the candidates instead of guessing.
- **API Tests Linked to Routes in 10 More Languages:** HTTP calls made through a client object or a request helper (`client.get("/v1/invoices/123")`, `httptest.NewRequest`, MockMvc `get(...)`) link a test to the route handler it exercises, matching concrete paths against path parameters.
- **Universal Multi-Seed, File-Path & `git diff` Slicing:** Start slices from natural-language intent, HTTP routes, symbols, `model:<Name>`, `graphql:<Op>`, `rpc:<Svc.Method>`, `openapi:<METHOD /path>`, `event:<name>`, `job:<name>`, `sql:<table>`, `file:<path>`, `<path>#<selector>`, comma-separated or repeatable `--also` multi-seeds, or `facet slice --diff [ref]` (maps `git diff --unified=0` hunks to the tightest inner CST anchors without dragging untouched siblings into context; exposed in MCP as `facet_mount(target, targets, intent, diff_ref)`).
- **Async Events, Background Jobs & Full-Stack UI-to-API Wiring:** Extracts event schemas (`e.v(...)`), publishers (`events.publish` / `emit`), consumers (`consumerOf`), background jobs (`job(...)`, `operation(...)`, `enqueueJob`, `queue.add`, `tasks.trigger`), and React/UI outbound API calls (`fetch`, `serverApi`, Eden Treaty chains) so a single slice spans Frontend UI → HTTP Route → Service → Events/Jobs → Folded SQL → Forced RLS → Primary-Locale i18n.
- **Procedural 3D / CAD Sub-Function Section Slicing, Scene JSON Entities & Read-Only External Roots:** Decomposes giant procedural TS/JS & Python builder functions (`>= 55` lines) by depth-0 section banners/numbered headers into disjoint spliceable `<fn>::<section>` + `<fn>::preamble` anchors (cutting 44k-token builders down to 350–3,300 tokens), slices named entities out of 30k-line scene JSON arrays (`scene:works/<name>`, up to `1,238x` denser), auto-skips generated `scene/out/**` & `>512 KiB` bake manifests, runs the QA scripts a project names in `verify.qa_scripts` (for example `check-*-spatial.ts` / `check_*_quality.py`) through `facet_test`, and mounts external shared libraries (`--ref-root` / `workspace.extra_roots`) as fail-closed `[readonly:boundary]` anchors (`@ext/<alias>/...`).
- **Fine-Grained Per-Handler & Factory-Method CST Slicing:** Decomposes chained route builders (Elysia/Hono/Express `.get().post().delete()`) and DI factory/class methods into disjoint spliceable anchors so two agents can edit two routes in the *same* router chain simultaneously with zero merge conflict.
- **Writable Cross-Layer Projections (`get` / `putback`):** Stitches TypeScript/JS (`oxc_parser`), Rust (`syn`), Python, Go, folded PostgreSQL migrations (`sqlparser`), forced RLS policies (`[readonly:policy]`), nested/flat JSONC i18n catalogues (`jsonc-parser`), TOML (`toml_edit`), and unit tests into one compact slice—and splices edits back losslessly with automatic import reconciliation.
- **Immutable SQL Migration Folding:** Folds module-local `0001..N.sql` chains into one `[writable:additive]` virtual `CREATE TABLE` view; editing it synthesizes the next numbered migration automatically while blocking destructive `DROP COLUMN` / un-defaulted `NOT NULL` under expand/contract safety rules.
- **Real Compiler & Shadow Test Verification (`compiler_check` + `facet_test`):** Pass `compiler_check: true` to `facet_patch`, `facet_stage` or `facet_edit` (or `facet patch --compiler-check`) and the staged result is compiled before anything is written: `cargo check --workspace --all-targets` on a copy kept outside the repository, or the project's own TypeScript (5 or 7) type-checking in place with the staged files overlaid in memory. Errors are attributed back to exact `@anchor` URIs and broken callers are added to the open transaction; errors that were already there without the edit are not held against it; a check that could not run commits nothing and says why. `facet_test` runs the linked tests (`bun test`, `pytest`, `cargo test`) against the staged result in `.facet/shadow/<tx_id>/`: the tests of the code in the slice and of the code the transaction changes, plus the test files it creates or edits; files it deletes are absent from that copy.
- **AST-Level MVCC, Cahill SSI & Live Human-Edit Protection:** Non-blocking `SIREAD` anchor & wildcard predicate locks (`enum_members(...)`, `table_columns(...)`, `i18n_prefix(...)`) catch cross-file semantic write-skew across concurrent agents *and* live human editor saves via OS filesystem watching (`notify`), powering partial `facet_rebase`.
- **Two-Tier Persistent `redb` Cache & Selective Inverse-CST Undo:** Reloads 2M+ LOC repos in `< 1s` (`SnapshotHit`) without polluting uninitialized repos, and `facet undo <tx_id>` selectively reverts one multi-file transaction (and its synthesized migrations) while preserving later disjoint peer commits.

## Workspace Architecture (10 Rust Crates · 0 `unsafe` in Workspace Code)

| Crate | Responsibility |
| :--- | :--- |
| `facet-core` | Zero-I/O IR types, `@anchor` URI parser, strictest-wins access modes, surgical patches, token estimator |
| `facet-cst` | Lossless CST parsers: native Rust (`oxc_parser`, `syn`, `sqlparser`, `jsonc-parser`, `toml_edit`) + declarative Tree-sitter `LangSpec` engine (Python, Go, Java, C#, C, C++, Ruby, PHP, Kotlin, Swift, Bash, HCL, HTML, CSS, Prisma, GraphQL, Protobuf, YAML/OpenAPI) & trivia-preserving span splicer |
| `facet-policy` | `facet.toml` auto-detection, `[forbidden]`/`[readonly:policy]`/`[writable:additive]` policy engine, SQL expand/contract gate, BLAKE3 hash-chained audit ledger |
| `facet-graph` | Parallel `.gitignore`-aware polyglot hypergraph, O(1) module-aware DI/SQL/RLS/i18n linkers, two-tier `redb` + `postcard` incremental cache, causal slicer & `facet bench` |
| `facet-lens` | `get()` projector, `putback()` compiler, TS/JS import reconciler, module-scoped SQL migration synthesizer, selective inverse-CST undo |
| `facet-mvcc` | Multiversion CST forest, Cahill SSI lock manager (`SIREAD` anchors + predicates, dangerous-structure detection), `ConflictWitness`, `facet_rebase`, live `notify` OS watcher, `redb` persistence |
| `facet-verify` | Static + real compiler-backed (`cargo check` / `tsc`) Demand-Driven Contract Expansion & shadow-workspace scoped test runner (`bun test` / `pytest` / `cargo test`) |
| `facet-mcp` | MCP `2026-07-28` JSON-RPC server (`stdio` + Streamable HTTP, `server/discover`, typed `outputSchema`/`structuredContent`, `subscriptions/listen`) |
| `facet-ui` | Embedded local real-time HUD (`127.0.0.1:7421`) with interactive layered SVG dependency graph, live SSE SSI radar, and standalone `--html` / `--markdown` scorecard generators |
| `facet-cli` | Unified single-binary CLI (`slice`, `bench`, `query`, `install`, `patch`, `undo`, `audit`, `ui`, `demo`, `mcp`, `doctor`) |

## Development

```bash
cargo test --workspace
cargo build --release --bin facet
```

## Teams & Enterprise

The local CLI, MCP server, policy engine, and HUD are **Apache-2.0 and free forever** for individual developers and teams running locally.

Running AI coding agents across a larger engineering org, regulated codebase, or multi-repo monorepo? We are partnering with early design partners on:

- **Deterministic CI / PR Guardrails** — GitHub checks for cross-layer contract drift, SQL expand/contract safety, and policy enforcement (zero LLM guesswork).
- **Org-Wide AI Write Policies & Audit** — centrally signed policy bundles, tamper-evident BLAKE3 audit log ingestion, SIEM export, and SOC 2 compliance reporting.
- **Shared Multi-Repo Index & Cross-Machine SSI** — remote warm graph caches and cross-branch semantic conflict detection for parallel agent fleets.

[Request early access / join as a design partner →](https://t.me/hitasp)

## Documentation

Read the full engineering specifications in [`docs/README.md`](./docs/README.md).

## License

Licensed under the [Apache License, Version 2.0](./LICENSE).
