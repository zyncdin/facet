use facet_core::{signal_to_noise_ratio, AnchorUri};
use facet_cst::SymbolKind;
use facet_policy::PolicyEngine;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;

use crate::index::{GraphNode, PolyglotGraph};
use crate::slicer::{plan_slice, SliceRequest};

/// Compact search hit returned by `facet_query` / `facet query`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueryHit {
    pub anchor: AnchorUri,
    pub name: String,
    pub kind: SymbolKind,
    pub file_path: String,
    pub caller_count: usize,
    pub token_cost_full: usize,
}

/// A line of code that holds a searched text, with the anchor to mount or patch for it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TextHit {
    /// The innermost anchor that holds the text; none for a line outside every anchor.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anchor: Option<AnchorUri>,
    pub file_path: String,
    /// 1-based line in the file.
    pub line: usize,
    /// The line without its indentation, cut when it is long.
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TraceDirection {
    Inbound,
    Outbound,
    Both,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceNode {
    pub anchor: AnchorUri,
    pub name: String,
    pub depth: usize,
    pub direction: String,
    pub caller_count: usize,
    pub risk_label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceResult {
    pub root: AnchorUri,
    pub nodes: Vec<TraceNode>,
}

/// Entrypoint row inside [`BenchReport`] (`facet bench`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchEntrypoint {
    pub target: String,
    pub physical_files: usize,
    pub physical_tokens: usize,
    pub slice_tokens: usize,
    pub compression_ratio: f64,
    pub has_sql: bool,
    pub has_rls: bool,
    pub has_i18n: bool,
    pub has_tests: bool,
}

/// Local coupling, token density, and hotspot scorecard produced by `facet bench`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchReport {
    pub repo_name: String,
    pub total_files: usize,
    pub total_lines: usize,
    pub total_symbols: usize,
    pub sql_tables: usize,
    pub rls_policies: usize,
    pub sql_migrations: usize,
    pub avg_coupled_files: f64,
    pub avg_physical_tokens: usize,
    pub avg_slice_tokens: usize,
    pub avg_compression_ratio: f64,
    pub raw_snr: f64,
    pub top_entrypoints: Vec<BenchEntrypoint>,
    pub swarm_hotspots: Vec<(String, usize)>,
}

/// Searches symbols, routes, and SQL tables without mounting code bodies.
#[must_use]
pub fn query_symbols(graph: &PolyglotGraph, pattern: &str, limit: usize) -> Vec<QueryHit> {
    let lower = pattern.to_ascii_lowercase();
    // An anchor is written out only when its name does not match, into one reused buffer.
    let mut rendered = String::new();
    let mut hits: Vec<QueryHit> = graph
        .nodes
        .values()
        .filter(|n| {
            if lower.is_empty() || contains_ascii_case_insensitive(&n.name, &lower) {
                return true;
            }
            rendered.clear();
            let _ = write!(rendered, "{}", n.anchor);
            contains_ascii_case_insensitive(&rendered, &lower)
        })
        .map(|n| QueryHit {
            anchor: n.anchor.clone(),
            name: n.name.clone(),
            kind: n.kind,
            file_path: n.file_path.clone(),
            caller_count: graph.caller_count(&n.anchor),
            token_cost_full: n.token_cost_full,
        })
        .collect();

    hits.sort_by(|a, b| {
        b.caller_count
            .cmp(&a.caller_count)
            .then(a.name.cmp(&b.name))
    });
    hits.truncate(limit);
    hits
}

/// Longest part of a line that a text hit quotes, in characters.
const MAX_HIT_TEXT: usize = 160;

/// Searches the text of the repository's files for `pattern`, for what no symbol is named
/// after: a field, a flag, a message. Letter case is ignored. Hits come file by file in path
/// order, one a line, each with the innermost anchor that holds the text.
#[must_use]
pub fn query_text(graph: &PolyglotGraph, pattern: &str, limit: usize) -> Vec<TextHit> {
    let needle = pattern.trim().to_ascii_lowercase();
    let mut hits = Vec::new();
    if needle.is_empty() || limit == 0 {
        return hits;
    }
    let mut paths: Vec<&str> = graph
        .file_nodes
        .keys()
        .map(String::as_str)
        // What a reference root holds is found by name: its text is not the repository's.
        .filter(|path| !path.starts_with("@ext/"))
        .collect();
    paths.sort_unstable();
    // Files are searched in parallel a batch at a time and the batches in path order, so the
    // hits are the first ones in path order and a search that has its hits stops early.
    let batch = rayon::current_num_threads().max(1) * 8;
    for chunk in paths.chunks(batch) {
        let found: Vec<Vec<TextHit>> = chunk
            .par_iter()
            .map(|path| text_hits_in_file(graph, path, needle.as_bytes(), limit))
            .collect();
        for hit in found.into_iter().flatten() {
            hits.push(hit);
            if hits.len() == limit {
                return hits;
            }
        }
    }
    hits
}

/// The lines of the file at `path` that hold `needle` (ASCII lowercase), at most `limit`.
fn text_hits_in_file(
    graph: &PolyglotGraph,
    path: &str,
    needle: &[u8],
    limit: usize,
) -> Vec<TextHit> {
    let mut hits = Vec::new();
    let Some(text) = graph.read_file_text(path) else {
        return hits;
    };
    let nodes: Vec<&GraphNode> = graph.nodes_in_file(path).collect();
    let (mut line_start, mut line, mut from) = (0, 1, 0);
    while let Some(at) = find_ascii_case_insensitive(text.as_bytes(), needle, from) {
        while let Some(end) = text[line_start..at].find('\n') {
            line_start += end + 1;
            line += 1;
        }
        let line_end = text[at..].find('\n').map_or(text.len(), |end| at + end);
        let anchor = nodes
            .iter()
            .filter(|node| node.byte_span.contains(&at))
            .min_by_key(|node| node.byte_span.len())
            .map(|node| node.anchor.clone());
        hits.push(TextHit {
            anchor,
            file_path: path.to_owned(),
            line,
            text: quoted(&text[line_start..line_end]),
        });
        if hits.len() == limit {
            break;
        }
        // One hit a line, and matches do not overlap: the search goes on past both.
        from = (line_end + 1).max(at + needle.len());
    }
    hits
}

/// The first position at or after `from` where `needle` (ASCII lowercase) occurs in `hay`,
/// ignoring the case of ASCII letters. Candidates are found by their first byte, in either
/// case, with `memchr`. The match starts on a character boundary when `needle` does, since
/// only ASCII bytes are folded.
fn find_ascii_case_insensitive(hay: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    let (&first, rest) = needle.split_first()?;
    let last_start = hay.len().checked_sub(needle.len())?;
    let mut at = from;
    while at <= last_start {
        let window = &hay[at..=last_start];
        let skip = if first.is_ascii_lowercase() {
            memchr::memchr2(first, first.to_ascii_uppercase(), window)?
        } else {
            memchr::memchr(first, window)?
        };
        at += skip;
        if hay[at + 1..at + needle.len()].eq_ignore_ascii_case(rest) {
            return Some(at);
        }
        at += 1;
    }
    None
}

/// Whether `hay` contains `needle` (ASCII lowercase), ignoring the case of ASCII letters.
fn contains_ascii_case_insensitive(hay: &str, needle: &str) -> bool {
    needle.is_empty() || find_ascii_case_insensitive(hay.as_bytes(), needle.as_bytes(), 0).is_some()
}

/// A line as a hit quotes it: without its indentation, and cut when it is long.
fn quoted(line: &str) -> String {
    let line = line.trim();
    match line.char_indices().nth(MAX_HIT_TEXT) {
        Some((cut, _)) => format!("{}\u{2026}", &line[..cut]),
        None => line.to_owned(),
    }
}

/// Traces inbound, outbound, or bidirectional call chains with blast-radius risk classification.
#[must_use]
pub fn trace_call_chain(
    graph: &PolyglotGraph,
    target: &str,
    direction: TraceDirection,
    max_depth: usize,
) -> Option<TraceResult> {
    let root = graph.resolve_target_seeds(target).into_iter().next()?;
    let mut visited: HashSet<AnchorUri> = HashSet::new();
    let mut queue: VecDeque<(AnchorUri, usize, &'static str)> = VecDeque::new();
    let mut out = Vec::new();

    visited.insert(root.clone());
    queue.push_back((root.clone(), 0, "root"));

    while let Some((cur, depth, dir_label)) = queue.pop_front() {
        if depth > 0 {
            if let Some(node) = graph.nodes.get(&cur) {
                let callers = graph.caller_count(&cur);
                let risk = if callers >= 10 || node.kind == SymbolKind::SqlPolicy {
                    "CRITICAL"
                } else if callers >= 4 || node.kind == SymbolKind::SqlTable {
                    "HIGH"
                } else if callers >= 1 {
                    "MEDIUM"
                } else {
                    "LOW"
                };
                out.push(TraceNode {
                    anchor: cur.clone(),
                    name: node.name.clone(),
                    depth,
                    direction: dir_label.to_owned(),
                    caller_count: callers,
                    risk_label: risk.to_owned(),
                });
            }
        }
        if depth >= max_depth {
            continue;
        }
        if matches!(direction, TraceDirection::Outbound | TraceDirection::Both) {
            if let Some(edges) = graph.forward.get(&cur) {
                for e in edges.iter() {
                    if visited.insert(e.to.clone()) {
                        queue.push_back((e.to.clone(), depth + 1, "outbound"));
                    }
                }
            }
        }
        if matches!(direction, TraceDirection::Inbound | TraceDirection::Both) {
            if let Some(edges) = graph.reverse.get(&cur) {
                for e in edges.iter() {
                    if visited.insert(e.from.clone()) {
                        queue.push_back((e.from.clone(), depth + 1, "inbound"));
                    }
                }
            }
        }
    }

    Some(TraceResult { root, nodes: out })
}

/// Computes the local repository coupling & compression scorecard (`facet bench`).
#[must_use]
pub fn run_repo_benchmark(
    graph: &PolyglotGraph,
    policy: &PolicyEngine,
    top_n: usize,
) -> BenchReport {
    // Choose representative entrypoints: registered HTTP routes first, then top-connected functions.
    let mut targets: Vec<String> = graph.route_index.keys().cloned().collect();
    if targets.len() < top_n {
        let mut funcs: Vec<(&AnchorUri, usize)> = graph
            .nodes
            .values()
            .filter(|n| n.kind == SymbolKind::Function && n.exported)
            .map(|n| {
                let degree = graph.forward.get(&n.anchor).map_or(0, |v| v.len())
                    + graph.reverse.get(&n.anchor).map_or(0, |v| v.len());
                (&n.anchor, degree)
            })
            .collect();
        funcs.sort_by_key(|a| std::cmp::Reverse(a.1));
        for (anchor, _) in funcs
            .into_iter()
            .take(top_n.saturating_sub(targets.len()) + 5)
        {
            let s = anchor.to_string();
            if !targets.contains(&s) {
                targets.push(s);
            }
        }
    }

    let mut rows = Vec::new();
    let sample_cap = top_n.max(10).max(120);
    let step = if targets.len() > sample_cap {
        targets.len() / sample_cap
    } else {
        1
    };
    for target in targets.into_iter().step_by(step).take(sample_cap) {
        let plan = plan_slice(
            graph,
            policy,
            &SliceRequest {
                target: target.clone(),
                depth: 2,
                token_budget: 4000,
                include_callers: false,
                include_tests: true,
                agent_role: None,
            },
        );
        if plan.entries.is_empty() {
            continue;
        }
        let ratio = if plan.tokens_used > 0 {
            plan.physical_tokens_total as f64 / plan.tokens_used as f64
        } else {
            1.0
        };
        let has_sql = plan.entries.iter().any(|e| {
            matches!(
                graph.nodes.get(&e.anchor).map(|n| n.kind),
                Some(SymbolKind::SqlTable)
            )
        });
        let has_rls = plan.entries.iter().any(|e| {
            matches!(
                graph.nodes.get(&e.anchor).map(|n| n.kind),
                Some(SymbolKind::SqlPolicy)
            )
        });
        let has_i18n = plan.entries.iter().any(|e| {
            matches!(
                graph.nodes.get(&e.anchor).map(|n| n.kind),
                Some(SymbolKind::I18nKey)
            )
        });
        let has_tests = plan.entries.iter().any(|e| {
            matches!(
                graph.nodes.get(&e.anchor).map(|n| n.kind),
                Some(SymbolKind::TestCase)
            )
        });

        rows.push(BenchEntrypoint {
            target,
            physical_files: plan.physical_files_touched,
            physical_tokens: plan.physical_tokens_total,
            slice_tokens: plan.tokens_used,
            compression_ratio: (ratio * 10.0).round() / 10.0,
            has_sql,
            has_rls,
            has_i18n,
            has_tests,
        });
    }

    rows.sort_by(|a, b| {
        b.compression_ratio
            .partial_cmp(&a.compression_ratio)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let count = rows.len().max(1);
    let avg_coupled_files =
        rows.iter().map(|r| r.physical_files as f64).sum::<f64>() / count as f64;
    let avg_physical_tokens = rows.iter().map(|r| r.physical_tokens).sum::<usize>() / count;
    let avg_slice_tokens = rows.iter().map(|r| r.slice_tokens).sum::<usize>() / count;
    let avg_compression_ratio = if avg_slice_tokens > 0 {
        avg_physical_tokens as f64 / avg_slice_tokens as f64
    } else {
        1.0
    };
    let raw_snr = signal_to_noise_ratio(avg_slice_tokens, avg_physical_tokens);

    // Swarm contention hotspots: physical files containing the highest count of addressable symbols.
    let mut by_file: HashMap<String, usize> = HashMap::new();
    for node in graph.nodes.values() {
        *by_file.entry(node.file_path.clone()).or_default() += 1;
    }
    let mut hotspots: Vec<(String, usize)> = by_file.into_iter().collect();
    hotspots.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    hotspots.truncate(5);

    rows.truncate(top_n);

    BenchReport {
        repo_name: policy.config().workspace.name.clone(),
        total_files: graph.total_files,
        total_lines: graph.total_lines,
        total_symbols: graph.nodes.len(),
        sql_tables: graph.sql_catalog.tables.len(),
        rls_policies: graph.sql_catalog.policies.len(),
        sql_migrations: graph.sql_catalog.migration_files.len(),
        avg_coupled_files: (avg_coupled_files * 10.0).round() / 10.0,
        avg_physical_tokens,
        avg_slice_tokens,
        avg_compression_ratio: (avg_compression_ratio * 10.0).round() / 10.0,
        raw_snr: (raw_snr * 1000.0).round() / 10.0,
        top_entrypoints: rows,
        swarm_hotspots: hotspots,
    }
}
