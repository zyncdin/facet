use facet_core::{estimate_tokens, AnchorScheme, AnchorUri, FacetError, PredicateExpr};
use facet_cst::sql::EffectiveCatalog;
use facet_cst::{parse_file, ParsedFile, SymbolKind};
use facet_policy::PolicyEngine;
use rayon::prelude::*;
use redb::{Database, ReadableTable, TableDefinition};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::index::{resolve_external_roots, DiscoveredFile, GraphEdge, GraphNode, PolyglotGraph};

/// Bump whenever a parser's output changes for unchanged source (new or replaced parser,
/// different anchors, spans or link facts): cached per-file parses are otherwise reused as-is.
/// v9: Python/Go/Java/C#/C++/Ruby moved to the tree-sitter `LangSpec` engine; TOML and SQL
/// anchors carry real source spans.
/// v10: tree-sitter languages record outbound HTTP calls, and API tests link to the routes
/// they call as tests.
const CACHE_SCHEMA_VERSION: &str = "facet-graph-cache-v10";
const META_TABLE: TableDefinition<&str, &str> = TableDefinition::new("facet_graph_meta");
const SNAPSHOT_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("facet_graph_snapshot");
const FILE_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("facet_graph_files");

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheHitKind {
    SnapshotHit,
    Incremental,
    ColdBuild,
    Bypassed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheStats {
    pub kind: CacheHitKind,
    pub total_files: usize,
    pub reparsed_files: usize,
    pub cache_path: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedFileEntry {
    mtime_ns: u128,
    len: u64,
    lines: usize,
    tokens: usize,
    parsed: Option<ParsedFile>,
}

/// Externally-tagged mirror of [`PredicateExpr`] so non-self-describing binary formats
/// (`postcard`) serialize and deserialize losslessly without internally-tagged enum overhead.
#[derive(Debug, Clone, Serialize, Deserialize)]
enum CachedPredicate {
    EnumMembers(AnchorUri),
    TableColumns(String),
    InterfaceFields(AnchorUri),
    I18nPrefix(String),
    RouteTable(String),
    ModuleExports(String),
}

impl From<&PredicateExpr> for CachedPredicate {
    fn from(p: &PredicateExpr) -> Self {
        match p {
            PredicateExpr::EnumMembers { anchor } => Self::EnumMembers(anchor.clone()),
            PredicateExpr::TableColumns { table } => Self::TableColumns(table.clone()),
            PredicateExpr::InterfaceFields { anchor } => Self::InterfaceFields(anchor.clone()),
            PredicateExpr::I18nPrefix { prefix } => Self::I18nPrefix(prefix.clone()),
            PredicateExpr::RouteTable { prefix } => Self::RouteTable(prefix.clone()),
            PredicateExpr::ModuleExports { module_path } => {
                Self::ModuleExports(module_path.clone())
            }
        }
    }
}

impl From<CachedPredicate> for PredicateExpr {
    fn from(p: CachedPredicate) -> Self {
        match p {
            CachedPredicate::EnumMembers(anchor) => Self::EnumMembers { anchor },
            CachedPredicate::TableColumns(table) => Self::TableColumns { table },
            CachedPredicate::InterfaceFields(anchor) => Self::InterfaceFields { anchor },
            CachedPredicate::I18nPrefix(prefix) => Self::I18nPrefix { prefix },
            CachedPredicate::RouteTable(prefix) => Self::RouteTable { prefix },
            CachedPredicate::ModuleExports(module_path) => Self::ModuleExports { module_path },
        }
    }
}

/// Compact binary snapshot persisted in `SNAPSHOT_TABLE` for sub-second warm queries on
/// 2M+ LOC monorepos (deduplicates secondary lookup indexes and omits raw source blobs).
#[derive(Debug, Serialize, Deserialize)]
struct CompactGraphSnapshot {
    nodes: Vec<GraphNode>,
    edges: Vec<GraphEdge>,
    sql_catalog: EffectiveCatalog,
    predicates: Vec<(CachedPredicate, Vec<String>)>,
    route_index: Vec<(String, Vec<AnchorUri>)>,
    file_stats: Vec<(String, usize, usize)>,
    total_files: usize,
    total_lines: usize,
}

impl CompactGraphSnapshot {
    fn from_graph(graph: &PolyglotGraph) -> Self {
        let nodes = graph
            .nodes
            .values()
            .map(|n| {
                let mut compact = (**n).clone();
                if !(compact.anchor.scheme() == AnchorScheme::Sql
                    && matches!(compact.kind, SymbolKind::SqlTable | SymbolKind::SqlPolicy))
                {
                    compact.full_body.clear();
                }
                compact
            })
            .collect();
        let edges = graph
            .forward
            .values()
            .flat_map(|v| v.iter().cloned())
            .collect();
        let predicates = graph
            .predicates
            .iter()
            .map(|(k, v)| (CachedPredicate::from(k), v.clone()))
            .collect();
        let route_index = graph
            .route_index
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let file_stats = graph
            .file_stats
            .iter()
            .map(|(p, &(l, t))| (p.clone(), l, t))
            .collect();
        Self {
            nodes,
            edges,
            sql_catalog: graph.sql_catalog.clone(),
            predicates,
            route_index,
            file_stats,
            total_files: graph.total_files,
            total_lines: graph.total_lines,
        }
    }

    fn into_graph(
        self,
        repo_root: PathBuf,
        external_roots: BTreeMap<String, PathBuf>,
    ) -> PolyglotGraph {
        let mut nodes: imbl::OrdMap<AnchorUri, Arc<GraphNode>> = imbl::OrdMap::new();
        let mut name_index: imbl::HashMap<String, Vec<AnchorUri>> = imbl::HashMap::new();
        let mut method_index: imbl::HashMap<String, Vec<AnchorUri>> = imbl::HashMap::new();
        let mut table_index: imbl::HashMap<String, Vec<AnchorUri>> = imbl::HashMap::new();
        let mut i18n_index: imbl::HashMap<String, Vec<AnchorUri>> = imbl::HashMap::new();
        let mut event_schema_index: imbl::HashMap<String, Vec<AnchorUri>> = imbl::HashMap::new();
        let mut event_consumer_index: imbl::HashMap<String, Vec<AnchorUri>> = imbl::HashMap::new();
        let mut job_index: imbl::HashMap<String, Vec<AnchorUri>> = imbl::HashMap::new();
        let mut file_nodes: HashMap<String, Vec<AnchorUri>> = HashMap::new();

        for node in self.nodes {
            file_nodes
                .entry(node.file_path.clone())
                .or_default()
                .push(node.anchor.clone());
            name_index
                .entry(node.name.clone())
                .or_default()
                .push(node.anchor.clone());
            match node.kind {
                SymbolKind::Method => {
                    method_index
                        .entry(node.name.clone())
                        .or_default()
                        .push(node.anchor.clone());
                }
                SymbolKind::SqlTable => {
                    let full_lower = node.name.to_ascii_lowercase();
                    table_index
                        .entry(full_lower.clone())
                        .or_default()
                        .push(node.anchor.clone());
                    if let Some((_, short)) = full_lower.rsplit_once('.') {
                        table_index
                            .entry(short.to_owned())
                            .or_default()
                            .push(node.anchor.clone());
                    }
                }
                SymbolKind::SchemaModel => {
                    crate::index::register_schema_table_aliases(
                        &mut table_index,
                        &node.name,
                        &node.anchor,
                    );
                }
                SymbolKind::I18nKey => {
                    i18n_index
                        .entry(node.name.clone())
                        .or_default()
                        .push(node.anchor.clone());
                }
                SymbolKind::EventSchema => {
                    event_schema_index
                        .entry(node.name.clone())
                        .or_default()
                        .push(node.anchor.clone());
                }
                SymbolKind::EventConsumer => {
                    event_consumer_index
                        .entry(node.name.clone())
                        .or_default()
                        .push(node.anchor.clone());
                }
                SymbolKind::JobHandler => {
                    job_index
                        .entry(node.name.clone())
                        .or_default()
                        .push(node.anchor.clone());
                }
                _ => {}
            }
            nodes.insert(node.anchor.clone(), Arc::new(node));
        }

        let mut forward: HashMap<AnchorUri, Vec<GraphEdge>> = HashMap::new();
        let mut reverse: HashMap<AnchorUri, Vec<GraphEdge>> = HashMap::new();
        for edge in self.edges {
            forward
                .entry(edge.from.clone())
                .or_default()
                .push(edge.clone());
            reverse.entry(edge.to.clone()).or_default().push(edge);
        }
        let forward: imbl::HashMap<AnchorUri, Arc<Vec<GraphEdge>>> = forward
            .into_iter()
            .map(|(k, mut v)| {
                v.sort_by(|a, b| (&a.to, a.kind).cmp(&(&b.to, b.kind)));
                (k, Arc::new(v))
            })
            .collect();
        let reverse: imbl::HashMap<AnchorUri, Arc<Vec<GraphEdge>>> = reverse
            .into_iter()
            .map(|(k, mut v)| {
                v.sort_by(|a, b| (&a.from, a.kind).cmp(&(&b.from, b.kind)));
                (k, Arc::new(v))
            })
            .collect();

        let predicates = self
            .predicates
            .into_iter()
            .map(|(k, v)| (PredicateExpr::from(k), v))
            .collect();
        let route_index = self
            .route_index
            .into_iter()
            .map(|(k, mut v)| {
                v.sort();
                (k, v)
            })
            .collect();
        let file_stats = self
            .file_stats
            .into_iter()
            .map(|(p, l, t)| (p, (l, t)))
            .collect();
        let file_nodes = file_nodes
            .into_iter()
            .map(|(path, mut anchors)| {
                anchors.sort();
                anchors.dedup();
                (path, anchors)
            })
            .collect();

        PolyglotGraph {
            files: BTreeMap::new(),
            parsed_files: BTreeMap::new(),
            nodes,
            forward,
            reverse,
            sql_catalog: self.sql_catalog,
            predicates,
            route_index,
            name_index,
            method_index,
            table_index,
            i18n_index,
            event_schema_index,
            event_consumer_index,
            job_index,
            file_nodes,
            file_stats,
            repo_root: Some(repo_root),
            external_roots,
            total_files: self.total_files,
            total_lines: self.total_lines,
            edge_owners: imbl::HashMap::new(),
            edge_refs: imbl::HashMap::new(),
            name_dependents: imbl::HashMap::new(),
            incremental_ready: false,
            own_packages: std::sync::OnceLock::new(),
        }
    }
}

/// Resolves the persistent `redb` cache path for `repo_root`.
///
/// If `<repo_root>/.facet/` already exists, stores the index right inside `<repo_root>/.facet/index.redb`.
/// Otherwise stores it under the user's OS cache directory (`%LOCALAPPDATA%/facet/cache/<hash>/index.redb`
/// or `$XDG_CACHE_HOME/facet/cache/<hash>/index.redb`) so read-only dogfooding (`facet bench`, `facet slice`)
/// NEVER creates untracked files inside target repositories.
#[must_use]
pub fn resolve_cache_db_path(repo_root: &Path) -> PathBuf {
    let local_facet = repo_root.join(".facet");
    if local_facet.is_dir() {
        return local_facet.join("index.redb");
    }

    user_cache_dir(repo_root).join("index.redb")
}

/// The directory in the user's cache that belongs to the repository at `repo_root`:
/// `<cache>/facet/cache/<hash of the repository path>`.
pub fn user_cache_dir(repo_root: &Path) -> PathBuf {
    let canonical = std::fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
    let repo_hash = blake3::hash(canonical.to_string_lossy().as_bytes()).to_hex();
    let base_cache = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("LOCALAPPDATA").map(PathBuf::from))
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(std::env::temp_dir);

    base_cache
        .join("facet")
        .join("cache")
        .join(&repo_hash.as_str()[..16])
}

/// Indexes `repo_root` using a two-tier persistent `redb` cache:
/// - **Tier 1 (Exact Snapshot Fast-Path):** When `!load_all_sources` and zero files changed since the
///   last run, deserializes a compact `postcard` snapshot directly (< 500ms on 2M+ LOC repos).
/// - **Tier 2 (Incremental Parse Cache):** When 1..N files changed, re-parses ONLY modified/new files
///   in parallel and reuses cached `ParsedFile` CST summaries for all unchanged files.
pub fn index_directory_cached(
    repo_root: &Path,
    policy: &PolicyEngine,
    load_all_sources: bool,
) -> Result<(PolyglotGraph, CacheStats), FacetError> {
    let cache_path = resolve_cache_db_path(repo_root);
    let discovered = PolyglotGraph::discover_files(repo_root, policy);
    let tree_fingerprint = compute_tree_fingerprint(&discovered, policy);

    if let Some(parent) = cache_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    let Ok(db) = Database::create(&cache_path) else {
        let mut graph = PolyglotGraph::index_directory(repo_root, policy)?;
        graph.repo_root = Some(repo_root.to_path_buf());
        let total_files = graph.total_files;
        return Ok((
            graph,
            CacheStats {
                kind: CacheHitKind::Bypassed,
                total_files,
                reparsed_files: total_files,
                cache_path,
            },
        ));
    };

    // Tier 1: Exact Snapshot Fast-Path (0 files modified, read-only query/slice/bench mode).
    if !load_all_sources {
        if let Ok(read_tx) = db.begin_read() {
            let meta_match = read_tx
                .open_table(META_TABLE)
                .ok()
                .and_then(|t| t.get("snapshot_fingerprint").ok().flatten())
                .is_some_and(|v| v.value() == tree_fingerprint);

            if meta_match {
                if let Some(blob) = read_tx
                    .open_table(SNAPSHOT_TABLE)
                    .ok()
                    .and_then(|t| t.get("graph_blob").ok().flatten())
                {
                    if let Ok(snapshot) = postcard::from_bytes::<CompactGraphSnapshot>(blob.value())
                    {
                        let ext_roots = resolve_external_roots(repo_root, policy);
                        let graph = snapshot.into_graph(repo_root.to_path_buf(), ext_roots);
                        let total_files = graph.total_files;
                        return Ok((
                            graph,
                            CacheStats {
                                kind: CacheHitKind::SnapshotHit,
                                total_files,
                                reparsed_files: 0,
                                cache_path,
                            },
                        ));
                    }
                }
            }
        }
    }

    // Tier 2: Load existing per-file parse cache entries from `FILE_TABLE` ONLY when the
    // stored schema version matches `CACHE_SCHEMA_VERSION` (prevents stale CST/enum decode!).
    let mut cached_files: HashMap<String, CachedFileEntry> = HashMap::new();
    let mut schema_matches = false;
    // Whether the stored snapshot was written for exactly this set of files.
    let mut snapshot_is_current = false;
    let had_prior_cache = if let Ok(read_tx) = db.begin_read() {
        let meta = read_tx.open_table(META_TABLE).ok();
        schema_matches = meta
            .as_ref()
            .and_then(|t| t.get("cache_schema_version").ok().flatten())
            .is_some_and(|v| v.value() == CACHE_SCHEMA_VERSION);
        snapshot_is_current = schema_matches
            && meta
                .as_ref()
                .and_then(|t| t.get("snapshot_fingerprint").ok().flatten())
                .is_some_and(|v| v.value() == tree_fingerprint);
        if schema_matches {
            if let Ok(table) = read_tx.open_table(FILE_TABLE) {
                if let Ok(iter) = table.iter() {
                    // Rows are read in order and decoded in parallel: decoding is the cost.
                    let rows: Vec<(String, Vec<u8>)> = iter
                        .flatten()
                        .map(|(k, v)| (k.value().to_owned(), v.value().to_vec()))
                        .collect();
                    cached_files = rows
                        .into_par_iter()
                        .filter_map(|(path, bytes)| {
                            postcard::from_bytes::<CachedFileEntry>(&bytes)
                                .ok()
                                .map(|entry| (path, entry))
                        })
                        .collect();
                }
            }
        }
        schema_matches && !cached_files.is_empty()
    } else {
        false
    };

    let migrations_prefix = policy
        .config()
        .linkers
        .sql
        .migrations_dir
        .trim_end_matches('/');

    // Re-parse ONLY files whose `(mtime_ns, len)` changed (or that are newly created).
    #[allow(clippy::type_complexity)]
    let processed: Vec<(String, CachedFileEntry, Option<String>, bool)> = discovered
        .par_iter()
        .filter_map(|df| {
            let is_sql_migration = df.rel_path.ends_with(".sql")
                && (df.rel_path.starts_with(&format!("{migrations_prefix}/"))
                    || df.rel_path.contains("/migrations/"));

            if let Some(prev) = cached_files.get(&df.rel_path) {
                if prev.mtime_ns == df.mtime_ns && prev.len == df.len {
                    let maybe_src = if load_all_sources || is_sql_migration {
                        std::fs::read_to_string(&df.abs_path).ok()
                    } else {
                        None
                    };
                    return Some((df.rel_path.clone(), prev.clone(), maybe_src, false));
                }
            }

            let text = std::fs::read_to_string(&df.abs_path).ok()?;
            let lines = text.lines().count();
            let tokens = estimate_tokens(&text);
            let parsed = parse_file(&df.rel_path, &text).ok();
            let entry = CachedFileEntry {
                mtime_ns: df.mtime_ns,
                len: df.len,
                lines,
                tokens,
                parsed,
            };
            let keep_src = if load_all_sources || is_sql_migration {
                Some(text)
            } else {
                None
            };
            Some((df.rel_path.clone(), entry, keep_src, true))
        })
        .collect();

    let mut files: BTreeMap<String, Arc<str>> = BTreeMap::new();
    let mut file_stats = BTreeMap::new();
    let mut parsed_files: BTreeMap<String, Arc<ParsedFile>> = BTreeMap::new();
    let mut dirty_entries: Vec<(String, CachedFileEntry)> = Vec::new();
    let mut live_paths: HashSet<String> = HashSet::with_capacity(processed.len());
    let mut reparsed_files = 0usize;

    for (rel_path, mut entry, maybe_src, was_reparsed) in processed {
        live_paths.insert(rel_path.clone());
        file_stats.insert(rel_path.clone(), (entry.lines, entry.tokens));
        if let Some(src) = maybe_src {
            files.insert(rel_path.clone(), Arc::from(src));
        }
        if was_reparsed {
            // The entry is written back to the cache, so the graph gets a copy.
            if let Some(pf) = &entry.parsed {
                parsed_files.insert(rel_path.clone(), Arc::new(pf.clone()));
            }
            reparsed_files += 1;
            dirty_entries.push((rel_path, entry));
        } else if let Some(pf) = entry.parsed.take() {
            parsed_files.insert(rel_path, Arc::new(pf));
        }
    }

    let stale_paths: Vec<String> = cached_files
        .keys()
        .filter(|k| !live_paths.contains(*k))
        .cloned()
        .collect();

    let graph = PolyglotGraph::build_from_cached_parts_arc(
        files,
        file_stats,
        parsed_files,
        policy,
        Some(repo_root.to_path_buf()),
    )?;

    // An open that found nothing changed leaves the cache alone: the stored snapshot and
    // file entries already describe this tree.
    let cache_is_current =
        snapshot_is_current && dirty_entries.is_empty() && stale_paths.is_empty();
    let write_tx = if cache_is_current {
        None
    } else {
        db.begin_write().ok()
    };
    if let Some(write_tx) = write_tx {
        let compact_blob = postcard::to_stdvec(&CompactGraphSnapshot::from_graph(&graph));
        {
            if !schema_matches {
                let _ = write_tx.delete_table(FILE_TABLE);
            }
            if let Ok(mut file_tbl) = write_tx.open_table(FILE_TABLE) {
                for stale in &stale_paths {
                    let _ = file_tbl.remove(stale.as_str());
                }
                for (path, entry) in &dirty_entries {
                    if let Ok(encoded) = postcard::to_stdvec(entry) {
                        let _ = file_tbl.insert(path.as_str(), encoded.as_slice());
                    }
                }
            }
            if let Ok(blob) = compact_blob {
                if let Ok(mut snap_tbl) = write_tx.open_table(SNAPSHOT_TABLE) {
                    let _ = snap_tbl.insert("graph_blob", blob.as_slice());
                }
                if let Ok(mut meta_tbl) = write_tx.open_table(META_TABLE) {
                    let _ = meta_tbl.insert("cache_schema_version", CACHE_SCHEMA_VERSION);
                    let _ = meta_tbl.insert("snapshot_fingerprint", tree_fingerprint.as_str());
                }
            }
        }
        let _ = write_tx.commit();
    }

    let kind = if had_prior_cache {
        CacheHitKind::Incremental
    } else {
        CacheHitKind::ColdBuild
    };
    let total_files = graph.total_files;

    Ok((
        graph,
        CacheStats {
            kind,
            total_files,
            reparsed_files,
            cache_path,
        },
    ))
}

fn compute_tree_fingerprint(discovered: &[DiscoveredFile], policy: &PolicyEngine) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(CACHE_SCHEMA_VERSION.as_bytes());
    if let Ok(policy_json) = serde_json::to_vec(policy.config()) {
        hasher.update(&policy_json);
    }
    for df in discovered {
        hasher.update(df.rel_path.as_bytes());
        hasher.update(&[0]);
        hasher.update(&df.mtime_ns.to_le_bytes());
        hasher.update(&df.len.to_le_bytes());
    }
    hasher.finalize().to_hex().to_string()
}

#[cfg(test)]
mod tests {
    use super::{index_directory_cached, CacheHitKind};
    use facet_policy::{FacetConfig, PolicyEngine};

    #[test]
    fn persistent_redb_cache_supports_cold_snapshot_hit_and_single_file_incremental_update() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        std::fs::create_dir_all(root.join(".facet")).expect("mkdir .facet");
        std::fs::create_dir_all(root.join("src")).expect("mkdir src");
        std::fs::create_dir_all(root.join("db/migrations")).expect("mkdir sql");
        std::fs::write(
            root.join("db/migrations/0001_init.sql"),
            "CREATE TABLE billing.items (id uuid PRIMARY KEY);\n",
        )
        .expect("write sql");
        std::fs::write(
            root.join("src/a.ts"),
            "export type Status = 'draft' | 'paid';\nexport function alpha(): number { return 1; }\n",
        )
        .expect("write a");
        std::fs::write(
            root.join("src/b.ts"),
            "export function beta(): number { return 2; }\n",
        )
        .expect("write b");

        let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");

        // 1. Cold build populates `.facet/index.redb` including SQL & enum predicates!
        let (g1, s1) = index_directory_cached(root, &policy, false).expect("cold");
        assert_eq!(s1.kind, CacheHitKind::ColdBuild);
        assert_eq!(s1.reparsed_files, 3);
        assert!(!g1.predicates.is_empty());
        assert!(g1.name_index.contains_key("alpha"));
        assert!(g1.name_index.contains_key("beta"));

        // 2. Second load with zero modifications hits Tier-1 snapshot fast-path (`reparsed_files == 0`)
        //    even with `EnumMembers` & `TableColumns` predicates present!
        let (g2, s2) = index_directory_cached(root, &policy, false).expect("warm");
        assert_eq!(s2.kind, CacheHitKind::SnapshotHit);
        assert_eq!(s2.reparsed_files, 0);
        assert_eq!(g2.predicates.len(), g1.predicates.len());
        assert!(g2.name_index.contains_key("alpha"));
        assert!(g2.read_file_text("src/a.ts").is_some());

        // 3. Edit ONLY `src/b.ts` (different byte length -> guaranteed fingerprint change).
        std::fs::write(
            root.join("src/b.ts"),
            "export function beta(): number { return 2; }\nexport function gamma(): number { return 3; }\n",
        )
        .expect("edit b");
        let (g3, s3) = index_directory_cached(root, &policy, false).expect("incremental");
        assert_eq!(s3.kind, CacheHitKind::Incremental);
        assert_eq!(s3.reparsed_files, 1);
        assert!(g3.name_index.contains_key("alpha"));
        assert!(g3.name_index.contains_key("gamma"));
    }

    #[test]
    fn a_full_open_of_an_unchanged_repo_does_not_rewrite_the_cache() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        std::fs::create_dir_all(root.join(".facet")).expect("mkdir .facet");
        std::fs::create_dir_all(root.join("src")).expect("mkdir src");
        std::fs::write(
            root.join("src/a.ts"),
            "export function alpha(): number { return 1; }\n",
        )
        .expect("write a");
        let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
        let cache_file = root.join(".facet/index.redb");

        // The daemon opens with every source loaded, which never takes the snapshot path.
        let (first, _) = index_directory_cached(root, &policy, true).expect("cold");
        drop(first);
        let after_cold = std::fs::read(&cache_file).expect("cache after cold open");

        let (second, stats) = index_directory_cached(root, &policy, true).expect("warm");
        assert_eq!(stats.reparsed_files, 0);
        assert!(second.name_index.contains_key("alpha"));
        drop(second);
        let after_warm = std::fs::read(&cache_file).expect("cache after warm open");

        assert!(
            after_cold == after_warm,
            "an open that changed nothing rewrote the cache file"
        );
    }
}
