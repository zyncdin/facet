use crate::literals::{lines_inside_literals, LiteralSyntax};
use facet_core::FacetError;
use std::ops::Range;

/// Formatting metadata captured during `get()` so `putback()` preserves original indentation
/// and line endings without polluting untouched siblings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnchorFormatMeta {
    pub base_indent: String,
    pub newline_style: &'static str,
    pub byte_span: Range<usize>,
    /// How the anchor's language writes literals that span lines: their lines are never
    /// re-indented.
    pub literals: LiteralSyntax,
}

/// Detects whether `source` predominantly uses CRLF or LF line endings.
#[must_use]
pub fn detect_newline_style(source: &str) -> &'static str {
    if source.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    }
}

/// Expands a declaration's raw start offset backward to include directly adjacent owned
/// doc-comments (`/** ... */`, `/// ...`, `# ...`) while strictly leaving blank lines and
/// outer section banners outside the span (Strong Retentiveness).
#[must_use]
pub fn attach_owned_doc_comments(source: &str, raw_start: usize) -> usize {
    let prefix = &source[..raw_start];
    let line_start = prefix.rfind('\n').map_or(0, |p| p + 1);
    let mut owned_start = line_start;

    // Walk preceding lines upward while each line is an immediately adjacent comment (0 blank lines).
    let mut cursor = line_start;
    let mut in_block_comment = false;
    while cursor > 0 {
        let prev_end = cursor - 1; // points at '\n'
        let prev_line_start = source[..prev_end].rfind('\n').map_or(0, |p| p + 1);
        let line = source[prev_line_start..prev_end].trim();

        if line.is_empty() {
            break;
        }
        if in_block_comment {
            owned_start = prev_line_start;
            if line.starts_with("/*") {
                in_block_comment = false;
            }
            cursor = prev_line_start;
            continue;
        }
        if line.ends_with("*/") && line.contains("/*") {
            owned_start = prev_line_start;
            cursor = prev_line_start;
            continue;
        }
        if line.ends_with("*/") {
            in_block_comment = true;
            owned_start = prev_line_start;
            cursor = prev_line_start;
            continue;
        }
        if line.starts_with("///")
            || line.starts_with("//")
            || line.starts_with('#')
            || line.starts_with("--")
        {
            // Stop at decorative banner comments (`// === ...`) which belong to outer file trivia.
            if line.contains("===") || line.contains("---") {
                break;
            }
            owned_start = prev_line_start;
            cursor = prev_line_start;
            continue;
        }
        break;
    }

    owned_start
}

/// Extracts a dedented anchor body and its formatting metadata for `get()`. A line that
/// begins inside a literal spanning lines is part of what the literal says and is kept as it
/// is.
#[must_use]
pub fn extract_dedented_block(
    source: &str,
    byte_span: Range<usize>,
    literals: LiteralSyntax,
) -> (String, AnchorFormatMeta) {
    let newline_style = detect_newline_style(source);
    let slice = &source[byte_span.clone()];
    let normalized = slice.replace("\r\n", "\n");

    let base_indent = normalized
        .lines()
        .find(|l| !l.trim().is_empty())
        .map(|l| {
            let trimmed_len = l.trim_start_matches([' ', '\t']).len();
            l[..l.len() - trimmed_len].to_owned()
        })
        .unwrap_or_default();

    let dedented = if base_indent.is_empty() {
        normalized
    } else {
        let inside = lines_inside_literals(&normalized, literals);
        normalized
            .split('\n')
            .zip(inside)
            .map(|(line, inside)| match inside {
                true => line,
                false => line.strip_prefix(&base_indent).unwrap_or(line),
            })
            .collect::<Vec<_>>()
            .join("\n")
    };

    (
        dedented,
        AnchorFormatMeta {
            base_indent,
            newline_style,
            byte_span,
            literals,
        },
    )
}

/// Re-indents `edited_body` using `meta.base_indent` and restores original line endings.
/// A line that begins inside a literal spanning lines is written as it is.
#[must_use]
pub fn reindent_block(edited_body: &str, meta: &AnchorFormatMeta) -> String {
    let lf_body = edited_body.replace("\r\n", "\n");
    let reindented = if meta.base_indent.is_empty() {
        lf_body
    } else {
        let inside = lines_inside_literals(&lf_body, meta.literals);
        lf_body
            .split('\n')
            .zip(inside)
            .map(|(line, inside)| {
                if inside || line.is_empty() {
                    line.to_owned()
                } else {
                    format!("{}{line}", meta.base_indent)
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    };

    if meta.newline_style == "\r\n" {
        reindented.replace('\n', "\r\n")
    } else {
        reindented
    }
}

/// Single lossless replacement span inside a physical source file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpanReplacement {
    pub span: Range<usize>,
    pub replacement: String,
}

/// Applies multiple disjoint byte-span replacements in reverse-offset order so untouched
/// sibling bytes and trivia remain 100% byte-for-byte identical (**Strong Retentiveness**).
pub fn apply_disjoint_splices(
    source: &str,
    mut replacements: Vec<SpanReplacement>,
) -> Result<String, FacetError> {
    if replacements.is_empty() {
        return Ok(source.to_owned());
    }

    // Sort ascending first to verify strict bounds and disjointness.
    replacements.sort_by_key(|r| (r.span.start, r.span.end));
    for pair in replacements.windows(2) {
        if pair[0].span.end > pair[1].span.start {
            return Err(FacetError::Internal(format!(
                "overlapping splice spans {:?} and {:?}",
                pair[0].span, pair[1].span
            )));
        }
    }
    for r in &replacements {
        if r.span.start > r.span.end || r.span.end > source.len() {
            return Err(FacetError::Internal(format!(
                "out-of-bounds splice span {:?} for file len {}",
                r.span,
                source.len()
            )));
        }
    }

    // Apply in reverse order so earlier offsets stay valid.
    let mut output = source.to_owned();
    for r in replacements.into_iter().rev() {
        output.replace_range(r.span, &r.replacement);
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn putget_is_strictly_hippocratic_with_crlf_and_indentation() {
        let src = "// === Banner ===\r\n\r\nclass Svc {\r\n  /** creates */\r\n  create() {\r\n    return 1;\r\n  }\r\n\r\n  // untouched sibling\r\n  other() { return 2; }\r\n}\r\n";
        let raw_start = src.find("create()").expect("create");
        let start = attach_owned_doc_comments(src, raw_start);
        let end = src.find("  }\r\n").expect("end") + 3;

        let (dedented, meta) = extract_dedented_block(src, start..end, LiteralSyntax::JavaScript);
        assert!(dedented.starts_with("/** creates */"));

        let restored = reindent_block(&dedented, &meta);
        let putback = apply_disjoint_splices(
            src,
            vec![SpanReplacement {
                span: meta.byte_span,
                replacement: restored,
            }],
        )
        .expect("splice");

        // Strict Hippocraticness (PutGet): byte-for-byte identical!
        assert_eq!(putback, src);
    }

    #[test]
    fn lines_inside_a_string_are_neither_dedented_nor_reindented() {
        let src = "impl R {\n    fn text() -> &'static str {\n        \"one\ntwo\n            three\"\n    }\n}\n";
        let start = src.find("    fn text").expect("start");
        let end = src.find("    }\n").expect("end") + 5;

        let (dedented, meta) = extract_dedented_block(src, start..end, LiteralSyntax::Rust);

        assert_eq!(
            dedented,
            "fn text() -> &'static str {\n    \"one\ntwo\n            three\"\n}"
        );
        assert_eq!(reindent_block(&dedented, &meta), &src[start..end]);
    }

    #[test]
    fn strong_retentiveness_preserves_siblings_verbatim() {
        let before = "/* keep me */\nconst a = 1;\n\nconst b = 2;\n// trailing\n";
        let a_start = before.find("const a").expect("a");
        let a_end = a_start + "const a = 1;".len();
        let after = apply_disjoint_splices(
            before,
            vec![SpanReplacement {
                span: a_start..a_end,
                replacement: "const a = 42;".to_owned(),
            }],
        )
        .expect("splice");
        assert_eq!(
            after,
            "/* keep me */\nconst a = 42;\n\nconst b = 2;\n// trailing\n"
        );
    }

    proptest! {
        #[test]
        fn identity_splice_always_returns_exact_input(
            prefix in "[a-zA-Z0-9 \n]{0,40}",
            middle in "[a-zA-Z0-9_ ]{1,40}",
            suffix in "[a-zA-Z0-9 \n]{0,40}",
        ) {
            let src = format!("{prefix}{middle}{suffix}");
            let span = prefix.len()..(prefix.len() + middle.len());
            let (dedented, meta) = extract_dedented_block(&src, span, LiteralSyntax::None);
            let rebuilt = reindent_block(&dedented, &meta);
            let out = apply_disjoint_splices(
                &src,
                vec![SpanReplacement { span: meta.byte_span, replacement: rebuilt }],
            ).expect("splice");
            prop_assert_eq!(out, src);
        }
    }
}
