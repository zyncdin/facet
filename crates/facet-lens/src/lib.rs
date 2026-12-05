//! Bidirectional Lens Engine (`get()` projector, `putback()` lossless CST compiler,
//! deterministic TypeScript import reconciler, folded SQL migration synthesizer,
//! unified diff generator, and selective inverse-CST rollback).

pub mod file_ops;
pub mod imports;
pub mod projector;
pub mod putback;

pub use file_ops::{apply_file_ops, file_anchor};
pub use projector::{project_slice, AnchorProjectionMeta, ProjectedSlice};
pub use putback::{
    compute_diff_summary, compute_unified_diff, putback_edits, AnchorUndoEntry, FileUndoEntry,
    PutbackFileChange, PutbackOutput, UndoRecord,
};
