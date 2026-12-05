use facet_core::patch::AffectedBoundaryAnchor;
use facet_core::{
    AnchorUri, ConflictKind, ConflictWitness, PredicateDiff, PredicateExpr, StructuralHash,
};
use facet_graph::PolyglotGraph;
use serde::{Deserialize, Serialize};
use similar::TextDiff;
use std::collections::{BTreeMap, HashMap, HashSet};

/// Classification of an anchor write for SSI `rw`-antidependency filtering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum WriteKind {
    InternalBody,
    ContractMutation,
    AdditiveAppend,
    Delete,
}

/// Directed `rw`-antidependency edge (`reader --rw--> writer`) in Cahill's SSI graph.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RwEdge {
    pub reader_tx: String,
    pub writer_tx: String,
    pub reason: String,
}

/// Compact record retained for recently committed transactions while concurrent peers remain active.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommittedWriteSummary {
    pub tx_id: String,
    pub agent_id: String,
    pub snapshot_lsn: u64,
    pub commit_lsn: u64,
    pub write_set: HashMap<AnchorUri, WriteKind>,
    pub siread_anchors: HashSet<AnchorUri>,
    pub siread_predicates: HashSet<PredicateExpr>,
    pub in_conflicts: HashSet<String>,
    pub out_conflicts: HashSet<String>,
}

/// Cahill SSI lock table and serialization-conflict detector.
#[derive(Debug, Default, Clone)]
pub struct SsiTable {
    pub lock_body_reads: bool,
    /// Set from `ssi.enabled = false`: commits are checked for write-write conflicts only
    /// (plain snapshot isolation) and stale reads never abort them.
    pub snapshot_isolation_only: bool,
    pub committed: Vec<CommittedWriteSummary>,
    pub edges: Vec<RwEdge>,
}

/// Candidate committing transaction view passed to [`SsiTable::validate_commit`].
pub struct CommitCandidate<'a> {
    pub tx_id: &'a str,
    pub snapshot_lsn: u64,
    pub siread_anchors: &'a HashSet<AnchorUri>,
    pub siread_predicates: &'a HashSet<PredicateExpr>,
    pub write_set: &'a HashMap<AnchorUri, WriteKind>,
    pub anchor_ids: &'a HashMap<AnchorUri, String>,
}

impl SsiTable {
    #[must_use]
    pub fn new(lock_body_reads: bool) -> Self {
        Self {
            lock_body_reads,
            snapshot_isolation_only: false,
            committed: Vec::new(),
            edges: Vec::new(),
        }
    }

    /// Evaluates Cahill SSI serializability and First-Committer-Wins WW checks at anchor
    /// and wildcard-predicate granularity.
    ///
    /// Returns `Ok((in_conflicts, out_conflicts))` if serializable, or `Err(ConflictWitness)`
    /// with exact signature/predicate diffs and rebase guidance if a conflict is detected.
    pub fn validate_commit(
        &mut self,
        cand: &CommitCandidate<'_>,
        active_peers: &[(&str, u64, &HashSet<AnchorUri>, &HashSet<PredicateExpr>)],
        snapshot_graph: &PolyglotGraph,
        head_graph: &PolyglotGraph,
    ) -> Result<(HashSet<String>, HashSet<String>), Box<ConflictWitness>> {
        let mut in_conflicts = HashSet::new();
        let mut out_conflicts = HashSet::new();

        // 1. Direct Write-Write check (First-Committer-Wins at anchor granularity;
        //    disjoint anchors inside the SAME physical file never collide!).
        for prev in &self.committed {
            if prev.commit_lsn <= cand.snapshot_lsn {
                continue;
            }
            for (anchor, &kind) in cand.write_set {
                if let Some(&prev_kind) = prev.write_set.get(anchor) {
                    // Two additive appends to a folded table can be checked separately via predicate diff;
                    // direct conflicting mutations to the same anchor abort cleanly.
                    let both_disjoint_additive =
                        kind == WriteKind::AdditiveAppend && prev_kind == WriteKind::AdditiveAppend;
                    if !both_disjoint_additive {
                        let affected = build_affected_boundary(
                            cand.anchor_ids,
                            anchor,
                            snapshot_graph,
                            head_graph,
                        );
                        return Err(Box::new(ConflictWitness {
                            tx_id: cand.tx_id.to_owned(),
                            conflict_kind: ConflictKind::WriteWrite,
                            conflicting_tx: prev.tx_id.clone(),
                            conflicting_lsn: prev.commit_lsn,
                            violated_predicates: Vec::new(),
                            affected_anchors: affected.into_iter().collect(),
                            recommended_action: format!(
                                "Concurrent transaction `{}` already modified `{anchor}` at lsn={}. Call facet_rebase(tx_id='{}') to inspect the 2-way diff.",
                                prev.tx_id, prev.commit_lsn, cand.tx_id
                            ),
                        }));
                    }
                }
            }
        }

        if self.snapshot_isolation_only {
            return Ok((in_conflicts, out_conflicts));
        }

        // 2. Outgoing rw-antidependencies (`cand --rw--> prev`):
        //    did a committed concurrent tx mutate any anchor or predicate in cand's SIREAD set?
        for prev in &self.committed {
            if prev.commit_lsn <= cand.snapshot_lsn {
                continue;
            }
            let (hit_anchors, pred_diffs) = detect_siread_intersection(
                cand.siread_anchors,
                cand.siread_predicates,
                &prev.write_set,
                self.lock_body_reads,
                snapshot_graph,
                head_graph,
            );
            if !hit_anchors.is_empty() || !pred_diffs.is_empty() {
                out_conflicts.insert(prev.tx_id.clone());
                push_unique_edge(
                    &mut self.edges,
                    RwEdge {
                        reader_tx: cand.tx_id.to_owned(),
                        writer_tx: prev.tx_id.clone(),
                        reason: format!(
                            "anchors={}, predicates={}",
                            hit_anchors.len(),
                            pred_diffs.len()
                        ),
                    },
                );

                // Semantic write-skew guard: if `cand` is writing code while a concurrent commit
                // mutated a locked wildcard predicate (e.g. `enum_members(InvoiceStatus)` or
                // `table_columns(billing.invoices)`) or a locked boundary signature, reject
                // immediately with an actionable ConflictWitness so stale contracts never merge!
                if !cand.write_set.is_empty() {
                    let affected: Vec<AffectedBoundaryAnchor> = hit_anchors
                        .iter()
                        .filter_map(|a| {
                            build_affected_boundary(cand.anchor_ids, a, snapshot_graph, head_graph)
                        })
                        .collect();
                    let kind = if !pred_diffs.is_empty() {
                        ConflictKind::PredicateWriteSkew
                    } else if !prev.out_conflicts.is_empty() || !prev.in_conflicts.is_empty() {
                        ConflictKind::DangerousStructure
                    } else {
                        ConflictKind::PredicateWriteSkew
                    };
                    return Err(Box::new(ConflictWitness {
                        tx_id: cand.tx_id.to_owned(),
                        conflict_kind: kind,
                        conflicting_tx: prev.tx_id.clone(),
                        conflicting_lsn: prev.commit_lsn,
                        violated_predicates: pred_diffs,
                        affected_anchors: affected,
                        recommended_action: format!(
                            "Call facet_rebase(tx_id='{}') to refresh invalidated boundary contracts while preserving your non-conflicting staged edits.",
                            cand.tx_id
                        ),
                    }));
                }
            }
        }

        // 3. Incoming rw-antidependencies (`prev --rw--> cand` and `peer --rw--> cand`):
        //    did `cand`'s writes hit any concurrent committed or active tx's SIREAD locks?
        for prev in &self.committed {
            if prev.commit_lsn <= cand.snapshot_lsn {
                continue;
            }
            let (hit_anchors, pred_diffs) = detect_siread_intersection(
                &prev.siread_anchors,
                &prev.siread_predicates,
                cand.write_set,
                self.lock_body_reads,
                snapshot_graph,
                head_graph,
            );
            if !hit_anchors.is_empty() || !pred_diffs.is_empty() {
                in_conflicts.insert(prev.tx_id.clone());
                push_unique_edge(
                    &mut self.edges,
                    RwEdge {
                        reader_tx: prev.tx_id.clone(),
                        writer_tx: cand.tx_id.to_owned(),
                        reason: format!("incoming_rw:{}", prev.tx_id),
                    },
                );

                // Cahill Case B: `W --rw--> prev --rw--> cand` where `prev` already committed!
                if !prev.in_conflicts.is_empty() {
                    return Err(Box::new(ConflictWitness {
                        tx_id: cand.tx_id.to_owned(),
                        conflict_kind: ConflictKind::DangerousStructure,
                        conflicting_tx: prev.tx_id.clone(),
                        conflicting_lsn: prev.commit_lsn,
                        violated_predicates: pred_diffs,
                        affected_anchors: Vec::new(),
                        recommended_action: format!(
                            "Cahill SSI dangerous structure detected via pivot `{}`. Call facet_rebase(tx_id='{}').",
                            prev.tx_id, cand.tx_id
                        ),
                    }));
                }
            }
        }

        // Record incoming rw-edges from still-active peers so future commits detect Case A/B pivots.
        for &(peer_tx, _peer_lsn, peer_anchors, peer_preds) in active_peers {
            if peer_tx == cand.tx_id {
                continue;
            }
            let (hit_anchors, pred_diffs) = detect_siread_intersection(
                peer_anchors,
                peer_preds,
                cand.write_set,
                self.lock_body_reads,
                snapshot_graph,
                head_graph,
            );
            if !hit_anchors.is_empty() || !pred_diffs.is_empty() {
                in_conflicts.insert(peer_tx.to_owned());
                push_unique_edge(
                    &mut self.edges,
                    RwEdge {
                        reader_tx: peer_tx.to_owned(),
                        writer_tx: cand.tx_id.to_owned(),
                        reason: format!("peer_siread_tripped:{peer_tx}"),
                    },
                );
            }
        }

        // 4. Cahill Case A: `cand` itself is the pivot (`U --rw--> cand --rw--> V`)!
        if !in_conflicts.is_empty() && !out_conflicts.is_empty() {
            let conflicting = out_conflicts
                .iter()
                .next()
                .cloned()
                .unwrap_or_else(|| "concurrent_tx".to_owned());
            return Err(Box::new(ConflictWitness {
                tx_id: cand.tx_id.to_owned(),
                conflict_kind: ConflictKind::DangerousStructure,
                conflicting_tx: conflicting.clone(),
                conflicting_lsn: self
                    .committed
                    .iter()
                    .find(|c| c.tx_id == conflicting)
                    .map_or(0, |c| c.commit_lsn),
                violated_predicates: Vec::new(),
                affected_anchors: Vec::new(),
                recommended_action: format!(
                    "Cahill SSI pivot cycle avoided. Call facet_rebase(tx_id='{}') and retry commit.",
                    cand.tx_id
                ),
            }));
        }

        Ok((in_conflicts, out_conflicts))
    }

    /// Computes which active peer transactions had any `SIREAD` anchor or predicate tripped by
    /// a newly committed write set (used to emit proactive MCP `notifications/resources/updated`).
    #[must_use]
    pub fn find_impacted_peers(
        &self,
        committer_tx: &str,
        write_set: &HashMap<AnchorUri, WriteKind>,
        active_peers: &[(&str, &HashSet<AnchorUri>, &HashSet<PredicateExpr>)],
        before_graph: &PolyglotGraph,
        after_graph: &PolyglotGraph,
    ) -> Vec<(String, Vec<AnchorUri>, Vec<PredicateDiff>)> {
        let mut impacted = Vec::new();
        for &(peer_tx, peer_anchors, peer_preds) in active_peers {
            if peer_tx == committer_tx {
                continue;
            }
            let (hit_anchors, pred_diffs) = detect_siread_intersection(
                peer_anchors,
                peer_preds,
                write_set,
                self.lock_body_reads,
                before_graph,
                after_graph,
            );
            if !hit_anchors.is_empty() || !pred_diffs.is_empty() {
                impacted.push((peer_tx.to_owned(), hit_anchors, pred_diffs));
            }
        }
        impacted
    }

    /// Reaps committed SSI metadata older than `min_active_lsn`, then drops every rw-edge
    /// with an endpoint that is neither an active transaction nor still in the committed window.
    pub fn gc_before(&mut self, min_active_lsn: u64, active_txs: &HashSet<&str>) {
        self.committed.retain(|c| c.commit_lsn >= min_active_lsn);
        let committed: HashSet<&str> = self.committed.iter().map(|c| c.tx_id.as_str()).collect();
        self.edges.retain(|e| {
            [e.reader_tx.as_str(), e.writer_tx.as_str()]
                .iter()
                .all(|tx| active_txs.contains(tx) || committed.contains(tx))
        });
    }

    /// Drops the rw-edges in which `tx_id` is the reader. Called when the transaction's
    /// snapshot advances to `HEAD`, which makes its earlier stale reads obsolete.
    pub fn forget_reads_of(&mut self, tx_id: &str) {
        self.edges.retain(|e| e.reader_tx != tx_id);
    }
}

/// Records `edge` unless the same reader/writer pair is already present, so retried commits
/// do not grow the edge list.
fn push_unique_edge(edges: &mut Vec<RwEdge>, edge: RwEdge) {
    let known = edges
        .iter()
        .any(|e| e.reader_tx == edge.reader_tx && e.writer_tx == edge.writer_tx);
    if !known {
        edges.push(edge);
    }
}

fn detect_siread_intersection(
    siread_anchors: &HashSet<AnchorUri>,
    siread_predicates: &HashSet<PredicateExpr>,
    write_set: &HashMap<AnchorUri, WriteKind>,
    lock_body_reads: bool,
    old_graph: &PolyglotGraph,
    new_graph: &PolyglotGraph,
) -> (Vec<AnchorUri>, Vec<PredicateDiff>) {
    let mut hit_anchors = Vec::new();
    for (written_anchor, &kind) in write_set {
        let trips_boundary = lock_body_reads
            || matches!(
                kind,
                WriteKind::ContractMutation | WriteKind::AdditiveAppend | WriteKind::Delete
            );
        if trips_boundary && siread_anchors.contains(written_anchor) {
            hit_anchors.push(written_anchor.clone());
        }
    }

    let mut pred_diffs = Vec::new();
    for pred in siread_predicates {
        // Check if write_set touched the predicate's underlying anchor or domain.
        let touched = match pred {
            PredicateExpr::EnumMembers { anchor } | PredicateExpr::InterfaceFields { anchor } => {
                write_set.contains_key(anchor)
            }
            PredicateExpr::TableColumns { table } => write_set
                .keys()
                .any(|a| a.selector() == format!("table:{table}")),
            PredicateExpr::I18nPrefix { prefix } => {
                let stem = prefix.trim_end_matches('*');
                write_set.keys().any(|a| a.selector().contains(stem))
            }
            PredicateExpr::RouteTable { .. } => true,
            PredicateExpr::ModuleExports { module_path } => {
                write_set.keys().any(|a| a.path().starts_with(module_path))
            }
        };

        if !touched {
            continue;
        }

        let old_members: HashSet<&String> = old_graph
            .predicates
            .get(pred)
            .map(|v| v.iter().collect())
            .unwrap_or_default();
        let new_members: HashSet<&String> = new_graph
            .predicates
            .get(pred)
            .map(|v| v.iter().collect())
            .unwrap_or_default();

        let mut added: Vec<String> = new_members
            .difference(&old_members)
            .map(|s| (*s).clone())
            .collect();
        let mut removed: Vec<String> = old_members
            .difference(&new_members)
            .map(|s| (*s).clone())
            .collect();
        added.sort();
        removed.sort();

        if !added.is_empty() || !removed.is_empty() {
            pred_diffs.push(PredicateDiff {
                predicate: pred.to_string(),
                added_members: added,
                removed_members: removed,
            });
            if let PredicateExpr::EnumMembers { anchor }
            | PredicateExpr::InterfaceFields { anchor } = pred
            {
                if !hit_anchors.contains(anchor) {
                    hit_anchors.push(anchor.clone());
                }
            }
        }
    }

    (hit_anchors, pred_diffs)
}

fn build_affected_boundary(
    anchor_ids: &HashMap<AnchorUri, String>,
    anchor: &AnchorUri,
    old_graph: &PolyglotGraph,
    new_graph: &PolyglotGraph,
) -> Option<AffectedBoundaryAnchor> {
    let old_node = old_graph.nodes.get(anchor);
    let new_node = new_graph.nodes.get(anchor);
    let prev_sig = old_node.map_or("", |n| n.signature_stub.as_str());
    let curr_sig = new_node.map_or("", |n| n.signature_stub.as_str());
    let diff = TextDiff::from_lines(prev_sig, curr_sig);
    let mut sig_diff = String::new();
    for change in diff.iter_all_changes() {
        let sign = match change.tag() {
            similar::ChangeTag::Delete => "- ",
            similar::ChangeTag::Insert => "+ ",
            similar::ChangeTag::Equal => "  ",
        };
        sig_diff.push_str(sign);
        sig_diff.push_str(change.value());
    }

    Some(AffectedBoundaryAnchor {
        id: anchor_ids
            .get(anchor)
            .cloned()
            .unwrap_or_else(|| anchor.selector().to_owned()),
        anchor: anchor.clone(),
        previous_hash: old_node
            .map(|n| n.hash.clone())
            .unwrap_or_else(|| StructuralHash::from_str_content("")),
        current_hash: new_node
            .map(|n| n.hash.clone())
            .unwrap_or_else(|| StructuralHash::from_str_content("")),
        signature_diff: sig_diff.trim_end().to_owned(),
    })
}

/// Helper to summarize active locks for `facet locks` / `facet ui`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LockSummary {
    pub active_edges: Vec<RwEdge>,
    pub committed_window: usize,
    pub predicates_by_tx: BTreeMap<String, Vec<String>>,
}
