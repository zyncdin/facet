use facet_core::{AnchorScheme, AnchorUri, FacetError, StructuralHash};
use oxc_allocator::Allocator;
use oxc_ast::ast::{
    CallExpression, ClassElement, Declaration, ExportDefaultDeclarationKind, Expression,
    FunctionBody, ImportDeclarationSpecifier, ObjectExpression, ObjectPropertyKind, Statement,
    TSType, VariableDeclarationKind,
};
use oxc_parser::Parser;
use oxc_span::{GetSpan, SourceType};
use std::collections::BTreeSet;
use std::path::Path;

use crate::splice::attach_owned_doc_comments;
use crate::{
    ApiCallRef, EventRef, I18nKeyRef, ImportRecord, JobRef, MemberCallRef, ParsedFile,
    ParsedSymbol, RouteRegistration, SqlTableRef, SymbolKind,
};

struct TsParseCtx<'a> {
    rel_path: &'a str,
    scheme: AnchorScheme,
    source: &'a str,
    symbols: Vec<ParsedSymbol>,
    routes: Vec<RouteRegistration>,
    table_refs: Vec<SqlTableRef>,
    i18n_refs: Vec<I18nKeyRef>,
    event_refs: Vec<EventRef>,
    job_refs: Vec<JobRef>,
    api_calls: Vec<ApiCallRef>,
}

/// Parses a TypeScript / TSX / JavaScript / JSX source file via `oxc_parser`, extracting
/// addressable symbols (including per-handler chained route links, factory-returned service
/// methods, class methods, background job handlers, event schemas, and event consumers),
/// imports, HTTP routes, SQL/ORM refs, i18n keys, async event/job edges, UI-to-API calls,
/// member calls, enum members, and test blocks.
pub fn parse_ts_file(
    rel_path: &str,
    scheme: AnchorScheme,
    source: &str,
) -> Result<ParsedFile, FacetError> {
    let allocator = Allocator::default();
    let source_type = SourceType::from_path(Path::new(rel_path)).unwrap_or_else(|_| {
        if scheme == AnchorScheme::Ts {
            SourceType::ts()
        } else {
            SourceType::mjs()
        }
    });

    let ret = Parser::new(&allocator, source, source_type).parse();
    if !ret.errors.is_empty() {
        let msg = ret
            .errors
            .iter()
            .take(3)
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("; ");
        return Err(FacetError::ParseError {
            file: rel_path.to_owned(),
            reason: msg,
        });
    }

    let mut imports = Vec::new();
    let mut ctx = TsParseCtx {
        rel_path,
        scheme,
        source,
        symbols: Vec::new(),
        routes: Vec::new(),
        table_refs: Vec::new(),
        i18n_refs: Vec::new(),
        event_refs: Vec::new(),
        job_refs: Vec::new(),
        api_calls: Vec::new(),
    };

    let nextjs_route_path = derive_nextjs_app_route(rel_path);

    for stmt in &ret.program.body {
        match stmt {
            Statement::ImportDeclaration(imp) => {
                let mut specifiers = Vec::new();
                if let Some(specs) = &imp.specifiers {
                    for s in specs {
                        match s {
                            ImportDeclarationSpecifier::ImportSpecifier(named) => {
                                specifiers.push(named.local.name.as_str().to_owned());
                            }
                            ImportDeclarationSpecifier::ImportDefaultSpecifier(def) => {
                                specifiers.push(def.local.name.as_str().to_owned());
                            }
                            ImportDeclarationSpecifier::ImportNamespaceSpecifier(ns) => {
                                specifiers.push(ns.local.name.as_str().to_owned());
                            }
                        }
                    }
                }
                imports.push(ImportRecord {
                    source: imp.source.value.as_str().to_owned(),
                    specifiers,
                    is_type_only: imp.import_kind.is_type(),
                    byte_span: imp.span.start as usize..imp.span.end as usize,
                });
            }
            Statement::ExportNamedDeclaration(exp) => {
                if let Some(decl) = &exp.declaration {
                    extract_declaration(
                        &mut ctx,
                        decl,
                        true,
                        exp.span.start as usize..exp.span.end as usize,
                        nextjs_route_path.as_deref(),
                    )?;
                }
            }
            Statement::ExportDefaultDeclaration(exp) => {
                let span = attach_owned_doc_comments(source, exp.span.start as usize)
                    ..exp.span.end as usize;
                let name = match &exp.declaration {
                    ExportDefaultDeclarationKind::FunctionDeclaration(f) => {
                        f.id.as_ref()
                            .map_or_else(|| "default".to_owned(), |id| id.name.as_str().to_owned())
                    }
                    ExportDefaultDeclarationKind::ClassDeclaration(c) => {
                        c.id.as_ref()
                            .map_or_else(|| "default".to_owned(), |id| id.name.as_str().to_owned())
                    }
                    _ => "default".to_owned(),
                };
                let body_str = &source[span.clone()];
                let anchor = AnchorUri::new(scheme, rel_path, format!("export:{name}"))?;
                collect_body_links(&mut ctx, &anchor, body_str, true);
                let stub = build_ts_stub(body_str, SymbolKind::Function, true);
                ctx.symbols.push(ParsedSymbol {
                    anchor,
                    name,
                    kind: SymbolKind::Function,
                    exported: true,
                    byte_span: span,
                    hash: StructuralHash::from_str_content(body_str),
                    contract_hash: StructuralHash::from_str_content(&stub),
                    signature_stub: stub,
                    references: extract_identifier_tokens(body_str),
                    member_calls: extract_member_calls(body_str),
                    enum_members: Vec::new(),
                });
            }
            Statement::ExpressionStatement(expr_stmt) => {
                if let Expression::CallExpression(call) = &expr_stmt.expression {
                    extract_top_level_call(
                        &mut ctx,
                        call,
                        expr_stmt.span.start as usize..expr_stmt.span.end as usize,
                    )?;
                }
            }
            other => {
                if let Some(decl) = other.as_declaration() {
                    let s = other.span();
                    extract_declaration(
                        &mut ctx,
                        decl,
                        false,
                        s.start as usize..s.end as usize,
                        nextjs_route_path.as_deref(),
                    )?;
                }
            }
        }
    }

    Ok(ParsedFile {
        rel_path: rel_path.to_owned(),
        scheme,
        content_hash: StructuralHash::from_str_content(source),
        symbols: ctx.symbols,
        imports,
        routes: ctx.routes,
        table_refs: ctx.table_refs,
        i18n_refs: ctx.i18n_refs,
        event_refs: ctx.event_refs,
        job_refs: ctx.job_refs,
        api_calls: ctx.api_calls,
    })
}

/// Validates pure TypeScript/JS syntax via `oxc_parser` without allocating symbol graphs.
pub fn validate_ts_syntax(rel_path: &str, source: &str) -> Result<(), FacetError> {
    let allocator = Allocator::default();
    let source_type =
        SourceType::from_path(Path::new(rel_path)).unwrap_or_else(|_| SourceType::ts());
    let ret = Parser::new(&allocator, source, source_type).parse();
    if ret.errors.is_empty() {
        Ok(())
    } else {
        let msg = ret
            .errors
            .iter()
            .take(3)
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("; ");
        Err(FacetError::ParseError {
            file: rel_path.to_owned(),
            reason: msg,
        })
    }
}

fn extract_declaration(
    ctx: &mut TsParseCtx<'_>,
    decl: &Declaration<'_>,
    exported: bool,
    outer_span: std::ops::Range<usize>,
    nextjs_route: Option<&str>,
) -> Result<(), FacetError> {
    let span = attach_owned_doc_comments(ctx.source, outer_span.start)..outer_span.end;
    let body_str = &ctx.source[span.clone()];

    match decl {
        Declaration::FunctionDeclaration(func) => {
            if let Some(id) = &func.id {
                let name = id.name.as_str().to_owned();
                let anchor = AnchorUri::new(ctx.scheme, ctx.rel_path, &name)?;
                if let (Some(route_path), true) = (nextjs_route, is_http_method_name(&name)) {
                    ctx.routes.push(RouteRegistration {
                        method: name.clone(),
                        path: route_path.to_owned(),
                        handler_anchor: anchor.clone(),
                    });
                }

                let mut extracted_children = 0usize;
                if let Some(body) = &func.body {
                    if let Some(obj) = find_returned_object_literal(body) {
                        extracted_children = extract_object_entries(ctx, &name, exported, obj)?;
                    }
                }

                let mut extracted_sections = 0usize;
                if extracted_children == 0 {
                    let fn_sections =
                        crate::sections::extract_ts_function_sections(ctx.source, span.clone());
                    for sec in &fn_sections {
                        let sec_body = &ctx.source[sec.byte_span.clone()];
                        let sec_sel = format!("{name}::{}", sec.slug);
                        let sec_anchor = AnchorUri::new(ctx.scheme, ctx.rel_path, &sec_sel)?;
                        collect_body_links(ctx, &sec_anchor, sec_body, false);
                        let sec_stub = format!("// section {}: {}", sec.slug, sec.title);
                        ctx.symbols.push(ParsedSymbol {
                            anchor: sec_anchor,
                            name: sec_sel,
                            kind: SymbolKind::CodeSection,
                            exported,
                            byte_span: sec.byte_span.clone(),
                            hash: StructuralHash::from_str_content(sec_body),
                            contract_hash: StructuralHash::from_str_content(&sec_stub),
                            signature_stub: sec_stub,
                            references: extract_identifier_tokens(sec_body),
                            member_calls: extract_member_calls(sec_body),
                            enum_members: Vec::new(),
                        });
                        extracted_sections += 1;
                    }
                }

                if extracted_children == 0 && extracted_sections == 0 {
                    collect_body_links(ctx, &anchor, body_str, true);
                }

                let stub = if extracted_sections > 0 {
                    format!(
                        "{} /* {extracted_sections} procedural sections */",
                        build_ts_stub(body_str, SymbolKind::Function, exported)
                    )
                } else {
                    build_ts_stub(body_str, SymbolKind::Function, exported)
                };
                ctx.symbols.push(ParsedSymbol {
                    anchor,
                    name,
                    kind: SymbolKind::Function,
                    exported,
                    byte_span: span,
                    hash: StructuralHash::from_str_content(body_str),
                    contract_hash: StructuralHash::from_str_content(&stub),
                    signature_stub: stub.clone(),
                    references: if extracted_children == 0 && extracted_sections == 0 {
                        extract_identifier_tokens(body_str)
                    } else {
                        extract_identifier_tokens(&stub)
                    },
                    member_calls: if extracted_children == 0 && extracted_sections == 0 {
                        extract_member_calls(body_str)
                    } else {
                        Vec::new()
                    },
                    enum_members: Vec::new(),
                });
            }
        }
        Declaration::VariableDeclaration(var_decl) => {
            if let Some(first) = var_decl.declarations.first() {
                if let Some(id) = first.id.get_binding_identifier() {
                    let name = id.name.as_str().to_owned();
                    let kind = if matches!(var_decl.kind, VariableDeclarationKind::Const) {
                        if let Some(
                            Expression::ArrowFunctionExpression(_)
                            | Expression::FunctionExpression(_),
                        ) = &first.init
                        {
                            SymbolKind::Function
                        } else {
                            SymbolKind::Const
                        }
                    } else {
                        SymbolKind::Const
                    };
                    let anchor = AnchorUri::new(ctx.scheme, ctx.rel_path, &name)?;
                    if let (Some(route_path), true) = (nextjs_route, is_http_method_name(&name)) {
                        ctx.routes.push(RouteRegistration {
                            method: name.clone(),
                            path: route_path.to_owned(),
                            handler_anchor: anchor.clone(),
                        });
                    }

                    let mut chained_route_count = 0usize;
                    let mut extracted_children = 0usize;
                    let mut drizzle_kind: Option<SymbolKind> = None;
                    let mut drizzle_members: Vec<String> = Vec::new();
                    let mut drizzle_sql_table: Option<String> = None;
                    if let Some(init_expr) = &first.init {
                        let unwrapped = unwrap_expr(init_expr);
                        if let Expression::CallExpression(call) = unwrapped {
                            if let Some((dk, members, sql_tbl)) = extract_drizzle_definition(call) {
                                drizzle_kind = Some(dk);
                                drizzle_members = members;
                                drizzle_sql_table = sql_tbl;
                            } else {
                                chained_route_count =
                                    extract_chained_route_links(ctx, &name, exported, call)?;
                            }
                        } else if let Expression::ArrowFunctionExpression(arrow) = unwrapped {
                            if let Some(obj) = find_returned_object_literal(&arrow.body) {
                                extracted_children =
                                    extract_object_entries(ctx, &name, exported, obj)?;
                            }
                        } else if let Expression::ObjectExpression(obj) = unwrapped {
                            extracted_children = extract_object_entries(ctx, &name, exported, obj)?;
                        }
                    }

                    let final_kind = drizzle_kind.unwrap_or(kind);
                    if let Some(sql_tbl) = drizzle_sql_table {
                        ctx.table_refs.push(SqlTableRef {
                            from_anchor: anchor.clone(),
                            table_name: sql_tbl,
                        });
                    }

                    let mut extracted_sections = 0usize;
                    if chained_route_count == 0
                        && extracted_children == 0
                        && final_kind == SymbolKind::Function
                    {
                        let fn_sections =
                            crate::sections::extract_ts_function_sections(ctx.source, span.clone());
                        for sec in &fn_sections {
                            let sec_body = &ctx.source[sec.byte_span.clone()];
                            let sec_sel = format!("{name}::{}", sec.slug);
                            let sec_anchor = AnchorUri::new(ctx.scheme, ctx.rel_path, &sec_sel)?;
                            collect_body_links(ctx, &sec_anchor, sec_body, false);
                            let sec_stub = format!("// section {}: {}", sec.slug, sec.title);
                            ctx.symbols.push(ParsedSymbol {
                                anchor: sec_anchor,
                                name: sec_sel,
                                kind: SymbolKind::CodeSection,
                                exported,
                                byte_span: sec.byte_span.clone(),
                                hash: StructuralHash::from_str_content(sec_body),
                                contract_hash: StructuralHash::from_str_content(&sec_stub),
                                signature_stub: sec_stub,
                                references: extract_identifier_tokens(sec_body),
                                member_calls: extract_member_calls(sec_body),
                                enum_members: Vec::new(),
                            });
                            extracted_sections += 1;
                        }
                    }

                    let decomposed =
                        chained_route_count > 0 || extracted_children > 0 || extracted_sections > 0;
                    if !decomposed && drizzle_kind.is_none() {
                        collect_body_links(ctx, &anchor, body_str, true);
                    }

                    let stub = if chained_route_count > 0 {
                        let prefix = if exported { "export " } else { "" };
                        format!(
                            "{prefix}const {name} = /* {chained_route_count} chained routes */;"
                        )
                    } else if extracted_children > 0 {
                        let prefix = if exported { "export " } else { "" };
                        format!("{prefix}const {name} = /* {extracted_children} entries */;")
                    } else if drizzle_kind == Some(SymbolKind::SchemaModel) {
                        let prefix = if exported { "export " } else { "" };
                        format!(
                            "{prefix}const {name} = /* Drizzle table: {} columns */;",
                            drizzle_members.len()
                        )
                    } else if drizzle_kind == Some(SymbolKind::Enum) {
                        let prefix = if exported { "export " } else { "" };
                        format!(
                            "{prefix}const {name} = /* Drizzle enum: [{}] */;",
                            drizzle_members.join(", ")
                        )
                    } else {
                        build_ts_stub(body_str, final_kind, exported)
                    };

                    ctx.symbols.push(ParsedSymbol {
                        anchor,
                        name,
                        kind: final_kind,
                        exported,
                        byte_span: span,
                        hash: StructuralHash::from_str_content(body_str),
                        contract_hash: StructuralHash::from_str_content(&stub),
                        signature_stub: stub,
                        references: if decomposed {
                            Vec::new()
                        } else {
                            extract_identifier_tokens(body_str)
                        },
                        member_calls: if decomposed {
                            Vec::new()
                        } else {
                            extract_member_calls(body_str)
                        },
                        enum_members: drizzle_members,
                    });
                }
            }
        }
        Declaration::ClassDeclaration(cls) => {
            if let Some(id) = &cls.id {
                let name = id.name.as_str().to_owned();
                let anchor = AnchorUri::new(ctx.scheme, ctx.rel_path, &name)?;
                let mut extracted_methods = 0usize;
                for elem in &cls.body.body {
                    if let ClassElement::MethodDefinition(method_def) = elem {
                        if let Some(m_name) = method_def.key.static_name() {
                            let m_name = m_name.into_owned();
                            if m_name == "constructor" {
                                continue;
                            }
                            let m_span = attach_owned_doc_comments(
                                ctx.source,
                                method_def.span.start as usize,
                            )
                                ..method_def.span.end as usize;
                            let m_body = &ctx.source[m_span.clone()];
                            let m_anchor = AnchorUri::new(
                                ctx.scheme,
                                ctx.rel_path,
                                format!("{name}.{m_name}"),
                            )?;
                            collect_body_links(ctx, &m_anchor, m_body, true);
                            let m_stub = build_method_stub(m_body);
                            ctx.symbols.push(ParsedSymbol {
                                anchor: m_anchor,
                                name: m_name,
                                kind: SymbolKind::Method,
                                exported,
                                byte_span: m_span,
                                hash: StructuralHash::from_str_content(m_body),
                                contract_hash: StructuralHash::from_str_content(&m_stub),
                                signature_stub: m_stub,
                                references: extract_identifier_tokens(m_body),
                                member_calls: extract_member_calls(m_body),
                                enum_members: Vec::new(),
                            });
                            extracted_methods += 1;
                        }
                    }
                }
                if extracted_methods == 0 {
                    collect_body_links(ctx, &anchor, body_str, true);
                }
                let stub = build_ts_stub(body_str, SymbolKind::Class, exported);
                ctx.symbols.push(ParsedSymbol {
                    anchor,
                    name,
                    kind: SymbolKind::Class,
                    exported,
                    byte_span: span,
                    hash: StructuralHash::from_str_content(body_str),
                    contract_hash: StructuralHash::from_str_content(&stub),
                    signature_stub: stub,
                    references: if extracted_methods == 0 {
                        extract_identifier_tokens(body_str)
                    } else {
                        Vec::new()
                    },
                    member_calls: if extracted_methods == 0 {
                        extract_member_calls(body_str)
                    } else {
                        Vec::new()
                    },
                    enum_members: Vec::new(),
                });
            }
        }
        Declaration::TSInterfaceDeclaration(iface) => {
            let name = iface.id.name.as_str().to_owned();
            let anchor = AnchorUri::new(ctx.scheme, ctx.rel_path, &name)?;
            ctx.symbols.push(ParsedSymbol {
                anchor,
                name,
                kind: SymbolKind::Interface,
                exported,
                byte_span: span,
                hash: StructuralHash::from_str_content(body_str),
                contract_hash: StructuralHash::from_str_content(body_str),
                signature_stub: body_str.to_owned(),
                references: extract_identifier_tokens(body_str),
                member_calls: Vec::new(),
                enum_members: Vec::new(),
            });
        }
        Declaration::TSTypeAliasDeclaration(alias) => {
            let name = alias.id.name.as_str().to_owned();
            let anchor = AnchorUri::new(ctx.scheme, ctx.rel_path, &name)?;
            let enum_members = extract_union_string_literals(&alias.type_annotation);
            let kind = if enum_members.is_empty() {
                SymbolKind::TypeAlias
            } else {
                SymbolKind::Enum
            };
            ctx.symbols.push(ParsedSymbol {
                anchor,
                name,
                kind,
                exported,
                byte_span: span,
                hash: StructuralHash::from_str_content(body_str),
                contract_hash: StructuralHash::from_str_content(body_str),
                signature_stub: body_str.to_owned(),
                references: extract_identifier_tokens(body_str),
                member_calls: Vec::new(),
                enum_members,
            });
        }
        Declaration::TSEnumDeclaration(ts_enum) => {
            let name = ts_enum.id.name.as_str().to_owned();
            let anchor = AnchorUri::new(ctx.scheme, ctx.rel_path, &name)?;
            let members: Vec<String> = ts_enum
                .members
                .iter()
                .map(|m| m.id.static_name().as_str().to_owned())
                .collect();
            ctx.symbols.push(ParsedSymbol {
                anchor,
                name,
                kind: SymbolKind::Enum,
                exported,
                byte_span: span,
                hash: StructuralHash::from_str_content(body_str),
                contract_hash: StructuralHash::from_str_content(body_str),
                signature_stub: body_str.to_owned(),
                references: extract_identifier_tokens(body_str),
                member_calls: Vec::new(),
                enum_members: members,
            });
        }
        _ => {}
    }

    Ok(())
}

/// Walks a fluent chained router builder (`moduleRoutes(...).get('/a', ...).delete('/b', ...)`)
/// and emits each individual HTTP route link as its own spliceable CST anchor.
fn extract_chained_route_links(
    ctx: &mut TsParseCtx<'_>,
    parent_name: &str,
    exported: bool,
    outer_call: &CallExpression<'_>,
) -> Result<usize, FacetError> {
    let mut links: Vec<(String, String, std::ops::Range<usize>)> = Vec::new();
    let mut cur_expr: Option<&Expression<'_>> = None;
    let mut first_call = Some(outer_call);

    loop {
        let call = if let Some(c) = first_call.take() {
            c
        } else if let Some(expr) = cur_expr.take() {
            match unwrap_expr(expr) {
                Expression::CallExpression(c) => c,
                _ => break,
            }
        } else {
            break;
        };

        let Some(member) = call.callee.as_member_expression() else {
            break;
        };
        let obj_end = member.object().span().end as usize;
        if let Some(prop_name) = member.static_property_name() {
            let upper = prop_name.to_ascii_uppercase();
            if is_http_method_name(&upper) {
                if let Some(route_path) = call.arguments.first().and_then(|a| {
                    a.as_expression().and_then(|e| match unwrap_expr(e) {
                        Expression::StringLiteral(s) => Some(s.value.as_str().to_owned()),
                        _ => None,
                    })
                }) {
                    if route_path.starts_with('/') {
                        let dot_start = ctx.source[obj_end..call.span.end as usize]
                            .find('.')
                            .map_or(obj_end, |rel| obj_end + rel);
                        let link_span = dot_start..call.span.end as usize;
                        links.push((upper, route_path, link_span));
                    }
                }
            }
        }

        cur_expr = Some(member.object());
    }

    if links.is_empty() {
        return Ok(0);
    }

    links.reverse();
    let mut seen_selectors = BTreeSet::new();
    let mut emitted = 0usize;

    for (method, route_path, link_span) in links {
        if link_span.start >= link_span.end || link_span.end > ctx.source.len() {
            continue;
        }
        let base_selector = format!("{parent_name}[{method} {route_path}]");
        let selector = if seen_selectors.insert(base_selector.clone()) {
            base_selector
        } else {
            format!("{parent_name}[{method} {route_path} @{}]", link_span.start)
        };
        let link_body = &ctx.source[link_span.clone()];
        let anchor = AnchorUri::new(ctx.scheme, ctx.rel_path, &selector)?;

        collect_body_links(ctx, &anchor, link_body, false);
        ctx.routes.push(RouteRegistration {
            method: method.clone(),
            path: route_path.clone(),
            handler_anchor: anchor.clone(),
        });

        let stub = format!(
            ".{}({route_path:?}, /* handler */)",
            method.to_ascii_lowercase()
        );
        ctx.symbols.push(ParsedSymbol {
            anchor,
            name: format!("{method} {route_path}"),
            kind: SymbolKind::Method,
            exported,
            byte_span: link_span,
            hash: StructuralHash::from_str_content(link_body),
            contract_hash: StructuralHash::from_str_content(&stub),
            signature_stub: stub,
            references: extract_identifier_tokens(link_body),
            member_calls: extract_member_calls(link_body),
            enum_members: Vec::new(),
        });
        emitted += 1;
    }

    Ok(emitted)
}

fn find_returned_object_literal<'a>(
    body: &'a FunctionBody<'a>,
) -> Option<&'a ObjectExpression<'a>> {
    if body.statements.len() == 1 {
        if let Statement::ExpressionStatement(es) = &body.statements[0] {
            if let Expression::ObjectExpression(obj) = unwrap_expr(&es.expression) {
                return Some(obj);
            }
        }
    }
    for stmt in body.statements.iter().rev() {
        if let Statement::ReturnStatement(ret) = stmt {
            if let Some(arg) = &ret.argument {
                if let Expression::ObjectExpression(obj) = unwrap_expr(arg) {
                    return Some(obj);
                }
            }
        }
    }
    None
}

enum ObjectEntryKind {
    Method,
    JobHandler,
    EventConsumer,
    EventSchema,
}

/// Decomposes object-literal maps & factory-returned service objects into fine-grained CST anchors:
/// - Service methods (`createAccountsService.deleteTaxId`)
/// - Background job handlers (`job:billing.tax-id-verify`)
/// - Async event consumers (`consumer:tenancy.tenant.deleted`)
/// - Domain event schemas (`event:billing.account.updated`)
fn extract_object_entries(
    ctx: &mut TsParseCtx<'_>,
    owner_name: &str,
    exported: bool,
    obj: &ObjectExpression<'_>,
) -> Result<usize, FacetError> {
    let mut entries: Vec<(String, ObjectEntryKind, oxc_span::Span)> = Vec::new();
    for prop_kind in &obj.properties {
        let ObjectPropertyKind::ObjectProperty(prop) = prop_kind else {
            continue;
        };
        let Some(prop_name) = prop.key.static_name().map(std::borrow::Cow::into_owned) else {
            continue;
        };
        let val = unwrap_expr(&prop.value);
        if prop.method
            || matches!(
                val,
                Expression::FunctionExpression(_) | Expression::ArrowFunctionExpression(_)
            )
        {
            entries.push((prop_name, ObjectEntryKind::Method, prop.span));
        } else if let Expression::CallExpression(call) = val {
            if let Some(kind) = classify_handler_call(call, &prop_name) {
                entries.push((prop_name, kind, prop.span));
            }
        }
    }

    if entries.is_empty() {
        return Ok(0);
    }

    let mut emitted = 0usize;
    for (entry_name, entry_kind, span) in entries {
        let m_span = attach_owned_doc_comments(ctx.source, span.start as usize)..span.end as usize;
        if m_span.start >= m_span.end || m_span.end > ctx.source.len() {
            continue;
        }
        let m_body = &ctx.source[m_span.clone()];
        let (selector, sym_kind, stub) = match entry_kind {
            ObjectEntryKind::Method => (
                format!("{owner_name}.{entry_name}"),
                SymbolKind::Method,
                build_method_stub(m_body),
            ),
            ObjectEntryKind::JobHandler => (
                format!("job:{entry_name}"),
                SymbolKind::JobHandler,
                format!("job({entry_name:?}, /* handler */)"),
            ),
            ObjectEntryKind::EventConsumer => (
                format!("consumer:{entry_name}"),
                SymbolKind::EventConsumer,
                format!("consumer({entry_name:?}, /* handler */)"),
            ),
            ObjectEntryKind::EventSchema => (
                format!("event:{entry_name}"),
                SymbolKind::EventSchema,
                m_body.to_owned(),
            ),
        };
        let anchor = AnchorUri::new(ctx.scheme, ctx.rel_path, &selector)?;

        if matches!(entry_kind, ObjectEntryKind::EventConsumer) {
            ctx.event_refs.push(EventRef {
                from_anchor: anchor.clone(),
                event_name: entry_name.clone(),
                is_publish: false,
            });
        }
        if !matches!(entry_kind, ObjectEntryKind::EventSchema) {
            collect_body_links(ctx, &anchor, m_body, true);
        }

        ctx.symbols.push(ParsedSymbol {
            anchor,
            name: entry_name,
            kind: sym_kind,
            exported,
            byte_span: m_span,
            hash: StructuralHash::from_str_content(m_body),
            contract_hash: StructuralHash::from_str_content(&stub),
            signature_stub: stub,
            references: extract_identifier_tokens(m_body),
            member_calls: if matches!(entry_kind, ObjectEntryKind::EventSchema) {
                Vec::new()
            } else {
                extract_member_calls(m_body)
            },
            enum_members: Vec::new(),
        });
        emitted += 1;
    }

    Ok(emitted)
}

fn classify_handler_call(call: &CallExpression<'_>, prop_key: &str) -> Option<ObjectEntryKind> {
    match &call.callee {
        Expression::Identifier(id) => match id.name.as_str() {
            "job" | "operation" | "defineJob" | "task" => Some(ObjectEntryKind::JobHandler),
            "consumerOf" | "onEvent" | "eventConsumer" => Some(ObjectEntryKind::EventConsumer),
            "defineEvent" => is_dotted_key(prop_key).then_some(ObjectEntryKind::EventSchema),
            _ => None,
        },
        _ => {
            if let Some(member) = call.callee.as_member_expression() {
                if let Some(prop) = member.static_property_name() {
                    if matches!(prop, "v" | "version" | "event") && is_dotted_key(prop_key) {
                        return Some(ObjectEntryKind::EventSchema);
                    }
                    if matches!(prop, "createFunction" | "defineJob" | "task") {
                        return Some(ObjectEntryKind::JobHandler);
                    }
                }
            }
            None
        }
    }
}

fn unwrap_expr<'a>(mut expr: &'a Expression<'a>) -> &'a Expression<'a> {
    loop {
        match expr {
            Expression::ParenthesizedExpression(p) => expr = &p.expression,
            Expression::TSAsExpression(a) => expr = &a.expression,
            Expression::TSSatisfiesExpression(s) => expr = &s.expression,
            Expression::TSNonNullExpression(n) => expr = &n.expression,
            _ => return expr,
        }
    }
}

fn extract_top_level_call(
    ctx: &mut TsParseCtx<'_>,
    call: &CallExpression<'_>,
    outer_span: std::ops::Range<usize>,
) -> Result<(), FacetError> {
    let span = attach_owned_doc_comments(ctx.source, outer_span.start)..outer_span.end;
    let body_str = &ctx.source[span.clone()];

    if let Expression::Identifier(ident) = &call.callee {
        let callee_name = ident.name.as_str();
        if matches!(callee_name, "it" | "test" | "describe") {
            let test_label = call
                .arguments
                .first()
                .and_then(|arg| arg.as_expression())
                .and_then(|e| match e {
                    Expression::StringLiteral(s) => Some(s.value.as_str().to_owned()),
                    _ => None,
                })
                .unwrap_or_else(|| format!("line_{}", outer_span.start));
            let slug = sanitize_selector(&test_label);
            let anchor = AnchorUri::new(ctx.scheme, ctx.rel_path, format!("test:{slug}"))?;
            collect_body_links(ctx, &anchor, body_str, false);
            ctx.symbols.push(ParsedSymbol {
                anchor,
                name: test_label,
                kind: SymbolKind::TestCase,
                exported: false,
                byte_span: span,
                hash: StructuralHash::from_str_content(body_str),
                contract_hash: StructuralHash::from_str_content(body_str),
                signature_stub: format!("{callee_name}({slug:?}, ...)"),
                references: extract_identifier_tokens(body_str),
                member_calls: extract_member_calls(body_str),
                enum_members: Vec::new(),
            });
            return Ok(());
        }
    }

    if let Some(member) = call.callee.as_member_expression() {
        if let Some(prop_name) = member.static_property_name() {
            let upper = prop_name.to_ascii_uppercase();
            if is_http_method_name(&upper) {
                if let Some(route_path) = call.arguments.first().and_then(|a| {
                    a.as_expression().and_then(|e| match e {
                        Expression::StringLiteral(s) => Some(s.value.as_str().to_owned()),
                        _ => None,
                    })
                }) {
                    if let Some(handler_ident) = call.arguments.get(1).and_then(|a| {
                        a.as_expression().and_then(|e| match e {
                            Expression::Identifier(id) => Some(id.name.as_str().to_owned()),
                            _ => None,
                        })
                    }) {
                        let handler_anchor =
                            AnchorUri::new(ctx.scheme, ctx.rel_path, &handler_ident)?;
                        ctx.routes.push(RouteRegistration {
                            method: upper,
                            path: route_path,
                            handler_anchor,
                        });
                        return Ok(());
                    }
                }
            }
        }
    }

    let _ = extract_chained_route_links(ctx, "router", true, call)?;
    Ok(())
}

fn extract_union_string_literals(ty: &TSType<'_>) -> Vec<String> {
    let mut members = Vec::new();
    if let TSType::TSUnionType(union) = ty {
        for member in &union.types {
            if let TSType::TSLiteralType(lit) = member {
                if let oxc_ast::ast::TSLiteral::StringLiteral(s) = &lit.literal {
                    members.push(s.value.as_str().to_owned());
                }
            }
        }
    }
    members
}

/// Splits `text` into its leading comments (with the whitespace after each) and the rest.
fn split_leading_comments(text: &str) -> (&str, &str) {
    let mut rest = text;
    loop {
        let trimmed = rest.trim_start();
        let after_comment = if trimmed.starts_with("/*") {
            trimmed.find("*/").map(|end| &trimmed[end + 2..])
        } else if trimmed.starts_with("//") {
            Some(trimmed.find('\n').map_or("", |end| &trimmed[end..]))
        } else {
            None
        };
        match after_comment {
            Some(after) => rest = after,
            None => {
                let comments_len = text.len() - trimmed.len();
                return text.split_at(comments_len);
            }
        }
    }
}

fn build_ts_stub(body_str: &str, kind: SymbolKind, exported: bool) -> String {
    match kind {
        SymbolKind::Interface | SymbolKind::TypeAlias | SymbolKind::Enum | SymbolKind::Const => {
            body_str.to_owned()
        }
        SymbolKind::Function => {
            if let Some(body_open) = find_function_body_brace(body_str) {
                // An owned doc comment stays above the declaration it documents.
                let (comment, declaration) = split_leading_comments(&body_str[..body_open]);
                let header = declaration.trim_end();
                let header = header
                    .strip_prefix("export ")
                    .unwrap_or(header)
                    .strip_prefix("async ")
                    .unwrap_or_else(|| header.strip_prefix("export ").unwrap_or(header));
                let prefix = if exported {
                    "export declare "
                } else {
                    "declare "
                };
                format!("{comment}{prefix}{header};")
            } else {
                body_str.to_owned()
            }
        }
        SymbolKind::Class => {
            if let Some(open) = body_str.find('{') {
                format!("{}{{ /* ... */ }}", &body_str[..open])
            } else {
                body_str.to_owned()
            }
        }
        _ => body_str.to_owned(),
    }
}

fn build_method_stub(body_str: &str) -> String {
    if let Some(body_open) = find_function_body_brace(body_str) {
        format!("{};", body_str[..body_open].trim_end())
    } else {
        body_str
            .lines()
            .next()
            .unwrap_or(body_str)
            .trim()
            .to_owned()
    }
}

fn find_function_body_brace(src: &str) -> Option<usize> {
    let mut paren_depth: i32 = 0;
    let mut angle_depth: i32 = 0;
    let mut seen_params = false;
    let bytes = src.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'(' => {
                paren_depth += 1;
                seen_params = true;
            }
            b')' => {
                paren_depth = (paren_depth - 1).max(0);
            }
            b'<' if paren_depth == 0 => angle_depth += 1,
            b'>' if paren_depth == 0 => angle_depth = (angle_depth - 1).max(0),
            b'{' if seen_params && paren_depth == 0 && angle_depth == 0 => return Some(i),
            _ => {}
        }
        i += 1;
    }
    None
}

fn collect_body_links(
    ctx: &mut TsParseCtx<'_>,
    from: &AnchorUri,
    body: &str,
    scan_inline_routes: bool,
) {
    // 1. ORM query builders: Kysely, Drizzle, Prisma, Knex, TypeORM.
    let mut seen_tables = BTreeSet::new();
    for pattern in [
        "insertInto(",
        "selectFrom(",
        "updateTable(",
        "deleteFrom(",
        "innerJoin(",
        "leftJoin(",
        "pgTable(",
        "mysqlTable(",
        "sqliteTable(",
    ] {
        for literal in extract_first_string_arg_after(body, pattern) {
            if seen_tables.insert(literal.clone()) {
                ctx.table_refs.push(SqlTableRef {
                    from_anchor: from.clone(),
                    table_name: literal,
                });
            }
        }
    }
    // 1b. Prisma client calls (`prisma.invoice.create(...)`, `tx.taxId.delete(...)`) and
    //     Drizzle typed builders (`db.select().from(invoices)`, `db.insert(invoices)`, `db.query.invoices.findMany(...)`).
    for model_name in extract_prisma_and_drizzle_table_refs(body) {
        if seen_tables.insert(model_name.clone()) {
            ctx.table_refs.push(SqlTableRef {
                from_anchor: from.clone(),
                table_name: model_name,
            });
        }
    }

    // 2. i18n & typed domain error keys.
    let mut seen_i18n = BTreeSet::new();
    for pattern in ["t(", "ValidationError(", "ProblemDetails(", "Error("] {
        for literal in extract_first_string_arg_after(body, pattern) {
            if is_dotted_key(&literal) && seen_i18n.insert(literal.clone()) {
                ctx.i18n_refs.push(I18nKeyRef {
                    from_anchor: from.clone(),
                    key: literal,
                });
            }
        }
    }
    for literal in extract_all_string_args_in_call(body, "routeErrors(") {
        if is_dotted_key(&literal) && seen_i18n.insert(literal.clone()) {
            ctx.i18n_refs.push(I18nKeyRef {
                from_anchor: from.clone(),
                key: literal,
            });
        }
    }
    for literal in extract_first_string_arg_after(body, "permission:") {
        if is_dotted_key(&literal) && seen_i18n.insert(literal.clone()) {
            ctx.i18n_refs.push(I18nKeyRef {
                from_anchor: from.clone(),
                key: literal,
            });
        }
    }

    // 3. Async domain event publications (`events.publish(trx, 'billing.account.updated', ...)` / `emit(...)`).
    let mut seen_events = BTreeSet::new();
    for pat in ["events.publish(", ".publish(", ".emit(", "publishEvent("] {
        for literal in extract_first_dotted_string_in_call(body, pat) {
            if seen_events.insert(literal.clone()) {
                ctx.event_refs.push(EventRef {
                    from_anchor: from.clone(),
                    event_name: literal,
                    is_publish: true,
                });
            }
        }
    }

    // 4. Background job / queue enqueues (`enqueueJob('billing.tax-id-verify', ...)`, `queue.add(...)`, `tasks.trigger(...)`).
    let mut seen_jobs = BTreeSet::new();
    for pat in [
        "enqueueJob(",
        "jobs.enqueue(",
        "queue.add(",
        "tasks.trigger(",
        "enqueue(",
    ] {
        for literal in extract_first_string_arg_after(body, pat) {
            if is_dotted_key(&literal) && seen_jobs.insert(literal.clone()) {
                ctx.job_refs.push(JobRef {
                    from_anchor: from.clone(),
                    job_name: literal,
                });
            }
        }
    }

    // 5. Outbound UI-to-API / client calls (`fetch('/v1/...')`, `serverApi.post('/...')`,
    //    Eden Treaty chains `client.console.subscription.cancel.post(...)`, and explicit
    //    HTTP route annotations like `POST /v1/console/billing/subscription/cancel`).
    let mut seen_api = BTreeSet::new();
    for (method, path) in extract_outbound_api_calls(body) {
        if seen_api.insert((method.clone(), path.clone())) {
            ctx.api_calls.push(ApiCallRef {
                from_anchor: from.clone(),
                method,
                path,
            });
        }
    }

    // 6. Inline fluent route annotations inside server route factories (skip UI client files so
    //    `client.console.x.post(...)` is not misclassified as a server route registration).
    let is_ui_client_file = ctx.rel_path.contains("/ui/")
        || ctx.rel_path.starts_with("ui/")
        || ctx.rel_path.ends_with(".tsx")
        || ctx.rel_path.ends_with(".jsx");
    if scan_inline_routes && !is_ui_client_file {
        for (pat, method) in [
            (".get(", "GET"),
            (".post(", "POST"),
            (".put(", "PUT"),
            (".patch(", "PATCH"),
            (".delete(", "DELETE"),
        ] {
            for route in extract_first_string_arg_after(body, pat) {
                if route.starts_with('/') {
                    ctx.routes.push(RouteRegistration {
                        method: method.to_owned(),
                        path: route,
                        handler_anchor: from.clone(),
                    });
                }
            }
        }
    }
}

/// Extracts outbound UI/client HTTP API calls from `fetch(...)`, `serverApi.*(...)`,
/// Eden Treaty proxy chains (`client.admin.plans({ id }).archive.post(...)`), and
/// JSDoc/endpoint route annotations (`POST /v1/admin/billing/plans/:id/archive`).
fn extract_outbound_api_calls(body: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();

    // 1. Explicit `fetch('/v1/...')` and `serverApi.get('/...')` / `api.post('/...')`.
    for (pat, method) in [
        ("fetch(", "GET"),
        ("serverApi.get(", "GET"),
        ("serverApi.post(", "POST"),
        ("serverApi.put(", "PUT"),
        ("serverApi.patch(", "PATCH"),
        ("serverApi.delete(", "DELETE"),
        ("api.get(", "GET"),
        ("api.post(", "POST"),
        ("api.put(", "PUT"),
        ("api.patch(", "PATCH"),
        ("api.delete(", "DELETE"),
    ] {
        for path in extract_first_string_arg_after(body, pat) {
            if path.starts_with('/') {
                out.push((method.to_owned(), path));
            }
        }
    }

    // 2. Explicit `METHOD /v1/...` or `METHOD /api/...` references (e.g. JSDoc & server actions).
    for method in ["GET", "POST", "PUT", "PATCH", "DELETE"] {
        let needle = format!("{method} /");
        let mut offset = 0usize;
        while let Some(pos) = body[offset..].find(&needle) {
            let abs = offset + pos;
            let path_start = abs + method.len() + 1;
            let path: String = body[path_start..]
                .chars()
                .take_while(|c| {
                    c.is_ascii_alphanumeric() || matches!(*c, '/' | '-' | '_' | ':' | '.')
                })
                .collect();
            if path.len() > 1 {
                out.push((method.to_owned(), path));
            }
            offset = path_start;
        }
    }

    // 3. Eden Treaty typed proxy chains (`client.console.subscription.cancel.post(` or
    //    `client.admin.payments({ id: x }).refunds.post(` -> `POST /payments/:id/refunds`).
    let mut offset = 0usize;
    while let Some(pos) = body[offset..].find("client.") {
        let start = offset + pos + "client.".len();
        if let Some((method, path)) = parse_eden_chain(&body[start..]) {
            out.push((method, path));
        }
        offset = start;
    }

    out
}

fn parse_eden_chain(rest: &str) -> Option<(String, String)> {
    let bytes = rest.as_bytes();
    let mut i = 0usize;
    let mut segments: Vec<String> = Vec::new();
    let mut method: Option<String> = None;

    while i < bytes.len() && segments.len() < 12 {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let seg_start = i;
        while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
            i += 1;
        }
        if i == seg_start {
            break;
        }
        let seg = &rest[seg_start..i];
        let upper = seg.to_ascii_uppercase();
        if is_http_method_name(&upper) && bytes.get(i) == Some(&b'(') {
            method = Some(upper);
            break;
        }
        // Skip surface prefix (`console`, `admin`, `public`) so `/subscription/cancel` matches backend routes!
        if !(segments.is_empty() && matches!(seg, "console" | "admin" | "public" | "api")) {
            segments.push(seg.to_owned());
        }
        // Handle dynamic path parameter `({ id: planId })` -> `/:id`!
        if bytes.get(i) == Some(&b'(') {
            let mut depth = 1usize;
            let param_start = i + 1;
            i += 1;
            while i < bytes.len() && depth > 0 {
                match bytes[i] {
                    b'(' => depth += 1,
                    b')' => depth -= 1,
                    _ => {}
                }
                i += 1;
            }
            let inner = &rest[param_start..i.saturating_sub(1)];
            if let Some(param_name) = extract_param_key_from_object(inner) {
                segments.push(format!(":{param_name}"));
            }
        }
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if bytes.get(i) == Some(&b'.') {
            i += 1;
        } else {
            break;
        }
    }

    let m = method?;
    if segments.is_empty() {
        return None;
    }
    Some((m, format!("/{}", segments.join("/"))))
}

fn extract_param_key_from_object(inner: &str) -> Option<String> {
    let trimmed = inner.trim().trim_start_matches('{').trim();
    let key: String = trimmed
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    (!key.is_empty()).then_some(key)
}

fn extract_first_dotted_string_in_call(haystack: &str, call_prefix: &str) -> Vec<String> {
    let mut results = Vec::new();
    let mut offset = 0usize;
    while let Some(pos) = haystack[offset..].find(call_prefix) {
        let start = offset + pos + call_prefix.len();
        let bytes = haystack.as_bytes();
        let mut i = start;
        let mut depth = 1usize;
        // Scan up to the first 2 arguments (before nested `{ payload }` object).
        while i < bytes.len() && depth > 0 {
            match bytes[i] {
                b'{' => break,
                b'(' => depth += 1,
                b')' => depth -= 1,
                b'\'' | b'"' => {
                    let quote = bytes[i];
                    let lit_start = i + 1;
                    i += 1;
                    while i < bytes.len() && bytes[i] != quote {
                        if bytes[i] == b'\\' {
                            i += 1;
                        }
                        i += 1;
                    }
                    if i < bytes.len() {
                        let val = &haystack[lit_start..i];
                        if is_dotted_key(val) {
                            results.push(val.to_owned());
                            break;
                        }
                    }
                }
                _ => {}
            }
            i += 1;
        }
        offset = start;
    }
    results
}

fn is_dotted_key(s: &str) -> bool {
    s.contains('.')
        && !s.contains(' ')
        && !s.contains('/')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn extract_all_string_args_in_call(haystack: &str, call_prefix: &str) -> Vec<String> {
    let mut results = Vec::new();
    let mut offset = 0usize;
    while let Some(pos) = haystack[offset..].find(call_prefix) {
        let start = offset + pos + call_prefix.len();
        let bytes = haystack.as_bytes();
        let mut i = start;
        let mut depth = 1usize;
        while i < bytes.len() && depth > 0 {
            match bytes[i] {
                b'(' => depth += 1,
                b')' => depth -= 1,
                b'\'' | b'"' => {
                    let quote = bytes[i];
                    let lit_start = i + 1;
                    i += 1;
                    while i < bytes.len() && bytes[i] != quote {
                        if bytes[i] == b'\\' {
                            i += 1;
                        }
                        i += 1;
                    }
                    if i < bytes.len() {
                        let val = &haystack[lit_start..i];
                        if !val.is_empty() && !val.contains('\n') {
                            results.push(val.to_owned());
                        }
                    }
                }
                _ => {}
            }
            i += 1;
        }
        offset = start;
    }
    results
}

fn extract_first_string_arg_after(haystack: &str, needle: &str) -> Vec<String> {
    let mut results = Vec::new();
    let mut offset = 0;
    while let Some(pos) = haystack[offset..].find(needle) {
        let abs = offset + pos;
        if needle == "t(" && abs > 0 {
            let prev = haystack.as_bytes()[abs - 1];
            if prev.is_ascii_alphanumeric() || prev == b'_' {
                offset = abs + needle.len();
                continue;
            }
        }
        let after = haystack[abs + needle.len()..].trim_start();
        if let Some(quote) = after.bytes().next().filter(|&b| b == b'"' || b == b'\'') {
            if let Some(end) = after[1..].find(quote as char) {
                let val = &after[1..1 + end];
                if !val.is_empty() && !val.contains('\n') {
                    results.push(val.to_owned());
                }
            }
        }
        offset = abs + needle.len();
    }
    results
}

fn extract_member_calls(body: &str) -> Vec<MemberCallRef> {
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
                if after < bytes.len() && (bytes[after] == b'(' || bytes[after] == b'<') {
                    let method = &body[m_start..m_end];
                    if method.len() >= 3 && !is_builtin_member_method(method) {
                        let mut r_end = i;
                        while r_end > 0 && bytes[r_end - 1].is_ascii_whitespace() {
                            r_end -= 1;
                        }
                        if r_end > 0 && bytes[r_end - 1] == b'?' {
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
                            if matches!(recv, "this" | "self" | "await" | "return") {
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

fn is_builtin_member_method(name: &str) -> bool {
    matches!(
        name,
        "map"
            | "filter"
            | "reduce"
            | "forEach"
            | "find"
            | "some"
            | "every"
            | "includes"
            | "push"
            | "pop"
            | "slice"
            | "splice"
            | "concat"
            | "join"
            | "split"
            | "trim"
            | "trimStart"
            | "trimEnd"
            | "replace"
            | "startsWith"
            | "endsWith"
            | "toLowerCase"
            | "toUpperCase"
            | "toString"
            | "toISOString"
            | "valueOf"
            | "keys"
            | "values"
            | "entries"
            | "get"
            | "set"
            | "has"
            | "add"
            | "delete"
            | "clear"
            | "then"
            | "catch"
            | "finally"
            | "resolve"
            | "reject"
            | "all"
            | "stringify"
            | "parse"
            | "log"
            | "warn"
            | "error"
            | "info"
            | "debug"
            | "select"
            | "selectAll"
            | "selectFrom"
            | "insertInto"
            | "updateTable"
            | "deleteFrom"
            | "where"
            | "orderBy"
            | "limit"
            | "offset"
            | "returning"
            | "returningAll"
            | "execute"
            | "executeTakeFirst"
            | "executeTakeFirstOrThrow"
            | "withContext"
            | "nullable"
            | "optional"
            | "string"
            | "number"
            | "boolean"
            | "object"
            | "strictObject"
            | "array"
            | "enum"
            | "uuid"
            | "email"
            | "min"
            | "max"
            | "int"
            | "nonnegative"
            | "extend"
            | "post"
            | "put"
            | "patch"
            | "test"
            | "match"
            | "exec"
    )
}

fn extract_identifier_tokens(body: &str) -> Vec<String> {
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
            {
                if !is_ts_keyword(&cur) {
                    set.insert(std::mem::take(&mut cur));
                } else {
                    cur.clear();
                }
            } else {
                cur.clear();
            }
        }
    }
    if cur.len() >= 2 && !is_ts_keyword(&cur) {
        set.insert(cur);
    }
    set.into_iter().collect()
}

fn is_ts_keyword(s: &str) -> bool {
    matches!(
        s,
        "const"
            | "let"
            | "var"
            | "function"
            | "async"
            | "await"
            | "return"
            | "export"
            | "import"
            | "from"
            | "type"
            | "interface"
            | "enum"
            | "class"
            | "new"
            | "if"
            | "else"
            | "for"
            | "while"
            | "switch"
            | "case"
            | "default"
            | "break"
            | "throw"
            | "try"
            | "catch"
            | "true"
            | "false"
            | "null"
            | "undefined"
            | "string"
            | "number"
            | "boolean"
            | "void"
            | "Promise"
    )
}

fn is_http_method_name(name: &str) -> bool {
    matches!(
        name,
        "GET" | "POST" | "PUT" | "PATCH" | "DELETE" | "OPTIONS" | "HEAD"
    )
}

fn derive_nextjs_app_route(rel_path: &str) -> Option<String> {
    let norm = rel_path.replace('\\', "/");
    let stripped = norm
        .strip_suffix("/route.ts")
        .or_else(|| norm.strip_suffix("/route.js"))?;
    let idx = stripped.find("/app/").map(|i| i + 4).or_else(|| {
        if stripped.starts_with("app/") {
            Some(3)
        } else {
            None
        }
    })?;
    let route = &stripped[idx..];
    Some(if route.is_empty() {
        "/".to_owned()
    } else {
        route.to_owned()
    })
}

fn extract_drizzle_definition(
    call: &CallExpression<'_>,
) -> Option<(SymbolKind, Vec<String>, Option<String>)> {
    let callee_name = match &call.callee {
        Expression::Identifier(id) => id.name.as_str(),
        _ => call
            .callee
            .as_member_expression()
            .and_then(|m| m.static_property_name())?,
    };

    if matches!(
        callee_name,
        "pgTable" | "mysqlTable" | "sqliteTable" | "singlestoreTable" | "table"
    ) {
        let sql_name = call
            .arguments
            .first()
            .and_then(|a| a.as_expression())
            .and_then(|e| match unwrap_expr(e) {
                Expression::StringLiteral(lit) => Some(lit.value.as_str().to_owned()),
                _ => None,
            })?;

        let mut cols = Vec::new();
        if let Some(Expression::ObjectExpression(obj)) = call
            .arguments
            .get(1)
            .and_then(|a| a.as_expression())
            .map(unwrap_expr)
        {
            for prop in &obj.properties {
                if let ObjectPropertyKind::ObjectProperty(p) = prop {
                    if let Some(k) = p.key.static_name() {
                        cols.push(k.into_owned());
                    }
                }
            }
        }
        return Some((SymbolKind::SchemaModel, cols, Some(sql_name)));
    }

    if matches!(callee_name, "pgEnum" | "mysqlEnum") {
        let mut variants = Vec::new();
        if let Some(Expression::ArrayExpression(arr)) = call
            .arguments
            .get(1)
            .and_then(|a| a.as_expression())
            .map(unwrap_expr)
        {
            for elem in &arr.elements {
                if let Some(Expression::StringLiteral(lit)) = elem.as_expression().map(unwrap_expr)
                {
                    variants.push(lit.value.as_str().to_owned());
                }
            }
        }
        if !variants.is_empty() {
            return Some((SymbolKind::Enum, variants, None));
        }
    }

    None
}

/// Extracts table/model references from Prisma client queries (`prisma.invoice.create(...)`,
/// `tx.taxId.delete(...)`) and Drizzle typed builders (`db.select().from(invoices)`,
/// `db.insert(invoices)`, `db.update(invoices)`, `db.delete(invoices)`, `db.query.invoices.findMany(...)`).
fn extract_prisma_and_drizzle_table_refs(body: &str) -> Vec<String> {
    let mut out = BTreeSet::new();
    let bytes = body.as_bytes();

    // 1. Prisma client pattern: `<recv>.<model>.<prismaMethod>(`
    const PRISMA_METHODS: &[&str] = &[
        "findMany",
        "findUnique",
        "findUniqueOrThrow",
        "findFirst",
        "findFirstOrThrow",
        "create",
        "createMany",
        "createManyAndReturn",
        "update",
        "updateMany",
        "upsert",
        "delete",
        "deleteMany",
        "count",
        "aggregate",
        "groupBy",
    ];
    for method in PRISMA_METHODS {
        let needle = format!(".{method}(");
        let mut offset = 0usize;
        while let Some(pos) = body[offset..].find(&needle) {
            let dot_pos = offset + pos;
            let mut m_start = dot_pos;
            while m_start > 0
                && (bytes[m_start - 1].is_ascii_alphanumeric() || bytes[m_start - 1] == b'_')
            {
                m_start -= 1;
            }
            if m_start < dot_pos && m_start > 0 && bytes[m_start - 1] == b'.' {
                let model = &body[m_start..dot_pos];
                if !model.is_empty()
                    && !matches!(
                        model,
                        "db" | "prisma"
                            | "tx"
                            | "trx"
                            | "client"
                            | "query"
                            | "services"
                            | "console"
                            | "admin"
                            | "public"
                            | "router"
                            | "app"
                    )
                {
                    let mut r_start = m_start - 1;
                    while r_start > 0
                        && (bytes[r_start - 1].is_ascii_alphanumeric()
                            || bytes[r_start - 1] == b'_')
                    {
                        r_start -= 1;
                    }
                    let recv = &body[r_start..m_start - 1];
                    if matches!(
                        recv,
                        "prisma" | "tx" | "trx" | "db" | "query" | "database" | "orm"
                    ) {
                        out.insert(model.to_owned());
                    }
                }
            }
            offset = dot_pos + needle.len();
        }
    }

    // 2. Drizzle typed query builders: `.from(invoices)`, `.insert(invoices)`, `.update(invoices)`, `.delete(invoices)`.
    for pat in [
        ".from(",
        ".insert(",
        ".update(",
        ".delete(",
        ".innerJoin(",
        ".leftJoin(",
        ".rightJoin(",
    ] {
        let mut offset = 0usize;
        while let Some(pos) = body[offset..].find(pat) {
            let start = offset + pos + pat.len();
            let after = body[start..].trim_start();
            if let Some(first_b) = after.bytes().next() {
                if first_b.is_ascii_alphabetic() || first_b == b'_' {
                    let ident: String = after
                        .chars()
                        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '.')
                        .collect();
                    let short = ident.rsplit('.').next().unwrap_or(&ident);
                    if !short.is_empty()
                        && !is_ts_keyword(short)
                        && !matches!(short, "Array" | "Object" | "Buffer" | "Set" | "Map")
                    {
                        out.insert(short.to_owned());
                    }
                }
            }
            offset = start;
        }
    }

    out.into_iter().collect()
}

fn sanitize_selector(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '/' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect::<String>()
        .trim_matches('_')
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::parse_ts_file;
    use crate::splice::{apply_disjoint_splices, SpanReplacement};
    use crate::SymbolKind;
    use facet_core::AnchorScheme;

    #[test]
    fn a_documented_function_stub_keeps_its_comment_above_the_declaration() {
        let src = "/**\n * Narrows an unknown value.\n */\nexport function isReady(value: unknown): value is Ready {\n  return value !== null;\n}\n";
        let parsed = parse_ts_file("src/guard.ts", AnchorScheme::Ts, src).expect("parse");
        let stub = &parsed
            .symbols
            .iter()
            .find(|s| s.name == "isReady")
            .expect("isReady")
            .signature_stub;

        assert_eq!(
            stub,
            "/**\n * Narrows an unknown value.\n */\nexport declare function isReady(value: unknown): value is Ready;"
        );
    }

    #[test]
    fn extracts_ts_functions_enums_routes_orm_and_i18n() {
        let src = r#"
import { z } from "zod";

export type InvoiceStatus = "draft" | "paid";

export async function postInvoice(req: CreateInvoiceDTO, ctx: AuthCtx) {
  if (req.amountCents <= 0) {
    throw new ValidationError("invoice.invalid_amount");
  }
  return ctx.db.insertInto("billing.invoices").values(req).execute();
}

router.post("/v1/invoices", postInvoice);
"#;
        let parsed =
            parse_ts_file("packages/billing/src/routes.ts", AnchorScheme::Ts, src).expect("parse");
        assert_eq!(parsed.imports.len(), 1);
        assert_eq!(parsed.symbols.len(), 2);
        let status = parsed
            .symbols
            .iter()
            .find(|s| s.name == "InvoiceStatus")
            .expect("enum");
        assert_eq!(status.enum_members, vec!["draft", "paid"]);
        assert_eq!(parsed.routes.len(), 1);
        assert_eq!(parsed.routes[0].method, "POST");
        assert_eq!(parsed.routes[0].path, "/v1/invoices");
        assert_eq!(parsed.table_refs[0].table_name, "billing.invoices");
        assert_eq!(parsed.i18n_refs[0].key, "invoice.invalid_amount");
    }

    #[test]
    fn extracts_drizzle_tables_enums_and_prisma_queries() {
        let schema_src = r#"
import { pgTable, pgEnum, uuid, integer } from 'drizzle-orm/pg-core';

export const invoiceStatusEnum = pgEnum('invoice_status', ['draft', 'paid', 'void']);

export const invoices = pgTable('billing_invoices', {
  id: uuid('id').primaryKey(),
  amountCents: integer('amount_cents').notNull(),
  status: invoiceStatusEnum('status').notNull(),
});
"#;
        let parsed_schema =
            parse_ts_file("src/db/schema.ts", AnchorScheme::Ts, schema_src).expect("drizzle");
        let tbl = parsed_schema
            .symbols
            .iter()
            .find(|s| s.name == "invoices")
            .expect("invoices");
        assert_eq!(tbl.kind, SymbolKind::SchemaModel);
        assert_eq!(tbl.enum_members, vec!["id", "amountCents", "status"]);
        assert!(parsed_schema
            .table_refs
            .iter()
            .any(|t| t.table_name == "billing_invoices"));

        let en = parsed_schema
            .symbols
            .iter()
            .find(|s| s.name == "invoiceStatusEnum")
            .expect("enum");
        assert_eq!(en.kind, SymbolKind::Enum);
        assert_eq!(en.enum_members, vec!["draft", "paid", "void"]);

        let service_src = r#"
export async function listInvoices(db: any, prisma: any) {
  const a = await db.select().from(invoices);
  const b = await db.query.invoices.findMany();
  const c = await prisma.taxId.findUnique({ where: { id: '1' } });
  return [a, b, c];
}
"#;
        let parsed_svc =
            parse_ts_file("src/services/invoices.ts", AnchorScheme::Ts, service_src).expect("svc");
        let refs: Vec<&str> = parsed_svc
            .table_refs
            .iter()
            .map(|r| r.table_name.as_str())
            .collect();
        assert!(refs.contains(&"invoices"));
        assert!(refs.contains(&"taxId"));
    }

    #[test]
    fn slices_chained_route_builder_per_handler_with_disjoint_spans_and_factory_methods() {
        let route_src = r#"export const consoleRoutes = moduleRoutes(manifest, 'console')
  .post(
    '/account/tax-ids',
    async ({ ctx, body, services }) => services.accounts.addTaxId(ctx, body),
    { errors: routeErrors('billing.tax_id.exists') },
  )
  .delete(
    '/account/tax-ids/:id',
    async ({ ctx, params, services }) => services.accounts.deleteTaxId(ctx, params.id),
    { errors: routeErrors('billing.tax_id.not_found') },
  )
"#;
        let parsed = parse_ts_file(
            "modules/billing/api/routes/console.ts",
            AnchorScheme::Ts,
            route_src,
        )
        .expect("parse routes");

        let post_sym = parsed
            .symbols
            .iter()
            .find(|s| s.anchor.selector() == "consoleRoutes[POST /account/tax-ids]")
            .expect("post route anchor");
        let del_sym = parsed
            .symbols
            .iter()
            .find(|s| s.anchor.selector() == "consoleRoutes[DELETE /account/tax-ids/:id]")
            .expect("delete route anchor");

        assert!(post_sym.byte_span.end < del_sym.byte_span.start);
        assert!(del_sym
            .member_calls
            .iter()
            .any(
                |mc| mc.receiver_hint.as_deref() == Some("accounts") && mc.method == "deleteTaxId"
            ));

        let spliced = apply_disjoint_splices(
            route_src,
            vec![
                SpanReplacement {
                    span: post_sym.byte_span.clone(),
                    replacement: route_src[post_sym.byte_span.clone()]
                        .replace("addTaxId(ctx, body)", "addTaxId(ctx, body, true)"),
                },
                SpanReplacement {
                    span: del_sym.byte_span.clone(),
                    replacement: route_src[del_sym.byte_span.clone()].replace(
                        "deleteTaxId(ctx, params.id)",
                        "deleteTaxId(ctx, params.id, true)",
                    ),
                },
            ],
        )
        .expect("disjoint splice");
        assert!(spliced.contains("addTaxId(ctx, body, true)"));
        assert!(spliced.contains("deleteTaxId(ctx, params.id, true)"));

        let svc_src = r#"export function createAccountsService(runtime: BillingRuntime) {
  return {
    async addTaxId(ctx: RequestContext, body: unknown) {
      await runtime.deps.events.publish(trx, 'billing.account.updated', { fields: ['taxIds'] })
      await runtime.enqueueJob('billing.tax-id-verify', { id: '1' })
      return runtime.db.insertInto('tax_ids').values(body).execute()
    },
    async deleteTaxId(ctx: RequestContext, id: string) {
      throw billingError('billing.tax_id.not_found')
    },
  }
}
"#;
        let parsed_svc = parse_ts_file(
            "modules/billing/api/services/accounts.ts",
            AnchorScheme::Ts,
            svc_src,
        )
        .expect("parse service");
        let add_method = parsed_svc
            .symbols
            .iter()
            .find(|s| s.anchor.selector() == "createAccountsService.addTaxId")
            .expect("factory method");
        assert!(parsed_svc
            .event_refs
            .iter()
            .any(|r| r.from_anchor == add_method.anchor
                && r.is_publish
                && r.event_name == "billing.account.updated"));
        assert!(parsed_svc
            .job_refs
            .iter()
            .any(|r| r.from_anchor == add_method.anchor && r.job_name == "billing.tax-id-verify"));
    }

    #[test]
    fn extracts_event_schemas_consumers_jobs_and_ui_eden_api_calls() {
        let events_src = r#"export const billingPublishedEvents = {
  'billing.account.updated': e.v(1, t.object({ tenantId: t.uuid() })),
}
"#;
        let p_ev = parse_ts_file(
            "modules/billing/contracts/events.ts",
            AnchorScheme::Ts,
            events_src,
        )
        .expect("events");
        assert!(p_ev.symbols.iter().any(|s| {
            s.kind == SymbolKind::EventSchema
                && s.anchor.selector() == "event:billing.account.updated"
        }));

        let jobs_src = r#"export const billingJobs = {
  'billing.tax-id-verify': job('billing.tax-id-verify', async (jc) => {
    return jc.db.selectFrom('tax_ids').selectAll().execute()
  }),
}
"#;
        let p_job =
            parse_ts_file("modules/billing/api/jobs.ts", AnchorScheme::Ts, jobs_src).expect("jobs");
        assert!(p_job.symbols.iter().any(|s| {
            s.kind == SymbolKind::JobHandler && s.anchor.selector() == "job:billing.tax-id-verify"
        }));
        assert!(p_job
            .table_refs
            .iter()
            .any(|t| t.from_anchor.selector() == "job:billing.tax-id-verify"
                && t.table_name == "tax_ids"));

        let cons_src = r#"export function createBillingConsumers() {
  return {
    'tenancy.tenant.deleted': consumerOf(tenancyEvents, 'tenancy.tenant.deleted', async (ev, cx) => {
      await cx.enqueueJob('billing.provider-customer-cleanup', { id: ev.id })
    }),
  }
}
"#;
        let p_cons = parse_ts_file(
            "modules/billing/api/consumers.ts",
            AnchorScheme::Ts,
            cons_src,
        )
        .expect("consumers");
        assert!(p_cons.symbols.iter().any(|s| {
            s.kind == SymbolKind::EventConsumer
                && s.anchor.selector() == "consumer:tenancy.tenant.deleted"
        }));
        assert!(p_cons
            .job_refs
            .iter()
            .any(|j| j.job_name == "billing.provider-customer-cleanup"));

        let ui_src = r#"export function useCreateRefund() {
  return useMutation({
    mutationFn: async (input: { paymentId: string }) =>
      unwrap(await client.admin.payments({ id: input.paymentId }).refunds.post({ amount: 100 })),
  })
}
"#;
        let p_ui = parse_ts_file(
            "modules/billing/ui/client/hooks.ts",
            AnchorScheme::Ts,
            ui_src,
        )
        .expect("ui");
        assert!(p_ui
            .api_calls
            .iter()
            .any(|c| c.method == "POST" && c.path == "/payments/:id/refunds"));
    }
}
