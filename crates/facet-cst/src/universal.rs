use facet_core::{AnchorScheme, AnchorUri, FacetError, StructuralHash};

use crate::{ParsedFile, ParsedSymbol, SymbolKind};

/// Fallback single-anchor representation for unstructured text/config files.
pub fn parse_fallback_text_file(
    rel_path: &str,
    scheme: AnchorScheme,
    source: &str,
) -> Result<ParsedFile, FacetError> {
    let anchor = AnchorUri::new(scheme, rel_path, "file")?;
    let hash = StructuralHash::from_str_content(source);
    Ok(ParsedFile {
        rel_path: rel_path.to_owned(),
        scheme,
        content_hash: hash.clone(),
        symbols: vec![ParsedSymbol {
            anchor,
            name: rel_path.to_owned(),
            kind: SymbolKind::Module,
            exported: true,
            byte_span: 0..source.len(),
            signature_stub: format!("// file: {rel_path} ({} bytes)", source.len()),
            hash: hash.clone(),
            contract_hash: hash,
            references: Vec::new(),
            member_calls: Vec::new(),
            enum_members: Vec::new(),
        }],
        imports: Vec::new(),
        routes: Vec::new(),
        table_refs: Vec::new(),
        i18n_refs: Vec::new(),
        event_refs: Vec::new(),
        job_refs: Vec::new(),
        api_calls: Vec::new(),
    })
}
