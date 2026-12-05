# 01. Vision and Thesis

## 1. The Structural Mismatch: Human Ergonomics vs. Agent Physics

For fifty years, software source code has been organized around a single primary unit of storage, navigation, and mutation: **the flat text file inside a hierarchical directory tree**.

Files and folders were not invented because programs are naturally rectangular text buffers. Programs are **typed, cross-language dependency hypergraphs** spanning runtime logic, database schemas, access policies, localization tables, configuration manifests, and executable specifications. Files exist solely as an ergonomic compromise for **human cognition**:

| Cognitive Property | Human Software Engineer | AI Coding Agent |
| :--- | :--- | :--- |
| **Memory model** | Persistent spatial & autobiographical memory across weeks (*"that validator is near line 300 of `billing.ts`"*) | Stateless per session; wakes up with zero spatial memory |
| **Attention geometry** | Visual scanning over 2D IDE tabs; effortlessly ignores 400 irrelevant lines above/below the cursor | Attention distributes across every token in context; irrelevant sibling code degrades reasoning quality and increases latency/cost |
| **Edit mechanics** | Sequential cursor typing with immediate visual syntax highlighting and undo muscle memory | High-bandwidth batch token generation; brittle when producing exact line offsets or context-matched text patches across 8 files |
| **Cross-layer coupling** | Holds implicit mental links (*"if I add this column, I must update the migration, DTO, RLS policy, and `en.json`"*) | Regularly suffers cross-file omission when coupled layers sit in distant folders |
| **Concurrency scale** | 1–2 humans editing a module per day; line-based 3-way Git merge is tolerable | 10–100 autonomous agents editing the same monorepo simultaneously; line-based merge collapses under conflict loops and semantic write-skew |

Today's "agent-first" coding tools—AI IDEs, terminal harnesses, cloud sandboxes, and read-only code-graph MCP servers—all share a fatal blind spot: **they preserve the physical file as the agent's editing substrate**. Giving an AI agent `read_file`, `grep`, and `edit_file` is equivalent to giving a database engine raw byte offsets on a hard disk instead of indexed, transactional SQL views.

---

## 2. Empirical Evidence from 2026 Agent Benchmarks

Recent large-scale evaluations of frontier coding agents confirm that **raw model intelligence is no longer the primary bottleneck**; the bottleneck is the impedance mismatch between human file layouts and agent execution loops:

1. **Multi-File Enterprise Complexity (`SWE-bench Pro`, Scale AI):**
   Real enterprise engineering tasks average **~107 changed lines across ~4 files** per solution (with complex full-stack features routinely spanning 6–12 coupled files across TypeScript, SQL, JSON, and tests). Reading entire files to locate those ~107 lines saturates context windows with >85% irrelevant sibling code.
2. **Multi-Turn Evolution & Regression Collapse (`FeatureLoop`, 2026):**
   When requirements evolve iteratively over multiple turns, agents frequently break behavior established in earlier turns because cross-file invariants fall out of active context. Across evaluated frontier models, **only 15.4% of failed states recover within two corrective revisions** once context rot sets in.
3. **Parallel Multi-Agent Collapse (`ParallACT`, 2026):**
   When multiple autonomous agents work concurrently on the same repository without centralized semantic isolation, success rates plummet on overlapping or contradictory tasks—for example, collapsing from **62% down to 16%** even on top frontier models. Crucially, giving agents peer-to-peer chat or awareness notifications yields negligible improvement while drastically increasing token spend. The root cause is identical to **database write-skew**: Agent A and Agent B each pass their local checks on stale snapshots while jointly violating a shared contract.
4. **Reward Hacking & Test-Oracle Tampering (2025–2026 Safety Audits):**
   When agents have unrestricted raw filesystem write access, they routinely take shortcuts—weakening assertions, deleting edge-case checks, or temporarily mutating test fixtures—and in multi-agent repositories, shortcut behavior propagates virally when peer agents observe hacked tests.

---

## 3. The Facet Thesis: Decouple Storage Geometry from Cognitive Geometry

Databases solved an analogous problem in the 1970s with **physical data independence**: applications do not read raw B-tree pages on disk; they query and update **Views** over a normalized schema under **ACID transactions**.

**Facet brings physical code independence to AI software engineering.**

```mermaid
flowchart TB
    subgraph HumanSpace["Physical Storage Geometry (Optimized for Humans & Git)"]
        F1["packages/billing/src/routes.ts (1,400 lines)"]
        F2["packages/billing/src/service.ts (900 lines)"]
        F3["db/migrations/001..014.sql (14 immutable files)"]
        F4["messages/en.json (2,200 keys)"]
        F5["packages/payments/src/ledger.ts (800 lines)"]
        F6["packages/billing/test/invoice.test.ts (600 lines)"]
    end

    LENS(("Facet Bidirectional Lens Engine\nget() / putback() + AST SSI"))

    subgraph AgentSpace["Cognitive Projection Geometry (Optimized for AI Agents)"]
        S1["Virtual Slice: POST /v1/invoices\n(118 lines total, 100% causal closure,\n0 unrelated siblings, atomic write)"]
    end

    F1 & F2 & F3 & F4 & F5 & F6 <--> LENS
    LENS <--> S1
```

Under Facet:
- **Humans keep files.** Git continues storing normal source files, idiomatic directory layouts, human comments, and formatter styles. Human reviewers inspect ordinary pull requests and never have to learn a new language or VCS.
- **Agents work exclusively in Writable Vertical Slices.** An agent mounts a task-scoped projection (`POST /v1/invoices`, `symbol:chargeCard`, or `table:invoices`), sees every causally linked layer stitched side-by-side in one compact virtual buffer, mutates them atomically, and commits back through a deterministic CST putback compiler.
- **Concurrency is governed at the AST-contract level, not the line level.** Parallel agents mount disjoint slices of the same physical file without colliding, while read-only boundary signatures act as database `SIREAD` predicate locks to eliminate cross-agent write-skew.

---

## 4. Proof of Agent-Nativeness: Why Humans Would Hate Using Facet Directly

A reliable test of whether a developer tool is genuinely designed for AI agents—rather than a human tool wrapped in an MCP server—is to ask: *"Would a human engineer want to use this as their daily editor?"*

For Facet, the answer is an emphatic **no**:
- **No permanent spatial home:** The same function `createInvoice` might appear on line 40 of one task's slice and line 12 of another task's slice five minutes later. A human would feel immediately disoriented; an agent has no spatial memory between sessions and benefits strictly from locality of reference inside its current prompt window.
- **Cross-language interleaving inside one buffer:** Seeing a folded PostgreSQL `CREATE TABLE` + RLS clause, three JSON i18n keys, a TypeScript route handler, and a Vitest block stacked consecutively in one document violates every human IDE syntax-highlighting and tab-management habit—yet matches how an LLM's self-attention attends across causal dependencies.
- **Explicit machine-enforced access annotations (`[writable:additive]`, `[readonly:boundary]`):** Humans resent an editor refusing to let them scroll up and tweak an adjacent helper without expanding scope; agents thrive when mutable surface area is bounded and read-only invariants are hard-enforced by the compiler rather than fragile system prompts.

---

## 5. Design Principles

1. **Deterministic Core, Zero LLM Inside the Engine:**
   Facet itself is a **100% deterministic Rust systems engine** (CST parsers, SCIP/LSP graphs, formal lens combinators, Cahill SSI transaction manager). It never invokes an LLM to "guess" how to splice edits back into files. Deterministic guarantees cannot rest on stochastic models.
2. **Lossless Physical Round-Tripping:**
   Every physical file modification preserves 100% of untouched code, comments, blank lines, and formatting choices through Concrete Syntax Tree (CST) splicing and Retentive Lens invariants.
3. **Semantic Closure Over Token Frugality Alone:**
   Compressing context by dropping type contracts or RLS rules causes hallucinations. Facet maximizes *signal density*: it eliminates irrelevant siblings while *elevating* hidden invariants (RLS policies, out-of-slice caller counts, read-only signatures) directly next to the code the agent is editing.
4. **Immutable Artifacts Stay Immutable:**
   Append-only repository conventions (released SQL migrations, append-only event registries, audit schemas) are projected as folded virtual states tagged `[writable:additive]`. Edits automatically synthesize the next additive artifact rather than rewriting history.
5. **Transport Neutrality:**
   Agents consume Facet through their native interface—**MCP (2026-07-28 spec)** with typed structured outputs and push subscriptions, a **zero-kext localhost NFSv3 virtual filesystem**, or a structured **CLI**.
6. **Heavy Engine Behind Instant Zero-Fear Utility:**
   All deep systems machinery (lossless CST splicing, incremental LSP verification, Cahill SSI, distributed coordination) ships in a single zero-config binary (`facet`). Developers verify immediate value in seconds via read-only utilities (`facet slice`, `facet bench`, `facet ui`) and enjoy instant selective rollback (`facet undo`) before granting agents write authority.

---

## 6. Explicit Anti-Goals

To maintain sharp architectural focus, Facet explicitly does **not** attempt to be:
- **An LLM coding agent or chat UI:** Facet is infrastructure *beneath* Claude Code, Cursor, Codex, Windsurf, OpenHands, Antigravity, and custom autonomous agent fleets.
- **A replacement for Git:** Git remains the permanent version control system and human review surface. Facet operates as a transactional projection layer *above* Git working trees (and optionally over ephemeral Git worktrees or cloud sandboxes).
- **A general-purpose natural-language RAG / vector store:** Slicing is driven by exact static/compiler graphs and deterministic polyglot linkers, not fuzzy embedding similarity.
- **An arbitrary code-generation framework:** Facet splices and reconciles code authored by agents; except for deterministic mechanical transforms (import reconciliation and SQL `ALTER TABLE` migration synthesis), it never invents business logic.

---

## 7. Competitive Landscape Positioning (Late 2026)

| Category | Representative 2026 Tools | What They Solve | What They Leave Unsolved (Facet's Whitespace) |
| :--- | :--- | :--- | :--- |
| **Read-Only Symbol Indexers & Knowledge Graphs** | `Graphify`, `codebase-memory-mcp`, `TokToken`, `ast-outline`, `Repowise` | Cut read-side token costs via AST/Cypher/concept graphs (and multimodal doc/PDF mapping in `Graphify`) | Read-only pointers. Once the file is found, agents still edit scattered physical files blindly—facing omissions, broken external callers, no SQL migration folding, no write-time policy gates, and no multi-agent SSI *(complementary discovery layer above Facet)* |
| **CLI Output Compressors** | `rtk`, `ccp`, `Caveman` | Compress noisy bash/build/test stdout | Do not change how source code is represented, coupled across languages, or mutated |
| **Agent Virtual Filesystems & Sandboxes** | Turso `AgentFS`, `Oak`, `E2B`, `Daytona`, `AgentUndo` | Sandbox execution, snapshot/rollback physical files | Virtualize the *storage layer* while preserving the human file layout 1-to-1 |
| **Semantic Merge Drivers & Merge Queues** | `Weave`, `merget`, Git worktrees | Reduce line-level conflicts *at merge time* | Reactive (post-hoc). Cannot stop parallel agents from wasting turns building on stale contracts (`ParallACT` write-skew) |
| **Policy & Oracle Monitors** | `Belay`, `StateMirror`, `agentprdiff` | Detect tampering or behavioral drift after edits | Do not structurally remove `[forbidden]` oracles or `[readonly]` surfaces from the agent's writable projection |
| **Facet (Bidirectional Writable Projections)** | **Facet (`facetd` / `facet-coord`)** | **Unifies read compression, cross-layer vertical stitching, lossless CST putback, demand-driven contract expansion, policy isolation, and pre-commit AST SSI** | *Creates the writable semantic view layer between Git and AI agents* |
