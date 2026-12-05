use facet_core::{AnchorScheme, AnchorUri, FacetError, StructuralHash};
use std::collections::{BTreeSet, HashSet};
use tree_sitter::Node;

use crate::splice::attach_owned_doc_comments;
use crate::treesitter_hooks::{collect_nodes_of_kind, node_text, unquote, walk_subtree};
use crate::{ApiCallRef, ImportRecord, ParsedFile, ParsedSymbol, SqlTableRef, SymbolKind};

/// Dispatches Tree-sitter AST extraction for schema & IDL grammars (`Prisma`, `Graphql`,
/// `Proto`, and `Yaml`/OpenAPI).
pub(crate) fn extract_schema_tree(
    rel_path: &str,
    scheme: AnchorScheme,
    root: Node<'_>,
    source: &str,
) -> Result<ParsedFile, FacetError> {
    match scheme {
        AnchorScheme::Prisma => extract_prisma_tree(rel_path, root, source),
        AnchorScheme::Graphql => extract_graphql_tree(rel_path, root, source),
        AnchorScheme::Proto => extract_proto_tree(rel_path, root, source),
        AnchorScheme::Yaml => extract_yaml_tree(rel_path, root, source),
        _ => crate::universal::parse_fallback_text_file(rel_path, scheme, source),
    }
}

/// Parses a Prisma schema (`schema.prisma`) via the unified Tree-sitter `LangSpec` engine.
pub fn parse_prisma_file(rel_path: &str, source: &str) -> Result<ParsedFile, FacetError> {
    crate::treesitter::parse_treesitter_file(rel_path, AnchorScheme::Prisma, source)
}

/// Validates Prisma syntax via `tree-sitter-prisma-io`.
pub fn validate_prisma_syntax(rel_path: &str, source: &str) -> Result<(), FacetError> {
    crate::treesitter::validate_treesitter_syntax(rel_path, AnchorScheme::Prisma, source)
}

/// Parses a GraphQL SDL file (`.graphql` / `.gql`) via the unified Tree-sitter `LangSpec` engine.
pub fn parse_graphql_file(rel_path: &str, source: &str) -> Result<ParsedFile, FacetError> {
    crate::treesitter::parse_treesitter_file(rel_path, AnchorScheme::Graphql, source)
}

/// Validates GraphQL SDL syntax via `tree-sitter-graphql`.
pub fn validate_graphql_syntax(rel_path: &str, source: &str) -> Result<(), FacetError> {
    crate::treesitter::validate_treesitter_syntax(rel_path, AnchorScheme::Graphql, source)
}

/// Parses a Protocol Buffers file (`.proto`) via the unified Tree-sitter `LangSpec` engine.
pub fn parse_proto_file(rel_path: &str, source: &str) -> Result<ParsedFile, FacetError> {
    crate::treesitter::parse_treesitter_file(rel_path, AnchorScheme::Proto, source)
}

/// Validates Protocol Buffers syntax via `tree-sitter-proto`.
pub fn validate_proto_syntax(rel_path: &str, source: &str) -> Result<(), FacetError> {
    crate::treesitter::validate_treesitter_syntax(rel_path, AnchorScheme::Proto, source)
}

/// Parses a YAML / OpenAPI YAML file via the unified Tree-sitter `LangSpec` engine.
pub fn parse_yaml_file(rel_path: &str, source: &str) -> Result<ParsedFile, FacetError> {
    crate::treesitter::parse_treesitter_file(rel_path, AnchorScheme::Yaml, source)
}

/// Validates YAML syntax via `tree-sitter-yaml`.
pub fn validate_yaml_syntax(rel_path: &str, source: &str) -> Result<(), FacetError> {
    crate::treesitter::validate_treesitter_syntax(rel_path, AnchorScheme::Yaml, source)
}

// ---------------------------------------------------------------------------
// Prisma (`tree-sitter-prisma-io`)
// ---------------------------------------------------------------------------

fn extract_prisma_tree(
    rel_path: &str,
    root: Node<'_>,
    source: &str,
) -> Result<ParsedFile, FacetError> {
    let mut symbols = Vec::new();
    let mut table_refs = Vec::new();
    let mut seen = HashSet::new();

    visit_prisma_decls(
        rel_path,
        root,
        source,
        &mut symbols,
        &mut table_refs,
        &mut seen,
    )?;

    Ok(ParsedFile {
        rel_path: rel_path.to_owned(),
        scheme: AnchorScheme::Prisma,
        content_hash: StructuralHash::from_str_content(source),
        symbols,
        imports: Vec::new(),
        routes: Vec::new(),
        table_refs,
        i18n_refs: Vec::new(),
        event_refs: Vec::new(),
        job_refs: Vec::new(),
        api_calls: Vec::new(),
    })
}

fn visit_prisma_decls(
    rel_path: &str,
    parent: Node<'_>,
    source: &str,
    symbols: &mut Vec<ParsedSymbol>,
    table_refs: &mut Vec<SqlTableRef>,
    seen: &mut HashSet<AnchorUri>,
) -> Result<(), FacetError> {
    let mut cursor = parent.walk();
    for node in parent.named_children(&mut cursor) {
        if node.kind() == "declaration" {
            visit_prisma_decls(rel_path, node, source, symbols, table_refs, seen)?;
            continue;
        }
        let Some((kw, kind, prefix)) = (match node.kind() {
            "enum_declaration" => Some(("enum", SymbolKind::Enum, "enum")),
            "model_declaration" => Some(("model", SymbolKind::SchemaModel, "model")),
            "view_declaration" => Some(("view", SymbolKind::SchemaModel, "view")),
            "type_declaration" => Some(("type", SymbolKind::SchemaModel, "type")),
            "datasource_declaration" => Some(("datasource", SymbolKind::Module, "datasource")),
            "generator_declaration" => Some(("generator", SymbolKind::Module, "generator")),
            _ => None,
        }) else {
            continue;
        };

        let Some(name_node) = find_direct_child_of_kind(node, "identifier") else {
            continue;
        };
        let name = node_text(name_node, source).trim().to_owned();
        if name.is_empty() {
            continue;
        }

        let start = attach_owned_doc_comments(source, node.start_byte());
        let end = node.end_byte();
        let body = &source[start..end];
        let anchor = alloc_unique_anchor(
            AnchorScheme::Prisma,
            rel_path,
            &format!("{prefix}:{name}"),
            seen,
        )?;

        let mut members = Vec::new();
        let mut refs = BTreeSet::new();
        let mut mapped_table = None;

        if kw == "enum" {
            if let Some(enum_block) = find_direct_child_of_kind(node, "enum_block") {
                let mut ec = enum_block.walk();
                for ch in enum_block.named_children(&mut ec) {
                    if ch.kind() == "enumeral" {
                        let v = node_text(ch, source).trim();
                        if !v.is_empty() {
                            members.push(v.to_owned());
                        }
                    }
                }
            }
        } else if let Some(stmt_block) = find_direct_child_of_kind(node, "statement_block") {
            let mut sc = stmt_block.walk();
            for ch in stmt_block.named_children(&mut sc) {
                match ch.kind() {
                    "column_declaration" => {
                        if let Some(col_name) = find_direct_child_of_kind(ch, "identifier") {
                            let field = node_text(col_name, source).trim();
                            if !field.is_empty() {
                                members.push(field.to_owned());
                            }
                        }
                        if let Some(col_ty) = find_direct_child_of_kind(ch, "column_type") {
                            if let Some(ty_ident) = find_direct_child_of_kind(col_ty, "identifier")
                            {
                                let ty = node_text(ty_ident, source).trim();
                                if !ty.is_empty()
                                    && !is_prisma_scalar(ty)
                                    && ty.chars().next().is_some_and(char::is_uppercase)
                                {
                                    refs.insert(ty.to_owned());
                                }
                            }
                        }
                    }
                    "block_attribute_declaration" => {
                        if let Some(tbl) = extract_prisma_block_map(ch, source) {
                            mapped_table = Some(tbl);
                        }
                    }
                    _ => {}
                }
            }
        } else if let Some(alias_ty) = find_direct_child_of_kind(node, "type_declaration_type") {
            let ty = node_text(alias_ty, source).trim();
            if !ty.is_empty()
                && !is_prisma_scalar(ty)
                && ty.chars().next().is_some_and(char::is_uppercase)
            {
                refs.insert(ty.to_owned());
            }
        }

        if let Some(tbl) = mapped_table {
            table_refs.push(SqlTableRef {
                from_anchor: anchor.clone(),
                table_name: tbl,
            });
        }

        let stub = format!("{kw} {name} {{ /* {} entries */ }}", members.len());
        symbols.push(ParsedSymbol {
            anchor,
            name,
            kind,
            exported: true,
            byte_span: start..end,
            hash: StructuralHash::from_str_content(body),
            contract_hash: StructuralHash::from_str_content(&format!(
                "{kw}:{stub}:{}",
                members.join(",")
            )),
            signature_stub: stub,
            references: refs.into_iter().collect(),
            member_calls: Vec::new(),
            enum_members: members,
        });
    }
    Ok(())
}

fn extract_prisma_block_map(attr_node: Node<'_>, source: &str) -> Option<String> {
    let mut found = None;
    collect_nodes_of_kind(attr_node, "call_expression", &mut |call| {
        if found.is_some() {
            return;
        }
        let is_map = find_direct_child_of_kind(call, "identifier")
            .is_some_and(|id| node_text(id, source).trim() == "map");
        if is_map {
            let mut first_str = None;
            collect_nodes_of_kind(call, "string", &mut |s| {
                if first_str.is_none() {
                    let clean = unquote(node_text(s, source).trim());
                    if !clean.is_empty() {
                        first_str = Some(clean);
                    }
                }
            });
            found = first_str;
        }
    });
    found
}

fn is_prisma_scalar(ty: &str) -> bool {
    matches!(
        ty,
        "String"
            | "Boolean"
            | "Int"
            | "BigInt"
            | "Float"
            | "Decimal"
            | "DateTime"
            | "Json"
            | "Bytes"
            | "Unsupported"
    )
}

// ---------------------------------------------------------------------------
// GraphQL SDL (`tree-sitter-graphql`)
// ---------------------------------------------------------------------------

fn extract_graphql_tree(
    rel_path: &str,
    root: Node<'_>,
    source: &str,
) -> Result<ParsedFile, FacetError> {
    let mut symbols = Vec::new();
    let mut seen = HashSet::new();

    visit_graphql_defs(rel_path, root, source, &mut symbols, &mut seen)?;

    Ok(ParsedFile {
        rel_path: rel_path.to_owned(),
        scheme: AnchorScheme::Graphql,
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

fn visit_graphql_defs(
    rel_path: &str,
    parent: Node<'_>,
    source: &str,
    symbols: &mut Vec<ParsedSymbol>,
    seen: &mut HashSet<AnchorUri>,
) -> Result<(), FacetError> {
    let mut cursor = parent.walk();
    for node in parent.named_children(&mut cursor) {
        match node.kind() {
            "source_file"
            | "document"
            | "definition"
            | "type_system_definition"
            | "type_system_extension"
            | "type_definition"
            | "type_extension" => {
                visit_graphql_defs(rel_path, node, source, symbols, seen)?;
            }
            "object_type_definition" | "object_type_extension" => {
                extract_graphql_object_type(rel_path, node, source, symbols, seen)?;
            }
            "input_object_type_definition" | "input_object_type_extension" => {
                extract_graphql_structured_type(
                    rel_path,
                    "input",
                    "input_fields_definition",
                    "input_value_definition",
                    node,
                    source,
                    symbols,
                    seen,
                )?;
            }
            "interface_type_definition" | "interface_type_extension" => {
                extract_graphql_structured_type(
                    rel_path,
                    "interface",
                    "fields_definition",
                    "field_definition",
                    node,
                    source,
                    symbols,
                    seen,
                )?;
            }
            "enum_type_definition" | "enum_type_extension" => {
                extract_graphql_enum_type(rel_path, node, source, symbols, seen)?;
            }
            "union_type_definition" | "union_type_extension" => {
                extract_graphql_union_or_scalar(rel_path, "union", node, source, symbols, seen)?;
            }
            "scalar_type_definition" | "scalar_type_extension" => {
                extract_graphql_union_or_scalar(rel_path, "scalar", node, source, symbols, seen)?;
            }
            _ => {}
        }
    }
    Ok(())
}

fn extract_graphql_object_type(
    rel_path: &str,
    node: Node<'_>,
    source: &str,
    symbols: &mut Vec<ParsedSymbol>,
    seen: &mut HashSet<AnchorUri>,
) -> Result<(), FacetError> {
    let Some(name_node) = find_direct_child_of_kind(node, "name") else {
        return Ok(());
    };
    let name = node_text(name_node, source).trim().to_owned();
    if name.is_empty() {
        return Ok(());
    }

    if matches!(name.as_str(), "Query" | "Mutation" | "Subscription") {
        if let Some(fields_def) = find_direct_child_of_kind(node, "fields_definition") {
            let parent_start = attach_owned_doc_comments(source, node.start_byte());
            let parent_end = node.end_byte();
            let mut op_count = 0usize;

            let mut fc = fields_def.walk();
            for field in fields_def.named_children(&mut fc) {
                if field.kind() != "field_definition" {
                    continue;
                }
                let Some(op_name_node) = find_direct_child_of_kind(field, "name") else {
                    continue;
                };
                let op_name = node_text(op_name_node, source).trim();
                if op_name.is_empty() {
                    continue;
                }
                let op_start = attach_owned_doc_comments(source, field.start_byte())
                    .max(fields_def.start_byte());
                let op_end = field.end_byte();
                let body = &source[op_start..op_end];
                let selector = format!("{name}.{op_name}");
                let anchor = alloc_unique_anchor(AnchorScheme::Graphql, rel_path, &selector, seen)?;
                let refs = collect_graphql_named_types(field, source, None);
                let stub = collapse_non_comment_lines(body, '#');

                symbols.push(ParsedSymbol {
                    anchor,
                    name: selector,
                    kind: SymbolKind::ContractOperation,
                    exported: true,
                    byte_span: op_start..op_end,
                    hash: StructuralHash::from_str_content(body),
                    contract_hash: StructuralHash::from_str_content(&stub),
                    signature_stub: stub,
                    references: refs,
                    member_calls: Vec::new(),
                    enum_members: Vec::new(),
                });
                op_count += 1;
            }

            if op_count > 0 {
                let body = &source[parent_start..parent_end];
                let anchor = alloc_unique_anchor(
                    AnchorScheme::Graphql,
                    rel_path,
                    &format!("type:{name}"),
                    seen,
                )?;
                let stub = format!("type {name} {{ /* {op_count} operations */ }}");
                symbols.push(ParsedSymbol {
                    anchor,
                    name,
                    kind: SymbolKind::SchemaModel,
                    exported: true,
                    byte_span: parent_start..parent_end,
                    hash: StructuralHash::from_str_content(body),
                    contract_hash: StructuralHash::from_str_content(&stub),
                    signature_stub: stub,
                    references: Vec::new(),
                    member_calls: Vec::new(),
                    enum_members: Vec::new(),
                });
                return Ok(());
            }
        }
    }

    extract_graphql_structured_type(
        rel_path,
        "type",
        "fields_definition",
        "field_definition",
        node,
        source,
        symbols,
        seen,
    )
}

#[allow(clippy::too_many_arguments)]
fn extract_graphql_structured_type(
    rel_path: &str,
    kw: &str,
    container_kind: &str,
    item_kind: &str,
    node: Node<'_>,
    source: &str,
    symbols: &mut Vec<ParsedSymbol>,
    seen: &mut HashSet<AnchorUri>,
) -> Result<(), FacetError> {
    let Some(name_node) = find_direct_child_of_kind(node, "name") else {
        return Ok(());
    };
    let name = node_text(name_node, source).trim().to_owned();
    if name.is_empty() {
        return Ok(());
    }

    let start = attach_owned_doc_comments(source, node.start_byte());
    let end = node.end_byte();
    let body = &source[start..end];

    let mut members = Vec::new();
    if let Some(container) = find_direct_child_of_kind(node, container_kind) {
        let mut cc = container.walk();
        for item in container.named_children(&mut cc) {
            if item.kind() == item_kind {
                if let Some(field_name) = find_direct_child_of_kind(item, "name") {
                    let f = node_text(field_name, source).trim();
                    if !f.is_empty() {
                        members.push(f.to_owned());
                    }
                }
            }
        }
    }

    let refs = collect_graphql_named_types(node, source, Some(&name));
    let anchor = alloc_unique_anchor(
        AnchorScheme::Graphql,
        rel_path,
        &format!("{kw}:{name}"),
        seen,
    )?;
    let stub = format!("{kw} {name} {{ /* {} entries */ }}", members.len());
    symbols.push(ParsedSymbol {
        anchor,
        name,
        kind: SymbolKind::SchemaModel,
        exported: true,
        byte_span: start..end,
        hash: StructuralHash::from_str_content(body),
        contract_hash: StructuralHash::from_str_content(&format!("{stub}:{}", members.join(","))),
        signature_stub: stub,
        references: refs,
        member_calls: Vec::new(),
        enum_members: members,
    });
    Ok(())
}

fn extract_graphql_enum_type(
    rel_path: &str,
    node: Node<'_>,
    source: &str,
    symbols: &mut Vec<ParsedSymbol>,
    seen: &mut HashSet<AnchorUri>,
) -> Result<(), FacetError> {
    let Some(name_node) = find_direct_child_of_kind(node, "name") else {
        return Ok(());
    };
    let name = node_text(name_node, source).trim().to_owned();
    if name.is_empty() {
        return Ok(());
    }

    let start = attach_owned_doc_comments(source, node.start_byte());
    let end = node.end_byte();
    let body = &source[start..end];

    let mut members = Vec::new();
    if let Some(values_def) = find_direct_child_of_kind(node, "enum_values_definition") {
        let mut vc = values_def.walk();
        for val_def in values_def.named_children(&mut vc) {
            if val_def.kind() == "enum_value_definition" {
                if let Some(ev) = find_direct_child_of_kind(val_def, "enum_value") {
                    let text = node_text(ev, source).trim();
                    if !text.is_empty() {
                        members.push(text.to_owned());
                    }
                }
            }
        }
    }

    let anchor = alloc_unique_anchor(
        AnchorScheme::Graphql,
        rel_path,
        &format!("enum:{name}"),
        seen,
    )?;
    let stub = format!("enum {name} {{ /* {} entries */ }}", members.len());
    symbols.push(ParsedSymbol {
        anchor,
        name,
        kind: SymbolKind::Enum,
        exported: true,
        byte_span: start..end,
        hash: StructuralHash::from_str_content(body),
        contract_hash: StructuralHash::from_str_content(&format!("{stub}:{}", members.join(","))),
        signature_stub: stub,
        references: Vec::new(),
        member_calls: Vec::new(),
        enum_members: members,
    });
    Ok(())
}

fn extract_graphql_union_or_scalar(
    rel_path: &str,
    kw: &str,
    node: Node<'_>,
    source: &str,
    symbols: &mut Vec<ParsedSymbol>,
    seen: &mut HashSet<AnchorUri>,
) -> Result<(), FacetError> {
    let Some(name_node) = find_direct_child_of_kind(node, "name") else {
        return Ok(());
    };
    let name = node_text(name_node, source).trim().to_owned();
    if name.is_empty() {
        return Ok(());
    }

    let start = attach_owned_doc_comments(source, node.start_byte());
    let end = node.end_byte();
    let body = &source[start..end];
    let refs = if kw == "union" {
        find_direct_child_of_kind(node, "union_member_types")
            .map(|u| collect_graphql_named_types(u, source, Some(&name)))
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    let anchor = alloc_unique_anchor(
        AnchorScheme::Graphql,
        rel_path,
        &format!("{kw}:{name}"),
        seen,
    )?;
    let stub = collapse_non_comment_lines(body, '#');
    symbols.push(ParsedSymbol {
        anchor,
        name,
        kind: SymbolKind::SchemaModel,
        exported: true,
        byte_span: start..end,
        hash: StructuralHash::from_str_content(body),
        contract_hash: StructuralHash::from_str_content(&stub),
        signature_stub: stub,
        references: refs,
        member_calls: Vec::new(),
        enum_members: Vec::new(),
    });
    Ok(())
}

fn collect_graphql_named_types(
    node: Node<'_>,
    source: &str,
    exclude_self: Option<&str>,
) -> Vec<String> {
    let mut refs = BTreeSet::new();
    collect_nodes_of_kind(node, "named_type", &mut |ty_node| {
        let ty = node_text(ty_node, source).trim();
        if !ty.is_empty()
            && !is_graphql_scalar(ty)
            && exclude_self != Some(ty)
            && ty.chars().next().is_some_and(char::is_uppercase)
        {
            refs.insert(ty.to_owned());
        }
    });
    refs.into_iter().collect()
}

fn is_graphql_scalar(ty: &str) -> bool {
    matches!(
        ty,
        "ID" | "String" | "Int" | "Float" | "Boolean" | "DateTime" | "JSON" | "Upload"
    )
}

// ---------------------------------------------------------------------------
// Protocol Buffers (`tree-sitter-proto`)
// ---------------------------------------------------------------------------

fn extract_proto_tree(
    rel_path: &str,
    root: Node<'_>,
    source: &str,
) -> Result<ParsedFile, FacetError> {
    let mut symbols = Vec::new();
    let mut imports = Vec::new();
    let mut seen = HashSet::new();

    let mut cursor = root.walk();
    for node in root.named_children(&mut cursor) {
        match node.kind() {
            "import" => {
                if let Some(path_node) = node.child_by_field_name("path") {
                    let clean = unquote(node_text(path_node, source).trim());
                    if !clean.is_empty() {
                        imports.push(ImportRecord {
                            source: clean,
                            specifiers: Vec::new(),
                            is_type_only: false,
                            byte_span: node.start_byte()..node.end_byte(),
                        });
                    }
                }
            }
            "service" => {
                extract_proto_service(rel_path, node, source, &mut symbols, &mut seen)?;
            }
            "enum" => {
                extract_proto_enum(rel_path, node, source, &mut symbols, &mut seen)?;
            }
            "message" => {
                extract_proto_message(rel_path, node, source, &mut symbols, &mut seen)?;
            }
            _ => {}
        }
    }

    Ok(ParsedFile {
        rel_path: rel_path.to_owned(),
        scheme: AnchorScheme::Proto,
        content_hash: StructuralHash::from_str_content(source),
        symbols,
        imports,
        routes: Vec::new(),
        table_refs: Vec::new(),
        i18n_refs: Vec::new(),
        event_refs: Vec::new(),
        job_refs: Vec::new(),
        api_calls: Vec::new(),
    })
}

fn extract_proto_service(
    rel_path: &str,
    node: Node<'_>,
    source: &str,
    symbols: &mut Vec<ParsedSymbol>,
    seen: &mut HashSet<AnchorUri>,
) -> Result<(), FacetError> {
    let Some(name_node) = find_direct_child_of_kind(node, "service_name") else {
        return Ok(());
    };
    let service_name = node_text(name_node, source).trim().to_owned();
    if service_name.is_empty() {
        return Ok(());
    }

    let service_start = attach_owned_doc_comments(source, node.start_byte());
    let service_end = node.end_byte();
    let mut rpc_count = 0usize;

    let mut sc = node.walk();
    for ch in node.named_children(&mut sc) {
        if ch.kind() != "rpc" {
            continue;
        }
        let Some(rpc_name_node) = find_direct_child_of_kind(ch, "rpc_name") else {
            continue;
        };
        let method = node_text(rpc_name_node, source).trim();
        if method.is_empty() {
            continue;
        }
        let rpc_start = attach_owned_doc_comments(source, ch.start_byte()).max(service_start);
        let rpc_end = ch.end_byte();
        let body = &source[rpc_start..rpc_end];
        let refs = collect_proto_type_refs(ch, source);
        let selector = format!("rpc:{service_name}.{method}");
        let anchor = alloc_unique_anchor(AnchorScheme::Proto, rel_path, &selector, seen)?;
        let stub = first_code_line(node_text(ch, source));

        symbols.push(ParsedSymbol {
            anchor,
            name: format!("{service_name}.{method}"),
            kind: SymbolKind::ContractOperation,
            exported: true,
            byte_span: rpc_start..rpc_end,
            hash: StructuralHash::from_str_content(body),
            contract_hash: StructuralHash::from_str_content(&stub),
            signature_stub: stub,
            references: refs,
            member_calls: Vec::new(),
            enum_members: Vec::new(),
        });
        rpc_count += 1;
    }

    let body = &source[service_start..service_end];
    let anchor = alloc_unique_anchor(
        AnchorScheme::Proto,
        rel_path,
        &format!("service:{service_name}"),
        seen,
    )?;
    let stub = format!("service {service_name} {{ /* {rpc_count} rpcs */ }}");
    symbols.push(ParsedSymbol {
        anchor,
        name: service_name,
        kind: SymbolKind::Interface,
        exported: true,
        byte_span: service_start..service_end,
        hash: StructuralHash::from_str_content(body),
        contract_hash: StructuralHash::from_str_content(&stub),
        signature_stub: stub,
        references: Vec::new(),
        member_calls: Vec::new(),
        enum_members: Vec::new(),
    });
    Ok(())
}

fn extract_proto_enum(
    rel_path: &str,
    node: Node<'_>,
    source: &str,
    symbols: &mut Vec<ParsedSymbol>,
    seen: &mut HashSet<AnchorUri>,
) -> Result<(), FacetError> {
    let Some(name_node) = find_direct_child_of_kind(node, "enum_name") else {
        return Ok(());
    };
    let name = node_text(name_node, source).trim().to_owned();
    if name.is_empty() {
        return Ok(());
    }

    let start = attach_owned_doc_comments(source, node.start_byte());
    let end = node.end_byte();
    let body = &source[start..end];
    let mut members = Vec::new();

    if let Some(enum_body) = find_direct_child_of_kind(node, "enum_body") {
        let mut ec = enum_body.walk();
        for ch in enum_body.named_children(&mut ec) {
            if ch.kind() == "enum_field" {
                if let Some(ident) = find_direct_child_of_kind(ch, "identifier") {
                    let val = node_text(ident, source).trim();
                    if !val.is_empty() {
                        members.push(val.to_owned());
                    }
                }
            }
        }
    }

    let anchor = alloc_unique_anchor(AnchorScheme::Proto, rel_path, &format!("enum:{name}"), seen)?;
    let stub = format!("enum {name} {{ /* {} values */ }}", members.len());
    symbols.push(ParsedSymbol {
        anchor,
        name,
        kind: SymbolKind::Enum,
        exported: true,
        byte_span: start..end,
        hash: StructuralHash::from_str_content(body),
        contract_hash: StructuralHash::from_str_content(&format!("{stub}:{}", members.join(","))),
        signature_stub: stub,
        references: Vec::new(),
        member_calls: Vec::new(),
        enum_members: members,
    });
    Ok(())
}

fn extract_proto_message(
    rel_path: &str,
    node: Node<'_>,
    source: &str,
    symbols: &mut Vec<ParsedSymbol>,
    seen: &mut HashSet<AnchorUri>,
) -> Result<(), FacetError> {
    let Some(name_node) = find_direct_child_of_kind(node, "message_name") else {
        return Ok(());
    };
    let name = node_text(name_node, source).trim().to_owned();
    if name.is_empty() {
        return Ok(());
    }

    let start = attach_owned_doc_comments(source, node.start_byte());
    let end = node.end_byte();
    let body = &source[start..end];
    let mut fields = Vec::new();
    let mut refs = BTreeSet::new();

    if let Some(msg_body) = find_direct_child_of_kind(node, "message_body") {
        let mut mc = msg_body.walk();
        for ch in msg_body.named_children(&mut mc) {
            match ch.kind() {
                "field" | "map_field" => {
                    if let Some(ident) = find_direct_child_of_kind(ch, "identifier") {
                        let f = node_text(ident, source).trim();
                        if !f.is_empty() {
                            fields.push(f.to_owned());
                        }
                    }
                    for ty in collect_proto_type_refs(ch, source) {
                        refs.insert(ty);
                    }
                }
                "oneof" => {
                    let mut oc = ch.walk();
                    for of in ch.named_children(&mut oc) {
                        if of.kind() == "oneof_field" {
                            if let Some(ident) = find_direct_child_of_kind(of, "identifier") {
                                let f = node_text(ident, source).trim();
                                if !f.is_empty() {
                                    fields.push(f.to_owned());
                                }
                            }
                            for ty in collect_proto_type_refs(of, source) {
                                refs.insert(ty);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    let anchor = alloc_unique_anchor(
        AnchorScheme::Proto,
        rel_path,
        &format!("message:{name}"),
        seen,
    )?;
    let stub = format!("message {name} {{ /* {} fields */ }}", fields.len());
    symbols.push(ParsedSymbol {
        anchor,
        name,
        kind: SymbolKind::SchemaModel,
        exported: true,
        byte_span: start..end,
        hash: StructuralHash::from_str_content(body),
        contract_hash: StructuralHash::from_str_content(&format!("{stub}:{}", fields.join(","))),
        signature_stub: stub,
        references: refs.into_iter().collect(),
        member_calls: Vec::new(),
        enum_members: fields,
    });
    Ok(())
}

fn collect_proto_type_refs(node: Node<'_>, source: &str) -> Vec<String> {
    let mut refs = BTreeSet::new();
    collect_nodes_of_kind(node, "message_or_enum_type", &mut |ty_node| {
        let raw = node_text(ty_node, source).trim();
        let short = raw.rsplit('.').next().unwrap_or(raw).trim();
        if !short.is_empty() && !is_proto_scalar(short) {
            refs.insert(short.to_owned());
        }
    });
    refs.into_iter().collect()
}

fn is_proto_scalar(ty: &str) -> bool {
    matches!(
        ty,
        "double"
            | "float"
            | "int32"
            | "int64"
            | "uint32"
            | "uint64"
            | "sint32"
            | "sint64"
            | "fixed32"
            | "fixed64"
            | "sfixed32"
            | "sfixed64"
            | "bool"
            | "string"
            | "bytes"
    )
}

// ---------------------------------------------------------------------------
// YAML / OpenAPI YAML (`tree-sitter-yaml`)
// ---------------------------------------------------------------------------

fn extract_yaml_tree(
    rel_path: &str,
    root: Node<'_>,
    source: &str,
) -> Result<ParsedFile, FacetError> {
    let Some(root_mapping) = find_yaml_root_mapping(root) else {
        return crate::universal::parse_fallback_text_file(rel_path, AnchorScheme::Yaml, source);
    };

    let top_pairs = yaml_mapping_pairs(root_mapping, source);
    let is_openapi = top_pairs
        .iter()
        .any(|(k, _, _)| matches!(k.as_str(), "openapi" | "swagger"));
    if !is_openapi {
        return crate::universal::parse_fallback_text_file(rel_path, AnchorScheme::Yaml, source);
    }

    let mut symbols = Vec::new();
    let mut api_calls = Vec::new();
    let mut seen = HashSet::new();

    for (key, value, _) in top_pairs {
        let Some(val_node) = value else {
            continue;
        };
        match key.as_str() {
            "paths" => {
                extract_openapi_yaml_paths(
                    rel_path,
                    val_node,
                    source,
                    &mut symbols,
                    &mut api_calls,
                    &mut seen,
                )?;
            }
            "components" => {
                for (sub_k, sub_v, _) in yaml_mapping_pairs(val_node, source) {
                    if sub_k == "schemas" {
                        if let Some(schemas_node) = sub_v {
                            extract_openapi_yaml_schemas(
                                rel_path,
                                schemas_node,
                                source,
                                &mut symbols,
                                &mut seen,
                            )?;
                        }
                    }
                }
            }
            "definitions" => {
                extract_openapi_yaml_schemas(rel_path, val_node, source, &mut symbols, &mut seen)?;
            }
            _ => {}
        }
    }

    Ok(ParsedFile {
        rel_path: rel_path.to_owned(),
        scheme: AnchorScheme::Yaml,
        content_hash: StructuralHash::from_str_content(source),
        symbols,
        imports: Vec::new(),
        routes: Vec::new(),
        table_refs: Vec::new(),
        i18n_refs: Vec::new(),
        event_refs: Vec::new(),
        job_refs: Vec::new(),
        api_calls,
    })
}

fn find_yaml_root_mapping(root: Node<'_>) -> Option<Node<'_>> {
    if matches!(root.kind(), "block_mapping" | "flow_mapping") {
        return Some(root);
    }
    let mut cursor = root.walk();
    for ch in root.named_children(&mut cursor) {
        if ch.kind() == "document" {
            let mut dc = ch.walk();
            for dch in ch.named_children(&mut dc) {
                let unwrapped = unwrap_yaml_node(dch);
                if matches!(unwrapped.kind(), "block_mapping" | "flow_mapping") {
                    return Some(unwrapped);
                }
            }
        }
        let unwrapped = unwrap_yaml_node(ch);
        if matches!(unwrapped.kind(), "block_mapping" | "flow_mapping") {
            return Some(unwrapped);
        }
    }
    None
}

fn unwrap_yaml_node(mut node: Node<'_>) -> Node<'_> {
    loop {
        if matches!(node.kind(), "block_node" | "flow_node") {
            let mut cursor = node.walk();
            let next = node
                .named_children(&mut cursor)
                .find(|c| !matches!(c.kind(), "anchor" | "tag" | "comment"));
            if let Some(child) = next {
                node = child;
                continue;
            }
        }
        return node;
    }
}

fn yaml_scalar_text(node: Node<'_>, source: &str) -> String {
    let inner = unwrap_yaml_node(node);
    let raw = node_text(inner, source).trim();
    unquote(raw)
}

fn yaml_mapping_pairs<'a>(
    node: Node<'a>,
    source: &str,
) -> Vec<(String, Option<Node<'a>>, Node<'a>)> {
    let mapping = unwrap_yaml_node(node);
    if !matches!(mapping.kind(), "block_mapping" | "flow_mapping") {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut cursor = mapping.walk();
    for pair in mapping.named_children(&mut cursor) {
        if matches!(pair.kind(), "block_mapping_pair" | "flow_pair") {
            if let Some(key_node) = pair.child_by_field_name("key") {
                let key = yaml_scalar_text(key_node, source);
                let val = pair.child_by_field_name("value");
                out.push((key, val, pair));
            }
        }
    }
    out
}

fn extract_openapi_yaml_paths(
    rel_path: &str,
    paths_node: Node<'_>,
    source: &str,
    symbols: &mut Vec<ParsedSymbol>,
    api_calls: &mut Vec<ApiCallRef>,
    seen: &mut HashSet<AnchorUri>,
) -> Result<(), FacetError> {
    for (path_key, path_val, _) in yaml_mapping_pairs(paths_node, source) {
        if !path_key.starts_with('/') {
            continue;
        }
        let Some(path_item) = path_val else {
            continue;
        };
        let normalized_path = normalize_openapi_path(&path_key);
        for (method_key, op_val, op_pair) in yaml_mapping_pairs(path_item, source) {
            let m = method_key.to_ascii_uppercase();
            if !matches!(
                m.as_str(),
                "GET" | "POST" | "PUT" | "PATCH" | "DELETE" | "HEAD" | "OPTIONS"
            ) {
                continue;
            }
            let op_start = attach_owned_doc_comments(source, op_pair.start_byte());
            let op_end = trim_trailing_newlines(source, op_start, op_pair.end_byte());
            let body = &source[op_start..op_end];
            let route_sig = format!("{m} {normalized_path}");
            let selector = format!("openapi:{route_sig}");
            let anchor = alloc_unique_anchor(AnchorScheme::Yaml, rel_path, &selector, seen)?;

            let mut refs = BTreeSet::new();
            if let Some(op_node) = op_val {
                collect_yaml_openapi_refs(op_node, source, &mut refs, true);
            }
            let stub = format!("{route_sig} (OpenAPI operation)");

            api_calls.push(ApiCallRef {
                from_anchor: anchor.clone(),
                method: m,
                path: normalized_path.clone(),
            });
            symbols.push(ParsedSymbol {
                anchor,
                name: route_sig,
                kind: SymbolKind::ContractOperation,
                exported: true,
                byte_span: op_start..op_end,
                hash: StructuralHash::from_str_content(body),
                contract_hash: StructuralHash::from_str_content(&stub),
                signature_stub: stub,
                references: refs.into_iter().collect(),
                member_calls: Vec::new(),
                enum_members: Vec::new(),
            });
        }
    }
    Ok(())
}

fn extract_openapi_yaml_schemas(
    rel_path: &str,
    schemas_node: Node<'_>,
    source: &str,
    symbols: &mut Vec<ParsedSymbol>,
    seen: &mut HashSet<AnchorUri>,
) -> Result<(), FacetError> {
    for (name, schema_val, schema_pair) in yaml_mapping_pairs(schemas_node, source) {
        if !is_valid_ident(&name) {
            continue;
        }
        let start_off = attach_owned_doc_comments(source, schema_pair.start_byte());
        let end_off = trim_trailing_newlines(source, start_off, schema_pair.end_byte());
        let body = &source[start_off..end_off];

        let mut refs = BTreeSet::new();
        let mut props = Vec::new();
        if let Some(val_node) = schema_val {
            collect_yaml_openapi_refs(val_node, source, &mut refs, false);
            for (k, v, _) in yaml_mapping_pairs(val_node, source) {
                if k == "properties" {
                    if let Some(props_node) = v {
                        for (prop_name, _, _) in yaml_mapping_pairs(props_node, source) {
                            if is_valid_ident(&prop_name) {
                                props.push(prop_name);
                            }
                        }
                    }
                    break;
                }
            }
        }

        let anchor = alloc_unique_anchor(
            AnchorScheme::Yaml,
            rel_path,
            &format!("schema:{name}"),
            seen,
        )?;
        let stub = format!("schema {name} ({} properties)", props.len());
        symbols.push(ParsedSymbol {
            anchor,
            name,
            kind: SymbolKind::SchemaModel,
            exported: true,
            byte_span: start_off..end_off,
            hash: StructuralHash::from_str_content(body),
            contract_hash: StructuralHash::from_str_content(&format!("{stub}:{}", props.join(","))),
            signature_stub: stub,
            references: refs.into_iter().collect(),
            member_calls: Vec::new(),
            enum_members: props,
        });
    }
    Ok(())
}

fn collect_yaml_openapi_refs(
    node: Node<'_>,
    source: &str,
    refs: &mut BTreeSet<String>,
    include_operation_id: bool,
) {
    walk_subtree(node, &mut |cur| {
        if matches!(cur.kind(), "block_mapping_pair" | "flow_pair") {
            let Some(key_node) = cur.child_by_field_name("key") else {
                return;
            };
            let Some(val_node) = cur.child_by_field_name("value") else {
                return;
            };
            let key = yaml_scalar_text(key_node, source);
            if key == "$ref" {
                let target = yaml_scalar_text(val_node, source);
                for r in extract_openapi_refs(&target) {
                    refs.insert(r);
                }
            } else if include_operation_id && key == "operationId" {
                let op_id = yaml_scalar_text(val_node, source);
                if !op_id.is_empty() {
                    refs.insert(op_id);
                }
            }
        }
    });
}

// ---------------------------------------------------------------------------
// Shared OpenAPI & AST utilities
// ---------------------------------------------------------------------------

/// Converts OpenAPI path parameters `/v1/payments/{id}/refunds` to Express/Elysia-compatible
/// `/v1/payments/:id/refunds` so OpenAPI operations link cleanly to backend route handlers!
pub(crate) fn normalize_openapi_path(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '{' {
            out.push(':');
            for inner in chars.by_ref() {
                if inner == '}' {
                    break;
                }
                out.push(inner);
            }
        } else {
            out.push(c);
        }
    }
    out
}

pub(crate) fn extract_openapi_refs(body: &str) -> Vec<String> {
    let mut refs = BTreeSet::new();
    for needle in ["#/components/schemas/", "#/definitions/"] {
        let mut offset = 0usize;
        while let Some(pos) = body[offset..].find(needle) {
            let start = offset + pos + needle.len();
            let name: String = body[start..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if !name.is_empty() {
                refs.insert(name);
            }
            offset = start;
        }
    }
    refs.into_iter().collect()
}

fn find_direct_child_of_kind<'a>(node: Node<'a>, kind: &str) -> Option<Node<'a>> {
    let mut cursor = node.walk();
    let res = node.named_children(&mut cursor).find(|c| c.kind() == kind);
    res
}

fn alloc_unique_anchor(
    scheme: AnchorScheme,
    rel_path: &str,
    selector: &str,
    seen: &mut HashSet<AnchorUri>,
) -> Result<AnchorUri, FacetError> {
    crate::unique_anchor(scheme, rel_path, selector, seen)
}

fn is_valid_ident(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn trim_trailing_newlines(source: &str, start: usize, mut end: usize) -> usize {
    let bytes = source.as_bytes();
    while end > start && matches!(bytes.get(end - 1), Some(b'\n' | b'\r')) {
        end -= 1;
    }
    end
}

fn collapse_non_comment_lines(body: &str, comment_prefix: char) -> String {
    body.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with(comment_prefix))
        .collect::<Vec<_>>()
        .join(" ")
}

fn first_code_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with("//"))
        .unwrap_or("")
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::{parse_graphql_file, parse_prisma_file, parse_proto_file, parse_yaml_file};
    use crate::{validate_syntax, SymbolKind};
    use facet_core::AnchorScheme;

    #[test]
    fn parses_prisma_models_enums_relations_and_map() {
        let src = r#"
/// Billing invoice record
model Invoice {
  id        String        @id @default(uuid())
  userId    String
  status    InvoiceStatus @default(DRAFT)
  user      User          @relation(fields: [userId], references: [id])

  @@map("invoices")
}

enum InvoiceStatus {
  DRAFT
  PAID
  VOID
}
"#;
        let parsed = parse_prisma_file("prisma/schema.prisma", src).expect("prisma parse");
        let invoice = parsed
            .symbols
            .iter()
            .find(|s| s.anchor.selector() == "model:Invoice")
            .expect("model:Invoice");
        assert_eq!(invoice.kind, SymbolKind::SchemaModel);
        assert!(invoice.references.contains(&"InvoiceStatus".to_owned()));
        assert!(invoice.references.contains(&"User".to_owned()));
        assert!(invoice.enum_members.contains(&"status".to_owned()));
        assert!(parsed.table_refs.iter().any(|t| t.table_name == "invoices"));
        assert!(src[invoice.byte_span.clone()].contains("/// Billing invoice record"));

        let status = parsed
            .symbols
            .iter()
            .find(|s| s.anchor.selector() == "enum:InvoiceStatus")
            .expect("enum:InvoiceStatus");
        assert_eq!(status.kind, SymbolKind::Enum);
        assert_eq!(status.enum_members, vec!["DRAFT", "PAID", "VOID"]);
    }

    #[test]
    fn parses_graphql_sdl_operations_models_and_enums() {
        let src = r#"
enum RefundReason {
  DUPLICATE
  FRAUD
}

"""Refund payload with {braces} inside description"""
type Refund {
  id: ID!
  reason: RefundReason!
}

type Mutation {
  createRefund(paymentId: ID!, reason: RefundReason!): Refund!
  cancelRefund(id: ID!): Boolean!
}

extend type Mutation {
  retryRefund(id: ID!): Refund!
}
"#;
        let parsed = parse_graphql_file("api/schema.graphql", src).expect("graphql parse");
        let op = parsed
            .symbols
            .iter()
            .find(|s| s.anchor.selector() == "Mutation.createRefund")
            .expect("Mutation.createRefund");
        assert_eq!(op.kind, SymbolKind::ContractOperation);
        assert!(op.references.contains(&"Refund".to_owned()));
        assert!(op.references.contains(&"RefundReason".to_owned()));
        assert!(parsed
            .symbols
            .iter()
            .any(|s| s.anchor.selector() == "Mutation.cancelRefund"));
        assert!(parsed
            .symbols
            .iter()
            .any(|s| s.anchor.selector() == "Mutation.retryRefund"));
        assert!(parsed
            .symbols
            .iter()
            .any(|s| s.anchor.selector() == "enum:RefundReason" && s.enum_members.len() == 2));
        let refund = parsed
            .symbols
            .iter()
            .find(|s| s.anchor.selector() == "type:Refund")
            .expect("type:Refund");
        assert!(src[refund.byte_span.clone()].contains("\"\"\"Refund payload with {braces}"));
    }

    #[test]
    fn parses_protobuf_services_rpcs_messages_and_enums() {
        let src = r#"
syntax = "proto3";
import "common/money.proto";

// Enum with {brace} in comment
enum CurrencyCode {
  CURRENCY_UNSPECIFIED = 0;
  USD = 1;
  EUR = 2;
}

message CreateInvoiceRequest {
  string account_id = 1;
  CurrencyCode currency = 2;
  map<string, CurrencyCode> alt_currencies = 3;
}

message InvoiceResponse {
  string id = 1;
}

service BillingService {
  rpc CreateInvoice(CreateInvoiceRequest) returns (InvoiceResponse);
  rpc StreamInvoices(stream CreateInvoiceRequest) returns (stream InvoiceResponse);
}
"#;
        let parsed = parse_proto_file("proto/billing.proto", src).expect("proto parse");
        assert_eq!(parsed.imports.len(), 1);
        assert_eq!(parsed.imports[0].source, "common/money.proto");
        let rpc = parsed
            .symbols
            .iter()
            .find(|s| s.anchor.selector() == "rpc:BillingService.CreateInvoice")
            .expect("rpc");
        assert_eq!(rpc.kind, SymbolKind::ContractOperation);
        assert!(rpc.references.contains(&"CreateInvoiceRequest".to_owned()));
        assert!(rpc.references.contains(&"InvoiceResponse".to_owned()));

        let stream_rpc = parsed
            .symbols
            .iter()
            .find(|s| s.anchor.selector() == "rpc:BillingService.StreamInvoices")
            .expect("stream rpc");
        assert!(stream_rpc
            .references
            .contains(&"CreateInvoiceRequest".to_owned()));
        assert!(stream_rpc
            .references
            .contains(&"InvoiceResponse".to_owned()));

        let msg = parsed
            .symbols
            .iter()
            .find(|s| s.anchor.selector() == "message:CreateInvoiceRequest")
            .expect("message");
        assert!(msg.references.contains(&"CurrencyCode".to_owned()));
        assert_eq!(
            msg.enum_members,
            vec!["account_id", "currency", "alt_currencies"]
        );
    }

    #[test]
    fn parses_openapi_yaml_operations_and_schemas() {
        let src = r#"openapi: 3.1.0
info:
  title: Billing API
paths:
  /v1/payments/{id}/refunds:
    post:
      operationId: createRefund
      # $ref: '#/components/schemas/FakeCommentSchema'
      requestBody:
        content:
          application/json:
            schema:
              $ref: '#/components/schemas/CreateRefundInput'
      responses:
        '201':
          description: Created
components:
  schemas:
    CreateRefundInput:
      type: object
      properties:
        amountCents:
          type: integer
        currency:
          type: string
"#;
        let parsed = parse_yaml_file("openapi/billing.yaml", src).expect("openapi parse");
        let op = parsed
            .symbols
            .iter()
            .find(|s| s.anchor.selector() == "openapi:POST /v1/payments/:id/refunds")
            .expect("openapi op");
        assert_eq!(op.kind, SymbolKind::ContractOperation);
        assert!(op.references.contains(&"CreateRefundInput".to_owned()));
        assert!(op.references.contains(&"createRefund".to_owned()));
        assert!(
            !op.references.contains(&"FakeCommentSchema".to_owned()),
            "YAML comments must not produce false schema refs"
        );
        assert!(parsed
            .api_calls
            .iter()
            .any(|a| a.method == "POST" && a.path == "/v1/payments/:id/refunds"));

        let schema = parsed
            .symbols
            .iter()
            .find(|s| s.anchor.selector() == "schema:CreateRefundInput")
            .expect("schema");
        assert_eq!(schema.kind, SymbolKind::SchemaModel);
        assert_eq!(schema.enum_members, vec!["amountCents", "currency"]);
    }

    #[test]
    fn non_openapi_yaml_falls_back_and_validates_syntax() {
        let ok_yaml = "name: ci\non: [push]\njobs:\n  test:\n    runs-on: ubuntu-latest\n";
        let parsed = parse_yaml_file(".github/workflows/ci.yml", ok_yaml).expect("yaml fallback");
        assert_eq!(parsed.symbols.len(), 1);
        assert_eq!(parsed.symbols[0].anchor.selector(), "file");
        assert!(validate_syntax(".github/workflows/ci.yml", AnchorScheme::Yaml, ok_yaml).is_ok());
    }

    #[test]
    fn rejects_real_syntax_errors_across_schema_and_idl_grammars() {
        // Prisma: missing column type is valid brace-wise but invalid grammar-wise
        assert!(validate_syntax(
            "prisma/schema.prisma",
            AnchorScheme::Prisma,
            "model Invoice {\n  id\n}\n"
        )
        .is_err());

        // GraphQL: missing field type
        assert!(validate_syntax(
            "api/schema.graphql",
            AnchorScheme::Graphql,
            "type Refund {\n  id:\n}\n"
        )
        .is_err());

        // Protobuf: missing field number
        assert!(validate_syntax(
            "proto/billing.proto",
            AnchorScheme::Proto,
            "syntax = \"proto3\";\nmessage Foo {\n  string id = ;\n}\n"
        )
        .is_err());

        // YAML: unclosed flow sequence
        assert!(validate_syntax(
            "openapi/billing.yaml",
            AnchorScheme::Yaml,
            "openapi: [unclosed\n"
        )
        .is_err());
    }
}
