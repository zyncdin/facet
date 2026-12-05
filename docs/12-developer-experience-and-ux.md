# 12. Developer Experience, Instant Utility, and Live Visual HUD

Heavy systems infrastructure—lossless Concrete Syntax Trees, incremental language servers, and Cahill Serializable Snapshot Isolation—only earns developer adoption when **the complexity disappears behind a 10-second, zero-friction, zero-fear utility**.

This specification defines Facet's Day-1 developer experience: single-binary zero-config onboarding (`facet install`), instant read-only diagnostics (`facet slice`, `facet bench`), fearless inverse-CST rollback (`facet undo`), the embedded live visual HUD (`facet ui`), two-tier universal language coverage, and the reproducible multi-agent conflict demo (`facet demo swarm`).

---

## 1. Zero-Config Single-Binary Distribution & `facet install`

### 1.1 Single Binary Architecture
All Facet capabilities ship inside one statically linked Rust binary (`facet`) distributed via `cargo binstall`, Homebrew, Scoop/Winget, `uv`/`npm` thin wrappers, and GitHub Releases:
- `facet` (CLI client & instant utilities)
- `facet daemon` (embedded `facetd` background engine)
- `facet ui` (embedded local web HUD—assets compiled into the binary via `rust-embed`, zero Node/npm required at runtime)
- `facet coord` (embedded distributed PostgreSQL swarm coordinator)

### 1.2 Zero-Config Auto-Detection
`facet.toml` is **strictly optional on Day 1**. When no `facet.toml` exists in the repository root, `facetd` runs a sub-second workspace heuristic scan:
1. Detects language ecosystems (`package.json`/`tsconfig.json`, `pyproject.toml`, `Cargo.toml`, `go.mod`, `pom.xml`, `*.csproj`).
2. Detects SQL migration directories (`db/migrations`, `supabase/migrations`, `prisma/migrations`, `drizzle/`, `migrations/`).
3. Detects i18n message catalogues (`messages/*.json`, `locales/*.json`, `public/locales/**/*.json`).
4. Auto-applies safe default policies:
   - `[forbidden]`: `.env`, `.env.*` (except `.env.example`), `**/*.pem`, `**/*.key`, `**/secrets/**`
   - `[writable:additive]`: detected numbered/timestamped SQL migration directories
   - `[readonly:policy]`: detected PostgreSQL `CREATE POLICY` statements
   - `[readonly:boundary]`: `*.generated.*`, `*.pb.go`, `node_modules/**`, `target/**`

### 1.3 One-Command Harness Integration (`facet install`)
Running `facet install` inside a repository (or `facet install --global`) auto-initializes `facet.toml`, ignores `.facet/` in `.gitignore`, wires Facet's MCP server (`facet mcp serve --stdio`, automatically resolving an absolute path if `facet` is not on `PATH`), injects marker-delimited agent rules (`AGENTS.md`, `CLAUDE.md`, `.cursor/rules/facet.mdc`), and pre-warms + smoke-tests the local index — without clobbering existing user configs:

| Agent Harness / Artifact | Config Target Updated | Integration Mode |
| :--- | :--- | :--- |
| **Claude Code** | `.mcp.json` (`mcpServers`) + `CLAUDE.md` rule block | Native MCP 2026-07-28 (`stdio`) + marker-delimited rules |
| **Cursor** | `.cursor/mcp.json` (`mcpServers`) + `.cursor/rules/facet.mdc` | Native MCP + always-apply workspace rule |
| **VS Code / Copilot** | `.vscode/mcp.json` (`servers`, `type: "stdio"`) | Native MCP (`stdio`) |
| **Generic Agents** | `AGENTS.md` | Marker-delimited `<!-- facet:start --> ... <!-- facet:end -->` rules |
| **OpenAI Codex CLI** (`--global`) | `~/.codex/config.toml` (`[mcp_servers.facet]`) | Native MCP server entry (when `~/.codex` exists) |
| **Gemini CLI** (`--global`) | `~/.gemini/settings.json` (`mcpServers`) | Native MCP server entry (when `settings.json` exists) |
| **Antigravity** (`--global`) | `~/.gemini/config/mcp_config.json` (`mcpServers`) | Native MCP server entry (when `~/.gemini/antigravity*` or `config` exists) |
| **Windsurf / OpenCode / Cline / Goose** *(planned)* | Standard MCP config JSON/TOML | Native MCP server entry *(planned)* |
| **Generic / Shell-Only Agents** *(planned)* | `.facet/mnt/` (`facet vfs mount`) | Localhost NFSv3 VFS mount *(planned)* |

`facet uninstall [--global]` reverses every MCP config entry, injected agent rule block, and `.gitignore` block cleanly using lossless CST edits (keeping `facet.toml` and `.facet/` intact).

---

## 2. Instant Zero-Fear Utilities (`facet slice` & `facet bench`)

Developers should experience Facet's core value in **under 30 seconds** without modifying a single byte of source code.

### 2.1 `facet slice <target>` (Instant Read-Only Slice Inspector)
Compiles a Virtual Slice on demand without opening a write transaction or modifying disk, displaying both the compression breakdown and the rendered Slice IR:

```bash
facet slice "POST /v1/invoices" --depth 2 --budget 4000
```

Terminal summary header (printed to stderr so stdout remains pure Slice IR when piped):
```text
FACET SLICE  target="POST /v1/invoices"  compile=34ms
  Physical footprint : 7 files · 4,912 lines · ~31,400 tokens
  Projected slice    : 8 anchors · 84 lines · ~612 tokens  (98.1% noise eliminated · 51.3x denser)
  Cross-layer links  : 1 folded SQL table [additive] · 1 forced RLS policy [policy] · 2 i18n keys · 1 test
  Boundary SIREADs   : 1 external signature · 3 wildcard predicates (table_columns, enum_members, i18n_prefix)
```

Optional `--html <out.html>` exports a self-contained interactive visual comparison showing the 7 full physical files faded out with only the projected lines highlighted and stitched into the vertical slice.

### 2.2 `facet bench` (Local Repository Context & Coupling Scorecard)
Scans the current repository locally in 3–10 seconds (zero network, zero LLM API calls) and produces a quantitative **Agent Readiness & Coupling Report** for the user's own codebase:

```bash
facet bench [--top 10] [--json]
```

Sample terminal output:
```text
FACET BENCHMARK  repo=acme-platform (184,220 LOC · 1,142 files · indexed in 1.9s)

  Metric                                Raw Physical Files    Facet Slices    Delta
  ───────────────────────────────────────────────────────────────────────────────────────
  Avg coupled files / entrypoint        6.4 files             1 virtual view  -84% jumps
  Avg context tokens / entrypoint       24,810 tokens         1,180 tokens    21.0x denser
  Signal-to-noise ratio (SNR)           11.4%                 76.8%           +65.4 pp
  Hidden security/schema couplings      47 RLS / 31 migrations (invisible to file-only reads)
  High-contention swarm hotspots        routes.ts (38 fns), en.json (2,240 keys), schema.ts

  Top Vertical Slices:
    1. POST /v1/invoices         7 files (31.4k tok) ->  612 tok  [51.3x]  +RLS +SQL +i18n
    2. POST /v1/webhooks/stripe  6 files (22.9k tok) ->  940 tok  [24.4x]  +SQL +env
    3. POST /v1/orgs/members     5 files (19.1k tok) ->  780 tok  [24.5x]  +RLS +i18n +test
```

`facet bench` gives every developer concrete proof of value on *their own* repository—not synthetic toy demos—within seconds of installation.

---

## 3. Fearless Inverse-CST Rollback (`facet undo`)

Trusting a new tool to splice edits into real source files requires an **instant, surgical safety net** that goes beyond `git checkout -- .` (which destroys concurrent work from other agents or humans).

Because `facet-mvcc` already retains the pre-commit and post-commit CST anchor hashes and exact byte patches in `.facet/state.db` (SQLite WAL), `facet undo <tx_id>` executes a **Selective Inverse-CST Rollback**:

### 3.1 Undo Algorithm
```text
UNDO(tx_id):
  1. Look up CommittedTx record in .facet/state.db:
     - mutated_anchors: [(anchor_uri, before_cst_bytes, after_cst_bytes, before_imports_delta)]
     - synthesized_files: [e.g., "db/migrations/015_add_invoices_currency.sql"]
     - commit_lsn
  2. Safety Conflict Check (never clobber later overlapping work!):
     For every anchor A in tx_id.mutated_anchors:
       Read current HEAD CST hash of A.
       If current_hash(A) != tx_id.after_hash(A):
         // A later peer agent or human edited the exact same anchor A!
         Unless --force is passed, REFUSE with UNDO_CONFLICT listing the later tx/edit.
  3. Selective Inverse Splice:
     - Splice each anchor A back to before_cst_bytes on HEAD's CST
       (preserving all disjoint edits committed AFTER commit_lsn to OTHER anchors in the same file!).
     - Reconcile imports symmetrically (removing imports introduced solely by tx_id).
     - Remove any synthesized additive files (e.g., 015_add_invoices_currency.sql) if unmodified since commit.
  4. Flush atomically, record TX_UNDONE in the immutable audit ledger, and advance repo_lsn.
```

### Key Guarantee
If **Agent A** committed `postInvoice` (`tx_A`, `lsn=101`) and **Agent B** subsequently committed `getInvoice` in the exact same `routes.ts` (`tx_B`, `lsn=102`), running `facet undo tx_A` cleanly reverts **only** `postInvoice` and its synthesized migration file while keeping Agent B's `getInvoice` commit 100% intact—completing in **< 10 ms**.

---

## 4. Embedded Live Visual HUD (`facet ui`)

When supervising multiple autonomous agents—or understanding how Facet folds a polyglot codebase—raw terminal logs are opaque. `facet ui` opens a local, zero-dependency real-time web interface (`http://127.0.0.1:7421`) powered by a read-only SSE event stream directly from `facetd` (or `facet-coord` in swarm mode).

```mermaid
flowchart LR
    DAEMON["facetd / facet-coord\n(MVCC + SSI + Graph State)"]
    SSE["GET /api/events\n(Server-Sent Events Stream)"]
    subgraph HUD["facet ui (Embedded Local Web App · 127.0.0.1:7421)"]
        V1["Slice Fold View\nPhysical Files <-> Active Vertical Slices"]
        V2["Live SSI Lock & Conflict Radar\nAgents · Writable Anchors · SIREAD Tripwires · rw-Edges"]
        V3["Commit & Diff Timeline\nOne-Click Diff Preview & Selective Undo"]
        V4["Telemetry Strip\nTokens Saved · Contract Expansions · Policy Blocks"]
    end

    DAEMON --> SSE --> V1 & V2 & V3 & V4
```

### The City View (the first page)

![The city view during the demo: an agent's commit glows green, a conflict shows red beside it](assets/facet-city.png)

`facet ui` opens on the repository drawn as a city: a directory is a district, a file is a building whose footprint follows its size and whose height follows the symbols it defines. It is a city at night. A building is a dark body with rows of windows, of which a few are lit while nobody is there; the city has no colour of its own, so that colour always means an agent:

- **Mounted slice:** a column of the agent's light stands on every file the slice draws from, with the agent's name above them. The windows of those buildings light up in its colour (some for a file it reads, most for one it edits), and the light falls on the streets around them.
- **Staged edits:** rings climb the buildings being edited.
- **Commit:** a wave crosses the city from the committed files, which stay warm in the agent's colour and cool down over about a minute. A person's edit does the same in white.
- **Compiler check or test run:** a ring travels up and down the buildings being checked for as long as the check runs; a failed one leaves them red for a while.
- **Conflict:** the file in conflict turns red and is joined to the other files that agent holds.
- **An edit that policy refuses:** a red frame closes on the roof of the file it was aimed at.
- **Undo:** the files a commit is taken back from light up in nobody's colour, with a small wave.

Nothing in the city moves unless an event happened in the repository. The camera does: it follows the action. It glides to the files a slice draws from, comes closer for an edit or a check, draws back for a commit so that its wave is seen, and goes at once, from high up, to a conflict or a refused edit; a long way is flown in an arc over the city. Eight seconds after the last event it returns to the view of the whole city, around which it drifts slowly while nothing happens. Whoever drags the view has the camera to themselves for twenty seconds; `f` (or the link at the bottom right) turns following off, and the choice is remembered. With `prefers-reduced-motion` the camera does not move by itself at all. The side panels list the agents at work, the tokens not sent to agents (whole files minus what mounts really sent, response envelope included), and the commits of the last minute. Clicking a building shows the file's symbols and draws its links to the files it uses and that use it; `/` finds a file by any part of its path.

The view is served from `GET /api/city` (files and active transactions), `GET /api/city/file?path=` (one file's symbols and links) and the event stream, whose events carry the agent, the files and, for a mount, the token counts; a compiler check or a test run is an event when it starts and when it ends. Its script is `crates/facet-ui/web/src`, bundled with `bun run build` into `crates/facet-ui/src/assets/city.min.js`; the bundle is committed, so building Facet needs no JavaScript tooling. The page asks nothing of the network: its typeface (Barlow, under the SIL Open Font License, in `crates/facet-ui/src/assets/fonts`) is served from the binary like the rest. Recorded from a headless browser on a discrete GPU, the hundred-file city of the demo was captured with its glow at 10 to 33 frames a second. That is the rate of the capture, which varied with what else the machine was doing; the page's own rate was not measured. A city of eleven thousand files was checked for legibility, not for frame rate. The panels described below stay available at `/hud`.

A page always belongs to the Facet that runs. The pages and the script a binary carries give that build a name, which `GET /api/city` reports as `build`. The page asks for its script by that name (`/assets/city.js?v=<build>`), and the pages and the state are answered with `Cache-Control: no-store`, so a browser has no copy of its own to show for a restored tab or for the Back button. A page that stayed open while the daemon behind it was replaced by another build sees the other name in the next answer and loads itself again, once. Without this, upgrading Facet could leave a browser showing the page of the version before: checked in Edge with two builds serving the same address in turn, the open tab moved to the second build's page about three seconds after it started (2.5 and 3.2 in two runs), and the Back button and a reopened browser showed the second build's page as well.

### Core HUD Panels
1. **Physical ↔ Virtual Fold Explorer:** Select any active agent slice (or enter a query like `POST /v1/invoices`) to visually inspect which exact line ranges across 6–10 physical files collapsed into the slice, color-coded by access mode (`writable`, `writable:additive`, `readonly:policy`, `readonly:boundary`).
2. **Live Swarm SSI Conflict Graph:** Renders active concurrent agent transactions as live graph nodes connected to their `[writable]` anchors (solid edges) and `[readonly:boundary]` / wildcard `SIREAD` predicate locks (dashed tripwire edges). The moment an $rw$-antidependency forms ($T_1 \xrightarrow{rw} T_2$) or a dangerous structure triggers (`SSI_CONFLICT`), the exact conflicting edge pulses red with the live `ConflictWitness` signature diff and `facet_rebase` resolution trace.
3. **Audit & Selective Undo Timeline:** Chronological feed of committed transactions, synthesized SQL migrations, policy rejections, and one-click `facet diff` / `facet undo` controls.
4. **Live Telemetry Bar:** Cumulative session tokens saved vs. raw physical reads, average slice SNR, external callers caught by Demand-Driven Contract Expansion, and blocked policy/oracle violations.

**One daemon, with or without the HUD.** When a daemon already runs for the repository, which it does whenever an agent session is connected, `facet ui` asks that daemon to serve the HUD and prints its address. Nothing is stopped, so the sessions stay connected and the city shows their work from the first event. Asked again, it prints the address the HUD already has. With no daemon running, `facet ui` starts one that serves the HUD from the start.

> **Security Note:** `facet ui` binds strictly to `127.0.0.1` by default, serves read-only state unless CSRF-protected local action tokens are supplied for `undo`/`abort`, and never displays `[forbidden]` file paths or contents.

---

## 5. Two-Tier Language Coverage Matrix (Universal Day-1 Utility)

To ensure Facet works immediately on virtually any GitHub repository while delivering compiler-grade guarantees on primary production stacks, `facet-cst` and `facet-lens` operate on a clean **two-tier capability contract**:

| Tier | Languages & Formats | CST / Splicer Backend | Capabilities Guaranteed |
| :--- | :--- | :--- | :--- |
| **Tier 1 (Compiler-Grade Deep Stack)** | **TypeScript / JS / JSX / TSX**, **JSON / JSONC (i18n)**, **PostgreSQL SQL (DDL + RLS + Migrations)**, **Rust**, **Python** | `biome_rowan`, `jsonc-parser` CST, `pg_query.rs` + spans, `ra_ap_syntax`, `ruff_python_parser` | 100% lossless CST splicing, automatic import/export reconciliation, folded `[writable:additive]` SQL migration synthesis, warm incremental LSP verification, Demand-Driven Contract Expansion, wildcard `SIREAD` predicate locks |
| **Tier 2 (Universal Structural Support)** | **Go**, **Java**, **C#**, **C / C++**, **Ruby**, **PHP**, **Kotlin**, **Swift**, **TOML**, **YAML** | `tree-sitter` Rust runtime + reverse-offset byte-span trivia splicer + `toml_edit` | Top-level symbol/class/method/struct slicing, lossless untouched-sibling preservation (`Strong Retentiveness`), structural `@anchor` hashing, anchor-level MVCC & write-write / boundary `SIREAD` SSI isolation, optional LSP verification (`gopls`, `clangd`, `jdtls`) |

Tier-2 languages degrade gracefully without silent guesswork: if a Tier-2 language lacks an automatic import reconciler, physical file import headers are projected as an explicit compact `@anchor(<lang>:<path>#imports) [writable]` block at the top of the slice so edits remain 100% deterministic.

---

## 6. Reproducible Multi-Agent Demo Harness (`facet demo swarm`)

`facet demo` is the first thing to run after installing: it needs no repository, no agent and no setup. It builds the repository of a small product in memory (about a hundred files: nine packages of TypeScript with routes, services, helpers and tests, PostgreSQL migrations with row-level security, and a message catalogue), serves it as a city, opens the browser, and waits until a page follows its events. Then six agents work in it, at a pace somebody can watch, while the terminal says in plain words what happens:

1. An agent reads the code behind `POST /v1/invoices` as one slice across seven files: the route, its service, the table with its security policy, the messages and the test.
2. It tries to drop the security policy of the table and is refused.
3. It adds a currency in one commit: a column (as a new migration), a message and the route.
4. Another agent changes another function of the same file at the same time, with no conflict.
5. A third adds a status to an enum; Facet finds the function outside its slice that must now handle it.
6. A fourth, which had read the old statuses, tries to commit, is stopped, rebases, handles the new status and commits.
7. The first commit is undone on its own; what the others committed since, in the same files, stays.

The demo checks itself: a step that ends otherwise than told stops it with an error, so `facet demo swarm` in CI is a test of everything it shows. After the story the agents keep working, one small commit every few seconds, until the command is stopped, so that there is something to look at while exploring the city.

| Command | What it does |
| :--- | :--- |
| `facet demo` | The story in the city, in the browser (the same as `facet demo swarm --ui`) |
| `facet demo swarm` | The story at once, in the terminal |
| `facet demo swarm --ui --no-open` | Prints the address instead of opening the browser |
| `facet demo swarm --ui --port 7500` | Another port; if the port is taken, the next free one is used |

The clip at the top of the README is this demo as it ran, recorded from a headless browser with `scripts/clip/take.sh` (it needs `bun` and a Chromium browser). Record it again when the city or the story changes, so that what the README shows is what the command does.

With plain Git and one worktree per agent, the same tasks meet a merge conflict in `routes.ts` (step 4), a clean merge that no longer compiles or silently mishandles the new status (steps 5 and 6), and a revert that has to be untangled by hand from later commits in the same files (step 7). The demo does not run that comparison; it shows what Facet does instead.

---

## 7. Staged Delivery Architecture

Facet delivers full standalone utility from its very first public release without requiring the distributed cloud control plane on Day 1:

1. **Release 1 — Local Core Engine & Instant Utility (`facet`):**
   - Rust workspace (`facet-core`, `facet-cst`, `facet-graph`, `facet-lens`, `facet-mvcc`, `facet-policy`, `facet-mcp`, `facet-ui`, `facet-cli`).
   - Tier-1 lossless CSTs (TS/JS, JSON/JSONC, PostgreSQL SQL migration folding) + Tier-2 universal Tree-sitter span splicer.
   - Local SQLite WAL multiversion CST forest & Cahill SSI (`SIREAD` locks + `ConflictWitness` + `facet_rebase`).
   - Ergonomic agent MCP workflow: 1-call `facet_patch` / `auto_commit: true`, hash-free intra-anchor surgical `replace` patches, and pre-commit scoped `facet_test(tx_id)` shadow execution.
   - `facet install`, `facet slice`, `facet bench`, `facet undo`, `facet ui` live HUD, `facet demo swarm`, and MCP 2026-07-28 server (`stdio` + Streamable HTTP).
2. **Release 2 — Warm LSP Pool, Contract Expansion & Zero-Kext VFS:**
   - Managed incremental verifier drivers (TypeScript 7.0 `tsc` LSP, `pyrefly` 1.0 / `ty` 1.0, `rust-analyzer`, `gopls`) + baseline diagnostic subtraction + Demand-Driven Contract Expansion (`EXPANSION_REQUIRED` + blast-radius guard).
   - `facet-vfs` via pure-Rust `nfsserve` localhost NFSv3 (plus FUSE3 fallback).
3. **Release 3 — Distributed Swarm Control Plane & Enterprise Extensibility:**
   - `facet-coord` over PostgreSQL (cross-sandbox SSI, TTL leases, fencing tokens, mTLS/OIDC, centralized Git integration commits).
   - `facet-plugin` sandboxed WASM (`wasmtime`) + JSON-RPC custom linker SDK.
