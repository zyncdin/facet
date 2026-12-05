use facet_core::{AnchorScheme, AnchorUri, FacetError};
use std::collections::BTreeSet;
use tree_sitter::Node;

use crate::{ApiCallRef, ImportRecord, MemberCallRef, RouteRegistration, SqlTableRef};

/// Extracts `ImportRecord`s from a language-specific Tree-sitter import AST node.
pub(crate) fn extract_import_records(
    scheme: AnchorScheme,
    node: Node<'_>,
    source: &str,
    out: &mut Vec<ImportRecord>,
) {
    let span = node.start_byte()..node.end_byte();
    let text = node_text(node, source).trim();
    match scheme {
        AnchorScheme::Py => {
            if node.kind() == "import_from_statement" {
                let module = node
                    .child_by_field_name("module_name")
                    .map(|n| node_text(n, source).trim().to_owned())
                    .unwrap_or_default();
                let mut specs = Vec::new();
                let mut cursor = node.walk();
                for child in node.children_by_field_name("name", &mut cursor) {
                    if child.kind() == "aliased_import" {
                        if let Some(alias) = child.child_by_field_name("alias") {
                            let a = node_text(alias, source).trim();
                            if !a.is_empty() {
                                specs.push(a.to_owned());
                            }
                        } else if let Some(name) = child.child_by_field_name("name") {
                            let n = node_text(name, source).trim();
                            if !n.is_empty() {
                                specs.push(n.to_owned());
                            }
                        }
                    } else {
                        let name = node_text(child, source).trim();
                        if !name.is_empty() && name != "*" {
                            specs.push(name.to_owned());
                        }
                    }
                }
                if !module.is_empty() {
                    out.push(ImportRecord {
                        source: module,
                        specifiers: specs,
                        is_type_only: false,
                        byte_span: span,
                    });
                }
            } else if node.kind() == "import_statement" {
                let mut specs = Vec::new();
                let mut cursor = node.walk();
                for child in node.children_by_field_name("name", &mut cursor) {
                    if child.kind() == "aliased_import" {
                        if let Some(alias) = child.child_by_field_name("alias") {
                            specs.push(node_text(alias, source).trim().to_owned());
                        } else if let Some(name) = child.child_by_field_name("name") {
                            specs.push(node_text(name, source).trim().to_owned());
                        }
                    } else {
                        let n = node_text(child, source).trim();
                        if !n.is_empty() {
                            specs.push(n.to_owned());
                        }
                    }
                }
                let src = text
                    .strip_prefix("import ")
                    .unwrap_or(text)
                    .trim()
                    .to_owned();
                if !src.is_empty() {
                    out.push(ImportRecord {
                        source: src,
                        specifiers: specs,
                        is_type_only: false,
                        byte_span: span,
                    });
                }
            }
        }
        AnchorScheme::Go => {
            collect_nodes_of_kind(node, "import_spec", &mut |spec_node| {
                if let Some(path_node) = spec_node.child_by_field_name("path") {
                    let clean = unquote(node_text(path_node, source).trim());
                    if !clean.is_empty() {
                        out.push(ImportRecord {
                            source: clean,
                            specifiers: Vec::new(),
                            is_type_only: false,
                            byte_span: spec_node.start_byte()..spec_node.end_byte(),
                        });
                    }
                }
            });
        }
        AnchorScheme::Java => {
            let clean = text
                .strip_prefix("import")
                .unwrap_or(text)
                .trim()
                .strip_prefix("static ")
                .unwrap_or_else(|| text.strip_prefix("import").unwrap_or(text).trim())
                .trim_end_matches(';')
                .trim();
            if !clean.is_empty() {
                let last = clean.rsplit('.').next().unwrap_or(clean);
                let specs = if last == "*" {
                    Vec::new()
                } else {
                    vec![last.to_owned()]
                };
                out.push(ImportRecord {
                    source: clean.to_owned(),
                    specifiers: specs,
                    is_type_only: false,
                    byte_span: span,
                });
            }
        }
        AnchorScheme::Csharp => {
            let clean = text
                .strip_prefix("global ")
                .unwrap_or(text)
                .trim()
                .strip_prefix("using ")
                .unwrap_or(text)
                .trim()
                .strip_prefix("static ")
                .unwrap_or_else(|| {
                    text.strip_prefix("global ")
                        .unwrap_or(text)
                        .trim()
                        .strip_prefix("using ")
                        .unwrap_or(text)
                        .trim()
                })
                .trim_end_matches(';')
                .trim();
            if !clean.is_empty() && !clean.starts_with('(') {
                out.push(ImportRecord {
                    source: clean.to_owned(),
                    specifiers: Vec::new(),
                    is_type_only: false,
                    byte_span: span,
                });
            }
        }
        AnchorScheme::C | AnchorScheme::Cpp => {
            if let Some(path_node) = node.child_by_field_name("path") {
                let clean = node_text(path_node, source)
                    .trim()
                    .trim_matches(['"', '<', '>'])
                    .to_owned();
                if !clean.is_empty() {
                    out.push(ImportRecord {
                        source: clean,
                        specifiers: Vec::new(),
                        is_type_only: false,
                        byte_span: span,
                    });
                }
            }
        }
        AnchorScheme::Php => {
            let mut found = false;
            collect_nodes_of_kind(node, "namespace_use_clause", &mut |clause| {
                let raw = node_text(clause, source).trim();
                let (path_part, alias_part) = raw
                    .split_once(" as ")
                    .map_or((raw, None), |(p, a)| (p.trim(), Some(a.trim())));
                let spec = alias_part
                    .or_else(|| path_part.rsplit('\\').next())
                    .unwrap_or(path_part)
                    .trim();
                if !path_part.is_empty() {
                    found = true;
                    out.push(ImportRecord {
                        source: path_part.replace('\\', "/"),
                        specifiers: if spec.is_empty() {
                            Vec::new()
                        } else {
                            vec![spec.to_owned()]
                        },
                        is_type_only: false,
                        byte_span: clause.start_byte()..clause.end_byte(),
                    });
                }
            });
            if !found {
                let clean = text
                    .strip_prefix("use ")
                    .unwrap_or(text)
                    .trim_end_matches(';')
                    .trim();
                if !clean.is_empty() {
                    let spec = clean.rsplit('\\').next().unwrap_or(clean).trim();
                    out.push(ImportRecord {
                        source: clean.replace('\\', "/"),
                        specifiers: vec![spec.to_owned()],
                        is_type_only: false,
                        byte_span: span,
                    });
                }
            }
        }
        AnchorScheme::Kotlin => {
            let clean = text
                .strip_prefix("import ")
                .unwrap_or(text)
                .trim_end_matches(';')
                .trim();
            if !clean.is_empty() {
                let (path_part, alias) = clean
                    .split_once(" as ")
                    .map_or((clean, None), |(p, a)| (p.trim(), Some(a.trim())));
                let last = alias.or_else(|| path_part.rsplit('.').next()).unwrap_or("");
                let specs = if last.is_empty() || last == "*" {
                    Vec::new()
                } else {
                    vec![last.to_owned()]
                };
                out.push(ImportRecord {
                    source: path_part.to_owned(),
                    specifiers: specs,
                    is_type_only: false,
                    byte_span: span,
                });
            }
        }
        AnchorScheme::Swift => {
            let clean = text.strip_prefix("import ").unwrap_or(text).trim();
            if !clean.is_empty() {
                let last = clean.rsplit('.').next().unwrap_or(clean);
                out.push(ImportRecord {
                    source: clean.to_owned(),
                    specifiers: vec![last.to_owned()],
                    is_type_only: false,
                    byte_span: span,
                });
            }
        }
        AnchorScheme::Css => {
            if let Some(q) = extract_first_quoted(text) {
                if !q.is_empty() {
                    out.push(ImportRecord {
                        source: q,
                        specifiers: Vec::new(),
                        is_type_only: false,
                        byte_span: span,
                    });
                }
            }
        }
        _ => {}
    }
}

/// Extracts outgoing identifier references strictly from AST identifier/type nodes
/// (automatically ignoring comments and string literals).
pub(crate) fn extract_ast_identifiers(
    node: Node<'_>,
    source: &str,
    ident_kinds: &[&str],
    stop_idents: &[&str],
    self_name: &str,
) -> Vec<String> {
    let mut set = BTreeSet::new();
    let mut cursor = node.walk();
    let mut visited_children = false;

    loop {
        let cur = cursor.node();
        if !visited_children {
            let kind = cur.kind();
            if ident_kinds.contains(&kind) {
                let raw = node_text(cur, source).trim();
                let clean = raw.trim_start_matches('$');
                if clean.len() >= 2
                    && clean != self_name
                    && !stop_idents.contains(&clean)
                    && clean
                        .bytes()
                        .next()
                        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
                {
                    set.insert(clean.to_owned());
                }
            }
            if cursor.goto_first_child() {
                continue;
            }
        }
        if cursor.goto_next_sibling() {
            visited_children = false;
        } else if cursor.goto_parent() {
            visited_children = true;
            if cursor.node() == node {
                break;
            }
        } else {
            break;
        }
    }

    set.into_iter().collect()
}

/// Extracts outgoing `receiver.method(...)` member calls strictly from Tree-sitter AST call nodes.
pub(crate) fn extract_ast_member_calls(
    node: Node<'_>,
    source: &str,
    scheme: AnchorScheme,
) -> Vec<MemberCallRef> {
    let mut out = BTreeSet::new();
    walk_subtree(node, &mut |cur| match scheme {
        AnchorScheme::Py => {
            if cur.kind() == "call" {
                if let Some(func) = cur.child_by_field_name("function") {
                    if func.kind() == "attribute" {
                        if let Some(attr) = func.child_by_field_name("attribute") {
                            let method = node_text(attr, source).trim();
                            if method.len() >= 3
                                && !matches!(
                                    method,
                                    "append"
                                        | "extend"
                                        | "strip"
                                        | "split"
                                        | "join"
                                        | "get"
                                        | "items"
                                        | "keys"
                                        | "values"
                                        | "format"
                                )
                            {
                                let recv = func
                                    .child_by_field_name("object")
                                    .and_then(|o| rightmost_ident(o, source))
                                    .filter(|r| !matches!(r.as_str(), "self" | "cls"));
                                out.insert(MemberCallRef {
                                    receiver_hint: recv,
                                    method: method.to_owned(),
                                });
                            }
                        }
                    }
                }
            }
        }
        AnchorScheme::Go => {
            if cur.kind() == "call_expression" {
                if let Some(func) = cur.child_by_field_name("function") {
                    if func.kind() == "selector_expression" {
                        if let Some(field) = func.child_by_field_name("field") {
                            let method = node_text(field, source).trim();
                            if method.len() >= 3 {
                                let recv = func
                                    .child_by_field_name("operand")
                                    .and_then(|o| rightmost_ident(o, source));
                                out.insert(MemberCallRef {
                                    receiver_hint: recv,
                                    method: method.to_owned(),
                                });
                            }
                        }
                    }
                }
            }
        }
        AnchorScheme::Java => {
            if cur.kind() == "method_invocation" {
                if let (Some(obj), Some(name)) = (
                    cur.child_by_field_name("object"),
                    cur.child_by_field_name("name"),
                ) {
                    let method = node_text(name, source).trim();
                    if method.len() >= 3 {
                        let recv = rightmost_ident(obj, source)
                            .filter(|r| !matches!(r.as_str(), "this" | "super"));
                        out.insert(MemberCallRef {
                            receiver_hint: recv,
                            method: method.to_owned(),
                        });
                    }
                }
            }
        }
        AnchorScheme::Csharp => {
            if cur.kind() == "invocation_expression" {
                if let Some(func) = cur.child_by_field_name("function") {
                    if func.kind() == "member_access_expression" {
                        if let Some(name) = func.child_by_field_name("name") {
                            let method = node_text(name, source).trim();
                            if method.len() >= 3 {
                                let recv = func
                                    .child_by_field_name("expression")
                                    .and_then(|o| rightmost_ident(o, source))
                                    .filter(|r| !matches!(r.as_str(), "this" | "base"));
                                out.insert(MemberCallRef {
                                    receiver_hint: recv,
                                    method: method.to_owned(),
                                });
                            }
                        }
                    }
                }
            }
        }
        AnchorScheme::C | AnchorScheme::Cpp => {
            if cur.kind() == "call_expression" {
                if let Some(func) = cur.child_by_field_name("function") {
                    if func.kind() == "field_expression" {
                        if let Some(field) = func.child_by_field_name("field") {
                            let method = node_text(field, source).trim();
                            if method.len() >= 3 {
                                let recv = func
                                    .child_by_field_name("argument")
                                    .and_then(|o| rightmost_ident(o, source))
                                    .filter(|r| r != "this");
                                out.insert(MemberCallRef {
                                    receiver_hint: recv,
                                    method: method.to_owned(),
                                });
                            }
                        }
                    }
                }
            }
        }
        AnchorScheme::Ruby => {
            if cur.kind() == "call" {
                if let (Some(recv_node), Some(method_node)) = (
                    cur.child_by_field_name("receiver"),
                    cur.child_by_field_name("method"),
                ) {
                    let method = node_text(method_node, source).trim();
                    if method.len() >= 3 {
                        let recv = rightmost_ident(recv_node, source).filter(|r| r != "self");
                        out.insert(MemberCallRef {
                            receiver_hint: recv,
                            method: method.to_owned(),
                        });
                    }
                }
            }
        }
        AnchorScheme::Php => {
            if matches!(
                cur.kind(),
                "member_call_expression" | "nullsafe_member_call_expression"
            ) {
                if let Some(name) = cur.child_by_field_name("name") {
                    let method = node_text(name, source).trim();
                    if method.len() >= 3 {
                        let recv = cur
                            .child_by_field_name("object")
                            .and_then(|o| rightmost_ident(o, source))
                            .map(|r| r.trim_start_matches('$').to_owned())
                            .filter(|r| !r.is_empty() && r != "this");
                        out.insert(MemberCallRef {
                            receiver_hint: recv,
                            method: method.to_owned(),
                        });
                    }
                }
            } else if cur.kind() == "scoped_call_expression" {
                if let Some(name) = cur.child_by_field_name("name") {
                    let method = node_text(name, source).trim();
                    if method.len() >= 3 {
                        let recv = cur
                            .child_by_field_name("scope")
                            .and_then(|o| rightmost_ident(o, source))
                            .filter(|r| !matches!(r.as_str(), "self" | "static" | "parent"));
                        out.insert(MemberCallRef {
                            receiver_hint: recv,
                            method: method.to_owned(),
                        });
                    }
                }
            }
        }
        AnchorScheme::Kotlin | AnchorScheme::Swift if cur.kind() == "call_expression" => {
            if let Some(first) = cur.named_child(0) {
                if first.kind() == "navigation_expression" {
                    let (recv, method) = extract_navigation_pair(first, source);
                    if let Some(m) = method {
                        if m.len() >= 3 {
                            let clean_recv =
                                recv.filter(|r| !matches!(r.as_str(), "this" | "self" | "super"));
                            out.insert(MemberCallRef {
                                receiver_hint: clean_recv,
                                method: m,
                            });
                        }
                    }
                }
            }
        }
        _ => {}
    });

    out.into_iter().collect()
}

/// Extracts Python FastAPI/Flask decorator routes (`@router.delete("/account/tax-ids/{tax_id}")`).
pub(crate) fn collect_python_decorator_routes(
    anchor: &AnchorUri,
    decorators: &[String],
    routes: &mut Vec<RouteRegistration>,
) {
    for dec in decorators {
        for (pat, method) in [
            (".get(", "GET"),
            (".post(", "POST"),
            (".put(", "PUT"),
            (".patch(", "PATCH"),
            (".delete(", "DELETE"),
            (".route(", "GET"),
        ] {
            if let Some(idx) = dec.find(pat) {
                let after = dec[idx + pat.len()..].trim_start();
                if let Some(path) = extract_leading_quoted(after) {
                    if path.starts_with('/') {
                        routes.push(RouteRegistration {
                            method: method.to_owned(),
                            path,
                            handler_anchor: anchor.clone(),
                        });
                    }
                }
            }
        }
    }
}

/// Extracts Python SQLAlchemy `__tablename__` and SQL string literal table references.
pub(crate) fn collect_python_table_refs(
    node: Node<'_>,
    source: &str,
    anchor: &AnchorUri,
    table_refs: &mut Vec<SqlTableRef>,
) {
    let mut seen = BTreeSet::new();
    walk_subtree(node, &mut |cur| {
        if cur.kind() == "assignment" {
            if let (Some(lhs), Some(rhs)) = (
                cur.child_by_field_name("left"),
                cur.child_by_field_name("right"),
            ) {
                if node_text(lhs, source).trim() == "__tablename__" {
                    if let Some(tbl) = extract_first_quoted(node_text(rhs, source)) {
                        if seen.insert(tbl.clone()) {
                            table_refs.push(SqlTableRef {
                                from_anchor: anchor.clone(),
                                table_name: tbl,
                            });
                        }
                    }
                }
            }
        } else if cur.kind() == "string" {
            let text = node_text(cur, source);
            for tbl in scan_sql_table_names(text, false) {
                if seen.insert(tbl.clone()) {
                    table_refs.push(SqlTableRef {
                        from_anchor: anchor.clone(),
                        table_name: tbl,
                    });
                }
            }
        }
    });
}

/// Extracts Python `Enum` / `StrEnum` / `IntEnum` member names from a class body AST.
pub(crate) fn extract_python_enum_members(class_node: Node<'_>, source: &str) -> Vec<String> {
    let mut members = Vec::new();
    let Some(body) = class_node.child_by_field_name("body") else {
        return members;
    };
    let mut cursor = body.walk();
    for stmt in body.named_children(&mut cursor) {
        let assign = if stmt.kind() == "expression_statement" {
            stmt.named_child(0)
        } else {
            Some(stmt)
        };
        if let Some(a) = assign {
            if a.kind() == "assignment" {
                if let Some(lhs) = a.child_by_field_name("left") {
                    if lhs.kind() == "identifier" {
                        let name = node_text(lhs, source).trim();
                        if !name.is_empty() && !name.starts_with('_') {
                            members.push(name.to_owned());
                        }
                    }
                }
            }
        }
    }
    members
}

/// Returns true if a Python `class_definition` inherits from `Enum` / `IntEnum` / `StrEnum`.
pub(crate) fn is_python_enum_class(class_node: Node<'_>, source: &str) -> bool {
    let Some(supers) = class_node.child_by_field_name("superclasses") else {
        return false;
    };
    let text = node_text(supers, source);
    text.contains("Enum") || text.contains("IntFlag") || text.contains("Flag")
}

/// Extracts Go `const ( ... iota ... )` enum type name and member names from a `const_declaration`.
pub(crate) fn extract_go_iota_enum(
    const_node: Node<'_>,
    source: &str,
) -> Option<(String, Vec<String>)> {
    if !node_text(const_node, source).contains("iota") {
        return None;
    }
    let mut enum_type: Option<String> = None;
    let mut members = Vec::new();
    collect_nodes_of_kind(const_node, "const_spec", &mut |spec| {
        if enum_type.is_none() {
            if let Some(ty) = spec.child_by_field_name("type") {
                let t = node_text(ty, source).trim();
                if !t.is_empty() {
                    enum_type = Some(t.to_owned());
                }
            }
        }
        let mut cursor = spec.walk();
        for name_node in spec.children_by_field_name("name", &mut cursor) {
            let name = node_text(name_node, source).trim();
            if !name.is_empty() && name != "_" {
                members.push(name.to_owned());
            }
        }
    });
    if members.is_empty() {
        return None;
    }
    let label = enum_type.unwrap_or_else(|| format!("{}Enum", members[0]));
    Some((label, members))
}

/// Extracts receiver type name from a Go `method_declaration` (e.g. `func (s *BillingService) ...` -> `BillingService`).
pub(crate) fn extract_go_receiver_type(method_node: Node<'_>, source: &str) -> Option<String> {
    let recv_list = method_node.child_by_field_name("receiver")?;
    let mut found = None;
    walk_subtree(recv_list, &mut |cur| {
        if found.is_none() && cur.kind() == "type_identifier" {
            let t = node_text(cur, source).trim();
            if !t.is_empty() {
                found = Some(t.to_owned());
            }
        }
    });
    found
}

/// Whether a Go call argument can be a route handler: a function, a method value, an inline
/// `func`, or a call that returns one. A literal, `nil` or `&value` never is, which is what
/// tells `r.Get("/x", handler)` apart from a client's `client.Get("/x")` or
/// `client.Post("/x", "application/json", body)`.
fn is_go_handler_arg(arg: Node<'_>, source: &str) -> bool {
    !matches!(
        arg.kind(),
        "interpreted_string_literal"
            | "raw_string_literal"
            | "int_literal"
            | "float_literal"
            | "rune_literal"
            | "composite_literal"
            | "unary_expression"
            | "nil"
            | "true"
            | "false"
    ) && !matches!(node_text(arg, source).trim(), "nil" | "true" | "false")
}

/// Extracts Go Gin/Echo/Fiber/Chi/net/http routes from a function/method AST node.
pub(crate) fn collect_go_routes(
    node: Node<'_>,
    rel_path: &str,
    source: &str,
    fallback_anchor: &AnchorUri,
    routes: &mut Vec<RouteRegistration>,
) {
    walk_subtree(node, &mut |cur| {
        if cur.kind() != "call_expression" {
            return;
        }
        let Some(func) = cur.child_by_field_name("function") else {
            return;
        };
        let call_name = if func.kind() == "selector_expression" {
            func.child_by_field_name("field")
                .map(|f| node_text(f, source).trim())
        } else if func.kind() == "identifier" {
            Some(node_text(func, source).trim())
        } else {
            None
        };
        let method = match call_name {
            Some("GET" | "Get") => "GET",
            Some("POST" | "Post") => "POST",
            Some("PUT" | "Put") => "PUT",
            Some("PATCH" | "Patch") => "PATCH",
            Some("DELETE" | "Delete") => "DELETE",
            Some("HandleFunc") => "ANY",
            _ => return,
        };
        let Some(args) = cur.child_by_field_name("arguments") else {
            return;
        };
        let mut arg_cursor = args.walk();
        let named_args: Vec<Node<'_>> = args.named_children(&mut arg_cursor).collect();
        let Some(first_arg) = named_args.first() else {
            return;
        };
        // A registration names its handler; a call with only a path, or with data after it,
        // is an HTTP client or some other lookup.
        if !named_args
            .get(1)
            .is_some_and(|arg| is_go_handler_arg(*arg, source))
        {
            return;
        }
        let path = unquote(node_text(*first_arg, source).trim());
        if !(path.starts_with('/') || path.contains(" /")) {
            return;
        }
        let (final_method, final_path) = if method == "ANY" {
            if let Some((m, p)) = path.split_once(' ') {
                (m.to_ascii_uppercase(), p.trim().to_owned())
            } else {
                ("GET".to_owned(), path)
            }
        } else {
            (method.to_owned(), path)
        };
        // Middleware comes before the handler (`r.POST(path, auth, handler)`).
        let handler = named_args
            .last()
            .and_then(|h| rightmost_ident(*h, source))
            .and_then(|h| AnchorUri::new(AnchorScheme::Go, rel_path, h).ok())
            .unwrap_or_else(|| fallback_anchor.clone());
        routes.push(RouteRegistration {
            method: final_method,
            path: final_path,
            handler_anchor: handler,
        });
    });
}

/// Extracts GORM `.Table("...")` and raw SQL string literal table refs from a Go AST node.
pub(crate) fn collect_go_table_refs(
    node: Node<'_>,
    source: &str,
    anchor: &AnchorUri,
    table_refs: &mut Vec<SqlTableRef>,
) {
    let mut seen = BTreeSet::new();
    walk_subtree(node, &mut |cur| {
        if cur.kind() == "call_expression" {
            if let Some(func) = cur.child_by_field_name("function") {
                if func.kind() == "selector_expression"
                    && func
                        .child_by_field_name("field")
                        .is_some_and(|f| node_text(f, source).trim() == "Table")
                {
                    if let Some(args) = cur.child_by_field_name("arguments") {
                        if let Some(first) = args.named_child(0) {
                            let tbl = unquote(node_text(first, source).trim());
                            if !tbl.is_empty() && seen.insert(tbl.clone()) {
                                table_refs.push(SqlTableRef {
                                    from_anchor: anchor.clone(),
                                    table_name: tbl,
                                });
                            }
                        }
                    }
                }
            }
        } else if matches!(
            cur.kind(),
            "interpreted_string_literal" | "raw_string_literal"
        ) {
            let text = node_text(cur, source);
            for tbl in scan_sql_table_names(text, true) {
                if seen.insert(tbl.clone()) {
                    table_refs.push(SqlTableRef {
                        from_anchor: anchor.clone(),
                        table_name: tbl,
                    });
                }
            }
        }
    });
}

/// Collects annotations/attributes attached directly to a Java, C#, Kotlin, or Swift declaration node.
pub(crate) fn collect_decl_attributes(
    scheme: AnchorScheme,
    node: Node<'_>,
    source: &str,
) -> Vec<String> {
    let mut attrs = Vec::new();
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        match scheme {
            AnchorScheme::Java if child.kind() == "modifiers" => {
                let mut mc = child.walk();
                for m in child.named_children(&mut mc) {
                    if matches!(m.kind(), "annotation" | "marker_annotation") {
                        attrs.push(node_text(m, source).trim().to_owned());
                    }
                }
            }
            AnchorScheme::Csharp if child.kind() == "attribute_list" => {
                attrs.push(node_text(child, source).trim().to_owned());
            }
            AnchorScheme::Kotlin if child.kind() == "modifiers" => {
                let mut mc = child.walk();
                for m in child.named_children(&mut mc) {
                    if m.kind() == "annotation" {
                        attrs.push(node_text(m, source).trim().to_owned());
                    }
                }
            }
            AnchorScheme::Swift if child.kind() == "modifiers" => {
                let mut mc = child.walk();
                for m in child.named_children(&mut mc) {
                    if m.kind() == "attribute" {
                        attrs.push(node_text(m, source).trim().to_owned());
                    }
                }
            }
            _ => {}
        }
    }
    attrs
}

/// Extracts class-level route prefix from Spring `@RequestMapping` or ASP.NET `[Route]`.
pub(crate) fn extract_class_route_prefix(attrs: &[String]) -> Option<String> {
    for attr in attrs {
        if attr.starts_with("@RequestMapping") || attr.starts_with("[Route") {
            if let Some(p) = extract_first_quoted(attr) {
                return Some(p);
            }
        }
    }
    None
}

/// Extracts Spring / ASP.NET / Kotlin routes from method annotations and C# minimal API calls.
pub(crate) fn collect_annotation_and_minimal_routes(
    scheme: AnchorScheme,
    node: Node<'_>,
    source: &str,
    attrs: &[String],
    prefix: Option<&str>,
    anchor: &AnchorUri,
    routes: &mut Vec<RouteRegistration>,
) {
    for attr in attrs {
        let matched = if attr.starts_with("@GetMapping") || attr.starts_with("[HttpGet") {
            Some("GET")
        } else if attr.starts_with("@PostMapping") || attr.starts_with("[HttpPost") {
            Some("POST")
        } else if attr.starts_with("@PutMapping") || attr.starts_with("[HttpPut") {
            Some("PUT")
        } else if attr.starts_with("@PatchMapping") || attr.starts_with("[HttpPatch") {
            Some("PATCH")
        } else if attr.starts_with("@DeleteMapping") || attr.starts_with("[HttpDelete") {
            Some("DELETE")
        } else {
            None
        };
        if let Some(method) = matched {
            let sub = extract_first_quoted(attr).unwrap_or_default();
            let full = join_route_paths(prefix.unwrap_or(""), &sub);
            routes.push(RouteRegistration {
                method: method.to_owned(),
                path: full,
                handler_anchor: anchor.clone(),
            });
        }
    }

    if scheme == AnchorScheme::Csharp {
        walk_subtree(node, &mut |cur| {
            if cur.kind() != "invocation_expression" {
                return;
            }
            let Some(func) = cur.child_by_field_name("function") else {
                return;
            };
            if func.kind() != "member_access_expression" {
                return;
            }
            let method = match func
                .child_by_field_name("name")
                .map(|n| node_text(n, source).trim())
            {
                Some("MapGet") => "GET",
                Some("MapPost") => "POST",
                Some("MapPut") => "PUT",
                Some("MapPatch") => "PATCH",
                Some("MapDelete") => "DELETE",
                _ => return,
            };
            if let Some(args) = cur.child_by_field_name("arguments") {
                if let Some(first) = args.named_child(0) {
                    if let Some(p) = extract_first_quoted(node_text(first, source)) {
                        if p.starts_with('/') {
                            routes.push(RouteRegistration {
                                method: method.to_owned(),
                                path: normalize_braced_params(&p),
                                handler_anchor: anchor.clone(),
                            });
                        }
                    }
                }
            }
        });
    }
}

/// Extracts JPA `@Table` / C# `[Table]` / EF Core `DbSet<T>` table refs on a class/type node.
pub(crate) fn collect_type_table_refs(
    attrs: &[String],
    node: Node<'_>,
    source: &str,
    anchor: &AnchorUri,
    table_refs: &mut Vec<SqlTableRef>,
) {
    let mut seen = BTreeSet::new();
    for attr in attrs {
        if attr.starts_with("@Table") || attr.starts_with("[Table") {
            if let Some(tbl) = extract_first_quoted(attr) {
                if seen.insert(tbl.clone()) {
                    table_refs.push(SqlTableRef {
                        from_anchor: anchor.clone(),
                        table_name: tbl,
                    });
                }
            }
        }
    }
    let body_text = node_text(node, source);
    let mut offset = 0usize;
    while let Some(pos) = body_text[offset..].find("DbSet<") {
        let start = offset + pos + "DbSet<".len();
        let name: String = body_text[start..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        if !name.is_empty() && seen.insert(name.clone()) {
            table_refs.push(SqlTableRef {
                from_anchor: anchor.clone(),
                table_name: name,
            });
        }
        offset = start;
    }
}

/// Extracts JPA `@Query(...)` and SQL string literal table refs from a method/function node.
pub(crate) fn collect_string_sql_table_refs(
    attrs: &[String],
    node: Node<'_>,
    source: &str,
    anchor: &AnchorUri,
    table_refs: &mut Vec<SqlTableRef>,
) {
    let mut seen = BTreeSet::new();
    for attr in attrs {
        if attr.starts_with("@Query") {
            for tbl in scan_sql_table_names(attr, true) {
                if seen.insert(tbl.clone()) {
                    table_refs.push(SqlTableRef {
                        from_anchor: anchor.clone(),
                        table_name: tbl,
                    });
                }
            }
        }
    }
    walk_subtree(node, &mut |cur| {
        if matches!(
            cur.kind(),
            "string_literal"
                | "verbatim_string_literal"
                | "raw_string_literal"
                | "interpolated_string_expression"
                | "string"
        ) {
            for tbl in scan_sql_table_names(node_text(cur, source), true) {
                if seen.insert(tbl.clone()) {
                    table_refs.push(SqlTableRef {
                        from_anchor: anchor.clone(),
                        table_name: tbl,
                    });
                }
            }
        }
    });
}

/// Extracts C/C++ function declarator info:
/// - `CppFunctionKind::TestCase(name)` for GoogleTest/Catch2 `TEST(Suite, Case)`
/// - `CppFunctionKind::QualifiedMethod(owner, method)` for `LedgerEngine::reconcile`
/// - `CppFunctionKind::Plain(name)` for ordinary functions/methods
pub(crate) enum CppFunctionKind {
    TestCase(String),
    QualifiedMethod(String, String),
    Plain(String),
}

pub(crate) fn inspect_cpp_function_declarator(
    func_node: Node<'_>,
    source: &str,
) -> Option<CppFunctionKind> {
    let mut decl = func_node.child_by_field_name("declarator")?;
    // Unwrap pointer/reference/parenthesized declarators until we reach `function_declarator`.
    let mut func_decl = None;
    for _ in 0..8 {
        if decl.kind() == "function_declarator" {
            func_decl = Some(decl);
            break;
        }
        if let Some(inner) = decl.child_by_field_name("declarator") {
            decl = inner;
        } else {
            break;
        }
    }
    let fd = func_decl?;
    let name_node = fd.child_by_field_name("declarator")?;
    let raw_name = node_text(name_node, source).trim();

    if matches!(raw_name, "TEST" | "TEST_F" | "TEST_P" | "TEST_CASE") {
        let params = fd
            .child_by_field_name("parameters")
            .map(|p| node_text(p, source))
            .unwrap_or("");
        let inner = params
            .trim()
            .trim_start_matches('(')
            .trim_end_matches(')')
            .trim();
        let compact = sanitize_label(inner);
        let label = if compact.is_empty() {
            "test:case".to_owned()
        } else {
            format!("test:{compact}")
        };
        return Some(CppFunctionKind::TestCase(label));
    }

    if name_node.kind() == "qualified_identifier" {
        if let Some((scope, method)) = raw_name.rsplit_once("::") {
            let clean_scope = scope.rsplit("::").next().unwrap_or(scope).trim();
            let clean_scope = clean_scope.split('<').next().unwrap_or(clean_scope).trim();
            let clean_method = method.split('<').next().unwrap_or(method).trim();
            if !clean_scope.is_empty() && !clean_method.is_empty() {
                return Some(CppFunctionKind::QualifiedMethod(
                    clean_scope.to_owned(),
                    clean_method.to_owned(),
                ));
            }
        }
    }

    let clean = raw_name
        .rsplit("::")
        .next()
        .unwrap_or(raw_name)
        .split('<')
        .next()
        .unwrap_or(raw_name)
        .trim();
    (!clean.is_empty()).then(|| CppFunctionKind::Plain(clean.to_owned()))
}

/// Parses a Rails `enum :status, { draft: 0, paid: 1 }` or `enum status: [:draft, :paid]` call.
pub(crate) fn parse_rails_enum_call(call_text: &str) -> Option<(String, Vec<String>)> {
    let trimmed = call_text.trim().strip_prefix("enum")?.trim();
    let name_src = trimmed.strip_prefix('(').unwrap_or(trimmed).trim();
    let name: String = name_src
        .strip_prefix(':')
        .unwrap_or(name_src)
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    if name.is_empty() {
        return None;
    }
    let mut members = Vec::new();
    if let Some(open) = trimmed.find('{') {
        let end = trimmed.rfind('}').unwrap_or(trimmed.len());
        for part in trimmed[open + 1..end].split(',') {
            let key = part
                .split([':', '='])
                .next()
                .unwrap_or("")
                .trim()
                .trim_matches(['"', '\'']);
            if !key.is_empty() {
                members.push(key.to_owned());
            }
        }
    } else if let Some(open) = trimmed.find('[') {
        let end = trimmed.rfind(']').unwrap_or(trimmed.len());
        for part in trimmed[open + 1..end].split([',', ' ']) {
            let key = part
                .trim()
                .trim_start_matches(':')
                .trim_matches(['"', '\'']);
            if !key.is_empty() {
                members.push(key.to_owned());
            }
        }
    }
    (!members.is_empty()).then_some((name, members))
}

/// Parses a Rails/Sinatra route `call` (`get '/v1/invoices', to: 'invoices#index'`).
pub(crate) fn parse_ruby_route_call(
    method_name: &str,
    call_text: &str,
) -> Option<(String, String, Option<String>)> {
    let http_method = match method_name {
        "get" => "GET",
        "post" => "POST",
        "put" => "PUT",
        "patch" => "PATCH",
        "delete" => "DELETE",
        _ => return None,
    };
    let rest = call_text
        .trim()
        .strip_prefix(method_name)
        .unwrap_or(call_text);
    let path = extract_first_quoted(rest)?;
    if !path.starts_with('/') {
        return None;
    }
    let target = rest
        .find("to:")
        .and_then(|pos| extract_first_quoted(&rest[pos + 3..]))
        .map(|to| to.replace('#', "."));
    Some((http_method.to_owned(), path, target))
}

/// Formats the first Tree-sitter `ERROR` or `MISSING` node as a human-readable syntax error.
pub(crate) fn format_first_syntax_error(
    rel_path: &str,
    root: Node<'_>,
    source: &str,
) -> FacetError {
    let mut reason: Option<String> = None;
    walk_subtree(root, &mut |cur| {
        if reason.is_none() && (cur.is_error() || cur.is_missing()) {
            let pos = cur.start_position();
            let line = pos.row + 1;
            let col = pos.column + 1;
            reason = Some(if cur.is_missing() {
                format!(
                    "missing expected `{}` at line {line}, col {col}",
                    cur.kind()
                )
            } else {
                let snippet: String = node_text(cur, source)
                    .trim()
                    .chars()
                    .take(40)
                    .collect::<String>()
                    .replace('\n', " ");
                if snippet.is_empty() {
                    format!("syntax error at line {line}, col {col}")
                } else {
                    format!("syntax error at line {line}, col {col} near `{snippet}`")
                }
            });
        }
    });
    FacetError::ParseError {
        file: rel_path.to_owned(),
        reason: reason.unwrap_or_else(|| "syntax error in source".to_owned()),
    }
}

/// Tree-sitter node kinds that represent a call expression in each grammar.
fn call_node_kinds(scheme: AnchorScheme) -> &'static [&'static str] {
    match scheme {
        AnchorScheme::Py | AnchorScheme::Ruby => &["call"],
        AnchorScheme::Go
        | AnchorScheme::C
        | AnchorScheme::Cpp
        | AnchorScheme::Kotlin
        | AnchorScheme::Swift => &["call_expression"],
        AnchorScheme::Java => &["method_invocation"],
        AnchorScheme::Csharp => &["invocation_expression"],
        AnchorScheme::Php => &[
            "function_call_expression",
            "member_call_expression",
            "scoped_call_expression",
            "nullsafe_member_call_expression",
        ],
        _ => &[],
    }
}

/// Splits callee text such as `self.client.get` into its receiver (`client`) and call name
/// (`get`). A bare call (`get`) has no receiver.
fn split_callee(callee: &str) -> Option<(Option<&str>, &str)> {
    let is_ident = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let callee = callee.trim_end();
    let name_start = callee.rfind(|c: char| !is_ident(c)).map_or(0, |p| p + 1);
    let name = &callee[name_start..];
    if name.is_empty() {
        return None;
    }
    let before = callee[..name_start].trim_end_matches(['.', ':', '>', '-', '?', '!']);
    let receiver_start = before.rfind(|c: char| !is_ident(c)).map_or(0, |p| p + 1);
    let receiver = &before[receiver_start..];
    Some(((!receiver.is_empty()).then_some(receiver), name))
}

/// Maps a call name such as `get`, `Post`, `PutAsync` or `getForObject` to an HTTP method.
fn http_method_of(call_name: &str) -> Option<&'static str> {
    let lower = call_name.to_ascii_lowercase();
    [
        ("get", "GET"),
        ("post", "POST"),
        ("put", "PUT"),
        ("patch", "PATCH"),
        ("delete", "DELETE"),
    ]
    .into_iter()
    .find_map(|(verb, method)| {
        let rest = lower.strip_prefix(verb)?;
        matches!(
            rest,
            "" | "async" | "asjsonasync" | "fromjsonasync" | "forobject" | "forentity"
        )
        .then_some(method)
    })
}

/// Objects whose verb methods are outbound HTTP calls (`client.get`, `requests.post`, ...).
/// Anything else with a `get("/path")` method (a cache, a router) is left alone.
fn is_http_client_receiver(receiver: &str) -> bool {
    let lower = receiver.to_ascii_lowercase();
    lower.ends_with("client")
        || matches!(
            lower.as_str(),
            "requests" | "httpx" | "session" | "api" | "axios" | "mockmvc" | "resttemplate"
        )
}

/// Returns the first `count` quoted string literals of `text`, in order.
fn leading_string_literals(text: &str, count: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while out.len() < count {
        let Some(literal) = extract_first_quoted(rest) else {
            break;
        };
        let Some(pos) = rest.find(literal.as_str()) else {
            break;
        };
        rest = &rest[(pos + literal.len() + 1).min(rest.len())..];
        out.push(literal);
    }
    out
}

/// Reduces a call target to a route path: keeps `/v1/x`, strips scheme and host from
/// `http://host/v1/x`, and drops any query string.
fn route_path_of(target: &str) -> Option<String> {
    let path = match target.split_once("://") {
        Some((_, rest)) => &rest[rest.find('/')?..],
        None => target,
    };
    let path = path.split(['?', '#']).next().unwrap_or(path);
    (path.starts_with('/') && path.len() >= 2).then(|| path.to_owned())
}

/// Collects outbound HTTP calls made inside `node`: verb methods on a client object
/// (`client.get("/v1/invoices/1")`), Go request constructors
/// (`httptest.NewRequest("GET", "/v1/ledger/42", nil)`), and, inside tests only, bare verb
/// helpers such as MockMvc's `get("/v1/refunds/7")`.
pub(crate) fn collect_api_calls(
    node: Node<'_>,
    source: &str,
    scheme: AnchorScheme,
    anchor: &AnchorUri,
    in_test: bool,
    out: &mut Vec<ApiCallRef>,
) {
    let call_kinds = call_node_kinds(scheme);
    if call_kinds.is_empty() {
        return;
    }
    walk_subtree(node, &mut |cur| {
        if !call_kinds.contains(&cur.kind()) {
            return;
        }
        let text = node_text(cur, source);
        let (callee, args) = match cur.child_by_field_name("arguments") {
            Some(arguments) if arguments.start_byte() >= cur.start_byte() => (
                source
                    .get(cur.start_byte()..arguments.start_byte())
                    .unwrap_or(""),
                node_text(arguments, source),
            ),
            _ => match text.find('(') {
                Some(open) => (&text[..open], &text[open..]),
                None => return,
            },
        };
        let Some((receiver, name)) = split_callee(callee) else {
            return;
        };
        let args = args.trim_start().trim_start_matches('(').trim_start();

        let (method, target) = if matches!(name, "NewRequest" | "NewRequestWithContext") {
            let literals = leading_string_literals(args, 2);
            let [method, target] = literals.as_slice() else {
                return;
            };
            (method.to_ascii_uppercase(), target.clone())
        } else {
            let Some(method) = http_method_of(name) else {
                return;
            };
            let is_client_call = match receiver {
                Some(receiver) => is_http_client_receiver(receiver),
                None => in_test,
            };
            if !is_client_call {
                return;
            }
            let Some(target) = extract_leading_quoted(args) else {
                return;
            };
            (method.to_owned(), target)
        };
        let Some(path) = route_path_of(&target) else {
            return;
        };
        let call = ApiCallRef {
            from_anchor: anchor.clone(),
            method,
            path,
        };
        if !out.contains(&call) {
            out.push(call);
        }
    });
}

pub(crate) fn node_text<'a>(node: Node<'_>, source: &'a str) -> &'a str {
    source.get(node.start_byte()..node.end_byte()).unwrap_or("")
}

pub(crate) fn walk_subtree(root: Node<'_>, f: &mut impl FnMut(Node<'_>)) {
    let mut cursor = root.walk();
    let mut visited_children = false;
    loop {
        let cur = cursor.node();
        if !visited_children {
            f(cur);
            if cursor.goto_first_child() {
                continue;
            }
        }
        if cursor.goto_next_sibling() {
            visited_children = false;
        } else if cursor.goto_parent() {
            visited_children = true;
            if cursor.node() == root {
                break;
            }
        } else {
            break;
        }
    }
}

pub(crate) fn collect_nodes_of_kind(
    root: Node<'_>,
    target_kind: &str,
    f: &mut impl FnMut(Node<'_>),
) {
    walk_subtree(root, &mut |cur| {
        if cur.kind() == target_kind {
            f(cur);
        }
    });
}

pub(crate) fn extract_first_quoted(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if matches!(bytes[i], b'"' | b'\'' | b'`') {
            let q = bytes[i];
            let start = i + 1;
            i += 1;
            while i < bytes.len() && bytes[i] != q {
                if bytes[i] == b'\\' && q != b'`' {
                    i += 1;
                }
                i += 1;
            }
            if i < bytes.len() {
                return Some(s[start..i].to_owned());
            }
        }
        i += 1;
    }
    None
}

pub(crate) fn extract_leading_quoted(s: &str) -> Option<String> {
    let q = s
        .bytes()
        .next()
        .filter(|&b| matches!(b, b'"' | b'\'' | b'`'))?;
    let end = s[1..].find(q as char)?;
    Some(s[1..1 + end].to_owned())
}

pub(crate) fn unquote(s: &str) -> String {
    let t = s.trim();
    if t.len() >= 2 {
        let b = t.as_bytes();
        if (b[0] == b'"' && b[t.len() - 1] == b'"')
            || (b[0] == b'\'' && b[t.len() - 1] == b'\'')
            || (b[0] == b'`' && b[t.len() - 1] == b'`')
        {
            return t[1..t.len() - 1].to_owned();
        }
    }
    t.to_owned()
}

pub(crate) fn sanitize_label(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect::<String>()
        .split('_')
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("_")
}

fn join_route_paths(prefix: &str, sub: &str) -> String {
    let p = prefix.trim().trim_matches('/');
    let s = sub.trim().trim_matches('/');
    let raw = match (p.is_empty(), s.is_empty()) {
        (true, true) => "/".to_owned(),
        (true, false) => format!("/{s}"),
        (false, true) => format!("/{p}"),
        (false, false) => format!("/{p}/{s}"),
    };
    normalize_braced_params(&raw)
}

fn normalize_braced_params(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c == '{' {
            out.push(':');
            for inner in chars.by_ref() {
                if inner == '}' {
                    break;
                }
                if inner != ':' {
                    out.push(inner);
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn scan_sql_table_names(text: &str, lowercase_only: bool) -> Vec<String> {
    let mut out = Vec::new();
    for kw in [
        "FROM ", "from ", "INTO ", "into ", "UPDATE ", "update ", "JOIN ", "join ",
    ] {
        let mut off = 0usize;
        while let Some(pos) = text[off..].find(kw) {
            let s = off + pos + kw.len();
            let tbl: String = text[s..]
                .trim_start()
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || matches!(*c, '_' | '.'))
                .collect();
            let valid = tbl.len() >= 2
                && (!lowercase_only
                    || tbl.bytes().all(|b| {
                        b.is_ascii_lowercase() || b == b'_' || b == b'.' || b.is_ascii_digit()
                    }));
            if valid {
                out.push(tbl);
            }
            off = s;
        }
    }
    out
}

fn rightmost_ident(node: Node<'_>, source: &str) -> Option<String> {
    let mut last: Option<String> = None;
    walk_subtree(node, &mut |cur| {
        if matches!(
            cur.kind(),
            "identifier"
                | "field_identifier"
                | "type_identifier"
                | "simple_identifier"
                | "name"
                | "variable_name"
                | "constant"
        ) {
            let text = node_text(cur, source).trim();
            if !text.is_empty() {
                last = Some(text.to_owned());
            }
        }
    });
    last
}

fn extract_navigation_pair(nav: Node<'_>, source: &str) -> (Option<String>, Option<String>) {
    let mut parts: Vec<String> = Vec::new();
    walk_subtree(nav, &mut |cur| {
        if matches!(
            cur.kind(),
            "simple_identifier" | "identifier" | "type_identifier"
        ) {
            let t = node_text(cur, source).trim();
            if !t.is_empty() {
                parts.push(t.to_owned());
            }
        }
    });
    match parts.len() {
        0 => (None, None),
        1 => (None, parts.pop()),
        _ => {
            let method = parts.pop();
            let recv = parts.pop();
            (recv, method)
        }
    }
}
