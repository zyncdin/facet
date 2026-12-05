//! Lossless Concrete Syntax Tree (CST) parsers, trivia-preserving span splicers,
//! JSONC/TOML CST mutators, and PostgreSQL folded migration synthesis for Facet.

pub mod jsonc;
pub mod literals;
pub mod rust_cst;
pub mod schema_idl;
pub mod sections;
pub mod splice;
pub mod sql;
pub mod toml_cst;
pub mod treesitter;
mod treesitter_hooks;
pub mod ts;
pub mod universal;

pub use rust_cst::{is_rust_test_module, rust_test_module_insert_offset};

use facet_core::{AnchorScheme, AnchorUri, FacetError, StructuralHash};
use serde::{Deserialize, Serialize};
use std::ops::Range;

/// Structural category of a parsed anchor symbol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SymbolKind {
    Function,
    Method,
    Class,
    Interface,
    TypeAlias,
    Enum,
    Const,
    SqlTable,
    SqlPolicy,
    SchemaModel,
    ContractOperation,
    I18nKey,
    EventSchema,
    EventConsumer,
    JobHandler,
    CodeSection,
    SceneEntity,
    JsonSection,
    TomlSection,
    TestCase,
    ImportsBlock,
    Module,
}

/// Member/method call observed inside a symbol body (e.g. `services.accounts.deleteTaxId(...)`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct MemberCallRef {
    /// Immediate receiver name before the method (e.g. `accounts` in `services.accounts.deleteTaxId`).
    pub receiver_hint: Option<String>,
    /// Method or property name invoked (e.g. `deleteTaxId`).
    pub method: String,
}

/// Extracted top-level or nested addressable symbol inside a physical file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedSymbol {
    pub anchor: AnchorUri,
    pub name: String,
    pub kind: SymbolKind,
    pub exported: bool,
    /// Exact byte span in the physical file including owned doc-comments.
    pub byte_span: Range<usize>,
    /// Compact read-only signature stub (`[readonly:boundary]`).
    pub signature_stub: String,
    /// Structural BLAKE3 hash of the symbol's full body.
    pub hash: StructuralHash,
    /// Hash of the exported contract/signature only (distinguishes body-only vs contract edits).
    pub contract_hash: StructuralHash,
    /// Raw outgoing identifier references observed in this symbol's body.
    pub references: Vec<String>,
    /// Outgoing member/method calls (`receiver.method(...)`) observed in this symbol's body.
    #[serde(default)]
    pub member_calls: Vec<MemberCallRef>,
    /// Enum / string-union members if this symbol defines a closed set (for SSI predicates).
    pub enum_members: Vec<String>,
}

/// Parsed physical `import` declaration (used by deterministic import reconciliation).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportRecord {
    pub source: String,
    pub specifiers: Vec<String>,
    pub is_type_only: bool,
    pub byte_span: Range<usize>,
}

/// HTTP route handler registration extracted by static CST inspection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteRegistration {
    pub method: String,
    pub path: String,
    pub handler_anchor: AnchorUri,
}

/// ORM or SQL query reference to a database table extracted from code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SqlTableRef {
    pub from_anchor: AnchorUri,
    pub table_name: String,
}

/// Translation / i18n key reference extracted from code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct I18nKeyRef {
    pub from_anchor: AnchorUri,
    pub key: String,
}

/// Asynchronous domain event publish or consume reference extracted from code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventRef {
    pub from_anchor: AnchorUri,
    pub event_name: String,
    pub is_publish: bool,
}

/// Background job / queue enqueue reference extracted from code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobRef {
    pub from_anchor: AnchorUri,
    pub job_name: String,
}

/// Frontend / client / Server-Action outbound HTTP API call reference extracted from code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiCallRef {
    pub from_anchor: AnchorUri,
    pub method: String,
    pub path: String,
}

/// Extracted parse metadata for a single physical repository file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParsedFile {
    pub rel_path: String,
    pub scheme: AnchorScheme,
    pub content_hash: StructuralHash,
    pub symbols: Vec<ParsedSymbol>,
    pub imports: Vec<ImportRecord>,
    pub routes: Vec<RouteRegistration>,
    pub table_refs: Vec<SqlTableRef>,
    pub i18n_refs: Vec<I18nKeyRef>,
    #[serde(default)]
    pub event_refs: Vec<EventRef>,
    #[serde(default)]
    pub job_refs: Vec<JobRef>,
    #[serde(default)]
    pub api_calls: Vec<ApiCallRef>,
}

/// Parses any supported workspace file into addressable [`ParsedSymbol`] anchors and
/// cross-layer linker facts.
pub fn parse_file(rel_path: &str, source: &str) -> Result<ParsedFile, FacetError> {
    let scheme = AnchorScheme::from_path(rel_path);
    match scheme {
        // A bundle or a minified stylesheet is kept whole: a build wrote it for a browser, and
        // its names are no references to the code of the repository.
        AnchorScheme::Ts | AnchorScheme::Js | AnchorScheme::Css
            if looks_machine_written(source) =>
        {
            Ok(opaque_file(rel_path, scheme, source))
        }
        AnchorScheme::Ts | AnchorScheme::Js => ts::parse_ts_file(rel_path, scheme, source),
        AnchorScheme::Json | AnchorScheme::I18n => {
            jsonc::parse_jsonc_file(rel_path, scheme, source)
        }
        AnchorScheme::Sql => sql::parse_sql_file(rel_path, source),
        AnchorScheme::Toml => toml_cst::parse_toml_file(rel_path, source),
        AnchorScheme::Rs => rust_cst::parse_rust_file(rel_path, source),
        s if treesitter::supports_scheme(s) => {
            treesitter::parse_treesitter_file(rel_path, s, source)
        }
        _ => universal::parse_fallback_text_file(rel_path, scheme, source),
    }
}

/// The anchor of a symbol named `selector` in `rel_path`: the name itself, or, when symbols
/// before it in the file took that, the name followed by `~2`, `~3` and so on.
///
/// The numbers of a name are given out in order, so the first free one is found by doubling
/// and halving. Counting up from 2 for each of thousands of namesakes took seconds.
pub(crate) fn unique_anchor(
    scheme: AnchorScheme,
    rel_path: &str,
    selector: &str,
    taken: &mut std::collections::HashSet<AnchorUri>,
) -> Result<AnchorUri, FacetError> {
    let base = AnchorUri::new(scheme, rel_path, selector)?;
    if taken.insert(base.clone()) {
        return Ok(base);
    }
    let numbered = |n: usize| AnchorUri::new(scheme, rel_path, format!("{selector}~{n}"));
    // Every number below `low` is taken; `high` is searched for the first that is not.
    let (mut low, mut high) = (2usize, 2usize);
    while taken.contains(&numbered(high)?) {
        low = high + 1;
        high = high.saturating_mul(2);
    }
    while low < high {
        let middle = low + (high - low) / 2;
        if taken.contains(&numbered(middle)?) {
            low = middle + 1;
        } else {
            high = middle;
        }
    }
    let anchor = numbered(low)?;
    taken.insert(anchor.clone());
    Ok(anchor)
}

/// Smallest file that is looked at as possibly machine-written: below it, indexing a file
/// costs nothing worth saving.
const MACHINE_WRITTEN_FROM: usize = 16 * 1024;

/// A line longer than this is one no person wrote by hand.
const LONG_LINE: usize = 1_500;

/// Whether `source` is code a tool wrote for a machine to run: a bundle, a minified build.
/// Most of such a file is on very long lines packed with statements. A long line of data in
/// a file a person wrote (an embedded image, a table) is not that.
#[must_use]
pub fn looks_machine_written(source: &str) -> bool {
    if source.len() < MACHINE_WRITTEN_FROM {
        return false;
    }
    let packed: usize = source
        .lines()
        .filter(|line| line.len() > LONG_LINE && is_packed_code(line))
        .map(str::len)
        .sum();
    packed * 2 > source.len()
}

/// Whether a line is dense with what ends statements and opens blocks and calls.
fn is_packed_code(line: &str) -> bool {
    let marks = line
        .bytes()
        .filter(|byte| matches!(byte, b';' | b'{' | b'}' | b'('))
        .count();
    marks * 40 > line.len()
}

/// A file kept whole, with nothing in it to address.
fn opaque_file(rel_path: &str, scheme: AnchorScheme, source: &str) -> ParsedFile {
    ParsedFile {
        rel_path: rel_path.to_owned(),
        scheme,
        content_hash: StructuralHash::from_str_content(source),
        symbols: Vec::new(),
        imports: Vec::new(),
        routes: Vec::new(),
        table_refs: Vec::new(),
        i18n_refs: Vec::new(),
        event_refs: Vec::new(),
        job_refs: Vec::new(),
        api_calls: Vec::new(),
    }
}

/// Validates that `snippet` is syntactically valid for `scheme` before accepting a staged edit.
pub fn validate_syntax(
    rel_path: &str,
    scheme: AnchorScheme,
    source: &str,
) -> Result<(), FacetError> {
    match scheme {
        AnchorScheme::Ts | AnchorScheme::Js => ts::validate_ts_syntax(rel_path, source),
        AnchorScheme::Json | AnchorScheme::I18n => jsonc::validate_jsonc_syntax(rel_path, source),
        AnchorScheme::Sql => sql::validate_sql_syntax(rel_path, source),
        AnchorScheme::Toml => toml_cst::validate_toml_syntax(rel_path, source),
        AnchorScheme::Rs => rust_cst::validate_rust_syntax(rel_path, source),
        s if treesitter::supports_scheme(s) => {
            treesitter::validate_treesitter_syntax(rel_path, s, source)
        }
        _ => Ok(()),
    }
}

/// Checks `source` the way [`validate_syntax`] does and parses it the way [`parse_file`] does,
/// reading it once where both read the same tree. The parse is `None` when the source is
/// valid but [`parse_file`] cannot read it.
pub fn validate_and_parse(
    rel_path: &str,
    scheme: AnchorScheme,
    source: &str,
) -> Result<Option<ParsedFile>, FacetError> {
    if scheme == AnchorScheme::from_path(rel_path) {
        match scheme {
            // `parse_rust_file` fails exactly where `syn` does, before anything else can.
            AnchorScheme::Rs => {
                return match rust_cst::parse_rust_file(rel_path, source) {
                    Ok(parsed) => Ok(Some(parsed)),
                    Err(_) => rust_cst::validate_rust_syntax(rel_path, source).map(|()| None),
                };
            }
            s if treesitter::supports_scheme(s) => {
                return treesitter::validate_and_parse_treesitter_file(rel_path, s, source)
                    .map(Some);
            }
            _ => {}
        }
    }
    validate_syntax(rel_path, scheme, source)?;
    Ok(parse_file(rel_path, source).ok())
}
