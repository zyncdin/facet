use facet_core::{AnchorScheme, AnchorUri, FacetError, StructuralHash};
use std::collections::HashSet;
use tree_sitter::{Language, Node, Parser};

use crate::splice::attach_owned_doc_comments;
use crate::treesitter_hooks::{
    collect_annotation_and_minimal_routes, collect_api_calls, collect_decl_attributes,
    collect_go_routes, collect_go_table_refs, collect_nodes_of_kind,
    collect_python_decorator_routes, collect_python_table_refs, collect_string_sql_table_refs,
    collect_type_table_refs, extract_ast_identifiers, extract_ast_member_calls,
    extract_class_route_prefix, extract_first_quoted, extract_go_iota_enum,
    extract_go_receiver_type, extract_import_records, extract_python_enum_members,
    format_first_syntax_error, inspect_cpp_function_declarator, is_python_enum_class, node_text,
    parse_rails_enum_call, parse_ruby_route_call, sanitize_label, unquote, walk_subtree,
    CppFunctionKind,
};
use crate::{
    ApiCallRef, ImportRecord, MemberCallRef, ParsedFile, ParsedSymbol, RouteRegistration,
    SqlTableRef, SymbolKind,
};

/// Declarative per-language specification driving the unified Tree-sitter CST extractor
/// and grammar-backed syntax validator.
pub(crate) struct LangSpec {
    pub scheme: AnchorScheme,
    pub language: fn() -> Language,
    pub function_kinds: &'static [&'static str],
    pub method_kinds: &'static [&'static str],
    pub class_kinds: &'static [&'static str],
    pub interface_kinds: &'static [&'static str],
    pub enum_kinds: &'static [&'static str],
    pub type_alias_kinds: &'static [&'static str],
    pub import_kinds: &'static [&'static str],
    pub scope_wrapper_kinds: &'static [&'static str],
    pub ident_kinds: &'static [&'static str],
    pub stop_idents: &'static [&'static str],
}

fn lang_python() -> Language {
    tree_sitter_python::LANGUAGE.into()
}
fn lang_go() -> Language {
    tree_sitter_go::LANGUAGE.into()
}
fn lang_java() -> Language {
    tree_sitter_java::LANGUAGE.into()
}
fn lang_csharp() -> Language {
    tree_sitter_c_sharp::LANGUAGE.into()
}
fn lang_c() -> Language {
    tree_sitter_c::LANGUAGE.into()
}
fn lang_cpp() -> Language {
    tree_sitter_cpp::LANGUAGE.into()
}
fn lang_ruby() -> Language {
    tree_sitter_ruby::LANGUAGE.into()
}
fn lang_php() -> Language {
    tree_sitter_php::LANGUAGE_PHP.into()
}
fn lang_kotlin() -> Language {
    tree_sitter_kotlin_ng::LANGUAGE.into()
}
fn lang_swift() -> Language {
    tree_sitter_swift::LANGUAGE.into()
}
fn lang_bash() -> Language {
    tree_sitter_bash::LANGUAGE.into()
}
fn lang_hcl() -> Language {
    tree_sitter_hcl::LANGUAGE.into()
}
fn lang_html() -> Language {
    tree_sitter_html::LANGUAGE.into()
}
fn lang_css() -> Language {
    tree_sitter_css::LANGUAGE.into()
}
fn lang_prisma() -> Language {
    tree_sitter_prisma_io::LANGUAGE.into()
}
fn lang_graphql() -> Language {
    tree_sitter_graphql::LANGUAGE.into()
}
fn lang_proto() -> Language {
    tree_sitter_proto::LANGUAGE.into()
}
fn lang_yaml() -> Language {
    tree_sitter_yaml::LANGUAGE.into()
}

const PY_STOPS: &[&str] = &[
    "def", "async", "await", "class", "return", "if", "elif", "else", "for", "while", "import",
    "from", "as", "with", "try", "except", "finally", "raise", "pass", "None", "True", "False",
    "self", "cls", "str", "int", "float", "bool", "dict", "list", "set", "tuple", "bytes", "any",
    "len", "range", "print", "super", "object",
];

const GO_STOPS: &[&str] = &[
    "func",
    "type",
    "struct",
    "interface",
    "return",
    "if",
    "else",
    "for",
    "range",
    "switch",
    "case",
    "default",
    "var",
    "const",
    "package",
    "import",
    "defer",
    "go",
    "chan",
    "map",
    "make",
    "new",
    "len",
    "cap",
    "append",
    "nil",
    "true",
    "false",
    "error",
    "string",
    "int",
    "int64",
    "int32",
    "uint",
    "uint64",
    "float64",
    "bool",
    "byte",
    "rune",
    "any",
    "err",
    "ctx",
];

const CLIKE_STOPS: &[&str] = &[
    "public",
    "private",
    "protected",
    "internal",
    "static",
    "final",
    "const",
    "readonly",
    "virtual",
    "override",
    "async",
    "await",
    "void",
    "return",
    "class",
    "struct",
    "interface",
    "record",
    "enum",
    "namespace",
    "using",
    "import",
    "package",
    "new",
    "this",
    "base",
    "super",
    "null",
    "nullptr",
    "true",
    "false",
    "if",
    "else",
    "for",
    "foreach",
    "while",
    "switch",
    "case",
    "default",
    "break",
    "continue",
    "try",
    "catch",
    "finally",
    "throw",
    "int",
    "long",
    "short",
    "char",
    "size_t",
    "uint32_t",
    "uint64_t",
    "int32_t",
    "int64_t",
    "bool",
    "boolean",
    "double",
    "float",
    "string",
    "String",
    "var",
    "auto",
    "std",
    "Task",
    "Object",
];

const RUBY_STOPS: &[&str] = &[
    "def",
    "end",
    "class",
    "module",
    "do",
    "if",
    "else",
    "elsif",
    "unless",
    "case",
    "when",
    "begin",
    "rescue",
    "ensure",
    "return",
    "self",
    "true",
    "false",
    "nil",
    "and",
    "or",
    "not",
    "require",
    "require_relative",
    "attr_reader",
    "attr_writer",
    "attr_accessor",
];

const PHP_STOPS: &[&str] = &[
    "function",
    "class",
    "interface",
    "trait",
    "enum",
    "public",
    "private",
    "protected",
    "static",
    "final",
    "abstract",
    "readonly",
    "return",
    "if",
    "else",
    "elseif",
    "foreach",
    "for",
    "while",
    "switch",
    "case",
    "match",
    "try",
    "catch",
    "finally",
    "throw",
    "new",
    "this",
    "self",
    "parent",
    "null",
    "true",
    "false",
    "array",
    "string",
    "int",
    "float",
    "bool",
    "void",
    "mixed",
    "object",
];

const KOTLIN_STOPS: &[&str] = &[
    "fun",
    "class",
    "interface",
    "object",
    "enum",
    "val",
    "var",
    "return",
    "if",
    "else",
    "when",
    "for",
    "while",
    "try",
    "catch",
    "finally",
    "throw",
    "this",
    "super",
    "null",
    "true",
    "false",
    "String",
    "Int",
    "Long",
    "Double",
    "Float",
    "Boolean",
    "Unit",
    "Any",
    "List",
    "Map",
    "Set",
    "it",
];

const SWIFT_STOPS: &[&str] = &[
    "func",
    "class",
    "struct",
    "enum",
    "protocol",
    "extension",
    "actor",
    "let",
    "var",
    "return",
    "if",
    "else",
    "guard",
    "switch",
    "case",
    "for",
    "while",
    "try",
    "catch",
    "throw",
    "async",
    "await",
    "self",
    "Self",
    "super",
    "nil",
    "true",
    "false",
    "String",
    "Int",
    "Double",
    "Float",
    "Bool",
    "Void",
    "Any",
    "Array",
    "Dictionary",
];

const BASH_STOPS: &[&str] = &[
    "if", "then", "else", "elif", "fi", "for", "do", "done", "while", "until", "case", "esac",
    "in", "function", "local", "export", "readonly", "return", "exit", "echo", "printf", "cd",
    "pwd", "set", "unset", "shift", "test", "true", "false", "source", "eval", "exec",
];

const HCL_STOPS: &[&str] = &[
    "resource",
    "data",
    "module",
    "variable",
    "output",
    "locals",
    "provider",
    "terraform",
    "true",
    "false",
    "null",
    "string",
    "number",
    "bool",
    "list",
    "map",
    "object",
    "any",
    "var",
    "local",
    "each",
    "count",
    "self",
    "path",
];

const LANG_SPECS: &[LangSpec] = &[
    LangSpec {
        scheme: AnchorScheme::Py,
        language: lang_python,
        function_kinds: &["function_definition"],
        method_kinds: &[],
        class_kinds: &["class_definition"],
        interface_kinds: &[],
        enum_kinds: &[],
        type_alias_kinds: &[],
        import_kinds: &["import_statement", "import_from_statement"],
        scope_wrapper_kinds: &["module", "decorated_definition"],
        ident_kinds: &["identifier"],
        stop_idents: PY_STOPS,
    },
    LangSpec {
        scheme: AnchorScheme::Go,
        language: lang_go,
        function_kinds: &["function_declaration"],
        method_kinds: &["method_declaration"],
        class_kinds: &[],
        interface_kinds: &[],
        enum_kinds: &[],
        type_alias_kinds: &["type_declaration"],
        import_kinds: &["import_declaration"],
        scope_wrapper_kinds: &["source_file"],
        ident_kinds: &["identifier", "type_identifier", "field_identifier"],
        stop_idents: GO_STOPS,
    },
    LangSpec {
        scheme: AnchorScheme::Java,
        language: lang_java,
        function_kinds: &[],
        method_kinds: &["method_declaration", "constructor_declaration"],
        class_kinds: &["class_declaration", "record_declaration"],
        interface_kinds: &["interface_declaration", "annotation_type_declaration"],
        enum_kinds: &["enum_declaration"],
        type_alias_kinds: &[],
        import_kinds: &["import_declaration"],
        scope_wrapper_kinds: &["program", "class_body", "interface_body"],
        ident_kinds: &["identifier", "type_identifier"],
        stop_idents: CLIKE_STOPS,
    },
    LangSpec {
        scheme: AnchorScheme::Csharp,
        language: lang_csharp,
        function_kinds: &[],
        method_kinds: &["method_declaration", "constructor_declaration"],
        class_kinds: &[
            "class_declaration",
            "struct_declaration",
            "record_declaration",
        ],
        interface_kinds: &["interface_declaration"],
        enum_kinds: &["enum_declaration"],
        type_alias_kinds: &[],
        import_kinds: &["using_directive"],
        scope_wrapper_kinds: &[
            "compilation_unit",
            "namespace_declaration",
            "file_scoped_namespace_declaration",
            "declaration_list",
        ],
        ident_kinds: &["identifier"],
        stop_idents: CLIKE_STOPS,
    },
    LangSpec {
        scheme: AnchorScheme::C,
        language: lang_c,
        function_kinds: &["function_definition"],
        method_kinds: &[],
        class_kinds: &["struct_specifier", "union_specifier"],
        interface_kinds: &[],
        enum_kinds: &["enum_specifier"],
        type_alias_kinds: &["type_definition"],
        import_kinds: &["preproc_include"],
        scope_wrapper_kinds: &[
            "translation_unit",
            "declaration",
            "preproc_ifdef",
            "preproc_if",
            "linkage_specification",
        ],
        ident_kinds: &["identifier", "type_identifier", "field_identifier"],
        stop_idents: CLIKE_STOPS,
    },
    LangSpec {
        scheme: AnchorScheme::Cpp,
        language: lang_cpp,
        function_kinds: &["function_definition"],
        method_kinds: &[],
        class_kinds: &["class_specifier", "struct_specifier"],
        interface_kinds: &[],
        enum_kinds: &["enum_specifier"],
        type_alias_kinds: &["alias_declaration", "type_definition"],
        import_kinds: &["preproc_include"],
        scope_wrapper_kinds: &[
            "translation_unit",
            "namespace_definition",
            "declaration_list",
            "declaration",
            "field_declaration_list",
            "template_declaration",
            "linkage_specification",
            "preproc_ifdef",
            "preproc_if",
        ],
        ident_kinds: &["identifier", "type_identifier", "field_identifier"],
        stop_idents: CLIKE_STOPS,
    },
    LangSpec {
        scheme: AnchorScheme::Ruby,
        language: lang_ruby,
        function_kinds: &["method", "singleton_method"],
        method_kinds: &[],
        class_kinds: &["class", "module"],
        interface_kinds: &[],
        enum_kinds: &[],
        type_alias_kinds: &[],
        import_kinds: &[],
        scope_wrapper_kinds: &["program", "body_statement"],
        ident_kinds: &["identifier", "constant"],
        stop_idents: RUBY_STOPS,
    },
    LangSpec {
        scheme: AnchorScheme::Php,
        language: lang_php,
        function_kinds: &["function_definition"],
        method_kinds: &["method_declaration"],
        class_kinds: &["class_declaration", "trait_declaration"],
        interface_kinds: &["interface_declaration"],
        enum_kinds: &["enum_declaration"],
        type_alias_kinds: &[],
        import_kinds: &["namespace_use_declaration"],
        scope_wrapper_kinds: &[
            "program",
            "namespace_definition",
            "compound_statement",
            "declaration_list",
        ],
        ident_kinds: &["name", "variable_name"],
        stop_idents: PHP_STOPS,
    },
    LangSpec {
        scheme: AnchorScheme::Kotlin,
        language: lang_kotlin,
        function_kinds: &["function_declaration"],
        method_kinds: &[],
        class_kinds: &["class_declaration", "object_declaration"],
        interface_kinds: &[],
        enum_kinds: &[],
        type_alias_kinds: &["type_alias"],
        import_kinds: &["import", "import_header"],
        scope_wrapper_kinds: &["source_file", "import_list", "class_body"],
        ident_kinds: &["identifier", "simple_identifier", "type_identifier"],
        stop_idents: KOTLIN_STOPS,
    },
    LangSpec {
        scheme: AnchorScheme::Swift,
        language: lang_swift,
        function_kinds: &["function_declaration"],
        method_kinds: &[],
        class_kinds: &["class_declaration"],
        interface_kinds: &["protocol_declaration"],
        enum_kinds: &[],
        type_alias_kinds: &["typealias_declaration"],
        import_kinds: &["import_declaration"],
        scope_wrapper_kinds: &[
            "source_file",
            "class_body",
            "enum_class_body",
            "protocol_body",
        ],
        ident_kinds: &["simple_identifier", "type_identifier"],
        stop_idents: SWIFT_STOPS,
    },
    LangSpec {
        scheme: AnchorScheme::Bash,
        language: lang_bash,
        function_kinds: &["function_definition"],
        method_kinds: &[],
        class_kinds: &[],
        interface_kinds: &[],
        enum_kinds: &[],
        type_alias_kinds: &[],
        import_kinds: &[],
        scope_wrapper_kinds: &["program"],
        ident_kinds: &["command_name", "variable_name"],
        stop_idents: BASH_STOPS,
    },
    LangSpec {
        scheme: AnchorScheme::Hcl,
        language: lang_hcl,
        function_kinds: &[],
        method_kinds: &[],
        class_kinds: &[],
        interface_kinds: &[],
        enum_kinds: &[],
        type_alias_kinds: &[],
        import_kinds: &[],
        scope_wrapper_kinds: &["config_file", "body"],
        ident_kinds: &["identifier"],
        stop_idents: HCL_STOPS,
    },
    LangSpec {
        scheme: AnchorScheme::Html,
        language: lang_html,
        function_kinds: &[],
        method_kinds: &[],
        class_kinds: &[],
        interface_kinds: &[],
        enum_kinds: &[],
        type_alias_kinds: &[],
        import_kinds: &[],
        scope_wrapper_kinds: &["document", "fragment"],
        ident_kinds: &[],
        stop_idents: &[],
    },
    LangSpec {
        scheme: AnchorScheme::Css,
        language: lang_css,
        function_kinds: &[],
        method_kinds: &[],
        class_kinds: &[],
        interface_kinds: &[],
        enum_kinds: &[],
        type_alias_kinds: &[],
        import_kinds: &["import_statement"],
        scope_wrapper_kinds: &["stylesheet"],
        ident_kinds: &["class_name", "id_name", "property_name"],
        stop_idents: &[],
    },
    LangSpec {
        scheme: AnchorScheme::Prisma,
        language: lang_prisma,
        function_kinds: &[],
        method_kinds: &[],
        class_kinds: &[],
        interface_kinds: &[],
        enum_kinds: &[],
        type_alias_kinds: &[],
        import_kinds: &[],
        scope_wrapper_kinds: &["program"],
        ident_kinds: &["identifier"],
        stop_idents: &[],
    },
    LangSpec {
        scheme: AnchorScheme::Graphql,
        language: lang_graphql,
        function_kinds: &[],
        method_kinds: &[],
        class_kinds: &[],
        interface_kinds: &[],
        enum_kinds: &[],
        type_alias_kinds: &[],
        import_kinds: &[],
        scope_wrapper_kinds: &[
            "source_file",
            "document",
            "definition",
            "type_system_definition",
            "type_system_extension",
            "type_definition",
            "type_extension",
        ],
        ident_kinds: &["name", "named_type"],
        stop_idents: &[],
    },
    LangSpec {
        scheme: AnchorScheme::Proto,
        language: lang_proto,
        function_kinds: &[],
        method_kinds: &[],
        class_kinds: &[],
        interface_kinds: &[],
        enum_kinds: &[],
        type_alias_kinds: &[],
        import_kinds: &["import"],
        scope_wrapper_kinds: &["source_file"],
        ident_kinds: &["identifier", "message_or_enum_type"],
        stop_idents: &[],
    },
    LangSpec {
        scheme: AnchorScheme::Yaml,
        language: lang_yaml,
        function_kinds: &[],
        method_kinds: &[],
        class_kinds: &[],
        interface_kinds: &[],
        enum_kinds: &[],
        type_alias_kinds: &[],
        import_kinds: &[],
        scope_wrapper_kinds: &["stream", "document"],
        ident_kinds: &[],
        stop_idents: &[],
    },
];

/// Returns `true` when `scheme` is handled by the unified Tree-sitter `LangSpec` engine.
#[must_use]
pub fn supports_scheme(scheme: AnchorScheme) -> bool {
    lang_spec(scheme).is_some()
}

fn lang_spec(scheme: AnchorScheme) -> Option<&'static LangSpec> {
    LANG_SPECS.iter().find(|spec| spec.scheme == scheme)
}

fn parse_tree(
    rel_path: &str,
    spec: &LangSpec,
    source: &str,
) -> Result<tree_sitter::Tree, FacetError> {
    let mut parser = Parser::new();
    parser
        .set_language(&(spec.language)())
        .map_err(|e| FacetError::ParseError {
            file: rel_path.to_owned(),
            reason: format!("failed to configure tree-sitter language: {e}"),
        })?;
    parser
        .parse(source, None)
        .ok_or_else(|| FacetError::ParseError {
            file: rel_path.to_owned(),
            reason: "tree-sitter failed to produce syntax tree".to_owned(),
        })
}

/// Validates full-file syntax using the language's real Tree-sitter grammar.
pub fn validate_treesitter_syntax(
    rel_path: &str,
    scheme: AnchorScheme,
    source: &str,
) -> Result<(), FacetError> {
    let Some(spec) = lang_spec(scheme) else {
        return Ok(());
    };
    let tree = parse_tree(rel_path, spec, source)?;
    let root = tree.root_node();
    if root.has_error() {
        return Err(format_first_syntax_error(rel_path, root, source));
    }
    Ok(())
}

/// Parses any `LangSpec`-supported file into fine-grained CST anchors, imports, routes,
/// SQL table refs, enum members, outgoing references, and member calls.
pub fn parse_treesitter_file(
    rel_path: &str,
    scheme: AnchorScheme,
    source: &str,
) -> Result<ParsedFile, FacetError> {
    parse_treesitter_source(rel_path, scheme, source, false)
}

/// [`validate_treesitter_syntax`] and [`parse_treesitter_file`] over one syntax tree: the
/// error the first would return, or else what the second would.
pub fn validate_and_parse_treesitter_file(
    rel_path: &str,
    scheme: AnchorScheme,
    source: &str,
) -> Result<ParsedFile, FacetError> {
    parse_treesitter_source(rel_path, scheme, source, true)
}

fn parse_treesitter_source(
    rel_path: &str,
    scheme: AnchorScheme,
    source: &str,
    reject_syntax_errors: bool,
) -> Result<ParsedFile, FacetError> {
    let Some(spec) = lang_spec(scheme) else {
        return crate::universal::parse_fallback_text_file(rel_path, scheme, source);
    };
    let tree = parse_tree(rel_path, spec, source)?;
    if reject_syntax_errors && tree.root_node().has_error() {
        return Err(format_first_syntax_error(
            rel_path,
            tree.root_node(),
            source,
        ));
    }
    if matches!(
        scheme,
        AnchorScheme::Prisma | AnchorScheme::Graphql | AnchorScheme::Proto | AnchorScheme::Yaml
    ) {
        return crate::schema_idl::extract_schema_tree(rel_path, scheme, tree.root_node(), source);
    }
    let mut ctx = ExtractCtx {
        rel_path,
        spec,
        source,
        symbols: Vec::new(),
        imports: Vec::new(),
        routes: Vec::new(),
        table_refs: Vec::new(),
        api_calls: Vec::new(),
        seen_anchors: HashSet::new(),
        script_idx: 0,
        style_idx: 0,
    };

    let root = tree.root_node();
    ctx.visit_children(root, &[], None, None)?;

    if ctx.symbols.is_empty() && matches!(scheme, AnchorScheme::Html | AnchorScheme::Css) {
        return crate::universal::parse_fallback_text_file(rel_path, scheme, source);
    }

    Ok(ParsedFile {
        rel_path: rel_path.to_owned(),
        scheme,
        content_hash: StructuralHash::from_str_content(source),
        symbols: ctx.symbols,
        imports: ctx.imports,
        routes: ctx.routes,
        table_refs: ctx.table_refs,
        i18n_refs: Vec::new(),
        event_refs: Vec::new(),
        job_refs: Vec::new(),
        api_calls: ctx.api_calls,
    })
}

struct ExtractCtx<'a> {
    rel_path: &'a str,
    spec: &'static LangSpec,
    source: &'a str,
    symbols: Vec<ParsedSymbol>,
    imports: Vec<ImportRecord>,
    routes: Vec<RouteRegistration>,
    table_refs: Vec<SqlTableRef>,
    api_calls: Vec<ApiCallRef>,
    seen_anchors: HashSet<AnchorUri>,
    script_idx: usize,
    style_idx: usize,
}

impl<'a> ExtractCtx<'a> {
    fn scheme(&self) -> AnchorScheme {
        self.spec.scheme
    }

    fn alloc_unique_anchor(&mut self, selector: &str) -> Result<AnchorUri, FacetError> {
        crate::unique_anchor(
            self.spec.scheme,
            self.rel_path,
            selector,
            &mut self.seen_anchors,
        )
    }

    fn visit_children(
        &mut self,
        parent: Node<'_>,
        owners: &[String],
        route_prefix: Option<&str>,
        outer_start: Option<usize>,
    ) -> Result<usize, FacetError> {
        let mut emitted = 0usize;
        let mut cursor = parent.walk();
        for child in parent.named_children(&mut cursor) {
            emitted += self.visit_node(child, owners, route_prefix, outer_start, &[])?;
        }
        Ok(emitted)
    }

    fn visit_node(
        &mut self,
        node: Node<'_>,
        owners: &[String],
        route_prefix: Option<&str>,
        outer_start: Option<usize>,
        pending_decorators: &[String],
    ) -> Result<usize, FacetError> {
        let kind = node.kind();
        let scheme = self.scheme();

        // 1. Imports
        if self.spec.import_kinds.contains(&kind) {
            extract_import_records(scheme, node, self.source, &mut self.imports);
            return Ok(0);
        }

        // 2. Language-specific top-level or statement-level constructs
        match scheme {
            AnchorScheme::Py if kind == "decorated_definition" => {
                let mut decs = Vec::new();
                let mut cursor = node.walk();
                for ch in node.named_children(&mut cursor) {
                    if ch.kind() == "decorator" {
                        decs.push(node_text(ch, self.source).trim().to_owned());
                    }
                }
                if let Some(def_node) = node.child_by_field_name("definition") {
                    let start_byte = outer_start.unwrap_or(node.start_byte());
                    return self.visit_node(
                        def_node,
                        owners,
                        route_prefix,
                        Some(start_byte),
                        &decs,
                    );
                }
                return Ok(0);
            }
            AnchorScheme::Go if kind == "const_declaration" => {
                if let Some((enum_name, members)) = extract_go_iota_enum(node, self.source) {
                    let start = attach_owned_doc_comments(
                        self.source,
                        outer_start.unwrap_or(node.start_byte()),
                    );
                    let end = node.end_byte();
                    let body = &self.source[start..end];
                    let anchor = self.alloc_unique_anchor(&enum_name)?;
                    let stub = format!("const /* enum {enum_name}: {} members */", members.len());
                    self.symbols.push(ParsedSymbol {
                        anchor,
                        name: enum_name,
                        kind: SymbolKind::Enum,
                        exported: true,
                        byte_span: start..end,
                        hash: StructuralHash::from_str_content(body),
                        contract_hash: StructuralHash::from_str_content(&format!(
                            "{stub}:{}",
                            members.join(",")
                        )),
                        signature_stub: stub,
                        references: Vec::new(),
                        member_calls: Vec::new(),
                        enum_members: members,
                    });
                    return Ok(1);
                }
                return Ok(0);
            }
            AnchorScheme::Go if kind == "type_declaration" => {
                return self.handle_go_type_declaration(node, outer_start);
            }
            AnchorScheme::Cpp if kind == "template_declaration" => {
                let start_byte = outer_start.unwrap_or(node.start_byte());
                return self.visit_children(node, owners, route_prefix, Some(start_byte));
            }
            AnchorScheme::Ruby => {
                if kind == "call" {
                    return self.handle_ruby_call(node, owners, route_prefix);
                }
                if kind == "assignment" {
                    self.handle_ruby_assignment(node, owners)?;
                    return Ok(0);
                }
            }
            AnchorScheme::Bash if kind == "command" => {
                self.handle_bash_command(node);
                return Ok(0);
            }
            AnchorScheme::Hcl if kind == "block" => {
                return self.handle_hcl_block(node);
            }
            AnchorScheme::Html
                if matches!(kind, "element" | "script_element" | "style_element") =>
            {
                return self.handle_html_element(node);
            }
            AnchorScheme::Css
                if matches!(kind, "rule_set" | "keyframes_statement" | "media_statement") =>
            {
                return self.handle_css_rule(node);
            }
            _ => {}
        }

        // 3. Enums
        if self.spec.enum_kinds.contains(&kind) {
            return self.handle_enum_decl(node, owners, outer_start, pending_decorators);
        }

        // 4. Classes / structs / traits / modules / interfaces
        if self.spec.class_kinds.contains(&kind) || self.spec.interface_kinds.contains(&kind) {
            return self.handle_type_decl(
                node,
                owners,
                route_prefix,
                outer_start,
                pending_decorators,
            );
        }

        // 5. Functions & methods
        if self.spec.function_kinds.contains(&kind) || self.spec.method_kinds.contains(&kind) {
            return self.handle_callable_decl(
                node,
                owners,
                route_prefix,
                outer_start,
                pending_decorators,
            );
        }

        // 6. Type aliases
        if self.spec.type_alias_kinds.contains(&kind) {
            return self.handle_type_alias(node, owners, outer_start);
        }

        // 7. Scope wrappers (namespaces, declaration wrappers, etc.)
        if self.spec.scope_wrapper_kinds.contains(&kind) {
            let pass_outer = if matches!(kind, "declaration") {
                Some(outer_start.unwrap_or(node.start_byte()))
            } else {
                None
            };
            return self.visit_children(node, owners, route_prefix, pass_outer);
        }

        Ok(0)
    }

    fn handle_go_type_declaration(
        &mut self,
        decl_node: Node<'_>,
        outer_start: Option<usize>,
    ) -> Result<usize, FacetError> {
        let mut specs = Vec::new();
        let mut cursor = decl_node.walk();
        for ch in decl_node.named_children(&mut cursor) {
            if matches!(ch.kind(), "type_spec" | "type_alias") {
                specs.push(ch);
            }
        }
        let single_spec = specs.len() == 1;
        let mut emitted = 0usize;
        for spec_node in specs {
            let Some(name_node) = spec_node.child_by_field_name("name") else {
                continue;
            };
            let name = node_text(name_node, self.source).trim().to_owned();
            if name.is_empty() {
                continue;
            }
            let type_node = spec_node.child_by_field_name("type");
            let kind = match type_node.map(|t| t.kind()) {
                Some("struct_type") => SymbolKind::Class,
                Some("interface_type") => SymbolKind::Interface,
                _ => SymbolKind::TypeAlias,
            };
            let raw_start = if single_spec {
                outer_start.unwrap_or(decl_node.start_byte())
            } else {
                spec_node.start_byte()
            };
            let start = attach_owned_doc_comments(self.source, raw_start);
            let end = if single_spec {
                decl_node.end_byte()
            } else {
                spec_node.end_byte()
            };
            let body = &self.source[start..end];
            let exported = name.chars().next().is_some_and(char::is_uppercase);
            let stub = make_brace_stub(body);
            let anchor = self.alloc_unique_anchor(&name)?;
            let refs = extract_ast_identifiers(
                spec_node,
                self.source,
                self.spec.ident_kinds,
                self.spec.stop_idents,
                &name,
            );
            self.symbols.push(ParsedSymbol {
                anchor,
                name,
                kind,
                exported,
                byte_span: start..end,
                hash: StructuralHash::from_str_content(body),
                contract_hash: StructuralHash::from_str_content(&stub),
                signature_stub: stub,
                references: refs,
                member_calls: Vec::new(),
                enum_members: Vec::new(),
            });
            emitted += 1;
        }
        Ok(emitted)
    }

    fn handle_enum_decl(
        &mut self,
        node: Node<'_>,
        owners: &[String],
        outer_start: Option<usize>,
        _pending_decorators: &[String],
    ) -> Result<usize, FacetError> {
        let scheme = self.scheme();
        // C/C++ forward declarations without an enumerator_list are not definitions.
        if matches!(scheme, AnchorScheme::C | AnchorScheme::Cpp)
            && !has_child_kind(node, "enumerator_list")
        {
            return Ok(0);
        }
        let Some(name) = extract_decl_name(scheme, node, self.source) else {
            return Ok(0);
        };
        let start =
            attach_owned_doc_comments(self.source, outer_start.unwrap_or(node.start_byte()));
        let end = include_trailing_semicolon(scheme, self.source, node.end_byte());
        let body = &self.source[start..end];
        let members = extract_enum_members(scheme, node, self.source);
        let selector = qualify_name(owners, &name);
        let anchor = self.alloc_unique_anchor(&selector)?;
        let exported = is_decl_exported(scheme, node, &name, self.source);
        let stub = make_brace_stub(body);
        let contract_src = if members.is_empty() {
            stub.clone()
        } else {
            format!("{stub}:{}", members.join(","))
        };
        self.symbols.push(ParsedSymbol {
            anchor,
            name,
            kind: SymbolKind::Enum,
            exported,
            byte_span: start..end,
            hash: StructuralHash::from_str_content(body),
            contract_hash: StructuralHash::from_str_content(&contract_src),
            signature_stub: stub,
            references: Vec::new(),
            member_calls: Vec::new(),
            enum_members: members,
        });
        Ok(1)
    }

    fn handle_type_decl(
        &mut self,
        node: Node<'_>,
        owners: &[String],
        parent_route_prefix: Option<&str>,
        outer_start: Option<usize>,
        pending_decorators: &[String],
    ) -> Result<usize, FacetError> {
        let scheme = self.scheme();

        // C/C++ struct/class forward references without a body are not symbol definitions.
        if matches!(scheme, AnchorScheme::C | AnchorScheme::Cpp)
            && !has_child_kind(node, "field_declaration_list")
        {
            return Ok(0);
        }

        let Some(name) = extract_decl_name(scheme, node, self.source) else {
            return Ok(0);
        };

        // Python `class Foo(Enum):`, Kotlin `enum class Foo`, Swift `enum Foo`
        let is_enum = match scheme {
            AnchorScheme::Py => is_python_enum_class(node, self.source),
            AnchorScheme::Kotlin => {
                has_child_kind(node, "enum_class_body")
                    || has_modifier_token(node, self.source, "enum")
            }
            AnchorScheme::Swift => has_direct_token(node, self.source, "enum"),
            _ => false,
        };

        let is_interface = self.spec.interface_kinds.contains(&node.kind())
            || (scheme == AnchorScheme::Kotlin && has_direct_token(node, self.source, "interface"));

        let is_module = scheme == AnchorScheme::Ruby && node.kind() == "module";

        let kind = if is_enum {
            SymbolKind::Enum
        } else if is_interface {
            SymbolKind::Interface
        } else if is_module {
            SymbolKind::Module
        } else {
            SymbolKind::Class
        };

        let start =
            attach_owned_doc_comments(self.source, outer_start.unwrap_or(node.start_byte()));
        let end = include_trailing_semicolon(scheme, self.source, node.end_byte());
        let body = &self.source[start..end];
        let selector = qualify_name(owners, &name);
        let anchor = self.alloc_unique_anchor(&selector)?;
        let exported = is_decl_exported(scheme, node, &name, self.source);

        let mut attrs = collect_decl_attributes(scheme, node, self.source);
        attrs.extend(pending_decorators.iter().cloned());

        let route_prefix = extract_class_route_prefix(&attrs)
            .or_else(|| parent_route_prefix.map(ToOwned::to_owned));

        if matches!(
            scheme,
            AnchorScheme::Java | AnchorScheme::Csharp | AnchorScheme::Kotlin
        ) {
            collect_type_table_refs(&attrs, node, self.source, &anchor, &mut self.table_refs);
        }

        let enum_members = if is_enum {
            if scheme == AnchorScheme::Py {
                extract_python_enum_members(node, self.source)
            } else {
                extract_enum_members(scheme, node, self.source)
            }
        } else {
            Vec::new()
        };

        let mut child_owners = owners.to_vec();
        child_owners.push(name.clone());

        let mut extracted_children = 0usize;
        if !is_enum {
            if let Some(body_node) = find_type_body_node(scheme, node) {
                extracted_children =
                    self.visit_children(body_node, &child_owners, route_prefix.as_deref(), None)?;
            }
        }

        if scheme == AnchorScheme::Py && extracted_children == 0 {
            collect_python_table_refs(node, self.source, &anchor, &mut self.table_refs);
        }

        let stub = if scheme == AnchorScheme::Py && is_enum {
            body.to_owned()
        } else if scheme == AnchorScheme::Py {
            first_header_line(body, " ...")
        } else if scheme == AnchorScheme::Ruby {
            first_header_line(body, "")
        } else {
            make_brace_stub(body)
        };
        let contract_src = if enum_members.is_empty() {
            if scheme == AnchorScheme::Py && is_enum {
                body.to_owned()
            } else {
                stub.clone()
            }
        } else {
            format!("{stub}:{}", enum_members.join(","))
        };

        let (references, member_calls) = if is_enum
            || (scheme == AnchorScheme::Py && extracted_children > 0)
            || matches!(scheme, AnchorScheme::Ruby)
        {
            (Vec::new(), Vec::new())
        } else if extracted_children > 0 {
            // Only capture header/superclass/base-type refs when methods own the body.
            let header_refs = extract_type_header_identifiers(
                node,
                self.source,
                self.spec.ident_kinds,
                self.spec.stop_idents,
                &name,
            );
            (header_refs, Vec::new())
        } else {
            (
                extract_ast_identifiers(
                    node,
                    self.source,
                    self.spec.ident_kinds,
                    self.spec.stop_idents,
                    &name,
                ),
                extract_ast_member_calls(node, self.source, scheme),
            )
        };

        self.symbols.push(ParsedSymbol {
            anchor,
            name,
            kind,
            exported,
            byte_span: start..end,
            hash: StructuralHash::from_str_content(body),
            contract_hash: StructuralHash::from_str_content(&contract_src),
            signature_stub: stub,
            references,
            member_calls,
            enum_members,
        });

        Ok(1 + extracted_children)
    }

    fn handle_callable_decl(
        &mut self,
        node: Node<'_>,
        owners: &[String],
        route_prefix: Option<&str>,
        outer_start: Option<usize>,
        pending_decorators: &[String],
    ) -> Result<usize, FacetError> {
        let scheme = self.scheme();
        let start =
            attach_owned_doc_comments(self.source, outer_start.unwrap_or(node.start_byte()));
        let end = node.end_byte();
        let body = &self.source[start..end];

        let mut attrs = collect_decl_attributes(scheme, node, self.source);
        attrs.extend(pending_decorators.iter().cloned());

        let (selector, sym_name, kind, is_test) = match scheme {
            AnchorScheme::Go if node.kind() == "method_declaration" => {
                let Some(fn_name) = extract_decl_name(scheme, node, self.source) else {
                    return Ok(0);
                };
                let recv = extract_go_receiver_type(node, self.source);
                let sel = match recv {
                    Some(r) => format!("{r}.{fn_name}"),
                    None => fn_name.clone(),
                };
                (sel, fn_name, SymbolKind::Method, false)
            }
            AnchorScheme::Go => {
                let Some(fn_name) = extract_decl_name(scheme, node, self.source) else {
                    return Ok(0);
                };
                let is_test = (fn_name.starts_with("Test")
                    || fn_name.starts_with("Benchmark")
                    || fn_name.starts_with("Fuzz"))
                    && (self.rel_path.ends_with("_test.go") || body.contains("*testing.T"));
                let k = if is_test {
                    SymbolKind::TestCase
                } else {
                    SymbolKind::Function
                };
                (fn_name.clone(), fn_name, k, is_test)
            }
            AnchorScheme::C | AnchorScheme::Cpp => {
                let Some(info) = inspect_cpp_function_declarator(node, self.source) else {
                    return Ok(0);
                };
                match info {
                    CppFunctionKind::TestCase(label) => {
                        (label.clone(), label, SymbolKind::TestCase, true)
                    }
                    CppFunctionKind::QualifiedMethod(cls, method) => {
                        let sel = format!("{cls}.{method}");
                        (sel, method, SymbolKind::Method, false)
                    }
                    CppFunctionKind::Plain(fn_name) => {
                        if owners.is_empty() {
                            (fn_name.clone(), fn_name, SymbolKind::Function, false)
                        } else {
                            (
                                qualify_name(owners, &fn_name),
                                fn_name,
                                SymbolKind::Method,
                                false,
                            )
                        }
                    }
                }
            }
            AnchorScheme::Py => {
                let Some(fn_name) = extract_decl_name(scheme, node, self.source) else {
                    return Ok(0);
                };
                if !owners.is_empty() && fn_name.starts_with("__") {
                    return Ok(0);
                }
                let is_test = owners.is_empty() && fn_name.starts_with("test_");
                let (sel, k) = if !owners.is_empty() {
                    (qualify_name(owners, &fn_name), SymbolKind::Method)
                } else if is_test {
                    (fn_name.clone(), SymbolKind::TestCase)
                } else {
                    (fn_name.clone(), SymbolKind::Function)
                };
                (sel, fn_name, k, is_test)
            }
            _ => {
                let Some(fn_name) = extract_decl_name(scheme, node, self.source) else {
                    return Ok(0);
                };
                let has_test_attr = attrs.iter().any(|a| {
                    a.starts_with("@Test")
                        || a.starts_with("[Fact")
                        || a.starts_with("[Theory")
                        || a.starts_with("[Test")
                });
                let is_name_test = match scheme {
                    AnchorScheme::Ruby | AnchorScheme::Php => fn_name.starts_with("test_"),
                    AnchorScheme::Swift => {
                        fn_name.starts_with("test") && owners.iter().any(|o| o.ends_with("Tests"))
                    }
                    _ => false,
                };
                let is_test = has_test_attr || is_name_test;
                let (sel, k) = if !owners.is_empty() {
                    (
                        qualify_name(owners, &fn_name),
                        if is_test {
                            SymbolKind::TestCase
                        } else {
                            SymbolKind::Method
                        },
                    )
                } else if is_test {
                    (fn_name.clone(), SymbolKind::TestCase)
                } else {
                    (fn_name.clone(), SymbolKind::Function)
                };
                (sel, fn_name, k, is_test)
            }
        };

        let anchor = self.alloc_unique_anchor(&selector)?;
        let exported = is_decl_exported(scheme, node, &sym_name, self.source);

        // Outbound HTTP calls (clients and API tests) link this symbol to the routes it hits.
        collect_api_calls(
            node,
            self.source,
            scheme,
            &anchor,
            is_test,
            &mut self.api_calls,
        );

        // Language-specific route & SQL table hooks
        match scheme {
            AnchorScheme::Py => {
                collect_python_decorator_routes(&anchor, &attrs, &mut self.routes);
            }
            AnchorScheme::Go => {
                collect_go_routes(node, self.rel_path, self.source, &anchor, &mut self.routes);
                collect_go_table_refs(node, self.source, &anchor, &mut self.table_refs);
            }
            AnchorScheme::Java | AnchorScheme::Csharp | AnchorScheme::Kotlin => {
                collect_annotation_and_minimal_routes(
                    scheme,
                    node,
                    self.source,
                    &attrs,
                    route_prefix,
                    &anchor,
                    &mut self.routes,
                );
                collect_string_sql_table_refs(
                    &attrs,
                    node,
                    self.source,
                    &anchor,
                    &mut self.table_refs,
                );
            }
            AnchorScheme::Php => {
                collect_string_sql_table_refs(
                    &attrs,
                    node,
                    self.source,
                    &anchor,
                    &mut self.table_refs,
                );
            }
            _ => {}
        }

        // Preserve Python sub-function `::section` splitting on top of Tree-sitter spans!
        let mut extracted_sections = 0usize;
        if scheme == AnchorScheme::Py && owners.is_empty() && !is_test {
            let py_sections =
                crate::sections::extract_python_function_sections(self.source, start..end);
            for sec in &py_sections {
                let sec_body = &self.source[sec.byte_span.clone()];
                let sec_sel = format!("{sym_name}::{}", sec.slug);
                let sec_anchor = self.alloc_unique_anchor(&sec_sel)?;
                let sec_stub = format!("# section {}: {}", sec.slug, sec.title);
                let (sec_refs, sec_calls) = extract_section_refs_and_calls(
                    node,
                    self.source,
                    self.spec,
                    &sec.byte_span,
                    &sym_name,
                );
                collect_python_section_table_refs(
                    node,
                    self.source,
                    &sec.byte_span,
                    &sec_anchor,
                    &mut self.table_refs,
                );
                self.symbols.push(ParsedSymbol {
                    anchor: sec_anchor,
                    name: sec_sel,
                    kind: SymbolKind::CodeSection,
                    exported,
                    byte_span: sec.byte_span.clone(),
                    signature_stub: sec_stub.clone(),
                    hash: StructuralHash::from_str_content(sec_body),
                    contract_hash: StructuralHash::from_str_content(&sec_stub),
                    references: sec_refs,
                    member_calls: sec_calls,
                    enum_members: Vec::new(),
                });
                extracted_sections += 1;
            }
        }

        if scheme == AnchorScheme::Py && extracted_sections == 0 {
            collect_python_table_refs(node, self.source, &anchor, &mut self.table_refs);
        }

        let stub = match scheme {
            AnchorScheme::Py => {
                let hdr = first_non_decorator_line(body);
                if extracted_sections > 0 {
                    format!("{hdr} ... # {extracted_sections} sections")
                } else {
                    format!("{hdr} ...")
                }
            }
            AnchorScheme::Ruby => first_header_line(body, ""),
            _ => make_brace_stub(body),
        };
        let contract_src = if scheme == AnchorScheme::Py {
            first_non_decorator_line(body)
        } else {
            stub.clone()
        };

        let (references, member_calls) = if extracted_sections > 0 {
            (Vec::new(), Vec::new())
        } else {
            (
                extract_ast_identifiers(
                    node,
                    self.source,
                    self.spec.ident_kinds,
                    self.spec.stop_idents,
                    &sym_name,
                ),
                extract_ast_member_calls(node, self.source, scheme),
            )
        };

        self.symbols.push(ParsedSymbol {
            anchor,
            name: sym_name,
            kind,
            exported,
            byte_span: start..end,
            hash: StructuralHash::from_str_content(body),
            contract_hash: StructuralHash::from_str_content(&contract_src),
            signature_stub: stub,
            references,
            member_calls,
            enum_members: Vec::new(),
        });

        Ok(1 + extracted_sections)
    }

    fn handle_type_alias(
        &mut self,
        node: Node<'_>,
        owners: &[String],
        outer_start: Option<usize>,
    ) -> Result<usize, FacetError> {
        let scheme = self.scheme();
        let Some(name) = extract_decl_name(scheme, node, self.source) else {
            return Ok(0);
        };
        let start =
            attach_owned_doc_comments(self.source, outer_start.unwrap_or(node.start_byte()));
        let end = node.end_byte();
        let body = &self.source[start..end];
        let selector = qualify_name(owners, &name);
        let anchor = self.alloc_unique_anchor(&selector)?;
        let exported = is_decl_exported(scheme, node, &name, self.source);
        let stub = first_header_line(body, "");
        let refs = extract_ast_identifiers(
            node,
            self.source,
            self.spec.ident_kinds,
            self.spec.stop_idents,
            &name,
        );
        self.symbols.push(ParsedSymbol {
            anchor,
            name,
            kind: SymbolKind::TypeAlias,
            exported,
            byte_span: start..end,
            hash: StructuralHash::from_str_content(body),
            contract_hash: StructuralHash::from_str_content(&stub),
            signature_stub: stub,
            references: refs,
            member_calls: Vec::new(),
            enum_members: Vec::new(),
        });
        Ok(1)
    }

    fn handle_ruby_call(
        &mut self,
        node: Node<'_>,
        owners: &[String],
        route_prefix: Option<&str>,
    ) -> Result<usize, FacetError> {
        let Some(method_node) = node.child_by_field_name("method") else {
            return Ok(0);
        };
        let method_name = node_text(method_node, self.source).trim();
        let call_text = node_text(node, self.source);

        // 1. `require` / `require_relative`
        if matches!(method_name, "require" | "require_relative") {
            if let Some(target) = extract_first_quoted(call_text) {
                self.imports.push(ImportRecord {
                    source: target,
                    specifiers: Vec::new(),
                    is_type_only: false,
                    byte_span: node.start_byte()..node.end_byte(),
                });
            }
            return Ok(0);
        }

        // 2. ActiveRecord associations & Rails `enum` inside an enclosing class/module.
        if !owners.is_empty() {
            let owner_sel = owners.join(".");
            let owner_anchor = AnchorUri::new(AnchorScheme::Ruby, self.rel_path, &owner_sel)?;
            if matches!(method_name, "belongs_to" | "has_many" | "has_one") {
                if let Some(args) = node.child_by_field_name("arguments") {
                    let arg_text = node_text(args, self.source);
                    if let Some(pos) = arg_text.find(':') {
                        let sym: String = arg_text[pos + 1..]
                            .chars()
                            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                            .collect();
                        if !sym.is_empty() {
                            self.table_refs.push(SqlTableRef {
                                from_anchor: owner_anchor,
                                table_name: sym,
                            });
                        }
                    }
                }
                return Ok(0);
            }
            if method_name == "enum" {
                if let Some((enum_name, members)) = parse_rails_enum_call(call_text) {
                    let selector = format!("{owner_sel}.{enum_name}");
                    let anchor = self.alloc_unique_anchor(&selector)?;
                    let stub = format!("enum {enum_name} [{}]", members.join(", "));
                    self.symbols.push(ParsedSymbol {
                        anchor,
                        name: enum_name,
                        kind: SymbolKind::Enum,
                        exported: true,
                        byte_span: node.start_byte()..node.end_byte(),
                        hash: StructuralHash::from_str_content(call_text.trim()),
                        contract_hash: StructuralHash::from_str_content(&stub),
                        signature_stub: stub,
                        references: Vec::new(),
                        member_calls: Vec::new(),
                        enum_members: members,
                    });
                    return Ok(1);
                }
            }
        }

        // 3. Rails / Sinatra routes (`get '/v1/invoices', to: 'invoices#index'`)
        if let Some((http_method, path, controller_action)) =
            parse_ruby_route_call(method_name, call_text)
        {
            let handler_anchor = if let Some(action) = controller_action {
                AnchorUri::new(AnchorScheme::Ruby, self.rel_path, action)?
            } else {
                let fallback = if owners.is_empty() {
                    "routes".to_owned()
                } else {
                    owners.join(".")
                };
                AnchorUri::new(AnchorScheme::Ruby, self.rel_path, fallback)?
            };
            self.routes.push(RouteRegistration {
                method: http_method,
                path,
                handler_anchor,
            });
            return Ok(0);
        }

        // 4. RSpec `it '...' do ... end` / `specify` and nested `describe`/`context` blocks
        if let Some(block_node) = node.child_by_field_name("block") {
            if matches!(method_name, "it" | "specify") {
                let label = extract_first_quoted(call_text)
                    .map(|s| format!("test:{}", sanitize_label(&s)))
                    .unwrap_or_else(|| format!("test:line_{}", node.start_position().row + 1));
                let start = attach_owned_doc_comments(self.source, node.start_byte());
                let end = node.end_byte();
                let body = &self.source[start..end];
                let anchor = self.alloc_unique_anchor(&label)?;
                let header = first_header_line(body, "");
                self.symbols.push(ParsedSymbol {
                    anchor,
                    name: label,
                    kind: SymbolKind::TestCase,
                    exported: true,
                    byte_span: start..end,
                    hash: StructuralHash::from_str_content(body),
                    contract_hash: StructuralHash::from_str_content(&header),
                    signature_stub: header,
                    references: extract_ast_identifiers(
                        node,
                        self.source,
                        self.spec.ident_kinds,
                        self.spec.stop_idents,
                        "",
                    ),
                    member_calls: extract_ast_member_calls(node, self.source, AnchorScheme::Ruby),
                    enum_members: Vec::new(),
                });
                return Ok(1);
            }
            if matches!(method_name, "describe" | "context") {
                return self.visit_children(block_node, owners, route_prefix, None);
            }
        }

        Ok(0)
    }

    fn handle_ruby_assignment(
        &mut self,
        node: Node<'_>,
        owners: &[String],
    ) -> Result<(), FacetError> {
        if owners.is_empty() {
            return Ok(());
        }
        let Some(lhs) = node.child_by_field_name("left") else {
            return Ok(());
        };
        let Some(rhs) = node.child_by_field_name("right") else {
            return Ok(());
        };
        if node_text(lhs, self.source).trim() == "self.table_name" {
            if let Some(tbl) = extract_first_quoted(node_text(rhs, self.source)) {
                let owner_anchor =
                    AnchorUri::new(AnchorScheme::Ruby, self.rel_path, owners.join("."))?;
                self.table_refs.push(SqlTableRef {
                    from_anchor: owner_anchor,
                    table_name: tbl,
                });
            }
        }
        Ok(())
    }

    fn handle_bash_command(&mut self, node: Node<'_>) {
        let Some(cmd_name) = node.child_by_field_name("name") else {
            return;
        };
        let name = node_text(cmd_name, self.source).trim();
        if !matches!(name, "source" | ".") {
            return;
        }
        let mut cursor = node.walk();
        for ch in node.children_by_field_name("argument", &mut cursor) {
            let target = unquote(node_text(ch, self.source).trim());
            if !target.is_empty() {
                self.imports.push(ImportRecord {
                    source: target,
                    specifiers: Vec::new(),
                    is_type_only: false,
                    byte_span: node.start_byte()..node.end_byte(),
                });
                break;
            }
        }
    }

    fn handle_hcl_block(&mut self, node: Node<'_>) -> Result<usize, FacetError> {
        let mut block_type: Option<String> = None;
        let mut labels: Vec<String> = Vec::new();
        let mut cursor = node.walk();
        for ch in node.named_children(&mut cursor) {
            if ch.kind() == "identifier" && block_type.is_none() {
                block_type = Some(node_text(ch, self.source).trim().to_owned());
            } else if ch.kind() == "string_lit" {
                let lbl = unquote(node_text(ch, self.source).trim());
                if !lbl.is_empty() {
                    labels.push(lbl);
                }
            }
        }
        let Some(btype) = block_type else {
            return Ok(0);
        };
        let selector = if labels.is_empty() {
            btype.clone()
        } else {
            format!("{btype}:{}", labels.join("."))
        };
        let sym_name = labels.last().cloned().unwrap_or_else(|| btype.clone());
        let kind = match btype.as_str() {
            "resource" | "data" | "module" => SymbolKind::SchemaModel,
            "variable" | "output" | "locals" => SymbolKind::Const,
            _ => SymbolKind::Module,
        };
        let start = attach_owned_doc_comments(self.source, node.start_byte());
        let end = node.end_byte();
        let body = &self.source[start..end];
        let anchor = self.alloc_unique_anchor(&selector)?;
        let stub = make_brace_stub(body);
        let refs = extract_ast_identifiers(
            node,
            self.source,
            self.spec.ident_kinds,
            self.spec.stop_idents,
            &sym_name,
        );
        self.symbols.push(ParsedSymbol {
            anchor,
            name: sym_name,
            kind,
            exported: true,
            byte_span: start..end,
            hash: StructuralHash::from_str_content(body),
            contract_hash: StructuralHash::from_str_content(&stub),
            signature_stub: stub,
            references: refs,
            member_calls: Vec::new(),
            enum_members: Vec::new(),
        });
        Ok(1)
    }

    fn handle_html_element(&mut self, node: Node<'_>) -> Result<usize, FacetError> {
        let kind = node.kind();
        let (selector, sym_name, sym_kind) = if kind == "script_element" {
            self.script_idx += 1;
            let s = format!("script:{}", self.script_idx);
            (s.clone(), s, SymbolKind::Module)
        } else if kind == "style_element" {
            self.style_idx += 1;
            let s = format!("style:{}", self.style_idx);
            (s.clone(), s, SymbolKind::Module)
        } else {
            let (tag, id_attr) = extract_html_tag_and_id(node, self.source);
            let is_landmark = matches!(
                tag.as_str(),
                "header"
                    | "nav"
                    | "main"
                    | "section"
                    | "article"
                    | "aside"
                    | "footer"
                    | "form"
                    | "template"
                    | "dialog"
            );
            if let Some(id) = id_attr {
                let sel = format!("{tag}#{id}");
                (sel, id, SymbolKind::SceneEntity)
            } else if is_landmark {
                let sel = format!("tag:{tag}");
                (sel, tag, SymbolKind::SceneEntity)
            } else {
                return self.visit_children(node, &[], None, None);
            }
        };

        let start = node.start_byte();
        let end = node.end_byte();
        let body = &self.source[start..end];
        let anchor = self.alloc_unique_anchor(&selector)?;
        let stub = first_header_line(body, "");
        self.symbols.push(ParsedSymbol {
            anchor,
            name: sym_name,
            kind: sym_kind,
            exported: true,
            byte_span: start..end,
            hash: StructuralHash::from_str_content(body),
            contract_hash: StructuralHash::from_str_content(&stub),
            signature_stub: stub,
            references: Vec::new(),
            member_calls: Vec::new(),
            enum_members: Vec::new(),
        });
        Ok(1)
    }

    fn handle_css_rule(&mut self, node: Node<'_>) -> Result<usize, FacetError> {
        let kind = node.kind();
        let start = attach_owned_doc_comments(self.source, node.start_byte());
        let end = node.end_byte();
        let body = &self.source[start..end];
        let raw_header = body
            .split('{')
            .next()
            .unwrap_or(body)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if raw_header.is_empty() {
            return Ok(0);
        }
        let selector = if raw_header.len() > 80 {
            raw_header[..80].trim_end().to_owned()
        } else {
            raw_header
        };
        let sym_kind = if kind == "rule_set" {
            SymbolKind::Const
        } else {
            SymbolKind::Module
        };
        let anchor = self.alloc_unique_anchor(&selector)?;
        let stub = make_brace_stub(body);
        self.symbols.push(ParsedSymbol {
            anchor,
            name: selector,
            kind: sym_kind,
            exported: true,
            byte_span: start..end,
            hash: StructuralHash::from_str_content(body),
            contract_hash: StructuralHash::from_str_content(&stub),
            signature_stub: stub,
            references: Vec::new(),
            member_calls: Vec::new(),
            enum_members: Vec::new(),
        });
        Ok(1)
    }
}

fn qualify_name(owners: &[String], name: &str) -> String {
    if owners.is_empty() {
        name.to_owned()
    } else {
        format!("{}.{name}", owners.join("."))
    }
}

fn include_trailing_semicolon(scheme: AnchorScheme, source: &str, end: usize) -> usize {
    if matches!(scheme, AnchorScheme::C | AnchorScheme::Cpp)
        && source.as_bytes().get(end) == Some(&b';')
    {
        end + 1
    } else {
        end
    }
}

fn extract_decl_name(scheme: AnchorScheme, node: Node<'_>, source: &str) -> Option<String> {
    if let Some(name_node) = node.child_by_field_name("name") {
        let raw = node_text(name_node, source).trim();
        let clean = raw
            .rsplit("::")
            .next()
            .unwrap_or(raw)
            .split('<')
            .next()
            .unwrap_or(raw)
            .trim();
        if !clean.is_empty() {
            return Some(clean.to_owned());
        }
    }

    // Fallback for grammars without a `name` field (Kotlin, Swift, C typedefs, etc.).
    let mut cursor = node.walk();
    for ch in node.named_children(&mut cursor) {
        let k = ch.kind();
        let matches = match scheme {
            AnchorScheme::Kotlin => {
                matches!(k, "identifier" | "type_identifier" | "simple_identifier")
            }
            AnchorScheme::Swift => {
                matches!(k, "type_identifier" | "simple_identifier" | "user_type")
            }
            AnchorScheme::C | AnchorScheme::Cpp => {
                matches!(k, "type_identifier" | "identifier" | "field_identifier")
            }
            AnchorScheme::Ruby => matches!(k, "constant" | "scope_resolution" | "identifier"),
            AnchorScheme::Bash => k == "word",
            _ => matches!(k, "identifier" | "type_identifier" | "name"),
        };
        if matches {
            let raw = node_text(ch, source).trim();
            let clean = raw
                .rsplit("::")
                .next()
                .unwrap_or(raw)
                .split('<')
                .next()
                .unwrap_or(raw)
                .trim();
            if !clean.is_empty() {
                return Some(clean.to_owned());
            }
        }
    }
    None
}

fn extract_enum_members(scheme: AnchorScheme, node: Node<'_>, source: &str) -> Vec<String> {
    let member_kind = match scheme {
        AnchorScheme::Java => "enum_constant",
        AnchorScheme::Csharp => "enum_member_declaration",
        AnchorScheme::C | AnchorScheme::Cpp => "enumerator",
        AnchorScheme::Php => "enum_case",
        AnchorScheme::Kotlin | AnchorScheme::Swift => "enum_entry",
        _ => return Vec::new(),
    };
    let mut members = Vec::new();
    collect_nodes_of_kind(node, member_kind, &mut |m| {
        let mut found_field = false;
        let mut fc = m.walk();
        for name_node in m.children_by_field_name("name", &mut fc) {
            let name = node_text(name_node, source).trim();
            if !name.is_empty() {
                members.push(name.to_owned());
                found_field = true;
            }
        }
        if found_field {
            return;
        }
        let mut mc = m.walk();
        for ch in m.named_children(&mut mc) {
            if matches!(
                ch.kind(),
                "identifier" | "simple_identifier" | "name" | "type_identifier"
            ) {
                let name = node_text(ch, source).trim();
                if !name.is_empty() {
                    members.push(name.to_owned());
                    break;
                }
            }
        }
    });
    members
}

fn find_type_body_node<'a>(scheme: AnchorScheme, node: Node<'a>) -> Option<Node<'a>> {
    if let Some(body) = node.child_by_field_name("body") {
        return Some(body);
    }
    let body_kinds: &[&str] = match scheme {
        AnchorScheme::Py => &["block"],
        AnchorScheme::Java => &["class_body", "interface_body", "enum_body"],
        AnchorScheme::Csharp => &["declaration_list"],
        AnchorScheme::C | AnchorScheme::Cpp => &["field_declaration_list"],
        AnchorScheme::Ruby => &["body_statement"],
        AnchorScheme::Php => &["declaration_list"],
        AnchorScheme::Kotlin => &["class_body", "enum_class_body"],
        AnchorScheme::Swift => &["class_body", "enum_class_body", "protocol_body"],
        _ => &[],
    };
    let mut cursor = node.walk();
    let found = node
        .named_children(&mut cursor)
        .find(|ch| body_kinds.contains(&ch.kind()));
    found
}

fn is_decl_exported(scheme: AnchorScheme, node: Node<'_>, name: &str, source: &str) -> bool {
    match scheme {
        AnchorScheme::Py => !name.starts_with('_'),
        AnchorScheme::Go => name.chars().next().is_some_and(char::is_uppercase),
        AnchorScheme::Java
        | AnchorScheme::Csharp
        | AnchorScheme::Php
        | AnchorScheme::Kotlin
        | AnchorScheme::Swift => {
            !has_modifier_token(node, source, "private")
                && !has_modifier_token(node, source, "internal")
                && !has_modifier_token(node, source, "fileprivate")
        }
        AnchorScheme::C | AnchorScheme::Cpp => !has_modifier_token(node, source, "static"),
        _ => true,
    }
}

fn has_child_kind(node: Node<'_>, target: &str) -> bool {
    let mut cursor = node.walk();
    let found = node.children(&mut cursor).any(|c| c.kind() == target);
    found
}

fn has_direct_token(node: Node<'_>, source: &str, token: &str) -> bool {
    let mut cursor = node.walk();
    let found = node
        .children(&mut cursor)
        .any(|c| node_text(c, source).trim() == token);
    found
}

fn has_modifier_token(node: Node<'_>, source: &str, token: &str) -> bool {
    let mut cursor = node.walk();
    for ch in node.children(&mut cursor) {
        let k = ch.kind();
        let is_mod = matches!(
            k,
            "modifiers"
                | "modifier"
                | "visibility_modifier"
                | "storage_class_specifier"
                | "class_modifier"
        ) || k.ends_with("modifier");
        if is_mod && node_text(ch, source).split_whitespace().any(|w| w == token) {
            return true;
        }
    }
    false
}

fn extract_type_header_identifiers(
    node: Node<'_>,
    source: &str,
    ident_kinds: &[&str],
    stop_idents: &[&str],
    self_name: &str,
) -> Vec<String> {
    let mut out = std::collections::BTreeSet::new();
    let mut cursor = node.walk();
    for ch in node.named_children(&mut cursor) {
        if matches!(
            ch.kind(),
            "class_body"
                | "interface_body"
                | "declaration_list"
                | "field_declaration_list"
                | "body_statement"
                | "block"
                | "enum_class_body"
                | "protocol_body"
        ) {
            continue;
        }
        for id in extract_ast_identifiers(ch, source, ident_kinds, stop_idents, self_name) {
            out.insert(id);
        }
    }
    out.into_iter().collect()
}

fn extract_section_refs_and_calls(
    fn_node: Node<'_>,
    source: &str,
    spec: &LangSpec,
    span: &std::ops::Range<usize>,
    self_name: &str,
) -> (Vec<String>, Vec<MemberCallRef>) {
    let mut refs = std::collections::BTreeSet::new();
    let mut calls = std::collections::BTreeSet::new();
    walk_subtree(fn_node, &mut |cur| {
        if cur.start_byte() < span.start || cur.end_byte() > span.end {
            return;
        }
        if spec.ident_kinds.contains(&cur.kind()) {
            let raw = node_text(cur, source).trim();
            if raw.len() >= 2
                && raw != self_name
                && !spec.stop_idents.contains(&raw)
                && raw
                    .bytes()
                    .next()
                    .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
            {
                refs.insert(raw.to_owned());
            }
        }
        if cur.kind() == "call" {
            for mc in extract_ast_member_calls(cur, source, spec.scheme) {
                calls.insert(mc);
            }
        }
    });
    (refs.into_iter().collect(), calls.into_iter().collect())
}

fn collect_python_section_table_refs(
    fn_node: Node<'_>,
    source: &str,
    span: &std::ops::Range<usize>,
    anchor: &AnchorUri,
    table_refs: &mut Vec<SqlTableRef>,
) {
    let mut sub_refs = Vec::new();
    walk_subtree(fn_node, &mut |cur| {
        if cur.start_byte() >= span.start && cur.end_byte() <= span.end && cur.kind() == "string" {
            collect_python_table_refs(cur, source, anchor, &mut sub_refs);
        }
    });
    let mut seen = std::collections::BTreeSet::new();
    for tr in sub_refs {
        if seen.insert(tr.table_name.clone()) {
            table_refs.push(tr);
        }
    }
}

fn extract_html_tag_and_id(node: Node<'_>, source: &str) -> (String, Option<String>) {
    let mut tag = String::new();
    let mut id_val = None;
    let mut cursor = node.walk();
    for ch in node.named_children(&mut cursor) {
        if matches!(ch.kind(), "start_tag" | "self_closing_tag") {
            let mut tc = ch.walk();
            for part in ch.named_children(&mut tc) {
                if part.kind() == "tag_name" && tag.is_empty() {
                    tag = node_text(part, source).trim().to_ascii_lowercase();
                } else if part.kind() == "attribute" {
                    let mut attr_name = None;
                    let mut attr_val = None;
                    let mut ac = part.walk();
                    for apart in part.named_children(&mut ac) {
                        if apart.kind() == "attribute_name" {
                            attr_name = Some(node_text(apart, source).trim().to_ascii_lowercase());
                        } else if matches!(
                            apart.kind(),
                            "quoted_attribute_value" | "attribute_value"
                        ) {
                            attr_val = Some(unquote(node_text(apart, source).trim()));
                        }
                    }
                    if attr_name.as_deref() == Some("id") {
                        if let Some(v) = attr_val.filter(|s| !s.is_empty()) {
                            id_val = Some(v);
                        }
                    }
                }
            }
            break;
        }
    }
    (tag, id_val)
}

fn make_brace_stub(body: &str) -> String {
    body.find('{').map_or_else(
        || first_header_line(body, ""),
        |p| format!("{} {{ ... }}", body[..p].trim_end()),
    )
}

fn first_header_line(body: &str, suffix: &str) -> String {
    let line = body
        .lines()
        .map(str::trim)
        .find(|l| {
            !l.is_empty()
                && !l.starts_with("//")
                && !l.starts_with('#')
                && !l.starts_with("/*")
                && !l.starts_with('*')
        })
        .unwrap_or("");
    format!("{line}{suffix}")
}

fn first_non_decorator_line(body: &str) -> String {
    body.lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('#') && !l.starts_with('@'))
        .unwrap_or("")
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::{parse_treesitter_file, validate_treesitter_syntax};
    use crate::{parse_file, validate_syntax, SymbolKind};
    use facet_core::AnchorScheme;

    #[test]
    fn parses_python_fastapi_routes_enum_members_and_class_methods() {
        let src = r#"
from enum import Enum
from billing.repo import InvoiceRepo

class InvoiceStatus(Enum):
    DRAFT = "draft"
    PAID = "paid"

class BillingService:
    async def delete_tax_id(self, tax_id: str):
        return await self.repo.remove_tax_id(tax_id)

@router.delete("/account/tax-ids/{tax_id}")
async def handle_delete_tax_id(tax_id: str, service: BillingService):
    return await service.delete_tax_id(tax_id)

def test_delete_tax_id():
    assert True
"#;
        validate_syntax("billing/routes.py", AnchorScheme::Py, src).expect("valid python");
        let parsed = parse_file("billing/routes.py", src).expect("parse py");
        assert_eq!(parsed.imports.len(), 2);
        let en = parsed
            .symbols
            .iter()
            .find(|s| s.name == "InvoiceStatus")
            .expect("enum");
        assert_eq!(en.kind, SymbolKind::Enum);
        assert_eq!(en.enum_members, vec!["DRAFT", "PAID"]);

        let method = parsed
            .symbols
            .iter()
            .find(|s| s.anchor.selector() == "BillingService.delete_tax_id")
            .expect("method");
        assert_eq!(method.kind, SymbolKind::Method);
        assert!(method
            .member_calls
            .iter()
            .any(|m| m.method == "remove_tax_id" && m.receiver_hint.as_deref() == Some("repo")));

        assert!(parsed
            .routes
            .iter()
            .any(|r| r.method == "DELETE" && r.path == "/account/tax-ids/{tax_id}"));
        assert!(parsed
            .symbols
            .iter()
            .any(|s| s.name == "test_delete_tax_id" && s.kind == SymbolKind::TestCase));
    }

    #[test]
    fn splits_large_python_function_sections_on_treesitter_span() {
        let mut src = String::from(
            "def build_tower_facade(bm, mats):\n    out = []\n    stone = mats.slot('stone')\n\n",
        );
        src.push_str("    # ---- 1. Structural Piers ----\n");
        for i in 0..30 {
            src.push_str(&format!("    out.append(make_pier({i}, stone))\n"));
        }
        src.push_str("\n    # ---- 2. Balcony Glass Guards ----\n");
        for i in 0..30 {
            src.push_str(&format!("    out.append(make_glass({i}, stone))\n"));
        }
        src.push_str("    return out\n");

        let parsed = parse_file("builders/tower.py", &src).expect("parse py sections");
        let sections: Vec<&str> = parsed
            .symbols
            .iter()
            .filter(|s| s.kind == SymbolKind::CodeSection)
            .map(|s| s.anchor.selector())
            .collect();
        assert_eq!(
            sections.len(),
            3,
            "expected preamble + 2 sections: {sections:?}"
        );
        assert!(sections.contains(&"build_tower_facade::preamble"));
    }

    #[test]
    fn parses_go_receivers_enums_routes_sql_and_tests() {
        let src = r#"package billing

import (
	"context"
	"net/http"
)

type InvoiceStatus int

const (
	InvoiceDraft InvoiceStatus = iota
	InvoicePaid
	InvoiceVoid
)

type BillingService struct {
	repo *Repo
}

// CreateInvoice creates an invoice and stores it in PostgreSQL.
func (s *BillingService) CreateInvoice(ctx context.Context) error {
	// Braces inside raw string literals must not break CST spans:
	q := `SELECT id, '{}' FROM invoices WHERE status = 'paid'`
	return s.repo.Save(ctx, q)
}

func RegisterRoutes(r *Router, svc *BillingService) {
	r.POST("/v1/invoices", svc.CreateInvoice)
}

func TestCreateInvoice(t *testing.T) {
	_ = t
}
"#;
        validate_syntax("pkg/billing/service_test.go", AnchorScheme::Go, src).expect("valid go");
        let parsed = parse_file("pkg/billing/service_test.go", src).expect("parse go");
        assert_eq!(parsed.imports.len(), 2);

        let en = parsed
            .symbols
            .iter()
            .find(|s| s.kind == SymbolKind::Enum)
            .expect("iota enum");
        assert_eq!(en.name, "InvoiceStatus");
        assert_eq!(
            en.enum_members,
            vec!["InvoiceDraft", "InvoicePaid", "InvoiceVoid"]
        );

        let method = parsed
            .symbols
            .iter()
            .find(|s| s.anchor.selector() == "BillingService.CreateInvoice")
            .expect("receiver method");
        assert_eq!(method.kind, SymbolKind::Method);
        assert!(method.member_calls.iter().any(|m| m.method == "Save"));

        assert!(parsed
            .routes
            .iter()
            .any(|r| r.method == "POST" && r.path == "/v1/invoices"));
        assert!(parsed.table_refs.iter().any(|t| t.table_name == "invoices"));
        assert!(parsed
            .symbols
            .iter()
            .any(|s| s.name == "TestCreateInvoice" && s.kind == SymbolKind::TestCase));
    }

    #[test]
    fn go_http_client_calls_are_not_route_registrations() {
        let src = r#"package billing

func FetchInvoices(client *http.Client, cache *Cache) {
	client.Get("/v1/invoices")
	client.Post("/v1/invoices", "application/json", nil)
	client.Delete("/v1/invoices/7", nil)
	cache.Get("/v1/invoices", &out)
}
"#;
        let parsed = parse_file("pkg/billing/fetch.go", src).expect("parse go");

        assert_eq!(
            parsed.routes,
            Vec::new(),
            "client calls registered as routes"
        );
    }

    #[test]
    fn go_routes_with_inline_and_chained_handlers_are_still_registered() {
        let src = r#"package billing

func RegisterRoutes(r *Router, h *Handlers) {
	r.Get("/v1/invoices", h.List)
	r.POST("/v1/invoices", auth, h.Create)
	r.Delete("/v1/invoices/{id}", func(w http.ResponseWriter, req *http.Request) {})
	r.Put("/v1/invoices/{id}", wrap(h.Update))
	mux.HandleFunc("PATCH /v1/invoices/{id}", h.Patch)
}
"#;
        let parsed = parse_file("pkg/billing/routes.go", src).expect("parse go");

        let mut registered: Vec<(&str, &str)> = parsed
            .routes
            .iter()
            .map(|r| (r.method.as_str(), r.path.as_str()))
            .collect();
        registered.sort_unstable();
        assert_eq!(
            registered,
            vec![
                ("DELETE", "/v1/invoices/{id}"),
                ("GET", "/v1/invoices"),
                ("PATCH", "/v1/invoices/{id}"),
                ("POST", "/v1/invoices"),
                ("PUT", "/v1/invoices/{id}"),
            ]
        );
    }

    #[test]
    fn a_go_route_with_middleware_is_handled_by_its_last_argument() {
        let src = r#"package billing

func RegisterRoutes(r *Router) {
	r.POST("/v1/invoices", RequireAuth, CreateInvoice)
}
"#;
        let parsed = parse_file("pkg/billing/routes.go", src).expect("parse go");

        let handlers: Vec<&str> = parsed
            .routes
            .iter()
            .map(|r| r.handler_anchor.selector())
            .collect();
        assert_eq!(handlers, vec!["CreateInvoice"]);
    }

    #[test]
    fn parses_java_spring_controller_enum_jpa_and_test() {
        let src = r#"package com.acme.billing;

import org.springframework.web.bind.annotation.*;

public enum RefundStatus {
    PENDING,
    APPROVED,
    REJECTED
}

@RestController
@RequestMapping("/v1/billing")
@Table(name = "refunds")
public class RefundController {
    @PostMapping("/payments/{id}/refunds")
    public RefundDto createRefund(String id) {
        return refundService.issueRefund(id);
    }

    @Test
    public void testsRefundCreation() {
        createRefund("123");
    }
}
"#;
        validate_syntax("src/RefundController.java", AnchorScheme::Java, src).expect("valid java");
        let parsed = parse_file("src/RefundController.java", src).expect("java");
        let en = parsed
            .symbols
            .iter()
            .find(|s| s.name == "RefundStatus")
            .expect("enum");
        assert_eq!(en.kind, SymbolKind::Enum);
        assert_eq!(en.enum_members, vec!["PENDING", "APPROVED", "REJECTED"]);

        assert!(parsed
            .symbols
            .iter()
            .any(|s| s.anchor.selector() == "RefundController.createRefund"
                && s.kind == SymbolKind::Method));
        assert!(parsed.symbols.iter().any(|s| s.anchor.selector()
            == "RefundController.testsRefundCreation"
            && s.kind == SymbolKind::TestCase));
        assert!(parsed
            .routes
            .iter()
            .any(|r| r.method == "POST" && r.path == "/v1/billing/payments/:id/refunds"));
        assert!(parsed.table_refs.iter().any(|t| t.table_name == "refunds"));
    }

    #[test]
    fn parses_csharp_aspnet_and_cpp_out_of_line_methods() {
        let cs_src = r#"using Microsoft.AspNetCore.Mvc;

namespace Acme.Billing;

public enum TaxType { Vat, Ein }

[Route("api/tax-ids")]
public class TaxIdsController
{
    [HttpDelete("{id}")]
    public Task DeleteTaxId(string id)
    {
        return _accounts.RemoveTaxId(id);
    }

    [Fact]
    public void RejectsMissingTaxId()
    {
        DeleteTaxId("none");
    }
}
"#;
        validate_syntax("Api/TaxIdsController.cs", AnchorScheme::Csharp, cs_src)
            .expect("valid csharp");
        let cs = parse_file("Api/TaxIdsController.cs", cs_src).expect("cs");
        assert!(cs
            .symbols
            .iter()
            .any(|s| s.name == "TaxType" && s.enum_members == vec!["Vat", "Ein"]));
        assert!(cs
            .routes
            .iter()
            .any(|r| r.method == "DELETE" && r.path == "/api/tax-ids/:id"));
        assert!(cs
            .symbols
            .iter()
            .any(|s| s.name == "RejectsMissingTaxId" && s.kind == SymbolKind::TestCase));

        let cpp_src = r#"#include "ledger.hpp"

enum class LedgerState { Open, Closed };

class LedgerEngine {
public:
    void postEntry(int amount) {
        storage_->writeRow(amount);
    }
};

void LedgerEngine::reconcile() {
    postEntry(100);
}

TEST(LedgerSuite, ReconcilesBalance) {
    LedgerEngine eng;
    eng.reconcile();
}
"#;
        validate_syntax("src/ledger.cpp", AnchorScheme::Cpp, cpp_src).expect("valid cpp");
        let cpp = parse_file("src/ledger.cpp", cpp_src).expect("cpp");
        assert_eq!(cpp.imports.len(), 1);
        assert!(cpp
            .symbols
            .iter()
            .any(|s| s.name == "LedgerState" && s.enum_members == vec!["Open", "Closed"]));
        assert!(cpp.symbols.iter().any(
            |s| s.anchor.selector() == "LedgerEngine.reconcile" && s.kind == SymbolKind::Method
        ));
        assert!(cpp
            .symbols
            .iter()
            .any(|s| s.kind == SymbolKind::TestCase
                && s.name == "test:LedgerSuite_ReconcilesBalance"));
    }

    #[test]
    fn parses_ruby_rails_class_methods_enum_activerecord_routes_and_rspec() {
        let src = r#"require_relative 'billing_helper'

class Invoice < ApplicationRecord
  self.table_name = 'invoices'
  belongs_to :account
  enum :status, { draft: 0, paid: 1, void: 2 }

  def calculate_total(tax_rate)
    if tax_rate > 0
      subtotal * (1 + tax_rate)
    end
  end
end

get '/v1/invoices', to: 'invoices#index'

it 'calculates invoice total' do
  expect(Invoice.new.calculate_total(0.1)).to be > 0
end
"#;
        validate_syntax("app/models/invoice.rb", AnchorScheme::Ruby, src).expect("valid ruby");
        let parsed = parse_file("app/models/invoice.rb", src).expect("ruby parse");
        assert_eq!(parsed.imports.len(), 1);
        assert!(parsed
            .symbols
            .iter()
            .any(|s| s.anchor.selector() == "Invoice.calculate_total"
                && s.kind == SymbolKind::Method));
        let en = parsed
            .symbols
            .iter()
            .find(|s| s.kind == SymbolKind::Enum)
            .expect("rails enum");
        assert_eq!(en.enum_members, vec!["draft", "paid", "void"]);
        assert!(parsed.table_refs.iter().any(|t| t.table_name == "invoices"));
        assert!(parsed.table_refs.iter().any(|t| t.table_name == "account"));
        assert!(parsed
            .routes
            .iter()
            .any(|r| r.method == "GET" && r.path == "/v1/invoices"));
        assert!(parsed
            .symbols
            .iter()
            .any(|s| s.kind == SymbolKind::TestCase && s.name == "test:calculates_invoice_total"));
    }

    #[test]
    fn rejects_real_syntax_errors_across_treesitter_languages() {
        let broken_cases = [
            ("broken.py", AnchorScheme::Py, "def broken(:\n    pass\n"),
            (
                "broken.rb",
                AnchorScheme::Ruby,
                "class Foo\n  def bar\n    1 + \n",
            ),
            (
                "broken.go",
                AnchorScheme::Go,
                "package main\nfunc broken( { return }\n",
            ),
            (
                "Broken.java",
                AnchorScheme::Java,
                "public class Broken { void f( { } }\n",
            ),
            (
                "Broken.cs",
                AnchorScheme::Csharp,
                "public class Broken { void F( { } }\n",
            ),
            ("broken.c", AnchorScheme::C, "int main( { return 0; }\n"),
            ("broken.cpp", AnchorScheme::Cpp, "int main( { return 0; }\n"),
            (
                "broken.php",
                AnchorScheme::Php,
                "<?php function broken( { return 1; }\n",
            ),
            (
                "Broken.kt",
                AnchorScheme::Kotlin,
                "fun broken( { return }\n",
            ),
            (
                "Broken.swift",
                AnchorScheme::Swift,
                "func broken( -> Int { return 1 }\n",
            ),
            (
                "broken.sh",
                AnchorScheme::Bash,
                "if [ true ; then\n  echo hi\n",
            ),
            (
                "broken.tf",
                AnchorScheme::Hcl,
                "resource \"aws_s3_bucket\" \"x\" {\n  bucket = \n",
            ),
            ("broken.css", AnchorScheme::Css, ".btn { color: ;;; {{{ }\n"),
        ];
        for (path, scheme, src) in broken_cases {
            let err = validate_treesitter_syntax(path, scheme, src)
                .expect_err(&format!("expected syntax error for {path}"));
            assert!(
                matches!(err, facet_core::FacetError::ParseError { .. }),
                "unexpected error variant for {path}: {err:?}"
            );
        }
    }

    #[test]
    fn ast_identifiers_ignore_comments_and_string_literals() {
        let src = r#"def compute_price(amount):
    # PhantomCommentHelper should NOT be extracted as a reference
    msg = "PhantomStringSymbol should also NOT be extracted"
    return apply_discount(amount)
"#;
        let parsed =
            parse_treesitter_file("billing/pricing.py", AnchorScheme::Py, src).expect("parse py");
        let sym = parsed
            .symbols
            .iter()
            .find(|s| s.name == "compute_price")
            .expect("compute_price");
        assert!(sym.references.iter().any(|r| r == "apply_discount"));
        assert!(!sym.references.iter().any(|r| r == "PhantomCommentHelper"));
        assert!(!sym.references.iter().any(|r| r == "PhantomStringSymbol"));
    }

    #[test]
    fn parses_extended_treesitter_languages_via_langspec() {
        // C
        let c_src = "#include \"math_ops.h\"\nenum Mode { Fast, Safe };\nstruct Vec2 { int x; int y; };\nint add_vec(struct Vec2 a) { return a.x + a.y; }\n";
        let c = parse_file("src/vec.c", c_src).expect("c");
        assert_eq!(c.imports.len(), 1);
        assert!(c
            .symbols
            .iter()
            .any(|s| s.name == "Mode" && s.enum_members == vec!["Fast", "Safe"]));
        assert!(c
            .symbols
            .iter()
            .any(|s| s.name == "add_vec" && s.kind == SymbolKind::Function));

        // PHP
        let php_src = "<?php\nuse App\\Billing\\Ledger;\nenum Currency: string { case USD = 'usd'; case EUR = 'eur'; }\nclass InvoiceController {\n  public function create($ledger) { return $ledger->recordEntry(); }\n}\n";
        let php = parse_file("app/InvoiceController.php", php_src).expect("php");
        assert_eq!(php.imports.len(), 1);
        assert!(php
            .symbols
            .iter()
            .any(|s| s.name == "Currency" && s.enum_members == vec!["USD", "EUR"]));
        assert!(php
            .symbols
            .iter()
            .any(|s| s.anchor.selector() == "InvoiceController.create"
                && s.kind == SymbolKind::Method));

        // Kotlin
        let kt_src = "import com.acme.Repo\nenum class Plan { FREE, PRO }\nclass BillingService {\n  fun charge(repo: Repo) { repo.saveInvoice() }\n}\n";
        let kt = parse_file("src/BillingService.kt", kt_src).expect("kt");
        assert_eq!(kt.imports.len(), 1);
        assert!(kt
            .symbols
            .iter()
            .any(|s| s.name == "Plan" && s.enum_members == vec!["FREE", "PRO"]));
        assert!(kt.symbols.iter().any(
            |s| s.anchor.selector() == "BillingService.charge" && s.kind == SymbolKind::Method
        ));

        // Swift
        let swift_src = "import Foundation\nenum Status { case draft, paid }\nprotocol Payable { func pay() }\nstruct InvoiceService {\n  func settle(client: Gateway) { client.capturePayment() }\n}\n";
        let sw = parse_file("Sources/InvoiceService.swift", swift_src).expect("swift");
        assert_eq!(sw.imports.len(), 1);
        assert!(sw
            .symbols
            .iter()
            .any(|s| s.name == "Status" && s.enum_members == vec!["draft", "paid"]));
        assert!(sw
            .symbols
            .iter()
            .any(|s| s.name == "Payable" && s.kind == SymbolKind::Interface));
        assert!(sw.symbols.iter().any(
            |s| s.anchor.selector() == "InvoiceService.settle" && s.kind == SymbolKind::Method
        ));

        // Bash
        let sh_src = "source ./common.sh\ndeploy_service() {\n  build_artifact\n}\n";
        let sh = parse_file("scripts/deploy.sh", sh_src).expect("bash");
        assert_eq!(sh.imports.len(), 1);
        assert!(sh
            .symbols
            .iter()
            .any(|s| s.name == "deploy_service" && s.kind == SymbolKind::Function));

        // HCL / Terraform
        let hcl_src = "variable \"region\" { default = \"us-east-1\" }\nresource \"aws_s3_bucket\" \"assets\" {\n  bucket = var.region\n}\n";
        let hcl = parse_file("infra/main.tf", hcl_src).expect("hcl");
        assert!(hcl
            .symbols
            .iter()
            .any(|s| s.anchor.selector() == "variable:region"));
        assert!(hcl
            .symbols
            .iter()
            .any(|s| s.anchor.selector() == "resource:aws_s3_bucket.assets"));

        // HTML
        let html_src = "<html><body><section id=\"hero\"><h1>Facet</h1></section><form id=\"checkout\"></form></body></html>\n";
        let html = parse_file("web/index.html", html_src).expect("html");
        assert!(html
            .symbols
            .iter()
            .any(|s| s.anchor.selector() == "section#hero"));
        assert!(html
            .symbols
            .iter()
            .any(|s| s.anchor.selector() == "form#checkout"));

        // CSS
        let css_src = "@import \"tokens.css\";\n.btn-primary { color: white; }\n@keyframes fadeIn { from { opacity: 0; } to { opacity: 1; } }\n";
        let css = parse_file("web/styles.css", css_src).expect("css");
        assert_eq!(css.imports.len(), 1);
        assert!(css
            .symbols
            .iter()
            .any(|s| s.anchor.selector() == ".btn-primary"));
        assert!(css
            .symbols
            .iter()
            .any(|s| s.anchor.selector() == "@keyframes fadeIn"));
    }
}
