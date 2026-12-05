use facet_core::{AnchorPatch, FacetError, OutcomeStatus, SliceMode, TextReplace};
use facet_graph::{PolyglotGraph, SliceRequest};
use facet_policy::{FacetConfig, PolicyEngine};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::time::Instant;

use crate::coordinator::MvccCoordinator;

/// Parameters for the synthetic MVCC commit latency benchmark.
#[derive(Debug, Clone, Copy)]
pub struct CommitBenchConfig {
    pub files: usize,
    pub fns_per_file: usize,
    pub commits: usize,
    pub pinned_readers: usize,
}

/// Summary statistics emitted by [`run_commit_benchmark`].
#[derive(Debug, Clone, Serialize)]
pub struct CommitBenchReport {
    pub files: usize,
    pub symbols: usize,
    pub edges: usize,
    pub index_ms: u128,
    pub pinned_readers: usize,
    pub commits: usize,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub max_ms: f64,
    pub mean_ms: f64,
}

/// Generates a synthetic `files × fns_per_file` TypeScript repository with cross-file call
/// edges, mounts an in-memory [`MvccCoordinator`], and times `commits` sequential single-anchor
/// commits (optionally with `pinned_readers` concurrent transactions pinned at HEAD).
pub fn run_commit_benchmark(cfg: &CommitBenchConfig) -> Result<CommitBenchReport, FacetError> {
    if cfg.files == 0 || cfg.fns_per_file == 0 || cfg.commits == 0 {
        return Err(FacetError::Internal(
            "commit benchmark requires files > 0, fns_per_file > 0, and commits > 0".to_owned(),
        ));
    }

    let mut files = BTreeMap::new();
    for i in 0..cfg.files {
        let mut src = String::with_capacity(cfg.fns_per_file * 80 + 64);
        if i > 0 {
            let p = i - 1;
            let _ = writeln!(src, "import {{ f{p}_0 }} from \"./mod_{p}\";\n");
        }
        for j in 0..cfg.fns_per_file {
            if i > 0 {
                let p = i - 1;
                let _ = writeln!(
                    src,
                    "export function f{i}_{j}(x: number): number {{\n  return f{p}_0(x) + {j};\n}}\n"
                );
            } else {
                let _ = writeln!(
                    src,
                    "export function f0_{j}(x: number): number {{\n  return x + {j};\n}}\n"
                );
            }
        }
        files.insert(format!("src/mod_{i}.ts"), src);
    }

    let policy = PolicyEngine::new(FacetConfig::default())?;
    let index_started = Instant::now();
    let graph = PolyglotGraph::build_from_files(files, &policy)?;
    let index_ms = index_started.elapsed().as_millis();

    let symbols = graph.nodes.len();
    let edges: usize = graph.forward.values().map(|v| v.len()).sum();

    let mut coord = MvccCoordinator::in_memory(graph, policy);
    let mut current_suffix: HashMap<(usize, usize), String> = HashMap::new();
    let mut samples_ms = Vec::with_capacity(cfg.commits);

    for k in 0..cfg.commits {
        let i = (k * 7919) % cfg.files;
        let j = (k / cfg.files) % cfg.fns_per_file;

        let mut reader_txs = Vec::with_capacity(cfg.pinned_readers);
        for r in 0..cfg.pinned_readers {
            let reader_file = if cfg.files > 1 {
                (i + 1 + (r % (cfg.files - 1))) % cfg.files
            } else {
                0
            };
            let reader_req = SliceRequest {
                target: format!("f{reader_file}_{j}"),
                depth: 0,
                token_budget: 4000,
                include_callers: false,
                include_tests: false,
                agent_role: None,
            };
            let reader_tx = coord
                .mount(&reader_req, format!("reader-{r}"), SliceMode::Interactive)?
                .tx_id
                .clone();
            reader_txs.push(reader_tx);
        }

        let target_name = format!("f{i}_{j}");
        let req = SliceRequest {
            target: target_name.clone(),
            depth: 0,
            token_budget: 4000,
            include_callers: false,
            include_tests: false,
            agent_role: None,
        };
        let (tx_id, anchor_id) = {
            let tx = coord.mount(&req, "bench-writer", SliceMode::Interactive)?;
            let anchor_id = tx
                .projected
                .manifest
                .iter()
                .find(|(_, m)| m.access_mode.is_writable() && m.anchor.selector() == target_name)
                .map(|(id, _)| id.clone())
                .ok_or_else(|| {
                    FacetError::Internal(format!(
                        "benchmark failed to locate writable anchor `{target_name}`"
                    ))
                })?;
            (tx.tx_id.clone(), anchor_id)
        };

        let old_suffix = current_suffix
            .get(&(i, j))
            .cloned()
            .unwrap_or_else(|| format!("+ {j};"));
        let new_suffix = format!("+ {};", (k + 1) * 1000 + j);

        let stage_res = coord.stage(
            &tx_id,
            vec![AnchorPatch {
                id: anchor_id,
                replace: Some(vec![TextReplace {
                    old: old_suffix,
                    new: new_suffix.clone(),
                    all: false,
                }]),
                new_body: None,
                delete: false,
                expected_hash: None,
            }],
            Vec::new(),
            false,
        );
        if stage_res.status != OutcomeStatus::ReadyToCommit {
            return Err(FacetError::Internal(format!(
                "benchmark stage failed on commit {k}: {:?} ({:?})",
                stage_res.status, stage_res.message
            )));
        }

        let commit_started = Instant::now();
        let commit_res = coord.commit(&tx_id);
        let commit_ms = commit_started.elapsed().as_secs_f64() * 1000.0;

        if commit_res.status != OutcomeStatus::Committed {
            return Err(FacetError::Internal(format!(
                "benchmark commit failed on commit {k}: {:?} ({:?})",
                commit_res.status, commit_res.message
            )));
        }
        current_suffix.insert((i, j), new_suffix);
        samples_ms.push(commit_ms);

        for reader_tx in reader_txs {
            let _ = coord.abort(&reader_tx);
        }
    }

    samples_ms.sort_by(|a, b| a.total_cmp(b));
    let n = samples_ms.len();
    let p50_idx = ((0.50 * n as f64).ceil() as usize)
        .saturating_sub(1)
        .min(n - 1);
    let p95_idx = ((0.95 * n as f64).ceil() as usize)
        .saturating_sub(1)
        .min(n - 1);
    let mean_ms = samples_ms.iter().sum::<f64>() / n as f64;

    Ok(CommitBenchReport {
        files: cfg.files,
        symbols,
        edges,
        index_ms,
        pinned_readers: cfg.pinned_readers,
        commits: cfg.commits,
        p50_ms: samples_ms[p50_idx],
        p95_ms: samples_ms[p95_idx],
        max_ms: samples_ms[n - 1],
        mean_ms,
    })
}
