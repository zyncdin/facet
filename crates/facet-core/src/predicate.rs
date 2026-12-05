use serde::{Deserialize, Serialize};
use std::fmt;

use crate::anchor::AnchorUri;

/// Structural wildcard predicates locked under `SIREAD` to prevent phantom reads and
/// cross-file semantic write-skew (e.g., adding an enum variant while a peer writes an
/// exhaustive `switch` in another file).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PredicateExpr {
    /// All members of a TypeScript/Rust/Python enum or union type.
    EnumMembers { anchor: AnchorUri },
    /// All columns & constraints of a SQL table (`schema.table`).
    TableColumns { table: String },
    /// All fields of an interface, struct, or Zod object schema.
    InterfaceFields { anchor: AnchorUri },
    /// All localization keys sharing a namespace prefix (e.g., `invoice.*`).
    I18nPrefix { prefix: String },
    /// Registered HTTP routes under a router or prefix.
    RouteTable { prefix: String },
    /// Escalated module-level export set lock (mirrors PostgreSQL predicate lock escalation).
    ModuleExports { module_path: String },
}

impl fmt::Display for PredicateExpr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EnumMembers { anchor } => write!(f, "enum_members({anchor})"),
            Self::TableColumns { table } => write!(f, "table_columns({table})"),
            Self::InterfaceFields { anchor } => write!(f, "interface_fields({anchor})"),
            Self::I18nPrefix { prefix } => write!(f, "i18n_prefix({prefix})"),
            Self::RouteTable { prefix } => write!(f, "route_table({prefix})"),
            Self::ModuleExports { module_path } => write!(f, "module_exports({module_path})"),
        }
    }
}

/// Diff emitted inside a [`crate::ConflictWitness`] when a `SIREAD` predicate is violated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PredicateDiff {
    pub predicate: String,
    #[serde(default)]
    pub added_members: Vec<String>,
    #[serde(default)]
    pub removed_members: Vec<String>,
}
