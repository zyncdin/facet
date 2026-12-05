# 07. Multi-Agent Concurrency: AST-Level MVCC and Serializable Snapshot Isolation (SSI)

When a single agent edits a repository, physical file contention rarely surfaces. When 5–50 autonomous agents run concurrently on the same repository (swarms, parallel feature workers, automated refactoring fleets), **traditional Git branching and line-based merging break down catastrophically**:

- Empirical findings from **ParallACT (2026)** show multi-agent coding success rates collapsing from **62% down to 16%** on overlapping or contradictory tasks—even when agents can message one another directly.
- Two failure modes dominate:
  1. **False syntactic conflicts:** Agent A adds a route at the bottom of `routes.ts`; Agent B modifies a route at the top and adds an import. Git triggers a line-level merge conflict and forces expensive rebase loops even though the edits are semantically disjoint.
  2. **Silent semantic write-skew:** Agent A modifies an exported enum or type signature in `types.ts`; Agent B writes a new consumer in `handler.ts` assuming the old contract. Git merges both branches cleanly with **zero conflict markers**, and the combined codebase silently breaks.

**Facet treats a shared codebase as an ACID database over a multiversion Concrete Syntax Tree forest**, adapting **Cahill, Röhm, and Fekete's Serializable Snapshot Isolation (SSI)** algorithm (the same theoretical foundation powering PostgreSQL's `SERIALIZABLE` isolation level) directly to AST/CST symbol graphs.

---

## 1. Multiversion CST Forest (MVCC Layer)

Every committed change to the repository—whether from `facet_commit` or an external human edit (`tx_external`)—increments a monotonic 64-bit **`repo_lsn`** (Log Sequence Number) and produces a new immutable logical **Repository Snapshot** $S_{\text{lsn}}$:

- **Zero-Copy Structural Sharing:** Because `biome_rowan` / `ra_ap_syntax` green trees and content-addressed CST slabs are immutable, advancing from $S_n$ to $S_{n+1}$ stores only the newly spliced CST roots for the $k$ modified files (typically $k \in [1, 6]$) and shares pointers to all untouched files.
- **Snapshot Isolation Guarantee:** When an agent calls `facet_mount`, `facet-mvcc` allocates a transaction `tx_id` pinned to `snapshot_lsn = current_lsn`. Every `facet_expand`, `facet_stage`, and read inside `tx_id` sees a consistent point-in-time codebase frozen at `snapshot_lsn`, completely immune to torn half-writes from concurrent agents.
- **Garbage Collection:** Historical CST snapshots older than `min(active_tx.snapshot_lsn)` are automatically reclaimed once no active transaction references them.

---

## 2. Adapting Cahill's SSI to Codebases

Standard Snapshot Isolation (SI) prevents dirty reads, non-repeatable reads, and write-write lost updates, but **allows Write Skew**. Cahill, Röhm, and Fekete proved that every non-serializable cycle in a Multi-Version Serialization Graph (MVSG) contains a **dangerous structure**—two consecutive **$rw$-antidependency edges** sharing a middle **pivot** transaction:

$$T_1 \xrightarrow{rw} T_2 \xrightarrow{rw} T_3$$

where $T_i \xrightarrow{rw} T_j$ means: *transaction $T_i$ read a version of entity $X$ (or a predicate matching $X$) that was subsequently overwritten by concurrent transaction $T_j$, and $T_i$'s snapshot did not observe $T_j$'s write.*

### 2.1 Non-Blocking `SIREAD` Predicate Locks on Code Entities

Instead of blocking parallel agents with pessimistic file locks (which destroy swarm throughput), `facet-mvcc` attaches lightweight, **non-blocking `SIREAD` tripwire locks** whenever an agent mounts or expands a slice.

`SIREAD` locks operate at **three structural granularities**:

| Lock Granularity | Acquired Automatically When | Protects Against |
| :--- | :--- | :--- |
| **`AnchorLock(anchor_uri, hash)`** | Any `[readonly:boundary]` or `[readonly:policy]` anchor is projected into a slice | Direct contract drift (Agent A reads `recordLedgerEntry`'s signature; Agent B changes its parameters or return type) |
| **`PredicateLock(predicate_expr)`** | Slice depends on a closed/enumerable set: `enum_members(InvoiceStatus)`, `table_columns(billing.invoices)`, `interface_fields(AuthCtx)`, `i18n_prefix(invoice.*)`, `route_table(api_v1)` | **Phantom Reads & Code Write Skew** (Agent A writes an exhaustive `switch` over `InvoiceStatus`; Agent B adds a brand-new member `InvoiceStatus.Disputed` without modifying any existing line A read!) |
| **`ModuleExportLock(module_path)`** | Lock escalation threshold exceeded (>64 fine-grained locks in one package) or wildcard namespace import (`import * as billing`) | Bounds SSI lock memory cleanly, mirroring PostgreSQL page/relation predicate lock escalation |

> **Critical Optimization — Body vs. Contract Writes:**
> If Agent B edits the *internal implementation body* of `recordLedgerEntry` **without** changing its exported signature, type contract, thrown error classes, or `@invariants` annotation, `facet-mvcc` classifies B's write as **`INTERNAL_BODY_ONLY`** rather than **`CONTRACT_MUTATION`**.
> An `AnchorLock` held by Agent A on `[readonly:boundary] recordLedgerEntry` is **only tripped by `CONTRACT_MUTATION` (or deletion)**—preventing false-positive aborts when two agents work on adjacent internal implementations whose shared interface did not change! *(Strict mode `ssi.lock_body_reads = true` is available when a slice explicitly depends on runtime behavior rather than interface contracts.)*

---

## 3. Exact SSI Runtime Algorithm

Each transaction $T$ maintains in `facet-mvcc`:
- `snapshot_lsn: u64` — point-in-time CST version read by $T$
- `commit_lsn: Option<u64>` — assigned atomically upon commit
- `siread_anchors: HashSet<AnchorUri>` — boundary & policy anchors read by $T$
- `siread_predicates: Vec<PredicateExpr>` — structural set predicates read by $T$
- `write_set: HashMap<AnchorUri, WriteKind>` — anchors modified by $T$ (`InternalBody`, `ContractMutation`, `AdditiveAppend`, `Delete`)
- `in_conflicts: HashSet<TxId>` — concurrent transactions $U$ such that $U \xrightarrow{rw} T$
- `out_conflicts: HashSet<TxId>` — concurrent transactions $V$ such that $T \xrightarrow{rw} V$

### 3.1 Conflict Recording & Commit Validation Rules

```text
ON COMMIT(T):
  1. Direct Write-Write Check (First-Committer-Wins at Anchor Granularity):
     For every anchor A in T.write_set:
       If any transaction U committed with U.commit_lsn > T.snapshot_lsn
       AND A in U.write_set (excluding disjoint additive appends to different keys/columns):
         RETURN SSI_CONFLICT(kind=WRITE_WRITE, conflicting_tx=U, anchor=A)

  2. Record Incoming & Outgoing rw-Antidependencies:
     - Outgoing (T --rw--> U):
       For every committed/active concurrent tx U whose write_set (CONTRACT_MUTATION / Delete / PredicateMatch)
       intersects T.siread_anchors or T.siread_predicates (and U was not visible at T.snapshot_lsn):
         add U to T.out_conflicts; add T to U.in_conflicts

     - Incoming (U --rw--> T):
       For every active or recently-committed concurrent tx U (U.commit_lsn > T.snapshot_lsn or U active)
       whose siread_anchors or siread_predicates are matched by T.write_set:
         add U to T.in_conflicts; add T to U.out_conflicts

  3. Dangerous Structure Detection (Cahill Pivot Rule):
     - Case A (T is the pivot: U --rw--> T --rw--> V):
       If !T.in_conflicts.is_empty() && !T.out_conflicts.is_empty():
         If any U in T.in_conflicts is ALREADY committed (or committing ahead):
           RETURN SSI_CONFLICT(kind=DANGEROUS_STRUCTURE, pivot=T, in_tx=U, out_tx=V)

     - Case B (T completes a dangerous structure where a committed neighbor U is the pivot):
       For every U in T.in_conflicts:
         If U is committed && !U.in_conflicts.is_empty():
           // W --rw--> U --rw--> T exists and U already committed!
           RETURN SSI_CONFLICT(kind=DANGEROUS_STRUCTURE, pivot=U, in_tx=W, out_tx=T)
       For every V in T.out_conflicts:
         If V is committed && !V.out_conflicts.is_empty():
           // T --rw--> V --rw--> W exists and V already committed!
           RETURN SSI_CONFLICT(kind=DANGEROUS_STRUCTURE, pivot=V, in_tx=T, out_tx=W)

  4. Commit & Push Invalidation:
     - Acquire brief repository commit latch.
     - Re-run lossless CST putback onto HEAD snapshot (guaranteed conflict-free for disjoint anchors!).
     - Flush patched files atomically, advance repo_lsn, persist commit metadata.
     - Push MCP `notifications/resources/updated` to every active tx U in T.in_conflicts
       so peer agents learn IMMEDIATELY—before wasting more LLM turns!
```

> **Proactive Early Warning (The Agent-Native Advantage over Databases):**
> A normal database waits until $T_2$ tries to commit to tell it about an $rw$-conflict. Because LLM turns cost seconds and dollars, Facet emits an **asynchronous MCP push notification** the millisecond $T_1$ commits a contract mutation affecting $T_2$'s `SIREAD` boundary—allowing $T_2$'s harness to pause and call `facet_rebase` *mid-task* instead of finishing 15 doomed turns on a stale contract!

---

## 4. Worked Multi-Agent Scenarios

### Scenario 1: Two Agents Edit the Same 1,400-Line `routes.ts` Simultaneously (Zero Conflict!)
- **Agent A** mounts `POST /v1/invoices` (`routes.ts#postInvoice`).
- **Agent B** mounts `GET /v1/invoices/:id` (`routes.ts#getInvoice`).
- Both agents edit their handlers and add new imports in `routes.ts`.
- **Agent A** commits at `lsn=4822`.
- **Agent B** commits at `lsn=4823`:
  - `write_set(A) ∩ write_set(B) = ∅` (disjoint CST anchors!).
  - Neither agent's `SIREAD` boundary was mutated.
  - `facet-lens` splices B's edited `getInvoice` green subtree onto `lsn=4822`'s CST of `routes.ts` and reconciles imports cleanly.
  - **Result:** Both commit cleanly with **zero merge conflict and zero wasted turns**.

### Scenario 2: Semantic Write-Skew Caught Across Separate Files (`ParallACT` Killer)

```mermaid
sequenceDiagram
    participant A as Agent A (tx_A, lsn=100)
    participant Coord as facet-mvcc (SSI)
    participant B as Agent B (tx_B, lsn=100)

    Note over A,B: Both mount at lsn=100. Enum InvoiceStatus = {draft, paid}
    A->>Coord: mount(status.ts#InvoiceStatus) [writable] + SIREAD(switch_sites(InvoiceStatus))
    B->>Coord: mount(report.ts#formatStatus) [writable] + SIREAD(enum_members(InvoiceStatus))
    A->>A: Adds `disputed` to InvoiceStatus enum
    B->>B: Writes exhaustive switch(status) handling only {draft, paid}
    A->>Coord: facet_commit(tx_A)
    Coord-->>A: COMMITTED (lsn=101)
    Note over Coord: Records rw-edge: tx_B --rw--> tx_A (predicate enum_members violated!)
    Coord-->>B: MCP push: notifications/resources/updated (stale predicate: enum_members(InvoiceStatus))
    B->>Coord: facet_commit(tx_B) (if B ignored push)
    Coord-->>B: SSI_CONFLICT (ConflictWitness: InvoiceStatus gained 'disputed' in tx_A)
    B->>Coord: facet_rebase(tx_B)
    Coord-->>B: Updated boundary stub showing 'disputed' (preserves B's edits!)
    B->>B: Adds `case 'disputed':` branch
    B->>Coord: facet_commit(tx_B)
    Coord-->>B: COMMITTED (lsn=102)
```

Notice that Git would have merged `status.ts` and `report.ts` with **zero conflict markers**, shipping a broken build. Facet catches the cross-file write skew deterministically and hands Agent B the exact 3-line diff needed to resolve it!

---

## 5. Structured Conflict Witness & Partial Slice Rebase (`facet_rebase`)

When `SSI_CONFLICT` occurs, Facet never returns a generic *"rebase failed"* error. It emits a typed **`ConflictWitness`**:

```json
{
  "status": "SSI_CONFLICT",
  "tx_id": "tx_B",
  "conflict_kind": "PREDICATE_WRITE_SKEW",
  "conflicting_tx": "tx_A",
  "conflicting_lsn": 101,
  "violated_predicates": [
    {
      "predicate": "enum_members(ts:packages/billing/src/status.ts#InvoiceStatus)",
      "added_members": ["disputed"],
      "removed_members": []
    }
  ],
  "affected_anchors": [
    {
      "id": "b2",
      "anchor": "ts:packages/billing/src/status.ts#InvoiceStatus",
      "previous_hash": "19aa02cc4100",
      "current_hash": "88f10be442d9",
      "signature_diff": "- export type InvoiceStatus = 'draft' | 'paid';\n+ export type InvoiceStatus = 'draft' | 'paid' | 'disputed';"
    }
  ],
  "recommended_action": "Call facet_rebase(tx_id='tx_B') to refresh invalidated boundary anchors while preserving your staged edits on [b1]."
}
```

### How `facet_rebase(tx_id)` Works
1. Advances `tx_id.snapshot_lsn` to `current_lsn`.
2. **Preserves** all staged edits in `tx_id` on anchors that had **no** direct write-write collision.
3. **Refreshes** only the invalidated `[readonly:boundary]` anchors and predicates in the Virtual Slice to their `current_lsn` versions (marking them `@stale(signature_changed)` $\to$ refreshed).
4. If a direct write-write collision occurred on one writable anchor `a5`, returns a focused 2-way CST diff of *only* `a5` (peer's committed version vs. agent's staged version) instead of aborting the entire 6-anchor slice!

---

## 6. Distributed Swarm Coordination (`facet-coord`)

For cloud agent fleets running across separate containers or microVMs:
- `facet-coord` stores the authoritative `repo_lsn`, `transactions`, `siread_locks`, `rw_edges`, and `committed_patches` tables in **PostgreSQL** (`SERIALIZABLE` metadata transactions).
- Each active agent transaction holds a **TTL Lease** (default 15 minutes, auto-renewed via heartbeat on every tool call). If a cloud worker crashes, its lease expires automatically and `facet-coord` reaps its `SIREAD` locks so crashed agents never stall the swarm.
- Commits carry **monotonic fencing tokens** so a partitioned/zombie worker can never flush a stale patch after lease expiration.
- Boundary invalidation events fan out via PostgreSQL `LISTEN/NOTIFY` $\to$ `facet-coord` SSE/gRPC streams $\to$ each sandbox's local `facetd` $\to$ MCP `notifications/resources/updated`.
