use facet_core::{
    estimate_tokens, AccessMode, AnchorScheme, AnchorUri, FacetError, PredicateExpr, StructuralHash,
};
use facet_cst::sql::{fold_migrations, EffectiveCatalog};
use facet_cst::{parse_file, ImportRecord, MemberCallRef, ParsedFile, ParsedSymbol, SymbolKind};
use facet_policy::PolicyEngine;
use ignore::WalkBuilder;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap as StdHashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::UNIX_EPOCH;

type EdgeKey = (AnchorUri, AnchorUri, EdgeKind);

/// Semantic relationship between two anchors in the polyglot hypergraph.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum EdgeKind {
    Calls,
    ReferencesType,
    HandlesRoute,
    QueriesTable,
    GovernsTable,
    UsesI18nKey,
    TestsSubject,
    PublishesEvent,
    ConsumesEvent,
    EnqueuesJob,
    CallsApi,
    DefinesContract,
}

impl EdgeKind {
    /// Default causal traversal distance weight (lower = pulled into slices first).
    #[must_use]
    pub const fn default_weight(self) -> u32 {
        match self {
            Self::GovernsTable => 4,
            Self::HandlesRoute | Self::CallsApi | Self::DefinesContract => 5,
            Self::PublishesEvent | Self::ConsumesEvent | Self::EnqueuesJob => 7,
            Self::ReferencesType => 8,
            Self::QueriesTable | Self::UsesI18nKey => 9,
            Self::Calls | Self::TestsSubject => 10,
        }
    }
}

/// Vertex in the polyglot hypergraph representing an addressable `@anchor`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphNode {
    pub anchor: AnchorUri,
    pub name: String,
    pub kind: SymbolKind,
    pub file_path: String,
    pub exported: bool,
    pub byte_span: std::ops::Range<usize>,
    pub hash: StructuralHash,
    pub contract_hash: StructuralHash,
    pub signature_stub: String,
    pub full_body: String,
    pub token_cost_full: usize,
    pub token_cost_stub: usize,
    pub enum_members: Vec<String>,
    pub folded_range: Option<String>,
}

/// Directed typed edge in the polyglot hypergraph.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphEdge {
    pub from: AnchorUri,
    pub to: AnchorUri,
    pub kind: EdgeKind,
    pub weight: u32,
}

/// Lightweight file stat entry discovered when scanning a workspace directory.
#[derive(Debug, Clone)]
pub struct DiscoveredFile {
    pub rel_path: String,
    pub abs_path: PathBuf,
    pub mtime_ns: u128,
    pub len: u64,
}

/// Single file creation, modification, or deletion applied incrementally to a [`PolyglotGraph`].
#[derive(Debug, Clone)]
pub struct FileDelta {
    pub path: String,
    pub content: Option<Arc<str>>,
    pub parsed: Option<Arc<ParsedFile>>,
}

/// In-memory polyglot codebase index supporting O(1) anchor lookup, forward/reverse
/// adjacency traversal, folded PostgreSQL catalogs, and `SIREAD` predicate tracking.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct PolyglotGraph {
    pub files: BTreeMap<String, Arc<str>>,
    pub parsed_files: BTreeMap<String, Arc<ParsedFile>>,
    pub nodes: imbl::OrdMap<AnchorUri, Arc<GraphNode>>,
    pub forward: imbl::HashMap<AnchorUri, Arc<Vec<GraphEdge>>>,
    pub reverse: imbl::HashMap<AnchorUri, Arc<Vec<GraphEdge>>>,
    pub sql_catalog: EffectiveCatalog,
    pub predicates: BTreeMap<PredicateExpr, Vec<String>>,
    /// Maps normalized `"METHOD /path"` -> route handler anchor(s).
    pub route_index: BTreeMap<String, Vec<AnchorUri>>,
    /// Maps bare symbol name -> defining anchor(s).
    pub name_index: imbl::HashMap<String, Vec<AnchorUri>>,
    /// O(1) lookup from method name -> method anchor(s) for DI/object-method call resolution.
    #[serde(default)]
    pub method_index: imbl::HashMap<String, Vec<AnchorUri>>,
    /// O(1) lookup from lowercase full/short SQL table name -> folded SQL table anchor(s).
    #[serde(default)]
    pub table_index: imbl::HashMap<String, Vec<AnchorUri>>,
    /// O(1) lookup from i18n dotted key -> `SymbolKind::I18nKey` anchor(s).
    #[serde(default)]
    pub i18n_index: imbl::HashMap<String, Vec<AnchorUri>>,
    /// O(1) lookup from event name -> `SymbolKind::EventSchema` anchor(s).
    #[serde(default)]
    pub event_schema_index: imbl::HashMap<String, Vec<AnchorUri>>,
    /// O(1) lookup from event name -> `SymbolKind::EventConsumer` anchor(s).
    #[serde(default)]
    pub event_consumer_index: imbl::HashMap<String, Vec<AnchorUri>>,
    /// O(1) lookup from job name -> `SymbolKind::JobHandler` anchor(s).
    #[serde(default)]
    pub job_index: imbl::HashMap<String, Vec<AnchorUri>>,
    /// Anchors of the nodes of each file (`GraphNode::file_path` -> sorted anchors), so what a
    /// file holds is found without scanning every node. Read it through
    /// [`PolyglotGraph::nodes_in_file`].
    #[serde(skip)]
    pub(crate) file_nodes: imbl::HashMap<String, Vec<AnchorUri>>,
    /// Per-file `(line_count, token_count)` cached so slices & benchmarks compute exact
    /// physical footprints without holding 70MB+ of raw source text in warm cache snapshots.
    #[serde(default)]
    pub file_stats: BTreeMap<String, (usize, usize)>,
    /// Optional on-disk repository root for lazy source reads when loaded from warm cache.
    #[serde(skip)]
    pub repo_root: Option<PathBuf>,
    /// Resolved external reference roots (`alias -> abs_path`) mapped to virtual `@ext/<alias>/...` paths.
    #[serde(skip)]
    pub external_roots: BTreeMap<String, PathBuf>,
    pub total_files: usize,
    pub total_lines: usize,
    /// Per-owner edge provenance (`"@sql"`, `"@routes"`, or `rel_path` -> sorted deduplicated edges).
    #[serde(skip)]
    pub(crate) edge_owners: imbl::HashMap<String, Arc<Vec<EdgeKey>>>,
    /// Reference count of owners currently emitting each directed edge.
    #[serde(skip)]
    pub(crate) edge_refs: imbl::HashMap<EdgeKey, u32>,
    /// Reverse dependency index from referenced symbol/method/event/job/op name -> referencing file paths.
    #[serde(skip)]
    pub(crate) name_dependents: imbl::HashMap<String, Arc<BTreeSet<String>>>,
    /// True when provenance indexes are populated and `apply_file_deltas` can update incrementally.
    #[serde(skip)]
    pub(crate) incremental_ready: bool,
    /// The packages the repository defines, name -> directory, read from its `package.json`
    /// files when first asked for.
    #[serde(skip)]
    pub(crate) own_packages: OnceLock<BTreeMap<String, String>>,
}

/// Resolves `workspace.extra_roots` relative to `repo_root`, returning `(alias -> abs_dir)`
/// for every configured root that currently exists on disk.
#[must_use]
pub fn resolve_external_roots(
    repo_root: &Path,
    policy: &PolicyEngine,
) -> BTreeMap<String, PathBuf> {
    let mut out = BTreeMap::new();
    for ext in &policy.config().workspace.extra_roots {
        let alias = ext.alias.trim();
        if alias.is_empty() || alias.contains('/') || alias.contains('\\') || alias.contains("..") {
            continue;
        }
        let raw = Path::new(&ext.path);
        let abs = if raw.is_absolute() {
            raw.to_path_buf()
        } else {
            repo_root.join(raw)
        };
        if abs.is_dir() {
            out.insert(alias.to_owned(), abs);
        }
    }
    out
}

impl PolyglotGraph {
    /// Walks an existing repository (and any configured read-only `workspace.extra_roots`)
    /// in parallel, pruning ignored build/bake folders before descending and enforcing
    /// `workspace.max_json_bytes` & `PolicyEngine`'s `[forbidden]` rules.
    #[must_use]
    pub fn discover_files(repo_root: &Path, policy: &PolicyEngine) -> Vec<DiscoveredFile> {
        let mut out = walk_single_root(repo_root, None, policy, WalkScope::Indexable);
        for (alias, ext_root) in resolve_external_roots(repo_root, policy) {
            let prefix = format!("@ext/{alias}");
            out.extend(walk_single_root(
                &ext_root,
                Some(&prefix),
                policy,
                WalkScope::Indexable,
            ));
        }
        out.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
        out
    }

    /// Every file of the repository itself, whatever its type or size: the files the index
    /// reads plus the ones it skips (documents, lock files, assets). The same ignore and
    /// forbidden rules apply, so build output and secrets stay out.
    pub fn discover_all_files(repo_root: &Path, policy: &PolicyEngine) -> Vec<DiscoveredFile> {
        let mut out = walk_single_root(repo_root, None, policy, WalkScope::EveryFile);
        out.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
        out
    }

    /// Scans an existing repository on disk in parallel (respecting `.gitignore` and
    /// `PolicyEngine`'s `[forbidden]` rules) and builds the full polyglot hypergraph.
    pub fn index_directory(repo_root: &Path, policy: &PolicyEngine) -> Result<Self, FacetError> {
        let discovered = Self::discover_files(repo_root, policy);
        let loaded: Vec<(String, String)> = discovered
            .into_par_iter()
            .filter_map(|df| {
                let text = std::fs::read_to_string(&df.abs_path).ok()?;
                Some((df.rel_path, text))
            })
            .collect();

        let files: BTreeMap<String, String> = loaded.into_iter().collect();
        let mut graph = Self::build_from_files(files, policy)?;
        graph.repo_root = Some(repo_root.to_path_buf());
        graph.external_roots = resolve_external_roots(repo_root, policy);
        Ok(graph)
    }

    /// Builds a [`PolyglotGraph`] purely from an in-memory map of `(rel_path -> source_text)`.
    /// Enables deterministic testing and instant MVCC snapshot re-indexing without disk I/O.
    pub fn build_from_files(
        files: BTreeMap<String, String>,
        policy: &PolicyEngine,
    ) -> Result<Self, FacetError> {
        let entries: Vec<(&String, &String)> = files
            .iter()
            .filter(|(p, _)| !policy.is_path_forbidden(p))
            .collect();

        let parsed: Vec<ParsedFile> = entries
            .par_iter()
            .filter_map(|(path, src)| parse_file(path, src).ok())
            .collect();

        let files_arc: BTreeMap<String, Arc<str>> =
            files.into_iter().map(|(k, v)| (k, Arc::from(v))).collect();
        let mut parsed_files = BTreeMap::new();
        for pf in parsed {
            parsed_files.insert(pf.rel_path.clone(), Arc::new(pf));
        }

        Self::build_from_parsed_arc(files_arc, parsed_files, policy)
    }

    /// Reads raw file text either from the in-memory snapshot map or lazily from `repo_root`
    /// (or configured `external_roots` for `@ext/<alias>/...` paths) when loaded from warm cache.
    #[must_use]
    pub fn read_file_text<'a>(&'a self, rel_path: &str) -> Option<Cow<'a, str>> {
        if let Some(in_mem) = self.files.get(rel_path) {
            return Some(Cow::Borrowed(in_mem.as_ref()));
        }
        if let Some(after_ext) = rel_path.strip_prefix("@ext/") {
            let (alias, inner) = after_ext.split_once('/')?;
            let ext_root = self.external_roots.get(alias)?;
            return std::fs::read_to_string(ext_root.join(inner))
                .ok()
                .map(Cow::Owned);
        }
        let root = self.repo_root.as_ref()?;
        std::fs::read_to_string(root.join(rel_path))
            .ok()
            .map(Cow::Owned)
    }

    /// The nodes whose `file_path` is `rel_path`, in anchor order.
    pub fn nodes_in_file<'a>(&'a self, rel_path: &str) -> impl Iterator<Item = &'a GraphNode> + 'a {
        self.file_nodes
            .get(rel_path)
            .into_iter()
            .flatten()
            .filter_map(|anchor| self.nodes.get(anchor))
            .map(Arc::as_ref)
    }

    /// Assembles a complete [`PolyglotGraph`] from already-parsed [`ParsedFile`] entries
    /// (shared by cold scans and persistent incremental `redb` cache reloads).
    pub fn build_from_parsed(
        files: BTreeMap<String, String>,
        parsed_files: BTreeMap<String, ParsedFile>,
        policy: &PolicyEngine,
    ) -> Result<Self, FacetError> {
        let files_arc: BTreeMap<String, Arc<str>> =
            files.into_iter().map(|(k, v)| (k, Arc::from(v))).collect();
        let parsed_arc: BTreeMap<String, Arc<ParsedFile>> = parsed_files
            .into_iter()
            .map(|(k, v)| (k, Arc::new(v)))
            .collect();
        Self::build_from_parsed_arc(files_arc, parsed_arc, policy)
    }

    /// Assembles a complete [`PolyglotGraph`] from `Arc`-shared source strings and parsed files.
    pub fn build_from_parsed_arc(
        files: BTreeMap<String, Arc<str>>,
        parsed_files: BTreeMap<String, Arc<ParsedFile>>,
        policy: &PolicyEngine,
    ) -> Result<Self, FacetError> {
        let mut file_stats = BTreeMap::new();
        for (path, src) in &files {
            file_stats.insert(path.clone(), (src.lines().count(), estimate_tokens(src)));
        }
        Self::build_from_cached_parts_arc(files, file_stats, parsed_files, policy, None)
    }

    /// Assembles a [`PolyglotGraph`] from cached per-file stats and parsed metadata without
    /// requiring all physical source strings to be loaded into memory when `repo_root` is set.
    pub fn build_from_cached_parts(
        files: BTreeMap<String, String>,
        file_stats: BTreeMap<String, (usize, usize)>,
        parsed_files: BTreeMap<String, ParsedFile>,
        policy: &PolicyEngine,
        repo_root: Option<PathBuf>,
    ) -> Result<Self, FacetError> {
        let files_arc: BTreeMap<String, Arc<str>> =
            files.into_iter().map(|(k, v)| (k, Arc::from(v))).collect();
        let parsed_arc: BTreeMap<String, Arc<ParsedFile>> = parsed_files
            .into_iter()
            .map(|(k, v)| (k, Arc::new(v)))
            .collect();
        Self::build_from_cached_parts_arc(files_arc, file_stats, parsed_arc, policy, repo_root)
    }

    /// Assembles a [`PolyglotGraph`] from `Arc`-shared cached per-file stats and parsed metadata.
    pub fn build_from_cached_parts_arc(
        files: BTreeMap<String, Arc<str>>,
        file_stats: BTreeMap<String, (usize, usize)>,
        parsed_files: BTreeMap<String, Arc<ParsedFile>>,
        policy: &PolicyEngine,
        repo_root: Option<PathBuf>,
    ) -> Result<Self, FacetError> {
        let external_roots = repo_root
            .as_deref()
            .map(|r| resolve_external_roots(r, policy))
            .unwrap_or_default();
        let total_files = file_stats.len().max(files.len());
        let total_lines = file_stats.values().map(|(l, _)| *l).sum();
        let mut graph = Self {
            total_files,
            total_lines,
            file_stats,
            repo_root,
            external_roots,
            files,
            parsed_files,
            ..Self::default()
        };

        // 1. Fold numbered SQL migrations into effective virtual tables & RLS policies.
        let migrations_prefix = policy
            .config()
            .linkers
            .sql
            .migrations_dir
            .trim_end_matches('/');
        let sql_migrations: Vec<(String, String)> = graph
            .files
            .iter()
            .filter(|(p, _)| {
                p.ends_with(".sql")
                    && (p.starts_with(&format!("{migrations_prefix}/"))
                        || p.contains("/migrations/"))
            })
            .map(|(p, s)| (p.clone(), s.to_string()))
            .collect();

        if !sql_migrations.is_empty() {
            graph.sql_catalog = fold_migrations(&sql_migrations)?;
        }

        // 2. Register folded SQL tables & RLS policies as first-class vertices using each
        //    table's real migration directory (supports multi-module `modules/*/db/migrations`).
        let tables_snapshot = graph.sql_catalog.tables.clone();
        let policies_snapshot = graph.sql_catalog.policies.clone();
        for (tbl_name, eff_table) in &tables_snapshot {
            let matching_policies: Vec<&facet_cst::sql::EffectivePolicy> = policies_snapshot
                .values()
                .filter(|p| p.table == *tbl_name)
                .collect();
            let virtual_ddl = eff_table.render_virtual_ddl(&matching_policies);
            let tbl_dir = parent_dir(&eff_table.first_migration).unwrap_or(migrations_prefix);
            let tbl_anchor =
                AnchorUri::new(AnchorScheme::Sql, tbl_dir, format!("table:{tbl_name}"))?;
            let folded_range = if eff_table.first_migration == eff_table.last_migration {
                Some(eff_table.first_migration.clone())
            } else {
                Some(format!(
                    "{}..{}",
                    eff_table.first_migration, eff_table.last_migration
                ))
            };
            let hash = StructuralHash::from_str_content(&virtual_ddl);
            let tok = estimate_tokens(&virtual_ddl);
            graph.insert_node(GraphNode {
                anchor: tbl_anchor.clone(),
                name: tbl_name.clone(),
                kind: SymbolKind::SqlTable,
                file_path: eff_table.last_migration.clone(),
                exported: true,
                byte_span: 0..virtual_ddl.len(),
                hash: hash.clone(),
                contract_hash: hash,
                signature_stub: virtual_ddl.clone(),
                full_body: virtual_ddl,
                token_cost_full: tok,
                token_cost_stub: tok,
                enum_members: eff_table.column_names(),
                folded_range,
            });
            graph.predicates.insert(
                PredicateExpr::TableColumns {
                    table: tbl_name.clone(),
                },
                eff_table.column_names(),
            );

            for pol in matching_policies {
                let pol_dir = parent_dir(&pol.source_file).unwrap_or(tbl_dir);
                let pol_anchor = AnchorUri::new(
                    AnchorScheme::Sql,
                    pol_dir,
                    format!("policy:{}.{}", pol.table, pol.name),
                )?;
                let pol_hash = StructuralHash::from_str_content(&pol.raw_sql);
                let pol_tok = estimate_tokens(&pol.raw_sql);
                graph.insert_node(GraphNode {
                    anchor: pol_anchor.clone(),
                    name: format!("{}.{}", pol.table, pol.name),
                    kind: SymbolKind::SqlPolicy,
                    file_path: pol.source_file.clone(),
                    exported: true,
                    byte_span: 0..pol.raw_sql.len(),
                    hash: pol_hash.clone(),
                    contract_hash: pol_hash,
                    signature_stub: pol.raw_sql.clone(),
                    full_body: pol.raw_sql.clone(),
                    token_cost_full: pol_tok,
                    token_cost_stub: pol_tok,
                    enum_members: Vec::new(),
                    folded_range: None,
                });
                // Bidirectional link: table <-> policy so mounting a table ALWAYS pulls its RLS policy!
                graph.add_owned_edge(
                    "@sql",
                    pol_anchor.clone(),
                    tbl_anchor.clone(),
                    EdgeKind::GovernsTable,
                );
                graph.add_owned_edge(
                    "@sql",
                    tbl_anchor.clone(),
                    pol_anchor,
                    EdgeKind::GovernsTable,
                );
            }
        }

        // 3. Register all parsed symbols across code/JSON/TOML files (excluding raw SQL files already folded).
        let migration_set: BTreeSet<String> =
            graph.sql_catalog.migration_files.iter().cloned().collect();
        let parsed_list: Vec<Arc<ParsedFile>> = graph.parsed_files.values().cloned().collect();
        let is_folded_migration = |pf: &ParsedFile| {
            pf.scheme == AnchorScheme::Sql && migration_set.contains(&pf.rel_path)
        };
        let nodes_per_file: Vec<Vec<GraphNode>> = parsed_list
            .par_iter()
            .map(|pf| {
                if is_folded_migration(pf) {
                    Vec::new()
                } else {
                    graph.file_nodes(pf)
                }
            })
            .collect();
        for (pf, nodes) in parsed_list.iter().zip(nodes_per_file) {
            if !is_folded_migration(pf) {
                graph.insert_file_nodes(pf, nodes);
            }
        }

        // 4. Wire intra-language & cross-layer edges in O(1) per reference.
        graph.rebuild_i18n_prefix_predicates();

        // 4a. Route registrations across all files first so UI `api_calls` resolve deterministically.
        graph.rebuild_routes();

        // 4a-bis. Register physical SQL table aliases declared by Prisma `@@map("...")` and
        //         Drizzle `pgTable('...', ...)` models so pure ORM queries link seamlessly even
        //         when no raw `.sql` migrations exist!
        for pf in &parsed_list {
            graph.register_schema_aliases_for(pf);
        }

        // Resolving a file's references only reads the indexes built above, so every file is
        // resolved in parallel; the edges are then added in file order, as a serial pass would.
        let edges_per_file: Vec<Vec<EdgeKey>> = parsed_list
            .par_iter()
            .map(|pf| graph.file_edges(pf, policy))
            .collect();
        for (pf, edges) in parsed_list.iter().zip(edges_per_file) {
            for (from, to, kind) in edges {
                graph.add_owned_edge(&pf.rel_path, from, to, kind);
            }
        }
        graph.index_all_dependents(&parsed_list);

        graph.incremental_ready = true;
        let _ = AccessMode::Writable;
        Ok(graph)
    }

    /// Applies one or more file creations, modifications, or deletions incrementally to this
    /// graph while preserving bit-exact equivalence with a full from-scratch rebuild.
    ///
    /// Falls back transparently to a full rebuild when the graph was restored from a Tier-1
    /// snapshot without parsed metadata (`!incremental_ready`) or when any `.sql` file is touched.
    pub fn apply_file_deltas(
        &mut self,
        deltas: Vec<FileDelta>,
        policy: &PolicyEngine,
    ) -> Result<(), FacetError> {
        if deltas.is_empty() {
            return Ok(());
        }

        let mut deltas_by_path: BTreeMap<String, FileDelta> = BTreeMap::new();
        for delta in deltas {
            deltas_by_path.insert(delta.path.clone(), delta);
        }

        let needs_full_rebuild = !self.incremental_ready
            || deltas_by_path.iter().any(|(path, delta)| {
                path.ends_with(".sql")
                    || self
                        .parsed_files
                        .get(path)
                        .is_some_and(|pf| pf.scheme == AnchorScheme::Sql)
                    || delta
                        .parsed
                        .as_ref()
                        .is_some_and(|pf| pf.scheme == AnchorScheme::Sql)
            });

        if needs_full_rebuild {
            let mut files = self.files.clone();
            let mut file_stats = self.file_stats.clone();
            let mut parsed_files = self.parsed_files.clone();
            let repo_root = self.repo_root.clone();
            for (path, delta) in deltas_by_path {
                if let Some(src) = delta.content {
                    let stats = (src.lines().count(), estimate_tokens(&src));
                    file_stats.insert(path.clone(), stats);
                    files.insert(path.clone(), src);
                } else {
                    file_stats.remove(&path);
                    files.remove(&path);
                }
                if let Some(pf) = delta.parsed {
                    parsed_files.insert(path, pf);
                } else {
                    parsed_files.remove(&path);
                }
            }
            *self = Self::build_from_cached_parts_arc(
                files,
                file_stats,
                parsed_files,
                policy,
                repo_root,
            )?;
            return Ok(());
        }

        // Capture old parsed files before mutation so we can diff affected linker classes.
        let mut old_parsed: BTreeMap<String, Option<Arc<ParsedFile>>> = BTreeMap::new();
        let mut deleted_paths: Vec<String> = Vec::new();
        let mut surviving_paths: Vec<String> = Vec::new();

        // 1. Unregister old nodes, schema aliases, and dependents for each delta path.
        for path in deltas_by_path.keys() {
            let old_pf = self.parsed_files.get(path).cloned();
            if let Some(pf) = &old_pf {
                self.unregister_schema_aliases_for(pf);
                self.unregister_file_nodes(pf);
                self.unindex_dependents(pf);
            }
            old_parsed.insert(path.clone(), old_pf);
        }

        // 2. Update `files`, `parsed_files`, `file_stats`, `total_files`, and `total_lines`.
        for (path, delta) in &deltas_by_path {
            let old_lines = self.file_stats.get(path).map_or(0, |(l, _)| *l);
            if let Some(src) = &delta.content {
                let new_lines = src.lines().count();
                let new_tokens = estimate_tokens(src);
                self.total_lines = self.total_lines.saturating_sub(old_lines) + new_lines;
                self.file_stats
                    .insert(path.clone(), (new_lines, new_tokens));
                self.files.insert(path.clone(), Arc::clone(src));
            } else {
                self.total_lines = self.total_lines.saturating_sub(old_lines);
                self.file_stats.remove(path);
                self.files.remove(path);
            }

            if let Some(pf) = &delta.parsed {
                self.parsed_files.insert(path.clone(), Arc::clone(pf));
                surviving_paths.push(path.clone());
            } else {
                self.parsed_files.remove(path);
                deleted_paths.push(path.clone());
            }
        }
        self.total_files = self.file_stats.len().max(self.files.len());

        // 3. Register new nodes and schema aliases for surviving delta files.
        for path in &surviving_paths {
            if let Some(pf) = self.parsed_files.get(path).cloned() {
                self.register_file_nodes(&pf);
                self.register_schema_aliases_for(&pf);
            }
        }

        // 4. Collect affected classes from old ∪ new symbols.
        let mut changed_names: BTreeSet<String> = BTreeSet::new();
        let mut i18n_changed = false;
        let mut table_changed = false;
        let mut events_or_jobs_changed = false;
        let mut schema_model_tables_touched: BTreeSet<String> = BTreeSet::new();

        for (path, delta) in &deltas_by_path {
            let old_pf = old_parsed.get(path).and_then(|o| o.as_deref());
            let new_pf = delta.parsed.as_deref();

            collect_changed_symbol_names(old_pf, new_pf, &mut changed_names);

            if i18n_profile(old_pf) != i18n_profile(new_pf) {
                i18n_changed = true;
            }
            if schema_table_profile(old_pf) != schema_table_profile(new_pf) {
                table_changed = true;
            }
            if event_job_profile(old_pf) != event_job_profile(new_pf) {
                events_or_jobs_changed = true;
            }
            for pf in [old_pf, new_pf].into_iter().flatten() {
                for sym in &pf.symbols {
                    if sym.kind == SymbolKind::SchemaModel {
                        schema_model_tables_touched.insert(sym.name.to_ascii_lowercase());
                    }
                }
            }
        }

        for tbl_lower in &schema_model_tables_touched {
            self.recompute_table_columns_predicate(tbl_lower);
        }

        // 5. Recompute i18n prefix predicates when i18n keys changed.
        if i18n_changed {
            self.rebuild_i18n_prefix_predicates();
        }

        // 6. Rebuild routes & detect `routes_changed`.
        let had_routes = !self.route_index.is_empty();
        let any_file_has_routes = self.parsed_files.values().any(|pf| !pf.routes.is_empty());
        let routes_changed = if had_routes || any_file_has_routes {
            let old_routes = self.route_index.clone();
            self.rebuild_routes();
            old_routes != self.route_index
        } else {
            false
        };

        // 7. Compute sorted relink set `R`.
        let mut relink_set: BTreeSet<String> = BTreeSet::new();
        for path in &surviving_paths {
            relink_set.insert(path.clone());
        }
        for name in &changed_names {
            if let Some(deps) = self.name_dependents.get(name) {
                for dep_path in deps.iter() {
                    if self.parsed_files.contains_key(dep_path) {
                        relink_set.insert(dep_path.clone());
                    }
                }
            }
        }
        if routes_changed || table_changed || i18n_changed || events_or_jobs_changed {
            for (path, pf) in &self.parsed_files {
                let needs_relink = (routes_changed && !pf.api_calls.is_empty())
                    || (table_changed && !pf.table_refs.is_empty())
                    || (i18n_changed && !pf.i18n_refs.is_empty())
                    || (events_or_jobs_changed
                        && (!pf.event_refs.is_empty() || !pf.job_refs.is_empty()));
                if needs_relink {
                    relink_set.insert(path.clone());
                }
            }
        }

        // 8. Tear down edges for deleted files, then relink every file in `R`.
        for path in &deleted_paths {
            self.remove_owner_edges(path);
        }
        for path in &relink_set {
            self.remove_owner_edges(path);
            if let Some(pf) = self.parsed_files.get(path).cloned() {
                self.link_file(&pf, policy);
            }
        }

        // 9. Re-index dependents for surviving delta files.
        for path in &surviving_paths {
            if let Some(pf) = self.parsed_files.get(path).cloned() {
                self.index_dependents(&pf);
            }
        }

        Ok(())
    }

    /// Validates internal edge provenance and index invariants (used by equivalence tests).
    #[doc(hidden)]
    pub fn verify_edge_provenance(&self) -> Result<(), String> {
        if !self.incremental_ready {
            return Err("graph is not incremental_ready".to_owned());
        }
        let mut expected_refs: imbl::HashMap<EdgeKey, u32> = imbl::HashMap::new();
        for (owner, keys) in &self.edge_owners {
            if keys.is_empty() {
                return Err(format!("empty edge_owners entry for `{owner}`"));
            }
            for w in keys.windows(2) {
                if w[0] >= w[1] {
                    return Err(format!(
                        "unsorted/duplicate edge_owners entry for `{owner}`"
                    ));
                }
            }
            for k in keys.iter() {
                *expected_refs.entry(k.clone()).or_insert(0) += 1;
            }
        }
        if expected_refs != self.edge_refs {
            return Err(format!(
                "edge_refs mismatch: expected {} entries, got {}",
                expected_refs.len(),
                self.edge_refs.len()
            ));
        }
        for (key, &count) in &self.edge_refs {
            if count == 0 {
                return Err(format!("zero refcount in edge_refs for {key:?}"));
            }
            let (from, to, kind) = key;
            let in_fwd = self
                .forward
                .get(from)
                .is_some_and(|v| v.iter().any(|e| &e.to == to && e.kind == *kind));
            let in_rev = self
                .reverse
                .get(to)
                .is_some_and(|v| v.iter().any(|e| &e.from == from && e.kind == *kind));
            if !in_fwd || !in_rev {
                return Err(format!(
                    "edge_refs key {key:?} missing from forward({in_fwd})/reverse({in_rev})"
                ));
            }
        }
        let mut fwd_count = 0usize;
        for (from, edges) in &self.forward {
            if edges.is_empty() {
                return Err(format!("empty forward vec for `{from}`"));
            }
            for e in edges.iter() {
                fwd_count += 1;
                if !self
                    .edge_refs
                    .contains_key(&(e.from.clone(), e.to.clone(), e.kind))
                {
                    return Err(format!("forward edge {e:?} missing from edge_refs"));
                }
            }
        }
        if fwd_count != self.edge_refs.len() {
            return Err(format!(
                "forward edge count {fwd_count} != edge_refs len {}",
                self.edge_refs.len()
            ));
        }
        for (to, edges) in &self.reverse {
            if edges.is_empty() {
                return Err(format!("empty reverse vec for `{to}`"));
            }
        }
        Ok(())
    }

    fn register_file_nodes(&mut self, pf: &ParsedFile) {
        let nodes = self.file_nodes(pf);
        self.insert_file_nodes(pf, nodes);
    }

    /// Builds the node of each symbol in `pf`, in symbol order: its body text and token
    /// costs. It reads only the loaded sources, so files can be prepared in parallel.
    fn file_nodes(&self, pf: &ParsedFile) -> Vec<GraphNode> {
        let maybe_src = self.files.get(&pf.rel_path);
        pf.symbols
            .iter()
            .map(|sym| {
                let (body, tok_full) = if let Some(src) = maybe_src {
                    let b = src
                        .get(sym.byte_span.clone())
                        .unwrap_or(&sym.signature_stub)
                        .to_owned();
                    let t = estimate_tokens(&b);
                    (b, t)
                } else {
                    let t = (sym.byte_span.len().saturating_add(3) / 4).max(1);
                    (String::new(), t)
                };
                GraphNode {
                    anchor: sym.anchor.clone(),
                    name: sym.name.clone(),
                    kind: sym.kind,
                    file_path: pf.rel_path.clone(),
                    exported: sym.exported,
                    byte_span: sym.byte_span.clone(),
                    hash: sym.hash.clone(),
                    contract_hash: sym.contract_hash.clone(),
                    signature_stub: sym.signature_stub.clone(),
                    full_body: body,
                    token_cost_full: tok_full,
                    token_cost_stub: estimate_tokens(&sym.signature_stub),
                    enum_members: sym.enum_members.clone(),
                    folded_range: None,
                }
            })
            .collect()
    }

    /// Adds the nodes built by [`Self::file_nodes`] and the predicates their symbols define.
    fn insert_file_nodes(&mut self, pf: &ParsedFile, nodes: Vec<GraphNode>) {
        if package_dir_of_manifest(&pf.rel_path).is_some() {
            self.own_packages = OnceLock::new();
        }
        for (sym, node) in pf.symbols.iter().zip(nodes) {
            if sym.kind == SymbolKind::Enum && !sym.enum_members.is_empty() {
                self.predicates.insert(
                    PredicateExpr::EnumMembers {
                        anchor: sym.anchor.clone(),
                    },
                    sym.enum_members.clone(),
                );
            } else if sym.kind == SymbolKind::SchemaModel && !sym.enum_members.is_empty() {
                self.predicates.insert(
                    PredicateExpr::TableColumns {
                        table: sym.name.to_ascii_lowercase(),
                    },
                    sym.enum_members.clone(),
                );
            }
            self.insert_node(node);
        }
    }

    fn unregister_file_nodes(&mut self, pf: &ParsedFile) {
        if package_dir_of_manifest(&pf.rel_path).is_some() {
            self.own_packages = OnceLock::new();
        }
        for sym in &pf.symbols {
            if let Some(node) = self.nodes.remove(&sym.anchor) {
                remove_from_index(&mut self.file_nodes, &node.file_path, &sym.anchor);
            }
            remove_from_index(&mut self.name_index, &sym.name, &sym.anchor);
            match sym.kind {
                SymbolKind::Method => {
                    remove_from_index(&mut self.method_index, &sym.name, &sym.anchor);
                }
                SymbolKind::SqlTable => {
                    let full_lower = sym.name.to_ascii_lowercase();
                    remove_from_index(&mut self.table_index, &full_lower, &sym.anchor);
                    if let Some((_, short)) = full_lower.rsplit_once('.') {
                        remove_from_index(&mut self.table_index, short, &sym.anchor);
                    }
                }
                SymbolKind::SchemaModel => {
                    unregister_schema_table_aliases(&mut self.table_index, &sym.name, &sym.anchor);
                }
                SymbolKind::I18nKey => {
                    remove_from_index(&mut self.i18n_index, &sym.name, &sym.anchor);
                }
                SymbolKind::EventSchema => {
                    remove_from_index(&mut self.event_schema_index, &sym.name, &sym.anchor);
                }
                SymbolKind::EventConsumer => {
                    remove_from_index(&mut self.event_consumer_index, &sym.name, &sym.anchor);
                }
                SymbolKind::JobHandler => {
                    remove_from_index(&mut self.job_index, &sym.name, &sym.anchor);
                }
                _ => {}
            }
            if sym.kind == SymbolKind::Enum && !sym.enum_members.is_empty() {
                self.predicates.remove(&PredicateExpr::EnumMembers {
                    anchor: sym.anchor.clone(),
                });
            }
        }
    }

    fn register_schema_aliases_for(&mut self, pf: &ParsedFile) {
        for tref in &pf.table_refs {
            if self
                .nodes
                .get(&tref.from_anchor)
                .is_some_and(|n| n.kind == SymbolKind::SchemaModel)
            {
                register_schema_table_aliases(
                    &mut self.table_index,
                    &tref.table_name,
                    &tref.from_anchor,
                );
            }
        }
    }

    fn unregister_schema_aliases_for(&mut self, pf: &ParsedFile) {
        for tref in &pf.table_refs {
            if self
                .nodes
                .get(&tref.from_anchor)
                .is_some_and(|n| n.kind == SymbolKind::SchemaModel)
            {
                unregister_schema_table_aliases(
                    &mut self.table_index,
                    &tref.table_name,
                    &tref.from_anchor,
                );
            }
        }
    }

    fn recompute_table_columns_predicate(&mut self, table_lower: &str) {
        let pred = PredicateExpr::TableColumns {
            table: table_lower.to_owned(),
        };
        let mut value: Option<Vec<String>> = self
            .sql_catalog
            .tables
            .get(table_lower)
            .map(facet_cst::sql::EffectiveTable::column_names);

        if let Some(cands) = self.table_index.get(table_lower) {
            let mut matching_files: BTreeSet<&str> = BTreeSet::new();
            for anchor in cands {
                if let Some(node) = self.nodes.get(anchor) {
                    if node.kind == SymbolKind::SchemaModel
                        && node.name.eq_ignore_ascii_case(table_lower)
                        && !node.enum_members.is_empty()
                    {
                        matching_files.insert(node.file_path.as_str());
                    }
                }
            }
            if let Some(&last_file) = matching_files.iter().next_back() {
                if let Some(pf) = self.parsed_files.get(last_file) {
                    for sym in &pf.symbols {
                        if sym.kind == SymbolKind::SchemaModel
                            && sym.name.eq_ignore_ascii_case(table_lower)
                            && !sym.enum_members.is_empty()
                        {
                            value = Some(sym.enum_members.clone());
                        }
                    }
                }
            }
        }

        if let Some(cols) = value {
            self.predicates.insert(pred, cols);
        } else {
            self.predicates.remove(&pred);
        }
    }

    fn rebuild_i18n_prefix_predicates(&mut self) {
        self.predicates
            .retain(|k, _| !matches!(k, PredicateExpr::I18nPrefix { .. }));
        let mut i18n_prefixes: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for key in self.i18n_index.keys() {
            if let Some((prefix, _)) = key.split_once('.') {
                i18n_prefixes
                    .entry(format!("{prefix}.*"))
                    .or_default()
                    .insert(key.clone());
            }
        }
        for (prefix, keys) in i18n_prefixes {
            self.predicates.insert(
                PredicateExpr::I18nPrefix { prefix },
                keys.into_iter().collect(),
            );
        }
    }

    fn rebuild_routes(&mut self) {
        self.remove_owner_edges("@routes");
        self.route_index.clear();
        let routes_work: Vec<(String, AnchorUri)> = self
            .parsed_files
            .values()
            .flat_map(|pf| {
                pf.routes.iter().map(|r| {
                    (
                        format!("{} {}", r.method.to_ascii_uppercase(), r.path),
                        r.handler_anchor.clone(),
                    )
                })
            })
            .collect();
        for (key, handler_anchor) in routes_work {
            if let Some(target) = self.resolve_symbol_in_or_near(&handler_anchor) {
                insert_sorted(
                    self.route_index.entry(key.clone()).or_default(),
                    target.clone(),
                );
                if let Ok(route_anchor) = AnchorUri::new(AnchorScheme::Http, key, "route") {
                    self.add_owned_edge("@routes", route_anchor, target, EdgeKind::HandlesRoute);
                }
            }
        }
        let route_pred = PredicateExpr::RouteTable {
            prefix: "/".to_owned(),
        };
        if self.route_index.is_empty() {
            self.predicates.remove(&route_pred);
        } else {
            self.predicates
                .insert(route_pred, self.route_index.keys().cloned().collect());
        }
    }

    /// Wires one file's edges into the graph.
    fn link_file(&mut self, pf: &ParsedFile, policy: &PolicyEngine) {
        for (from, to, kind) in self.file_edges(pf, policy) {
            self.add_owned_edge(&pf.rel_path, from, to, kind);
        }
    }

    /// Computes the edges that leave `pf`'s symbols, in the order they are added. It only
    /// reads the node and name indexes, never other edges, so files can be resolved in
    /// parallel once every node is registered.
    fn file_edges(&self, pf: &ParsedFile, policy: &PolicyEngine) -> Vec<EdgeKey> {
        let mut edges: Vec<EdgeKey> = Vec::new();

        // 4b. SQL / ORM / Prisma / Drizzle table references (module-schema-aware O(1) resolution!).
        for tref in &pf.table_refs {
            let from_is_schema_model = self
                .nodes
                .get(&tref.from_anchor)
                .is_some_and(|n| n.kind == SymbolKind::SchemaModel);
            if from_is_schema_model {
                // Link Prisma `@@map("...")` / Drizzle `pgTable('...', ...)` to matching folded SQL table if present.
                if let Some(sql_tbl) = self.find_sql_table_only(&pf.rel_path, &tref.table_name) {
                    if sql_tbl != tref.from_anchor {
                        edges.push((tref.from_anchor.clone(), sql_tbl, EdgeKind::DefinesContract));
                    }
                }
            } else if let Some(tbl_anchor) =
                self.find_table_anchor_near(&pf.rel_path, &tref.table_name)
            {
                if tbl_anchor != tref.from_anchor {
                    edges.push((tref.from_anchor.clone(), tbl_anchor, EdgeKind::QueriesTable));
                }
            }
        }

        // 4c. i18n & domain error key references (flat + nested `*.errors.*` / `*.permissions.*`).
        let primary_locale = policy.config().linkers.i18n.primary_locale.as_str();
        for iref in &pf.i18n_refs {
            if let Some(i18n_anchor) =
                self.find_i18n_anchor_near(&pf.rel_path, &iref.key, primary_locale)
            {
                edges.push((iref.from_anchor.clone(), i18n_anchor, EdgeKind::UsesI18nKey));
            }
        }

        // 4d. Async domain events (`PublishesEvent` & `ConsumesEvent`).
        for eref in &pf.event_refs {
            let schemas = self
                .event_schema_index
                .get(&eref.event_name)
                .cloned()
                .unwrap_or_default();
            let consumers = self
                .event_consumer_index
                .get(&eref.event_name)
                .cloned()
                .unwrap_or_default();
            if eref.is_publish {
                for s in &schemas {
                    if s != &eref.from_anchor {
                        edges.push((
                            eref.from_anchor.clone(),
                            s.clone(),
                            EdgeKind::PublishesEvent,
                        ));
                    }
                }
                for c in &consumers {
                    if c != &eref.from_anchor {
                        edges.push((
                            eref.from_anchor.clone(),
                            c.clone(),
                            EdgeKind::PublishesEvent,
                        ));
                    }
                }
            } else {
                for s in &schemas {
                    if s != &eref.from_anchor {
                        edges.push((s.clone(), eref.from_anchor.clone(), EdgeKind::ConsumesEvent));
                    }
                }
            }
        }

        // 4e. Background job / queue enqueues (`EnqueuesJob`).
        for jref in &pf.job_refs {
            if let Some(handlers) = self.job_index.get(&jref.job_name).cloned() {
                for h in handlers {
                    if h != jref.from_anchor {
                        edges.push((jref.from_anchor.clone(), h, EdgeKind::EnqueuesJob));
                    }
                }
            }
        }

        // 4f. Outbound UI-to-API client / Server Action calls (`CallsApi`) and
        //     OpenAPI contract operations (`DefinesContract` -> backend route handler).
        for ac in &pf.api_calls {
            if let Some(route_handler) =
                self.find_route_anchor_near(&pf.rel_path, &ac.method, &ac.path)
            {
                if route_handler != ac.from_anchor {
                    // A test that calls a route over HTTP is a test of that route's handler.
                    let edge_kind = match self.nodes.get(&ac.from_anchor).map(|n| n.kind) {
                        Some(SymbolKind::ContractOperation) => EdgeKind::DefinesContract,
                        Some(SymbolKind::TestCase) => EdgeKind::TestsSubject,
                        _ => EdgeKind::CallsApi,
                    };
                    edges.push((ac.from_anchor.clone(), route_handler, edge_kind));
                }
            }
        }

        // 4g. GraphQL (`Query.foo` / `Mutation.bar`) & Protobuf (`Service.Rpc`) contract
        //     operations link to matching backend resolver / RPC handler functions or methods.
        for sym in &pf.symbols {
            if sym.kind == SymbolKind::ContractOperation
                && matches!(pf.scheme, AnchorScheme::Graphql | AnchorScheme::Proto)
            {
                if let Some((_, op_name)) = sym.name.rsplit_once('.') {
                    let mut linked = false;
                    if let Some(cands) = self.name_index.get(op_name).cloned() {
                        for c in cands {
                            if c != sym.anchor
                                && !is_test_or_e2e_path(c.path())
                                && self.nodes.get(&c).is_some_and(|n| {
                                    matches!(n.kind, SymbolKind::Function | SymbolKind::Method)
                                })
                            {
                                edges.push((sym.anchor.clone(), c, EdgeKind::DefinesContract));
                                linked = true;
                            }
                        }
                    }
                    if !linked {
                        if let Some(cands) = self.method_index.get(op_name).cloned() {
                            for c in cands {
                                if c != sym.anchor && !is_test_or_e2e_path(c.path()) {
                                    edges.push((sym.anchor.clone(), c, EdgeKind::DefinesContract));
                                }
                            }
                        }
                    }
                }
            }
        }

        // 4d. Symbol calls, type references, DI/object-method calls, procedural section
        //     preamble edges, and unit-test / 3D spatial-QA `TestsSubject` edges.
        let imported_names: BTreeSet<&str> = pf
            .imports
            .iter()
            .flat_map(|imp| imp.specifiers.iter().map(String::as_str))
            .collect();
        let caller_is_test_file =
            is_test_or_e2e_path(&pf.rel_path) || policy.is_qa_script(&pf.rel_path);
        let caller_is_qa_script = policy.is_qa_script(&pf.rel_path);
        let caller_prefix = package_prefix(&pf.rel_path);

        for sym in &pf.symbols {
            // Link every procedural `CodeSection` (`fn::section`) to its local `fn::preamble`
            // so slicing one 3D architectural section always includes local helpers & palettes!
            if sym.kind == SymbolKind::CodeSection {
                if let Some((parent_fn, slug)) = sym.anchor.selector().split_once("::") {
                    if slug != "preamble" {
                        if let Ok(pre_uri) = AnchorUri::new(
                            pf.scheme,
                            &pf.rel_path,
                            format!("{parent_fn}::preamble"),
                        ) {
                            if self.nodes.contains_key(&pre_uri) {
                                edges.push((sym.anchor.clone(), pre_uri, EdgeKind::ReferencesType));
                            }
                        }
                    }
                }
            }

            let is_test = sym.kind == SymbolKind::TestCase || caller_is_qa_script;
            // Qualified calls (`value.method(..)`, `Type::method(..)`) say which method is
            // meant, so they are resolved first and a bare-name guess may not contradict them.
            let qualified_calls: Vec<(&str, AnchorUri)> = sym
                .member_calls
                .iter()
                .filter_map(|mc| {
                    self.resolve_member_call(pf, caller_is_test_file, mc)
                        .map(|target| (mc.method.as_str(), target))
                })
                .collect();
            // A test's name is a label rather than something its body can refer to: a test
            // called `total` that calls `total` is calling its subject, not itself.
            let named_by_label = sym.kind == SymbolKind::TestCase;
            for ident in &sym.references {
                if ident == &sym.name && !named_by_label {
                    continue;
                }
                let Some(candidates) = self.name_index.get(ident) else {
                    continue;
                };
                // Pick same-file match first; otherwise require explicit import when the file
                // uses module imports (and never link production code to e2e/test helpers).
                let target = candidates
                    .iter()
                    .find(|c| c.path() == pf.rel_path && (!named_by_label || **c != sym.anchor))
                    .or_else(|| {
                        if !imported_names.is_empty() && !imported_names.contains(ident.as_str()) {
                            return None;
                        }
                        // The imports that bring the name in say what it can be: no method,
                        // and nothing of a package outside the repository. Nor is it a
                        // method where it is called on something: those calls are resolved
                        // on their own, by what is known of the receiver.
                        let naming = imports_naming(pf, ident);
                        let may_be_method = naming.is_empty()
                            && !sym.member_calls.iter().any(|mc| mc.method == *ident);
                        let exported: Vec<&AnchorUri> = candidates
                            .iter()
                            .filter(|c| {
                                self.nodes.get(*c).is_some_and(|n| {
                                    n.exported && (may_be_method || n.kind != SymbolKind::Method)
                                }) && !self.all_from_outside(pf, &naming, c)
                                    && (caller_is_test_file
                                        || (!is_test_or_e2e_path(c.path())
                                            && !policy.is_qa_script(c.path())))
                            })
                            .collect();
                        let reached: Vec<&AnchorUri> = exported
                            .iter()
                            .copied()
                            .filter(|c| {
                                naming
                                    .iter()
                                    .any(|imp| self.import_reaches(pf, &imp.source, c.path()))
                            })
                            .collect();
                        if let [only] = reached.as_slice() {
                            Some(*only)
                        } else if exported.len() == 1 {
                            Some(exported[0])
                        } else {
                            // Try matching explicit import source tail (supports external `@ext/` absolute imports!).
                            let imp_match = pf.imports.iter().find_map(|imp| {
                                if !imp.specifiers.is_empty()
                                    && !imp.specifiers.iter().any(|s| s == ident)
                                {
                                    return None;
                                }
                                let tail = import_source_tail(&imp.source);
                                if tail.len() < 3 {
                                    return None;
                                }
                                exported
                                    .iter()
                                    .copied()
                                    .find(|c| path_matches_import_tail(c.path(), &tail))
                            });
                            if imp_match.is_some() {
                                return imp_match;
                            }
                            let same_pkg: Vec<&AnchorUri> = exported
                                .into_iter()
                                .filter(|c| package_prefix(c.path()) == caller_prefix)
                                .collect();
                            if same_pkg.len() == 1 {
                                Some(same_pkg[0])
                            } else {
                                None
                            }
                        }
                    })
                    .cloned();

                if let Some(target_uri) = target {
                    if target_uri == sym.anchor {
                        continue;
                    }
                    let target_kind = self.nodes.get(&target_uri).map(|n| n.kind);
                    let mut calls_of_name = qualified_calls
                        .iter()
                        .filter(|(name, _)| *name == ident.as_str())
                        .peekable();
                    if target_kind == Some(SymbolKind::Method)
                        && calls_of_name.peek().is_some()
                        && !calls_of_name.any(|(_, to)| *to == target_uri)
                    {
                        continue;
                    }
                    let edge_kind = if is_test {
                        EdgeKind::TestsSubject
                    } else if matches!(
                        target_kind,
                        Some(SymbolKind::Interface | SymbolKind::TypeAlias | SymbolKind::Enum)
                    ) {
                        EdgeKind::ReferencesType
                    } else {
                        EdgeKind::Calls
                    };
                    edges.push((sym.anchor.clone(), target_uri, edge_kind));
                }
            }

            // 4e. Member / DI service method calls (`services.accounts.deleteTaxId(...)`) and
            //     Rust path calls (`Type::new(..)`, `module::run(..)`).
            for (_, target_uri) in qualified_calls {
                if target_uri != sym.anchor {
                    let edge_kind = if is_test {
                        EdgeKind::TestsSubject
                    } else {
                        EdgeKind::Calls
                    };
                    edges.push((sym.anchor.clone(), target_uri, edge_kind));
                }
            }
        }

        edges
    }

    /// Builds the name -> dependent files index for a whole build at once. The result is what
    /// calling [`Self::index_dependents`] for each file would produce; the sets are assembled
    /// in parallel instead of grown one insert at a time.
    fn index_all_dependents(&mut self, parsed: &[Arc<ParsedFile>]) {
        let names_per_file: Vec<(&str, HashSet<&str>)> = parsed
            .par_iter()
            .map(|pf| {
                let mut names: HashSet<&str> = HashSet::new();
                collect_dependent_names(pf, &mut names);
                (pf.rel_path.as_str(), names)
            })
            .collect();
        let mut files_by_name: StdHashMap<&str, Vec<&str>> = StdHashMap::new();
        for (path, names) in &names_per_file {
            for name in names {
                files_by_name.entry(name).or_default().push(path);
            }
        }
        let sets: Vec<(String, Arc<BTreeSet<String>>)> = files_by_name
            .into_par_iter()
            .map(|(name, paths)| {
                let files: BTreeSet<String> = paths.into_iter().map(str::to_owned).collect();
                (name.to_owned(), Arc::new(files))
            })
            .collect();
        self.name_dependents = sets.into_iter().collect();
    }

    fn index_dependents(&mut self, pf: &ParsedFile) {
        let mut names: HashSet<&str> = HashSet::new();
        collect_dependent_names(pf, &mut names);
        for name in names {
            if let Some(set_arc) = self.name_dependents.get_mut(name) {
                Arc::make_mut(set_arc).insert(pf.rel_path.clone());
            } else {
                let mut set = BTreeSet::new();
                set.insert(pf.rel_path.clone());
                self.name_dependents.insert(name.to_owned(), Arc::new(set));
            }
        }
    }

    fn unindex_dependents(&mut self, pf: &ParsedFile) {
        let mut names: HashSet<&str> = HashSet::new();
        collect_dependent_names(pf, &mut names);
        for name in names {
            let became_empty = if let Some(set_arc) = self.name_dependents.get_mut(name) {
                let set = Arc::make_mut(set_arc);
                set.remove(&pf.rel_path);
                set.is_empty()
            } else {
                false
            };
            if became_empty {
                self.name_dependents.remove(name);
            }
        }
    }

    fn add_owned_edge(&mut self, owner: &str, from: AnchorUri, to: AnchorUri, kind: EdgeKind) {
        let key = (from.clone(), to.clone(), kind);
        let owned = if let Some(entry) = self.edge_owners.get_mut(owner) {
            Arc::make_mut(entry)
        } else {
            Arc::make_mut(
                self.edge_owners
                    .entry(owner.to_owned())
                    .or_insert_with(|| Arc::new(Vec::new())),
            )
        };
        match owned.binary_search(&key) {
            Ok(_) => return,
            Err(idx) => owned.insert(idx, key.clone()),
        }
        let count = self.edge_refs.entry(key).or_insert(0);
        *count += 1;
        if *count == 1 {
            self.add_edge(from, to, kind);
        }
    }

    fn remove_owner_edges(&mut self, owner: &str) {
        let Some(keys) = self.edge_owners.remove(owner) else {
            return;
        };
        for key in keys.iter() {
            let remove_edge = if let Some(count) = self.edge_refs.get_mut(key) {
                if *count <= 1 {
                    true
                } else {
                    *count -= 1;
                    false
                }
            } else {
                false
            };
            if remove_edge {
                self.edge_refs.remove(key);
                let (from, to, kind) = key;
                if let Some(fwd_arc) = self.forward.get_mut(from) {
                    let fwd = Arc::make_mut(fwd_arc);
                    fwd.retain(|e| !(&e.to == to && e.kind == *kind));
                    if fwd.is_empty() {
                        self.forward.remove(from);
                    }
                }
                if let Some(rev_arc) = self.reverse.get_mut(to) {
                    let rev = Arc::make_mut(rev_arc);
                    rev.retain(|e| !(&e.from == from && e.kind == *kind));
                    if rev.is_empty() {
                        self.reverse.remove(to);
                    }
                }
            }
        }
    }

    fn insert_node(&mut self, node: GraphNode) {
        insert_sorted(
            self.name_index.entry(node.name.clone()).or_default(),
            node.anchor.clone(),
        );

        match node.kind {
            SymbolKind::Method => {
                insert_sorted(
                    self.method_index.entry(node.name.clone()).or_default(),
                    node.anchor.clone(),
                );
            }
            SymbolKind::SqlTable => {
                let full_lower = node.name.to_ascii_lowercase();
                insert_sorted(
                    self.table_index.entry(full_lower.clone()).or_default(),
                    node.anchor.clone(),
                );
                if let Some((_, short)) = full_lower.rsplit_once('.') {
                    insert_sorted(
                        self.table_index.entry(short.to_owned()).or_default(),
                        node.anchor.clone(),
                    );
                }
            }
            SymbolKind::SchemaModel => {
                register_schema_table_aliases(&mut self.table_index, &node.name, &node.anchor);
            }
            SymbolKind::I18nKey => {
                insert_sorted(
                    self.i18n_index.entry(node.name.clone()).or_default(),
                    node.anchor.clone(),
                );
            }
            SymbolKind::EventSchema => {
                insert_sorted(
                    self.event_schema_index
                        .entry(node.name.clone())
                        .or_default(),
                    node.anchor.clone(),
                );
            }
            SymbolKind::EventConsumer => {
                insert_sorted(
                    self.event_consumer_index
                        .entry(node.name.clone())
                        .or_default(),
                    node.anchor.clone(),
                );
            }
            SymbolKind::JobHandler => {
                insert_sorted(
                    self.job_index.entry(node.name.clone()).or_default(),
                    node.anchor.clone(),
                );
            }
            _ => {}
        }

        let anchor = node.anchor.clone();
        let file_path = node.file_path.clone();
        if let Some(previous) = self.nodes.insert(anchor.clone(), Arc::new(node)) {
            if previous.file_path != file_path {
                remove_from_index(&mut self.file_nodes, &previous.file_path, &anchor);
            }
        }
        insert_sorted_unique(self.file_nodes.entry(file_path).or_default(), anchor);
    }

    pub fn add_edge(&mut self, from: AnchorUri, to: AnchorUri, kind: EdgeKind) {
        let edge = GraphEdge {
            from: from.clone(),
            to: to.clone(),
            kind,
            weight: kind.default_weight(),
        };
        let fwd = Arc::make_mut(self.forward.entry(from).or_default());
        if let Err(idx) = fwd.binary_search_by(|e| (&e.to, e.kind).cmp(&(&edge.to, edge.kind))) {
            fwd.insert(idx, edge.clone());
        }
        let rev = Arc::make_mut(self.reverse.entry(to).or_default());
        if let Err(idx) = rev.binary_search_by(|e| (&e.from, e.kind).cmp(&(&edge.from, edge.kind)))
        {
            rev.insert(idx, edge);
        }
    }

    fn resolve_symbol_in_or_near(&self, candidate: &AnchorUri) -> Option<AnchorUri> {
        if self.nodes.contains_key(candidate) {
            return Some(candidate.clone());
        }
        self.name_index
            .get(candidate.selector())
            .and_then(|v| v.first())
            .cloned()
    }

    /// Resolves a DI / object-method call (`services.accounts.deleteTaxId`) to the exact
    /// factory-returned or class method anchor using package proximity and receiver hints.
    fn resolve_member_call(
        &self,
        pf: &ParsedFile,
        caller_is_test: bool,
        mc: &MemberCallRef,
    ) -> Option<AnchorUri> {
        let caller_path = pf.rel_path.as_str();
        if let Some(qualifier) = path_call_qualifier(mc) {
            return self.resolve_path_call(caller_path, caller_is_test, qualifier, &mc.method);
        }
        let candidates = self.method_index.get(&mc.method)?;
        let caller_pkg = package_prefix(caller_path);
        let hint_lower = mc.receiver_hint.as_deref().map(normalize_module_name);

        // The receiver may be a name the file imports. What comes from a package outside the
        // repository has no method in it, whatever the method is called.
        let receiver_imports = mc
            .receiver_hint
            .as_deref()
            .map(|receiver| imports_naming(pf, receiver))
            .unwrap_or_default();

        let mut best: Option<(u32, &AnchorUri)> = None;
        let mut tied = false;

        for cand in candidates {
            if !caller_is_test && is_test_or_e2e_path(cand.path()) {
                continue;
            }
            if self.all_from_outside(pf, &receiver_imports, cand) {
                continue;
            }
            let Some(node) = self.nodes.get(cand) else {
                continue;
            };
            let mut score = 0u32;
            if cand.path() == caller_path {
                score += 100;
            } else if package_prefix(cand.path()) == caller_pkg {
                score += 50;
            }
            if node.exported {
                score += 10;
            }
            if hint_lower
                .as_deref()
                .is_some_and(|hint| receiver_is_named_after(hint, cand))
            {
                score += 35;
            }

            // Require the same package or a receiver named after the owner. The only exported
            // method of its name needs neither where the file can get hold of it.
            let min_threshold =
                if candidates.len() == 1 && node.exported && self.can_reach(pf, cand) {
                    10
                } else {
                    45
                };
            if score < min_threshold {
                continue;
            }
            match best {
                None => {
                    best = Some((score, cand));
                    tied = false;
                }
                Some((best_score, _)) if score > best_score => {
                    best = Some((score, cand));
                    tied = false;
                }
                Some((best_score, _)) if score == best_score => {
                    tied = true;
                }
                _ => {}
            }
        }

        if tied {
            None
        } else {
            best.map(|(_, uri)| uri.clone())
        }
    }

    /// The packages the repository defines, name -> directory, as its `package.json` files
    /// name them.
    fn own_packages(&self) -> &BTreeMap<String, String> {
        self.own_packages.get_or_init(|| {
            self.name_index
                .get("name")
                .into_iter()
                .flatten()
                .filter(|anchor| anchor.selector() == "ptr:/name")
                .filter_map(|anchor| {
                    let dir = package_dir_of_manifest(anchor.path())?;
                    let named = &self.nodes.get(anchor)?.signature_stub;
                    // `"name": "@scope/package"`: the value is the last thing in quotes.
                    let name = named.rsplit('"').nth(1)?;
                    Some((name.to_owned(), dir.to_owned()))
                })
                .collect()
        })
    }

    /// Whether `source`, in a JavaScript or TypeScript file, names a package that is not one
    /// of the repository's.
    fn is_outside_package(&self, pf: &ParsedFile, source: &str) -> bool {
        let source = source.trim();
        matches!(pf.scheme, AnchorScheme::Ts | AnchorScheme::Js)
            && is_package_specifier(source)
            && !self
                .own_packages()
                .contains_key(package_of_specifier(source))
    }

    /// Whether every one of `imports` brings its name in from a package outside the repository
    /// that cannot be where `candidate` is defined. False when there are none.
    fn all_from_outside(
        &self,
        pf: &ParsedFile,
        imports: &[&ImportRecord],
        candidate: &AnchorUri,
    ) -> bool {
        !imports.is_empty()
            && imports.iter().all(|imp| {
                self.is_outside_package(pf, &imp.source)
                    && !self.import_reaches(pf, &imp.source, candidate.path())
            })
    }

    /// Whether an import of `source`, written in `pf`, can be what brings in something
    /// defined in the file at `path`.
    fn import_reaches(&self, pf: &ParsedFile, source: &str, path: &str) -> bool {
        if pf.scheme == AnchorScheme::Rs {
            // A `use` names the crate or module on its way to what it brings in.
            let modules = module_names_of(path);
            return source
                .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .any(|word| match word {
                    "" => false,
                    "crate" | "self" | "super" => {
                        package_prefix(path) == package_prefix(&pf.rel_path)
                    }
                    word => modules.contains(&normalize_module_name(word)),
                });
        }
        let source = source.trim();
        let defined_at = module_path_of(path);
        let inside =
            |module: &str| defined_at == module || defined_at.starts_with(&format!("{module}/"));
        if source.starts_with('.') {
            return relative_import_target(&pf.rel_path, source)
                .is_some_and(|target| inside(&target));
        }
        if let Some(dir) = self.own_packages().get(package_of_specifier(source)) {
            return dir.is_empty() || inside(&dir.to_ascii_lowercase());
        }
        // An alias such as `@/lib/dates` ends the way the path it stands for does; one for a
        // folder names a folder on that path.
        let named = module_path_of(source);
        let segments: Vec<&str> = named
            .split('/')
            .map(|segment| segment.trim_start_matches(['@', '#', '~', '$']))
            .filter(|segment| !segment.is_empty())
            .collect();
        let tail = segments[segments.len().saturating_sub(2)..].join("/");
        if tail.is_empty() {
            return false;
        }
        defined_at == tail
            || defined_at.ends_with(&format!("/{tail}"))
            || (is_local_import_source(source)
                && format!("/{defined_at}/").contains(&format!("/{tail}/")))
    }

    /// Whether one of the file's imports leads to `candidate`: it reaches the file, folder,
    /// package or crate that defines it, or names the symbol that owns it.
    fn imports_lead_to(&self, pf: &ParsedFile, candidate: &AnchorUri) -> bool {
        let owner = candidate.selector().split('.').next().unwrap_or_default();
        pf.imports.iter().any(|imp| {
            self.import_reaches(pf, &imp.source, candidate.path())
                || (imp.specifiers.iter().any(|name| name == owner)
                    && !self.is_outside_package(pf, &imp.source))
        })
    }

    /// Whether the file can get hold of `candidate`, in a language whose imports are followed.
    /// A JavaScript module holds nothing of another file without an import; Rust can also name
    /// what it uses by its full path, so a file with no `use` at all is not held to it.
    fn can_reach(&self, pf: &ParsedFile, candidate: &AnchorUri) -> bool {
        match pf.scheme {
            AnchorScheme::Ts | AnchorScheme::Js => self.imports_lead_to(pf, candidate),
            AnchorScheme::Rs => pf.imports.is_empty() || self.imports_lead_to(pf, candidate),
            _ => true,
        }
    }

    /// Resolves a Rust call written with a path, `qualifier::name(..)`. The qualifier is exact:
    /// it names the type that owns `name`, or the module or crate that defines it, or is one
    /// of `crate`/`super`/`self` for a function elsewhere in the caller's own crate.
    fn resolve_path_call(
        &self,
        caller_path: &str,
        caller_is_test: bool,
        qualifier: &str,
        name: &str,
    ) -> Option<AnchorUri> {
        let caller_pkg = package_prefix(caller_path);
        let reachable = |c: &&AnchorUri| {
            c.scheme() == AnchorScheme::Rs && (caller_is_test || !is_test_or_e2e_path(c.path()))
        };
        // The nearest match wins: same file, then same crate, then anywhere. Two matches at
        // the nearest level are ambiguous and link nothing.
        let nearest = |found: Vec<&AnchorUri>| -> Option<AnchorUri> {
            let levels: [&dyn Fn(&AnchorUri) -> bool; 3] = [
                &|c| c.path() == caller_path,
                &|c| package_prefix(c.path()) == caller_pkg,
                &|_| true,
            ];
            for level in levels {
                let at_level: Vec<&AnchorUri> =
                    found.iter().copied().filter(|c| level(c)).collect();
                match at_level.as_slice() {
                    [] => {}
                    [only] => return Some((*only).clone()),
                    _ => return None,
                }
            }
            None
        };
        let functions = |keep: &dyn Fn(&AnchorUri, &GraphNode) -> bool| -> Vec<&AnchorUri> {
            self.name_index
                .get(name)
                .into_iter()
                .flatten()
                .filter(reachable)
                .filter(|c| {
                    self.nodes
                        .get(*c)
                        .is_some_and(|n| n.kind == SymbolKind::Function && keep(c, n))
                })
                .collect()
        };

        if matches!(qualifier, "crate" | "super" | "self") {
            return nearest(functions(&|c, _| package_prefix(c.path()) == caller_pkg));
        }

        let wanted = normalize_module_name(qualifier);
        let methods: Vec<&AnchorUri> = self
            .method_index
            .get(name)
            .into_iter()
            .flatten()
            .filter(reachable)
            .filter(|c| {
                c.selector()
                    .rsplit('.')
                    .nth(1)
                    .is_some_and(|owner| normalize_module_name(owner) == wanted)
            })
            .collect();
        if !methods.is_empty() {
            return nearest(methods);
        }
        nearest(functions(&|c, node| {
            (node.exported || c.path() == caller_path)
                && module_names_of(c.path()).contains(&wanted)
        }))
    }

    fn find_table_anchor(&self, raw_table: &str) -> Option<AnchorUri> {
        let normalized = raw_table.trim().to_ascii_lowercase();
        self.table_index
            .get(&normalized)
            .and_then(|v| v.first())
            .cloned()
    }

    /// Module-aware SQL table lookup: when `modules/billing/api/services/accounts.ts` queries
    /// unqualified `'tax_ids'` or `'accounts'`, resolves `billing.tax_ids` / `billing.accounts`
    /// in `modules/billing/db/migrations` rather than colliding with another module's table!
    fn find_table_anchor_near(&self, caller_path: &str, raw_table: &str) -> Option<AnchorUri> {
        let normalized = raw_table.trim().to_ascii_lowercase();
        let caller_pkg = package_prefix(caller_path);

        // 1. If unqualified, try inferred module schema `<module_slug>.<table>` first!
        if !normalized.contains('.') {
            if let Some(schema) = infer_module_schema_name(caller_path) {
                let qualified = format!("{schema}.{normalized}");
                if let Some(cands) = self.table_index.get(&qualified) {
                    if let Some(exact_pkg) = cands
                        .iter()
                        .find(|c| package_prefix(c.path()) == caller_pkg)
                    {
                        return Some(exact_pkg.clone());
                    }
                    if let Some(first) = cands.first() {
                        return Some(first.clone());
                    }
                }
            }
        }

        // 2. Look up direct / short name and prefer same-package migration directory.
        let cands = self.table_index.get(&normalized)?;
        if let Some(same_pkg) = cands
            .iter()
            .find(|c| package_prefix(c.path()) == caller_pkg)
        {
            return Some(same_pkg.clone());
        }
        if normalized.contains('.') {
            return cands.first().cloned();
        }
        if cands.len() == 1 {
            let cand = &cands[0];
            let cand_table = cand
                .selector()
                .strip_prefix("table:")
                .unwrap_or(cand.selector());
            // Do not cross-link an unqualified table name (`payments`) from one schema-owned
            // module (`modules/billing/...`) into another module's private schema
            // (`surface_telegram.payments`). Allow unqualified / `public.*` tables or callers
            // outside schema-owned module trees.
            let cand_is_other_module_schema = cand_table
                .split_once('.')
                .is_some_and(|(schema, _)| schema != "public")
                && infer_module_schema_name(caller_path).is_some();
            if !cand_is_other_module_schema {
                return Some(cand.clone());
            }
        } else if infer_module_schema_name(caller_path).is_none() {
            // Standard non-monorepo apps (e.g. Next.js + Prisma + SQL migrations or Drizzle):
            // prefer SQL table (which links back to Prisma/Drizzle via `DefinesContract`) or Prisma model.
            return cands
                .iter()
                .find(|c| c.scheme() == AnchorScheme::Sql)
                .or_else(|| cands.iter().find(|c| c.scheme() == AnchorScheme::Prisma))
                .or_else(|| cands.first())
                .cloned();
        }
        None
    }

    fn find_sql_table_only(&self, caller_path: &str, raw_table: &str) -> Option<AnchorUri> {
        let normalized = raw_table.trim().to_ascii_lowercase();
        let caller_pkg = package_prefix(caller_path);
        let cands = self.table_index.get(&normalized)?;
        cands
            .iter()
            .filter(|c| c.scheme() == AnchorScheme::Sql)
            .find(|c| package_prefix(c.path()) == caller_pkg)
            .or_else(|| cands.iter().find(|c| c.scheme() == AnchorScheme::Sql))
            .cloned()
    }

    /// Module-aware i18n lookup supporting flat (`invoice.invalid_amount`) and structured nested
    /// keys (`billing.tax_id.not_found` -> `billing.errors.tax_id.not_found` and
    /// `billing.account.manage` -> `billing.permissions.account.manage.label`).
    /// Prefers the configured primary locale (e.g. `messages/en.json`) over alphabetically-earlier
    /// secondary locales such as `messages/ar.json`.
    fn find_i18n_anchor_near(
        &self,
        caller_path: &str,
        key: &str,
        primary_locale: &str,
    ) -> Option<AnchorUri> {
        let caller_pkg = package_prefix(caller_path);
        let pick = |cands: &Vec<AnchorUri>| -> Option<AnchorUri> {
            cands
                .iter()
                .find(|c| {
                    package_prefix(c.path()) == caller_pkg
                        && is_primary_locale_path(c.path(), primary_locale)
                })
                .or_else(|| {
                    cands
                        .iter()
                        .find(|c| package_prefix(c.path()) == caller_pkg)
                })
                .or_else(|| {
                    cands
                        .iter()
                        .find(|c| is_primary_locale_path(c.path(), primary_locale))
                })
                .or_else(|| cands.first())
                .cloned()
        };

        if let Some(cands) = self.i18n_index.get(key) {
            return pick(cands);
        }

        if let Some((ns, rest)) = key.split_once('.') {
            for candidate_key in [
                format!("{ns}.errors.{rest}"),
                format!("{ns}.permissions.{rest}.label"),
                format!("{ns}.permissions.{rest}"),
                format!("errors.{key}"),
            ] {
                if let Some(cands) = self.i18n_index.get(&candidate_key) {
                    return pick(cands);
                }
            }
        }

        None
    }

    /// Returns the number of callers referencing `anchor`.
    #[must_use]
    pub fn caller_count(&self, anchor: &AnchorUri) -> usize {
        self.reverse.get(anchor).map_or(0, |edges| {
            edges
                .iter()
                .filter(|e| matches!(e.kind, EdgeKind::Calls | EdgeKind::ReferencesType))
                .count()
        })
    }

    /// Returns a compact human/agent-readable sample of callers for `@callers(...)`.
    #[must_use]
    pub fn caller_sample(&self, anchor: &AnchorUri, max: usize) -> Option<String> {
        let edges = self.reverse.get(anchor)?;
        let items: Vec<String> = edges
            .iter()
            .filter(|e| matches!(e.kind, EdgeKind::Calls | EdgeKind::ReferencesType))
            .take(max)
            .map(|e| {
                let file = e.from.path().rsplit('/').next().unwrap_or(e.from.path());
                format!("{file}#{}", e.from.selector())
            })
            .collect();
        if items.is_empty() {
            None
        } else {
            Some(items.join(", "))
        }
    }

    /// Resolves an outbound UI/client API call (`POST /v1/admin/billing/payments/:id/refunds`
    /// or Eden Treaty `POST /payments/:id/refunds`) to its backend route handler anchor.
    fn find_route_anchor_near(
        &self,
        caller_path: &str,
        method: &str,
        raw_path: &str,
    ) -> Option<AnchorUri> {
        let m = method.to_ascii_uppercase();
        let caller_pkg = package_prefix(caller_path);
        let exact_key = format!("{m} {raw_path}");
        if let Some(handlers) = self.route_index.get(&exact_key) {
            return handlers
                .iter()
                .find(|h| package_prefix(h.path()) == caller_pkg)
                .or_else(|| handlers.first())
                .cloned();
        }
        // Strip leading mount prefixes (`/v1/console/billing/subscription/cancel` -> `/subscription/cancel`).
        let mut best: Option<&AnchorUri> = None;
        for (route_key, handlers) in &self.route_index {
            let Some((rk_method, rk_path)) = route_key.split_once(' ') else {
                continue;
            };
            if rk_method != m || rk_path.len() < 3 {
                continue;
            }
            if raw_path.ends_with(rk_path) || (raw_path.len() >= 4 && rk_path.ends_with(raw_path)) {
                if let Some(same_pkg) = handlers
                    .iter()
                    .find(|h| package_prefix(h.path()) == caller_pkg)
                {
                    return Some(same_pkg.clone());
                }
                if best.is_none() {
                    best = handlers.first();
                }
            }
        }
        if best.is_some() {
            return best.cloned();
        }

        // A concrete path against a parameterised route (`/v1/invoices/123` calls
        // `/v1/invoices/{invoice_id}`): same method and segment count, every literal segment
        // equal. The route with the most literal segments wins.
        let call_segments: Vec<&str> = raw_path.trim_matches('/').split('/').collect();
        let mut best_param: Option<(usize, &AnchorUri)> = None;
        for (route_key, handlers) in &self.route_index {
            let Some((rk_method, rk_path)) = route_key.split_once(' ') else {
                continue;
            };
            if rk_method != m {
                continue;
            }
            let route_segments: Vec<&str> = rk_path.trim_matches('/').split('/').collect();
            if route_segments.len() != call_segments.len() {
                continue;
            }
            let mut literal = 0usize;
            let mut params = 0usize;
            let matches = route_segments
                .iter()
                .zip(&call_segments)
                .all(|(route, call)| {
                    if is_route_param_segment(route) {
                        params += 1;
                        true
                    } else {
                        literal += 1;
                        route == call
                    }
                });
            if !matches || params == 0 || literal == 0 {
                continue;
            }
            let Some(handler) = handlers
                .iter()
                .find(|h| package_prefix(h.path()) == caller_pkg)
                .or_else(|| handlers.first())
            else {
                continue;
            };
            if best_param.is_none_or(|(score, _)| literal > score) {
                best_param = Some((literal, handler));
            }
        }
        best_param.map(|(_, handler)| handler.clone())
    }

    /// Finds direct symbols matching a user or agent target query:
    /// exact `@anchor` URI, `event:<name>`, `job:<name>`, `sql:<table>`, `file:<path>` / bare
    /// file path, `<path>#<selector>`, HTTP route (`METHOD /path`), symbol name, or substring.
    #[must_use]
    pub fn resolve_target_seeds(&self, query: &str) -> Vec<AnchorUri> {
        let q = query.trim();
        if q.is_empty() {
            return Vec::new();
        }
        // 1. Exact AnchorUri match.
        if let Ok(uri) = q.parse::<AnchorUri>() {
            if self.nodes.contains_key(&uri) {
                return vec![uri];
            }
        }
        // 2. Explicit async domain event target (`event:billing.account.updated`).
        if let Some(ev_name) = q.strip_prefix("event:") {
            let ev_name = ev_name.trim();
            let mut hits = Vec::new();
            if let Some(schemas) = self.event_schema_index.get(ev_name) {
                hits.extend(schemas.iter().cloned());
            }
            if let Some(consumers) = self.event_consumer_index.get(ev_name) {
                for c in consumers {
                    if !hits.contains(c) {
                        hits.push(c.clone());
                    }
                }
            }
            if !hits.is_empty() {
                return hits;
            }
        }
        // 3. Explicit background job target (`job:billing.tax-id-verify`).
        if let Some(job_name) = q.strip_prefix("job:") {
            let job_name = job_name.trim();
            if let Some(handlers) = self.job_index.get(job_name) {
                return handlers.clone();
            }
        }
        // 3b. Explicit schema/IDL/scene prefixes (`model:Invoice`, `prisma:Invoice`, `schema:CreateRefundInput`,
        //     `graphql:Mutation.createRefund`, `rpc:BillingService.CreateInvoice`, `openapi:POST /v1/...`,
        //     `scene:works/the_beach_club_s_terrace`).
        for prefix in [
            "model:", "prisma:", "schema:", "graphql:", "rpc:", "openapi:", "scene:",
        ] {
            if let Some(rest) = q.strip_prefix(prefix) {
                let target = rest.trim();
                let mut hits: Vec<AnchorUri> = self
                    .nodes
                    .values()
                    .filter(|n| {
                        n.anchor.selector() == q
                            || n.anchor.selector() == target
                            || n.name.eq_ignore_ascii_case(target)
                            || (prefix == "scene:"
                                && n.kind == SymbolKind::SceneEntity
                                && (n.anchor.selector().contains(target)
                                    || n.name
                                        .to_ascii_lowercase()
                                        .contains(&target.to_ascii_lowercase())))
                            || (prefix == "openapi:"
                                && n.kind == SymbolKind::ContractOperation
                                && n.name.eq_ignore_ascii_case(target))
                    })
                    .map(|n| n.anchor.clone())
                    .take(8)
                    .collect();
                if hits.is_empty() && matches!(prefix, "model:" | "prisma:" | "schema:") {
                    if let Some(tbl) = self.find_table_anchor(target) {
                        hits.push(tbl);
                    }
                }
                if !hits.is_empty() {
                    return hits;
                }
            }
        }
        // 4. Explicit file target (`file:modules/billing/api/jobs.ts`) or bare file path / `path#selector`.
        let norm_file = q.strip_prefix("file:").unwrap_or(q).replace('\\', "/");
        if let Some((path_part, sel_part)) = norm_file.split_once('#') {
            let matches: Vec<AnchorUri> = self
                .nodes
                .values()
                .filter(|n| {
                    (n.file_path == path_part || n.file_path.ends_with(&format!("/{path_part}")))
                        && (n.anchor.selector() == sel_part || n.name == sel_part)
                })
                .map(|n| n.anchor.clone())
                .collect();
            if !matches.is_empty() {
                return matches;
            }
        }
        if q.starts_with("file:")
            || self.file_stats.contains_key(&norm_file)
            || self.files.contains_key(&norm_file)
        {
            let file_nodes: Vec<&GraphNode> = self.nodes_in_file(&norm_file).collect();
            if !file_nodes.is_empty() {
                // Prefer fine-grained inner anchors over enclosing containers when slicing an entire file.
                let fine: Vec<AnchorUri> = file_nodes
                    .iter()
                    .filter(|n| {
                        !file_nodes.iter().any(|other| {
                            other.anchor != n.anchor
                                && other.byte_span.start >= n.byte_span.start
                                && other.byte_span.end <= n.byte_span.end
                                && (other.byte_span.end - other.byte_span.start)
                                    < (n.byte_span.end - n.byte_span.start)
                        })
                    })
                    .map(|n| n.anchor.clone())
                    .take(24)
                    .collect();
                return fine;
            }
        }
        // 5. Exact HTTP route match (`POST /v1/invoices`).
        if let Some(handlers) = self.route_index.get(q) {
            return handlers.clone();
        }
        let upper_route = {
            let mut parts = q.splitn(2, ' ');
            match (parts.next(), parts.next()) {
                (Some(m), Some(p)) => format!("{} {}", m.to_ascii_uppercase(), p.trim()),
                _ => q.to_owned(),
            }
        };
        if let Some(handlers) = self.route_index.get(&upper_route) {
            return handlers.clone();
        }
        // 6. Exact symbol, job, event, or SQL table name match.
        if let Some(anchors) = self.name_index.get(q) {
            return anchors.clone();
        }
        // 6b. A selector as anchors print it: a method with its type (`Ledger.post`).
        if let Some((_, member)) = q.rsplit_once('.') {
            let by_selector: Vec<AnchorUri> = self
                .name_index
                .get(member)
                .into_iter()
                .flatten()
                .filter(|a| a.selector() == q)
                .cloned()
                .collect();
            if !by_selector.is_empty() {
                return by_selector;
            }
        }
        if let Some(tbl) = self.find_table_anchor(q.strip_prefix("sql:").unwrap_or(q)) {
            return vec![tbl];
        }
        // 7. Case-insensitive substring fallback across routes and symbols.
        let lower = q.to_ascii_lowercase();
        let mut hits = Vec::new();
        for (route, handlers) in &self.route_index {
            if route.to_ascii_lowercase().contains(&lower) {
                hits.extend(handlers.iter().cloned());
            }
        }
        if !hits.is_empty() {
            return hits;
        }
        for node in self.nodes.values() {
            if node.name.to_ascii_lowercase().contains(&lower) {
                hits.push(node.anchor.clone());
                if hits.len() >= 5 {
                    break;
                }
            }
        }
        // 8. Bare file stem fallback (`check-buildings-spatial`, `build_p12`, `refine-beach-club`).
        if hits.is_empty() && !lower.contains(' ') {
            let matching_file = self
                .file_stats
                .keys()
                .chain(self.files.keys())
                .find(|p| {
                    let fname = p.rsplit('/').next().unwrap_or(p.as_str());
                    let stem = fname.split('.').next().unwrap_or(fname);
                    fname.eq_ignore_ascii_case(&lower) || stem.eq_ignore_ascii_case(&lower)
                })
                .cloned();
            if let Some(mf) = matching_file {
                hits.extend(self.nodes_in_file(&mf).take(12).map(|n| n.anchor.clone()));
            }
        }
        hits
    }

    /// Returns parsed symbol descriptor helper (if indexed from a file).
    #[must_use]
    pub fn parsed_symbol(&self, anchor: &AnchorUri) -> Option<&ParsedSymbol> {
        self.parsed_files
            .get(anchor.path())?
            .symbols
            .iter()
            .find(|s| &s.anchor == anchor)
    }

    /// Computes high-signal unresolved references observed inside `anchor` using the exact same
    /// lookup rules as `link_file` so slice headers explicitly report graph misses.
    ///
    /// `pf` is the parse record of the file that defines `anchor`. It is passed in because a
    /// graph restored from the warm cache keeps no parse records, and the caller then parses
    /// the file on demand.
    pub(crate) fn unresolved_refs_in(
        &self,
        pf: &ParsedFile,
        anchor: &AnchorUri,
        policy: &PolicyEngine,
    ) -> Vec<crate::slicer::UnresolvedReference> {
        use crate::slicer::UnresolvedReference;

        let Some(sym) = pf.symbols.iter().find(|s| &s.anchor == anchor) else {
            return Vec::new();
        };

        let mut out = BTreeSet::new();
        let primary_locale = policy.config().linkers.i18n.primary_locale.as_str();
        let from_is_schema_model = self
            .nodes
            .get(anchor)
            .is_some_and(|n| n.kind == SymbolKind::SchemaModel);

        // 1. Unresolved SQL/ORM table references (skip schema model -> optional SQL migration links).
        if !from_is_schema_model {
            for tref in &pf.table_refs {
                if tref.from_anchor == *anchor
                    && self
                        .find_table_anchor_near(&pf.rel_path, &tref.table_name)
                        .is_none()
                {
                    out.insert(UnresolvedReference {
                        from_anchor: anchor.clone(),
                        kind: "table".to_owned(),
                        target: tref.table_name.clone(),
                        reason: "missing_target".to_owned(),
                    });
                }
            }
        }

        // 2. Unresolved i18n keys.
        for iref in &pf.i18n_refs {
            if iref.from_anchor == *anchor
                && self
                    .find_i18n_anchor_near(&pf.rel_path, &iref.key, primary_locale)
                    .is_none()
            {
                out.insert(UnresolvedReference {
                    from_anchor: anchor.clone(),
                    kind: "i18n".to_owned(),
                    target: iref.key.clone(),
                    reason: "missing_target".to_owned(),
                });
            }
        }

        // 3. Unresolved domain events.
        for eref in &pf.event_refs {
            if eref.from_anchor != *anchor {
                continue;
            }
            let has_schema = self
                .event_schema_index
                .get(&eref.event_name)
                .is_some_and(|v| !v.is_empty());
            let has_consumer = self
                .event_consumer_index
                .get(&eref.event_name)
                .is_some_and(|v| !v.is_empty());
            let missing = if eref.is_publish {
                !has_schema && !has_consumer
            } else {
                !has_schema
            };
            if missing {
                out.insert(UnresolvedReference {
                    from_anchor: anchor.clone(),
                    kind: "event".to_owned(),
                    target: eref.event_name.clone(),
                    reason: "missing_target".to_owned(),
                });
            }
        }

        // 4. Unresolved background jobs.
        for jref in &pf.job_refs {
            if jref.from_anchor == *anchor
                && !self
                    .job_index
                    .get(&jref.job_name)
                    .is_some_and(|v| !v.is_empty())
            {
                out.insert(UnresolvedReference {
                    from_anchor: anchor.clone(),
                    kind: "job".to_owned(),
                    target: jref.job_name.clone(),
                    reason: "missing_target".to_owned(),
                });
            }
        }

        // 5. Unresolved outbound HTTP API calls.
        for ac in &pf.api_calls {
            if ac.from_anchor == *anchor
                && self
                    .find_route_anchor_near(&pf.rel_path, &ac.method, &ac.path)
                    .is_none()
            {
                out.insert(UnresolvedReference {
                    from_anchor: anchor.clone(),
                    kind: "api".to_owned(),
                    target: format!("{} {}", ac.method.to_ascii_uppercase(), ac.path),
                    reason: "missing_target".to_owned(),
                });
            }
        }

        // 6. Unresolved explicit local imports or ambiguous in-repo symbol references.
        let resolved_target_names: HashSet<&str> = self
            .forward
            .get(anchor)
            .map(|edges| {
                edges
                    .iter()
                    .filter_map(|e| self.nodes.get(&e.to).map(|n| n.name.as_str()))
                    .collect()
            })
            .unwrap_or_default();

        let imported_names: BTreeSet<&str> = pf
            .imports
            .iter()
            .flat_map(|imp| imp.specifiers.iter().map(String::as_str))
            .collect();
        let caller_is_test_file =
            is_test_or_e2e_path(&pf.rel_path) || policy.is_qa_script(&pf.rel_path);

        for ident in &sym.references {
            if ident == &sym.name || resolved_target_names.contains(ident.as_str()) {
                continue;
            }
            let explicitly_imported = imported_names.contains(ident.as_str());
            if let Some(candidates) = self.name_index.get(ident) {
                if candidates.iter().any(|c| c.path() == pf.rel_path) {
                    continue;
                }
                if !imported_names.is_empty() && !explicitly_imported {
                    continue;
                }
                let naming = imports_naming(pf, ident);
                let eligible_exported = candidates
                    .iter()
                    .filter(|c| {
                        self.nodes.get(*c).is_some_and(|n| n.exported)
                            && !self.all_from_outside(pf, &naming, c)
                            && (caller_is_test_file
                                || (!is_test_or_e2e_path(c.path())
                                    && !policy.is_qa_script(c.path())))
                    })
                    .count();
                if eligible_exported >= 2
                    && (explicitly_imported
                        || (ident.len() >= 4
                            && !is_generic_unresolved_ident(ident)
                            && ident.chars().next().is_some_and(char::is_uppercase)))
                {
                    out.insert(UnresolvedReference {
                        from_anchor: anchor.clone(),
                        kind: "symbol".to_owned(),
                        target: ident.clone(),
                        reason: "ambiguous".to_owned(),
                    });
                }
            } else if explicitly_imported {
                let is_local_import = pf.imports.iter().any(|imp| {
                    imp.specifiers.iter().any(|s| s == ident) && is_local_import_source(&imp.source)
                });
                if is_local_import {
                    out.insert(UnresolvedReference {
                        from_anchor: anchor.clone(),
                        kind: "symbol".to_owned(),
                        target: ident.clone(),
                        reason: "missing_target".to_owned(),
                    });
                }
            }
        }

        // 7. Ambiguous or unlinked in-repo member/DI method calls.
        for mc in &sym.member_calls {
            if self
                .resolve_member_call(pf, caller_is_test_file, mc)
                .is_some()
            {
                continue;
            }
            // A path call that links to nothing names a type or module outside the repo.
            if path_call_qualifier(mc).is_some() {
                continue;
            }
            let Some(candidates) = self.method_index.get(&mc.method) else {
                continue;
            };
            if is_generic_member_method(&mc.method)
                || mc
                    .receiver_hint
                    .as_deref()
                    .is_some_and(is_stdlib_receiver_hint)
            {
                continue;
            }
            // A method the file has no way to hold is not one the linker failed to follow.
            let receiver_imports = mc
                .receiver_hint
                .as_deref()
                .map(|receiver| imports_naming(pf, receiver))
                .unwrap_or_default();
            let hint = mc.receiver_hint.as_deref().map(normalize_module_name);
            let eligible = candidates
                .iter()
                .filter(|c| {
                    (caller_is_test_file || !is_test_or_e2e_path(c.path()))
                        && !self.all_from_outside(pf, &receiver_imports, c)
                        && (package_prefix(c.path()) == package_prefix(&pf.rel_path)
                            || hint
                                .as_deref()
                                .is_some_and(|hint| receiver_is_named_after(hint, c))
                            || self.can_reach(pf, c))
                })
                .count();
            if eligible == 0 {
                continue;
            }
            let target = match &mc.receiver_hint {
                Some(recv) => format!("{recv}.{}", mc.method),
                None => mc.method.clone(),
            };
            let reason = if eligible > 1 {
                "ambiguous"
            } else {
                "unlinked"
            };
            out.insert(UnresolvedReference {
                from_anchor: anchor.clone(),
                kind: "member_call".to_owned(),
                target,
                reason: reason.to_owned(),
            });
        }

        out.into_iter().collect()
    }
}

/// True for a route path segment that stands for a parameter: `:id`, `{id}`, `<id>`,
/// `[id]` or `*`.
fn is_route_param_segment(segment: &str) -> bool {
    segment == "*"
        || segment.starts_with(':')
        || (segment.starts_with('{') && segment.ends_with('}'))
        || (segment.starts_with('<') && segment.ends_with('>'))
        || (segment.starts_with('[') && segment.ends_with(']'))
}

/// The qualifier of a call written with a path (`Type::new(..)` is recorded with the
/// receiver hint `Type::`), or `None` for a `value.method(..)` call.
fn path_call_qualifier(mc: &MemberCallRef) -> Option<&str> {
    mc.receiver_hint.as_deref()?.strip_suffix("::")
}

/// Lower-cases a type, module or crate name and drops `_` and `-`, so `facet_cst`, `facet-cst`
/// and `FacetCst` compare equal.
fn normalize_module_name(name: &str) -> String {
    name.to_ascii_lowercase().replace(['_', '-'], "")
}

/// The names a Rust path can use for the module that `path` defines: the file stem, the
/// directory for `mod.rs`/`lib.rs`/`main.rs`, and the crate directory (the one holding `src`).
fn module_names_of(path: &str) -> Vec<String> {
    let segments: Vec<&str> = path.split('/').collect();
    let Some((file, dirs)) = segments.split_last() else {
        return Vec::new();
    };
    let stem = file.split('.').next().unwrap_or(file);
    let mut names = Vec::new();
    if matches!(stem, "mod" | "lib" | "main") {
        names.extend(dirs.last().map(|dir| normalize_module_name(dir)));
    } else {
        names.push(normalize_module_name(stem));
    }
    if let Some(src_at) = dirs.iter().rposition(|dir| *dir == "src") {
        if let Some(crate_dir) = src_at.checked_sub(1).and_then(|at| dirs.get(at)) {
            names.push(normalize_module_name(crate_dir));
        }
    }
    names
}

/// Whether a receiver is named after the file or the owner of the method at `candidate`, as
/// `accounts` is after `createAccountsService`. `hint` is the receiver's name in the form
/// [`normalize_module_name`] gives; one of fewer than three letters says nothing.
fn receiver_is_named_after(hint: &str, candidate: &AnchorUri) -> bool {
    if hint.len() < 3 {
        return false;
    }
    let file = candidate.path().rsplit('/').next().unwrap_or_default();
    let file_stem = normalize_module_name(file.split('.').next().unwrap_or_default());
    let owner = normalize_module_name(candidate.selector().split('.').next().unwrap_or_default());
    owner.contains(hint) || file_stem.contains(hint)
}

/// The imports of `pf` that bring in `name`.
fn imports_naming<'a>(pf: &'a ParsedFile, name: &str) -> Vec<&'a ImportRecord> {
    pf.imports
        .iter()
        .filter(|imp| imp.specifiers.iter().any(|specifier| specifier == name))
        .collect()
}

/// The directory of the package that a `package.json` at `path` describes.
fn package_dir_of_manifest(path: &str) -> Option<&str> {
    match path {
        "package.json" => Some(""),
        path => path.strip_suffix("/package.json"),
    }
}

/// Whether `source` is how a JavaScript module names a package, not a file near it.
fn is_package_specifier(source: &str) -> bool {
    !source.is_empty() && !source.starts_with(['.', '/']) && !is_local_import_source(source)
}

/// The package a specifier names: `@scope/name` or `name`, whatever path follows it.
fn package_of_specifier(source: &str) -> &str {
    let mut slashes = source.match_indices('/').map(|(at, _)| at);
    let end = if source.starts_with('@') {
        slashes.nth(1)
    } else {
        slashes.next()
    };
    &source[..end.unwrap_or(source.len())]
}

/// A path the way an import names it: in lower case, without the extension of a module and
/// without the `index` that stands for its folder.
fn module_path_of(path: &str) -> String {
    let path = path.replace('\\', "/").to_ascii_lowercase();
    let module = [
        ".d.ts", ".tsx", ".ts", ".mts", ".cts", ".jsx", ".js", ".mjs", ".cjs",
    ]
    .iter()
    .find_map(|extension| path.strip_suffix(extension))
    .unwrap_or(&path);
    module.strip_suffix("/index").unwrap_or(module).to_owned()
}

/// Where a relative import written in the file at `importer` points, as a module path.
fn relative_import_target(importer: &str, source: &str) -> Option<String> {
    let mut at: Vec<&str> = importer.split('/').collect();
    at.pop();
    for segment in source.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                at.pop()?;
            }
            segment => at.push(segment),
        }
    }
    Some(module_path_of(&at.join("/")))
}

fn is_local_import_source(src: &str) -> bool {
    let s = src.trim();
    s.starts_with("./")
        || s.starts_with("../")
        || s.starts_with('/')
        || s.starts_with("@/")
        || s.starts_with("~/")
        || s.starts_with("crate::")
        || s.starts_with("super::")
        || s.starts_with("self::")
        || s.starts_with("modules/")
        || s.starts_with("packages/")
        || s.starts_with("src/")
        || s.starts_with("app/")
}

fn is_generic_unresolved_ident(ident: &str) -> bool {
    matches!(
        ident,
        "Error"
            | "Result"
            | "Option"
            | "String"
            | "Object"
            | "Array"
            | "Promise"
            | "Record"
            | "Number"
            | "Boolean"
            | "Date"
            | "Map"
            | "Set"
            | "Vec"
            | "Box"
            | "Arc"
            | "Path"
            | "PathBuf"
            | "Value"
            | "Context"
            | "Request"
            | "Response"
            | "Config"
            | "State"
            | "Status"
            | "Client"
            | "Server"
            | "Handler"
    )
}

fn is_generic_member_method(method: &str) -> bool {
    method.len() < 4
        || matches!(
            method,
            "keys"
                | "values"
                | "items"
                | "iter"
                | "next"
                | "find"
                | "sort"
                | "join"
                | "trim"
                | "read"
                | "open"
                | "send"
                | "load"
                | "init"
                | "stop"
                | "free"
                | "drop"
                | "copy"
                | "from"
                | "into"
                | "clone"
                | "clear"
                | "close"
                | "write"
                | "parse"
                | "start"
                | "check"
                | "count"
                | "split"
                | "strip"
                | "match"
                | "apply"
                | "fetch"
                | "build"
                | "reset"
                | "print"
                | "debug"
                | "error"
                | "trace"
                | "index"
                | "empty"
                | "first"
                | "slice"
                | "merge"
                | "patch"
                | "query"
                | "watch"
                | "serve"
                | "push"
                | "extend"
                | "retain"
                | "insert"
                | "remove"
                | "contains"
                | "starts_with"
                | "ends_with"
                | "is_empty"
                | "to_owned"
                | "to_string"
                | "as_str"
                | "unwrap"
                | "expect"
                | "collect"
                | "filter"
                | "format"
                | "execute"
                | "select"
                | "where"
                | "create"
                | "update"
                | "delete"
        )
}

fn is_stdlib_receiver_hint(recv: &str) -> bool {
    matches!(
        recv,
        "console"
            | "Math"
            | "Object"
            | "Array"
            | "JSON"
            | "Promise"
            | "String"
            | "Number"
            | "Date"
            | "RegExp"
            | "std"
            | "fmt"
            | "os"
            | "sys"
            | "io"
            | "log"
            | "logger"
            | "ctx"
            | "req"
            | "res"
            | "t"
            | "expect"
            | "assert"
            | "fs"
            | "path"
            | "env"
            | "vec"
            | "map"
            | "set"
            | "str"
            | "out"
            | "buf"
            | "self"
            | "this"
            | "super"
            | "base"
    )
}

fn parent_dir(rel_path: &str) -> Option<&str> {
    let (dir, _) = rel_path.rsplit_once('/')?;
    if dir.is_empty() {
        None
    } else {
        Some(dir)
    }
}

fn infer_module_schema_name(rel_path: &str) -> Option<String> {
    let parts: Vec<&str> = rel_path.split('/').collect();
    if parts.len() >= 2 && matches!(parts[0], "modules" | "extensions" | "packages" | "cloud") {
        return Some(parts[1].replace('-', "_").to_ascii_lowercase());
    }
    None
}

/// Which files a repository walk reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WalkScope {
    /// Files the index can parse, within its size limits.
    Indexable,
    /// Every file the ignore rules let through.
    EveryFile,
}

fn walk_single_root(
    root: &Path,
    virtual_prefix: Option<&str>,
    policy: &PolicyEngine,
    scope: WalkScope,
) -> Vec<DiscoveredFile> {
    struct BatchFlusher<'a> {
        sink: &'a Mutex<Vec<DiscoveredFile>>,
        local: Vec<DiscoveredFile>,
    }
    impl Drop for BatchFlusher<'_> {
        fn drop(&mut self) {
            if !self.local.is_empty() {
                if let Ok(mut guard) = self.sink.lock() {
                    guard.append(&mut self.local);
                }
            }
        }
    }

    let collected: Mutex<Vec<DiscoveredFile>> = Mutex::new(Vec::new());
    let max_json_bytes = policy.config().workspace.max_json_bytes;
    let root_for_filter = root.to_path_buf();
    let policy_for_filter = policy.clone();

    let mut builder = WalkBuilder::new(root);
    builder
        .hidden(false)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .filter_entry(move |entry| {
            if entry.depth() == 0 {
                return true;
            }
            if let Ok(rel) = entry.path().strip_prefix(&root_for_filter) {
                let rel_str = rel.to_string_lossy().replace('\\', "/");
                if should_skip_path(&rel_str)
                    || policy_for_filter.is_path_ignored(&rel_str)
                    || policy_for_filter.is_path_forbidden(&rel_str)
                {
                    return false;
                }
            }
            true
        });

    let walker = builder.build_parallel();
    walker.run(|| {
        let root_buf = root.to_path_buf();
        let prefix_owned = virtual_prefix.map(ToOwned::to_owned);
        let mut flusher = BatchFlusher {
            sink: &collected,
            local: Vec::with_capacity(128),
        };
        Box::new(move |entry_res| {
            if let Ok(entry) = entry_res {
                if entry.file_type().is_some_and(|ft| ft.is_file()) {
                    if let Ok(rel) = entry.path().strip_prefix(&root_buf) {
                        let raw_rel = rel.to_string_lossy().replace('\\', "/");
                        let rel_str = match &prefix_owned {
                            Some(p) => format!("{p}/{raw_rel}"),
                            None => raw_rel.clone(),
                        };
                        if !should_skip_path(&raw_rel)
                            && !policy.is_path_ignored(&raw_rel)
                            && !policy.is_path_forbidden(&rel_str)
                            && (scope == WalkScope::EveryFile || is_indexable_extension(&raw_rel))
                        {
                            if let Ok(meta) = entry.metadata() {
                                let lower = raw_rel.to_ascii_lowercase();
                                let max_bytes = if scope == WalkScope::EveryFile {
                                    u64::MAX
                                } else if lower.ends_with(".json") || lower.ends_with(".jsonc") {
                                    max_json_bytes
                                } else {
                                    1_048_576
                                };
                                if meta.len() <= max_bytes {
                                    let mtime_ns = meta
                                        .modified()
                                        .ok()
                                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                                        .map_or(0, |d| d.as_nanos());
                                    flusher.local.push(DiscoveredFile {
                                        rel_path: rel_str,
                                        abs_path: entry.into_path(),
                                        mtime_ns,
                                        len: meta.len(),
                                    });
                                    if flusher.local.len() >= 128 {
                                        if let Ok(mut guard) = flusher.sink.lock() {
                                            guard.append(&mut flusher.local);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            ignore::WalkState::Continue
        })
    });

    collected.into_inner().unwrap_or_default()
}

fn should_skip_path(rel: &str) -> bool {
    rel == ".git"
        || rel.starts_with(".git/")
        || rel == ".facet"
        || rel.starts_with(".facet/")
        || rel == "node_modules"
        || rel.contains("/node_modules/")
        || rel.starts_with("node_modules/")
        || rel == "dist"
        || rel.contains("/dist/")
        || rel.starts_with("dist/")
        || rel == ".next"
        || rel.contains("/.next/")
        || rel == "target"
        || rel.contains("/target/")
        || rel.starts_with("target/")
        || rel == "__pycache__"
        || rel.contains("/__pycache__/")
        || rel == "scene/out"
        || rel.starts_with("scene/out/")
        || rel.contains("/scene/out/")
        || rel == "work/render-comparison"
        || rel.starts_with("work/render-comparison/")
}

fn import_source_tail(source: &str) -> String {
    let norm = source.replace('\\', "/");
    let no_ext = norm
        .trim_end_matches(".ts")
        .trim_end_matches(".tsx")
        .trim_end_matches(".js")
        .trim_end_matches(".mjs")
        .trim_end_matches(".py");
    let parts: Vec<&str> = no_ext
        .split('/')
        .filter(|p| !p.is_empty() && *p != "." && *p != "..")
        .collect();
    let take = parts.len().min(3);
    parts[parts.len() - take..].join("/").to_ascii_lowercase()
}

fn path_matches_import_tail(candidate_path: &str, tail: &str) -> bool {
    let norm = candidate_path.replace('\\', "/").to_ascii_lowercase();
    let no_ext = norm
        .trim_end_matches(".ts")
        .trim_end_matches(".tsx")
        .trim_end_matches(".js")
        .trim_end_matches(".mjs")
        .trim_end_matches(".py");
    no_ext == tail || no_ext.ends_with(&format!("/{tail}"))
}

fn is_indexable_extension(rel: &str) -> bool {
    let lower = rel.to_ascii_lowercase();
    [
        ".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs", ".sql", ".prisma",
        ".graphql", ".gql", ".proto", ".yaml", ".yml", ".json", ".jsonc", ".toml", ".rs", ".py",
        ".go", ".java", ".cs", ".c", ".cpp", ".cc", ".cxx", ".hpp", ".hh", ".hxx", ".h", ".rb",
        ".php", ".kt", ".kts", ".swift", ".sh", ".bash", ".zsh", ".tf", ".tfvars", ".hcl", ".html",
        ".htm", ".css",
    ]
    .iter()
    .any(|ext| lower.ends_with(ext))
}

fn insert_sorted(v: &mut Vec<AnchorUri>, a: AnchorUri) {
    let idx = match v.binary_search(&a) {
        Ok(i) | Err(i) => i,
    };
    v.insert(idx, a);
}

fn remove_sorted_one(v: &mut Vec<AnchorUri>, a: &AnchorUri) {
    if let Ok(idx) = v.binary_search(a) {
        v.remove(idx);
    }
}

fn remove_from_index(
    index: &mut imbl::HashMap<String, Vec<AnchorUri>>,
    key: &str,
    anchor: &AnchorUri,
) {
    let became_empty = if let Some(v) = index.get_mut(key) {
        remove_sorted_one(v, anchor);
        v.is_empty()
    } else {
        false
    };
    if became_empty {
        index.remove(key);
    }
}

/// Inserts `a` into the sorted `v` unless it is there already.
fn insert_sorted_unique(v: &mut Vec<AnchorUri>, a: AnchorUri) {
    if let Err(idx) = v.binary_search(&a) {
        v.insert(idx, a);
    }
}

fn collect_dependent_names<'a>(pf: &'a ParsedFile, out: &mut HashSet<&'a str>) {
    for sym in &pf.symbols {
        for r in &sym.references {
            out.insert(r.as_str());
        }
        for mc in &sym.member_calls {
            out.insert(mc.method.as_str());
        }
        if sym.kind == SymbolKind::ContractOperation
            && matches!(pf.scheme, AnchorScheme::Graphql | AnchorScheme::Proto)
        {
            if let Some((_, op_name)) = sym.name.rsplit_once('.') {
                out.insert(op_name);
            }
        }
    }
    for eref in &pf.event_refs {
        out.insert(eref.event_name.as_str());
    }
    for jref in &pf.job_refs {
        out.insert(jref.job_name.as_str());
    }
}

fn symbol_link_profile(
    pf: Option<&ParsedFile>,
) -> StdHashMap<&str, Vec<(&AnchorUri, SymbolKind, bool)>> {
    let mut map: StdHashMap<&str, Vec<(&AnchorUri, SymbolKind, bool)>> = StdHashMap::new();
    let Some(pf) = pf else {
        return map;
    };
    for sym in &pf.symbols {
        map.entry(sym.name.as_str())
            .or_default()
            .push((&sym.anchor, sym.kind, sym.exported));
    }
    for entries in map.values_mut() {
        entries.sort_by(|a, b| {
            a.0.cmp(b.0)
                .then_with(|| (a.1 as u8).cmp(&(b.1 as u8)))
                .then_with(|| a.2.cmp(&b.2))
        });
    }
    map
}

fn collect_changed_symbol_names(
    old_pf: Option<&ParsedFile>,
    new_pf: Option<&ParsedFile>,
    out: &mut BTreeSet<String>,
) {
    let old_map = symbol_link_profile(old_pf);
    let new_map = symbol_link_profile(new_pf);
    for (name, old_entries) in &old_map {
        if new_map.get(name) != Some(old_entries) {
            out.insert((*name).to_owned());
        }
    }
    for name in new_map.keys() {
        if !old_map.contains_key(name) {
            out.insert((*name).to_owned());
        }
    }
}

fn i18n_profile(pf: Option<&ParsedFile>) -> BTreeSet<(&AnchorUri, &str)> {
    let mut set = BTreeSet::new();
    if let Some(pf) = pf {
        for sym in &pf.symbols {
            if sym.kind == SymbolKind::I18nKey {
                set.insert((&sym.anchor, sym.name.as_str()));
            }
        }
    }
    set
}

type AnchorNameSet<'a> = BTreeSet<(&'a AnchorUri, &'a str)>;

fn schema_table_profile(pf: Option<&ParsedFile>) -> (AnchorNameSet<'_>, AnchorNameSet<'_>) {
    let mut models = BTreeSet::new();
    let mut aliases = BTreeSet::new();
    if let Some(pf) = pf {
        let mut model_anchors = HashSet::new();
        for sym in &pf.symbols {
            if sym.kind == SymbolKind::SchemaModel {
                models.insert((&sym.anchor, sym.name.as_str()));
                model_anchors.insert(&sym.anchor);
            }
        }
        for tref in &pf.table_refs {
            if model_anchors.contains(&tref.from_anchor) {
                aliases.insert((&tref.from_anchor, tref.table_name.as_str()));
            }
        }
    }
    (models, aliases)
}

fn event_job_profile(pf: Option<&ParsedFile>) -> BTreeSet<(&AnchorUri, u8, &str)> {
    let mut set = BTreeSet::new();
    if let Some(pf) = pf {
        for sym in &pf.symbols {
            if matches!(
                sym.kind,
                SymbolKind::EventSchema | SymbolKind::EventConsumer | SymbolKind::JobHandler
            ) {
                set.insert((&sym.anchor, sym.kind as u8, sym.name.as_str()));
            }
        }
    }
    set
}

pub(crate) fn schema_table_alias_keys(raw_name: &str) -> BTreeSet<String> {
    let lower = raw_name.trim().to_ascii_lowercase();
    let snake = camel_to_snake(raw_name.trim());
    let mut keys = BTreeSet::new();
    for base in [lower, snake] {
        if base.is_empty() {
            continue;
        }
        keys.insert(base.clone());
        if let Some((_, short)) = base.rsplit_once('.') {
            keys.insert(short.to_owned());
        }
        // Simple singular/plural alignment so Prisma `model TaxId` matches `tax_ids` and
        // Drizzle `invoices` matches `invoice`.
        if let Some(stem) = base.strip_suffix("ies") {
            keys.insert(format!("{stem}y"));
        } else if let Some(stem) = base.strip_suffix('s') {
            if stem.len() >= 2 {
                keys.insert(stem.to_owned());
            }
        } else if let Some(stem) = base.strip_suffix('y') {
            keys.insert(format!("{stem}ies"));
            keys.insert(format!("{base}s"));
        } else {
            keys.insert(format!("{base}s"));
        }
    }
    keys
}

pub(crate) fn register_schema_table_aliases(
    table_index: &mut imbl::HashMap<String, Vec<AnchorUri>>,
    raw_name: &str,
    anchor: &AnchorUri,
) {
    for key in schema_table_alias_keys(raw_name) {
        let entry = table_index.entry(key).or_default();
        if let Err(idx) = entry.binary_search(anchor) {
            entry.insert(idx, anchor.clone());
        }
    }
}

fn unregister_schema_table_aliases(
    table_index: &mut imbl::HashMap<String, Vec<AnchorUri>>,
    raw_name: &str,
    anchor: &AnchorUri,
) {
    for key in schema_table_alias_keys(raw_name) {
        let became_empty = if let Some(entry) = table_index.get_mut(&key) {
            remove_sorted_one(entry, anchor);
            entry.is_empty()
        } else {
            false
        };
        if became_empty {
            table_index.remove(&key);
        }
    }
}

fn camel_to_snake(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 4);
    for (idx, c) in s.chars().enumerate() {
        if c.is_ascii_uppercase() {
            if idx > 0 && !out.ends_with('_') {
                out.push('_');
            }
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c.to_ascii_lowercase());
        }
    }
    out
}

fn is_test_or_e2e_path(rel: &str) -> bool {
    let lower = rel.to_ascii_lowercase();
    lower.starts_with("e2e/")
        || lower.contains("/e2e/")
        || lower.contains("/__tests__/")
        || lower.ends_with(".test.ts")
        || lower.ends_with(".test.tsx")
        || lower.ends_with(".spec.ts")
        || lower.ends_with(".spec.tsx")
}

pub(crate) fn package_prefix(rel: &str) -> &str {
    let mut parts = rel.split('/');
    let Some(first) = parts.next() else {
        return rel;
    };
    if let Some(second) = parts.next() {
        let len = first.len() + 1 + second.len();
        &rel[..len]
    } else {
        first
    }
}

fn is_primary_locale_path(path: &str, primary_locale: &str) -> bool {
    let norm_path = path.replace('\\', "/").to_ascii_lowercase();
    let norm_pref = primary_locale
        .trim()
        .replace('\\', "/")
        .to_ascii_lowercase();
    if norm_pref.is_empty() {
        return norm_path.ends_with("/en.json") || norm_path == "en.json";
    }
    if norm_path == norm_pref || norm_path.ends_with(&format!("/{norm_pref}")) {
        return true;
    }
    let file_name = norm_pref.rsplit('/').next().unwrap_or(&norm_pref);
    if file_name.contains('.') {
        norm_path == file_name || norm_path.ends_with(&format!("/{file_name}"))
    } else {
        norm_path.ends_with(&format!("/{file_name}.json"))
            || norm_path.ends_with(&format!("/{file_name}.jsonc"))
            || norm_path.contains(&format!("/locales/{file_name}/"))
    }
}
