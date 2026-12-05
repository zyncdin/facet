use facet_core::{AnchorScheme, AnchorUri};
use facet_cst::{parse_file, SymbolKind};
use facet_graph::{GraphNode, PolyglotGraph};
use std::collections::{BTreeMap, BTreeSet};

/// Result of running deterministic TypeScript/JS import reconciliation on a mutated file.
#[derive(Debug, Clone)]
pub struct ImportReconcileResult {
    pub updated_source: String,
    pub imports_added: usize,
}

/// Scans newly mutated symbol bodies in a TypeScript/JS file and deterministically inserts
/// missing `import` statements for symbols present in the active slice or uniquely exported
/// in the workspace graph—preserving existing quote style, semicolons, and untouched imports.
///
/// Only a name the edit brings into the file is considered: one that `original_source` (the
/// file before the edit) already used needed no import then and needs none now. Names of the
/// language itself are never imported, and neither is a symbol that is not a top-level export.
#[must_use]
pub fn reconcile_ts_imports(
    file_path: &str,
    original_source: &str,
    mutated_source: &str,
    mutated_bodies: &[String],
    slice_anchors: &[AnchorUri],
    graph: &PolyglotGraph,
) -> ImportReconcileResult {
    let scheme = AnchorScheme::from_path(file_path);
    if !matches!(scheme, AnchorScheme::Ts | AnchorScheme::Js) {
        return ImportReconcileResult {
            updated_source: mutated_source.to_owned(),
            imports_added: 0,
        };
    }

    let Ok(parsed) = parse_file(file_path, mutated_source) else {
        return ImportReconcileResult {
            updated_source: mutated_source.to_owned(),
            imports_added: 0,
        };
    };

    // Collect identifiers already imported or locally declared in this file.
    let mut bound: BTreeSet<String> = BTreeSet::new();
    for imp in &parsed.imports {
        for spec in &imp.specifiers {
            bound.insert(spec.clone());
        }
    }
    for sym in &parsed.symbols {
        bound.insert(sym.name.clone());
    }

    // Collect candidate identifiers referenced inside the edited anchor bodies.
    let mut referenced: BTreeSet<String> = BTreeSet::new();
    for body in mutated_bodies {
        extract_idents(body, &mut referenced);
    }
    let mut used_before: BTreeSet<String> = BTreeSet::new();
    extract_idents(original_source, &mut used_before);

    // Group resolved missing imports by `(source_rel_path, is_type_only)`.
    let mut to_import: BTreeMap<(String, bool), BTreeSet<String>> = BTreeMap::new();

    for ident in referenced {
        if bound.contains(&ident)
            || used_before.contains(&ident)
            || LANGUAGE_NAMES.contains(&ident.as_str())
        {
            continue;
        }
        // Priority 1: symbol projected in the active slice from another file.
        let resolved = slice_anchors
            .iter()
            .filter_map(|a| graph.nodes.get(a))
            .find(|n| n.name == ident && n.file_path != file_path && is_importable(n))
            .or_else(|| {
                // Priority 2: unique exported symbol in the workspace graph.
                let candidates: Vec<_> = graph
                    .name_index
                    .get(&ident)?
                    .iter()
                    .filter_map(|a| graph.nodes.get(a))
                    .filter(|n| is_importable(n) && n.file_path != file_path)
                    .filter(|n| matches!(n.anchor.scheme(), AnchorScheme::Ts | AnchorScheme::Js))
                    .collect();
                if candidates.len() == 1 {
                    Some(candidates[0])
                } else {
                    None
                }
            });

        if let Some(target_node) = resolved {
            let is_type_only = matches!(
                target_node.kind,
                SymbolKind::Interface | SymbolKind::TypeAlias
            );
            let rel_spec = compute_relative_import(file_path, &target_node.file_path);
            to_import
                .entry((rel_spec, is_type_only))
                .or_default()
                .insert(ident);
        }
    }

    if to_import.is_empty() {
        return ImportReconcileResult {
            updated_source: mutated_source.to_owned(),
            imports_added: 0,
        };
    }

    // Detect existing quote & semicolon style from file.
    let quote = if mutated_source.contains("from '") {
        '\''
    } else {
        '"'
    };
    let semi = if mutated_source.contains(";\n") || mutated_source.contains(";\r\n") {
        ";"
    } else {
        ""
    };
    let nl = if mutated_source.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };

    let mut new_lines = Vec::new();
    let mut added_count = 0usize;
    for ((spec, is_type), names) in to_import {
        let joined: Vec<String> = names.into_iter().collect();
        added_count += joined.len();
        let kw = if is_type { "import type" } else { "import" };
        new_lines.push(format!(
            "{kw} {{ {} }} from {quote}{spec}{quote}{semi}",
            joined.join(", ")
        ));
    }

    let insertion_offset = parsed
        .imports
        .iter()
        .map(|i| i.byte_span.end)
        .max()
        .unwrap_or(0);

    let mut updated = String::with_capacity(mutated_source.len() + 128);
    if insertion_offset == 0 {
        updated.push_str(&new_lines.join(nl));
        updated.push_str(nl);
        updated.push_str(mutated_source);
    } else {
        updated.push_str(&mutated_source[..insertion_offset]);
        updated.push_str(nl);
        updated.push_str(&new_lines.join(nl));
        updated.push_str(&mutated_source[insertion_offset..]);
    }

    ImportReconcileResult {
        updated_source: updated,
        imports_added: added_count,
    }
}

/// Words of the TypeScript language itself: its keywords, built-in type names and literals.
/// A workspace symbol that happens to share one of these names is never what the word means.
const LANGUAGE_NAMES: &[&str] = &[
    "abstract",
    "any",
    "as",
    "asserts",
    "async",
    "await",
    "bigint",
    "boolean",
    "break",
    "case",
    "catch",
    "class",
    "const",
    "continue",
    "debugger",
    "declare",
    "default",
    "delete",
    "do",
    "else",
    "enum",
    "export",
    "extends",
    "false",
    "finally",
    "for",
    "from",
    "function",
    "get",
    "if",
    "implements",
    "import",
    "in",
    "infer",
    "instanceof",
    "interface",
    "is",
    "keyof",
    "let",
    "module",
    "namespace",
    "never",
    "new",
    "null",
    "number",
    "object",
    "of",
    "override",
    "private",
    "protected",
    "public",
    "readonly",
    "return",
    "satisfies",
    "set",
    "static",
    "string",
    "super",
    "switch",
    "symbol",
    "this",
    "throw",
    "true",
    "try",
    "type",
    "typeof",
    "undefined",
    "unique",
    "unknown",
    "var",
    "void",
    "while",
    "with",
    "yield",
];

/// Whether `node` can be named in an `import { .. }`: an exported symbol declared at the top
/// level of its file. A method or an object member is reached through its owner instead.
fn is_importable(node: &GraphNode) -> bool {
    node.exported && node.anchor.selector() == node.name
}

fn compute_relative_import(from_file: &str, to_file: &str) -> String {
    let from_parts: Vec<&str> = from_file.split('/').collect();
    let to_parts: Vec<&str> = to_file.split('/').collect();
    let from_dir = &from_parts[..from_parts.len().saturating_sub(1)];
    let to_dir = &to_parts[..to_parts.len().saturating_sub(1)];

    let mut common = 0usize;
    while common < from_dir.len() && common < to_dir.len() && from_dir[common] == to_dir[common] {
        common += 1;
    }

    let mut rel_parts = Vec::new();
    let ups = from_dir.len() - common;
    if ups == 0 {
        rel_parts.push(".".to_owned());
    } else {
        for _ in 0..ups {
            rel_parts.push("..".to_owned());
        }
    }
    for seg in &to_dir[common..] {
        rel_parts.push((*seg).to_owned());
    }
    let file_stem = to_parts
        .last()
        .copied()
        .unwrap_or(to_file)
        .trim_end_matches(".tsx")
        .trim_end_matches(".ts")
        .trim_end_matches(".jsx")
        .trim_end_matches(".js");
    rel_parts.push(format!("{file_stem}.js"));
    rel_parts.join("/")
}

/// Collects the names the code in `source` refers to. Words in comments and string literals
/// are not code, and a name reached through an object (`value.name`, `value?.name`) belongs to
/// that object, so neither is collected. The expressions of a template literal are code.
fn extract_idents(source: &str, out: &mut BTreeSet<String>) {
    let bytes = source.as_bytes();
    let at = |index: usize| bytes.get(index).copied().unwrap_or(0);
    // For each template literal being read, the brace depth its current `${` opened at.
    let mut open_templates: Vec<usize> = Vec::new();
    let mut depth = 0usize;
    let mut after_dot = false;
    let mut i = 0usize;

    while i < bytes.len() {
        let byte = bytes[i];
        match byte {
            b'/' if at(i + 1) == b'/' => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if at(i + 1) == b'*' => {
                i += 2;
                while i < bytes.len() && !(bytes[i] == b'*' && at(i + 1) == b'/') {
                    i += 1;
                }
                i += 2;
            }
            b'\'' | b'"' => {
                i = skip_quoted(bytes, i + 1, byte);
                after_dot = false;
            }
            b'`' => {
                i = skip_template_text(bytes, i + 1, depth, &mut open_templates, &mut depth);
                after_dot = false;
            }
            b'{' => {
                depth += 1;
                after_dot = false;
                i += 1;
            }
            b'}' => {
                depth = depth.saturating_sub(1);
                after_dot = false;
                i += 1;
                if open_templates.last() == Some(&depth) {
                    // The `${ .. }` expression ended; the rest of its template is text again.
                    open_templates.pop();
                    i = skip_template_text(bytes, i, depth, &mut open_templates, &mut depth);
                }
            }
            b'.' => {
                // `...rest` spreads a value; a single dot reaches into one.
                let spread = at(i + 1) == b'.' || (i > 0 && bytes[i - 1] == b'.');
                after_dot = !spread;
                i += 1;
            }
            _ if byte.is_ascii_alphabetic() || byte == b'_' || byte == b'$' => {
                let start = i;
                while i < bytes.len()
                    && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'$')
                {
                    i += 1;
                }
                if !after_dot && i - start >= 2 {
                    out.insert(source[start..i].to_owned());
                }
                after_dot = false;
            }
            _ if byte.is_ascii_digit() => {
                // A number, with any digit separators and suffix: not a name.
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                after_dot = false;
            }
            _ => {
                if !byte.is_ascii_whitespace() {
                    after_dot = false;
                }
                i += 1;
            }
        }
    }
}

/// Returns the index just past the string literal whose text starts at `from` and ends at an
/// unescaped `quote`.
fn skip_quoted(bytes: &[u8], from: usize, quote: u8) -> usize {
    let mut i = from;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            // An unterminated string ends with its line.
            b'\n' => return i,
            byte if byte == quote => return i + 1,
            _ => i += 1,
        }
    }
    bytes.len()
}

/// Reads template literal text from `from`. Returns the index just past the closing backtick,
/// or just past a `${`, in which case the expression that follows is code: the brace depth it
/// opened at is pushed on `open_templates` and `depth` goes one deeper.
fn skip_template_text(
    bytes: &[u8],
    from: usize,
    current_depth: usize,
    open_templates: &mut Vec<usize>,
    depth: &mut usize,
) -> usize {
    let mut i = from;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'`' => return i + 1,
            b'$' if bytes.get(i + 1) == Some(&b'{') => {
                open_templates.push(current_depth);
                *depth = current_depth + 1;
                return i + 2;
            }
            _ => i += 1,
        }
    }
    bytes.len()
}

#[cfg(test)]
mod tests {
    use super::{reconcile_ts_imports, ImportReconcileResult};
    use facet_graph::PolyglotGraph;
    use facet_policy::{FacetConfig, PolicyEngine};

    const EDITED: &str = "src/edited.ts";

    /// Reconciles the imports of `src/edited.ts` after an edit that turned `before` into
    /// `after`, in a workspace that also holds `others`.
    fn reconcile(others: &[(&str, &str)], before: &str, after: &str) -> ImportReconcileResult {
        let policy = PolicyEngine::new(FacetConfig::default()).expect("policy");
        let files = others
            .iter()
            .chain(&[(EDITED, before)])
            .map(|(path, source)| ((*path).to_owned(), (*source).to_owned()))
            .collect();
        let graph = PolyglotGraph::build_from_files(files, &policy).expect("graph");
        reconcile_ts_imports(EDITED, before, after, &[after.to_owned()], &[], &graph)
    }

    const PRICING: &str = "export function price(n: number) {\n  return n * 2\n}\n";

    #[test]
    fn a_function_exported_once_in_the_workspace_is_imported_where_an_edit_calls_it() {
        let result = reconcile(
            &[("src/pricing.ts", PRICING)],
            "export function total(n: number) {\n  return n + 1\n}\n",
            "export function total(n: number) {\n  return price(n) + 1\n}\n",
        );

        assert_eq!(result.imports_added, 1);
        assert!(
            result
                .updated_source
                .starts_with("import { price } from \"./pricing.js\"\n"),
            "{}",
            result.updated_source
        );
    }

    #[test]
    fn a_member_of_an_exported_object_is_not_imported_by_its_own_name() {
        // `s.text` is reached through `s`; there is no export called `text`.
        let after = "export function shout(text: string) {\n  return text.toUpperCase()\n}\n";

        let result = reconcile(
            &[(
                "src/builders.ts",
                "export const s = {\n  text: (max: number) => max,\n}\n",
            )],
            "",
            after,
        );

        assert_eq!(result.updated_source, after);
        assert_eq!(result.imports_added, 0);
    }

    #[test]
    fn a_name_that_belongs_to_the_language_is_not_imported() {
        // A validation library may well export functions called `string` and `number`.
        let schema = "export function string() {\n  return 'text'\n}\n\nexport function number() {\n  return 0\n}\n";
        let after = "export function label(count: number): string {\n  return 'n=' + count\n}\n";

        let result = reconcile(&[("src/schema.ts", schema)], "", after);

        assert_eq!(result.updated_source, after);
        assert_eq!(result.imports_added, 0);
    }

    const TOTAL: &str = "export function total(n: number) {\n  return n + 1\n}\n";

    /// Reconciles an edit that replaces the body line of [`TOTAL`] with `line`, in a workspace
    /// where `price` is exported once.
    fn reconcile_total_line(line: &str) -> ImportReconcileResult {
        let after = TOTAL.replace("  return n + 1", line);
        reconcile(&[("src/pricing.ts", PRICING)], TOTAL, &after)
    }

    #[test]
    fn a_word_in_a_comment_is_not_imported() {
        let line_comment =
            reconcile_total_line("  // the price is doubled upstream\n  return n + 1");
        let block_comment = reconcile_total_line("  /* price: see pricing */\n  return n + 1");

        assert_eq!(
            line_comment.imports_added, 0,
            "{}",
            line_comment.updated_source
        );
        assert_eq!(
            block_comment.imports_added, 0,
            "{}",
            block_comment.updated_source
        );
    }

    #[test]
    fn a_word_in_a_string_is_not_imported() {
        let single = reconcile_total_line("  return 'price ' + n");
        let double = reconcile_total_line("  return \"price \" + n");
        let template = reconcile_total_line("  return `price ${n}`");

        assert_eq!(single.imports_added, 0, "{}", single.updated_source);
        assert_eq!(double.imports_added, 0, "{}", double.updated_source);
        assert_eq!(template.imports_added, 0, "{}", template.updated_source);
    }

    #[test]
    fn a_property_reached_through_an_object_is_not_imported() {
        let plain = reconcile_total_line("  return Math.price + n");
        let optional = reconcile_total_line("  return globalThis?.price + n");
        let chained = reconcile_total_line("  return [n]\n    .price()");

        assert_eq!(plain.imports_added, 0, "{}", plain.updated_source);
        assert_eq!(optional.imports_added, 0, "{}", optional.updated_source);
        assert_eq!(chained.imports_added, 0, "{}", chained.updated_source);
    }

    #[test]
    fn a_call_inside_a_template_expression_or_after_a_spread_is_imported() {
        let template = reconcile_total_line("  return `${price(n)} in total`");
        let nested = reconcile_total_line("  return `a ${`b ${price(n)}`} c`");
        let spread = reconcile_total_line("  return [...price(n)]");

        assert_eq!(template.imports_added, 1, "{}", template.updated_source);
        assert_eq!(nested.imports_added, 1, "{}", nested.updated_source);
        assert_eq!(spread.imports_added, 1, "{}", spread.updated_source);
    }

    #[test]
    fn a_word_the_file_only_mentioned_in_a_comment_is_imported_once_an_edit_calls_it() {
        let before =
            "// like price, but one more\nexport function total(n: number) {\n  return n + 1\n}\n";
        let after = before.replace("n + 1", "price(n) + 1");

        let result = reconcile(&[("src/pricing.ts", PRICING)], before, &after);

        assert_eq!(result.imports_added, 1, "{}", result.updated_source);
    }

    #[test]
    fn a_word_the_file_already_used_is_not_imported_by_a_later_edit() {
        // `logger` here is a property of the argument, and was before the edit.
        let before = "export function total(ctx: { logger: (m: string) => void }, n: number) {\n  ctx.logger('total')\n  return n + 1\n}\n";
        let after = before.replace("n + 1", "n + 2");

        let result = reconcile(
            &[(
                "src/log.ts",
                "export function logger(message: string) {\n  return message\n}\n",
            )],
            before,
            &after,
        );

        assert_eq!(result.updated_source, after);
        assert_eq!(result.imports_added, 0);
    }
}
