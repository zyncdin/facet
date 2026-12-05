use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

use crate::error::FacetError;

/// Effective mutability and visibility mode for a projected anchor or path.
///
/// Ordering follows strictest-wins precedence:
/// `Forbidden > ReadonlyPolicy > ReadonlyBoundary > WritableAdditive > Writable`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessMode {
    /// Direct lossless CST splice into the physical target file.
    #[serde(rename = "writable")]
    Writable,
    /// Folded virtual view over append-only history (e.g., numbered SQL migrations);
    /// edits synthesize a new additive artifact rather than mutating immutable history.
    #[serde(rename = "writable:additive")]
    WritableAdditive,
    /// External dependency signature/contract projected for type closure.
    /// Acquires a non-blocking `SIREAD` lock; mutations are rejected on stage.
    #[serde(rename = "readonly:boundary")]
    ReadonlyBoundary,
    /// Security/governance-protected code (e.g., RLS policies, auth guards).
    /// Readable for reasoning; immutable to roles without explicit elevation.
    #[serde(rename = "readonly:policy")]
    ReadonlyPolicy,
    /// Completely excluded from graph queries, slices, and putback (secrets, held-out oracles).
    #[serde(rename = "forbidden")]
    Forbidden,
}

impl AccessMode {
    /// Returns numeric restrictiveness rank (higher = stricter).
    #[must_use]
    pub const fn rank(self) -> u8 {
        match self {
            Self::Writable => 0,
            Self::WritableAdditive => 1,
            Self::ReadonlyBoundary => 2,
            Self::ReadonlyPolicy => 3,
            Self::Forbidden => 4,
        }
    }

    /// Combines two access modes using fail-closed strictest-wins precedence.
    #[must_use]
    pub const fn strictest(self, other: Self) -> Self {
        if self.rank() >= other.rank() {
            self
        } else {
            other
        }
    }

    /// Returns `true` if mutations to this anchor are permitted.
    #[must_use]
    pub const fn is_writable(self) -> bool {
        matches!(self, Self::Writable | Self::WritableAdditive)
    }

    /// Returns `true` if this anchor may appear in queries or slices.
    #[must_use]
    pub const fn is_visible(self) -> bool {
        !matches!(self, Self::Forbidden)
    }

    /// Returns `true` if projecting this anchor acquires a `SIREAD` boundary/policy lock.
    #[must_use]
    pub const fn acquires_siread(self) -> bool {
        matches!(self, Self::ReadonlyBoundary | Self::ReadonlyPolicy)
    }

    /// Canonical wire token rendered inside Slice IR headers (`[writable:additive]`).
    #[must_use]
    pub const fn as_ir_str(self) -> &'static str {
        match self {
            Self::Writable => "writable",
            Self::WritableAdditive => "writable:additive",
            Self::ReadonlyBoundary => "readonly:boundary",
            Self::ReadonlyPolicy => "readonly:policy",
            Self::Forbidden => "forbidden",
        }
    }
}

impl fmt::Display for AccessMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_ir_str())
    }
}

impl FromStr for AccessMode {
    type Err = FacetError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "writable" => Ok(Self::Writable),
            "writable:additive" => Ok(Self::WritableAdditive),
            "readonly:boundary" => Ok(Self::ReadonlyBoundary),
            "readonly:policy" => Ok(Self::ReadonlyPolicy),
            "forbidden" => Ok(Self::Forbidden),
            other => Err(FacetError::InvalidAccessMode(other.to_owned())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::AccessMode;

    #[test]
    fn strictest_wins_precedence_holds() {
        assert_eq!(
            AccessMode::Writable.strictest(AccessMode::WritableAdditive),
            AccessMode::WritableAdditive
        );
        assert_eq!(
            AccessMode::WritableAdditive.strictest(AccessMode::ReadonlyBoundary),
            AccessMode::ReadonlyBoundary
        );
        assert_eq!(
            AccessMode::ReadonlyBoundary.strictest(AccessMode::ReadonlyPolicy),
            AccessMode::ReadonlyPolicy
        );
        assert_eq!(
            AccessMode::ReadonlyPolicy.strictest(AccessMode::Forbidden),
            AccessMode::Forbidden
        );
        assert_eq!(
            AccessMode::Forbidden.strictest(AccessMode::Writable),
            AccessMode::Forbidden
        );
    }

    #[test]
    fn ir_roundtrip() {
        for mode in [
            AccessMode::Writable,
            AccessMode::WritableAdditive,
            AccessMode::ReadonlyBoundary,
            AccessMode::ReadonlyPolicy,
            AccessMode::Forbidden,
        ] {
            let parsed: AccessMode = mode.as_ir_str().parse().expect("valid mode string");
            assert_eq!(parsed, mode);
        }
    }
}
