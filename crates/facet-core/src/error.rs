use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Canonical outcome codes emitted by `facet_stage`, `facet_patch`, `facet_commit`, and `facet undo`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum OutcomeStatus {
    Committed,
    ReadyToCommit,
    ExpansionRequired,
    VerifyFailed,
    TestFailed,
    SsiConflict,
    PolicyViolation,
    AnchorCorrupted,
    BlastRadiusExceeded,
    UndoConflict,
}

impl OutcomeStatus {
    /// Standard CLI exit code per specification (`08-protocol-mcp-vfs-cli.md`).
    #[must_use]
    pub const fn exit_code(self) -> i32 {
        match self {
            Self::Committed | Self::ReadyToCommit => 0,
            Self::ExpansionRequired | Self::BlastRadiusExceeded => 10,
            Self::SsiConflict => 11,
            Self::VerifyFailed | Self::TestFailed => 12,
            Self::PolicyViolation => 13,
            Self::AnchorCorrupted => 14,
            Self::UndoConflict => 15,
        }
    }
}

/// Core error type shared across Facet crates.
#[derive(Debug, Error)]
pub enum FacetError {
    #[error("invalid anchor URI `{uri}`: {reason}")]
    InvalidAnchorUri { uri: String, reason: String },

    #[error("invalid access mode `{0}`")]
    InvalidAccessMode(String),

    #[error("invalid structural hash `{0}` (expected 12 lowercase hex chars)")]
    InvalidHash(String),

    #[error("invalid slice IR at line {line}: {reason}")]
    InvalidSliceIr { line: usize, reason: String },

    #[error("unknown transaction `{0}`")]
    UnknownTransaction(String),

    #[error("unknown anchor id `{anchor_id}` in transaction `{tx_id}`")]
    UnknownAnchorInTx { tx_id: String, anchor_id: String },

    #[error("policy violation on `{anchor}` ({mode}): {reason}")]
    PolicyViolation {
        anchor: String,
        mode: String,
        reason: String,
    },

    #[error("anchor corrupted `{anchor}`: {reason}")]
    AnchorCorrupted { anchor: String, reason: String },

    #[error("surgical replace failed on `{anchor}`: {reason}")]
    SurgicalReplaceFailed { anchor: String, reason: String },

    #[error("ambiguous import `{symbol}` in `{file}` (candidates: {candidates:?})")]
    AmbiguousImport {
        symbol: String,
        file: String,
        candidates: Vec<String>,
    },

    #[error("CST parse error in `{file}`: {reason}")]
    ParseError { file: String, reason: String },

    #[error("undo conflict on `{anchor}`: expected HEAD hash `{expected}`, found `{actual}`")]
    UndoConflict {
        anchor: String,
        expected: String,
        actual: String,
    },

    #[error("internal error: {0}")]
    Internal(String),
}
