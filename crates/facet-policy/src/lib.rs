//! Deterministic policy enforcement, zero-config repository auto-detection,
//! SQL expand/contract safety checks, anchor HMAC sealing, and hash-chained
//! audit trail for Facet.

pub mod audit;
pub mod config;
pub mod engine;
pub mod sql_gate;

pub use audit::{AuditEntry, AuditEventKind, AuditLedger, MutatedAnchorAudit};
pub use config::{
    ExternalRootConfig, FacetConfig, PolicyConfig, RoleConfig, SlicingConfig, SqlMigrationPolicy,
    VerifyConfig, RESERVED_KEYS,
};
pub use engine::{PolicyEngine, PolicyEvaluation};
pub use sql_gate::{validate_sql_ddl_safety, SqlDdlOp, SqlSafetyViolation};
