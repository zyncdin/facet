use facet_core::{AnchorScheme, AnchorUri, FacetError, StructuralHash};
use facet_policy::{validate_sql_ddl_safety, SqlDdlOp, SqlMigrationPolicy, SqlSafetyViolation};
use serde::{Deserialize, Serialize};
use sqlparser::ast::{AlterTableOperation, ColumnDef, ColumnOption, Statement, TableConstraint};
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::parser::Parser;
use std::collections::BTreeMap;
use std::ops::Range;

use crate::splice::attach_owned_doc_comments;
use crate::{ParsedFile, ParsedSymbol, SymbolKind};

/// Effective folded column state reconstructed across a migration chain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectiveColumn {
    pub name: String,
    pub data_type: String,
    pub not_null: bool,
    pub primary_key: bool,
    pub default_expr: Option<String>,
    pub raw_options: Vec<String>,
}

/// Effective folded RLS policy reconstructed across a migration chain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectivePolicy {
    pub name: String,
    pub table: String,
    pub raw_sql: String,
    pub source_file: String,
}

/// Effective folded PostgreSQL table reconstructed across `0001..N.sql`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectiveTable {
    pub name: String,
    pub columns: Vec<EffectiveColumn>,
    pub constraints: Vec<String>,
    pub indexes: Vec<String>,
    pub rls_enabled: bool,
    pub rls_forced: bool,
    pub first_migration: String,
    pub last_migration: String,
}

impl EffectiveTable {
    /// Renders a clean canonical `CREATE TABLE` DDL block suitable for `[writable:additive]`.
    #[must_use]
    pub fn render_virtual_ddl(&self, policies: &[&EffectivePolicy]) -> String {
        let mut out = format!("CREATE TABLE {} (\n", self.name);
        let total = self.columns.len() + self.constraints.len();
        for (idx, col) in self.columns.iter().enumerate() {
            out.push_str("  ");
            out.push_str(&col.name);
            out.push(' ');
            out.push_str(&col.data_type);
            if col.primary_key {
                out.push_str(" PRIMARY KEY");
            }
            if col.not_null && !col.primary_key {
                out.push_str(" NOT NULL");
            }
            if let Some(def) = &col.default_expr {
                out.push_str(" DEFAULT ");
                out.push_str(def);
            }
            for opt in &col.raw_options {
                out.push(' ');
                out.push_str(opt);
            }
            if idx + 1 < total {
                out.push(',');
            }
            out.push('\n');
        }
        for (c_idx, con) in self.constraints.iter().enumerate() {
            out.push_str("  ");
            out.push_str(con);
            if self.columns.len() + c_idx + 1 < total {
                out.push(',');
            }
            out.push('\n');
        }
        out.push_str(");");

        if self.rls_enabled || self.rls_forced || !policies.is_empty() {
            let mode = if self.rls_forced { "forced" } else { "enabled" };
            let names: Vec<&str> = policies.iter().map(|p| p.name.as_str()).collect();
            out.push_str(&format!(
                "\n-- RLS ({mode}): policies=[{}]",
                names.join(", ")
            ));
        }
        for idx_sql in &self.indexes {
            out.push_str(&format!("\n-- INDEX: {idx_sql}"));
        }
        out
    }

    #[must_use]
    pub fn column_names(&self) -> Vec<String> {
        self.columns.iter().map(|c| c.name.clone()).collect()
    }
}

/// Effective database catalog folded across all numbered SQL migration files.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct EffectiveCatalog {
    pub tables: BTreeMap<String, EffectiveTable>,
    pub policies: BTreeMap<String, EffectivePolicy>,
    pub migration_files: Vec<String>,
}

/// Output of diffing a baseline [`EffectiveTable`] against an agent's edited virtual DDL.
#[derive(Debug, Clone)]
pub struct SynthesizedMigration {
    pub filename: String,
    pub sql: String,
    pub ops: Vec<SqlDdlOp>,
    pub violations: Vec<SqlSafetyViolation>,
}

/// Parses an individual SQL file into top-level statement anchors (tables and RLS policies).
pub fn parse_sql_file(rel_path: &str, source: &str) -> Result<ParsedFile, FacetError> {
    let dialect = PostgreSqlDialect {};
    let mut statements = Vec::new();
    for chunk in split_sql_statement_ranges(source) {
        let raw = &source[chunk.clone()];
        let Ok(parsed_one) = Parser::parse_sql(&dialect, raw) else {
            continue;
        };
        // The anchor spans the statement itself plus the comment lines directly above it,
        // not the banners or blank lines that precede it in the same chunk.
        let stmt_start = chunk.start + leading_sql_trivia_len(raw);
        let span = attach_owned_doc_comments(source, stmt_start)..chunk.end;
        statements.extend(parsed_one.into_iter().map(|stmt| (stmt, span.clone())));
    }

    let mut symbols = Vec::new();
    for (stmt, span) in statements {
        let rendered = format!("{stmt};");
        let source_hash = StructuralHash::from_str_content(&source[span.clone()]);
        match stmt {
            Statement::CreateTable(ct) => {
                let tbl_name = normalize_table_name(&ct.name.to_string());
                let anchor =
                    AnchorUri::new(AnchorScheme::Sql, rel_path, format!("table:{tbl_name}"))?;
                let cols: Vec<String> = ct.columns.iter().map(|c| c.name.value.clone()).collect();
                symbols.push(ParsedSymbol {
                    anchor,
                    name: tbl_name,
                    kind: SymbolKind::SqlTable,
                    exported: true,
                    byte_span: span,
                    signature_stub: rendered.clone(),
                    hash: source_hash,
                    contract_hash: StructuralHash::from_str_content(&rendered),
                    references: Vec::new(),
                    member_calls: Vec::new(),
                    enum_members: cols,
                });
            }
            Statement::CreatePolicy {
                name, table_name, ..
            } => {
                let tbl = normalize_table_name(&table_name.to_string());
                let pol = name.value.clone();
                let anchor =
                    AnchorUri::new(AnchorScheme::Sql, rel_path, format!("policy:{tbl}.{pol}"))?;
                symbols.push(ParsedSymbol {
                    anchor,
                    name: format!("{tbl}.{pol}"),
                    kind: SymbolKind::SqlPolicy,
                    exported: true,
                    byte_span: span,
                    signature_stub: rendered.clone(),
                    hash: source_hash,
                    contract_hash: StructuralHash::from_str_content(&rendered),
                    references: vec![tbl],
                    member_calls: Vec::new(),
                    enum_members: Vec::new(),
                });
            }
            _ => {}
        }
    }

    Ok(ParsedFile {
        rel_path: rel_path.to_owned(),
        scheme: AnchorScheme::Sql,
        content_hash: StructuralHash::from_str_content(source),
        symbols,
        imports: Vec::new(),
        routes: Vec::new(),
        table_refs: Vec::new(),
        i18n_refs: Vec::new(),
        event_refs: Vec::new(),
        job_refs: Vec::new(),
        api_calls: Vec::new(),
    })
}

/// Validates PostgreSQL syntax via `sqlparser`.
pub fn validate_sql_syntax(rel_path: &str, source: &str) -> Result<(), FacetError> {
    let dialect = PostgreSqlDialect {};
    Parser::parse_sql(&dialect, source).map_err(|e| FacetError::ParseError {
        file: rel_path.to_owned(),
        reason: e.to_string(),
    })?;
    Ok(())
}

/// Folds a lexicographically sorted sequence of `(rel_path, sql_text)` migration files into
/// one effective PostgreSQL catalog (`EffectiveTable`s + `EffectivePolicy`s).
pub fn fold_migrations(files: &[(String, String)]) -> Result<EffectiveCatalog, FacetError> {
    let dialect = PostgreSqlDialect {};
    let mut sorted = files.to_vec();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));

    let mut catalog = EffectiveCatalog::default();
    for (rel_path, sql_text) in sorted {
        catalog.migration_files.push(rel_path.clone());

        let lower_sql = sql_text.to_ascii_lowercase();
        let raw_stmts = split_sql_statements(&sql_text);
        let mut statements = Vec::new();
        for raw in &raw_stmts {
            if let Ok(mut parsed_one) = Parser::parse_sql(&dialect, raw) {
                statements.append(&mut parsed_one);
            }
        }

        for stmt in statements {
            match stmt {
                Statement::CreateTable(ct) => {
                    let name = normalize_table_name(&ct.name.to_string());
                    let columns = ct.columns.iter().map(column_def_to_effective).collect();
                    let constraints = ct
                        .constraints
                        .iter()
                        .map(TableConstraint::to_string)
                        .collect();
                    catalog.tables.insert(
                        name.clone(),
                        EffectiveTable {
                            name,
                            columns,
                            constraints,
                            indexes: Vec::new(),
                            rls_enabled: false,
                            rls_forced: false,
                            first_migration: rel_path.clone(),
                            last_migration: rel_path.clone(),
                        },
                    );
                }
                Statement::AlterTable {
                    name, operations, ..
                } => {
                    let name = normalize_table_name(&name.to_string());
                    if let Some(table) = catalog.tables.get_mut(&name) {
                        table.last_migration = rel_path.clone();
                        for op in operations {
                            match op {
                                AlterTableOperation::AddColumn { column_def, .. } => {
                                    let eff = column_def_to_effective(&column_def);
                                    if !table.columns.iter().any(|c| c.name == eff.name) {
                                        table.columns.push(eff);
                                    }
                                }
                                AlterTableOperation::DropColumn { column_name, .. } => {
                                    table.columns.retain(|c| c.name != column_name.value);
                                }
                                AlterTableOperation::AddConstraint(constraint) => {
                                    table.constraints.push(constraint.to_string());
                                }
                                AlterTableOperation::EnableRowLevelSecurity => {
                                    table.rls_enabled = true;
                                }
                                AlterTableOperation::DisableRowLevelSecurity => {
                                    table.rls_enabled = false;
                                }
                                _ => {}
                            }
                        }
                    }
                }
                Statement::CreatePolicy {
                    name, table_name, ..
                } => {
                    let tbl = normalize_table_name(&table_name.to_string());
                    let pol_name = name.value.clone();
                    let key = format!("{tbl}.{pol_name}");
                    let raw_sql = format!(
                        "{};",
                        Statement::CreatePolicy {
                            name,
                            table_name,
                            command: None,
                            to: None,
                            using: None,
                            with_check: None,
                            policy_type: None,
                        }
                    );
                    // Preserve original statement text slice where possible.
                    let extracted = extract_policy_text(&sql_text, &pol_name).unwrap_or(raw_sql);
                    catalog.policies.insert(
                        key,
                        EffectivePolicy {
                            name: pol_name,
                            table: tbl.clone(),
                            raw_sql: extracted,
                            source_file: rel_path.clone(),
                        },
                    );
                    if let Some(t) = catalog.tables.get_mut(&tbl) {
                        t.rls_enabled = true;
                    }
                }
                Statement::CreateIndex(ci) => {
                    let tbl = normalize_table_name(&ci.table_name.to_string());
                    if let Some(t) = catalog.tables.get_mut(&tbl) {
                        t.indexes.push(format!("{};", Statement::CreateIndex(ci)));
                        t.last_migration = rel_path.clone();
                    }
                }
                _ => {}
            }
        }

        // Detect `FORCE ROW LEVEL SECURITY` statements cleanly across PG syntax variants.
        for (tbl_name, table) in &mut catalog.tables {
            let short = tbl_name.split('.').next_back().unwrap_or(tbl_name);
            if lower_sql.contains("force row level security")
                && (lower_sql.contains(tbl_name) || lower_sql.contains(short))
            {
                table.rls_enabled = true;
                table.rls_forced = true;
            }
        }
    }

    Ok(catalog)
}

/// Diffs a baseline folded [`EffectiveTable`] against an agent-edited virtual `CREATE TABLE` DDL,
/// validates PostgreSQL expand/contract policy rules, and synthesizes the next numbered SQL migration.
pub fn synthesize_additive_migration(
    baseline: &EffectiveTable,
    edited_virtual_ddl: &str,
    migrations_dir: &str,
    existing_migrations: &[String],
    policy: &SqlMigrationPolicy,
    role_allows_destructive: bool,
) -> Result<SynthesizedMigration, FacetError> {
    let dialect = PostgreSqlDialect {};
    let stmts = Parser::parse_sql(&dialect, edited_virtual_ddl).map_err(|e| {
        FacetError::AnchorCorrupted {
            anchor: format!("sql:{migrations_dir}#table:{}", baseline.name),
            reason: format!("invalid edited virtual SQL DDL: {e}"),
        }
    })?;

    let target = stmts
        .into_iter()
        .find_map(|s| match s {
            Statement::CreateTable(ct) => Some(ct),
            _ => None,
        })
        .ok_or_else(|| FacetError::AnchorCorrupted {
            anchor: format!("sql:{migrations_dir}#table:{}", baseline.name),
            reason: "edited virtual SQL block must contain a CREATE TABLE statement".to_owned(),
        })?;

    let target_cols: Vec<EffectiveColumn> =
        target.columns.iter().map(column_def_to_effective).collect();

    let mut ops = Vec::new();
    let mut sql_lines = vec![
        format!(
            "-- Synthesized by Facet additive lens for {}",
            baseline.name
        ),
        String::new(),
    ];

    // 1. Detect newly added columns.
    for col in &target_cols {
        match baseline.columns.iter().find(|b| b.name == col.name) {
            None => {
                if col.not_null {
                    if let Some(def) = &col.default_expr {
                        ops.push(SqlDdlOp::AddColumnNotNullWithDefault {
                            table: baseline.name.clone(),
                            column: col.name.clone(),
                            data_type: col.data_type.clone(),
                            default_expr: def.clone(),
                        });
                        sql_lines.push(format!(
                            "ALTER TABLE {} ADD COLUMN {} {} NOT NULL DEFAULT {};",
                            baseline.name, col.name, col.data_type, def
                        ));
                    } else {
                        ops.push(SqlDdlOp::AddColumnNotNullWithoutDefault {
                            table: baseline.name.clone(),
                            column: col.name.clone(),
                            data_type: col.data_type.clone(),
                        });
                        sql_lines.push(format!(
                            "ALTER TABLE {} ADD COLUMN {} {} NOT NULL;",
                            baseline.name, col.name, col.data_type
                        ));
                    }
                } else {
                    ops.push(SqlDdlOp::AddColumnNullable {
                        table: baseline.name.clone(),
                        column: col.name.clone(),
                        data_type: col.data_type.clone(),
                    });
                    let def_part = col
                        .default_expr
                        .as_ref()
                        .map_or_else(String::new, |d| format!(" DEFAULT {d}"));
                    sql_lines.push(format!(
                        "ALTER TABLE {} ADD COLUMN {} {}{def_part};",
                        baseline.name, col.name, col.data_type
                    ));
                }
            }
            Some(old_col) if old_col.data_type != col.data_type => {
                ops.push(SqlDdlOp::AlterColumnType {
                    table: baseline.name.clone(),
                    column: col.name.clone(),
                    new_type: col.data_type.clone(),
                });
                sql_lines.push(format!(
                    "ALTER TABLE {} ALTER COLUMN {} TYPE {};",
                    baseline.name, col.name, col.data_type
                ));
            }
            Some(_) => {}
        }
    }

    // 2. Detect dropped columns (checked by destructive policy gate!).
    for old_col in &baseline.columns {
        if !target_cols.iter().any(|c| c.name == old_col.name) {
            ops.push(SqlDdlOp::DropColumn {
                table: baseline.name.clone(),
                column: old_col.name.clone(),
            });
            sql_lines.push(format!(
                "ALTER TABLE {} DROP COLUMN {};",
                baseline.name, old_col.name
            ));
        }
    }

    let violations = validate_sql_ddl_safety(&ops, policy, role_allows_destructive);
    let next_num = next_migration_number(existing_migrations);
    let slug = baseline.name.replace('.', "_");
    let filename = format!("{migrations_dir}/{next_num:04}_alter_{slug}.sql");

    Ok(SynthesizedMigration {
        filename,
        sql: format!("{}\n", sql_lines.join("\n")),
        ops,
        violations,
    })
}

fn next_migration_number(existing: &[String]) -> u32 {
    let max_seen = existing
        .iter()
        .filter_map(|path| {
            let file = path.rsplit('/').next().unwrap_or(path);
            let digits: String = file.chars().take_while(char::is_ascii_digit).collect();
            if digits.is_empty() || digits.len() > 6 {
                None
            } else {
                digits.parse::<u32>().ok()
            }
        })
        .max()
        .unwrap_or(0);
    max_seen + 1
}

fn column_def_to_effective(col: &ColumnDef) -> EffectiveColumn {
    let mut not_null = false;
    let mut primary_key = false;
    let mut default_expr = None;
    let mut raw_options = Vec::new();

    for opt in &col.options {
        match &opt.option {
            ColumnOption::NotNull => not_null = true,
            ColumnOption::Unique { is_primary, .. } => {
                if *is_primary {
                    primary_key = true;
                    not_null = true;
                } else {
                    raw_options.push("UNIQUE".to_owned());
                }
            }
            ColumnOption::Default(expr) => default_expr = Some(expr.to_string()),
            ColumnOption::Check(expr) => raw_options.push(format!("CHECK ({expr})")),
            _ => {}
        }
    }

    EffectiveColumn {
        name: col.name.value.clone(),
        data_type: col.data_type.to_string(),
        not_null,
        primary_key,
        default_expr,
        raw_options,
    }
}

fn normalize_table_name(raw: &str) -> String {
    raw.replace('"', "").trim().to_owned()
}

fn extract_policy_text(sql: &str, policy_name: &str) -> Option<String> {
    let lower = sql.to_ascii_lowercase();
    let needle = format!("create policy {}", policy_name.to_ascii_lowercase());
    let start = lower.find(&needle)?;
    let end = sql[start..].find(';')? + start + 1;
    Some(sql[start..end].trim().to_owned())
}

/// Splits a PostgreSQL migration file into top-level `;`-terminated statements while
/// respecting single-quoted strings, line comments (`--`), block comments (`/* */`),
/// and PostgreSQL dollar-quoted blocks (`$$ ... $$` / `$tag$ ... $tag$`).
fn split_sql_statements(sql: &str) -> Vec<String> {
    split_sql_statement_ranges(sql)
        .into_iter()
        .map(|range| sql[range].to_owned())
        .collect()
}

/// Same split as [`split_sql_statements`], returning each statement's trimmed byte range in
/// `sql` so anchors can point at real source spans.
fn split_sql_statement_ranges(sql: &str) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let bytes = sql.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    let mut in_single = false;
    let mut in_line_comment = false;
    let mut in_block_comment = false;
    let mut dollar_tag: Option<String> = None;

    while i < bytes.len() {
        if in_line_comment {
            if bytes[i] == b'\n' {
                in_line_comment = false;
            }
            i += 1;
            continue;
        }
        if in_block_comment {
            if i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                in_block_comment = false;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if let Some(tag) = &dollar_tag {
            if bytes[i..].starts_with(tag.as_bytes()) {
                i += tag.len();
                dollar_tag = None;
            } else {
                i += 1;
            }
            continue;
        }
        if in_single {
            if bytes[i] == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_single = false;
            }
            i += 1;
            continue;
        }

        if i + 1 < bytes.len() && bytes[i] == b'-' && bytes[i + 1] == b'-' {
            in_line_comment = true;
            i += 2;
            continue;
        }
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            in_block_comment = true;
            i += 2;
            continue;
        }
        if bytes[i] == b'\'' {
            in_single = true;
            i += 1;
            continue;
        }
        if bytes[i] == b'$' {
            if let Some(rel_end) = sql[i + 1..].find('$') {
                let candidate = &sql[i + 1..i + 1 + rel_end];
                if candidate
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_')
                {
                    let tag = format!("${candidate}$");
                    i += tag.len();
                    dollar_tag = Some(tag);
                    continue;
                }
            }
        }
        if bytes[i] == b';' {
            out.extend(trimmed_range(sql, start..i + 1));
            start = i + 1;
        }
        i += 1;
    }

    out.extend(trimmed_range(sql, start..sql.len()));
    out
}

/// Shrinks `range` to exclude surrounding whitespace; `None` when nothing else remains.
fn trimmed_range(sql: &str, range: Range<usize>) -> Option<Range<usize>> {
    let chunk = &sql[range.clone()];
    let trimmed = chunk.trim();
    if trimmed.is_empty() {
        return None;
    }
    let start = range.start + (chunk.len() - chunk.trim_start().len());
    Some(start..start + trimmed.len())
}

/// Length of the whitespace and comments that precede the first token of a statement chunk.
fn leading_sql_trivia_len(chunk: &str) -> usize {
    let bytes = chunk.as_bytes();
    let mut i = 0usize;
    loop {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if bytes[i..].starts_with(b"--") {
            i = chunk[i..].find('\n').map_or(bytes.len(), |p| i + p + 1);
        } else if bytes[i..].starts_with(b"/*") {
            i = chunk[i..].find("*/").map_or(bytes.len(), |p| i + p + 2);
        } else {
            return i;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{fold_migrations, synthesize_additive_migration};
    use facet_policy::SqlMigrationPolicy;

    #[test]
    fn folds_migrations_and_synthesizes_safe_next_migration() {
        let m1 = (
            "db/migrations/0001_init.sql".to_owned(),
            r#"
CREATE TABLE billing.invoices (
  id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
  tenant_id uuid NOT NULL,
  amount_cents integer NOT NULL
);
ALTER TABLE billing.invoices ENABLE ROW LEVEL SECURITY;
ALTER TABLE billing.invoices FORCE ROW LEVEL SECURITY;
CREATE POLICY tenant_isolation ON billing.invoices
  USING (tenant_id = current_setting('app.tenant_id', true)::uuid);
"#
            .to_owned(),
        );
        let m2 = (
            "db/migrations/0002_status.sql".to_owned(),
            "ALTER TABLE billing.invoices ADD COLUMN status text NOT NULL DEFAULT 'draft';"
                .to_owned(),
        );

        let catalog = fold_migrations(&[m1, m2]).expect("fold");
        let tbl = catalog.tables.get("billing.invoices").expect("table");
        assert_eq!(tbl.columns.len(), 4);
        assert!(tbl.rls_forced);
        assert!(catalog
            .policies
            .contains_key("billing.invoices.tenant_isolation"));

        let edited = r#"
CREATE TABLE billing.invoices (
  id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
  tenant_id uuid NOT NULL,
  amount_cents integer NOT NULL,
  status text NOT NULL DEFAULT 'draft',
  currency text NOT NULL DEFAULT 'USD'
);
"#;
        let synth = synthesize_additive_migration(
            tbl,
            edited,
            "db/migrations",
            &catalog.migration_files,
            &SqlMigrationPolicy::default(),
            false,
        )
        .expect("synth");

        assert!(synth.violations.is_empty());
        assert_eq!(
            synth.filename,
            "db/migrations/0003_alter_billing_invoices.sql"
        );
        assert!(synth.sql.contains(
            "ALTER TABLE billing.invoices ADD COLUMN currency TEXT NOT NULL DEFAULT 'USD';"
        ));
    }

    #[test]
    fn blocks_destructive_drop_column_under_default_policy() {
        let m1 = (
            "db/migrations/0001_init.sql".to_owned(),
            "CREATE TABLE billing.invoices (id uuid PRIMARY KEY, status text NOT NULL);".to_owned(),
        );
        let catalog = fold_migrations(&[m1]).expect("fold");
        let tbl = catalog.tables.get("billing.invoices").expect("table");
        let edited = "CREATE TABLE billing.invoices (id uuid PRIMARY KEY);";
        let synth = synthesize_additive_migration(
            tbl,
            edited,
            "db/migrations",
            &catalog.migration_files,
            &SqlMigrationPolicy::default(),
            false,
        )
        .expect("synth");
        assert_eq!(synth.violations.len(), 1);
        assert_eq!(synth.violations[0].code, "SQL_DESTRUCTIVE_DROP_COLUMN");
    }

    #[test]
    fn splits_dollar_quoted_sql_containing_multibyte_utf8_without_panicking() {
        let sql = r#"
DO $$
BEGIN
  -- Spec §4.2 · türkçe ı comment inside dollar quote
  PERFORM 1;
END $$;
CREATE TABLE billing.audit_log (id uuid PRIMARY KEY);
"#;
        let parsed = super::parse_sql_file("db/migrations/0009_utf8.sql", sql).expect("parse");
        assert!(parsed.symbols.iter().any(|s| s.name == "billing.audit_log"));
    }

    #[test]
    fn statement_anchors_span_their_own_statement_not_the_whole_file() {
        let sql = concat!(
            "-- Seed schema\n",
            "CREATE TABLE widgets (\n",
            "  id uuid PRIMARY KEY,\n",
            "  tenant_id uuid NOT NULL\n",
            ");\n",
            "\n",
            "-- ==== Access rules ====\n",
            "\n",
            "-- Tenants only see their own widgets.\n",
            "CREATE POLICY widgets_tenant ON widgets\n",
            "  USING (tenant_id = current_setting('app.tenant_id', true)::uuid);\n",
        );
        let parsed = super::parse_sql_file("db/schema.sql", sql).expect("parse");
        let text_of = |selector: &str| {
            let sym = parsed
                .symbols
                .iter()
                .find(|s| s.anchor.selector() == selector)
                .unwrap_or_else(|| panic!("no anchor `{selector}`"));
            &sql[sym.byte_span.clone()]
        };

        assert_eq!(
            text_of("table:widgets"),
            "-- Seed schema\nCREATE TABLE widgets (\n  id uuid PRIMARY KEY,\n  tenant_id uuid NOT NULL\n);"
        );
        assert_eq!(
            text_of("policy:widgets.widgets_tenant"),
            "-- Tenants only see their own widgets.\nCREATE POLICY widgets_tenant ON widgets\n  USING (tenant_id = current_setting('app.tenant_id', true)::uuid);"
        );
    }
}
