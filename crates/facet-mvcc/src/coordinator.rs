use facet_core::{
    AccessMode, AnchorPatch, AnchorScheme, AnchorUri, ConflictWitness, FacetError, FileOp,
    NewBlockSpec, OutcomeStatus, PhysicalChangeKind, PredicateDiff, PredicateExpr, SliceMode,
    SliceReason, StageResponse, StructuralHash,
};
use facet_cst::jsonc::putback_json_keys;
use facet_cst::literals::LiteralSyntax;
use facet_cst::splice::{
    apply_disjoint_splices, extract_dedented_block, reindent_block, SpanReplacement,
};
use facet_graph::{
    plan_outline_from_seeds, plan_slice_from_seeds, resolve_intent_seeds, resolve_request_seeds,
    FileDelta, IntentResolution, PolyglotGraph, SlicePlan, SliceRequest,
};
use facet_lens::{
    apply_file_ops, compute_diff_summary, compute_unified_diff, project_slice, putback_edits,
    ProjectedSlice, PutbackOutput, UndoRecord,
};
use facet_policy::{AuditEventKind, AuditLedger, MutatedAnchorAudit, PolicyEngine};
use redb::{Database, ReadableTable, TableDefinition};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::ssi::{CommitCandidate, CommittedWriteSummary, SsiTable, WriteKind};

const META_TABLE: TableDefinition<&str, &str> = TableDefinition::new("facet_meta");
/// Undo records by transaction id, and audit entries by sequence number: JSON, zstd-compressed.
/// Undo records carry whole file texts, which compress about four times.
const UNDO_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("facet_undo_zstd");
const AUDIT_TABLE: TableDefinition<u64, &[u8]> = TableDefinition::new("facet_audit_zstd");
/// The uncompressed tables earlier versions wrote. They are not read: opening a store drops them.
const DROPPED_TABLES: [&str; 2] = ["facet_undo", "facet_audit"];
const STATE_ZSTD_LEVEL: i32 = 3;

/// `value` as JSON, compressed for the state store.
fn compress_record<T: Serialize>(value: &T) -> Result<Vec<u8>, String> {
    let json = serde_json::to_vec(value).map_err(|e| e.to_string())?;
    zstd::bulk::compress(&json, STATE_ZSTD_LEVEL).map_err(|e| e.to_string())
}

/// A record [`compress_record`] wrote, or `None` when the bytes are not one.
fn decompress_record<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Option<T> {
    let json = zstd::stream::decode_all(bytes).ok()?;
    serde_json::from_slice(&json).ok()
}

/// Real-time coordinator event streamed to `facet-ui` SSE and `facet-mcp` subscriptions.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CoordinatorEvent {
    pub seq: u64,
    pub timestamp_ms: u64,
    pub kind: EventKind,
    pub tx_id: String,
    pub lsn: u64,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflict_witness: Option<ConflictWitness>,
    /// The agent the event belongs to, where there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    /// The files the event is about: those a mounted slice draws from, those a stage or a
    /// commit changes, those a person edited.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<String>,
    /// For a mount, how much of those files the slice is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<SliceTokens>,
    /// For a check that started or ended: which one, and how it ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<CheckEvent>,
}

/// The size of a mounted slice next to the size of what it stands for, in estimated tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SliceTokens {
    /// Every file the slice draws from, whole.
    pub whole_files: usize,
    /// The text of the slice.
    pub slice: usize,
    /// The whole response that carried the slice, once the server that sent it has said so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum EventKind {
    TxMounted,
    TxStaged,
    TxCommitted,
    TxRebased,
    TxUndone,
    TxAborted,
    BoundaryInvalidated,
    SsiConflict,
    PolicyBlocked,
    ExternalHumanEdit,
    PersistenceFailed,
    /// A check of a staged result (the compiler, or tests) began.
    CheckStarted,
    /// That check ended: the event says how.
    CheckFinished,
}

/// A check that runs on the staged result of a transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckKind {
    Compiler,
    Tests,
}

/// How a check ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckOutcome {
    Passed,
    Failed,
    /// It did not run to a verdict: nothing it covers was staged, it could not start, or it
    /// was stopped.
    NotRun,
}

/// Which check an event is about and, once it has ended, how.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckEvent {
    pub kind: CheckKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<CheckOutcome>,
}

/// Active MVCC slice transaction held in memory by [`MvccCoordinator`].
#[derive(Debug, Clone)]
pub struct ActiveTransaction {
    pub tx_id: String,
    pub agent_id: String,
    pub agent_role: Option<String>,
    pub snapshot_lsn: u64,
    pub slice_plan: SlicePlan,
    pub projected: ProjectedSlice,
    pub siread_anchors: HashSet<AnchorUri>,
    pub siread_predicates: HashSet<PredicateExpr>,
    pub staged_patches: Vec<AnchorPatch>,
    pub staged_new_blocks: Vec<NewBlockSpec>,
    pub staged_file_ops: Vec<FileOp>,
    pub staged_output: Option<PutbackOutput>,
    pub stale_boundaries: Vec<AnchorUri>,
    pub stage_generation: u64,
    /// Set when the current staged output failed a pre-commit verification gate.
    pub commit_block: Option<CommitBlock>,
    pub last_activity: Instant,
}

/// Verification gate recorded when a transaction's staged output failed a pre-commit check
/// (contract expansion, compiler check, or scoped tests). [`MvccCoordinator::commit`] refuses
/// the transaction until a later stage replaces that output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitBlock {
    pub status: OutcomeStatus,
    pub reason: String,
}

/// Lightweight serializable summary of an active transaction (for `facet locks` & `facet ui`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TxSnapshotInfo {
    pub tx_id: String,
    pub slice_id: String,
    pub agent_id: String,
    pub target: String,
    pub snapshot_lsn: u64,
    pub writable_anchors: Vec<String>,
    pub siread_anchors: Vec<String>,
    pub siread_predicates: Vec<String>,
    pub stale_boundaries: Vec<String>,
    pub has_staged_edits: bool,
}

/// Result of calling [`MvccCoordinator::rebase`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RebaseResult {
    pub tx_id: String,
    pub old_lsn: u64,
    pub new_lsn: u64,
    pub preserved_staged_patches: usize,
    /// Set when the staged edits could not be replayed onto `HEAD` and were discarded; holds
    /// the reason. The caller should review the refreshed slice and stage them again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dropped_staged_edits: Option<String>,
    pub refreshed_anchors: Vec<String>,
    pub updated_slice_document: String,
}

/// Result of calling [`MvccCoordinator::undo`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UndoResult {
    pub undone_tx_id: String,
    pub new_lsn: u64,
    pub reverted_files: Vec<String>,
    pub removed_synthesized_files: Vec<String>,
}

/// Summary returned by [`MvccCoordinator::ingest_external_file_changes`] when a human
/// or external tool saves files on disk while agents hold active MVCC snapshots.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExternalEditReport {
    pub old_lsn: u64,
    pub new_lsn: u64,
    pub changed_files: Vec<String>,
    pub impacted_txs: Vec<String>,
}

/// AST-level Multiversion Concurrency Control & Cahill SSI Transaction Coordinator.
pub struct MvccCoordinator {
    repo_root: Option<PathBuf>,
    policy: PolicyEngine,
    current_lsn: u64,
    snapshots: BTreeMap<u64, Arc<PolyglotGraph>>,
    active: BTreeMap<String, ActiveTransaction>,
    ssi: SsiTable,
    undo_records: BTreeMap<String, UndoRecord>,
    audit: AuditLedger,
    /// How many of `audit`'s entries are in the state store. The rest are written with the next
    /// commit, undo or external edit, so the stored ledger is always a whole chain.
    audit_persisted: usize,
    events: Vec<CoordinatorEvent>,
    db: Option<Database>,
}

impl MvccCoordinator {
    /// Creates an in-memory coordinator (ideal for tests, `facet demo swarm`, and benchmarks).
    #[must_use]
    pub fn in_memory(initial_graph: PolyglotGraph, policy: PolicyEngine) -> Self {
        let mut ssi = SsiTable::new(policy.config().ssi.lock_body_reads);
        ssi.snapshot_isolation_only = !policy.config().ssi.enabled;
        let mut snapshots = BTreeMap::new();
        snapshots.insert(1, Arc::new(initial_graph));
        Self {
            repo_root: None,
            policy,
            current_lsn: 1,
            snapshots,
            active: BTreeMap::new(),
            ssi,
            undo_records: BTreeMap::new(),
            audit: AuditLedger::new(),
            audit_persisted: 0,
            events: Vec::new(),
            db: None,
        }
    }

    /// Releases the `.facet/state.redb` handle immediately so an incoming daemon can open the
    /// state store cleanly before this process finishes unwinding watchers or background tasks.
    pub fn close_state_store(&mut self) {
        self.db = None;
    }

    /// Creates a disk-backed coordinator persisting undo history & audit ledger in `.facet/state.redb`.
    pub fn open_repo(repo_root: PathBuf, policy: PolicyEngine) -> Result<Self, FacetError> {
        let (initial_graph, _cache_stats) =
            facet_graph::index_directory_cached(&repo_root, &policy, true)?;
        let facet_dir = repo_root.join(".facet");
        let _ = std::fs::create_dir_all(&facet_dir);
        let db_path = facet_dir.join("state.redb");

        let db = {
            let mut attempt = 0u32;
            loop {
                match Database::create(&db_path) {
                    Ok(db) => break db,
                    Err(redb::DatabaseError::DatabaseAlreadyOpen) if attempt < 20 => {
                        attempt += 1;
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    Err(e) => {
                        return Err(FacetError::Internal(format!(
                            "failed to open redb state store: {e}"
                        )));
                    }
                }
            }
        };

        let mut coord = Self::in_memory(initial_graph, policy);
        coord.repo_root = Some(repo_root);

        // The uncompressed tables of earlier versions are dropped, not read: their space is
        // reused for new records. A store that cannot be written to keeps them, unread.
        if let Ok(wtx) = db.begin_write() {
            let mut dropped = false;
            for name in DROPPED_TABLES {
                let legacy: TableDefinition<&str, &[u8]> = TableDefinition::new(name);
                dropped |= wtx.delete_table(legacy).unwrap_or(false);
            }
            if dropped {
                let _ = wtx.commit();
            } else {
                let _ = wtx.abort();
            }
        }

        // Load previously persisted LSN, undo records, and audit entries if present.
        if let Ok(read_tx) = db.begin_read() {
            if let Ok(meta) = read_tx.open_table(META_TABLE) {
                if let Ok(Some(lsn_val)) = meta.get("current_lsn") {
                    if let Ok(parsed) = lsn_val.value().parse::<u64>() {
                        if parsed > 1 {
                            let head = coord.snapshots.remove(&1).expect("initial graph");
                            coord.current_lsn = parsed;
                            coord.snapshots.insert(parsed, head);
                        }
                    }
                }
            }
            if let Ok(undos) = read_tx.open_table(UNDO_TABLE) {
                if let Ok(iter) = undos.iter() {
                    for entry in iter.flatten() {
                        if let Some(rec) = decompress_record::<UndoRecord>(entry.1.value()) {
                            coord.undo_records.insert(rec.tx_id.clone(), rec);
                        }
                    }
                }
            }
            if let Ok(audits) = read_tx.open_table(AUDIT_TABLE) {
                if let Ok(iter) = audits.iter() {
                    let mut loaded = Vec::new();
                    for entry in iter.flatten() {
                        if let Some(ae) = decompress_record(entry.1.value()) {
                            loaded.push(ae);
                        }
                    }
                    if !loaded.is_empty() {
                        coord.audit_persisted = loaded.len();
                        coord.audit = AuditLedger::from_entries(loaded);
                    }
                }
            }
        }

        coord.db = Some(db);
        Ok(coord)
    }

    #[must_use]
    pub const fn current_lsn(&self) -> u64 {
        self.current_lsn
    }

    #[must_use]
    pub fn head_graph(&self) -> &PolyglotGraph {
        self.snapshots
            .get(&self.current_lsn)
            .expect("head snapshot always exists")
    }

    #[must_use]
    pub fn head_graph_arc(&self) -> Arc<PolyglotGraph> {
        Arc::clone(
            self.snapshots
                .get(&self.current_lsn)
                .expect("head snapshot always exists"),
        )
    }

    fn take_or_clone_head(&mut self, committing_tx: Option<&str>) -> PolyglotGraph {
        let current_lsn = self.current_lsn;
        let pinned_by_peer = self
            .active
            .values()
            .any(|tx| tx.snapshot_lsn == current_lsn && Some(tx.tx_id.as_str()) != committing_tx);
        if pinned_by_peer {
            let head = self
                .snapshots
                .get(&current_lsn)
                .expect("head snapshot always exists");
            (**head).clone()
        } else {
            let arc = self
                .snapshots
                .remove(&current_lsn)
                .expect("head snapshot always exists");
            Arc::try_unwrap(arc).unwrap_or_else(|a| (*a).clone())
        }
    }

    #[must_use]
    pub fn policy(&self) -> &PolicyEngine {
        &self.policy
    }

    #[must_use]
    pub fn ssi_table(&self) -> &SsiTable {
        &self.ssi
    }

    #[must_use]
    pub fn audit_ledger(&self) -> &AuditLedger {
        &self.audit
    }

    #[must_use]
    pub fn events(&self) -> &[CoordinatorEvent] {
        &self.events
    }

    /// Records that a check of what `tx_id` has staged started (`outcome` is `None`) or how it
    /// ended. Checks run outside the coordinator, which would otherwise never show them.
    pub fn note_check(&mut self, tx_id: &str, kind: CheckKind, outcome: Option<CheckOutcome>) {
        let Some(tx) = self.active.get(tx_id) else {
            return;
        };
        let agent = tx.agent_id.clone();
        let lsn = tx.snapshot_lsn;
        // What is checked is what the transaction changes, or what it reads when it changes
        // nothing.
        let mut files: Vec<String> = match &tx.staged_output {
            Some(staged) => staged.file_changes.keys().cloned().collect(),
            None => {
                let entries = tx.slice_plan.entries.iter();
                entries
                    .map(|entry| entry.anchor.path().to_owned())
                    .collect()
            }
        };
        files.sort();
        files.dedup();
        let what = match kind {
            CheckKind::Compiler => "compiler check",
            CheckKind::Tests => "tests",
        };
        let (event_kind, summary) = match outcome {
            None => (
                EventKind::CheckStarted,
                format!("Agent `{agent}` started the {what}"),
            ),
            Some(outcome) => (
                EventKind::CheckFinished,
                format!("The {what} of agent `{agent}` ended: {outcome:?}"),
            ),
        };
        let event = self.push_event(event_kind, tx_id, lsn, summary, None);
        event.agent_id = Some(agent);
        event.files = files;
        event.check = Some(CheckEvent { kind, outcome });
    }

    /// Records how large the response was that carried the slice of `tx_id` to its agent, so
    /// that what a mount saved can be counted against what was really sent.
    pub fn note_response_tokens(&mut self, tx_id: &str, response: usize) {
        let mut mounts = self.events.iter_mut().rev();
        let mount = mounts.find(|event| event.kind == EventKind::TxMounted && event.tx_id == tx_id);
        if let Some(tokens) = mount.and_then(|event| event.tokens.as_mut()) {
            tokens.response = Some(response);
        }
    }

    #[must_use]
    pub fn undo_records(&self) -> &BTreeMap<String, UndoRecord> {
        &self.undo_records
    }

    #[must_use]
    pub fn active_transactions(&self) -> Vec<TxSnapshotInfo> {
        self.active
            .values()
            .map(|tx| TxSnapshotInfo {
                tx_id: tx.tx_id.clone(),
                slice_id: tx.projected.document.header.slice_id.clone(),
                agent_id: tx.agent_id.clone(),
                target: tx.slice_plan.target.clone(),
                snapshot_lsn: tx.snapshot_lsn,
                writable_anchors: tx
                    .projected
                    .manifest
                    .values()
                    .filter(|m| m.access_mode.is_writable())
                    .map(|m| m.anchor.to_string())
                    .collect(),
                siread_anchors: tx.siread_anchors.iter().map(ToString::to_string).collect(),
                siread_predicates: tx
                    .siread_predicates
                    .iter()
                    .map(ToString::to_string)
                    .collect(),
                stale_boundaries: tx
                    .stale_boundaries
                    .iter()
                    .map(ToString::to_string)
                    .collect(),
                has_staged_edits: tx.staged_output.is_some(),
            })
            .collect()
    }

    #[must_use]
    pub fn get_transaction(&self, tx_id: &str) -> Option<&ActiveTransaction> {
        self.active.get(tx_id)
    }

    /// Mounts a new task-scoped Virtual Slice inside an isolated MVCC snapshot transaction
    /// and acquires non-blocking `SIREAD` boundary & wildcard predicate locks.
    pub fn mount(
        &mut self,
        req: &SliceRequest,
        agent_id: impl Into<String>,
        mode: SliceMode,
    ) -> Result<&ActiveTransaction, FacetError> {
        let seeds = resolve_request_seeds(self.head_graph(), req);
        let plan = self.plan_for(req, seeds, mode);
        self.mount_with_plan(req, plan, agent_id, mode)
    }

    /// Plans the slice `mode` asks for, starting from `seeds`: an outline of signatures, or
    /// the slice itself.
    fn plan_for(&self, req: &SliceRequest, seeds: Vec<AnchorUri>, mode: SliceMode) -> SlicePlan {
        if mode == SliceMode::Outline {
            plan_outline_from_seeds(self.head_graph(), &self.policy, req, seeds)
        } else {
            plan_slice_from_seeds(self.head_graph(), &self.policy, req, seeds)
        }
    }

    /// Mounts a new Virtual Slice starting from explicit pre-resolved seed anchors
    /// (used for multi-seed mounts and `git diff` PR review slices).
    pub fn mount_with_seeds(
        &mut self,
        req: &SliceRequest,
        seeds: Vec<AnchorUri>,
        agent_id: impl Into<String>,
        mode: SliceMode,
    ) -> Result<&ActiveTransaction, FacetError> {
        let plan = self.plan_for(req, seeds, mode);
        self.mount_with_plan(req, plan, agent_id, mode)
    }

    /// Resolves a natural-language task intent phrase via BM25 + Graph-Proximity into the top
    /// `max_seeds` connected seed anchors and mounts their unified Virtual Slice in one step.
    pub fn mount_with_intent(
        &mut self,
        req: &SliceRequest,
        intent_query: &str,
        max_seeds: usize,
        agent_id: impl Into<String>,
        mode: SliceMode,
    ) -> Result<(&ActiveTransaction, IntentResolution), FacetError> {
        let resolution = resolve_intent_seeds(self.head_graph(), intent_query, max_seeds);
        let seeds = resolution.seed_anchors();
        let plan = self.plan_for(req, seeds, mode);
        let tx = self.mount_with_plan(req, plan, agent_id, mode)?;
        Ok((tx, resolution))
    }

    /// Starts an empty MVCC transaction for whole-file operations (`facet_edit`) that do not
    /// require projecting a slice first.
    pub fn begin_transaction(
        &mut self,
        agent_id: impl Into<String>,
        agent_role: Option<String>,
    ) -> Result<String, FacetError> {
        let req = SliceRequest {
            target: "edit".to_owned(),
            agent_role,
            ..SliceRequest::default()
        };
        let plan = SlicePlan {
            target: "edit".to_owned(),
            entries: Vec::new(),
            predicates: Vec::new(),
            omitted_frontier: Vec::new(),
            unresolved_refs: Vec::new(),
            unresolved_unchecked: Vec::new(),
            tokens_used: 0,
            token_budget: 0,
            physical_files_touched: 0,
            physical_lines_total: 0,
            physical_tokens_total: 0,
        };
        let tx = self.mount_with_plan(&req, plan, agent_id, SliceMode::Interactive)?;
        Ok(tx.tx_id.clone())
    }

    fn mount_with_plan(
        &mut self,
        req: &SliceRequest,
        plan: SlicePlan,
        agent_id: impl Into<String>,
        mode: SliceMode,
    ) -> Result<&ActiveTransaction, FacetError> {
        let agent_id = agent_id.into();
        let snapshot_lsn = self.current_lsn;
        let graph = self.head_graph();
        let tx_id = format!("tx_{}", ulid::Ulid::new());
        let projected = project_slice(graph, &plan, &tx_id, snapshot_lsn, mode);

        let mut siread_anchors = HashSet::new();
        for meta in projected.manifest.values() {
            if meta.access_mode.acquires_siread() {
                siread_anchors.insert(meta.anchor.clone());
            }
        }
        // Also lock referenced enums/tables even when read alongside writable symbols.
        let siread_predicates: HashSet<PredicateExpr> = plan.predicates.iter().cloned().collect();

        let tx = ActiveTransaction {
            tx_id: tx_id.clone(),
            agent_id: agent_id.clone(),
            agent_role: req.agent_role.clone(),
            snapshot_lsn,
            slice_plan: plan,
            projected,
            siread_anchors,
            siread_predicates,
            staged_patches: Vec::new(),
            staged_new_blocks: Vec::new(),
            staged_file_ops: Vec::new(),
            staged_output: None,
            stale_boundaries: Vec::new(),
            stage_generation: 0,
            commit_block: None,
            last_activity: Instant::now(),
        };

        self.audit.append(
            AuditEventKind::TxMounted,
            &tx_id,
            &agent_id,
            req.agent_role.as_deref().unwrap_or("default_worker"),
            snapshot_lsn,
            None,
            vec![],
            Some(format!("target={}", req.target)),
        );
        let mut files: Vec<String> = tx
            .slice_plan
            .entries
            .iter()
            .map(|entry| entry.anchor.path().to_owned())
            .collect();
        files.sort();
        files.dedup();
        let tokens = SliceTokens {
            whole_files: tx.slice_plan.physical_tokens_total,
            slice: tx.projected.document.header.tokens_used,
            response: None,
        };
        let event = self.push_event(
            EventKind::TxMounted,
            &tx_id,
            snapshot_lsn,
            format!("Agent `{agent_id}` mounted slice `{}`", req.target),
            None,
        );
        event.agent_id = Some(tx.agent_id.clone());
        event.files = files;
        event.tokens = Some(tokens);
        self.active.insert(tx_id.clone(), tx);
        Ok(self.active.get(&tx_id).expect("just inserted"))
    }

    /// Expands an open transaction with additional anchors (e.g., broken callers or omitted frontier).
    pub fn expand(
        &mut self,
        tx_id: &str,
        additional_anchors: &[AnchorUri],
    ) -> Result<&ActiveTransaction, FacetError> {
        let tx = self
            .active
            .get(tx_id)
            .ok_or_else(|| FacetError::UnknownTransaction(tx_id.to_owned()))?;
        let snapshot_lsn = tx.snapshot_lsn;
        let role = tx.agent_role.clone();
        let mut plan = tx.slice_plan.clone();
        let graph = self
            .snapshots
            .get(&snapshot_lsn)
            .expect("pinned snapshot exists");

        for anchor in additional_anchors {
            if plan.entries.iter().any(|e| &e.anchor == anchor) {
                continue;
            }
            let Some(node) = graph.nodes.get(anchor) else {
                continue;
            };
            let eval = self
                .policy
                .evaluate_anchor(anchor, role.as_deref(), AccessMode::Writable);
            if !eval.access_mode.is_visible() {
                continue;
            }
            let next_id = format!("a{}", plan.entries.len() + 1);
            plan.tokens_used += node.token_cost_full;
            plan.entries.push(facet_graph::SlicePlanEntry {
                id: next_id,
                anchor: anchor.clone(),
                access_mode: eval.access_mode,
                reason: SliceReason::ExpandedDiagnostic,
                use_stub: false,
                token_cost: node.token_cost_full,
            });
        }

        let projected = project_slice(
            graph,
            &plan,
            tx_id,
            snapshot_lsn,
            tx.projected.document.header.mode,
        );

        let tx_mut = self.active.get_mut(tx_id).expect("exists");
        for meta in projected.manifest.values() {
            if meta.access_mode.acquires_siread() {
                tx_mut.siread_anchors.insert(meta.anchor.clone());
            }
        }
        tx_mut.slice_plan = plan;
        tx_mut.projected = projected;
        tx_mut.last_activity = Instant::now();
        Ok(self.active.get(tx_id).expect("exists"))
    }

    /// Stages anchor edits into `tx_id`'s isolated MVCC overlay (zero disk writes unless
    /// `auto_commit` is `true` and all gates pass).
    pub fn stage(
        &mut self,
        tx_id: &str,
        patches: Vec<AnchorPatch>,
        new_blocks: Vec<NewBlockSpec>,
        auto_commit: bool,
    ) -> StageResponse {
        self.stage_with_file_ops(tx_id, patches, new_blocks, Vec::new(), auto_commit)
    }

    /// Stages anchor edits and/or whole-file operations into `tx_id`'s isolated MVCC overlay
    /// (zero disk writes unless `auto_commit` is `true` and all gates pass).
    ///
    /// Staging is cumulative: the edits in this call are applied on top of everything the
    /// transaction already holds, and a later patch on an anchor edits the body an earlier one
    /// produced. An exact repeat of the edits staged last is treated as a retry and applied
    /// once. A call that fails leaves the previously staged edits untouched. Use
    /// [`Self::reset_staged`] to start over.
    pub fn stage_with_file_ops(
        &mut self,
        tx_id: &str,
        patches: Vec<AnchorPatch>,
        new_blocks: Vec<NewBlockSpec>,
        file_ops: Vec<FileOp>,
        auto_commit: bool,
    ) -> StageResponse {
        if let Some(tx_mut) = self.active.get_mut(tx_id) {
            tx_mut.last_activity = Instant::now();
        }
        let Some(tx) = self.active.get(tx_id).cloned() else {
            return error_stage_response(
                tx_id,
                OutcomeStatus::AnchorCorrupted,
                format!("unknown transaction `{tx_id}`"),
            );
        };
        let Some(snapshot_graph) = self.snapshots.get(&tx.snapshot_lsn).cloned() else {
            return error_stage_response(
                tx_id,
                OutcomeStatus::AnchorCorrupted,
                "snapshot missing".to_owned(),
            );
        };

        let patches = appended(&tx.staged_patches, patches);
        let new_blocks = appended(&tx.staged_new_blocks, new_blocks);
        let file_ops = appended(&tx.staged_file_ops, file_ops);

        let output = match putback_edits(
            &snapshot_graph,
            &tx.projected,
            &self.policy,
            tx.agent_role.as_deref(),
            &patches,
            &new_blocks,
        ) {
            Ok(out) => out,
            Err(err) => return self.handle_stage_error(tx_id, &tx, err),
        };

        let output = match apply_file_ops(
            &snapshot_graph,
            &self.policy,
            tx.agent_role.as_deref(),
            output,
            &file_ops,
        ) {
            Ok(out) => out,
            Err(err) => return self.handle_stage_error(tx_id, &tx, err),
        };

        let impacted = output.impacted_files.clone();
        if let Some(tx_mut) = self.active.get_mut(tx_id) {
            tx_mut.staged_patches = patches;
            tx_mut.staged_new_blocks = new_blocks;
            tx_mut.staged_file_ops = file_ops;
            tx_mut.staged_output = Some(output);
            tx_mut.stage_generation = tx_mut.stage_generation.saturating_add(1);
            tx_mut.commit_block = None;
            tx_mut.last_activity = Instant::now();
        }
        let event = self.push_event(
            EventKind::TxStaged,
            tx_id,
            tx.snapshot_lsn,
            format!("Staged {} impacted file(s) in overlay", impacted.len()),
            None,
        );
        event.agent_id = Some(tx.agent_id.clone());
        event.files = impacted.iter().map(|file| file.path.clone()).collect();

        if auto_commit {
            self.commit(tx_id)
        } else {
            StageResponse {
                status: OutcomeStatus::ReadyToCommit,
                tx_id: tx_id.to_owned(),
                commit_lsn: None,
                physical_files_impacted: impacted,
                diagnostics: Vec::new(),
                test_summary: None,
                auto_expanded_anchors: Vec::new(),
                conflict_witness: None,
                message: None,
            }
        }
    }

    fn handle_stage_error(
        &mut self,
        tx_id: &str,
        tx: &ActiveTransaction,
        err: FacetError,
    ) -> StageResponse {
        let status = match &err {
            FacetError::PolicyViolation { .. } => {
                self.audit.append(
                    AuditEventKind::PolicyRejected,
                    tx_id,
                    &tx.agent_id,
                    tx.agent_role.as_deref().unwrap_or("default_worker"),
                    tx.snapshot_lsn,
                    None,
                    vec![],
                    Some(err.to_string()),
                );
                // The file the stopped edit was aimed at: the one that holds the anchor, or
                // the path itself when the edit named a file.
                let aimed_at = match &err {
                    FacetError::PolicyViolation { anchor, .. } => anchor
                        .parse::<AnchorUri>()
                        .ok()
                        .and_then(|uri| {
                            tx.projected
                                .manifest
                                .values()
                                .find(|mounted| mounted.anchor == uri)
                                .map(|mounted| mounted.file_path.clone())
                                .or_else(|| {
                                    self.head_graph()
                                        .nodes
                                        .get(&uri)
                                        .map(|node| node.file_path.clone())
                                })
                        })
                        .or_else(|| {
                            self.head_graph()
                                .files
                                .contains_key(anchor.as_str())
                                .then(|| anchor.clone())
                        }),
                    _ => None,
                };
                let event = self.push_event(
                    EventKind::PolicyBlocked,
                    tx_id,
                    tx.snapshot_lsn,
                    err.to_string(),
                    None,
                );
                event.agent_id = Some(tx.agent_id.clone());
                event.files = aimed_at.into_iter().collect();
                OutcomeStatus::PolicyViolation
            }
            _ => OutcomeStatus::AnchorCorrupted,
        };
        error_stage_response(tx_id, status, err.to_string())
    }

    /// Discards every edit staged in `tx_id` so far, keeping the mounted slice and its locks.
    pub fn reset_staged(&mut self, tx_id: &str) -> Result<(), FacetError> {
        let tx = self
            .active
            .get_mut(tx_id)
            .ok_or_else(|| FacetError::UnknownTransaction(tx_id.to_owned()))?;
        tx.staged_patches.clear();
        tx.staged_new_blocks.clear();
        tx.staged_file_ops.clear();
        tx.staged_output = None;
        tx.commit_block = None;
        tx.stage_generation = tx.stage_generation.saturating_add(1);
        tx.last_activity = Instant::now();
        Ok(())
    }

    /// Records that the output staged at `stage_generation` failed a verification gate, so
    /// [`Self::commit`] refuses `tx_id` until a later stage replaces it. Returns `false` when
    /// the transaction is gone or was re-staged since `stage_generation` was observed.
    pub fn block_commit(
        &mut self,
        tx_id: &str,
        stage_generation: u64,
        status: OutcomeStatus,
        reason: impl Into<String>,
    ) -> bool {
        match self.active.get_mut(tx_id) {
            Some(tx) if tx.stage_generation == stage_generation => {
                tx.commit_block = Some(CommitBlock {
                    status,
                    reason: reason.into(),
                });
                true
            }
            _ => false,
        }
    }

    /// Returns the live unified `git diff` preview for a staged transaction.
    pub fn diff_preview(&self, tx_id: &str) -> Result<String, FacetError> {
        let tx = self
            .active
            .get(tx_id)
            .ok_or_else(|| FacetError::UnknownTransaction(tx_id.to_owned()))?;
        let Some(output) = &tx.staged_output else {
            return Ok(String::new());
        };
        Ok(compute_unified_diff(output))
    }

    /// The staged diff as a write response shows it: files the transaction creates or deletes
    /// are named with their size, not repeated line by line.
    pub fn diff_summary(&self, tx_id: &str) -> Result<String, FacetError> {
        let tx = self
            .active
            .get(tx_id)
            .ok_or_else(|| FacetError::UnknownTransaction(tx_id.to_owned()))?;
        Ok(tx
            .staged_output
            .as_ref()
            .map(compute_diff_summary)
            .unwrap_or_default())
    }

    /// Runs Cahill SSI serializability validation, replays disjoint CST splices onto `HEAD`,
    /// atomically flushes to disk (if repo-backed), advances `current_lsn`, and pushes
    /// boundary-invalidation events to concurrent peers.
    pub fn commit(&mut self, tx_id: &str) -> StageResponse {
        if let Some(tx_mut) = self.active.get_mut(tx_id) {
            tx_mut.last_activity = Instant::now();
        }
        let Some(mut tx) = self.active.get(tx_id).cloned() else {
            return error_stage_response(
                tx_id,
                OutcomeStatus::AnchorCorrupted,
                format!("unknown transaction `{tx_id}`"),
            );
        };
        if let Some(block) = &tx.commit_block {
            return error_stage_response(
                tx_id,
                block.status,
                format!(
                    "Commit blocked: {}. Nothing was written; stage again before committing.",
                    block.reason.trim_end_matches('.')
                ),
            );
        }
        // `tx` is this call's own copy, so its staged output is moved out rather than copied.
        let Some(staged) = tx.staged_output.take() else {
            return StageResponse {
                status: OutcomeStatus::Committed,
                tx_id: tx_id.to_owned(),
                commit_lsn: Some(self.current_lsn),
                physical_files_impacted: Vec::new(),
                diagnostics: Vec::new(),
                test_summary: None,
                auto_expanded_anchors: Vec::new(),
                conflict_witness: None,
                message: Some("No changes staged (strict PutGet no-op).".to_owned()),
            };
        };

        // Build write_set with Body vs. Contract classification.
        let mut write_set: HashMap<AnchorUri, WriteKind> = HashMap::new();
        for (anchor, &is_contract) in &staged.contract_mutated {
            let is_additive = tx
                .projected
                .manifest
                .values()
                .find(|m| &m.anchor == anchor)
                .is_some_and(|m| m.access_mode == AccessMode::WritableAdditive);
            let kind = if is_additive {
                WriteKind::AdditiveAppend
            } else if is_contract {
                WriteKind::ContractMutation
            } else {
                WriteKind::InternalBody
            };
            write_set.insert(anchor.clone(), kind);
        }

        let anchor_ids: HashMap<AnchorUri, String> = tx
            .projected
            .manifest
            .iter()
            .map(|(id, m)| (m.anchor.clone(), id.clone()))
            .collect();

        // Active peer lock sets for incoming rw-antidependency detection, borrowed in place:
        // nothing below changes a peer before the commit is decided.
        let peer_refs: Vec<(&str, u64, &HashSet<AnchorUri>, &HashSet<PredicateExpr>)> = self
            .active
            .values()
            .filter(|p| p.tx_id != tx_id)
            .map(|p| {
                (
                    p.tx_id.as_str(),
                    p.snapshot_lsn,
                    &p.siread_anchors,
                    &p.siread_predicates,
                )
            })
            .collect();
        let has_peers = !peer_refs.is_empty();

        let snapshot_graph = Arc::clone(
            self.snapshots
                .get(&tx.snapshot_lsn)
                .expect("snapshot exists"),
        );
        let head_graph = self.head_graph_arc();

        let cand = CommitCandidate {
            tx_id,
            snapshot_lsn: tx.snapshot_lsn,
            siread_anchors: &tx.siread_anchors,
            siread_predicates: &tx.siread_predicates,
            write_set: &write_set,
            anchor_ids: &anchor_ids,
        };

        let (in_conflicts, out_conflicts) =
            match self
                .ssi
                .validate_commit(&cand, &peer_refs, &snapshot_graph, &head_graph)
            {
                Ok(edges) => edges,
                Err(witness) => {
                    let witness = *witness;
                    self.audit.append(
                        AuditEventKind::SsiConflict,
                        tx_id,
                        &tx.agent_id,
                        tx.agent_role.as_deref().unwrap_or("default_worker"),
                        tx.snapshot_lsn,
                        None,
                        vec![],
                        Some(format!(
                            "{:?} vs {}",
                            witness.conflict_kind, witness.conflicting_tx
                        )),
                    );
                    // The files the conflict is in: those the peer changed under this
                    // transaction, or else those it was about to write.
                    let mut files: Vec<String> = witness
                        .affected_anchors
                        .iter()
                        .map(|affected| affected.anchor.path().to_owned())
                        .collect();
                    if files.is_empty() {
                        files = staged.file_changes.keys().cloned().collect();
                    }
                    files.sort();
                    files.dedup();
                    let event = self.push_event(
                        EventKind::SsiConflict,
                        tx_id,
                        self.current_lsn,
                        format!(
                            "SSI {:?} vs `{}` — rebase required",
                            witness.conflict_kind, witness.conflicting_tx
                        ),
                        Some(witness.clone()),
                    );
                    event.agent_id = Some(tx.agent_id.clone());
                    event.files = files;
                    return StageResponse {
                        status: OutcomeStatus::SsiConflict,
                        tx_id: tx_id.to_owned(),
                        commit_lsn: None,
                        physical_files_impacted: Vec::new(),
                        diagnostics: Vec::new(),
                        test_summary: None,
                        auto_expanded_anchors: Vec::new(),
                        conflict_witness: Some(witness),
                        message: Some(
                            "Cahill SSI prevented semantic conflict; no files modified.".to_owned(),
                        ),
                    };
                }
            };

        // Re-project and replay patches onto HEAD if concurrent disjoint commits advanced HEAD
        // (guarantees two agents editing disjoint functions in the SAME routes.ts merge with ZERO conflict!).
        let final_output = if tx.snapshot_lsn == self.current_lsn {
            staged
        } else {
            let head_projected = project_slice(
                &head_graph,
                &tx.slice_plan,
                tx_id,
                self.current_lsn,
                tx.projected.document.header.mode,
            );
            // Strip stale optional hashes since SSI already validated disjointness on HEAD.
            let rebased_patches: Vec<AnchorPatch> = tx
                .staged_patches
                .iter()
                .cloned()
                .map(|mut p| {
                    p.expected_hash = None;
                    p
                })
                .collect();
            match putback_edits(
                &head_graph,
                &head_projected,
                &self.policy,
                tx.agent_role.as_deref(),
                &rebased_patches,
                &tx.staged_new_blocks,
            )
            .and_then(|out| {
                apply_file_ops(
                    &head_graph,
                    &self.policy,
                    tx.agent_role.as_deref(),
                    out,
                    &tx.staged_file_ops,
                )
            }) {
                Ok(out) => out,
                Err(e) => {
                    return error_stage_response(
                        tx_id,
                        OutcomeStatus::SsiConflict,
                        format!("HEAD CST merge failed: {e}"),
                    );
                }
            }
        };

        // Atomic physical flush (when backed by a real repository on disk).
        let journal = match &self.repo_root {
            Some(repo_root) => {
                match flush_changes_atomically(repo_root, &self.policy, &final_output) {
                    Ok(journal) => Some(journal),
                    Err(e) => {
                        let status = if matches!(e, FacetError::PolicyViolation { .. }) {
                            OutcomeStatus::PolicyViolation
                        } else {
                            OutcomeStatus::AnchorCorrupted
                        };
                        return error_stage_response(tx_id, status, format!("Commit aborted: {e}"));
                    }
                }
            }
            None => None,
        };

        // Incrementally re-parse ONLY changed files and update HEAD in place (or CoW-clone when pinned).
        let deltas = final_output.file_deltas(&self.policy);
        // Peers are told about the predicates they hold whose members this commit changes, so
        // only those predicates are kept from before it.
        let before_pred_graph = has_peers.then(|| {
            let mut g = PolyglotGraph::default();
            g.predicates = self
                .active
                .values()
                .filter(|p| p.tx_id != tx_id)
                .flat_map(|p| &p.siread_predicates)
                .filter_map(|pred| head_graph.predicates.get_key_value(pred))
                .map(|(pred, members)| (pred.clone(), members.clone()))
                .collect();
            g
        });
        drop(snapshot_graph);
        drop(head_graph);

        let mut next_graph = self.take_or_clone_head(Some(tx_id));
        if let Err(e) = next_graph.apply_file_deltas(deltas, &self.policy) {
            if !self.snapshots.contains_key(&self.current_lsn) {
                self.snapshots
                    .insert(self.current_lsn, Arc::new(next_graph));
            }
            // The graph kept its previous state, so put the files back to match it.
            let unrestored = journal.map(FlushJournal::rollback).unwrap_or_default();
            return error_stage_response(
                tx_id,
                OutcomeStatus::AnchorCorrupted,
                with_rollback_outcome(format!("Commit aborted: {e}"), &unrestored),
            );
        }
        next_graph.repo_root = self.repo_root.clone();

        let next_graph = Arc::new(next_graph);
        let commit_lsn = self.current_lsn + 1;
        self.current_lsn = commit_lsn;
        self.snapshots.insert(commit_lsn, Arc::clone(&next_graph));

        // Proactively alert any active peer transactions whose SIREAD boundaries/predicates were tripped!
        if let Some(before_preds) = before_pred_graph {
            let peer_notify_refs: Vec<(&str, &HashSet<AnchorUri>, &HashSet<PredicateExpr>)> = self
                .active
                .values()
                .filter(|p| p.tx_id != tx_id)
                .map(|p| (p.tx_id.as_str(), &p.siread_anchors, &p.siread_predicates))
                .collect();
            let impacted_peers = self.ssi.find_impacted_peers(
                tx_id,
                &write_set,
                &peer_notify_refs,
                &before_preds,
                &next_graph,
            );
            for (peer_id, hit_anchors, pred_diffs) in impacted_peers {
                if let Some(peer_tx) = self.active.get_mut(&peer_id) {
                    for a in &hit_anchors {
                        if !peer_tx.stale_boundaries.contains(a) {
                            peer_tx.stale_boundaries.push(a.clone());
                        }
                    }
                }
                let diff_summary = format_pred_summary(&hit_anchors, &pred_diffs);
                self.push_event(
                    EventKind::BoundaryInvalidated,
                    &peer_id,
                    commit_lsn,
                    format!("Peer `{tx_id}` mutated SIREAD boundary: {diff_summary}"),
                    None,
                );
            }
        }

        // Persist SSI summary, undo record, and hash-chained audit entry.
        self.ssi.committed.push(CommittedWriteSummary {
            tx_id: tx_id.to_owned(),
            agent_id: tx.agent_id.clone(),
            snapshot_lsn: tx.snapshot_lsn,
            commit_lsn,
            write_set,
            siread_anchors: std::mem::take(&mut tx.siread_anchors),
            siread_predicates: std::mem::take(&mut tx.siread_predicates),
            in_conflicts,
            out_conflicts,
        });

        let undo_rec = UndoRecord {
            tx_id: tx_id.to_owned(),
            commit_lsn,
            anchors: final_output.mutated_anchors.clone(),
            synthesized_files: final_output.synthesized_files.clone(),
            files: final_output.file_undo.clone(),
        };
        self.undo_records.insert(tx_id.to_owned(), undo_rec.clone());

        let audit_anchors: Vec<MutatedAnchorAudit> = final_output
            .mutated_anchors
            .iter()
            .map(|a| MutatedAnchorAudit {
                anchor: a.anchor.clone(),
                mode: AccessMode::Writable,
                before_hash: a.before_hash.clone(),
                after_hash: a.after_hash.clone(),
                synthesized_file: final_output.synthesized_files.first().cloned(),
            })
            .collect();
        self.audit.append(
            AuditEventKind::TxCommitted,
            tx_id,
            &tx.agent_id,
            tx.agent_role.as_deref().unwrap_or("default_worker"),
            tx.snapshot_lsn,
            Some(commit_lsn),
            audit_anchors,
            None,
        );

        let persist_warning = self.persist_or_report(tx_id, commit_lsn, Some(&undo_rec));

        self.active.remove(tx_id);
        self.gc_old_snapshots();

        let event = self.push_event(
            EventKind::TxCommitted,
            tx_id,
            commit_lsn,
            format!(
                "Committed {} file(s) atomically at lsn={commit_lsn}",
                final_output.impacted_files.len()
            ),
            None,
        );
        event.agent_id = Some(tx.agent_id.clone());
        event.files = final_output
            .impacted_files
            .iter()
            .map(|file| file.path.clone())
            .collect();

        StageResponse {
            status: OutcomeStatus::Committed,
            tx_id: tx_id.to_owned(),
            commit_lsn: Some(commit_lsn),
            physical_files_impacted: final_output.impacted_files,
            diagnostics: Vec::new(),
            test_summary: None,
            auto_expanded_anchors: Vec::new(),
            conflict_witness: None,
            message: persist_warning,
        }
    }

    /// Advances `tx_id.snapshot_lsn` to `HEAD`, refreshing invalidated boundary anchors while
    /// preserving all non-conflicting staged patches.
    pub fn rebase(&mut self, tx_id: &str) -> Result<RebaseResult, FacetError> {
        let tx = self
            .active
            .get(tx_id)
            .ok_or_else(|| FacetError::UnknownTransaction(tx_id.to_owned()))?
            .clone();
        let old_lsn = tx.snapshot_lsn;
        let new_lsn = self.current_lsn;
        let head_graph = self.head_graph_arc();

        let new_projected = project_slice(
            &head_graph,
            &tx.slice_plan,
            tx_id,
            new_lsn,
            tx.projected.document.header.mode,
        );

        // Identify refreshed boundary anchors whose hashes changed between old_lsn and new_lsn.
        let mut refreshed = Vec::new();
        for (id, new_meta) in &new_projected.manifest {
            if let Some(old_meta) = tx.projected.manifest.get(id) {
                if old_meta.hash != new_meta.hash {
                    refreshed.push(format!("{} ({})", id, new_meta.anchor));
                }
            }
        }

        // Preserve staged edits onto the refreshed projection.
        let preserved_patches: Vec<AnchorPatch> = tx
            .staged_patches
            .iter()
            .cloned()
            .map(|mut p| {
                p.expected_hash = None;
                p
            })
            .collect();
        let had_staged_edits = !preserved_patches.is_empty()
            || !tx.staged_new_blocks.is_empty()
            || !tx.staged_file_ops.is_empty();
        let replay = had_staged_edits.then(|| {
            putback_edits(
                &head_graph,
                &new_projected,
                &self.policy,
                tx.agent_role.as_deref(),
                &preserved_patches,
                &tx.staged_new_blocks,
            )
            .and_then(|out| {
                apply_file_ops(
                    &head_graph,
                    &self.policy,
                    tx.agent_role.as_deref(),
                    out,
                    &tx.staged_file_ops,
                )
            })
        });
        // Staged edits that no longer apply to HEAD are discarded, and the caller is told why.
        let (re_staged, dropped_staged_edits) = match replay {
            None => (None, None),
            Some(Ok(out)) => (Some(out), None),
            Some(Err(e)) => (None, Some(e.to_string())),
        };

        let updated_doc = new_projected.document.render();
        if let Some(tx_mut) = self.active.get_mut(tx_id) {
            tx_mut.snapshot_lsn = new_lsn;
            tx_mut.projected = new_projected;
            if let Some(reason) = &dropped_staged_edits {
                tx_mut.staged_patches.clear();
                tx_mut.staged_new_blocks.clear();
                tx_mut.staged_file_ops.clear();
                tx_mut.commit_block = Some(CommitBlock {
                    status: OutcomeStatus::SsiConflict,
                    reason: format!(
                        "the edits staged before the rebase no longer apply to HEAD and were discarded ({reason})"
                    ),
                });
            } else {
                tx_mut.staged_patches = preserved_patches.clone();
            }
            tx_mut.staged_output = re_staged;
            tx_mut.stage_generation = tx_mut.stage_generation.saturating_add(1);
            tx_mut.stale_boundaries.clear();
            tx_mut.last_activity = Instant::now();
        }
        // The transaction now reads HEAD, so its earlier stale-read edges no longer hold.
        self.ssi.forget_reads_of(tx_id);
        self.gc_old_snapshots();

        self.push_event(
            EventKind::TxRebased,
            tx_id,
            new_lsn,
            format!(
                "Rebased lsn {old_lsn} -> {new_lsn}; refreshed {} anchor(s)",
                refreshed.len()
            ),
            None,
        );

        Ok(RebaseResult {
            tx_id: tx_id.to_owned(),
            old_lsn,
            new_lsn,
            preserved_staged_patches: if dropped_staged_edits.is_some() {
                0
            } else {
                preserved_patches.len()
            },
            dropped_staged_edits,
            refreshed_anchors: refreshed,
            updated_slice_document: updated_doc,
        })
    }

    /// Selective inverse-CST rollback (`facet undo <tx_id>`): reverts ONLY `tx_id`'s mutated
    /// anchors and synthesized migrations while preserving later disjoint peer commits byte-for-byte.
    pub fn undo(&mut self, tx_id: &str, force: bool) -> Result<UndoResult, FacetError> {
        let rec = self
            .undo_records
            .get(tx_id)
            .ok_or_else(|| FacetError::UnknownTransaction(tx_id.to_owned()))?
            .clone();

        let head = self.head_graph_arc();
        let mut pending_files: BTreeMap<String, Option<String>> = BTreeMap::new();
        let mut reverted_files = Vec::new();
        let mut removed_files = Vec::new();

        // 0. Restore whole-file undo entries (from `FileOp` edits), checking HEAD content match.
        let mut file_undo_paths: HashSet<String> = HashSet::new();
        for entry in &rec.files {
            let current = match pending_files.get(&entry.path) {
                Some(opt) => opt.clone(),
                None => head.files.get(&entry.path).map(|s| s.to_string()),
            };
            if !force && current != entry.after {
                let expected = entry.after.as_deref().map_or_else(
                    || "<deleted>".to_owned(),
                    |s| StructuralHash::from_str_content(s).to_string(),
                );
                let actual = current.as_deref().map_or_else(
                    || "<deleted>".to_owned(),
                    |s| StructuralHash::from_str_content(s).to_string(),
                );
                return Err(FacetError::UndoConflict {
                    anchor: entry.path.clone(),
                    expected,
                    actual,
                });
            }
            if let Some(before) = &entry.before {
                pending_files.insert(entry.path.clone(), Some(before.clone()));
                if !reverted_files.contains(&entry.path) {
                    reverted_files.push(entry.path.clone());
                }
            } else {
                pending_files.insert(entry.path.clone(), None);
                if !removed_files.contains(&entry.path) {
                    removed_files.push(entry.path.clone());
                }
            }
            file_undo_paths.insert(entry.path.clone());
        }

        // 1. Group code anchor rollbacks per physical file and check HEAD hash safety.
        let mut splices_by_file: BTreeMap<String, Vec<SpanReplacement>> = BTreeMap::new();
        for entry in &rec.anchors {
            if file_undo_paths.contains(&entry.file_path) {
                continue;
            }
            if entry.anchor.scheme() == AnchorScheme::Sql {
                continue; // Handled via synthesized migration removal below.
            }
            if entry.is_json_i18n {
                let current_src = match pending_files.get(&entry.file_path) {
                    Some(Some(s)) => s.as_str(),
                    Some(None) => {
                        return Err(FacetError::Internal(format!(
                            "missing file `{}` for undo",
                            entry.file_path
                        )));
                    }
                    None => head
                        .files
                        .get(&entry.file_path)
                        .map(Arc::as_ref)
                        .ok_or_else(|| {
                            FacetError::Internal(format!(
                                "missing file `{}` for undo",
                                entry.file_path
                            ))
                        })?,
                };
                let restored =
                    putback_json_keys(current_src, &entry.grouped_i18n_keys, &entry.before_body)?;
                pending_files.insert(entry.file_path.clone(), Some(restored));
                if !reverted_files.contains(&entry.file_path) {
                    reverted_files.push(entry.file_path.clone());
                }
                continue;
            }

            let Some(head_node) = head.nodes.get(&entry.anchor) else {
                if !force {
                    return Err(FacetError::UndoConflict {
                        anchor: entry.anchor.to_string(),
                        expected: entry.after_hash.to_string(),
                        actual: "<deleted>".to_owned(),
                    });
                }
                continue;
            };
            let current_src = head.files.get(&head_node.file_path).ok_or_else(|| {
                FacetError::Internal(format!("missing file `{}`", head_node.file_path))
            })?;
            let (cur_dedented, fmt) = extract_dedented_block(
                current_src,
                head_node.byte_span.clone(),
                LiteralSyntax::of_path(&head_node.file_path),
            );
            let cur_hash = StructuralHash::from_str_content(&cur_dedented);
            if !force && cur_hash != entry.after_hash {
                return Err(FacetError::UndoConflict {
                    anchor: entry.anchor.to_string(),
                    expected: entry.after_hash.to_string(),
                    actual: cur_hash.to_string(),
                });
            }

            let restored_block = reindent_block(&entry.before_body, &fmt);
            splices_by_file
                .entry(head_node.file_path.clone())
                .or_default()
                .push(SpanReplacement {
                    span: fmt.byte_span,
                    replacement: restored_block,
                });
        }

        for (file_path, reps) in splices_by_file {
            let current_src = match pending_files.get(&file_path) {
                Some(Some(s)) => s.as_str(),
                Some(None) => {
                    return Err(FacetError::Internal(format!("missing `{file_path}`")));
                }
                None => head
                    .files
                    .get(&file_path)
                    .map(Arc::as_ref)
                    .ok_or_else(|| FacetError::Internal(format!("missing `{file_path}`")))?,
            };
            let restored = apply_disjoint_splices(current_src, reps)?;
            pending_files.insert(file_path.clone(), Some(restored));
            if !reverted_files.contains(&file_path) {
                reverted_files.push(file_path);
            }
        }

        // 2. Remove synthesized migration / created files cleanly.
        for synth in &rec.synthesized_files {
            pending_files.insert(synth.clone(), None);
            if !removed_files.contains(synth) {
                removed_files.push(synth.clone());
            }
        }

        // 3. Flush restored files and remove synthesized files on disk (if repo-backed).
        let journal = match &self.repo_root {
            Some(repo_root) => {
                let mut writes: Vec<(PathBuf, Option<&str>)> = Vec::new();
                for rel in &reverted_files {
                    if let Some(Some(content)) = pending_files.get(rel) {
                        let target = self.policy.verify_path_containment(repo_root, rel)?;
                        writes.push((target, Some(content.as_str())));
                    }
                }
                for synth in &removed_files {
                    let target = self.policy.verify_path_containment(repo_root, synth)?;
                    writes.push((target, None));
                }
                Some(flush_files_atomically(&writes)?)
            }
            None => None,
        };

        let mut deltas = Vec::with_capacity(pending_files.len());
        for (path, opt_src) in pending_files {
            if let Some(src) = opt_src {
                let parsed = if self.policy.is_path_forbidden(&path) {
                    None
                } else {
                    facet_cst::parse_file(&path, &src).ok().map(Arc::new)
                };
                deltas.push(FileDelta {
                    path,
                    content: Some(Arc::from(src)),
                    parsed,
                });
            } else {
                deltas.push(FileDelta {
                    path,
                    content: None,
                    parsed: None,
                });
            }
        }
        drop(head);

        let mut next_graph = self.take_or_clone_head(None);
        if let Err(e) = next_graph.apply_file_deltas(deltas, &self.policy) {
            if !self.snapshots.contains_key(&self.current_lsn) {
                self.snapshots
                    .insert(self.current_lsn, Arc::new(next_graph));
            }
            // The graph kept its previous state, so put the files back to match it.
            let unrestored = journal.map(FlushJournal::rollback).unwrap_or_default();
            return Err(FacetError::Internal(with_rollback_outcome(
                format!("undo aborted: {e}"),
                &unrestored,
            )));
        }
        next_graph.repo_root = self.repo_root.clone();
        let new_lsn = self.current_lsn + 1;
        self.current_lsn = new_lsn;
        self.snapshots.insert(new_lsn, Arc::new(next_graph));
        self.gc_old_snapshots();

        self.audit.append(
            AuditEventKind::TxUndone,
            tx_id,
            "user",
            "maintainer",
            rec.commit_lsn,
            Some(new_lsn),
            vec![],
            Some(format!(
                "reverted {} file(s), removed {} synthesized file(s)",
                reverted_files.len(),
                removed_files.len()
            )),
        );
        self.persist_or_report(tx_id, new_lsn, None);
        let touched: Vec<String> = reverted_files
            .iter()
            .chain(&removed_files)
            .cloned()
            .collect();
        self.push_event(
            EventKind::TxUndone,
            tx_id,
            new_lsn,
            format!("Selectively undid `{tx_id}` at lsn={new_lsn}"),
            None,
        )
        .files = touched;

        Ok(UndoResult {
            undone_tx_id: tx_id.to_owned(),
            new_lsn,
            reverted_files,
            removed_synthesized_files: removed_files,
        })
    }

    /// Aborts an open transaction and releases its `SIREAD` locks.
    pub fn abort(&mut self, tx_id: &str) -> Result<(), FacetError> {
        let reason = format!("Aborted transaction `{tx_id}` and released SIREAD locks");
        self.abort_with_reason(tx_id, &reason)
    }

    fn abort_with_reason(&mut self, tx_id: &str, reason: &str) -> Result<(), FacetError> {
        let tx = self
            .active
            .remove(tx_id)
            .ok_or_else(|| FacetError::UnknownTransaction(tx_id.to_owned()))?;
        self.audit.append(
            AuditEventKind::TxAborted,
            tx_id,
            &tx.agent_id,
            tx.agent_role.as_deref().unwrap_or("default_worker"),
            tx.snapshot_lsn,
            None,
            vec![],
            Some(reason.to_owned()),
        );
        self.push_event(
            EventKind::TxAborted,
            tx_id,
            self.current_lsn,
            reason.to_owned(),
            None,
        );
        self.gc_old_snapshots();
        Ok(())
    }

    /// Aborts every still-active transaction in `tx_ids`, returning the ones that were aborted.
    pub fn abort_many(&mut self, tx_ids: &[String]) -> Vec<String> {
        let mut aborted = Vec::new();
        for tx_id in tx_ids {
            if self.abort(tx_id).is_ok() {
                aborted.push(tx_id.clone());
            }
        }
        aborted
    }

    /// Aborts any active transaction whose `last_activity` has exceeded `ttl`, releasing its
    /// `SIREAD` locks and allowing old snapshots to be garbage-collected.
    pub fn reap_idle_transactions(&mut self, ttl: Duration) -> Vec<String> {
        let expired: Vec<String> = self
            .active
            .values()
            .filter(|tx| tx.last_activity.elapsed() >= ttl)
            .map(|tx| tx.tx_id.clone())
            .collect();
        let mut reaped = Vec::new();
        for tx_id in expired {
            let reason = format!("Aborted idle transaction `{tx_id}` (lease expired)");
            if self.abort_with_reason(&tx_id, &reason).is_ok() {
                reaped.push(tx_id);
            }
        }
        reaped
    }

    /// Incrementally ingests external filesystem changes (e.g., a human pressing `Ctrl+S`
    /// in VS Code / Cursor), re-parses ONLY the modified files (~2ms), advances `current_lsn`,
    /// records a synthetic human commit in Cahill SSI, marks impacted active agents'
    /// `stale_boundaries`, and pushes live `ExternalHumanEdit` + `BoundaryInvalidated` events.
    pub fn ingest_external_file_changes(
        &mut self,
        changed_rel_paths: &[String],
    ) -> Result<ExternalEditReport, FacetError> {
        let old_lsn = self.current_lsn;
        let Some(repo_root) = self.repo_root.clone() else {
            return Ok(ExternalEditReport {
                old_lsn,
                new_lsn: old_lsn,
                changed_files: Vec::new(),
                impacted_txs: Vec::new(),
            });
        };

        let head_graph = self.head_graph_arc();
        let mut deltas: Vec<FileDelta> = Vec::new();
        let mut actually_changed = Vec::new();
        let mut seen = HashSet::new();

        for raw_rel in changed_rel_paths {
            let rel = raw_rel.replace('\\', "/");
            if !seen.insert(rel.clone()) {
                continue;
            }
            if rel.is_empty()
                || rel.starts_with(".git/")
                || rel.starts_with(".facet/")
                || rel.contains("/node_modules/")
                || rel.starts_with("node_modules/")
                || rel.contains("/target/")
                || rel.starts_with("target/")
                || rel.contains("/dist/")
                || self.policy.is_path_forbidden(&rel)
            {
                continue;
            }
            let abs = repo_root.join(&rel);
            if abs.is_file() {
                let Ok(disk_text) = std::fs::read_to_string(&abs) else {
                    continue;
                };
                // Suppress self-write echoes from Facet's own atomic commits!
                if head_graph.files.get(&rel).map(Arc::as_ref) == Some(disk_text.as_str()) {
                    continue;
                }
                let parsed = facet_cst::parse_file(&rel, &disk_text).ok().map(Arc::new);
                deltas.push(FileDelta {
                    path: rel.clone(),
                    content: Some(Arc::from(disk_text)),
                    parsed,
                });
                actually_changed.push(rel);
            } else if head_graph.files.contains_key(&rel) {
                deltas.push(FileDelta {
                    path: rel.clone(),
                    content: None,
                    parsed: None,
                });
                actually_changed.push(rel);
            }
        }

        if actually_changed.is_empty() {
            return Ok(ExternalEditReport {
                old_lsn,
                new_lsn: old_lsn,
                changed_files: Vec::new(),
                impacted_txs: Vec::new(),
            });
        }

        // Diff mutated/added/removed symbols ONLY across the changed files to feed Cahill SSI.
        let mut write_set: HashMap<AnchorUri, WriteKind> = HashMap::new();
        let touches_sql = deltas.iter().any(|d| d.path.ends_with(".sql"));
        let old_sql_nodes: HashMap<AnchorUri, (StructuralHash, StructuralHash, Vec<String>)> =
            if touches_sql {
                head_graph
                    .nodes
                    .iter()
                    .filter(|(a, _)| a.scheme() == AnchorScheme::Sql)
                    .map(|(a, n)| {
                        (
                            a.clone(),
                            (
                                n.hash.clone(),
                                n.contract_hash.clone(),
                                n.enum_members.clone(),
                            ),
                        )
                    })
                    .collect()
            } else {
                HashMap::new()
            };

        for delta in &deltas {
            if delta.path.ends_with(".sql") {
                continue;
            }
            let old_syms: HashMap<&AnchorUri, (&StructuralHash, &StructuralHash, &[String])> =
                head_graph
                    .parsed_files
                    .get(&delta.path)
                    .map(|pf| {
                        pf.symbols
                            .iter()
                            .map(|s| {
                                (
                                    &s.anchor,
                                    (&s.hash, &s.contract_hash, s.enum_members.as_slice()),
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default();
            let new_syms: HashMap<&AnchorUri, (&StructuralHash, &StructuralHash, &[String])> =
                delta
                    .parsed
                    .as_deref()
                    .map(|pf| {
                        pf.symbols
                            .iter()
                            .map(|s| {
                                (
                                    &s.anchor,
                                    (&s.hash, &s.contract_hash, s.enum_members.as_slice()),
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default();

            for (&anchor, &(new_hash, new_contract, new_enum)) in &new_syms {
                match old_syms.get(anchor) {
                    None => {
                        write_set.insert(anchor.clone(), WriteKind::ContractMutation);
                    }
                    Some(&(old_hash, old_contract, old_enum)) if old_hash != new_hash => {
                        let kind = if old_contract != new_contract || old_enum != new_enum {
                            WriteKind::ContractMutation
                        } else {
                            WriteKind::InternalBody
                        };
                        write_set.insert(anchor.clone(), kind);
                    }
                    Some(_) => {}
                }
            }
            for &anchor in old_syms.keys() {
                if !new_syms.contains_key(anchor) {
                    write_set.insert(anchor.clone(), WriteKind::ContractMutation);
                }
            }
        }

        // Only the predicates some active transaction holds can be reported to it.
        let before_pred_graph = (!self.active.is_empty()).then(|| {
            let mut g = PolyglotGraph::default();
            g.predicates = self
                .active
                .values()
                .flat_map(|p| &p.siread_predicates)
                .filter_map(|pred| head_graph.predicates.get_key_value(pred))
                .map(|(pred, members)| (pred.clone(), members.clone()))
                .collect();
            g
        });
        drop(head_graph);

        let mut next_graph = self.take_or_clone_head(None);
        if let Err(e) = next_graph.apply_file_deltas(deltas, &self.policy) {
            if !self.snapshots.contains_key(&self.current_lsn) {
                self.snapshots
                    .insert(self.current_lsn, Arc::new(next_graph));
            }
            return Err(e);
        }
        next_graph.repo_root = Some(repo_root);

        if touches_sql {
            let mut seen_sql: HashSet<&AnchorUri> = HashSet::new();
            for (anchor, new_node) in &next_graph.nodes {
                if anchor.scheme() != AnchorScheme::Sql {
                    continue;
                }
                seen_sql.insert(anchor);
                match old_sql_nodes.get(anchor) {
                    None => {
                        write_set.insert(anchor.clone(), WriteKind::ContractMutation);
                    }
                    Some((old_hash, old_contract, old_enum)) if *old_hash != new_node.hash => {
                        let kind = if *old_contract != new_node.contract_hash
                            || *old_enum != new_node.enum_members
                        {
                            WriteKind::ContractMutation
                        } else {
                            WriteKind::InternalBody
                        };
                        write_set.insert(anchor.clone(), kind);
                    }
                    Some(_) => {}
                }
            }
            for anchor in old_sql_nodes.keys() {
                if !seen_sql.contains(anchor) {
                    write_set.insert(anchor.clone(), WriteKind::ContractMutation);
                }
            }
        }

        let next_graph = Arc::new(next_graph);
        let new_lsn = self.current_lsn + 1;
        let synthetic_tx_id = format!("human_lsn_{new_lsn}");
        self.current_lsn = new_lsn;
        self.snapshots.insert(new_lsn, Arc::clone(&next_graph));

        // Proactively flag active peer transactions whose SIREAD boundaries/predicates were tripped.
        let mut impacted_txs = Vec::new();
        if let Some(before_preds) = before_pred_graph {
            let peer_notify_refs: Vec<(&str, &HashSet<AnchorUri>, &HashSet<PredicateExpr>)> = self
                .active
                .values()
                .map(|p| (p.tx_id.as_str(), &p.siread_anchors, &p.siread_predicates))
                .collect();

            let impacted = self.ssi.find_impacted_peers(
                &synthetic_tx_id,
                &write_set,
                &peer_notify_refs,
                &before_preds,
                &next_graph,
            );
            for (peer_id, hit_anchors, pred_diffs) in impacted {
                impacted_txs.push(peer_id.clone());
                if let Some(peer_tx) = self.active.get_mut(&peer_id) {
                    for a in &hit_anchors {
                        if !peer_tx.stale_boundaries.contains(a) {
                            peer_tx.stale_boundaries.push(a.clone());
                        }
                    }
                }
                let diff_summary = format_pred_summary(&hit_anchors, &pred_diffs);
                self.push_event(
                    EventKind::BoundaryInvalidated,
                    &peer_id,
                    new_lsn,
                    format!("External human edit invalidated SIREAD boundary: {diff_summary}"),
                    None,
                );
            }
        }

        // Record synthetic human commit in Cahill SSI so stale agents cannot silently overwrite or skew!
        self.ssi.committed.push(CommittedWriteSummary {
            tx_id: synthetic_tx_id.clone(),
            agent_id: "human-editor".to_owned(),
            snapshot_lsn: old_lsn,
            commit_lsn: new_lsn,
            write_set,
            siread_anchors: HashSet::new(),
            siread_predicates: HashSet::new(),
            in_conflicts: HashSet::new(),
            out_conflicts: HashSet::new(),
        });

        let summary_files = actually_changed.join(", ");
        self.audit.append(
            AuditEventKind::ExternalHumanEdit,
            &synthetic_tx_id,
            "human-editor",
            "human",
            old_lsn,
            Some(new_lsn),
            vec![],
            Some(format!("files=[{summary_files}]")),
        );
        self.persist_or_report(&synthetic_tx_id, new_lsn, None);
        self.push_event(
            EventKind::ExternalHumanEdit,
            &synthetic_tx_id,
            new_lsn,
            format!(
                "Human edited {} (impacted {} active agent tx)",
                summary_files,
                impacted_txs.len()
            ),
            None,
        )
        .files
        .clone_from(&actually_changed);
        self.gc_old_snapshots();

        Ok(ExternalEditReport {
            old_lsn,
            new_lsn,
            changed_files: actually_changed,
            impacted_txs,
        })
    }

    fn gc_old_snapshots(&mut self) {
        let min_lsn = self
            .active
            .values()
            .map(|t| t.snapshot_lsn)
            .min()
            .unwrap_or(self.current_lsn);
        let current = self.current_lsn;
        self.snapshots
            .retain(|&lsn, _| lsn >= min_lsn || lsn == current);
        let active_txs: HashSet<&str> = self.active.keys().map(String::as_str).collect();
        self.ssi.gc_before(min_lsn, &active_txs);
    }

    fn push_event(
        &mut self,
        kind: EventKind,
        tx_id: &str,
        lsn: u64,
        summary: String,
        conflict_witness: Option<ConflictWitness>,
    ) -> &mut CoordinatorEvent {
        let seq = self.events.len() as u64 + 1;
        let timestamp_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        self.events.push(CoordinatorEvent {
            seq,
            timestamp_ms,
            kind,
            tx_id: tx_id.to_owned(),
            lsn,
            summary,
            conflict_witness,
            agent_id: None,
            files: Vec::new(),
            tokens: None,
            check: None,
        });
        self.events.last_mut().expect("an event was just pushed")
    }

    /// Writes the LSN, an undo record, and audit entries to `.facet/state.redb`. Each part is
    /// attempted independently so one broken table does not lose the others; every part that
    /// failed is named in the returned error.
    fn persist_state(
        &self,
        lsn: u64,
        undo: Option<&UndoRecord>,
        audit: &[facet_policy::AuditEntry],
    ) -> Result<(), String> {
        let Some(db) = &self.db else {
            return Ok(());
        };
        let wtx = db
            .begin_write()
            .map_err(|e| format!("cannot open a write transaction: {e}"))?;
        let mut failures: Vec<String> = Vec::new();

        let lsn_written = wtx
            .open_table(META_TABLE)
            .map_err(|e| e.to_string())
            .and_then(|mut tbl| {
                tbl.insert("current_lsn", lsn.to_string().as_str())
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            });
        if let Err(e) = lsn_written {
            failures.push(format!("lsn: {e}"));
        }

        if let Some(u) = undo {
            let undo_written = compress_record(u).and_then(|bytes| {
                let mut tbl = wtx.open_table(UNDO_TABLE).map_err(|e| e.to_string())?;
                tbl.insert(u.tx_id.as_str(), bytes.as_slice())
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            });
            if let Err(e) = undo_written {
                failures.push(format!("undo record: {e}"));
            }
        }

        if !audit.is_empty() {
            let audit_written = wtx
                .open_table(AUDIT_TABLE)
                .map_err(|e| e.to_string())
                .and_then(|mut tbl| {
                    audit.iter().try_for_each(|a| {
                        let bytes = compress_record(a)?;
                        tbl.insert(a.seq, bytes.as_slice())
                            .map(|_| ())
                            .map_err(|e| e.to_string())
                    })
                });
            if let Err(e) = audit_written {
                failures.push(format!("audit entries: {e}"));
            }
        }

        if let Err(e) = wtx.commit() {
            failures.push(format!("commit: {e}"));
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(failures.join("; "))
        }
    }

    /// Persists state and, when that fails, records a `PersistenceFailed` event and returns a
    /// warning for the caller to surface. The in-memory state stays authoritative either way.
    fn persist_or_report(
        &mut self,
        tx_id: &str,
        lsn: u64,
        undo: Option<&UndoRecord>,
    ) -> Option<String> {
        let entries = self.audit.entries();
        let pending = &entries[self.audit_persisted.min(entries.len())..];
        match self.persist_state(lsn, undo, pending) {
            Ok(()) => {
                self.audit_persisted = entries.len();
                None
            }
            Err(failure) => self.report_persist_failure(tx_id, lsn, &failure),
        }
    }

    /// Records a `PersistenceFailed` event and returns the warning for the caller to surface.
    fn report_persist_failure(&mut self, tx_id: &str, lsn: u64, failure: &str) -> Option<String> {
        let warning = format!(
            "Undo history and audit state could not be persisted to `.facet/state.redb` ({failure}); they are held in memory only and will be lost when the daemon restarts."
        );
        self.push_event(
            EventKind::PersistenceFailed,
            tx_id,
            lsn,
            warning.clone(),
            None,
        );
        Some(warning)
    }
}

/// Returns `staged` followed by `incoming`, unless `staged` already ends with exactly those
/// items: that is a retried call, and its edits must not be applied a second time.
fn appended<T: Clone + PartialEq>(staged: &[T], incoming: Vec<T>) -> Vec<T> {
    let mut all = staged.to_vec();
    if !incoming.is_empty() && !staged.ends_with(&incoming) {
        all.extend(incoming);
    }
    all
}

/// Files replaced or removed by one flush, each with the bytes that were on disk before, so a
/// later failure in the same commit can put them back.
#[derive(Debug, Default)]
struct FlushJournal {
    applied: Vec<(PathBuf, Option<Vec<u8>>)>,
}

impl FlushJournal {
    /// Restores every touched file to its pre-flush state, newest first. Returns the paths
    /// that could not be restored.
    fn rollback(self) -> Vec<String> {
        let mut unrestored = Vec::new();
        for (target, previous) in self.applied.into_iter().rev() {
            let restored = match previous {
                Some(bytes) => write_temp_beside(&target, &bytes)
                    .and_then(|tmp| std::fs::rename(&tmp, &target).map_err(|e| e.to_string())),
                None => std::fs::remove_file(&target).map_err(|e| e.to_string()),
            };
            if restored.is_err() {
                unrestored.push(target.display().to_string());
            }
        }
        unrestored
    }
}

fn flush_changes_atomically(
    repo_root: &Path,
    policy: &PolicyEngine,
    output: &PutbackOutput,
) -> Result<FlushJournal, FacetError> {
    // Verify path containment for every impacted file before touching disk.
    let mut writes = Vec::with_capacity(output.file_changes.len());
    for (rel, fc) in &output.file_changes {
        let abs = policy.verify_path_containment(repo_root, rel)?;
        let content =
            (fc.change_kind != PhysicalChangeKind::Deleted).then_some(fc.after_content.as_str());
        writes.push((abs, content));
    }
    flush_files_atomically(&writes)
}

/// Applies a set of file writes (`Some(content)`) and removals (`None`) as one unit: every new
/// content is first staged in a temp file beside its target, then the targets are swapped in
/// one by one. If any step fails, the files already swapped are restored and an error is returned.
fn flush_files_atomically(writes: &[(PathBuf, Option<&str>)]) -> Result<FlushJournal, FacetError> {
    let discard = |temps: &[Option<PathBuf>]| {
        for tmp in temps.iter().flatten() {
            let _ = std::fs::remove_file(tmp);
        }
    };

    let mut temps: Vec<Option<PathBuf>> = Vec::with_capacity(writes.len());
    for (target, content) in writes {
        let staged = match content {
            Some(content) => match write_temp_beside(target, content.as_bytes()) {
                Ok(tmp) => Some(tmp),
                Err(e) => {
                    discard(&temps);
                    return Err(FacetError::Internal(format!(
                        "failed staging `{}`: {e}; no files were changed",
                        target.display()
                    )));
                }
            },
            None => None,
        };
        temps.push(staged);
    }

    let mut journal = FlushJournal::default();
    for (idx, (target, _)) in writes.iter().enumerate() {
        let previous = std::fs::read(target).ok();
        let swapped = match &temps[idx] {
            Some(tmp) => std::fs::rename(tmp, target),
            None if previous.is_some() => std::fs::remove_file(target),
            None => continue,
        };
        if let Err(e) = swapped {
            discard(&temps[idx..]);
            let unrestored = journal.rollback();
            let outcome = if unrestored.is_empty() {
                "every file was restored".to_owned()
            } else {
                format!("could not restore {unrestored:?}")
            };
            return Err(FacetError::Internal(format!(
                "failed writing `{}`: {e}; {outcome}",
                target.display()
            )));
        }
        journal.applied.push((target.clone(), previous));
    }
    Ok(journal)
}

/// Writes `content` to a fresh temp file in `target`'s directory and returns its path.
fn write_temp_beside(target: &Path, content: &[u8]) -> Result<PathBuf, String> {
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("failed to create parent dir: {e}"))?;
    }
    let tmp = target.with_extension(format!("facet_tmp_{}", ulid::Ulid::new()));
    std::fs::write(&tmp, content).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("failed writing temp file: {e}")
    })?;
    Ok(tmp)
}

/// Appends a note about files a rollback could not restore to an error message.
fn with_rollback_outcome(message: String, unrestored: &[String]) -> String {
    if unrestored.is_empty() {
        message
    } else {
        format!("{message}; files left modified on disk: {unrestored:?}")
    }
}

fn format_pred_summary(anchors: &[AnchorUri], preds: &[PredicateDiff]) -> String {
    let mut parts: Vec<String> = anchors.iter().map(ToString::to_string).collect();
    for p in preds {
        parts.push(format!(
            "{} (+{:?}, -{:?})",
            p.predicate, p.added_members, p.removed_members
        ));
    }
    parts.join("; ")
}

fn error_stage_response(tx_id: &str, status: OutcomeStatus, message: String) -> StageResponse {
    StageResponse {
        status,
        tx_id: tx_id.to_owned(),
        commit_lsn: None,
        physical_files_impacted: Vec::new(),
        diagnostics: Vec::new(),
        test_summary: None,
        auto_expanded_anchors: Vec::new(),
        conflict_witness: None,
        message: Some(message),
    }
}

#[cfg(test)]
mod tests {
    use super::MvccCoordinator;
    use facet_core::{AnchorPatch, OutcomeStatus, SliceMode, TextReplace};
    use facet_graph::{PolyglotGraph, SliceRequest};
    use facet_policy::{FacetConfig, PolicyEngine};
    use std::collections::BTreeMap;

    fn sample_repo_files() -> BTreeMap<String, String> {
        let mut files = BTreeMap::new();
        files.insert(
            "packages/billing/src/status.ts".to_owned(),
            "export type InvoiceStatus = \"draft\" | \"paid\";\n".to_owned(),
        );
        files.insert(
            "packages/billing/src/routes.ts".to_owned(),
            r#"import type { InvoiceStatus } from "./status.js";

export async function postInvoice(amount: number) {
  return { status: "draft" as InvoiceStatus, amount };
}

export async function getInvoice(id: string) {
  return { id, status: "paid" as InvoiceStatus };
}
"#
            .to_owned(),
        );
        files.insert(
            "packages/billing/src/report.ts".to_owned(),
            r#"import type { InvoiceStatus } from "./status.js";

export function formatStatus(status: InvoiceStatus): string {
  switch (status) {
    case "draft": return "Draft";
    case "paid": return "Paid";
  }
}
"#
            .to_owned(),
        );
        files
    }

    #[test]
    fn disjoint_agents_commit_same_physical_file_with_zero_conflict_and_selective_undo() {
        let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
        let graph = PolyglotGraph::build_from_files(sample_repo_files(), &policy).expect("graph");
        let mut coord = MvccCoordinator::in_memory(graph, policy);

        let tx_a = coord
            .mount(
                &SliceRequest {
                    target: "postInvoice".to_owned(),
                    depth: 1,
                    token_budget: 4000,
                    include_callers: false,
                    include_tests: false,
                    agent_role: None,
                },
                "agent-a",
                SliceMode::Interactive,
            )
            .expect("mount a")
            .tx_id
            .clone();

        let tx_b = coord
            .mount(
                &SliceRequest {
                    target: "getInvoice".to_owned(),
                    depth: 1,
                    token_budget: 4000,
                    include_callers: false,
                    include_tests: false,
                    agent_role: None,
                },
                "agent-b",
                SliceMode::Interactive,
            )
            .expect("mount b")
            .tx_id
            .clone();

        let a_id = coord
            .get_transaction(&tx_a)
            .expect("tx_a")
            .projected
            .manifest
            .values()
            .find(|m| m.anchor.selector() == "postInvoice")
            .expect("postInvoice")
            .id
            .clone();

        let b_id = coord
            .get_transaction(&tx_b)
            .expect("tx_b")
            .projected
            .manifest
            .values()
            .find(|m| m.anchor.selector() == "getInvoice")
            .expect("getInvoice")
            .id
            .clone();

        // Both agents edit DIFFERENT functions inside the EXACT SAME `routes.ts` concurrently!
        let res_a = coord.stage(
            &tx_a,
            vec![AnchorPatch {
                id: a_id,
                replace: Some(vec![TextReplace {
                    old: "return { status: \"draft\" as InvoiceStatus, amount };".to_owned(),
                    new:
                        "return { status: \"draft\" as InvoiceStatus, amount, currency: \"USD\" };"
                            .to_owned(),
                    all: false,
                }]),
                new_body: None,
                delete: false,
                expected_hash: None,
            }],
            vec![],
            true,
        );
        assert_eq!(res_a.status, OutcomeStatus::Committed);

        let res_b = coord.stage(
            &tx_b,
            vec![AnchorPatch {
                id: b_id,
                replace: Some(vec![TextReplace {
                    old: "return { id, status: \"paid\" as InvoiceStatus };".to_owned(),
                    new: "return { id, status: \"paid\" as InvoiceStatus, version: 2 };".to_owned(),
                    all: false,
                }]),
                new_body: None,
                delete: false,
                expected_hash: None,
            }],
            vec![],
            true,
        );
        assert_eq!(res_b.status, OutcomeStatus::Committed);

        let routes_after = coord
            .head_graph()
            .files
            .get("packages/billing/src/routes.ts")
            .expect("routes");
        assert!(routes_after.contains("currency: \"USD\""));
        assert!(routes_after.contains("version: 2"));

        // Selective inverse-CST undo of tx_a MUST preserve tx_b's `version: 2` edit byte-for-byte!
        let undone = coord.undo(&tx_a, false).expect("undo tx_a");
        assert_eq!(
            undone.reverted_files,
            vec!["packages/billing/src/routes.ts"]
        );
        let routes_after_undo = coord
            .head_graph()
            .files
            .get("packages/billing/src/routes.ts")
            .expect("routes");
        assert!(!routes_after_undo.contains("currency: \"USD\""));
        assert!(routes_after_undo.contains("version: 2"));
    }

    #[test]
    fn cahill_ssi_catches_cross_file_enum_write_skew_and_rebases_cleanly() {
        let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
        let graph = PolyglotGraph::build_from_files(sample_repo_files(), &policy).expect("graph");
        let mut coord = MvccCoordinator::in_memory(graph, policy);

        // Agent A mounts InvoiceStatus to add `"disputed"`.
        let tx_a = coord
            .mount(
                &SliceRequest {
                    target: "InvoiceStatus".to_owned(),
                    depth: 0,
                    token_budget: 4000,
                    include_callers: false,
                    include_tests: false,
                    agent_role: None,
                },
                "agent-a",
                SliceMode::Interactive,
            )
            .expect("mount a")
            .tx_id
            .clone();

        // Agent B mounts formatStatus (acquires SIREAD predicate `enum_members(InvoiceStatus)`!).
        let tx_b = coord
            .mount(
                &SliceRequest {
                    target: "formatStatus".to_owned(),
                    depth: 1,
                    token_budget: 4000,
                    include_callers: false,
                    include_tests: false,
                    agent_role: None,
                },
                "agent-b",
                SliceMode::Interactive,
            )
            .expect("mount b")
            .tx_id
            .clone();

        let status_id = coord
            .get_transaction(&tx_a)
            .expect("tx_a")
            .projected
            .manifest
            .values()
            .find(|m| m.anchor.selector() == "InvoiceStatus")
            .expect("status")
            .id
            .clone();

        let fmt_id = coord
            .get_transaction(&tx_b)
            .expect("tx_b")
            .projected
            .manifest
            .values()
            .find(|m| m.anchor.selector() == "formatStatus")
            .expect("formatStatus")
            .id
            .clone();

        // Agent A commits `"disputed"` into InvoiceStatus.
        let ca = coord.stage(
            &tx_a,
            vec![AnchorPatch {
                id: status_id,
                replace: Some(vec![TextReplace {
                    old: "\"paid\";".to_owned(),
                    new: "\"paid\" | \"disputed\";".to_owned(),
                    all: false,
                }]),
                new_body: None,
                delete: false,
                expected_hash: None,
            }],
            vec![],
            true,
        );
        assert_eq!(ca.status, OutcomeStatus::Committed);

        // Agent B tries to commit formatStatus on its stale snapshot -> CAUGHT BY SSI!
        let cb = coord.stage(
            &tx_b,
            vec![AnchorPatch {
                id: fmt_id.clone(),
                replace: Some(vec![TextReplace {
                    old: "\"Draft\"".to_owned(),
                    new: "\"Draft Invoice\"".to_owned(),
                    all: false,
                }]),
                new_body: None,
                delete: false,
                expected_hash: None,
            }],
            vec![],
            true,
        );
        assert_eq!(cb.status, OutcomeStatus::SsiConflict);
        let witness = cb.conflict_witness.expect("conflict witness");
        assert_eq!(
            witness.violated_predicates[0].added_members,
            vec!["disputed"]
        );

        // Agent B calls facet_rebase -> refreshes InvoiceStatus boundary, updates switch, commits cleanly!
        let rebased = coord.rebase(&tx_b).expect("rebase");
        assert!(rebased.updated_slice_document.contains("\"disputed\""));

        let cb2 = coord.stage(
            &tx_b,
            vec![AnchorPatch {
                id: fmt_id,
                replace: Some(vec![TextReplace {
                    old: "case \"paid\": return \"Paid\";".to_owned(),
                    new: "case \"paid\": return \"Paid\";\n    case \"disputed\": return \"Disputed\";".to_owned(),
                    all: false,
                }]),
                new_body: None,
                delete: false,
                expected_hash: None,
            }],
            vec![],
            true,
        );
        assert_eq!(cb2.status, OutcomeStatus::Committed);
    }

    #[test]
    fn reap_idle_transactions_aborts_expired_txs_and_clears_active_set() {
        let mut files = BTreeMap::new();
        files.insert(
            "src/billing.ts".to_owned(),
            "export function charge(n: number): number { return n; }\n".to_owned(),
        );
        let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
        let graph = PolyglotGraph::build_from_files(files, &policy).expect("graph");
        let mut coord = MvccCoordinator::in_memory(graph, policy);

        let tx_id = coord
            .mount(
                &SliceRequest {
                    target: "charge".to_owned(),
                    depth: 1,
                    ..SliceRequest::default()
                },
                "agent-idle",
                SliceMode::Interactive,
            )
            .expect("mount")
            .tx_id
            .clone();
        assert_eq!(coord.active_transactions().len(), 1);

        let reaped = coord.reap_idle_transactions(std::time::Duration::ZERO);
        assert_eq!(reaped, vec![tx_id]);
        assert!(coord.active_transactions().is_empty());
        assert!(coord
            .events()
            .iter()
            .any(|e| e.kind == super::EventKind::TxAborted && e.summary.contains("lease expired")));
    }

    #[test]
    fn file_ops_conflict_with_anchor_edits_and_support_disjoint_create_and_undo() {
        let mut files = BTreeMap::new();
        files.insert(
            "src/a.ts".to_owned(),
            "export function f1(): number { return 1; }\nexport function f2(): number { return 2; }\n"
                .to_owned(),
        );
        let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
        let graph = PolyglotGraph::build_from_files(files, &policy).expect("graph");
        let mut coord = MvccCoordinator::in_memory(graph, policy);

        // (a) FileOp Replace on f1 conflicts with concurrent anchor edit on f1.
        let tx_a = coord
            .begin_transaction("agent-file", None)
            .expect("begin tx_a");
        let stage_a = coord.stage_with_file_ops(
            &tx_a,
            vec![],
            vec![],
            vec![facet_core::FileOp::Replace {
                path: "src/a.ts".to_owned(),
                replace: vec![TextReplace {
                    old: "return 1;".to_owned(),
                    new: "return 100;".to_owned(),
                    all: false,
                }],
            }],
            false,
        );
        assert_eq!(stage_a.status, OutcomeStatus::ReadyToCommit);

        let (tx_b, f1_id) = {
            let tx = coord
                .mount(
                    &SliceRequest {
                        target: "f1".to_owned(),
                        depth: 0,
                        ..SliceRequest::default()
                    },
                    "agent-anchor",
                    SliceMode::Interactive,
                )
                .expect("mount f1");
            let id = tx
                .projected
                .manifest
                .values()
                .find(|m| m.anchor.selector() == "f1")
                .expect("f1 anchor")
                .id
                .clone();
            (tx.tx_id.clone(), id)
        };
        let stage_b = coord.stage(
            &tx_b,
            vec![AnchorPatch {
                id: f1_id,
                replace: Some(vec![TextReplace {
                    old: "return 1;".to_owned(),
                    new: "return 5;".to_owned(),
                    all: false,
                }]),
                new_body: None,
                delete: false,
                expected_hash: None,
            }],
            vec![],
            false,
        );
        assert_eq!(stage_b.status, OutcomeStatus::ReadyToCommit);

        assert_eq!(coord.commit(&tx_a).status, OutcomeStatus::Committed);
        assert_eq!(coord.commit(&tx_b).status, OutcomeStatus::SsiConflict);
        coord.abort(&tx_b).expect("abort b");

        // (b) Disjoint FileOp Create (`src/new.ts`) and anchor edit (`f2`) both commit cleanly.
        let tx_create = coord
            .begin_transaction("agent-create", None)
            .expect("begin create");
        let st_create = coord.stage_with_file_ops(
            &tx_create,
            vec![],
            vec![],
            vec![facet_core::FileOp::Create {
                path: "src/new.ts".to_owned(),
                content: "export function made(): number { return 7; }\n".to_owned(),
            }],
            false,
        );
        assert_eq!(st_create.status, OutcomeStatus::ReadyToCommit);

        let (tx_f2, f2_id) = {
            let tx = coord
                .mount(
                    &SliceRequest {
                        target: "f2".to_owned(),
                        depth: 0,
                        ..SliceRequest::default()
                    },
                    "agent-f2",
                    SliceMode::Interactive,
                )
                .expect("mount f2");
            let id = tx
                .projected
                .manifest
                .values()
                .find(|m| m.anchor.selector() == "f2")
                .expect("f2 anchor")
                .id
                .clone();
            (tx.tx_id.clone(), id)
        };
        let st_f2 = coord.stage(
            &tx_f2,
            vec![AnchorPatch {
                id: f2_id,
                replace: Some(vec![TextReplace {
                    old: "return 2;".to_owned(),
                    new: "return 20;".to_owned(),
                    all: false,
                }]),
                new_body: None,
                delete: false,
                expected_hash: None,
            }],
            vec![],
            false,
        );
        assert_eq!(st_f2.status, OutcomeStatus::ReadyToCommit);

        assert_eq!(coord.commit(&tx_create).status, OutcomeStatus::Committed);
        assert_eq!(coord.commit(&tx_f2).status, OutcomeStatus::Committed);
        let made_anchor: facet_core::AnchorUri = "ts:src/new.ts#made".parse().expect("anchor");
        assert!(coord.head_graph().nodes.contains_key(&made_anchor));
        assert!(coord.head_graph().files["src/a.ts"].contains("return 20;"));

        // (c) Selective undo of tx_create removes `src/new.ts` while keeping f2's edit intact.
        let undone = coord.undo(&tx_create, false).expect("undo create");
        assert_eq!(undone.removed_synthesized_files, vec!["src/new.ts"]);
        assert!(!coord.head_graph().files.contains_key("src/new.ts"));
        assert!(!coord.head_graph().nodes.contains_key(&made_anchor));
        assert!(coord.head_graph().files["src/a.ts"].contains("return 20;"));
    }
}
