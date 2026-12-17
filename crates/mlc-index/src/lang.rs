//! Supported languages, their tree-sitter grammars and hand-written symbol queries.
//!
//! Query conventions: every pattern captures the definition node as `@def.<kind>`
//! (kind ∈ function, method, struct, enum, trait, interface, class, type, constant,
//! variable, macro, field, module) and its name node as `@name`. When two patterns
//! match the same name node, the one written first wins.

use std::sync::OnceLock;

use mlc_protocol::SymbolKind;
use serde::{Deserialize, Serialize};
use tree_sitter::{Language, Node, Query};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Lang {
    Rust,
    TypeScript,
    Tsx,
    JavaScript,
    Python,
    Go,
    C,
}

impl Lang {
    pub const ALL: [Lang; 7] =
        [Lang::Rust, Lang::TypeScript, Lang::Tsx, Lang::JavaScript, Lang::Python, Lang::Go, Lang::C];

    /// Detect the language from a path's extension.
    pub fn from_path(path: &str) -> Option<Lang> {
        let file = path.rsplit('/').next().unwrap_or(path);
        let ext = file.rsplit_once('.')?.1;
        Some(match ext {
            "rs" => Lang::Rust,
            "ts" | "mts" | "cts" => Lang::TypeScript,
            "tsx" => Lang::Tsx,
            "js" | "mjs" | "cjs" | "jsx" => Lang::JavaScript,
            "py" | "pyi" => Lang::Python,
            "go" => Lang::Go,
            "c" | "h" => Lang::C,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Lang::Rust => "rust",
            Lang::TypeScript => "typescript",
            Lang::Tsx => "tsx",
            Lang::JavaScript => "javascript",
            Lang::Python => "python",
            Lang::Go => "go",
            Lang::C => "c",
        }
    }

    fn idx(self) -> usize {
        self as usize
    }

    pub fn language(self) -> Language {
        match self {
            Lang::Rust => tree_sitter_rust::LANGUAGE.into(),
            Lang::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            Lang::Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
            Lang::JavaScript => tree_sitter_javascript::LANGUAGE.into(),
            Lang::Python => tree_sitter_python::LANGUAGE.into(),
            Lang::Go => tree_sitter_go::LANGUAGE.into(),
            Lang::C => tree_sitter_c::LANGUAGE.into(),
        }
    }

    fn query_source(self) -> &'static str {
        match self {
            Lang::Rust => RUST_QUERY,
            Lang::TypeScript | Lang::Tsx => TS_QUERY,
            Lang::JavaScript => JS_QUERY,
            Lang::Python => PY_QUERY,
            Lang::Go => GO_QUERY,
            Lang::C => C_QUERY,
        }
    }

    /// The compiled symbol query for this language (compiled once, shared by all threads).
    pub(crate) fn query(self) -> &'static CompiledQuery {
        static CELLS: [OnceLock<CompiledQuery>; 7] = [
            OnceLock::new(),
            OnceLock::new(),
            OnceLock::new(),
            OnceLock::new(),
            OnceLock::new(),
            OnceLock::new(),
            OnceLock::new(),
        ];
        CELLS[self.idx()].get_or_init(|| CompiledQuery::new(self))
    }

    /// Nodes that may wrap a definition on the same line and should be part of its
    /// signature (`export const …`, `type Foo struct`, `typedef struct …`).
    pub(crate) fn is_sig_wrapper(self, kind: &str) -> bool {
        match self {
            Lang::TypeScript | Lang::Tsx | Lang::JavaScript => matches!(
                kind,
                "export_statement" | "lexical_declaration" | "variable_declaration" | "ambient_declaration"
            ),
            Lang::Go => matches!(kind, "type_declaration" | "const_declaration" | "var_declaration"),
            Lang::C => matches!(kind, "type_definition"),
            Lang::Rust | Lang::Python => false,
        }
    }

    /// Classify an ancestor node as a scope container.
    pub(crate) fn container(self, node: Node<'_>, src: &[u8]) -> Option<Container> {
        let kind = node.kind();
        let field_text = |f: &str| node.child_by_field_name(f).map(|n| text(n, src));
        match self {
            Lang::Rust => match kind {
                "impl_item" => {
                    let ty = field_text("type").unwrap_or_default();
                    let display = match field_text("trait") {
                        Some(tr) => format!("impl {tr} for {ty}"),
                        None => format!("impl {ty}"),
                    };
                    Some(Container::typed(display, strip_generics(&ty), true))
                }
                "trait_item" => named(node, src, "trait", true, false),
                "struct_item" | "union_item" => named(node, src, "struct", true, false),
                "enum_item" => named(node, src, "enum", true, false),
                "mod_item" => named(node, src, "mod", false, false),
                "function_item" => named(node, src, "fn", false, true),
                "closure_expression" => Some(Container::anon_fn()),
                _ => None,
            },
            Lang::TypeScript | Lang::Tsx | Lang::JavaScript => match kind {
                "class_declaration" | "abstract_class_declaration" | "class" => match field_text("name") {
                    Some(n) => Some(Container::typed(format!("class {n}"), n, false)),
                    None => Some(Container { label: None, type_like: true, fn_like: false, header: false }),
                },
                "interface_declaration" => named(node, src, "interface", true, false),
                "enum_declaration" => named(node, src, "enum", true, false),
                "internal_module" | "module" => named(node, src, "namespace", false, false),
                "function_declaration" | "generator_function_declaration" => {
                    named(node, src, "function", false, true)
                }
                "method_definition" => named(node, src, "method", false, true),
                "arrow_function" | "function_expression" | "function" | "generator_function" => {
                    Some(Container::anon_fn())
                }
                _ => None,
            },
            Lang::Python => match kind {
                "class_definition" => named(node, src, "class", true, false),
                "function_definition" => named(node, src, "def", false, true),
                "lambda" => Some(Container::anon_fn()),
                _ => None,
            },
            Lang::Go => match kind {
                "type_spec" => named(node, src, "type", true, false),
                "function_declaration" | "method_declaration" => named(node, src, "func", false, true),
                "func_literal" => Some(Container::anon_fn()),
                _ => None,
            },
            Lang::C => match kind {
                "struct_specifier" | "union_specifier" => match field_text("name") {
                    Some(n) => Some(Container::typed(format!("struct {n}"), n, false)),
                    None => Some(Container { label: None, type_like: true, fn_like: false, header: false }),
                },
                "enum_specifier" => match field_text("name") {
                    Some(n) => Some(Container::typed(format!("enum {n}"), n, false)),
                    None => Some(Container { label: None, type_like: true, fn_like: false, header: false }),
                },
                "function_definition" => Some(Container::anon_fn()),
                _ => None,
            },
        }
    }
}

/// A scope container found among a definition's ancestors.
pub(crate) struct Container {
    /// `(display, bare name)`, e.g. `("impl Foo", "Foo")`.
    pub label: Option<(String, String)>,
    /// Members of this container that are functions are methods.
    pub type_like: bool,
    /// Definitions inside are local (not part of the file's API).
    pub fn_like: bool,
    /// The container itself is not a symbol (e.g. a Rust `impl` block), so outlines
    /// render it as a header line.
    pub header: bool,
}

impl Container {
    fn typed(display: String, name: String, header: bool) -> Self {
        Container { label: Some((display, name)), type_like: true, fn_like: false, header }
    }
    fn anon_fn() -> Self {
        Container { label: None, type_like: false, fn_like: true, header: false }
    }
}

fn named(node: Node<'_>, src: &[u8], prefix: &str, type_like: bool, fn_like: bool) -> Option<Container> {
    let name = node.child_by_field_name("name").map(|n| text(n, src));
    Some(Container {
        label: name.map(|n| (format!("{prefix} {n}"), n)),
        type_like,
        fn_like,
        header: false,
    })
}

pub(crate) fn text(node: Node<'_>, src: &[u8]) -> String {
    let raw = String::from_utf8_lossy(&src[node.byte_range()]);
    collapse_ws(&raw)
}

/// Collapse runs of whitespace into single spaces and trim.
pub(crate) fn collapse_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut pending_space = false;
    for c in s.chars() {
        if c.is_whitespace() {
            pending_space = true;
        } else {
            if pending_space && !out.is_empty() {
                out.push(' ');
            }
            pending_space = false;
            out.push(c);
        }
    }
    out
}

/// `Foo<T>` → `Foo`, `&mut Bar` → `Bar`, `module::Baz<X>` → `module::Baz`.
pub(crate) fn strip_generics(ty: &str) -> String {
    let base = ty.split('<').next().unwrap_or(ty);
    base.trim_start_matches('&').trim_start_matches("mut ").trim_start_matches('*').trim().to_string()
}

pub(crate) struct CompiledQuery {
    pub query: Query,
    pub name_idx: u32,
    /// Capture index → definition kind (None for `@name` / unknown captures).
    pub def_kinds: Vec<Option<SymbolKind>>,
}

impl CompiledQuery {
    fn new(lang: Lang) -> Self {
        let query = Query::new(&lang.language(), lang.query_source())
            .unwrap_or_else(|e| panic!("mlc-index: invalid {} symbol query: {e}", lang.name()));
        let names = query.capture_names();
        let name_idx = query.capture_index_for_name("name").expect("query has @name");
        let def_kinds = names
            .iter()
            .map(|n| n.strip_prefix("def.").map(kind_from_capture))
            .collect();
        CompiledQuery { query, name_idx, def_kinds }
    }
}

fn kind_from_capture(s: &str) -> SymbolKind {
    match s {
        "module" => SymbolKind::Module,
        "function" => SymbolKind::Function,
        "method" => SymbolKind::Method,
        "struct" => SymbolKind::Struct,
        "enum" => SymbolKind::Enum,
        "trait" => SymbolKind::Trait,
        "interface" => SymbolKind::Interface,
        "class" => SymbolKind::Class,
        "type" => SymbolKind::Type,
        "constant" => SymbolKind::Constant,
        "variable" => SymbolKind::Variable,
        "macro" => SymbolKind::Macro,
        "field" => SymbolKind::Field,
        _ => SymbolKind::Other,
    }
}

// ─────────────────────────────────── queries ──────────────────────────────────

const RUST_QUERY: &str = r#"
(function_item name: (identifier) @name) @def.function
(function_signature_item name: (identifier) @name) @def.function
(struct_item name: (type_identifier) @name) @def.struct
(union_item name: (type_identifier) @name) @def.struct
(enum_item name: (type_identifier) @name) @def.enum
(enum_variant name: (identifier) @name) @def.constant
(trait_item name: (type_identifier) @name) @def.trait
(type_item name: (type_identifier) @name) @def.type
(associated_type name: (type_identifier) @name) @def.type
(const_item name: (identifier) @name) @def.constant
(static_item name: (identifier) @name) @def.constant
(mod_item name: (identifier) @name) @def.module
(macro_definition name: (identifier) @name) @def.macro
(field_declaration name: (field_identifier) @name) @def.field
"#;

const TS_QUERY: &str = r#"
(function_declaration name: (identifier) @name) @def.function
(generator_function_declaration name: (identifier) @name) @def.function
(function_signature name: (identifier) @name) @def.function
(class_declaration name: (type_identifier) @name) @def.class
(abstract_class_declaration name: (type_identifier) @name) @def.class
(interface_declaration name: (type_identifier) @name) @def.interface
(type_alias_declaration name: (type_identifier) @name) @def.type
(enum_declaration name: (identifier) @name) @def.enum
(enum_body (property_identifier) @name @def.constant)
(enum_body (enum_assignment name: (property_identifier) @name) @def.constant)
(internal_module name: (identifier) @name) @def.module
(module name: (identifier) @name) @def.module
(method_definition name: (property_identifier) @name) @def.method
(method_signature name: (property_identifier) @name) @def.method
(abstract_method_signature name: (property_identifier) @name) @def.method
(public_field_definition name: (property_identifier) @name) @def.field
(property_signature name: (property_identifier) @name) @def.field
(variable_declarator name: (identifier) @name value: [(arrow_function) (function_expression) (generator_function)]) @def.function
(variable_declarator name: (identifier) @name) @def.variable
"#;

const JS_QUERY: &str = r#"
(function_declaration name: (identifier) @name) @def.function
(generator_function_declaration name: (identifier) @name) @def.function
(class_declaration name: (identifier) @name) @def.class
(method_definition name: (property_identifier) @name) @def.method
(field_definition property: (property_identifier) @name) @def.field
(variable_declarator name: (identifier) @name value: [(arrow_function) (function_expression) (generator_function)]) @def.function
(variable_declarator name: (identifier) @name) @def.variable
"#;

const PY_QUERY: &str = r#"
(class_definition name: (identifier) @name) @def.class
(function_definition name: (identifier) @name) @def.function
(module (expression_statement (assignment left: (identifier) @name)) @def.variable)
(class_definition body: (block (expression_statement (assignment left: (identifier) @name)) @def.field))
"#;

const GO_QUERY: &str = r#"
(function_declaration name: (identifier) @name) @def.function
(method_declaration name: (field_identifier) @name) @def.method
(type_spec name: (type_identifier) @name type: (struct_type)) @def.struct
(type_spec name: (type_identifier) @name type: (interface_type)) @def.interface
(type_spec name: (type_identifier) @name) @def.type
(type_alias name: (type_identifier) @name) @def.type
(method_elem name: (field_identifier) @name) @def.method
(field_declaration name: (field_identifier) @name) @def.field
(const_spec name: (identifier) @name) @def.constant
(var_spec name: (identifier) @name) @def.variable
"#;

const C_QUERY: &str = r#"
(function_definition declarator: (function_declarator declarator: (identifier) @name)) @def.function
(function_definition declarator: (pointer_declarator declarator: (function_declarator declarator: (identifier) @name))) @def.function
(function_definition declarator: (pointer_declarator declarator: (pointer_declarator declarator: (function_declarator declarator: (identifier) @name)))) @def.function
(declaration declarator: (function_declarator declarator: (identifier) @name)) @def.function
(declaration declarator: (pointer_declarator declarator: (function_declarator declarator: (identifier) @name))) @def.function
(struct_specifier name: (type_identifier) @name body: (field_declaration_list)) @def.struct
(union_specifier name: (type_identifier) @name body: (field_declaration_list)) @def.struct
(enum_specifier name: (type_identifier) @name body: (enumerator_list)) @def.enum
(type_definition declarator: (type_identifier) @name) @def.type
(type_definition declarator: (pointer_declarator declarator: (type_identifier) @name)) @def.type
(enumerator name: (identifier) @name) @def.constant
(preproc_def name: (identifier) @name) @def.macro
(preproc_function_def name: (identifier) @name) @def.macro
(field_declaration declarator: (field_identifier) @name) @def.field
(field_declaration declarator: (pointer_declarator declarator: (field_identifier) @name)) @def.field
(field_declaration declarator: (array_declarator declarator: (field_identifier) @name)) @def.field
(translation_unit (declaration declarator: (init_declarator declarator: (identifier) @name)) @def.variable)
(translation_unit (declaration declarator: (identifier) @name) @def.variable)
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_queries_compile() {
        for lang in Lang::ALL {
            let q = lang.query();
            assert!(q.def_kinds.iter().any(|k| k.is_some()), "{lang:?}");
        }
    }

    #[test]
    fn detects_languages() {
        assert_eq!(Lang::from_path("src/main.rs"), Some(Lang::Rust));
        assert_eq!(Lang::from_path("a/b.tsx"), Some(Lang::Tsx));
        assert_eq!(Lang::from_path("x.d.ts"), Some(Lang::TypeScript));
        assert_eq!(Lang::from_path("Makefile"), None);
        assert_eq!(Lang::from_path(".hidden/x.h"), Some(Lang::C));
    }
}
