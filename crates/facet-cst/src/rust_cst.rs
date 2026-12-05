use facet_core::{AnchorScheme, AnchorUri, FacetError, StructuralHash};
use proc_macro2::LineColumn;
use std::collections::BTreeSet;
use syn::spanned::Spanned;
use syn::{ImplItem, Item, UseTree, Visibility};

use crate::splice::attach_owned_doc_comments;
use crate::{ImportRecord, MemberCallRef, ParsedFile, ParsedSymbol, RouteRegistration, SymbolKind};

/// Whether an item can be referenced from another file: `pub` and the restricted forms
/// (`pub(crate)`, `pub(super)`, `pub(in path)`) can, a private item cannot.
fn is_visible_outside_file(vis: &Visibility) -> bool {
    !matches!(vis, Visibility::Inherited)
}

fn has_cfg_test_attr(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        if !attr.path().is_ident("cfg") {
            return false;
        }
        let mut is_test = false;
        let _ = attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("test") {
                is_test = true;
            } else if meta.path.is_ident("all") || meta.path.is_ident("any") {
                let _ = meta.parse_nested_meta(|inner| {
                    if inner.path.is_ident("test") {
                        is_test = true;
                    }
                    Ok(())
                });
            }
            Ok(())
        });
        is_test
    })
}

/// Returns the byte offset of the first top-level `#[cfg(test)] mod ...` item in a Rust source
/// file (including any immediately attached attributes/doc comments, snapped to the start of its
/// line), so newly appended non-test items can be placed before the test module instead of
/// tripping `clippy::items_after_test_module`.
#[must_use]
pub fn rust_test_module_insert_offset(source: &str) -> Option<usize> {
    let file = syn::parse_file(source).ok()?;
    let mapper = LineByteMapper::new(source);
    for item in &file.items {
        if let Item::Mod(item_mod) = item {
            if has_cfg_test_attr(&item_mod.attrs) {
                let first_span = item_mod
                    .attrs
                    .first()
                    .map(Spanned::span)
                    .unwrap_or_else(|| item_mod.span());
                let raw_start = mapper.lc_to_byte(first_span.start())?;
                let attached = attach_owned_doc_comments(source, raw_start);
                let line_start = source[..attached].rfind('\n').map_or(0, |pos| pos + 1);
                return Some(line_start);
            }
        }
    }
    None
}

/// Whether `body` itself declares a `#[cfg(test)]` Rust module.
#[must_use]
pub fn is_rust_test_module(body: &str) -> bool {
    if let Ok(Item::Mod(item_mod)) = syn::parse_str::<Item>(body) {
        return has_cfg_test_attr(&item_mod.attrs);
    }
    body.trim_start().starts_with("#[cfg(test)]")
}

/// Parses a Rust source file using the real `syn` AST parser (`proc-macro2` `span-locations`),
/// extracting top-level items and the items of inline modules (indexed as `module.item`),
/// `impl` methods, enum variants (for Cahill SSI `enum_members`
/// predicates), `#[test]` cases, `use` imports, and Axum/Actix route registrations.
pub fn parse_rust_file(rel_path: &str, source: &str) -> Result<ParsedFile, FacetError> {
    let file = syn::parse_file(source).map_err(|e| FacetError::ParseError {
        file: rel_path.to_owned(),
        reason: e.to_string(),
    })?;

    let mapper = LineByteMapper::new(source);
    let mut symbols = Vec::new();
    let mut imports = Vec::new();
    let mut routes = Vec::new();

    // Items of an inline module (`mod tests { .. }`) are indexed under the module's name.
    let qualified = |owner: &str, name: &str| {
        if owner.is_empty() {
            name.to_owned()
        } else {
            format!("{owner}.{name}")
        }
    };
    let mut pending: Vec<(String, &Item)> = file
        .items
        .iter()
        .rev()
        .map(|item| (String::new(), item))
        .collect();
    while let Some((owner, item)) = pending.pop() {
        match item {
            Item::Mod(item_mod) => {
                if let Some((_, items)) = &item_mod.content {
                    let inner = qualified(&owner, &item_mod.ident.to_string());
                    pending.extend(items.iter().rev().map(|item| (inner.clone(), item)));
                }
            }
            Item::Use(item_use) => {
                let mut names = Vec::new();
                collect_use_tree_names(&item_use.tree, &mut names);
                if let Some(span) = mapper.span_range(item_use.span()) {
                    let raw = source[span.clone()].trim().to_owned();
                    imports.push(ImportRecord {
                        source: raw,
                        specifiers: names,
                        is_type_only: false,
                        byte_span: span,
                    });
                }
            }
            Item::Fn(item_fn) => {
                let Some(raw_span) = mapper.span_range(item_fn.span()) else {
                    continue;
                };
                let span = attach_owned_doc_comments(source, raw_span.start)..raw_span.end;
                let name = item_fn.sig.ident.to_string();
                let is_test = item_fn.attrs.iter().any(|a| {
                    a.path().is_ident("test")
                        || a.path()
                            .segments
                            .last()
                            .is_some_and(|seg| seg.ident == "test")
                });
                let exported = is_visible_outside_file(&item_fn.vis);
                let body = &source[span.clone()];
                let anchor = AnchorUri::new(AnchorScheme::Rs, rel_path, qualified(&owner, &name))?;
                let kind = if is_test {
                    SymbolKind::TestCase
                } else {
                    SymbolKind::Function
                };
                let stub = extract_rust_sig_stub(body);
                collect_rust_routes(&anchor, body, &item_fn.attrs, &mut routes);
                symbols.push(ParsedSymbol {
                    anchor,
                    name,
                    kind,
                    exported,
                    byte_span: span,
                    hash: StructuralHash::from_str_content(body),
                    contract_hash: StructuralHash::from_str_content(&stub),
                    signature_stub: stub,
                    references: extract_rust_idents(body),
                    member_calls: extract_rust_calls(body, None),
                    enum_members: Vec::new(),
                });
            }
            Item::Struct(item_struct) => {
                let Some(raw_span) = mapper.span_range(item_struct.span()) else {
                    continue;
                };
                let span = attach_owned_doc_comments(source, raw_span.start)..raw_span.end;
                let name = item_struct.ident.to_string();
                let exported = is_visible_outside_file(&item_struct.vis);
                let body = &source[span.clone()];
                let anchor = AnchorUri::new(AnchorScheme::Rs, rel_path, qualified(&owner, &name))?;
                symbols.push(ParsedSymbol {
                    anchor,
                    name,
                    kind: SymbolKind::Interface,
                    exported,
                    byte_span: span,
                    hash: StructuralHash::from_str_content(body),
                    contract_hash: StructuralHash::from_str_content(body),
                    signature_stub: body.to_owned(),
                    references: extract_rust_idents(body),
                    member_calls: Vec::new(),
                    enum_members: Vec::new(),
                });
            }
            Item::Enum(item_enum) => {
                let Some(raw_span) = mapper.span_range(item_enum.span()) else {
                    continue;
                };
                let span = attach_owned_doc_comments(source, raw_span.start)..raw_span.end;
                let name = item_enum.ident.to_string();
                let exported = is_visible_outside_file(&item_enum.vis);
                let body = &source[span.clone()];
                let variants: Vec<String> = item_enum
                    .variants
                    .iter()
                    .map(|v| v.ident.to_string())
                    .collect();
                let anchor = AnchorUri::new(AnchorScheme::Rs, rel_path, qualified(&owner, &name))?;
                symbols.push(ParsedSymbol {
                    anchor,
                    name,
                    kind: SymbolKind::Enum,
                    exported,
                    byte_span: span,
                    hash: StructuralHash::from_str_content(body),
                    contract_hash: StructuralHash::from_str_content(body),
                    signature_stub: body.to_owned(),
                    references: extract_rust_idents(body),
                    member_calls: Vec::new(),
                    enum_members: variants,
                });
            }
            Item::Trait(item_trait) => {
                let Some(raw_span) = mapper.span_range(item_trait.span()) else {
                    continue;
                };
                let span = attach_owned_doc_comments(source, raw_span.start)..raw_span.end;
                let name = item_trait.ident.to_string();
                let exported = is_visible_outside_file(&item_trait.vis);
                let body = &source[span.clone()];
                let anchor = AnchorUri::new(AnchorScheme::Rs, rel_path, qualified(&owner, &name))?;
                symbols.push(ParsedSymbol {
                    anchor,
                    name,
                    kind: SymbolKind::Interface,
                    exported,
                    byte_span: span,
                    hash: StructuralHash::from_str_content(body),
                    contract_hash: StructuralHash::from_str_content(body),
                    signature_stub: body.to_owned(),
                    references: extract_rust_idents(body),
                    member_calls: Vec::new(),
                    enum_members: Vec::new(),
                });
            }
            Item::Type(item_ty) => {
                let Some(raw_span) = mapper.span_range(item_ty.span()) else {
                    continue;
                };
                let span = attach_owned_doc_comments(source, raw_span.start)..raw_span.end;
                let name = item_ty.ident.to_string();
                let exported = is_visible_outside_file(&item_ty.vis);
                let body = &source[span.clone()];
                let anchor = AnchorUri::new(AnchorScheme::Rs, rel_path, qualified(&owner, &name))?;
                symbols.push(ParsedSymbol {
                    anchor,
                    name,
                    kind: SymbolKind::TypeAlias,
                    exported,
                    byte_span: span,
                    hash: StructuralHash::from_str_content(body),
                    contract_hash: StructuralHash::from_str_content(body),
                    signature_stub: body.to_owned(),
                    references: extract_rust_idents(body),
                    member_calls: Vec::new(),
                    enum_members: Vec::new(),
                });
            }
            Item::Const(item_const) => {
                let Some(raw_span) = mapper.span_range(item_const.span()) else {
                    continue;
                };
                let span = attach_owned_doc_comments(source, raw_span.start)..raw_span.end;
                let name = item_const.ident.to_string();
                let exported = is_visible_outside_file(&item_const.vis);
                let body = &source[span.clone()];
                let anchor = AnchorUri::new(AnchorScheme::Rs, rel_path, qualified(&owner, &name))?;
                symbols.push(ParsedSymbol {
                    anchor,
                    name,
                    kind: SymbolKind::Const,
                    exported,
                    byte_span: span,
                    hash: StructuralHash::from_str_content(body),
                    contract_hash: StructuralHash::from_str_content(body),
                    signature_stub: body.to_owned(),
                    references: extract_rust_idents(body),
                    member_calls: Vec::new(),
                    enum_members: Vec::new(),
                });
            }
            Item::Impl(item_impl) => {
                let self_ty_name = extract_impl_type_name(&item_impl.self_ty);
                for impl_item in &item_impl.items {
                    if let ImplItem::Fn(method) = impl_item {
                        let Some(raw_span) = mapper.span_range(method.span()) else {
                            continue;
                        };
                        let span = attach_owned_doc_comments(source, raw_span.start)..raw_span.end;
                        let m_name = method.sig.ident.to_string();
                        let exported =
                            is_visible_outside_file(&method.vis) || item_impl.trait_.is_some();
                        let body = &source[span.clone()];
                        let selector = qualified(&owner, &format!("{self_ty_name}.{m_name}"));
                        let anchor = AnchorUri::new(AnchorScheme::Rs, rel_path, &selector)?;
                        let stub = extract_rust_sig_stub(body);
                        collect_rust_routes(&anchor, body, &method.attrs, &mut routes);
                        symbols.push(ParsedSymbol {
                            anchor,
                            name: m_name,
                            kind: SymbolKind::Method,
                            exported,
                            byte_span: span,
                            hash: StructuralHash::from_str_content(body),
                            contract_hash: StructuralHash::from_str_content(&stub),
                            signature_stub: stub,
                            references: extract_rust_idents(body),
                            member_calls: extract_rust_calls(body, Some(&self_ty_name)),
                            enum_members: Vec::new(),
                        });
                    }
                }
            }
            _ => {}
        }
    }

    Ok(ParsedFile {
        rel_path: rel_path.to_owned(),
        scheme: AnchorScheme::Rs,
        content_hash: StructuralHash::from_str_content(source),
        symbols,
        imports,
        routes,
        table_refs: Vec::new(),
        i18n_refs: Vec::new(),
        event_refs: Vec::new(),
        job_refs: Vec::new(),
        api_calls: Vec::new(),
    })
}

/// Validates Rust syntax using `syn::parse_file`.
pub fn validate_rust_syntax(rel_path: &str, source: &str) -> Result<(), FacetError> {
    syn::parse_file(source).map_err(|e| FacetError::ParseError {
        file: rel_path.to_owned(),
        reason: e.to_string(),
    })?;
    Ok(())
}

struct LineByteMapper<'a> {
    source: &'a str,
    line_starts: Vec<usize>,
}

impl<'a> LineByteMapper<'a> {
    fn new(source: &'a str) -> Self {
        let mut line_starts = vec![0usize];
        for (idx, b) in source.bytes().enumerate() {
            if b == b'\n' {
                line_starts.push(idx + 1);
            }
        }
        Self {
            source,
            line_starts,
        }
    }

    fn lc_to_byte(&self, lc: LineColumn) -> Option<usize> {
        let line_idx = lc.line.checked_sub(1)?;
        let line_start = *self.line_starts.get(line_idx)?;
        let line_end = self
            .line_starts
            .get(line_idx + 1)
            .copied()
            .unwrap_or(self.source.len());
        let line_str = &self.source[line_start..line_end];
        let mut offset = line_start;
        for (col_idx, ch) in line_str.chars().enumerate() {
            if col_idx == lc.column {
                return Some(offset);
            }
            offset += ch.len_utf8();
        }
        Some(offset.min(self.source.len()))
    }

    fn span_range(&self, span: proc_macro2::Span) -> Option<std::ops::Range<usize>> {
        let start = self.lc_to_byte(span.start())?;
        let end = self.lc_to_byte(span.end())?;
        if start <= end && end <= self.source.len() {
            Some(start..end)
        } else {
            None
        }
    }
}

fn collect_use_tree_names(tree: &UseTree, out: &mut Vec<String>) {
    match tree {
        UseTree::Path(p) => collect_use_tree_names(&p.tree, out),
        UseTree::Name(n) => out.push(n.ident.to_string()),
        UseTree::Rename(r) => out.push(r.rename.to_string()),
        UseTree::Group(g) => {
            for item in &g.items {
                collect_use_tree_names(item, out);
            }
        }
        UseTree::Glob(_) => {}
    }
}

fn extract_impl_type_name(ty: &syn::Type) -> String {
    if let syn::Type::Path(tp) = ty {
        if let Some(seg) = tp.path.segments.last() {
            return seg.ident.to_string();
        }
    }
    "Impl".to_owned()
}

fn extract_rust_sig_stub(body: &str) -> String {
    if let Some(open) = body.find('{') {
        format!("{};", body[..open].trim_end())
    } else {
        body.lines().next().unwrap_or(body).trim().to_owned()
    }
}

fn collect_rust_routes(
    from: &AnchorUri,
    body: &str,
    attrs: &[syn::Attribute],
    routes: &mut Vec<RouteRegistration>,
) {
    // Actix / Rocket attribute routes: `#[get("/v1/items")]`
    for attr in attrs {
        if let Some(ident) = attr.path().get_ident() {
            let upper = ident.to_string().to_ascii_uppercase();
            if matches!(upper.as_str(), "GET" | "POST" | "PUT" | "PATCH" | "DELETE") {
                if let Ok(lit) = attr.parse_args::<syn::LitStr>() {
                    let path = lit.value();
                    if path.starts_with('/') {
                        routes.push(RouteRegistration {
                            method: upper,
                            path,
                            handler_anchor: from.clone(),
                        });
                    }
                }
            }
        }
    }

    // Axum `.route("/api/state", get(handler))`
    let mut offset = 0usize;
    while let Some(pos) = body[offset..].find(".route(") {
        let start = offset + pos + ".route(".len();
        let after = body[start..].trim_start();
        if let Some(rest) = after.strip_prefix('"') {
            if let Some(end_q) = rest.find('"') {
                let path = &rest[..end_q];
                if path.starts_with('/') {
                    let after_path = &rest[end_q + 1..];
                    let method = if after_path.contains("post(") {
                        "POST"
                    } else if after_path.contains("delete(") {
                        "DELETE"
                    } else if after_path.contains("put(") {
                        "PUT"
                    } else if after_path.contains("patch(") {
                        "PATCH"
                    } else {
                        "GET"
                    };
                    routes.push(RouteRegistration {
                        method: method.to_owned(),
                        path: path.to_owned(),
                        handler_anchor: from.clone(),
                    });
                }
            }
        }
        offset = start;
    }
}

fn extract_rust_idents(body: &str) -> Vec<String> {
    let mut set = BTreeSet::new();
    let mut cur = String::new();
    for ch in body.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            cur.push(ch);
        } else {
            if cur.len() >= 2
                && cur
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && !is_rust_keyword(&cur)
            {
                set.insert(std::mem::take(&mut cur));
            } else {
                cur.clear();
            }
        }
    }
    if cur.len() >= 2 && !is_rust_keyword(&cur) {
        set.insert(cur);
    }
    set.into_iter().collect()
}

/// Every qualified call in a function body: `value.method(..)` calls, and calls written with
/// a path (`Type::new(..)`, `module::run(..)`, `Self::helper(..)`).
fn extract_rust_calls(body: &str, self_ty: Option<&str>) -> Vec<MemberCallRef> {
    let mut calls: BTreeSet<MemberCallRef> = extract_rust_member_calls(body).into_iter().collect();
    collect_rust_path_calls(&blank_rust_comments_and_literals(body), self_ty, &mut calls);
    calls.into_iter().collect()
}

/// Returns `body` with comments and string/char literals replaced by spaces, byte for byte,
/// so a scan of the result sees only code.
fn blank_rust_comments_and_literals(body: &str) -> String {
    let bytes = body.as_bytes();
    let mut out = bytes.to_vec();
    let blank = |out: &mut [u8], from: usize, to: usize| {
        for b in &mut out[from..to.min(bytes.len())] {
            if *b != b'\n' {
                *b = b' ';
            }
        }
    };
    let mut i = 0usize;
    while i < bytes.len() {
        let rest = &bytes[i..];
        let end = if rest.starts_with(b"//") {
            rest.iter()
                .position(|&b| b == b'\n')
                .map_or(bytes.len(), |p| i + p)
        } else if rest.starts_with(b"/*") {
            let mut depth = 0usize;
            let mut j = i;
            loop {
                if bytes[j..].starts_with(b"/*") {
                    depth += 1;
                    j += 2;
                } else if bytes[j..].starts_with(b"*/") {
                    depth -= 1;
                    j += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    j += 1;
                }
                if j >= bytes.len() {
                    break;
                }
            }
            j.min(bytes.len())
        } else if rest[0] == b'"' {
            let mut j = i + 1;
            while j < bytes.len() && bytes[j] != b'"' {
                j += if bytes[j] == b'\\' { 2 } else { 1 };
            }
            (j + 1).min(bytes.len())
        } else if rest[0] == b'r' && raw_string_hashes(rest).is_some() {
            let hashes = raw_string_hashes(rest).unwrap_or(0);
            let open = i + 1 + hashes + 1;
            let mut close = vec![b'"'];
            close.resize(1 + hashes, b'#');
            bytes[open.min(bytes.len())..]
                .windows(close.len())
                .position(|w| w == close.as_slice())
                .map_or(bytes.len(), |p| open + p + close.len())
        } else if rest[0] == b'\'' {
            // A char literal closes within a few bytes; a lifetime (`'a`) never closes.
            match char_literal_len(rest) {
                Some(len) => i + len,
                None => {
                    i += 1;
                    continue;
                }
            }
        } else {
            i += 1;
            continue;
        };
        blank(&mut out, i, end);
        i = end;
    }
    // Only ASCII bytes were overwritten, and whole literals at a time, so this stays UTF-8.
    String::from_utf8(out).unwrap_or_else(|_| body.to_owned())
}

/// For text starting at `r`, the number of `#` in a raw string opener (`r"`, `r#"`, ...).
fn raw_string_hashes(text: &[u8]) -> Option<usize> {
    let hashes = text[1..].iter().take_while(|&&b| b == b'#').count();
    (text.get(1 + hashes) == Some(&b'"')).then_some(hashes)
}

/// For text starting at `'`, the byte length of a char literal (`'x'`, `'\n'`, `'\u{1F600}'`).
fn char_literal_len(text: &[u8]) -> Option<usize> {
    if text.get(1) == Some(&b'\\') {
        return text[2..]
            .iter()
            .take(12)
            .position(|&b| b == b'\'')
            .map(|p| p + 3);
    }
    // One character, up to four UTF-8 bytes, then the closing quote.
    (2..=5)
        .find(|&len| text.get(len) == Some(&b'\'') && text[1] != b'\'')
        .map(|len| len + 1)
}

/// Collects calls written with a path: `Type::new(..)`, `module::run(..)`,
/// `a::b::run::<T>(..)`. The receiver hint is the last path segment before the name with its
/// `::` kept (`Type::`), which tells the linker the qualifier names a type or module exactly,
/// unlike the variable in `value.method(..)`. `Self::` becomes the enclosing type.
fn collect_rust_path_calls(code: &str, self_ty: Option<&str>, out: &mut BTreeSet<MemberCallRef>) {
    let bytes = code.as_bytes();
    let is_ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let skip_ws = |mut at: usize| {
        while at < bytes.len() && bytes[at].is_ascii_whitespace() {
            at += 1;
        }
        at
    };
    let mut i = 0usize;
    while i + 1 < bytes.len() {
        if !(bytes[i] == b':' && bytes[i + 1] == b':') {
            i += 1;
            continue;
        }
        let sep = i;
        i += 2;

        let name_start = skip_ws(sep + 2);
        let mut name_end = name_start;
        while name_end < bytes.len() && is_ident(bytes[name_end]) {
            name_end += 1;
        }
        let name = &code[name_start..name_end];
        // Functions are snake_case; `Type::Variant(..)` builds a value and is not a call.
        if !name
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b == b'_')
        {
            continue;
        }

        // The name is called directly, or after a turbofish: `name::<T>(..)`.
        let mut after = skip_ws(name_end);
        if code[after..].starts_with("::<") {
            let mut depth = 0usize;
            let mut j = after + 2;
            while j < bytes.len() {
                match bytes[j] {
                    b'<' => depth += 1,
                    b'>' => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    _ => {}
                }
                j += 1;
            }
            after = skip_ws(j + 1);
        }
        if bytes.get(after) != Some(&b'(') {
            continue;
        }

        let mut q_end = sep;
        while q_end > 0 && bytes[q_end - 1].is_ascii_whitespace() {
            q_end -= 1;
        }
        let mut q_start = q_end;
        while q_start > 0 && is_ident(bytes[q_start - 1]) {
            q_start -= 1;
        }
        let qualifier = match &code[q_start..q_end] {
            "" => continue,
            "Self" => match self_ty {
                Some(ty) => ty,
                None => continue,
            },
            other => other,
        };
        out.insert(MemberCallRef {
            receiver_hint: Some(format!("{qualifier}::")),
            method: name.to_owned(),
        });
    }
}

fn extract_rust_member_calls(body: &str) -> Vec<MemberCallRef> {
    let bytes = body.as_bytes();
    let mut out = BTreeSet::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'.' {
            let mut m_start = i + 1;
            while m_start < bytes.len() && bytes[m_start].is_ascii_whitespace() {
                m_start += 1;
            }
            let mut m_end = m_start;
            while m_end < bytes.len()
                && (bytes[m_end].is_ascii_alphanumeric() || bytes[m_end] == b'_')
            {
                m_end += 1;
            }
            if m_end > m_start {
                let mut after = m_end;
                while after < bytes.len() && bytes[after].is_ascii_whitespace() {
                    after += 1;
                }
                if after < bytes.len() && bytes[after] == b'(' {
                    let method = &body[m_start..m_end];
                    if method.len() >= 3 && !is_rust_stdlib_method(method) {
                        let mut r_end = i;
                        while r_end > 0 && bytes[r_end - 1].is_ascii_whitespace() {
                            r_end -= 1;
                        }
                        let mut r_start = r_end;
                        while r_start > 0
                            && (bytes[r_start - 1].is_ascii_alphanumeric()
                                || bytes[r_start - 1] == b'_')
                        {
                            r_start -= 1;
                        }
                        let receiver_hint = if r_start < r_end {
                            let recv = &body[r_start..r_end];
                            if matches!(recv, "self" | "Self") {
                                None
                            } else {
                                Some(recv.to_owned())
                            }
                        } else {
                            None
                        };
                        out.insert(MemberCallRef {
                            receiver_hint,
                            method: method.to_owned(),
                        });
                    }
                }
            }
        }
        i += 1;
    }
    out.into_iter().collect()
}

fn is_rust_keyword(s: &str) -> bool {
    matches!(
        s,
        "fn" | "pub"
            | "let"
            | "mut"
            | "struct"
            | "enum"
            | "impl"
            | "trait"
            | "type"
            | "const"
            | "static"
            | "use"
            | "mod"
            | "match"
            | "if"
            | "else"
            | "for"
            | "while"
            | "loop"
            | "return"
            | "async"
            | "await"
            | "self"
            | "Self"
            | "true"
            | "false"
            | "Some"
            | "None"
            | "Ok"
            | "Err"
            | "Option"
            | "Result"
            | "String"
            | "Vec"
            | "str"
            | "usize"
            | "u64"
            | "u32"
            | "i32"
            | "bool"
    )
}

fn is_rust_stdlib_method(s: &str) -> bool {
    matches!(
        s,
        "clone"
            | "to_owned"
            | "to_string"
            | "as_str"
            | "iter"
            | "into_iter"
            | "map"
            | "filter"
            | "collect"
            | "push"
            | "pop"
            | "len"
            | "is_empty"
            | "unwrap"
            | "unwrap_or"
            | "unwrap_or_else"
            | "expect"
            | "ok"
            | "map_err"
            | "and_then"
            | "or_else"
            | "insert"
            | "get"
            | "get_mut"
            | "contains"
            | "contains_key"
            | "starts_with"
            | "ends_with"
            | "trim"
            | "split"
            | "join"
            | "format"
    )
}

#[cfg(test)]
mod tests {
    use super::parse_rust_file;
    use crate::SymbolKind;

    #[test]
    fn parses_rust_enums_impl_methods_tests_and_axum_routes() {
        let src = r#"
use crate::db::InvoiceRepo;

pub enum OrderState {
    Draft,
    Paid,
    Refunded,
}

pub struct BillingService {
    repo: InvoiceRepo,
}

impl BillingService {
    pub fn charge(&self, id: &str) -> OrderState {
        self.repo.record_charge(id);
        OrderState::Paid
    }
}

pub fn build_router() {
    let _ = Router::new().route("/api/orders", post(create_order));
}

#[test]
fn verifies_charge_flow() {
    assert_eq!(1 + 1, 2);
}
"#;
        let parsed = parse_rust_file("src/billing.rs", src).expect("parse rust");
        let en = parsed
            .symbols
            .iter()
            .find(|s| s.name == "OrderState")
            .expect("enum");
        assert_eq!(en.kind, SymbolKind::Enum);
        assert_eq!(en.enum_members, vec!["Draft", "Paid", "Refunded"]);

        let method = parsed
            .symbols
            .iter()
            .find(|s| s.anchor.selector() == "BillingService.charge")
            .expect("impl method");
        assert_eq!(method.kind, SymbolKind::Method);
        assert!(method
            .member_calls
            .iter()
            .any(|mc| mc.receiver_hint.as_deref() == Some("repo") && mc.method == "record_charge"));

        assert!(parsed
            .symbols
            .iter()
            .any(|s| s.name == "verifies_charge_flow" && s.kind == SymbolKind::TestCase));
        assert!(parsed
            .routes
            .iter()
            .any(|r| r.method == "POST" && r.path == "/api/orders"));
    }

    const WITH_INLINE_MODULE: &str = r#"pub fn double(n: i32) -> i32 {
    n * 2
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> i32 {
        2
    }

    /// Doubling two gives four.
    #[test]
    fn doubles() {
        assert_eq!(double(fixture()), 4);
    }

    struct Probe;

    impl Probe {
        fn value(&self) -> i32 {
            1
        }
    }
}
"#;

    #[test]
    fn items_of_an_inline_module_are_indexed_under_the_modules_name() {
        let parsed = parse_rust_file("src/lib.rs", WITH_INLINE_MODULE).expect("parse rust");

        let kinds: Vec<(&str, SymbolKind)> = parsed
            .symbols
            .iter()
            .map(|s| (s.anchor.selector(), s.kind))
            .collect();
        assert_eq!(
            kinds,
            [
                ("double", SymbolKind::Function),
                ("tests.fixture", SymbolKind::Function),
                ("tests.doubles", SymbolKind::TestCase),
                ("tests.Probe", SymbolKind::Interface),
                ("tests.Probe.value", SymbolKind::Method),
            ]
        );
    }

    #[test]
    fn a_test_in_an_inline_module_keeps_its_plain_name_and_its_whole_text() {
        let parsed = parse_rust_file("src/lib.rs", WITH_INLINE_MODULE).expect("parse rust");

        let test = parsed
            .symbols
            .iter()
            .find(|s| s.anchor.selector() == "tests.doubles")
            .expect("the test inside `mod tests`");
        assert_eq!(test.name, "doubles");
        let text = WITH_INLINE_MODULE[test.byte_span.clone()].trim_start();
        assert!(text.starts_with("/// Doubling two gives four."), "{text}");
        assert!(text.contains("#[test]"), "{text}");
        assert!(
            text.ends_with("assert_eq!(double(fixture()), 4);\n    }"),
            "{text}"
        );
        assert!(test.references.iter().any(|r| r == "double"));
    }

    #[test]
    fn an_import_inside_an_inline_module_is_recorded() {
        let source = "mod tests {\n    use crate::billing::charge;\n\n    #[test]\n    fn charges() {\n        charge();\n    }\n}\n";

        let parsed = parse_rust_file("src/lib.rs", source).expect("parse rust");

        assert!(parsed
            .imports
            .iter()
            .any(|import| import.specifiers.iter().any(|name| name == "charge")));
    }
}
