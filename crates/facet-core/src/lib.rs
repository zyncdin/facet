//! Core zero-I/O domain types for **Facet**, a bidirectional writable codebase
//! projection engine with AST-level Serializable Snapshot Isolation (SSI).
//!
//! This crate intentionally performs zero filesystem, network, or async runtime
//! I/O so every engine layer above it can be tested deterministically in memory.

pub mod access;
pub mod anchor;
pub mod error;
pub mod patch;
pub mod predicate;
pub mod slice;
pub mod token;

pub use access::AccessMode;
pub use anchor::{AnchorScheme, AnchorUri, StructuralHash};
pub use error::{FacetError, OutcomeStatus};
pub use patch::{
    AnchorEdit, AnchorPatch, ConflictKind, ConflictWitness, DiagnosticItem, DiagnosticSeverity,
    ExpandedAnchor, FileOp, ImpactedFile, NewBlockSpec, PhysicalChangeKind, StageRequest,
    StageResponse, TestFailureItem, TestRunResponse, TestRunStatus, TextReplace,
};
pub use predicate::{PredicateDiff, PredicateExpr};
pub use slice::{
    escape_body_for_slice, unescape_body_from_slice, LineRange, SliceBlock, SliceDocument,
    SliceHeader, SliceMode, SliceReason, StaleReason,
};
pub use token::{estimate_tokens, signal_to_noise_ratio};
