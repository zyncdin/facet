use facet_core::{AnchorScheme, AnchorUri, FacetError, StructuralHash};
use std::ops::Range;
use toml_edit::{DocumentMut, ImDocument, Item, Table};

use crate::splice::attach_owned_doc_comments;
use crate::{ParsedFile, ParsedSymbol, SymbolKind};

/// Parses a TOML file losslessly via `toml_edit`, exposing each top-level key as a
/// `path:<key>` anchor whose byte span is the exact source text that defines it: the
/// `key = value` line, or the `[key]` header with its entries and any directly following
/// `[key.*]` / `[[key]]` sections, plus owned comment lines above.
///
/// TOML lets a table be reopened later in the file (`[a]` ... `[b]` ... `[a.sub]`). An anchor
/// is one contiguous span, so it covers the first run of sections for its key; later runs
/// stay outside any anchor.
pub fn parse_toml_file(rel_path: &str, source: &str) -> Result<ParsedFile, FacetError> {
    let doc = ImDocument::parse(source).map_err(|e| FacetError::ParseError {
        file: rel_path.to_owned(),
        reason: e.to_string(),
    })?;
    let root = doc.as_table();

    // Every source region that belongs to each top-level key, in document order.
    let keys: Vec<&str> = root.iter().map(|(key, _)| key).collect();
    let mut regions: Vec<(Range<usize>, usize)> = Vec::new();
    for (idx, (_, item)) in root.iter().enumerate() {
        let mut found = Vec::new();
        collect_item_regions(item, &mut found);
        regions.extend(found.into_iter().map(|region| (region, idx)));
    }
    regions.sort_by_key(|(region, _)| (region.start, region.end));

    let mut symbols = Vec::new();
    for (idx, key) in keys.iter().enumerate() {
        let Some(first) = regions.iter().position(|(_, owner)| *owner == idx) else {
            continue;
        };
        let run = regions[first..]
            .iter()
            .take_while(|(_, owner)| *owner == idx);
        let end = run.map(|(region, _)| region.end).max().unwrap_or(0);
        let start =
            attach_owned_doc_comments(source, first_text_on_line(source, regions[first].0.start));
        if start >= end || end > source.len() {
            continue;
        }
        let body = &source[start..end];
        let hash = StructuralHash::from_str_content(body);
        symbols.push(ParsedSymbol {
            anchor: AnchorUri::new(AnchorScheme::Toml, rel_path, format!("path:{key}"))?,
            name: (*key).to_owned(),
            kind: SymbolKind::TomlSection,
            exported: true,
            byte_span: start..end,
            signature_stub: body.to_owned(),
            hash: hash.clone(),
            contract_hash: hash,
            references: Vec::new(),
            member_calls: Vec::new(),
            enum_members: Vec::new(),
        });
    }

    Ok(ParsedFile {
        rel_path: rel_path.to_owned(),
        scheme: AnchorScheme::Toml,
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

/// Collects the source regions of `item`: the span of every table section (header through
/// last entry) and of every value that is not already inside such a section.
fn collect_item_regions(item: &Item, out: &mut Vec<Range<usize>>) {
    match item {
        Item::None => {}
        Item::Value(value) => out.extend(value.span()),
        Item::Table(table) => collect_table_regions(table, out),
        Item::ArrayOfTables(tables) => {
            for table in tables.iter() {
                collect_table_regions(table, out);
            }
        }
    }
}

fn collect_table_regions(table: &Table, out: &mut Vec<Range<usize>>) {
    out.extend(table.span());
    for (_, child) in table.iter() {
        collect_item_regions(child, out);
    }
}

/// Moves `offset` back to the first non-blank character of its line, so a region that starts
/// at a value (`port` in `server.port = 1`) begins at the key that introduces it.
fn first_text_on_line(source: &str, offset: usize) -> usize {
    let line_start = source[..offset].rfind('\n').map_or(0, |p| p + 1);
    let indent = source[line_start..offset]
        .bytes()
        .take_while(|b| matches!(b, b' ' | b'\t'))
        .count();
    line_start + indent
}

pub fn validate_toml_syntax(rel_path: &str, source: &str) -> Result<(), FacetError> {
    let _: DocumentMut =
        source
            .parse()
            .map_err(|e: toml_edit::TomlError| FacetError::ParseError {
                file: rel_path.to_owned(),
                reason: e.to_string(),
            })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::parse_toml_file;
    use crate::splice::{apply_disjoint_splices, SpanReplacement};
    use crate::ParsedFile;
    use facet_core::StructuralHash;

    fn body<'a>(parsed: &ParsedFile, source: &'a str, selector: &str) -> &'a str {
        let sym = parsed
            .symbols
            .iter()
            .find(|s| s.anchor.selector() == selector)
            .unwrap_or_else(|| panic!("no anchor `{selector}`"));
        &source[sym.byte_span.clone()]
    }

    const MANIFEST: &str = concat!(
        "# Workspace settings\n",
        "title = \"demo\"   # shown next to [workspace] entries\n",
        "\n",
        "[workspace]\n",
        "# members are sorted\n",
        "members = [\n",
        "    \"a\",\n",
        "    \"b\",\n",
        "]\n",
        "\n",
        "[profile.release]\n",
        "lto = true\n",
    );

    #[test]
    fn each_top_level_key_spans_exactly_its_own_source_text() {
        let parsed = parse_toml_file("Cargo.toml", MANIFEST).expect("parse");

        assert_eq!(
            body(&parsed, MANIFEST, "path:title"),
            "# Workspace settings\ntitle = \"demo\""
        );
        assert_eq!(
            body(&parsed, MANIFEST, "path:workspace"),
            "[workspace]\n# members are sorted\nmembers = [\n    \"a\",\n    \"b\",\n]"
        );
        assert_eq!(
            body(&parsed, MANIFEST, "path:profile"),
            "[profile.release]\nlto = true"
        );
    }

    #[test]
    fn hashes_describe_the_spanned_source_and_identity_splices_round_trip() {
        let parsed = parse_toml_file("Cargo.toml", MANIFEST).expect("parse");
        let mut replacements = Vec::new();
        for sym in &parsed.symbols {
            let text = &MANIFEST[sym.byte_span.clone()];
            assert_eq!(
                sym.hash,
                StructuralHash::from_str_content(text),
                "{}",
                sym.anchor
            );
            replacements.push(SpanReplacement {
                span: sym.byte_span.clone(),
                replacement: text.to_owned(),
            });
        }
        let rebuilt = apply_disjoint_splices(MANIFEST, replacements).expect("disjoint spans");
        assert_eq!(rebuilt, MANIFEST);
    }

    #[test]
    fn a_table_reopened_after_another_table_keeps_a_contiguous_span() {
        let source = "[a]\nx = 1\n\n[b]\ny = 2\n\n[a.sub]\nz = 3\n";
        let parsed = parse_toml_file("conf.toml", source).expect("parse");

        assert_eq!(body(&parsed, source, "path:a"), "[a]\nx = 1");
        assert_eq!(body(&parsed, source, "path:b"), "[b]\ny = 2");
    }

    #[test]
    fn dotted_keys_and_arrays_of_tables_are_spanned() {
        let source = "server.port = 8080\nserver.host = \"h\"\n\n[[bin]]\nname = \"a\"\n\n[[bin]]\nname = \"b\"\n";
        let parsed = parse_toml_file("conf.toml", source).expect("parse");

        assert_eq!(
            body(&parsed, source, "path:server"),
            "server.port = 8080\nserver.host = \"h\""
        );
        assert_eq!(
            body(&parsed, source, "path:bin"),
            "[[bin]]\nname = \"a\"\n\n[[bin]]\nname = \"b\""
        );
    }
}
