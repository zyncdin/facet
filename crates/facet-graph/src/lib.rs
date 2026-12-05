//! Unified polyglot dependency hypergraph, parallel `.gitignore`-aware repository
//! indexer (`ignore` + `rayon`), persistent incremental `redb` cache, git-diff seed
//! resolver, token-budgeted causal slicer, call-chain tracer, and local coupling
//! benchmark (`facet bench`).

pub mod cache;
pub mod diff;
pub mod index;
pub mod intent;
pub mod query;
pub mod slicer;

pub use cache::{
    index_directory_cached, resolve_cache_db_path, user_cache_dir, CacheHitKind, CacheStats,
};
pub use diff::{parse_unified_zero_diff, resolve_git_diff_anchors, DiffSliceSeeds, FileDiffHunks};
pub use imbl;
pub use index::{
    resolve_external_roots, DiscoveredFile, EdgeKind, FileDelta, GraphEdge, GraphNode,
    PolyglotGraph,
};
pub use intent::{
    is_probable_intent_phrase, resolve_intent_seeds, tokenize_code_terms, IntentResolution,
    IntentSeedHit,
};
pub use query::{
    BenchEntrypoint, BenchReport, QueryHit, TextHit, TraceDirection, TraceNode, TraceResult,
};
pub use slicer::{
    file_outlines, plan_outline_from_seeds, plan_slice, plan_slice_from_seeds,
    resolve_request_seeds, slice_notes, FileOutline, OmittedFrontierItem, SlicePlan,
    SlicePlanEntry, SliceRequest, UnresolvedReference,
};
