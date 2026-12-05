use serde::{Deserialize, Serialize};

use crate::config::SqlMigrationPolicy;

/// Classified PostgreSQL DDL mutation emitted by the folded migration differ.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SqlDdlOp {
    AddColumnNullable {
        table: String,
        column: String,
        data_type: String,
    },
    AddColumnNotNullWithDefault {
        table: String,
        column: String,
        data_type: String,
        default_expr: String,
    },
    AddColumnNotNullWithoutDefault {
        table: String,
        column: String,
        data_type: String,
    },
    DropColumn {
        table: String,
        column: String,
    },
    DropTable {
        table: String,
    },
    AlterColumnType {
        table: String,
        column: String,
        new_type: String,
    },
    DropPolicy {
        table: String,
        policy: String,
    },
    DisableRls {
        table: String,
    },
    AddCheckConstraint {
        table: String,
        constraint: String,
    },
    CreateIndex {
        table: String,
        index: String,
        concurrently: bool,
    },
}

/// Violation emitted when a synthesized SQL migration breaks zero-downtime or security policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SqlSafetyViolation {
    pub code: String,
    pub message: String,
    pub hint: String,
}

/// Enforces expand/contract and RLS immutability safeguards on synthesized SQL operations.
#[must_use]
pub fn validate_sql_ddl_safety(
    ops: &[SqlDdlOp],
    policy: &SqlMigrationPolicy,
    role_allows_destructive: bool,
) -> Vec<SqlSafetyViolation> {
    let allow_destructive = policy.allow_destructive || role_allows_destructive;
    let mut violations = Vec::new();

    for op in ops {
        match op {
            SqlDdlOp::AddColumnNotNullWithoutDefault { table, column, .. }
                if policy.expand_contract && !allow_destructive =>
            {
                violations.push(SqlSafetyViolation {
                    code: "SQL_NOT_NULL_NO_DEFAULT".to_owned(),
                    message: format!(
                        "ADD COLUMN `{table}.{column}` NOT NULL without DEFAULT breaks zero-downtime expand/contract"
                    ),
                    hint: "Add a DEFAULT expression or make the column nullable first, backfill, then constrain.".to_owned(),
                });
            }
            SqlDdlOp::DropColumn { table, column } if !allow_destructive => {
                violations.push(SqlSafetyViolation {
                    code: "SQL_DESTRUCTIVE_DROP_COLUMN".to_owned(),
                    message: format!("DROP COLUMN `{table}.{column}` is blocked by additive migration policy"),
                    hint: "Use expand/contract or escalate destructive drops to human review / elevated role.".to_owned(),
                });
            }
            SqlDdlOp::DropTable { table } if !allow_destructive => {
                violations.push(SqlSafetyViolation {
                    code: "SQL_DESTRUCTIVE_DROP_TABLE".to_owned(),
                    message: format!(
                        "DROP TABLE `{table}` is blocked by additive migration policy"
                    ),
                    hint: "Table drops require explicit human migration review.".to_owned(),
                });
            }
            SqlDdlOp::AlterColumnType {
                table,
                column,
                new_type,
            } if policy.expand_contract && !allow_destructive => {
                violations.push(SqlSafetyViolation {
                    code: "SQL_LOCKING_TYPE_REWRITE".to_owned(),
                    message: format!(
                        "ALTER COLUMN `{table}.{column}` TYPE `{new_type}` triggers full-table ACCESS EXCLUSIVE rewrite"
                    ),
                    hint: "Expand by adding a new typed column, dual-writing, and switching reads.".to_owned(),
                });
            }
            SqlDdlOp::DropPolicy { table, policy: pol } => {
                violations.push(SqlSafetyViolation {
                    code: "SQL_SECURITY_DROP_POLICY".to_owned(),
                    message: format!("DROP POLICY `{pol}` ON `{table}` weakens Row-Level Security"),
                    hint:
                        "RLS policies are governance-protected; escalate to a security maintainer."
                            .to_owned(),
                });
            }
            SqlDdlOp::DisableRls { table } => {
                violations.push(SqlSafetyViolation {
                    code: "SQL_SECURITY_DISABLE_RLS".to_owned(),
                    message: format!(
                        "DISABLE ROW LEVEL SECURITY on `{table}` is unconditionally prohibited"
                    ),
                    hint: "Multi-tenant tables must preserve forced RLS.".to_owned(),
                });
            }
            _ => {}
        }
    }

    violations
}

#[cfg(test)]
mod tests {
    use super::{validate_sql_ddl_safety, SqlDdlOp};
    use crate::config::SqlMigrationPolicy;

    #[test]
    fn allows_nullable_and_defaulted_additions_blocks_destructive_drops() {
        let policy = SqlMigrationPolicy::default();
        let safe = vec![
            SqlDdlOp::AddColumnNullable {
                table: "billing.invoices".to_owned(),
                column: "memo".to_owned(),
                data_type: "text".to_owned(),
            },
            SqlDdlOp::AddColumnNotNullWithDefault {
                table: "billing.invoices".to_owned(),
                column: "currency".to_owned(),
                data_type: "text".to_owned(),
                default_expr: "'USD'".to_owned(),
            },
        ];
        assert!(validate_sql_ddl_safety(&safe, &policy, false).is_empty());

        let unsafe_ops = vec![
            SqlDdlOp::AddColumnNotNullWithoutDefault {
                table: "billing.invoices".to_owned(),
                column: "tax_id".to_owned(),
                data_type: "text".to_owned(),
            },
            SqlDdlOp::DropColumn {
                table: "billing.invoices".to_owned(),
                column: "status".to_owned(),
            },
        ];
        let violations = validate_sql_ddl_safety(&unsafe_ops, &policy, false);
        assert_eq!(violations.len(), 2);
    }
}
