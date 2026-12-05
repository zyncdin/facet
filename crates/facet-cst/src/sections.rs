use std::collections::HashSet;
use std::ops::Range;

/// A disjoint, syntactically self-contained sub-section inside a large procedural function
/// (e.g. `buildPavilionWorks::6_sculpted_rock_armored_limestone_boulder_seawall` or
/// `buildPavilionWorks::preamble`), enabling surgical 400–800 token slices & concurrent edits
/// inside 300–1,000+ line 3D/CAD/geometry builders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FunctionSection {
    /// Stable slug appended as `<fn_name>::<slug>`.
    pub slug: String,
    /// Human-readable section heading extracted from the comment banner.
    pub title: String,
    /// Exact byte span inside the full physical file source.
    pub byte_span: Range<usize>,
    /// True for the local helper/palette preamble preceding the first numbered/bannered section.
    pub is_preamble: bool,
}

/// Decomposes a large brace-delimited TS/JS function body (`fn_span` covering the whole function
/// declaration) into disjoint top-level statement sections delimited by section banners or
/// numbered step comments (`// ===...`, `// --- Title ---`, `// 1. SECTION TITLE`, `// #region`).
///
/// Only activates when the function has `>= 55` lines and `>= 2` depth-0 section headers so
/// small/normal functions remain single-anchor symbols.
#[must_use]
pub fn extract_ts_function_sections(source: &str, fn_span: Range<usize>) -> Vec<FunctionSection> {
    if fn_span.end > source.len() || fn_span.start >= fn_span.end {
        return Vec::new();
    }
    let fn_text = &source[fn_span.clone()];
    if fn_text.bytes().filter(|&b| b == b'\n').count() < 55 {
        return Vec::new();
    }

    // Locate the function body's opening `{` (at paren_depth == 0 after parameter list) and closing `}`.
    let Some((rel_open, rel_close)) = find_ts_body_braces(fn_text) else {
        return Vec::new();
    };
    let body_start = fn_span.start + rel_open + 1;
    let body_end = fn_span.start + rel_close;
    if body_end <= body_start {
        return Vec::new();
    }

    let lines = line_spans_in(source, body_start, body_end);
    let depths = compute_ts_line_start_brace_depths(&lines);

    // Scan lines strictly at statement depth == 0 inside the function body!
    let mut headers: Vec<(usize, String)> = Vec::new();
    let mut i = 0usize;
    while i < lines.len() {
        if depths[i] != 0 {
            i += 1;
            continue;
        }
        let trimmed = lines[i].2.trim();

        // Case 1: Banner line (`// ======` or `// ------`) followed by `// Title`.
        if is_comment_divider(trimmed, "//") && i + 1 < lines.len() && depths[i + 1] == 0 {
            let next_trim = lines[i + 1].2.trim();
            if let Some(title) = extract_comment_title(next_trim, "//") {
                headers.push((i, title));
                // Skip optional closing divider line.
                i += 2;
                if i < lines.len() && is_comment_divider(lines[i].2.trim(), "//") {
                    i += 1;
                }
                continue;
            }
        }

        // Case 2: Inline banner (`// ---- Title ----`, `// === Title ===`, `// #region Title`)
        // or numbered step header (`// 1. ...`, `// 2. ...`).
        if let Some(title) = parse_section_comment_line(trimmed, "//") {
            headers.push((i, title));
        }

        i += 1;
    }

    build_sections_from_headers(source, &lines, &headers, body_start, body_end)
}

/// Decomposes a large Python `def` function (`fn_span` covering the whole `def`) into disjoint
/// base-indent sections delimited by `# ===...`, `# --- Title ---`, `# 1. ...`, or `# region`.
#[must_use]
pub fn extract_python_function_sections(
    source: &str,
    fn_span: Range<usize>,
) -> Vec<FunctionSection> {
    if fn_span.end > source.len() || fn_span.start >= fn_span.end {
        return Vec::new();
    }
    let fn_text = &source[fn_span.clone()];
    if fn_text.bytes().filter(|&b| b == b'\n').count() < 55 {
        return Vec::new();
    }

    let all_lines = line_spans_in(source, fn_span.start, fn_span.end);
    // Find the `def ...:` header line end (supporting multi-line signatures).
    let Some(def_header_end_idx) = all_lines.iter().position(|(_, _, l)| {
        let code = l.split('#').next().unwrap_or("").trim_end();
        code.ends_with(':')
    }) else {
        return Vec::new();
    };
    if def_header_end_idx + 1 >= all_lines.len() {
        return Vec::new();
    }
    let body_lines = &all_lines[def_header_end_idx + 1..];
    let Some(base_indent) = body_lines
        .iter()
        .find(|(_, _, l)| !l.trim().is_empty())
        .map(|(_, _, l)| leading_indent(l))
    else {
        return Vec::new();
    };

    let mut headers: Vec<(usize, String)> = Vec::new();
    let mut i = 0usize;
    while i < body_lines.len() {
        let raw = body_lines[i].2;
        if leading_indent(raw) != base_indent {
            i += 1;
            continue;
        }
        let trimmed = raw.trim();
        if is_comment_divider(trimmed, "#")
            && i + 1 < body_lines.len()
            && leading_indent(body_lines[i + 1].2) == base_indent
        {
            if let Some(title) = extract_comment_title(body_lines[i + 1].2.trim(), "#") {
                headers.push((i, title));
                i += 2;
                if i < body_lines.len() && is_comment_divider(body_lines[i].2.trim(), "#") {
                    i += 1;
                }
                continue;
            }
        }
        if let Some(title) = parse_section_comment_line(trimmed, "#") {
            headers.push((i, title));
        }
        i += 1;
    }

    let body_start = body_lines[0].0;
    let body_end = fn_span.end;
    build_sections_from_headers(source, body_lines, &headers, body_start, body_end)
}

fn build_sections_from_headers(
    source: &str,
    lines: &[(usize, usize, &str)],
    headers: &[(usize, String)],
    body_start: usize,
    body_end: usize,
) -> Vec<FunctionSection> {
    if headers.len() < 2 {
        return Vec::new();
    }

    // Filter out tiny consecutive comment headers (< 3 lines apart) to avoid over-fragmenting.
    let mut kept: Vec<(usize, String)> = Vec::new();
    for (idx, title) in headers {
        if let Some((prev_idx, _)) = kept.last() {
            if idx.saturating_sub(*prev_idx) < 3 {
                continue;
            }
        }
        kept.push((*idx, title.clone()));
    }
    if kept.len() < 2 {
        return Vec::new();
    }

    let mut out = Vec::new();
    let mut used_slugs: HashSet<String> = HashSet::new();

    // Emit local preamble (e.g. local helpers `const add = ...`, palette constants) before section 1.
    let first_idx = kept[0].0;
    if first_idx > 0 {
        let mut pre_start_idx = 0usize;
        while pre_start_idx < first_idx && lines[pre_start_idx].2.trim().is_empty() {
            pre_start_idx += 1;
        }
        let mut pre_end_idx = first_idx;
        while pre_end_idx > pre_start_idx && lines[pre_end_idx - 1].2.trim().is_empty() {
            pre_end_idx -= 1;
        }
        if pre_end_idx > pre_start_idx + 1 {
            let start_off = lines[pre_start_idx].0.max(body_start);
            let end_off = lines[pre_end_idx - 1].1.min(body_end);
            if end_off > start_off {
                used_slugs.insert("preamble".to_owned());
                out.push(FunctionSection {
                    slug: "preamble".to_owned(),
                    title: "Local helpers & constants preamble".to_owned(),
                    byte_span: start_off..end_off,
                    is_preamble: true,
                });
            }
        }
    }

    for (pos, (start_line, title)) in kept.iter().enumerate() {
        let next_line = kept.get(pos + 1).map_or(lines.len(), |(ni, _)| *ni);
        let mut end_line = next_line;
        while end_line > *start_line + 1 && lines[end_line - 1].2.trim().is_empty() {
            end_line -= 1;
        }
        let start_off = lines[*start_line].0.max(body_start);
        let end_off = lines[end_line - 1].1.min(body_end);
        if end_off <= start_off || source[start_off..end_off].trim().is_empty() {
            continue;
        }

        let base_slug = slugify_section_title(title, pos + 1);
        let mut slug = base_slug.clone();
        let mut suffix = 2usize;
        while !used_slugs.insert(slug.clone()) {
            slug = format!("{base_slug}_{suffix}");
            suffix += 1;
        }

        out.push(FunctionSection {
            slug,
            title: title.clone(),
            byte_span: start_off..end_off,
            is_preamble: false,
        });
    }

    if out.iter().filter(|s| !s.is_preamble).count() < 2 {
        return Vec::new();
    }
    out
}

fn find_ts_body_braces(fn_text: &str) -> Option<(usize, usize)> {
    let bytes = fn_text.as_bytes();
    let mut i = 0usize;
    let mut parens = 0isize;
    let mut seen_paren = false;
    let mut open_brace = None;
    let mut depth = 0usize;

    while i < bytes.len() {
        match bytes[i] {
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(bytes.len());
                continue;
            }
            b'"' | b'\'' | b'`' => {
                let q = bytes[i];
                i += 1;
                while i < bytes.len() && bytes[i] != q {
                    if bytes[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
            }
            b'(' if open_brace.is_none() => {
                parens += 1;
                seen_paren = true;
            }
            b')' if open_brace.is_none() => parens = (parens - 1).max(0),
            b'{' if open_brace.is_none() && seen_paren && parens == 0 => {
                open_brace = Some(i);
                depth = 1;
            }
            b'{' if open_brace.is_some() => depth += 1,
            b'}' if open_brace.is_some() => {
                depth -= 1;
                if depth == 0 {
                    return open_brace.map(|o| (o, i));
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn compute_ts_line_start_brace_depths(lines: &[(usize, usize, &str)]) -> Vec<isize> {
    let mut depths = Vec::with_capacity(lines.len());
    let mut depth = 0isize;
    let mut in_block_comment = false;

    for &(_, _, line) in lines {
        depths.push(depth);
        let bytes = line.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if in_block_comment {
                if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    in_block_comment = false;
                    i += 2;
                    continue;
                }
                i += 1;
                continue;
            }
            match bytes[i] {
                b'/' if bytes.get(i + 1) == Some(&b'/') => break,
                b'/' if bytes.get(i + 1) == Some(&b'*') => {
                    in_block_comment = true;
                    i += 2;
                    continue;
                }
                b'"' | b'\'' | b'`' => {
                    let q = bytes[i];
                    i += 1;
                    while i < bytes.len() && bytes[i] != q {
                        if bytes[i] == b'\\' {
                            i += 1;
                        }
                        i += 1;
                    }
                }
                b'{' | b'(' | b'[' => depth += 1,
                b'}' | b')' | b']' => depth = (depth - 1).max(0),
                _ => {}
            }
            i += 1;
        }
    }
    depths
}

fn is_comment_divider(trimmed: &str, prefix: &str) -> bool {
    let Some(rest) = trimmed.strip_prefix(prefix) else {
        return false;
    };
    let clean = rest.trim();
    clean.len() >= 6
        && clean
            .bytes()
            .all(|b| matches!(b, b'=' | b'-' | b'_' | b'*' | b'#'))
}

fn extract_comment_title(trimmed: &str, prefix: &str) -> Option<String> {
    let rest = trimmed.strip_prefix(prefix)?.trim();
    let clean = rest.trim_matches(['=', '-', '*', '#']).trim();
    if clean.len() >= 3 && clean.chars().any(char::is_alphabetic) {
        Some(clean.to_owned())
    } else {
        None
    }
}

fn parse_section_comment_line(trimmed: &str, prefix: &str) -> Option<String> {
    let rest = trimmed.strip_prefix(prefix)?.trim();
    if rest.len() < 4 {
        return None;
    }

    // 1. `#region Title` / `region Title`
    if let Some(after) = rest
        .strip_prefix("#region ")
        .or_else(|| rest.strip_prefix("region "))
    {
        let t = after.trim();
        if !t.is_empty() {
            return Some(t.to_owned());
        }
    }

    // 2. Inline banner: `---- Title ----` or `==== Title ====`
    if rest.starts_with("---") || rest.starts_with("===") {
        let t = rest.trim_matches(['-', '=', ' ']);
        if t.len() >= 3 && t.chars().any(char::is_alphabetic) {
            return Some(t.to_owned());
        }
    }

    // 3. Numbered architectural step header: `1. PALE-LIMESTONE ...`, `2) Curved lagoon...`
    let digit_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if (1..=2).contains(&digit_len) {
        let after_num = &rest[digit_len..];
        if let Some(after_sep) = after_num
            .strip_prefix(". ")
            .or_else(|| after_num.strip_prefix(") "))
        {
            let after_sep = after_sep.trim();
            if after_sep.len() >= 4
                && after_sep
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphabetic() || c == '`')
            {
                return Some(rest.to_owned());
            }
        }
    }

    None
}

fn slugify_section_title(title: &str, fallback_idx: usize) -> String {
    // Strip trailing parenthetical notes `(see ...)` so anchor URIs stay crisp & readable.
    let head = title.split('(').next().unwrap_or(title).trim();
    let mut words: Vec<String> = Vec::new();
    let mut cur = String::new();
    for c in head.chars() {
        if c.is_ascii_alphanumeric() {
            cur.push(c.to_ascii_lowercase());
        } else if !cur.is_empty() {
            words.push(std::mem::take(&mut cur));
            if words.len() >= 7 {
                break;
            }
        }
    }
    if !cur.is_empty() && words.len() < 7 {
        words.push(cur);
    }
    if words.is_empty() {
        format!("section_{fallback_idx}")
    } else {
        words.join("_")
    }
}

fn line_spans_in(source: &str, start: usize, end: usize) -> Vec<(usize, usize, &str)> {
    let mut out = Vec::new();
    let slice = &source[start..end];
    let mut offset = start;
    for part in slice.split('\n') {
        let line_end = offset + part.len();
        out.push((offset, line_end, part));
        offset = (line_end + 1).min(end);
    }
    out
}

fn leading_indent(line: &str) -> usize {
    line.bytes()
        .take_while(|&b| b == b' ' || b == b'\t')
        .map(|b| if b == b'\t' { 4 } else { 1 })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::{extract_python_function_sections, extract_ts_function_sections};

    #[test]
    fn splits_large_ts_procedural_builder_into_disjoint_sections_and_preamble() {
        let mut src = String::from(
            "export function buildPavilionWorks() {\n  const out = [];\n  const STONE = [0.8, 0.8, 0.76];\n  const add = (n: string) => out.push(n);\n\n",
        );
        src.push_str("  // ==============================================\n");
        src.push_str("  // 1. PALE-LIMESTONE POOL TERRACE DECK\n");
        src.push_str("  // ==============================================\n");
        for i in 0..30 {
            src.push_str(&format!("  add('deck_{i}');\n"));
        }
        src.push_str("\n  // ==============================================\n");
        src.push_str("  // 2. ROCK-ARMORED LIMESTONE BOULDER SEAWALL\n");
        src.push_str("  // ==============================================\n");
        for i in 0..30 {
            src.push_str(&format!("  add('boulder_{i}');\n"));
        }
        src.push_str("  return out;\n}\n");

        let sections = extract_ts_function_sections(&src, 0..src.len());
        assert_eq!(
            sections.len(),
            3,
            "expected preamble + 2 sections: {sections:?}"
        );
        assert!(sections[0].is_preamble);
        assert_eq!(sections[0].slug, "preamble");
        assert!(sections[1].slug.starts_with("1_pale_limestone"));
        assert!(sections[2]
            .slug
            .starts_with("2_rock_armored_limestone_boulder_seawall"));
        // Strictly disjoint spans!
        assert!(sections[0].byte_span.end < sections[1].byte_span.start);
        assert!(sections[1].byte_span.end < sections[2].byte_span.start);
    }

    #[test]
    fn splits_large_python_blender_builder_at_base_indent_only() {
        let mut src = String::from(
            "def build_tower_facade(bm, mats):\n    out = []\n    stone = mats.slot('stone')\n\n",
        );
        src.push_str("    # ---- 1. Structural Piers ----\n");
        for i in 0..30 {
            src.push_str(&format!("    out.append(('pier_{i}', stone))\n"));
        }
        src.push_str("    if True:\n        # 99. Inner loop comment must NOT split!\n        out.append('inner')\n\n");
        src.push_str("    # ---- 2. Balcony Glass Guards ----\n");
        for i in 0..30 {
            src.push_str(&format!("    out.append(('glass_{i}', stone))\n"));
        }
        src.push_str("    return out\n");

        let sections = extract_python_function_sections(&src, 0..src.len());
        assert_eq!(
            sections.len(),
            3,
            "expected preamble + 2 sections: {sections:?}"
        );
        assert!(sections.iter().all(|s| !s.slug.contains("99")));
    }
}
