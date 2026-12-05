use facet_core::{AccessMode, AnchorUri, PredicateExpr, SliceReason};
use facet_cst::{ParsedFile, SymbolKind};
use facet_policy::PolicyEngine;
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet};

use crate::index::{package_prefix, EdgeKind, GraphNode, PolyglotGraph};

/// Parameters controlling causal slice compilation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SliceRequest {
    pub target: String,
    pub depth: usize,
    pub token_budget: usize,
    pub include_callers: bool,
    pub include_tests: bool,
    pub agent_role: Option<String>,
}

impl Default for SliceRequest {
    fn default() -> Self {
        Self {
            target: String::new(),
            depth: 2,
            token_budget: 4000,
            include_callers: false,
            include_tests: true,
            agent_role: None,
        }
    }
}

/// Planned anchor entry inside a [`SlicePlan`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SlicePlanEntry {
    pub id: String,
    pub anchor: AnchorUri,
    pub access_mode: AccessMode,
    pub reason: SliceReason,
    pub use_stub: bool,
    pub token_cost: usize,
}

/// Connected node omitted solely due to hard `token_budget` exhaustion (explicit frontier).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OmittedFrontierItem {
    pub anchor: AnchorUri,
    pub reason: String,
    pub token_cost: usize,
}

/// Reference observed inside a sliced anchor that the static linker could not resolve
/// (e.g. dynamic dispatch, ambiguous symbol, missing schema/route, or broken local import).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct UnresolvedReference {
    pub from_anchor: AnchorUri,
    pub kind: String,
    pub target: String,
    pub reason: String,
}

/// Deterministic, token-budgeted vertical slice plan ready for `facet-lens::project`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SlicePlan {
    pub target: String,
    pub entries: Vec<SlicePlanEntry>,
    pub predicates: Vec<PredicateExpr>,
    pub omitted_frontier: Vec<OmittedFrontierItem>,
    #[serde(default)]
    pub unresolved_refs: Vec<UnresolvedReference>,
    /// Files behind non-stub anchors whose references could not be checked at all (the file
    /// could not be read or parsed). Empty means `unresolved_refs` is complete for the slice.
    #[serde(default)]
    pub unresolved_unchecked: Vec<String>,
    pub tokens_used: usize,
    pub token_budget: usize,
    pub physical_files_touched: usize,
    pub physical_lines_total: usize,
    pub physical_tokens_total: usize,
}

/// Runs the Weighted Priority-Queue Causal Slicer (`05-polyglot-graph-and-slicing.md`),
/// supporting single targets or comma/semicolon-separated multi-seed targets
/// (e.g. `"addTaxId, job:billing.tax-id-verify, sql:billing.tax_ids"`).
#[must_use]
pub fn plan_slice(graph: &PolyglotGraph, policy: &PolicyEngine, req: &SliceRequest) -> SlicePlan {
    plan_slice_from_seeds(graph, policy, req, resolve_request_seeds(graph, req))
}

/// The seed anchors `req.target` names: those of each of its comma- or semicolon-separated
/// parts, in order and without repeats.
#[must_use]
pub fn resolve_request_seeds(graph: &PolyglotGraph, req: &SliceRequest) -> Vec<AnchorUri> {
    let mut seeds = Vec::new();
    let mut seen = HashSet::new();
    let parts: Vec<&str> = if req.target.contains(',') || req.target.contains(';') {
        req.target
            .split([',', ';'])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect()
    } else {
        vec![req.target.as_str()]
    };
    for part in parts {
        for seed in graph.resolve_target_seeds(part) {
            if seen.insert(seed.clone()) {
                seeds.push(seed);
            }
        }
    }
    seeds
}

/// Runs the causal slicer starting from an explicit set of pre-resolved seed anchors
/// (used by multi-seed mounts and `facet slice --diff [ref]`).
#[must_use]
pub fn plan_slice_from_seeds(
    graph: &PolyglotGraph,
    policy: &PolicyEngine,
    req: &SliceRequest,
    seeds: Vec<AnchorUri>,
) -> SlicePlan {
    plan_from_seeds(graph, policy, req, seeds, false)
}

/// The slice [`plan_slice_from_seeds`] plans, as an outline: every anchor is shown by its
/// signature alone and read-only, so the same budget covers many more of them. An agent reads
/// the outline to find its way, then mounts or patches the few anchors it changes.
#[must_use]
pub fn plan_outline_from_seeds(
    graph: &PolyglotGraph,
    policy: &PolicyEngine,
    req: &SliceRequest,
    seeds: Vec<AnchorUri>,
) -> SlicePlan {
    plan_from_seeds(graph, policy, req, seeds, true)
}

fn plan_from_seeds(
    graph: &PolyglotGraph,
    policy: &PolicyEngine,
    req: &SliceRequest,
    seeds: Vec<AnchorUri>,
    outline: bool,
) -> SlicePlan {
    let max_cost = (req.depth as u32).saturating_mul(10).max(10);

    // Weighted Dijkstra traversal: (Reverse(cost), depth_hops, anchor_uri_string)
    let mut best_cost: HashMap<AnchorUri, (u32, usize, SliceReason)> = HashMap::new();
    let mut heap: BinaryHeap<(Reverse<u32>, usize, AnchorUri)> = BinaryHeap::new();

    for seed in &seeds {
        if graph.nodes.contains_key(seed) {
            best_cost.insert(seed.clone(), (0, 0, SliceReason::Target));
            heap.push((Reverse(0), 0, seed.clone()));
        }
    }

    while let Some((Reverse(cost), hops, current)) = heap.pop() {
        if best_cost
            .get(&current)
            .is_some_and(|&(recorded, _, _)| cost > recorded)
        {
            continue;
        }
        if hops > req.depth {
            continue;
        }

        // Traverse forward dependencies (callees, types, SQL tables, RLS policies, i18n keys).
        if let Some(fwd_edges) = graph.forward.get(&current) {
            for edge in fwd_edges.iter() {
                if !graph.nodes.contains_key(&edge.to) {
                    continue;
                }
                let next_cost = cost.saturating_add(edge.weight);
                // Always traverse GOVERNS_TABLE regardless of depth cap so RLS policies never drop.
                let is_mandatory_policy = edge.kind == EdgeKind::GovernsTable;
                if !is_mandatory_policy && next_cost > max_cost + 10 {
                    continue;
                }
                let reason = edge_kind_to_reason(edge.kind);
                let better = best_cost
                    .get(&edge.to)
                    .is_none_or(|&(old, _, _)| next_cost < old);
                if better {
                    best_cost.insert(edge.to.clone(), (next_cost, hops + 1, reason));
                    heap.push((Reverse(next_cost), hops + 1, edge.to.clone()));
                }
            }
        }

        // Traverse reverse edges for TESTS_SUBJECT (always when include_tests) and optional callers.
        if let Some(rev_edges) = graph.reverse.get(&current) {
            for edge in rev_edges.iter() {
                if !graph.nodes.contains_key(&edge.from) {
                    continue;
                }
                let allow = match edge.kind {
                    EdgeKind::TestsSubject => req.include_tests && hops == 0,
                    EdgeKind::GovernsTable => true,
                    EdgeKind::DefinesContract => hops <= 1,
                    EdgeKind::QueriesTable => {
                        seeds.len() == 1
                            && hops == 0
                            && graph.nodes.get(&current).is_some_and(|n| {
                                matches!(n.kind, SymbolKind::SchemaModel | SymbolKind::SqlTable)
                            })
                    }
                    // When slicing an EventSchema, EventConsumer, or JobHandler seed, always pull
                    // its direct publishers/enqueuers so the full async causal flow is visible!
                    EdgeKind::PublishesEvent | EdgeKind::EnqueuesJob => {
                        hops == 0
                            && graph.nodes.get(&current).is_some_and(|n| {
                                matches!(
                                    n.kind,
                                    SymbolKind::EventSchema
                                        | SymbolKind::EventConsumer
                                        | SymbolKind::JobHandler
                                )
                            })
                    }
                    EdgeKind::Calls | EdgeKind::ReferencesType | EdgeKind::CallsApi => {
                        req.include_callers && hops == 0
                    }
                    _ => false,
                };
                if !allow {
                    continue;
                }
                let next_cost = cost.saturating_add(edge.weight);
                let reason = match edge.kind {
                    EdgeKind::TestsSubject => SliceReason::Test,
                    EdgeKind::GovernsTable => SliceReason::Policy,
                    EdgeKind::DefinesContract => SliceReason::Schema,
                    _ => SliceReason::Caller,
                };
                let better = best_cost
                    .get(&edge.from)
                    .is_none_or(|&(old, _, _)| next_cost < old);
                if better {
                    best_cost.insert(edge.from.clone(), (next_cost, hops + 1, reason));
                    heap.push((Reverse(next_cost), hops + 1, edge.from.clone()));
                }
            }
        }
    }

    // Order the candidates for packing into the budget. First what the target cannot be read
    // without (the target itself and the policies that govern it), then the cross-layer
    // contracts it touches (tables, schemas, i18n keys). The code it depends on follows by
    // how close it sits: direct before transitive, the target's own file before its package
    // before the rest of the repository, types before callees before tests, small before
    // large. Callers and everything else come last.
    let seed_files: HashSet<&str> = seeds.iter().map(AnchorUri::path).collect();
    let seed_packages: HashSet<&str> = seed_files.iter().map(|path| package_prefix(path)).collect();
    let mut candidates: Vec<(PackingRank, u32, usize, AnchorUri, SliceReason)> = best_cost
        .into_iter()
        .map(|(anchor, (cost, hops, reason))| {
            let rank = match reason {
                SliceReason::Target | SliceReason::Policy => PackingRank::first(0, cost),
                SliceReason::Schema | SliceReason::I18n => PackingRank::first(1, cost),
                SliceReason::Type | SliceReason::Callee | SliceReason::Test => PackingRank {
                    tier: 2,
                    transitive: hops > 1,
                    distance: if seed_files.contains(anchor.path()) {
                        0
                    } else if seed_packages.contains(package_prefix(anchor.path())) {
                        1
                    } else {
                        2
                    },
                    kind: match reason {
                        SliceReason::Type => 0,
                        SliceReason::Callee => 1,
                        _ => 2,
                    },
                    cost,
                    tokens: graph.nodes.get(&anchor).map_or(0, |n| n.token_cost_full),
                },
                _ => PackingRank::first(3, cost),
            };
            (rank, cost, hops, anchor, reason)
        })
        .collect();
    candidates.sort_by(|a, b| a.0.cmp(&b.0).then(a.3.cmp(&b.3)));

    // Budget packing with graceful Tier-C boundary stub downgrade + explicit omitted frontier.
    let budget = req.token_budget.max(500);
    let stub_threshold =
        (budget as f64 * policy.config().slicing.stub_downgrade_threshold) as usize;
    // A tenth of the budget is kept for the lines that open the document: what it is, the
    // predicates it locks, what was left out and what could not be followed.
    let room = budget - budget / 10;
    let mut tokens_used = 0usize;
    let mut selected: Vec<(AnchorUri, AccessMode, SliceReason, bool, usize)> = Vec::new();
    let mut omitted = Vec::new();
    let mut locked_predicates: BTreeSet<PredicateExpr> = BTreeSet::new();
    // The translation keys of one catalogue are shown as one block, framed once.
    let mut framed_catalogues: HashSet<String> = HashSet::new();

    for (_tier, cost, hops, anchor, reason) in candidates {
        let Some(node) = graph.nodes.get(&anchor) else {
            continue;
        };

        // Determine requested base mode before policy strictest-wins filter.
        let base_mode = if hops > req.depth || cost > max_cost {
            AccessMode::ReadonlyBoundary
        } else if node.kind == SymbolKind::SqlPolicy {
            AccessMode::ReadonlyPolicy
        } else if node.kind == SymbolKind::SqlTable {
            AccessMode::WritableAdditive
        } else {
            AccessMode::Writable
        };

        let eval = policy.evaluate_anchor(&anchor, req.agent_role.as_deref(), base_mode);
        if !eval.access_mode.is_visible() {
            continue; // [forbidden] anchors never enter slices or frontiers.
        }

        let remaining = room.saturating_sub(tokens_used);
        let in_framed_catalogue =
            node.kind == SymbolKind::I18nKey && framed_catalogues.contains(anchor.path());
        let framing = if in_framed_catalogue {
            // One more key named on the line that opens its catalogue.
            facet_core::estimate_tokens(&format!(",{}", node.name))
        } else {
            framing_tokens(graph, node, eval.access_mode, reason)
        };
        // A translation key is shown as one line of its catalogue's block, under its whole
        // name, whatever it looks like in the catalogue.
        let (cost_full, cost_stub) = if node.kind == SymbolKind::I18nKey {
            let line = facet_core::estimate_tokens(&format!("  {},\n", node.signature_stub));
            (line, line)
        } else {
            (node.token_cost_full, node.token_cost_stub)
        };
        let is_mandatory = matches!(reason, SliceReason::Target | SliceReason::Policy);
        let prefer_stub = outline
            || eval.access_mode == AccessMode::ReadonlyBoundary
            || (!is_mandatory && remaining < stub_threshold && cost_stub < cost_full);

        let (final_mode, use_stub, tok_cost) = if prefer_stub {
            if !is_mandatory && cost_stub + framing > remaining {
                omitted.push(OmittedFrontierItem {
                    anchor: anchor.clone(),
                    reason: reason.to_string(),
                    token_cost: cost_stub,
                });
                continue;
            }
            let m = eval.access_mode.strictest(AccessMode::ReadonlyBoundary);
            (m, true, cost_stub)
        } else if !is_mandatory && cost_full + framing > remaining {
            if cost_stub + framing <= remaining {
                (
                    eval.access_mode.strictest(AccessMode::ReadonlyBoundary),
                    true,
                    cost_stub,
                )
            } else {
                omitted.push(OmittedFrontierItem {
                    anchor: anchor.clone(),
                    reason: reason.to_string(),
                    token_cost: cost_full,
                });
                continue;
            }
        } else {
            (eval.access_mode, false, cost_full)
        };

        tokens_used += tok_cost + framing;
        if node.kind == SymbolKind::I18nKey {
            framed_catalogues.insert(anchor.path().to_owned());
        }

        // Collect structural wildcard SIREAD predicates implied by this anchor.
        match node.kind {
            SymbolKind::SqlTable => {
                locked_predicates.insert(PredicateExpr::TableColumns {
                    table: node.name.clone(),
                });
            }
            SymbolKind::Enum => {
                locked_predicates.insert(PredicateExpr::EnumMembers {
                    anchor: anchor.clone(),
                });
            }
            SymbolKind::I18nKey => {
                if let Some((prefix, _)) = node.name.split_once('.') {
                    locked_predicates.insert(PredicateExpr::I18nPrefix {
                        prefix: format!("{prefix}.*"),
                    });
                }
            }
            _ => {}
        }

        selected.push((anchor, final_mode, reason, use_stub, tok_cost));
    }

    // Sort selected anchors in canonical bottom-up attention order (`Schema -> Policy -> i18n -> Type -> Target -> Callee -> Tests`).
    selected.sort_by(|a, b| {
        a.2.render_rank()
            .cmp(&b.2.render_rank())
            .then(a.0.cmp(&b.0))
    });

    // Compute physical footprint baseline across touched files (for instant compression metrics!).
    let mut physical_files: HashSet<String> = HashSet::new();
    for (anchor, _, _, _, _) in &selected {
        if let Some(node) = graph.nodes.get(anchor) {
            if node.kind == SymbolKind::SqlTable {
                // A table is read from the migrations that make it: from the one that creates
                // it to the last one that changes it. The rest of the directory is not part
                // of what somebody would have had to read.
                let range = node.folded_range.as_deref().unwrap_or(&node.file_path);
                let (first, last) = range.split_once("..").unwrap_or((range, range));
                let applied = &graph.sql_catalog.migration_files;
                let from = applied.iter().position(|m| m == first);
                let to = applied.iter().position(|m| m == last);
                match (from, to) {
                    (Some(from), Some(to)) if from <= to => {
                        let dir_prefix = format!("{}/", anchor.path().trim_end_matches('/'));
                        for m in &applied[from..=to] {
                            if m.starts_with(&dir_prefix) {
                                physical_files.insert(m.clone());
                            }
                        }
                    }
                    _ => {
                        physical_files.insert(node.file_path.clone());
                    }
                }
            } else {
                physical_files.insert(node.file_path.clone());
            }
        }
    }
    let mut physical_lines_total = 0usize;
    let mut physical_tokens_total = 0usize;
    for path in &physical_files {
        if let Some(&(lines, toks)) = graph.file_stats.get(path) {
            physical_lines_total += lines;
            physical_tokens_total += toks;
        } else if let Some(content) = graph.files.get(path) {
            physical_lines_total += content.lines().count();
            physical_tokens_total += facet_core::estimate_tokens(content);
        }
    }

    // Report what the linker could not resolve inside every fully shown anchor. A graph
    // restored from the warm cache keeps no parse records, so the files behind the slice are
    // parsed on demand; a file that cannot be checked is named instead of silently skipped.
    let mut unresolved_set: BTreeSet<UnresolvedReference> = BTreeSet::new();
    let mut unchecked_files: BTreeSet<String> = BTreeSet::new();
    let mut parsed_on_demand: BTreeMap<String, Option<ParsedFile>> = BTreeMap::new();
    for (anchor, _, _, use_stub, _) in &selected {
        if *use_stub {
            continue;
        }
        let path = anchor.path();
        // Folded SQL tables and policies are virtual: no single file defines them.
        let is_physical = graph
            .nodes
            .get(anchor)
            .is_some_and(|node| node.file_path == path);
        if !is_physical {
            continue;
        }
        let parsed = match graph.parsed_files.get(path) {
            Some(pf) => Some(pf.as_ref()),
            None => parsed_on_demand
                .entry(path.to_owned())
                .or_insert_with(|| {
                    let source = graph.read_file_text(path)?;
                    facet_cst::parse_file(path, &source).ok()
                })
                .as_ref(),
        };
        match parsed {
            Some(pf) => unresolved_set.extend(graph.unresolved_refs_in(pf, anchor, policy)),
            None => {
                unchecked_files.insert(path.to_owned());
            }
        }
    }

    let entries = selected
        .into_iter()
        .enumerate()
        .map(
            |(idx, (anchor, access_mode, reason, use_stub, token_cost))| SlicePlanEntry {
                id: format!("a{}", idx + 1),
                anchor,
                access_mode,
                reason,
                use_stub,
                token_cost,
            },
        )
        .collect();

    let mut plan = SlicePlan {
        target: req.target.clone(),
        entries,
        predicates: locked_predicates.into_iter().collect(),
        omitted_frontier: omitted,
        unresolved_refs: unresolved_set.into_iter().collect(),
        unresolved_unchecked: unchecked_files.into_iter().collect(),
        tokens_used,
        token_budget: budget,
        physical_files_touched: physical_files.len(),
        physical_lines_total,
        physical_tokens_total,
    };
    // A slice costs what its document costs: the anchors, and the lines that open it.
    plan.tokens_used += opening_tokens(&plan);
    plan
}

/// The notes a slice document opens with: the closest of what did not fit its budget, and
/// what the linker could not follow or could not check. `None` when there is nothing to say.
#[must_use]
pub fn slice_notes(plan: &SlicePlan) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if !plan.omitted_frontier.is_empty() {
        let mut items: Vec<String> = plan
            .omitted_frontier
            .iter()
            .take(8)
            .map(|o| format!("{} ({} tok)", o.anchor, o.token_cost))
            .collect();
        if plan.omitted_frontier.len() > 8 {
            items.push(format!("(+{} more)", plan.omitted_frontier.len() - 8));
        }
        parts.push(format!("omitted_frontier=[{}]", items.join(", ")));
    }
    if !plan.unresolved_refs.is_empty() {
        let mut items: Vec<String> = plan
            .unresolved_refs
            .iter()
            .take(12)
            .map(|u| format!("{}:{} ({})", u.kind, u.target, u.reason))
            .collect();
        if plan.unresolved_refs.len() > 12 {
            items.push(format!("(+{} more)", plan.unresolved_refs.len() - 12));
        }
        parts.push(format!("unresolved_refs=[{}]", items.join(", ")));
    }
    if !plan.unresolved_unchecked.is_empty() {
        parts.push(format!(
            "unresolved_unchecked=[{}]",
            plan.unresolved_unchecked.join(", ")
        ));
    }
    (!parts.is_empty()).then(|| parts.join("; "))
}

/// What the lines that open a slice document cost: what the slice is, the predicates it
/// locks, and its notes.
fn opening_tokens(plan: &SlicePlan) -> usize {
    let mut opening = format!(
        "/// FACET SLICE slc_000000000000 lsn=0000 tx=tx_00000000000000000000000000 target={:?} tokens=0000/0000 mode=interactive\n",
        plan.target
    );
    if !plan.predicates.is_empty() {
        let predicates: Vec<String> = plan.predicates.iter().map(ToString::to_string).collect();
        opening.push_str(&format!("/// PREDICATES: {}\n", predicates.join(", ")));
    }
    if let Some(notes) = slice_notes(plan) {
        opening.push_str(&format!("/// NOTES: {notes}\n"));
    }
    facet_core::estimate_tokens(&opening)
}

/// What the lines that open and close an anchor in a slice cost, in tokens: its address,
/// mode, hash, id, reason, lines, what it folds and its callers, then the line that ends
/// it. A slice is sent with them, so its budget counts them.
fn framing_tokens(
    graph: &PolyglotGraph,
    node: &GraphNode,
    mode: AccessMode,
    reason: SliceReason,
) -> usize {
    let anchor = &node.anchor;
    let folded = match &node.folded_range {
        Some(folded) => format!(" @folded({folded})"),
        None => String::new(),
    };
    // The callers are named as the document names them.
    let callers = match (graph.caller_count(anchor), graph.caller_sample(anchor, 3)) {
        (0, _) => String::new(),
        (count, Some(sample)) => format!(" @callers({count}, {sample:?})"),
        (count, None) => format!(" @callers({count})"),
    };
    let framed = format!(
        "\n/// @anchor({anchor}) [{mode}] @hash(000000000000) @id(a00) @reason({reason}) @lines(000-000){folded}{callers}\n/// @end(a00)\n"
    );
    facet_core::estimate_tokens(&framed)
}

/// What one physical file behind a slice contains: the anchors the slice shows and the names
/// of the ones it leaves out, so a reader knows what else is there without opening the file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileOutline {
    pub path: String,
    pub lines: usize,
    pub tokens: usize,
    /// Selectors of this file's anchors that are part of the slice, in source order.
    pub in_slice: Vec<String>,
    /// Selectors of this file's other anchors, in source order, capped at the requested size.
    pub not_in_slice: Vec<String>,
    /// How many anchors of this file are outside the slice in total.
    pub not_in_slice_total: usize,
}

/// Builds a [`FileOutline`] for every physical file that `plan` draws an anchor from, listing
/// at most `max_siblings` of the anchors each file has outside the slice.
#[must_use]
pub fn file_outlines(
    graph: &PolyglotGraph,
    plan: &SlicePlan,
    max_siblings: usize,
) -> Vec<FileOutline> {
    let in_slice: HashSet<&AnchorUri> = plan.entries.iter().map(|e| &e.anchor).collect();
    // Folded SQL tables and policies are virtual and belong to no single file.
    let paths: BTreeSet<&str> = plan
        .entries
        .iter()
        .filter_map(|entry| graph.nodes.get(&entry.anchor))
        .filter(|node| node.anchor.path() == node.file_path)
        .map(|node| node.file_path.as_str())
        .collect();
    if paths.is_empty() {
        return Vec::new();
    }

    paths
        .into_iter()
        .map(|path| {
            let mut nodes: Vec<&crate::index::GraphNode> = graph
                .nodes_in_file(path)
                .filter(|node| node.anchor.path() == node.file_path)
                .collect();
            nodes.sort_by_key(|n| (n.byte_span.start, Reverse(n.byte_span.end)));
            let (inside, outside): (Vec<_>, Vec<_>) = nodes
                .into_iter()
                .partition(|n| in_slice.contains(&n.anchor));
            let (lines, tokens) = graph.file_stats.get(path).copied().unwrap_or_else(|| {
                graph.files.get(path).map_or((0, 0), |content| {
                    (
                        content.lines().count(),
                        facet_core::estimate_tokens(content),
                    )
                })
            });
            let selector = |n: &&crate::index::GraphNode| n.anchor.selector().to_owned();
            FileOutline {
                path: path.to_owned(),
                lines,
                tokens,
                in_slice: inside.iter().map(selector).collect(),
                not_in_slice: outside.iter().take(max_siblings).map(selector).collect(),
                not_in_slice_total: outside.len(),
            }
        })
        .collect()
}

/// Where a candidate stands in line for the token budget; lower is packed first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct PackingRank {
    tier: u8,
    /// Reached through another dependency rather than used by a target directly.
    transitive: bool,
    /// 0 in a target's file, 1 in a target's package, 2 elsewhere.
    distance: u8,
    /// 0 type, 1 callee, 2 test.
    kind: u8,
    cost: u32,
    tokens: usize,
}

impl PackingRank {
    /// A rank for tiers ordered by causal cost alone.
    const fn first(tier: u8, cost: u32) -> Self {
        Self {
            tier,
            transitive: false,
            distance: 0,
            kind: 0,
            cost,
            tokens: 0,
        }
    }
}

fn edge_kind_to_reason(kind: EdgeKind) -> SliceReason {
    match kind {
        EdgeKind::Calls
        | EdgeKind::HandlesRoute
        | EdgeKind::PublishesEvent
        | EdgeKind::ConsumesEvent
        | EdgeKind::EnqueuesJob
        | EdgeKind::CallsApi => SliceReason::Callee,
        EdgeKind::ReferencesType => SliceReason::Type,
        EdgeKind::QueriesTable | EdgeKind::DefinesContract => SliceReason::Schema,
        EdgeKind::GovernsTable => SliceReason::Policy,
        EdgeKind::UsesI18nKey => SliceReason::I18n,
        EdgeKind::TestsSubject => SliceReason::Test,
    }
}

#[cfg(test)]
mod tests {
    use super::{plan_slice, SliceRequest};
    use crate::PolyglotGraph;
    use facet_cst::SymbolKind;
    use facet_policy::{FacetConfig, PolicyEngine};
    use std::collections::BTreeMap;

    #[test]
    fn slices_chained_route_through_di_factory_to_sql_rls_and_nested_i18n() {
        let mut files = BTreeMap::new();
        files.insert(
            "modules/billing/db/migrations/0001_init.sql".to_owned(),
            r#"CREATE TABLE billing.tax_ids (
  id uuid PRIMARY KEY,
  tenant_id uuid NOT NULL,
  value text NOT NULL
);
ALTER TABLE billing.tax_ids ENABLE ROW LEVEL SECURITY;
ALTER TABLE billing.tax_ids FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON billing.tax_ids
  USING (tenant_id = current_setting('app.tenant_id', true)::uuid);
"#
            .to_owned(),
        );
        files.insert(
            "modules/billing/messages/ar.json".to_owned(),
            r#"{
  "billing": {
    "errors": {
      "tax_id": {
        "not_found": "الرقم الضريبي غير موجود"
      }
    }
  }
}
"#
            .to_owned(),
        );
        files.insert(
            "modules/billing/messages/en.json".to_owned(),
            r#"{
  "billing": {
    "errors": {
      "tax_id": {
        "not_found": "Tax ID not found."
      }
    }
  }
}
"#
            .to_owned(),
        );
        files.insert(
            "modules/other/db/migrations/0001_init.sql".to_owned(),
            "CREATE TABLE other.payments (id uuid PRIMARY KEY);\n".to_owned(),
        );
        files.insert(
            "modules/billing/api/services/accounts.ts".to_owned(),
            r#"export function createAccountsService(runtime: any) {
  return {
    async addTaxId(ctx: any, body: any) {
      return runtime.db.insertInto('tax_ids').values(body).execute()
    },
    async deleteTaxId(ctx: any, id: string) {
      const res = await runtime.db.deleteFrom('tax_ids').where('id', '=', id).execute()
      const _unused = runtime.db.selectFrom('payments').execute()
      if (!res) throw billingError('billing.tax_id.not_found')
    },
  }
}
"#
            .to_owned(),
        );
        files.insert(
            "modules/billing/api/routes/console.ts".to_owned(),
            r#"export const consoleRoutes = moduleRoutes(manifest, 'console')
  .post('/account/tax-ids', async ({ ctx, body, services }) => services.accounts.addTaxId(ctx, body))
  .delete(
    '/account/tax-ids/:id',
    async ({ ctx, params, services }) => services.accounts.deleteTaxId(ctx, params.id),
    { errors: routeErrors('billing.tax_id.not_found') },
  )
"#
            .to_owned(),
        );

        let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
        let graph = PolyglotGraph::build_from_files(files, &policy).expect("graph");

        let plan = plan_slice(
            &graph,
            &policy,
            &SliceRequest {
                target: "DELETE /account/tax-ids/:id".to_owned(),
                depth: 2,
                token_budget: 4000,
                include_callers: false,
                include_tests: true,
                agent_role: None,
            },
        );

        let selectors: Vec<&str> = plan.entries.iter().map(|e| e.anchor.selector()).collect();
        assert!(selectors.contains(&"consoleRoutes[DELETE /account/tax-ids/:id]"));
        assert!(!selectors.contains(&"consoleRoutes[POST /account/tax-ids]"));
        assert!(selectors.contains(&"createAccountsService.deleteTaxId"));
        assert!(!selectors.contains(&"createAccountsService.addTaxId"));
        assert!(plan.entries.iter().any(|e| graph
            .nodes
            .get(&e.anchor)
            .is_some_and(|n| n.kind == SymbolKind::SqlTable && n.name == "billing.tax_ids")));
        assert!(plan.entries.iter().any(|e| graph
            .nodes
            .get(&e.anchor)
            .is_some_and(|n| n.kind == SymbolKind::SqlPolicy)));
        assert!(plan.entries.iter().any(|e| {
            e.anchor.path() == "modules/billing/messages/en.json"
                && graph.nodes.get(&e.anchor).is_some_and(|n| {
                    n.kind == SymbolKind::I18nKey && n.name == "billing.errors.tax_id.not_found"
                })
        }));
        assert!(
            !plan
                .entries
                .iter()
                .any(|e| e.anchor.path().ends_with("ar.json")),
            "primary locale en.json must win over alphabetically-earlier ar.json"
        );
        assert!(
            !plan
                .entries
                .iter()
                .any(|e| e.anchor.selector() == "table:other.payments"),
            "unqualified table name inside modules/billing must not cross-link into other.payments"
        );
    }

    #[test]
    fn slices_events_jobs_ui_to_api_and_multi_seed_targets() {
        let mut files = BTreeMap::new();
        files.insert(
            "modules/billing/db/migrations/0001_init.sql".to_owned(),
            "CREATE TABLE billing.tax_ids (id uuid PRIMARY KEY, value text NOT NULL);\n".to_owned(),
        );
        files.insert(
            "modules/billing/contracts/events.ts".to_owned(),
            "export const billingEvents = {\n  'billing.account.updated': e.v(1, t.object({ tenantId: t.uuid() })),\n}\n"
                .to_owned(),
        );
        files.insert(
            "modules/billing/api/jobs.ts".to_owned(),
            r#"export const billingJobs = {
  'billing.tax-id-verify': job('billing.tax-id-verify', async (jc) => {
    return jc.db.selectFrom('tax_ids').selectAll().execute()
  }),
}
"#
            .to_owned(),
        );
        files.insert(
            "modules/billing/api/consumers.ts".to_owned(),
            r#"export function createConsumers() {
  return {
    'billing.account.updated': consumerOf(billingEvents, 'billing.account.updated', async (ev, cx) => {
      await cx.enqueueJob('billing.tax-id-verify', { id: ev.id })
    }),
  }
}
"#
            .to_owned(),
        );
        files.insert(
            "modules/billing/api/services/accounts.ts".to_owned(),
            r#"export function createAccountsService(runtime: any) {
  return {
    async addTaxId(ctx: any, body: any) {
      await runtime.deps.events.publish(ctx, 'billing.account.updated', { fields: ['taxIds'] })
      await runtime.enqueueJob('billing.tax-id-verify', { id: '1' })
      return runtime.db.insertInto('tax_ids').values(body).execute()
    },
  }
}
"#
            .to_owned(),
        );
        files.insert(
            "modules/billing/api/routes/console.ts".to_owned(),
            r#"export const consoleRoutes = moduleRoutes(manifest, 'console')
  .post('/account/tax-ids', async ({ ctx, body, services }) => services.accounts.addTaxId(ctx, body))
"#
            .to_owned(),
        );
        files.insert(
            "modules/billing/ui/client/hooks.ts".to_owned(),
            r#"/** Add tax ID (`POST /v1/console/billing/account/tax-ids`). */
export function useAddTaxId() {
  return client.console.account['tax-ids'].post({})
}
"#
            .to_owned(),
        );

        let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
        let graph = PolyglotGraph::build_from_files(files, &policy).expect("graph");

        // 1. Event target stitches Schema + Consumer + Publisher + Enqueued Job!
        let ev_plan = plan_slice(
            &graph,
            &policy,
            &SliceRequest {
                target: "event:billing.account.updated".to_owned(),
                depth: 2,
                token_budget: 4000,
                include_callers: false,
                include_tests: false,
                agent_role: None,
            },
        );
        let ev_sels: Vec<&str> = ev_plan
            .entries
            .iter()
            .map(|e| e.anchor.selector())
            .collect();
        assert!(ev_sels.contains(&"event:billing.account.updated"));
        assert!(ev_sels.contains(&"consumer:billing.account.updated"));
        assert!(ev_sels.contains(&"createAccountsService.addTaxId"));
        assert!(ev_sels.contains(&"job:billing.tax-id-verify"));

        // 2. Job target stitches Job Handler + SQL table + Enqueuers!
        let job_plan = plan_slice(
            &graph,
            &policy,
            &SliceRequest {
                target: "job:billing.tax-id-verify".to_owned(),
                depth: 1,
                token_budget: 4000,
                include_callers: false,
                include_tests: false,
                agent_role: None,
            },
        );
        let job_sels: Vec<&str> = job_plan
            .entries
            .iter()
            .map(|e| e.anchor.selector())
            .collect();
        assert!(job_sels.contains(&"job:billing.tax-id-verify"));
        assert!(job_sels.contains(&"table:billing.tax_ids"));
        assert!(job_sels.contains(&"createAccountsService.addTaxId"));

        // 3. UI hook target jumps across CallsApi -> Backend Route -> Service!
        let ui_plan = plan_slice(
            &graph,
            &policy,
            &SliceRequest {
                target: "useAddTaxId".to_owned(),
                depth: 2,
                token_budget: 4000,
                include_callers: false,
                include_tests: false,
                agent_role: None,
            },
        );
        let ui_sels: Vec<&str> = ui_plan
            .entries
            .iter()
            .map(|e| e.anchor.selector())
            .collect();
        assert!(ui_sels.contains(&"useAddTaxId"));
        assert!(ui_sels.contains(&"consoleRoutes[POST /account/tax-ids]"));
        assert!(ui_sels.contains(&"createAccountsService.addTaxId"));
    }

    #[test]
    fn slices_prisma_drizzle_openapi_graphql_protobuf_and_go_java_services() {
        let mut files = BTreeMap::new();
        files.insert(
            "prisma/schema.prisma".to_owned(),
            r#"enum InvoiceStatus {
  DRAFT
  PAID
}

model Invoice {
  id     String        @id
  status InvoiceStatus
  @@map("invoices")
}
"#
            .to_owned(),
        );
        files.insert(
            "src/db/schema.ts".to_owned(),
            r#"import { pgTable, uuid, text } from 'drizzle-orm/pg-core';
export const taxIds = pgTable('tax_ids', {
  id: uuid('id').primaryKey(),
  value: text('value').notNull(),
});
"#
            .to_owned(),
        );
        files.insert(
            "openapi/billing.yaml".to_owned(),
            r#"openapi: 3.1.0
paths:
  /v1/invoices:
    post:
      operationId: postInvoice
      requestBody:
        content:
          application/json:
            schema:
              $ref: '#/components/schemas/CreateInvoiceBody'
components:
  schemas:
    CreateInvoiceBody:
      type: object
      properties:
        amountCents:
          type: integer
"#
            .to_owned(),
        );
        files.insert(
            "src/app/api/v1/invoices/route.ts".to_owned(),
            r#"import { taxIds } from '../../../db/schema';
export async function POST(req: any, prisma: any, db: any) {
  const tax = await db.select().from(taxIds);
  return prisma.invoice.create({ data: { status: 'DRAFT', tax } });
}
"#
            .to_owned(),
        );
        files.insert(
            "api/schema.graphql".to_owned(),
            r#"type Refund {
  id: ID!
}
type Mutation {
  issueRefund(id: ID!): Refund!
}
"#
            .to_owned(),
        );
        files.insert(
            "proto/billing.proto".to_owned(),
            r#"syntax = "proto3";
message VoidRequest { string id = 1; }
message VoidReply { bool ok = 1; }
service BillingRpc {
  rpc VoidInvoice(VoidRequest) returns (VoidReply);
}
"#
            .to_owned(),
        );
        files.insert(
            "pkg/billing/rpc.go".to_owned(),
            r#"package billing
type Server struct{}
func (s *Server) VoidInvoice(req VoidRequest) VoidReply {
	return VoidReply{Ok: true}
}
"#
            .to_owned(),
        );
        files.insert(
            "src/RefundResolver.java".to_owned(),
            r#"public class RefundResolver {
    public Refund issueRefund(String id) {
        return new Refund();
    }
}
"#
            .to_owned(),
        );

        let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
        let graph = PolyglotGraph::build_from_files(files, &policy).expect("graph");

        // 1. Next.js POST /api/v1/invoices links to OpenAPI spec + Prisma Invoice + Prisma InvoiceStatus + Drizzle taxIds!
        let api_plan = plan_slice(
            &graph,
            &policy,
            &SliceRequest {
                target: "POST /api/v1/invoices".to_owned(),
                depth: 2,
                token_budget: 6000,
                include_callers: false,
                include_tests: false,
                agent_role: None,
            },
        );
        let api_sels: Vec<&str> = api_plan
            .entries
            .iter()
            .map(|e| e.anchor.selector())
            .collect();
        assert!(
            api_sels.contains(&"model:Invoice"),
            "missing Prisma model: {api_sels:?}"
        );
        assert!(
            api_sels.contains(&"enum:InvoiceStatus"),
            "missing Prisma enum: {api_sels:?}"
        );
        assert!(
            api_sels.contains(&"taxIds"),
            "missing Drizzle table: {api_sels:?}"
        );
        assert!(
            api_sels.contains(&"openapi:POST /v1/invoices"),
            "missing OpenAPI operation: {api_sels:?}"
        );

        // 2. GraphQL Mutation links to Java resolver + Refund GraphQL type!
        let gql_plan = plan_slice(
            &graph,
            &policy,
            &SliceRequest {
                target: "graphql:Mutation.issueRefund".to_owned(),
                depth: 2,
                token_budget: 4000,
                include_callers: false,
                include_tests: false,
                agent_role: None,
            },
        );
        let gql_sels: Vec<&str> = gql_plan
            .entries
            .iter()
            .map(|e| e.anchor.selector())
            .collect();
        assert!(gql_sels.contains(&"Mutation.issueRefund"));
        assert!(gql_sels.contains(&"type:Refund"));
        assert!(
            gql_sels.contains(&"RefundResolver.issueRefund"),
            "missing Java resolver: {gql_sels:?}"
        );

        // 3. Protobuf RPC links to Go receiver method + request/response messages!
        let rpc_plan = plan_slice(
            &graph,
            &policy,
            &SliceRequest {
                target: "rpc:BillingRpc.VoidInvoice".to_owned(),
                depth: 2,
                token_budget: 4000,
                include_callers: false,
                include_tests: false,
                agent_role: None,
            },
        );
        let rpc_sels: Vec<&str> = rpc_plan
            .entries
            .iter()
            .map(|e| e.anchor.selector())
            .collect();
        assert!(rpc_sels.contains(&"rpc:BillingRpc.VoidInvoice"));
        assert!(rpc_sels.contains(&"message:VoidRequest"));
        assert!(
            rpc_sels.contains(&"Server.VoidInvoice"),
            "missing Go handler: {rpc_sels:?}"
        );
    }
}
