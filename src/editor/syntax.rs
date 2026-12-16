//! Tree-sitter based highlighting. Each buffer with a known language owns a
//! parser and tree; edits are fed incrementally and the visible byte range
//! is queried on render.

use std::ops::{ControlFlow, Range};
use std::path::Path;
use std::sync::{LazyLock, OnceLock};
use std::time::{Duration, Instant};

use ratatui::style::Style;
use ropey::Rope;
use tree_sitter::{
    InputEdit, Language, Node, ParseOptions, ParseState, Parser, Point, Query, QueryCursor, StreamingIterator, TextProvider, Tree,
};

use crate::config::theme::Theme;

pub struct LanguageDef {
    pub name: &'static str,
    pub extensions: &'static [&'static str],
    pub filenames: &'static [&'static str],
    pub language: Language,
    /// Highlight query parts, tried longest prefix first.
    highlight_parts: Vec<&'static str>,
    /// `highlight_parts` compiled on first use, with its part count.
    highlight_query: OnceLock<Option<(Query, usize)>>,
    /// Line comment token for "comment with line comment".
    pub line_comment: Option<&'static str>,
    /// Block comment delimiters for "comment with block comment".
    pub block_comment: Option<(&'static str, &'static str)>,
    /// Enter after a trailing `:` indents one level (Python, YAML).
    pub indent_after_colon: bool,
    /// Tags query (`@definition.*` and `@name` captures) for symbols:
    /// the Structure window and the symbol index.
    pub tags: Option<&'static str>,
    /// `tags` compiled on first use.
    tags_query: OnceLock<Option<Query>>,
    /// Imports query (`@import.path`, `@import.name`, `@import.mod`) for file import edges (`symbols::imports`).
    pub imports: Option<&'static str>,
    /// `imports` compiled on first use.
    imports_query: OnceLock<Option<Query>>,
    /// Injection query (`@injection.content` with `@injection.language` or
    /// `#set! injection.language`): languages embedded in this one
    /// (Markdown fences, HTML `<script>` and `<style>`).
    pub injections: Option<&'static str>,
    /// `injections` compiled on first use.
    injections_query: OnceLock<Option<Query>>,
}

impl std::fmt::Debug for LanguageDef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name)
    }
}

// Unused only in a build with no `lang-*` feature.
#[allow(dead_code)]
fn make(
    name: &'static str,
    extensions: &'static [&'static str],
    filenames: &'static [&'static str],
    language: Language,
    queries: &[&'static str],
    line_comment: Option<&'static str>,
) -> Option<LanguageDef> {
    // Always `Some`; the `Option` stays for the call sites that map over it.
    Some(LanguageDef {
        name,
        extensions,
        filenames,
        language,
        highlight_parts: queries.to_vec(),
        highlight_query: OnceLock::new(),
        line_comment,
        block_comment: block_comment(name),
        indent_after_colon: matches!(name, "python" | "yaml"),
        tags: None,
        tags_query: OnceLock::new(),
        imports: None,
        imports_query: OnceLock::new(),
        injections: None,
        injections_query: OnceLock::new(),
    })
}

impl LanguageDef {
    #[cfg_attr(
        not(any(
            feature = "lang-rust",
            feature = "lang-js",
            feature = "lang-ts",
            feature = "lang-python",
            feature = "lang-go",
            feature = "lang-c",
            feature = "lang-cpp",
            feature = "lang-java",
            feature = "lang-md",
            feature = "lang-csharp",
            feature = "lang-php",
            feature = "lang-ruby",
            feature = "lang-kotlin",
            feature = "lang-swift"
        )),
        allow(dead_code)
    )]
    fn with_tags(mut self, tags: &'static str) -> Self {
        self.tags = Some(tags);
        self
    }

    /// The compiled tags query; `None` without one or when it does not
    /// compile (logged once). jetl runs no locals query, so a pattern with
    /// `(#is-not? local)` would never be checked and would match every
    /// identifier (Ruby's upstream tags); such patterns are disabled.
    pub fn tags_query(&self) -> Option<&Query> {
        self.tags_query
            .get_or_init(|| {
                let src = self.tags?;
                let mut q = Query::new(&self.language, src).map_err(|e| tracing::warn!("tags query for {}: {e}", self.name)).ok()?;
                for i in 0..q.pattern_count() {
                    if q.property_predicates(i).iter().any(|(p, is)| !is && &*p.key == "local") {
                        q.disable_pattern(i);
                    }
                }
                Some(q)
            })
            .as_ref()
    }

    #[cfg_attr(
        not(any(
            feature = "lang-rust",
            feature = "lang-python",
            feature = "lang-js",
            feature = "lang-ts",
            feature = "lang-go",
            feature = "lang-c",
            feature = "lang-cpp",
            feature = "lang-java"
        )),
        allow(dead_code)
    )]
    fn with_imports(mut self, q: &'static str) -> Self {
        self.imports = Some(q);
        self
    }

    /// The compiled imports query; `None` without one or when it does not
    /// compile (logged once).
    pub fn imports_query(&self) -> Option<&Query> {
        self.imports_query
            .get_or_init(|| {
                let src = self.imports?;
                Query::new(&self.language, src).map_err(|e| tracing::warn!("imports query for {}: {e}", self.name)).ok()
            })
            .as_ref()
    }

    /// The compiled highlight query; `None` when no prefix of the parts
    /// compiles (logged). Tries the full set first; some grammars ship
    /// queries that reference nodes only present in a sibling grammar, so it
    /// falls back progressively.
    pub fn highlight_query(&self) -> Option<&Query> {
        self.highlight_query
            .get_or_init(|| {
                for n in (1..=self.highlight_parts.len()).rev() {
                    match Query::new(&self.language, &self.highlight_parts[..n].join("\n")) {
                        Ok(q) => return Some((q, n)),
                        Err(e) => tracing::warn!("highlight query for {} ({n} parts): {e}", self.name),
                    }
                }
                None
            })
            .as_ref()
            .map(|(q, _)| q)
    }

    /// Whether every highlight query part compiled (no fallback to a partial set).
    #[cfg(test)]
    fn full_query(&self) -> bool {
        self.highlight_query();
        matches!(self.highlight_query.get(), Some(Some((_, n))) if *n == self.highlight_parts.len())
    }

    #[cfg(any(feature = "lang-md", feature = "lang-html"))]
    fn with_injections(mut self, q: &'static str) -> Self {
        self.injections = Some(q);
        self
    }

    /// The compiled injections query; `None` without one or when it does
    /// not compile (logged once).
    pub fn injections_query(&self) -> Option<&Query> {
        self.injections_query
            .get_or_init(|| {
                let src = self.injections?;
                Query::new(&self.language, src).map_err(|e| tracing::warn!("injections query for {}: {e}", self.name)).ok()
            })
            .as_ref()
    }
}

/// Query parts joined into one static string (built once per language).
#[allow(dead_code)]
fn join_static(parts: &[&str]) -> &'static str {
    Box::leak(parts.join("\n").into_boxed_str())
}

/// Prepended to the Rust tags: upstream lists `impl` blocks as references
/// only, so methods would have no parent in the Structure window. Upstream has
/// no pattern for path calls (`util::helper()`), so they are added here. Upstream tags no bodiless trait method
/// (`fn area(&self);`), so that is added too.
#[cfg(feature = "lang-rust")]
const RUST_TAGS_EXTRA: &str = "(impl_item trait: (_) @trait type: (_) @name) @definition.impl (impl_item type: (_) @name !trait) @definition.impl (const_item name: (identifier) @name) @definition.constant (static_item name: (identifier) @name) @definition.constant (call_expression function: (scoped_identifier name: (identifier) @name)) @reference.call (trait_item body: (declaration_list (function_signature_item name: (identifier) @name) @definition.method))";

/// C has no reference patterns upstream: calls and type names, for the
/// symbol index.
#[cfg(feature = "lang-c")]
const C_TAGS_EXTRA: &str = "(call_expression function: (identifier) @name) @reference.call (call_expression function: (field_expression field: (field_identifier) @name)) @reference.call (type_identifier) @name @reference.type";

/// C++ has no reference patterns upstream either; one `qualified_identifier`
/// level is matched.
#[cfg(feature = "lang-cpp")]
const CPP_TAGS_EXTRA: &str = "(call_expression function: (identifier) @name) @reference.call (call_expression function: (field_expression field: (field_identifier) @name)) @reference.call (call_expression function: (qualified_identifier name: (identifier) @name)) @reference.call (call_expression function: (template_function name: (identifier) @name)) @reference.call (type_identifier) @name @reference.type";

/// C# extras, prepended: upstream lacks these definitions, misses
/// unqualified calls and tags member calls `send`.
#[cfg(feature = "lang-csharp")]
const CSHARP_TAGS_EXTRA: &str = "(invocation_expression function: (member_access_expression name: (identifier) @name)) @reference.call (invocation_expression function: (identifier) @name) @reference.call (struct_declaration name: (identifier) @name) @definition.struct (enum_declaration name: (identifier) @name) @definition.enum (record_declaration name: (identifier) @name) @definition.record (constructor_declaration name: (identifier) @name) @definition.constructor (property_declaration name: (identifier) @name) @definition.property (namespace_declaration name: (qualified_name) @name) @definition.module (file_scoped_namespace_declaration name: [(identifier) (qualified_name)] @name) @definition.module";

/// PHP extras, appended: plain-name calls and `new`, `extends`, enums and
/// class constants.
#[cfg(feature = "lang-php")]
const PHP_TAGS_EXTRA: &str = "(function_call_expression function: (name) @name) @reference.call (object_creation_expression (name) @name) @reference.class (base_clause (name) @name) @reference.class (enum_declaration name: (name) @name) @definition.enum (enum_case name: (name) @name) @definition.constant (const_declaration (const_element . (name) @name)) @definition.constant";

/// Ruby extras, appended: replace the bare identifier/constant pattern that
/// `tags_query` disables: constant assignments and constants as class
/// references. A bare identifier is a local variable as often as a call, so
/// it is left out.
#[cfg(feature = "lang-ruby")]
const RUBY_TAGS_EXTRA: &str = "(assignment left: (constant) @name) @definition.constant (constant) @name @reference.class";

/// Swift tags, jetl's own: upstream puts member definitions on the class
/// node, lists local properties and has no references. Specific kinds come
/// first since the first pattern for a node wins.
#[cfg(feature = "lang-swift")]
const SWIFT_TAGS: &str = r#"
(class_declaration declaration_kind: "struct" name: (type_identifier) @name) @definition.struct
(class_declaration declaration_kind: "enum" name: (type_identifier) @name) @definition.enum
(class_declaration declaration_kind: "extension" name: (user_type (type_identifier) @name)) @definition.extension
(class_declaration name: (type_identifier) @name) @definition.class
(protocol_declaration name: (type_identifier) @name) @definition.interface
(class_body (function_declaration name: (simple_identifier) @name) @definition.method)
(enum_class_body (function_declaration name: (simple_identifier) @name) @definition.method)
(protocol_body (protocol_function_declaration name: (simple_identifier) @name) @definition.method)
(class_body (init_declaration "init" @name) @definition.method)
(enum_class_body (init_declaration "init" @name) @definition.method)
(function_declaration name: (simple_identifier) @name) @definition.function
(source_file (property_declaration name: (pattern bound_identifier: (simple_identifier) @name)) @definition.property)
(class_body (property_declaration name: (pattern bound_identifier: (simple_identifier) @name)) @definition.property)
(enum_class_body (property_declaration name: (pattern bound_identifier: (simple_identifier) @name)) @definition.property)
(enum_entry name: (simple_identifier) @name) @definition.constant
(typealias_declaration name: (type_identifier) @name) @definition.type
(call_expression (simple_identifier) @name) @reference.call
(call_expression (navigation_expression suffix: (navigation_suffix suffix: (simple_identifier) @name))) @reference.call
(user_type (type_identifier) @name) @reference.type
"#;

/// Markdown headings. ATX headings own a `section` (their heading plus
/// everything up to the next heading of the same or a higher level), so
/// they nest by level; setext headings open no section in this grammar
/// and sit at the depth of the enclosing one. Both only directly in a
/// section, never in a block quote or list item.
#[cfg(feature = "lang-md")]
const MD_TAGS: &str = "(section (atx_heading heading_content: (inline) @name)) @definition.heading (section (setext_heading heading_content: (paragraph) @name) @definition.heading)";

/// Prepended to the HTML injections: `<script lang="ts">` and
/// `<style lang="scss">` (Vue) name their language; the first pattern
/// whose language is compiled in wins for a content node.
#[cfg(feature = "lang-html")]
const HTML_INJECTIONS_LANG: &str = "((script_element (start_tag (attribute (attribute_name) @_attr (quoted_attribute_value (attribute_value) @injection.language))) (raw_text) @injection.content) (#eq? @_attr \"lang\")) ((style_element (start_tag (attribute (attribute_name) @_attr (quoted_attribute_value (attribute_value) @injection.language))) (raw_text) @injection.content) (#eq? @_attr \"lang\"))";

fn block_comment(name: &str) -> Option<(&'static str, &'static str)> {
    match name {
        "rust" | "javascript" | "typescript" | "tsx" | "csharp" | "css" | "scss" | "go" | "c" | "cpp" | "java" | "php" | "sql"
        | "kotlin" | "swift" | "hcl" | "nix" | "proto" => Some(("/*", "*/")),
        "lua" => Some(("--[[", "]]")),
        "html" | "xml" | "markdown" => Some(("<!--", "-->")),
        _ => None,
    }
}

/// Prepended to the C and C++ queries: upstream captures a called struct
/// field as `@property` before `@function`, primitive types only as
/// `@type` (which Darcula leaves unstyled), and booleans not at all.
#[cfg(any(feature = "lang-c", feature = "lang-cpp"))]
const C_QUERY_FIXES: &str = "(call_expression function: (field_expression field: (field_identifier) @function)) [(primitive_type) (sized_type_specifier)] @type.builtin [(true) (false)] @boolean";

/// Prepended to the C++ query: upstream finds function names only one
/// scope deep (`A::run`, not `ns::A::run`) and leaves `auto` as `@type`.
#[cfg(feature = "lang-cpp")]
const CPP_QUERY_FIXES: &str = "(function_declarator declarator: (qualified_identifier name: (qualified_identifier name: (identifier) @function))) (call_expression function: (qualified_identifier name: (qualified_identifier name: (identifier) @function))) (auto) @type.builtin";

/// Prepended to the INI query: upstream captures section names as
/// `@type`, which Darcula leaves unstyled.
#[cfg(feature = "lang-ini")]
const INI_QUERY_FIXES: &str = "(section_name (text) @keyword)";

/// Prepended to the CMake query: upstream makes every unquoted command
/// argument `@constant` behind a `#lua-match?` for upper-case names, a
/// predicate jetl does not evaluate; the other arguments stay plain.
#[cfg(feature = "lang-cmake")]
const CMAKE_QUERY_FIXES: &str =
    "((normal_command (identifier) (argument_list (argument (unquoted_argument)) @none)) (#not-match? @none \"^[A-Z@][A-Z0-9_]+$\"))";

/// Prepended to the gitcommit query: upstream captures the subject line
/// only as `@markup.heading`, which no built-in theme styles.
#[cfg(feature = "lang-gitcommit")]
const GITCOMMIT_QUERY_FIXES: &str = "(subject) @text.title";

/// Prepended to the HCL query: upstream captures attribute and object
/// keys as `@variable.member`, which Darcula leaves unstyled.
#[cfg(feature = "lang-hcl")]
const HCL_QUERY_FIXES: &str = "(attribute (identifier) @property) (object_elem key: (expression (variable_expr (identifier) @property)))";

pub static LANGUAGES: LazyLock<Vec<LanguageDef>> = LazyLock::new(build_languages);

fn build_languages() -> Vec<LanguageDef> {
    #[allow(unused_mut)]
    let mut v = Vec::new();
    #[cfg(feature = "lang-rust")]
    // Upstream captures numbers as `constant.builtin` (like `true`); Darcula
    // colors them differently, and the first pattern for a node wins.
    v.extend(
        make(
            "rust",
            &["rs"],
            &[],
            tree_sitter_rust::LANGUAGE.into(),
            &["[(integer_literal) (float_literal)] @number", tree_sitter_rust::HIGHLIGHTS_QUERY],
            Some("//"),
        )
        .map(|d| {
            d.with_tags(join_static(&[RUST_TAGS_EXTRA, tree_sitter_rust::TAGS_QUERY]))
                .with_imports(include_str!("../../assets/queries/rust/imports.scm"))
        }),
    );
    #[cfg(feature = "lang-js")]
    v.extend(
        make(
            "javascript",
            &["js", "mjs", "cjs", "jsx"],
            &[],
            tree_sitter_javascript::LANGUAGE.into(),
            &[tree_sitter_javascript::HIGHLIGHT_QUERY],
            Some("//"),
        )
        .map(|d| d.with_tags(tree_sitter_javascript::TAGS_QUERY).with_imports(include_str!("../../assets/queries/javascript/imports.scm"))),
    );
    #[cfg(feature = "lang-ts")]
    {
        #[cfg(feature = "lang-js")]
        let (js, js_tags) = (tree_sitter_javascript::HIGHLIGHT_QUERY, tree_sitter_javascript::TAGS_QUERY);
        #[cfg(not(feature = "lang-js"))]
        let (js, js_tags) = ("", "");
        // The TypeScript tags only cover what TypeScript adds (signatures,
        // interfaces); the JavaScript tags find functions and classes.
        let tags = join_static(&[tree_sitter_typescript::TAGS_QUERY, js_tags]);
        v.extend(
            make(
                "typescript",
                &["ts", "mts", "cts"],
                &[],
                tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
                &[tree_sitter_typescript::HIGHLIGHTS_QUERY, js],
                Some("//"),
            )
            .map(|d| d.with_tags(tags).with_imports(include_str!("../../assets/queries/typescript/imports.scm"))),
        );
        v.extend(
            make(
                "tsx",
                &["tsx"],
                &[],
                tree_sitter_typescript::LANGUAGE_TSX.into(),
                &[tree_sitter_typescript::HIGHLIGHTS_QUERY, js],
                Some("//"),
            )
            .map(|d| d.with_tags(tags).with_imports(include_str!("../../assets/queries/typescript/imports.scm"))),
        );
    }
    #[cfg(feature = "lang-python")]
    v.extend(
        make("python", &["py", "pyi"], &[], tree_sitter_python::LANGUAGE.into(), &[tree_sitter_python::HIGHLIGHTS_QUERY], Some("#"))
            .map(|d| d.with_tags(tree_sitter_python::TAGS_QUERY).with_imports(include_str!("../../assets/queries/python/imports.scm"))),
    );
    #[cfg(feature = "lang-json")]
    v.extend(make(
        "json",
        &["json", "jsonc", "json5", "jsonl", "code-workspace"],
        &[".babelrc", ".eslintrc", "flake.lock", "composer.lock"],
        tree_sitter_json::LANGUAGE.into(),
        &[tree_sitter_json::HIGHLIGHTS_QUERY],
        None,
    ));
    #[cfg(feature = "lang-toml")]
    v.extend(make(
        "toml",
        &["toml"],
        &["Cargo.lock", "Pipfile", "poetry.lock", "uv.lock"],
        tree_sitter_toml_ng::LANGUAGE.into(),
        &[tree_sitter_toml_ng::HIGHLIGHTS_QUERY],
        Some("#"),
    ));
    #[cfg(feature = "lang-bash")]
    v.extend(make(
        "bash",
        &["sh", "bash", "zsh", "ebuild"],
        &[
            ".bashrc",
            ".zshrc",
            ".profile",
            ".bash_profile",
            "PKGBUILD",
            ".env",
            ".envrc",
            ".bash_aliases",
            ".bash_logout",
            ".zprofile",
            ".zshenv",
            ".zlogin",
            ".xinitrc",
            "APKBUILD",
        ],
        tree_sitter_bash::LANGUAGE.into(),
        &[tree_sitter_bash::HIGHLIGHT_QUERY],
        Some("#"),
    ));
    #[cfg(feature = "lang-md")]
    v.extend(
        make("markdown", &["md", "markdown"], &[], tree_sitter_md::LANGUAGE.into(), &[tree_sitter_md::HIGHLIGHT_QUERY_BLOCK], None)
            .map(|d| d.with_injections(tree_sitter_md::INJECTION_QUERY_BLOCK).with_tags(MD_TAGS)),
    );
    #[cfg(feature = "lang-csharp")]
    v.extend(
        make("csharp", &["cs", "csx"], &[], tree_sitter_c_sharp::LANGUAGE.into(), &[tree_sitter_c_sharp::HIGHLIGHTS_QUERY], Some("//"))
            .map(|d| d.with_tags(join_static(&[CSHARP_TAGS_EXTRA, tree_sitter_c_sharp::TAGS_QUERY]))),
    );
    #[cfg(feature = "lang-yaml")]
    // Upstream captures mapping keys as `@string` before `@property`, and
    // the first pattern for a node wins; lift the key patterns to the front.
    v.extend(make("yaml", &["yml", "yaml"], &[".clang-format", ".clangd", ".yamllint"], tree_sitter_yaml::LANGUAGE.into(), &["(_ key: (flow_node [(double_quote_scalar) (single_quote_scalar)] @property)) (_ key: (flow_node (plain_scalar (string_scalar) @property)))", tree_sitter_yaml::HIGHLIGHTS_QUERY], Some("#")));
    // Vue single-file components use the HTML grammar; their `<script>` and
    // `<style>` blocks are injections (`lang` picks TypeScript or SCSS). The
    // Vue grammar crate is unmaintained.
    #[cfg(feature = "lang-html")]
    v.extend(
        make("html", &["html", "htm", "xhtml", "vue"], &[], tree_sitter_html::LANGUAGE.into(), &[tree_sitter_html::HIGHLIGHTS_QUERY], None)
            .map(|d| d.with_injections(join_static(&[HTML_INJECTIONS_LANG, tree_sitter_html::INJECTIONS_QUERY]))),
    );
    #[cfg(feature = "lang-css")]
    v.extend(make("css", &["css"], &[], tree_sitter_css::LANGUAGE.into(), &[tree_sitter_css::HIGHLIGHTS_QUERY], None));
    #[cfg(feature = "lang-scss")]
    {
        // The SCSS query only covers what it adds to CSS (no strings, no
        // selectors); the CSS query fills in the rest.
        #[cfg(feature = "lang-css")]
        let css = tree_sitter_css::HIGHLIGHTS_QUERY;
        #[cfg(not(feature = "lang-css"))]
        let css = "";
        v.extend(make("scss", &["scss"], &[], tree_sitter_scss::language(), &[tree_sitter_scss::HIGHLIGHTS_QUERY, css], Some("//")));
    }
    #[cfg(feature = "lang-xml")]
    v.extend(make(
        "xml",
        &[
            "xml", "xsd", "xsl", "xslt", "svg", "csproj", "fsproj", "vbproj", "props", "targets", "plist", "resx", "xaml", "iml", "wsdl",
            "kml",
        ],
        &[],
        tree_sitter_xml::LANGUAGE_XML.into(),
        &[tree_sitter_xml::XML_HIGHLIGHT_QUERY],
        None,
    ));
    #[cfg(feature = "lang-go")]
    // Upstream lists builtin calls after plain calls, and the first pattern
    // for a node wins; lift them to the front (Lua too).
    v.extend(make("go", &["go"], &[], tree_sitter_go::LANGUAGE.into(), &["(call_expression function: (identifier) @function.builtin (#match? @function.builtin \"^(append|cap|clear|close|complex|copy|delete|imag|len|make|max|min|new|panic|print|println|real|recover)$\"))", tree_sitter_go::HIGHLIGHTS_QUERY], Some("//")).map(|d| d.with_tags(tree_sitter_go::TAGS_QUERY).with_imports(include_str!("../../assets/queries/go/imports.scm"))));
    #[cfg(feature = "lang-c")]
    v.extend(
        make("c", &["c", "h"], &[], tree_sitter_c::LANGUAGE.into(), &[C_QUERY_FIXES, tree_sitter_c::HIGHLIGHT_QUERY], Some("//")).map(
            |d| {
                d.with_tags(join_static(&[tree_sitter_c::TAGS_QUERY, C_TAGS_EXTRA]))
                    .with_imports(include_str!("../../assets/queries/c/imports.scm"))
            },
        ),
    );
    // The C++ query only covers what C++ adds to C (no comments, numbers or
    // calls); the C query fills in the rest.
    #[cfg(feature = "lang-cpp")]
    v.extend(
        make(
            "cpp",
            &["cpp", "cc", "cxx", "hpp", "hh"],
            &[],
            tree_sitter_cpp::LANGUAGE.into(),
            &[C_QUERY_FIXES, CPP_QUERY_FIXES, tree_sitter_cpp::HIGHLIGHT_QUERY, tree_sitter_c::HIGHLIGHT_QUERY],
            Some("//"),
        )
        .map(|d| {
            d.with_tags(join_static(&[tree_sitter_cpp::TAGS_QUERY, CPP_TAGS_EXTRA]))
                .with_imports(include_str!("../../assets/queries/cpp/imports.scm"))
        }),
    );
    #[cfg(feature = "lang-java")]
    v.extend(
        make("java", &["java"], &[], tree_sitter_java::LANGUAGE.into(), &[tree_sitter_java::HIGHLIGHTS_QUERY], Some("//"))
            .map(|d| d.with_tags(tree_sitter_java::TAGS_QUERY).with_imports(include_str!("../../assets/queries/java/imports.scm"))),
    );
    #[cfg(feature = "lang-php")]
    v.extend(
        make("php", &["php"], &[], tree_sitter_php::LANGUAGE_PHP.into(), &[tree_sitter_php::HIGHLIGHTS_QUERY], Some("//"))
            .map(|d| d.with_tags(join_static(&[tree_sitter_php::TAGS_QUERY, PHP_TAGS_EXTRA]))),
    );
    #[cfg(feature = "lang-lua")]
    v.extend(make("lua", &["lua"], &[], tree_sitter_lua::LANGUAGE.into(), &["(function_call name: (identifier) @function.builtin (#any-of? @function.builtin \"assert\" \"collectgarbage\" \"dofile\" \"error\" \"getfenv\" \"getmetatable\" \"ipairs\" \"load\" \"loadfile\" \"loadstring\" \"module\" \"next\" \"pairs\" \"pcall\" \"print\" \"rawequal\" \"rawget\" \"rawset\" \"require\" \"select\" \"setfenv\" \"setmetatable\" \"tonumber\" \"tostring\" \"type\" \"unpack\" \"xpcall\"))", tree_sitter_lua::HIGHLIGHTS_QUERY], Some("--")));
    // tree-sitter-containerfile is the maintained fork of the Dockerfile
    // grammar (the tree-sitter-dockerfile crate targets tree-sitter 0.20).
    #[cfg(feature = "lang-dockerfile")]
    v.extend(make(
        "dockerfile",
        &["dockerfile"],
        &["Dockerfile", "Containerfile"],
        tree_sitter_containerfile::LANGUAGE.into(),
        &[tree_sitter_containerfile::HIGHLIGHTS_QUERY],
        Some("#"),
    ));
    #[cfg(feature = "lang-make")]
    v.extend(make(
        "make",
        &["mk", "mak"],
        &["Makefile", "makefile", "GNUmakefile"],
        tree_sitter_make::LANGUAGE.into(),
        &[tree_sitter_make::HIGHLIGHTS_QUERY],
        Some("#"),
    ));
    #[cfg(feature = "lang-ini")]
    v.extend(make(
        "ini",
        &[
            "ini",
            "cfg",
            "conf",
            "desktop",
            "service",
            "socket",
            "timer",
            "mount",
            "automount",
            "swap",
            "target",
            "path",
            "slice",
            "scope",
            "network",
            "netdev",
            "link",
        ],
        &[
            ".gitconfig",
            ".editorconfig",
            ".gitmodules",
            ".npmrc",
            ".pypirc",
            ".hgrc",
            ".pylintrc",
            ".flake8",
            ".coveragerc",
            "mimeapps.list",
        ],
        tree_sitter_ini::LANGUAGE.into(),
        &[INI_QUERY_FIXES, tree_sitter_ini::HIGHLIGHTS_QUERY],
        Some("#"),
    ));
    #[cfg(feature = "lang-cmake")]
    v.extend(make(
        "cmake",
        &["cmake"],
        &["CMakeLists.txt"],
        tree_sitter_cmake::LANGUAGE.into(),
        &[CMAKE_QUERY_FIXES, tree_sitter_cmake::HIGHLIGHTS_QUERY],
        Some("#"),
    ));
    #[cfg(feature = "lang-diff")]
    v.extend(make("diff", &["diff", "patch"], &[], tree_sitter_diff::LANGUAGE.into(), &[tree_sitter_diff::HIGHLIGHTS_QUERY], None));
    #[cfg(feature = "lang-properties")]
    v.extend(make(
        "properties",
        &["properties"],
        &[],
        tree_sitter_properties::LANGUAGE.into(),
        &[tree_sitter_properties::HIGHLIGHTS_QUERY],
        Some("#"),
    ));
    #[cfg(feature = "lang-requirements")]
    v.extend(make(
        "requirements",
        &["pip"],
        &["requirements.txt"],
        tree_sitter_requirements::LANGUAGE.into(),
        &[tree_sitter_requirements::HIGHLIGHTS_QUERY],
        Some("#"),
    ));
    // tree-sitter-nginx ships its highlight query without exporting it;
    // the copy is in assets/queries/nginx/.
    #[cfg(feature = "lang-nginx")]
    v.extend(make(
        "nginx",
        &["nginx"],
        &["nginx.conf"],
        tree_sitter_nginx::LANGUAGE.into(),
        &[include_str!("../../assets/queries/nginx/highlights.scm")],
        Some("#"),
    ));
    #[cfg(feature = "lang-gitcommit")]
    v.extend(make(
        "gitcommit",
        &[],
        &["COMMIT_EDITMSG", "MERGE_MSG", "TAG_EDITMSG"],
        tree_sitter_gitcommit::LANGUAGE.into(),
        &[GITCOMMIT_QUERY_FIXES, tree_sitter_gitcommit::HIGHLIGHTS_QUERY],
        Some("#"),
    ));
    #[cfg(feature = "lang-sql")]
    v.extend(make("sql", &["sql"], &[], tree_sitter_sequel::LANGUAGE.into(), &[tree_sitter_sequel::HIGHLIGHTS_QUERY], Some("--")));
    #[cfg(feature = "lang-ruby")]
    v.extend(
        make(
            "ruby",
            &["rb", "rake", "gemspec", "ru"],
            &["Gemfile", "Rakefile", "Vagrantfile"],
            tree_sitter_ruby::LANGUAGE.into(),
            &[tree_sitter_ruby::HIGHLIGHTS_QUERY],
            Some("#"),
        )
        .map(|d| d.with_tags(join_static(&[tree_sitter_ruby::TAGS_QUERY, RUBY_TAGS_EXTRA]))),
    );
    // tree-sitter-kotlin-sg is ast-grep's maintained fork of the fwcd
    // grammar; tree-sitter-kotlin-ng ships no highlight query.
    #[cfg(feature = "lang-kotlin")]
    v.extend(
        make("kotlin", &["kt", "kts"], &[], tree_sitter_kotlin_sg::LANGUAGE.into(), &[tree_sitter_kotlin_sg::HIGHLIGHTS_QUERY], Some("//"))
            .map(|d| d.with_tags(include_str!("../../assets/queries/kotlin/tags.scm"))),
    );
    #[cfg(feature = "lang-swift")]
    v.extend(
        make("swift", &["swift"], &[], tree_sitter_swift::LANGUAGE.into(), &[tree_sitter_swift::HIGHLIGHTS_QUERY], Some("//"))
            .map(|d| d.with_tags(SWIFT_TAGS)),
    );
    #[cfg(feature = "lang-zig")]
    v.extend(make("zig", &["zig", "zon"], &[], tree_sitter_zig::LANGUAGE.into(), &[tree_sitter_zig::HIGHLIGHTS_QUERY], Some("//")));
    // tree-sitter-hcl ships no highlight query; the copy from
    // nvim-treesitter is in assets/queries/hcl/.
    #[cfg(feature = "lang-hcl")]
    v.extend(make(
        "hcl",
        &["tf", "tfvars", "hcl"],
        &[],
        tree_sitter_hcl::LANGUAGE.into(),
        &[HCL_QUERY_FIXES, include_str!("../../assets/queries/hcl/highlights.scm")],
        Some("#"),
    ));
    #[cfg(feature = "lang-nix")]
    v.extend(make("nix", &["nix"], &[], tree_sitter_nix::LANGUAGE.into(), &[tree_sitter_nix::HIGHLIGHTS_QUERY], Some("#")));
    // tree-sitter-proto ships its highlight query without exporting it;
    // the copy is in assets/queries/proto/.
    #[cfg(feature = "lang-proto")]
    v.extend(make(
        "proto",
        &["proto"],
        &[],
        tree_sitter_proto::LANGUAGE.into(),
        &[include_str!("../../assets/queries/proto/highlights.scm")],
        Some("//"),
    ));
    // tree-sitter-graphql ships no highlight query; the copy from
    // nvim-treesitter is in assets/queries/graphql/.
    #[cfg(feature = "lang-graphql")]
    v.extend(make(
        "graphql",
        &["graphql", "graphqls", "gql"],
        &[],
        tree_sitter_graphql::LANGUAGE.into(),
        &[include_str!("../../assets/queries/graphql/highlights.scm")],
        Some("#"),
    ));
    v
}

/// File name patterns for names no fixed list can hold: (prefix, suffix, language name).
const NAME_PATTERNS: &[(&str, &str, &str)] = &[(".env.", "", "bash"), ("requirements", ".txt", "requirements")];

/// Path fragments for files whose name and extension say nothing or the
/// wrong thing: (fragment of the `/`-separated path, extensions the rule
/// claims even though another language lists them, language name). A rule
/// claims a file whose path contains the fragment unless the file's
/// lowercased extension is listed by a language in the table and is not in
/// the rule's own list, so `x.lua` under `/etc/nginx/` stays Lua while
/// `default`, `mime.types` and `x.conf` are nginx.
const PATH_RULES: &[(&str, &[&str], &str)] = &[("/etc/nginx/", &["conf"], "nginx")];

pub fn detect(path: &Path) -> Option<&'static LanguageDef> {
    detect_in(&LANGUAGES, path)
}

/// The language for `path` among `langs`, in this order, each step over
/// all of `langs` in table order: exact file name, [`NAME_PATTERNS`],
/// [`PATH_RULES`] (which yield to another language's extension), lowercased
/// extension. Split from [`detect`] so tests can pass their own table.
fn detect_in<'a>(langs: &'a [LanguageDef], path: &Path) -> Option<&'a LanguageDef> {
    let name = path.file_name()?.to_str()?;
    let by_name = |lang: &str| langs.iter().find(|l| l.name == lang);
    if let Some(l) = langs.iter().find(|l| l.filenames.contains(&name)) {
        return Some(l);
    }
    let pattern = NAME_PATTERNS
        .iter()
        .filter(|(prefix, suffix, _)| name.len() > prefix.len() + suffix.len() && name.starts_with(prefix) && name.ends_with(suffix))
        .find_map(|(_, _, lang)| by_name(lang));
    if pattern.is_some() {
        return pattern;
    }
    let full = path.to_string_lossy().replace(std::path::MAIN_SEPARATOR, "/");
    let ext = path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase);
    let by_path = PATH_RULES
        .iter()
        .filter(|(frag, own, _)| {
            full.contains(frag)
                && match ext.as_deref() {
                    None => true,
                    Some(e) => own.contains(&e) || !langs.iter().any(|l| l.extensions.contains(&e)),
                }
        })
        .find_map(|(_, _, lang)| by_name(lang));
    if by_path.is_some() {
        return by_path;
    }
    let ext = ext?;
    langs.iter().find(|l| l.extensions.contains(&ext.as_str()))
}

pub fn language_for_name(name: &str) -> Option<&'static LanguageDef> {
    LANGUAGES.iter().find(|l| l.name == name)
}

/// [`detect`], else the shebang on the first line, else a vim or emacs
/// modeline in the first or last 5 lines. `text` is the file's text (only
/// its ends are read) or at least its first and last few lines. A known
/// extension or filename always wins.
pub fn detect_text(path: &Path, text: &str) -> Option<&'static LanguageDef> {
    if let Some(def) = detect(path) {
        return Some(def);
    }
    if let Some(def) = text.lines().next().and_then(shebang) {
        return Some(def);
    }
    text.lines().take(5).chain(text.lines().rev().take(5)).find_map(modeline)
}

/// The language a `#!` line runs: the interpreter after `env`, its flags
/// and variable assignments, without a version suffix (`python3.12`).
fn shebang(line: &str) -> Option<&'static LanguageDef> {
    fn base(w: &str) -> &str {
        w.rsplit('/').next().unwrap_or(w)
    }
    let mut words = line.strip_prefix("#!")?.split_whitespace();
    let mut prog = base(words.next()?);
    if prog == "env" {
        // `env -S deno run` splits the rest itself; flags and NAME=value
        // pairs come before the command.
        prog = base(words.find(|w| !w.starts_with('-') && !w.contains('='))?);
    }
    let name = prog.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.');
    let lang = match name {
        "sh" | "bash" | "zsh" | "dash" => "bash",
        n if n.starts_with("python") || n == "pypy" => "python",
        "node" | "nodejs" | "deno" | "bun" => "javascript",
        "ts-node" => "typescript",
        "lua" | "luajit" => "lua",
        "php" => "php",
        "ruby" => "ruby",
        _ => return None,
    };
    language_for_name(lang)
}

/// The language a vim (`vim: set ft=yaml:`, `vi: ft=sh`, `ex:`) or emacs
/// (`-*- mode: python -*-`, `-*- python -*-`) modeline names.
fn modeline(line: &str) -> Option<&'static LanguageDef> {
    if let Some(start) = line.find("-*-") {
        let inner = &line[start + 3..];
        let inner = &inner[..inner.find("-*-")?];
        let mode = if inner.contains(':') {
            inner.split(';').find_map(|kv| kv.split_once(':').filter(|(k, _)| k.trim().eq_ignore_ascii_case("mode")).map(|(_, v)| v))?
        } else {
            inner
        };
        return language_for_alias(mode.trim());
    }
    // `vi:` and `ex:` need a blank before them (vim's own rule), so
    // `regex:` or `index:` are not modelines.
    let at = ["vim:", "vi:", "ex:"]
        .iter()
        .filter_map(|m| {
            line.match_indices(m)
                .find(|(i, _)| *m == "vim:" || *i == 0 || line[..*i].ends_with(char::is_whitespace))
                .map(|(i, _)| i + m.len())
        })
        .min()?;
    line[at..].split(|c: char| c.is_whitespace() || c == ':').find_map(|opt| match opt.split_once('=')? {
        ("ft" | "filetype" | "syn" | "syntax", v) => language_for_alias(v),
        _ => None,
    })
}

/// Our language for a vim filetype or emacs mode name, else the language
/// of that exact name.
pub fn language_for_alias(name: &str) -> Option<&'static LanguageDef> {
    let lower = name.to_ascii_lowercase();
    let name = lower.strip_suffix("-mode").unwrap_or(&lower);
    let name = match name {
        "sh" | "shell" | "shell-script" | "zsh" => "bash",
        "js" | "js2" | "jsx" | "node" => "javascript",
        "ts" => "typescript",
        "py" | "python3" => "python",
        "cs" | "c#" => "csharp",
        "c++" => "cpp",
        "yml" => "yaml",
        "md" => "markdown",
        "rs" => "rust",
        "golang" => "go",
        "docker" | "containerfile" => "dockerfile",
        "htm" | "xhtml" => "html",
        "makefile" | "gmake" => "make",
        "dosini" | "confini" | "systemd" | "gitconfig" | "editorconfig" => "ini",
        "patch" | "udiff" => "diff",
        "jproperties" => "properties",
        "pip-requirements" => "requirements",
        "git-commit" => "gitcommit",
        "rb" => "ruby",
        "kt" => "kotlin",
        "terraform" | "tf" => "hcl",
        "protobuf" => "proto",
        "gql" => "graphql",
        n => n,
    };
    language_for_name(name)
}

pub(crate) struct RopeProvider<'a>(pub &'a Rope);

impl<'a> TextProvider<RopeChunk<'a>> for RopeProvider<'a> {
    type I = RopeChunks<'a>;
    fn text(&mut self, node: Node) -> Self::I {
        let r = node.byte_range();
        let end = r.end.min(self.0.len_bytes());
        let start = r.start.min(end);
        RopeChunks(self.0.byte_slice(start..end).chunks())
    }
}

pub struct RopeChunk<'a>(&'a str);
impl AsRef<[u8]> for RopeChunk<'_> {
    fn as_ref(&self) -> &[u8] {
        self.0.as_bytes()
    }
}
pub struct RopeChunks<'a>(ropey::iter::Chunks<'a>);
impl<'a> Iterator for RopeChunks<'a> {
    type Item = RopeChunk<'a>;
    fn next(&mut self) -> Option<Self::Item> {
        self.0.next().map(RopeChunk)
    }
}

/// Highlight a standalone text (documentation code) with `def`: per line of `text`
/// (split at '\n'), the styled char ranges within that line. Empty lists when the
/// grammar cannot be loaded.
pub fn highlight_text(def: &'static LanguageDef, text: &str, theme: &Theme) -> Vec<Vec<(Range<usize>, Style)>> {
    let rope = Rope::from_str(text);
    let lines = rope.len_lines();
    let mut out = vec![Vec::new(); lines];
    let Some(mut syn) = Syntax::new(def, theme) else { return out };
    let spans = syn.highlights(&rope, 0, lines).spans;
    for (i, line) in out.iter_mut().enumerate() {
        let start = rope.line_to_char(i);
        let end = if i + 1 < lines { rope.line_to_char(i + 1) - 1 } else { rope.len_chars() };
        for (r, st) in &spans {
            let (s, e) = (r.start.max(start), r.end.min(end));
            if s < e {
                line.push((s - start..e - start, *st));
            }
        }
    }
    out
}

#[derive(Debug, Default, Clone)]
pub struct Highlights {
    /// Non-overlapping, sorted char ranges.
    pub spans: Vec<(Range<usize>, Style)>,
}

impl Highlights {
    pub fn style_at(&self, char_idx: usize) -> Option<Style> {
        let i = self.spans.partition_point(|(r, _)| r.end <= char_idx);
        let (r, s) = self.spans.get(i)?;
        r.contains(&char_idx).then_some(*s)
    }

    /// Draw `spans` over these: each non-empty span replaces the style over its
    /// range; spans outside them keep theirs. Input is sorted here; a span that
    /// starts inside the previous one is dropped.
    pub fn overlay(&mut self, spans: impl IntoIterator<Item = (Range<usize>, Style)>) {
        let mut over: Vec<(Range<usize>, Style)> = spans.into_iter().filter(|(r, _)| r.start < r.end).collect();
        if over.is_empty() {
            return;
        }
        over.sort_by_key(|(r, _)| r.start);
        let mut end = 0;
        over.retain(|(r, _)| {
            let keep = r.start >= end;
            if keep {
                end = r.end;
            }
            keep
        });
        let base = std::mem::take(&mut self.spans);
        let mut out = Vec::with_capacity(base.len() + 2 * over.len());
        // Chars before `lo` are emitted; `base[b]` is the next base span.
        let (mut lo, mut b) = (0usize, 0usize);
        for (o, st) in over {
            while b < base.len() && base[b].0.start < o.start {
                let (r, s) = &base[b];
                let piece = r.start.max(lo)..r.end.min(o.start);
                if piece.start < piece.end {
                    out.push((piece, *s));
                }
                if r.end > o.start {
                    break; // continues under or past `o`
                }
                b += 1;
            }
            lo = o.end;
            out.push((o, st));
            while b < base.len() && base[b].0.end <= lo {
                b += 1;
            }
        }
        for (r, s) in &base[b..] {
            let piece = r.start.max(lo)..r.end;
            if piece.start < piece.end {
                out.push((piece, *s));
            }
        }
        self.spans = out;
    }

    /// Flatten possibly nested/overlapping spans; later (inner) spans win.
    fn flatten(mut raw: Vec<(Range<usize>, Style)>) -> Self {
        // Stable sort: outer spans first, ties keep their incoming order.
        raw.sort_by(|a, b| a.0.start.cmp(&b.0.start).then(b.0.end.cmp(&a.0.end)));
        let mut out: Vec<(Range<usize>, Style)> = Vec::with_capacity(raw.len());
        let mut stack: Vec<(usize, Style)> = Vec::new();
        let mut pos = 0usize;
        let mut iter = raw.into_iter().peekable();
        loop {
            // Emit the innermost open span up to the next span start.
            let target = iter.peek().map(|(r, _)| r.start).unwrap_or(usize::MAX);
            while pos < target {
                while stack.last().is_some_and(|(e, _)| *e <= pos) {
                    stack.pop();
                }
                let Some(&(end, st)) = stack.last() else { break };
                let next = end.min(target);
                match out.last_mut() {
                    Some(last) if last.0.end == pos && last.1 == st => last.0.end = next,
                    _ => out.push((pos..next, st)),
                }
                pos = next;
            }
            let Some((r, st)) = iter.next() else { break };
            pos = pos.max(r.start);
            stack.push((r.end, st));
        }
        Self { spans: out }
    }
}

/// The theme's style for each capture of the language's query, by capture
/// index.
fn styles_for(def: &LanguageDef, theme: &Theme) -> Vec<Option<Style>> {
    def.highlight_query().map(|q| q.capture_names().iter().map(|n| theme.capture_style(n)).collect()).unwrap_or_default()
}

/// Most injections one buffer keeps; further embedded blocks keep the
/// host's highlighting.
const MAX_INJECTIONS: usize = 1000;

/// A language embedded in the host text, with its own tree. Its nodes
/// carry document byte offsets (parsed with included ranges).
struct Injection {
    /// Index into `LANGUAGES`.
    lang: usize,
    /// The document bytes the inner parser read: the content node
    /// minus its children, sorted, non-empty.
    bytes: Vec<Range<usize>>,
    tree: Tree,
    /// An edit touched it since its last parse.
    dirty: bool,
}

/// An `@injection.content` match found in the host tree.
struct Candidate {
    lang: usize,
    bytes: Vec<Range<usize>>,
    ranges: Vec<tree_sitter::Range>,
}

/// First start .. last end of sorted ranges.
/// The byte range of `rows` lines from `first_line`, clamped to the rope.
fn window_bytes(rope: &Rope, first_line: usize, rows: usize) -> Range<usize> {
    let last_line = (first_line + rows).min(rope.len_lines());
    let start_byte = rope.line_to_byte(first_line.min(rope.len_lines()));
    let end_byte = if last_line >= rope.len_lines() { rope.len_bytes() } else { rope.line_to_byte(last_line) };
    start_byte..end_byte
}

fn span(bytes: &[Range<usize>]) -> Range<usize> {
    match (bytes.first(), bytes.last()) {
        (Some(a), Some(b)) => a.start..b.end,
        _ => 0..0,
    }
}

/// Whether the ranges meet or overlap (an edit at a block's edge counts).
fn touches(a: &Range<usize>, b: &Range<usize>) -> bool {
    a.start <= b.end && b.start <= a.end
}

fn overlaps(a: &Range<usize>, b: &Range<usize>) -> bool {
    a.start < b.end && b.start < a.end
}

/// Where byte `p` lands after `start..old_end` was replaced by `start..new_end`.
fn map_byte(p: usize, start: usize, old_end: usize, new_end: usize) -> usize {
    if p <= start {
        p
    } else if p >= old_end {
        p - old_end + new_end
    } else {
        new_end
    }
}

/// The node's range with each named child's range cut out (anonymous
/// tokens such as the `(` in fenced code are text; the Markdown
/// `block_continuation` children are the container prefixes); built from node
/// fields only (the rope's line count differs from tree-sitter's for lone
/// `\r` and U+2028). Empty pieces are dropped.
fn content_ranges(node: Node) -> Vec<tree_sitter::Range> {
    let mut out = Vec::new();
    let mut cursor = node.walk();
    let (mut from_byte, mut from_point) = (node.start_byte(), node.start_position());
    for child in node.named_children(&mut cursor) {
        if child.start_byte() > from_byte {
            out.push(tree_sitter::Range {
                start_byte: from_byte,
                end_byte: child.start_byte(),
                start_point: from_point,
                end_point: child.start_position(),
            });
        }
        if child.end_byte() > from_byte {
            from_byte = child.end_byte();
            from_point = child.end_position();
        }
    }
    if node.end_byte() > from_byte {
        out.push(tree_sitter::Range {
            start_byte: from_byte,
            end_byte: node.end_byte(),
            start_point: from_point,
            end_point: node.end_position(),
        });
    }
    out
}

/// The front matter node without its delimiter lines (`+++`, `---`): the
/// upstream query has no `#offset!`, and `+++` is not TOML. Empty without a
/// body.
fn metadata_body(node: Node, rope: &Rope) -> Vec<tree_sitter::Range> {
    let (start, end) = (node.start_byte(), node.end_byte().min(rope.len_bytes()));
    let text = rope.byte_slice(start..end).to_string();
    let Some(first) = text.find('\n').map(|i| i + 1) else { return Vec::new() };
    let trimmed = text.trim_end_matches(['\n', '\r']);
    let Some(last) = trimmed.rfind('\n').map(|i| i + 1) else { return Vec::new() };
    if last <= first {
        return Vec::new();
    }
    let row = node.start_position().row;
    let point = |at: usize| tree_sitter::Point { row: row + text[..at].matches('\n').count(), column: 0 };
    vec![tree_sitter::Range { start_byte: start + first, end_byte: start + last, start_point: point(first), end_point: point(last) }]
}

/// The included range a Markdown host parse restarts with when the
/// document's front matter block is not front matter: a line in it opens a
/// code fence (```` ``` ```` or `~~~` at column 0, never valid YAML, and valid
/// TOML only inside a `'''` or `"""` multi-line string). It starts at the opening line's line break, so the parser sees a
/// blank first line and no front matter. `None` for real front matter and
/// every other tree.
fn rejected_front_matter(tree: &Tree, rope: &Rope) -> Option<tree_sitter::Range> {
    let node = tree.root_node().named_child(0)?;
    if !matches!(node.kind(), "minus_metadata" | "plus_metadata") {
        return None;
    }
    let (start, end) = (node.start_byte(), node.end_byte().min(rope.len_bytes()));
    let text = rope.byte_slice(start..end).to_string();
    let first = text.find(['\r', '\n'])?;
    let plus = node.kind() == "plus_metadata";
    let mut offset = first;
    let mut fenced = false;
    while offset < text.len() {
        // Skip the line break: `\r\n`, `\n` or a lone `\r`, as tree-sitter-md ends lines.
        offset += if text[offset..].starts_with("\r\n") { 2 } else { 1 };
        let line = &text[offset..];
        if line.starts_with("```") || line.starts_with("~~~") {
            // A TOML multi-line string may hold a column-0 fence; a later
            // fence outside the string still counts.
            let before = &text[..offset];
            if !(plus && (before.matches("'''").count() % 2 == 1 || before.matches("\"\"\"").count() % 2 == 1)) {
                fenced = true;
                break;
            }
        }
        match line.find(['\r', '\n']) {
            Some(i) => offset += i,
            None => break,
        }
    }
    if !fenced {
        return None;
    }
    Some(tree_sitter::Range {
        start_byte: start + first,
        end_byte: usize::MAX,
        start_point: Point::new(node.start_position().row, node.start_position().column + first),
        end_point: Point::new(usize::MAX, usize::MAX),
    })
}

/// Index into `LANGUAGES` of the language an injection names (a fence info
/// string such as `rust {.numberLines}`, or `ts`).
fn language_index(name: &str) -> Option<usize> {
    let word = name.trim().split(|c: char| c.is_whitespace() || c == ',' || c == '{').next()?;
    let def = language_for_alias(word)?;
    LANGUAGES.iter().position(|l| std::ptr::eq(l, def))
}

/// The injections whose content node meets `region`: one per content byte
/// range (the lowest pattern wins), sorted by start. Unknown languages and
/// empty content are skipped.
fn collect_injections(query: &Query, tree: &Tree, rope: &Rope, region: Range<usize>) -> Vec<Candidate> {
    let Some(content_ix) = query.capture_index_for_name("injection.content") else { return Vec::new() };
    let lang_ix = query.capture_index_for_name("injection.language");
    let mut cursor = QueryCursor::new();
    cursor.set_byte_range(region);
    let mut found: Vec<(Range<usize>, usize, Candidate)> = Vec::new();
    let mut it = cursor.matches(query, tree.root_node(), RopeProvider(rope));
    while let Some(m) = it.next() {
        let Some(content) = m.captures().iter().find(|c| c.index == content_ix) else { continue };
        let name = lang_ix
            .and_then(|ix| m.captures().iter().find(|c| c.index == ix))
            .map(|c| {
                let r = c.node.byte_range();
                let end = r.end.min(rope.len_bytes());
                rope.byte_slice(r.start.min(end)..end).to_string()
            })
            .or_else(|| {
                query
                    .property_settings(m.pattern_index)
                    .iter()
                    .find(|p| &*p.key == "injection.language")
                    .and_then(|p| p.value.as_deref().map(str::to_owned))
            });
        let Some(lang) = name.as_deref().and_then(language_index) else { continue };
        let ranges = match content.node.kind() {
            "plus_metadata" | "minus_metadata" => metadata_body(content.node, rope),
            _ => content_ranges(content.node),
        };
        if ranges.is_empty() {
            continue;
        }
        let bytes = ranges.iter().map(|r| r.start_byte..r.end_byte).collect();
        found.push((content.node.byte_range(), m.pattern_index, Candidate { lang, bytes, ranges }));
    }
    found.sort_by(|a, b| a.0.start.cmp(&b.0.start).then(a.0.end.cmp(&b.0.end)).then(a.1.cmp(&b.1)));
    keep_disjoint(&mut found);
    found.into_iter().map(|(_, _, c)| c).collect()
}

/// Drop the entries (sorted by start) that overlap an earlier kept one,
/// identical or nested: `tree_at` binary-searches disjoint spans.
fn keep_disjoint<T>(found: &mut Vec<(Range<usize>, usize, T)>) {
    let mut kept_end = 0;
    found.retain(|(r, _, _)| {
        let keep = r.start >= kept_end;
        if keep {
            kept_end = r.end;
        }
        keep
    });
}

/// Styled char ranges of `query` over `bytes` in `tree`. The first styled
/// pattern matching a node wins (tree-sitter-highlight semantics). With
/// `clip`, node ranges are cut to those byte ranges (an injection's
/// included ranges).
fn query_spans(
    query: &Query,
    styles: &[Option<Style>],
    tree: &Tree,
    rope: &Rope,
    bytes: Range<usize>,
    clip: Option<&[Range<usize>]>,
) -> Vec<(Range<usize>, Style)> {
    let mut cursor = QueryCursor::new();
    cursor.set_byte_range(bytes);
    let mut raw = Vec::new();
    let mut it = cursor.captures(query, tree.root_node(), RopeProvider(rope));
    while let Some((m, idx)) = it.next() {
        let cap = m.captures()[*idx];
        let r = cap.node.byte_range();
        if r.start >= rope.len_bytes() {
            continue;
        }
        // Captures the theme does not style never block other captures.
        let Some(style) = styles.get(cap.index as usize).copied().flatten() else { continue };
        raw.push((r, m.pattern_index, style));
    }
    raw.sort_by(|a, b| a.0.start.cmp(&b.0.start).then(b.0.end.cmp(&a.0.end)).then(a.1.cmp(&b.1)));
    raw.dedup_by(|b, a| a.0 == b.0);
    let mut spans = Vec::with_capacity(raw.len());
    for (r, _, style) in raw {
        let mut push = |r: Range<usize>| {
            let s = rope.byte_to_char(r.start);
            let e = rope.byte_to_char(r.end.min(rope.len_bytes()));
            if e > s {
                spans.push((s..e, style));
            }
        };
        match clip {
            None => push(r),
            Some(clip) => {
                for c in clip {
                    let piece = r.start.max(c.start)..r.end.min(c.end);
                    if piece.start < piece.end {
                        push(piece);
                    }
                }
            }
        }
    }
    spans
}

/// The rope's bytes from `byte` on, as the parser input callback wants them.
fn read_chunk(rope: &Rope, byte: usize) -> &[u8] {
    if byte >= rope.len_bytes() {
        return &[];
    }
    let (chunk, start, _, _) = rope.chunk_at_byte(byte);
    &chunk.as_bytes()[byte - start..]
}

/// `styles_for` of every language in `LANGUAGES`; empty when `def` has no
/// injection query.
fn inner_styles_for(def: &LanguageDef, theme: &Theme) -> Vec<Vec<Option<Style>>> {
    if def.injections.is_some() { LANGUAGES.iter().map(|d| styles_for(d, theme)).collect() } else { Vec::new() }
}

pub struct Syntax {
    pub def: &'static LanguageDef,
    parser: Parser,
    tree: Option<Tree>,
    styles: Vec<Option<Style>>,
    dirty: bool,
    /// Highlights of the last queried window, keyed by first line and rows.
    cache: Option<(u64, Highlights)>,
    /// Bracket depths of the last queried window, keyed like `cache`.
    bracket_cache: Option<(u64, Vec<(usize, usize)>)>,
    /// Parses the injections (its language and included ranges are set per parse).
    inner: Parser,
    /// Sorted by start, disjoint.
    injections: Vec<Injection>,
    /// `styles_for` of every language in `LANGUAGES`, by index; empty when
    /// the language has no injection query.
    inner_styles: Vec<Vec<Option<Style>>>,
    /// Bytes edited since the last reparse, in the current text.
    edited: Option<Range<usize>>,
    /// Byte length of the rope a `reparse_within` was cut short on; the parser holds that unfinished parse.
    pending: Option<usize>,
    /// Parse time `frame_parse` may spend per call.
    frame_budget: Duration,
    #[cfg(test)]
    inner_parses: usize,
}

/// Parse time one drawn group may spend per frame; the rest resumes on the next loop turn.
pub const FRAME_PARSE_BUDGET: Duration = Duration::from_millis(4);

impl std::fmt::Debug for Syntax {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Syntax")
            .field("language", &self.def.name)
            .field("parsed", &self.tree.is_some())
            .field("injections", &self.injections.len())
            .field("pending", &self.pending.is_some())
            .finish()
    }
}

impl Syntax {
    pub fn new(def: &'static LanguageDef, theme: &Theme) -> Option<Self> {
        // No highlight query, no Syntax (the language stays detected).
        def.highlight_query()?;
        let mut parser = Parser::new();
        parser.set_language(&def.language).map_err(|e| tracing::error!("set_language {}: {e}", def.name)).ok()?;
        Some(Self {
            def,
            parser,
            tree: None,
            styles: styles_for(def, theme),
            dirty: true,
            cache: None,
            bracket_cache: None,
            inner: Parser::new(),
            injections: Vec::new(),
            inner_styles: inner_styles_for(def, theme),
            edited: None,
            pending: None,
            frame_budget: if cfg!(test) { Duration::from_secs(60) } else { FRAME_PARSE_BUDGET },
            #[cfg(test)]
            inner_parses: 0,
        })
    }

    /// Take the capture styles from `theme` again (hot reload); the parse
    /// tree stays.
    pub fn restyle(&mut self, theme: &Theme) {
        self.styles = styles_for(self.def, theme);
        self.inner_styles = inner_styles_for(self.def, theme);
        self.cache = None;
        self.bracket_cache = None;
    }

    #[cfg(test)]
    pub fn for_path(path: &Path, theme: &Theme) -> Option<Self> {
        Self::new(detect(path)?, theme)
    }

    /// Record an edit already applied to `rope` (positions are chars).
    pub fn note_change(&mut self, rope: &Rope, at: usize, _old_len: usize, new_len: usize, old: &str, new: &str) {
        if self.pending.take().is_some() {
            self.parser.reset();
        }
        self.dirty = true;
        self.cache = None;
        self.bracket_cache = None;
        let start_byte = rope.char_to_byte(at.min(rope.len_chars()));
        let start_row = rope.byte_to_line(start_byte);
        let start_col = start_byte - rope.line_to_byte(start_row);
        let old_end_byte = start_byte + old.len();
        let new_end_byte = start_byte + new.len();
        let old_end_position = match old.rfind('\n') {
            Some(i) => Point::new(start_row + old.matches('\n').count(), old.len() - i - 1),
            None => Point::new(start_row, start_col + old.len()),
        };
        let new_end_char = (at + new_len).min(rope.len_chars());
        let new_end_byte_r = rope.char_to_byte(new_end_char);
        let new_row = rope.byte_to_line(new_end_byte_r);
        let new_end_position = Point::new(new_row, new_end_byte_r - rope.line_to_byte(new_row));
        let edit = InputEdit {
            start_byte,
            old_end_byte,
            new_end_byte,
            start_position: Point::new(start_row, start_col),
            old_end_position,
            new_end_position,
        };
        if self.def.injections.is_some() {
            self.edited = Some(match self.edited.take() {
                Some(r) => {
                    start_byte.min(map_byte(r.start, start_byte, old_end_byte, new_end_byte))
                        ..map_byte(r.end, start_byte, old_end_byte, new_end_byte).max(new_end_byte)
                }
                None => start_byte..new_end_byte,
            });
            let changed = start_byte..old_end_byte;
            for inj in &mut self.injections {
                inj.dirty |= touches(&span(&inj.bytes), &changed);
                for b in &mut inj.bytes {
                    *b = map_byte(b.start, start_byte, old_end_byte, new_end_byte)..map_byte(b.end, start_byte, old_end_byte, new_end_byte);
                }
                inj.tree.edit(&edit);
            }
        }
        if let Some(tree) = &mut self.tree {
            tree.edit(&edit);
        }
    }

    pub fn reparse(&mut self, rope: &Rope) {
        if !self.dirty && self.tree.is_some() {
            return;
        }
        if self.pending.take().is_some() {
            self.parser.reset();
        }
        let old = if self.def.injections.is_some() { self.tree.clone() } else { None };
        if let Some(tree) = self.parser.parse_with_options(&mut |byte, _| read_chunk(rope, byte), self.tree.as_ref(), None) {
            self.finish_host(rope, tree, old);
        }
    }

    /// Host parse with a deadline. Returns `true` when the host tree, the
    /// front-matter pass and the injections are current for `rope`: nothing
    /// was dirty, or the parse completed in this call. Returns `false` when
    /// the parse was cut short at `deadline` (`parse_pending()` is then true;
    /// `tree`, `dirty` and `edited` stay as they were, and the next call
    /// resumes) or failed without a cut (`parse_pending()` false, `dirty`
    /// stays true, as in `reparse`). A deadline already passed is valid: each
    /// call still makes progress.
    pub fn reparse_within(&mut self, rope: &Rope, deadline: Instant) -> bool {
        if !self.dirty && self.tree.is_some() {
            return true;
        }
        if self.pending.is_some_and(|n| n != rope.len_bytes()) {
            self.pending = None;
            self.parser.reset();
        }
        let old = if self.def.injections.is_some() { self.tree.clone() } else { None };
        let mut cut = false;
        let mut cb = |_: &ParseState| {
            if Instant::now() >= deadline {
                cut = true;
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        };
        let parsed = self.parser.parse_with_options(
            &mut |byte, _| read_chunk(rope, byte),
            self.tree.as_ref(),
            Some(ParseOptions::new().progress_callback(&mut cb)),
        );
        match parsed {
            Some(tree) => {
                self.pending = None;
                self.finish_host(rope, tree, old);
                true
            }
            None => {
                self.pending = cut.then(|| rope.len_bytes());
                false
            }
        }
    }

    /// True from a cut-short `reparse_within` until that parse completes or
    /// the parser is reset. Implies `dirty`.
    pub fn parse_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// One frame's parse. The first parse of a syntax (no tree yet) runs to
    /// the end, as there is no old tree to show. Later parses stop after the
    /// frame budget; `parse_pending()` then tells the caller to come back.
    pub fn frame_parse(&mut self, rope: &Rope) {
        if self.tree.is_none() {
            self.reparse(rope);
        } else {
            self.reparse_within(rope, Instant::now() + self.frame_budget);
        }
    }

    #[cfg(test)]
    pub fn set_frame_budget(&mut self, d: Duration) {
        self.frame_budget = d;
    }

    /// A completed host parse: markdown front-matter re-parse, store the
    /// tree, clear `dirty`, bring the injections up to date.
    fn finish_host(&mut self, rope: &Rope, mut tree: Tree, old: Option<Tree>) {
        if self.def.name == "markdown"
            && let Some(range) = rejected_front_matter(&tree, rope)
            && self.parser.set_included_ranges(&[range]).is_ok()
        {
            let again = self.parser.parse_with_options(&mut |byte, _| read_chunk(rope, byte), Some(&tree), None);
            let _ = self.parser.set_included_ranges(&[]);
            if let Some(again) = again {
                tree = again;
            }
        }
        self.tree = Some(tree);
        self.dirty = false;
        self.invalidate();
        self.update_injections(rope, old.as_ref());
    }

    /// Bring the injections up to date with the new host tree: only the
    /// region that changed is queried, and an inner tree is parsed again
    /// only when an edit touched it or its ranges changed.
    fn update_injections(&mut self, rope: &Rope, old: Option<&Tree>) {
        let def = self.def;
        let Some(query) = def.injections_query() else { return };
        let edited = self.edited.take();
        let Some(new) = self.tree.as_ref() else { return };
        let len = rope.len_bytes();
        let region = match old {
            None => 0..len,
            Some(old) => {
                let (mut lo, mut hi) = (usize::MAX, 0usize);
                let mut add = |r: Range<usize>| {
                    lo = lo.min(r.start);
                    hi = hi.max(r.end);
                };
                if let Some(e) = edited {
                    add(e);
                }
                for r in old.changed_ranges(new) {
                    add(r.start_byte..r.end_byte);
                }
                if lo > hi {
                    return;
                }
                lo.saturating_sub(1).min(len)..(hi + 1).min(len)
            }
        };
        let found = collect_injections(query, new, rope, region.clone());
        let (mut kept, mut pool): (Vec<Injection>, Vec<Injection>) = std::mem::take(&mut self.injections).into_iter().partition(|inj| {
            let s = span(&inj.bytes);
            s.start < s.end && !touches(&s, &region) && !found.iter().any(|c| overlaps(&s, &span(&c.bytes)))
        });
        let mut fresh: Vec<Injection> = Vec::new();
        for c in found {
            if kept.len() + fresh.len() >= MAX_INJECTIONS {
                tracing::debug!("more than {MAX_INJECTIONS} injections; the rest keep the host highlighting");
                break;
            }
            let cs = span(&c.bytes);
            let reused = pool.iter().position(|p| p.lang == c.lang && overlaps(&span(&p.bytes), &cs)).map(|i| pool.remove(i));
            if let Some(p) = &reused
                && !p.dirty
                && p.bytes == c.bytes
            {
                fresh.push(reused.unwrap());
                continue;
            }
            if let Err(e) = self.inner.set_language(&LANGUAGES[c.lang].language) {
                tracing::debug!("injection set_language: {e}");
                continue;
            }
            if let Err(e) = self.inner.set_included_ranges(&c.ranges) {
                tracing::debug!("injection included ranges: {e}");
                continue;
            }
            #[cfg(test)]
            {
                self.inner_parses += 1;
            }
            let old_tree = reused.as_ref().map(|p| &p.tree);
            let Some(tree) = self.inner.parse_with_options(&mut |byte, _| read_chunk(rope, byte), old_tree, None) else { continue };
            fresh.push(Injection { lang: c.lang, bytes: c.bytes, tree, dirty: false });
        }
        kept.append(&mut fresh);
        kept.sort_by_key(|inj| span(&inj.bytes).start);
        for inj in &mut kept {
            inj.dirty = false;
        }
        self.injections = kept;
    }

    /// The host tree.
    pub fn tree(&self) -> Option<&Tree> {
        self.tree.as_ref()
    }

    /// The tree that owns byte `byte`: the injection whose ranges hold it
    /// (`start <= byte < end`), else the host tree.
    pub fn tree_at(&self, byte: usize) -> Option<&Tree> {
        let i = self.injections.partition_point(|inj| span(&inj.bytes).start <= byte);
        if let Some(inj) = i.checked_sub(1).map(|i| &self.injections[i])
            && inj.bytes.iter().any(|r| r.contains(&byte))
        {
            return Some(&inj.tree);
        }
        self.tree.as_ref()
    }

    /// `tree_at` for a char position (clamped to the text).
    pub fn tree_at_char(&self, rope: &Rope, pos: usize) -> Option<&Tree> {
        self.tree_at(rope.char_to_byte(pos.min(rope.len_chars())))
    }

    /// The host tree, then every injection's.
    pub fn trees(&self) -> impl Iterator<Item = &Tree> {
        self.tree.iter().chain(self.injections.iter().map(|inj| &inj.tree))
    }

    /// Language names of the injections, in text order.
    #[cfg(all(test, any(feature = "lang-md", all(feature = "lang-html", feature = "lang-js", feature = "lang-css"))))]
    pub fn injection_langs(&self) -> Vec<&'static str> {
        self.injections.iter().map(|inj| LANGUAGES[inj.lang].name).collect()
    }

    /// How many inner parses ran so far.
    #[cfg(all(test, any(feature = "lang-md", all(feature = "lang-html", feature = "lang-js", feature = "lang-css"))))]
    pub fn inner_parses(&self) -> usize {
        self.inner_parses
    }

    /// Highlights for `rows` lines starting at `first_line`.
    pub fn highlights(&mut self, rope: &Rope, first_line: usize, rows: usize) -> Highlights {
        let key = (first_line as u64) << 32 | rows as u64;
        if let Some((k, h)) = &self.cache
            && *k == key
            && !self.dirty
        {
            return h.clone();
        }
        // While a parse is pending the frame shows the old tree, already moved by `note_change`.
        if !self.parse_pending() {
            self.reparse(rope);
        }
        let Some(tree) = &self.tree else { return Highlights::default() };
        let Range { start: start_byte, end: end_byte } = window_bytes(rope, first_line, rows);
        let Some(query) = self.def.highlight_query() else { return Highlights::default() };
        let mut spans = query_spans(query, &self.styles, tree, rope, start_byte..end_byte, None);
        for inj in &self.injections {
            let s = span(&inj.bytes);
            if s.end <= start_byte || s.start >= end_byte {
                continue;
            }
            let Some(styles) = self.inner_styles.get(inj.lang) else { continue };
            let Some(query) = LANGUAGES[inj.lang].highlight_query() else { continue };
            spans.extend(query_spans(query, styles, &inj.tree, rope, s.start.max(start_byte)..s.end.min(end_byte), Some(&inj.bytes)));
        }
        let h = Highlights::flatten(spans);
        self.cache = Some((key, h.clone()));
        h
    }

    /// The `()[]{}` tokens of `rows` lines from `first_line`, outside strings
    /// and comments, as (char, nesting depth), sorted: the host tree's (none
    /// for Markdown), then those of the injections that meet the window.
    /// Cached like `highlights`.
    pub fn bracket_depths(&mut self, rope: &Rope, first_line: usize, rows: usize) -> Vec<(usize, usize)> {
        let key = (first_line as u64) << 32 | rows as u64;
        if let Some((k, d)) = &self.bracket_cache
            && *k == key
            && !self.dirty
        {
            return d.clone();
        }
        // While a parse is pending the frame shows the old tree, already moved by `note_change`.
        if !self.parse_pending() {
            self.reparse(rope);
        }
        let Some(tree) = &self.tree else { return Vec::new() };
        let bytes = window_bytes(rope, first_line, rows);
        let mut out = Vec::new();
        // Markdown's own brackets are prose, link labels and link titles;
        // only its injected code is coloured.
        if self.def.name != "markdown" {
            super::brackets::depths(rope, tree, bytes.clone(), &mut out);
        }
        for inj in &self.injections {
            let s = span(&inj.bytes);
            if s.end <= bytes.start || s.start >= bytes.end {
                continue;
            }
            super::brackets::depths(rope, &inj.tree, s.start.max(bytes.start)..s.end.min(bytes.end), &mut out);
        }
        // Stable: on a char both trees mark, the host's entry stays.
        out.sort_by_key(|&(p, _)| p);
        out.dedup_by_key(|e| e.0);
        self.bracket_cache = Some((key, out.clone()));
        out
    }

    pub fn invalidate(&mut self) {
        self.cache = None;
        self.bracket_cache = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flatten_nested_spans_inner_wins() {
        let a = Style::default().fg(ratatui::style::Color::Red);
        let b = Style::default().fg(ratatui::style::Color::Blue);
        let h = Highlights::flatten(vec![(0..10, a), (3..5, b), (7..8, b)]);
        assert_eq!(h.style_at(0), Some(a));
        assert_eq!(h.style_at(3), Some(b));
        assert_eq!(h.style_at(5), Some(a));
        assert_eq!(h.style_at(7), Some(b));
        assert_eq!(h.style_at(9), Some(a));
        assert_eq!(h.style_at(10), None);
    }

    fn sorted_disjoint(h: &Highlights) -> bool {
        h.spans.iter().all(|(r, _)| r.start < r.end) && h.spans.windows(2).all(|w| w[0].0.end <= w[1].0.start)
    }

    fn overlay_styles() -> (Style, Style, Style, Style) {
        use ratatui::style::Color;
        (
            Style::default().fg(Color::Red),
            Style::default().fg(Color::Blue),
            Style::default().fg(Color::Green),
            Style::default().fg(Color::Yellow),
        )
    }

    #[test]
    fn overlay_inside_a_span_splits_it() {
        let (a, _, s, _) = overlay_styles();
        let mut h = Highlights { spans: vec![(0..10, a)] };
        h.overlay([(3..5, s)]);
        assert_eq!(h.spans, vec![(0..3, a), (3..5, s), (5..10, a)]);
        assert!(sorted_disjoint(&h));
    }

    #[test]
    fn overlay_across_spans_and_gaps() {
        let (a, b, s, _) = overlay_styles();
        let mut h = Highlights { spans: vec![(0..4, a), (6..10, b)] };
        h.overlay([(2..8, s)]);
        assert_eq!(h.spans, vec![(0..2, a), (2..8, s), (8..10, b)]);
        assert!(sorted_disjoint(&h));
        let mut h = Highlights { spans: vec![(0..4, a), (6..10, b)] };
        h.overlay([(6..10, s)]);
        assert_eq!(h.spans, vec![(0..4, a), (6..10, s)]);
        assert!(sorted_disjoint(&h));
    }

    #[test]
    fn overlay_adjacent_spans_and_gaps() {
        let (a, b, s, t) = overlay_styles();
        let mut h = Highlights { spans: vec![(0..4, a), (8..10, b)] };
        h.overlay([(4..6, s), (10..12, t)]);
        assert_eq!(h.spans, vec![(0..4, a), (4..6, s), (8..10, b), (10..12, t)]);
        assert!(sorted_disjoint(&h));
    }

    #[test]
    fn overlay_empty_input_changes_nothing() {
        let (a, _, s, _) = overlay_styles();
        let mut h = Highlights { spans: vec![(0..10, a)] };
        h.overlay([]);
        assert_eq!(h.spans, vec![(0..10, a)]);
        h.overlay([(5..5, s)]);
        assert_eq!(h.spans, vec![(0..10, a)]);
        assert!(sorted_disjoint(&h));
        let mut e = Highlights::default();
        e.overlay([(2..4, s)]);
        assert_eq!(e.spans, vec![(2..4, s)]);
        assert!(sorted_disjoint(&e));
    }

    #[test]
    fn overlay_sorts_and_drops_overlapping_input() {
        let (a, _, s, t) = overlay_styles();
        let mut h = Highlights { spans: vec![(0..10, a)] };
        h.overlay([(6..8, t), (2..4, s), (3..7, s)]);
        assert_eq!(h.spans, vec![(0..2, a), (2..4, s), (4..6, a), (6..8, t), (8..10, a)]);
        assert!(sorted_disjoint(&h));
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn rust_keywords_highlighted_and_incremental() {
        let theme = Theme::default();
        let def = language_for_name("rust").expect("rust grammar");
        let mut syn = Syntax::new(def, &theme).unwrap();
        let mut rope = Rope::from_str("fn main() { let x = \"hi\"; }\n");
        let h = syn.highlights(&rope, 0, 1);
        let kw = theme.capture_style("keyword").unwrap();
        let st = theme.capture_style("string").unwrap();
        assert_eq!(h.style_at(0), Some(kw), "fn is a keyword");
        assert_eq!(h.style_at(21), Some(st), "string literal");
        // Insert text before the string and check the string still highlights.
        let at = 12;
        rope.insert(at, "let y = 1; ");
        syn.note_change(&rope, at, 0, 11, "", "let y = 1; ");
        let h = syn.highlights(&rope, 0, 1);
        assert_eq!(h.style_at(21 + 11), Some(st));
        assert_eq!(h.style_at(12), Some(kw), "inserted let is a keyword");
        assert_eq!(h.style_at(20), theme.capture_style("number"), "integer literal");
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn highlight_text_splits_spans_per_line() {
        let theme = Theme::default();
        let def = language_for_name("rust").expect("rust grammar");
        let lines = highlight_text(def, "fn a() {}\nlet x = 1;", &theme);
        assert_eq!(lines.len(), 2);
        let kw = theme.capture_style("keyword").unwrap();
        assert!(lines[0].contains(&(0..2, kw)));
        assert_eq!(lines[1][0].0.start, 0);
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn restyle_changes_highlight_styles() {
        use ratatui::style::Color;
        let def = language_for_name("rust").expect("rust grammar");
        let mut syn = Syntax::new(def, &Theme::darcula()).unwrap();
        let rope = Rope::from_str("fn main() {}\n");
        let before = syn.highlights(&rope, 0, 1).style_at(0).unwrap();
        assert_ne!(before.fg, Some(Color::Rgb(1, 2, 3)));
        let mut theme = Theme::darcula();
        theme.apply_toml("[syntax]\nkeyword = \"#010203\"\n", false).unwrap();
        syn.restyle(&theme);
        // Same window as before: the cache must not serve the old style.
        assert_eq!(syn.highlights(&rope, 0, 1).style_at(0).unwrap().fg, Some(Color::Rgb(1, 2, 3)));
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn building_languages_compiles_no_query() {
        let langs = build_languages();
        assert!(!langs.is_empty());
        for def in &langs {
            assert!(def.highlight_query.get().is_none(), "{} compiled highlight at build", def.name);
            assert!(def.tags_query.get().is_none(), "{} compiled tags at build", def.name);
            assert!(def.imports_query.get().is_none(), "{} compiled imports at build", def.name);
            assert!(def.injections_query.get().is_none(), "{} compiled injections at build", def.name);
        }
        for def in &langs {
            def.highlight_query();
            assert!(def.full_query(), "{} highlight query is partial", def.name);
            assert!(def.highlight_query.get().is_some(), "{} highlight not cached", def.name);
        }
    }

    #[test]
    fn every_enabled_grammar_compiles_its_query() {
        let enabled = [
            cfg!(feature = "lang-rust"),
            cfg!(feature = "lang-js"),
            cfg!(feature = "lang-ts"),
            cfg!(feature = "lang-ts"),
            cfg!(feature = "lang-python"),
            cfg!(feature = "lang-json"),
            cfg!(feature = "lang-toml"),
            cfg!(feature = "lang-bash"),
            cfg!(feature = "lang-md"),
            cfg!(feature = "lang-csharp"),
            cfg!(feature = "lang-yaml"),
            cfg!(feature = "lang-html"),
            cfg!(feature = "lang-css"),
            cfg!(feature = "lang-scss"),
            cfg!(feature = "lang-xml"),
            cfg!(feature = "lang-go"),
            cfg!(feature = "lang-c"),
            cfg!(feature = "lang-cpp"),
            cfg!(feature = "lang-java"),
            cfg!(feature = "lang-php"),
            cfg!(feature = "lang-lua"),
            cfg!(feature = "lang-dockerfile"),
            cfg!(feature = "lang-make"),
            cfg!(feature = "lang-ini"),
            cfg!(feature = "lang-cmake"),
            cfg!(feature = "lang-diff"),
            cfg!(feature = "lang-properties"),
            cfg!(feature = "lang-requirements"),
            cfg!(feature = "lang-nginx"),
            cfg!(feature = "lang-gitcommit"),
            cfg!(feature = "lang-sql"),
            cfg!(feature = "lang-ruby"),
            cfg!(feature = "lang-kotlin"),
            cfg!(feature = "lang-swift"),
            cfg!(feature = "lang-zig"),
            cfg!(feature = "lang-hcl"),
            cfg!(feature = "lang-nix"),
            cfg!(feature = "lang-proto"),
            cfg!(feature = "lang-graphql"),
        ];
        let names: Vec<&str> = LANGUAGES.iter().map(|l| l.name).collect();
        assert_eq!(names.len(), enabled.iter().filter(|e| **e).count(), "loaded: {names:?}");
        let none: Vec<&str> = LANGUAGES.iter().filter(|l| l.highlight_query().is_none()).map(|l| l.name).collect();
        assert!(none.is_empty(), "highlight query does not compile for {none:?}");
        // A loaded grammar may still have dropped query parts; that is a bug too.
        let partial: Vec<&str> = LANGUAGES.iter().filter(|l| !l.full_query()).map(|l| l.name).collect();
        assert!(partial.is_empty(), "query fell back to a partial set for {partial:?}");
        let tagged: Vec<&str> = LANGUAGES.iter().filter(|l| l.tags.is_some()).map(|l| l.name).collect();
        let broken: Vec<&str> = LANGUAGES.iter().filter(|l| l.tags.is_some() && l.tags_query().is_none()).map(|l| l.name).collect();
        assert!(broken.is_empty(), "tags query does not compile for {broken:?}");
        for name in
            ["rust", "javascript", "typescript", "tsx", "python", "go", "c", "cpp", "java", "csharp", "php", "ruby", "kotlin", "swift"]
        {
            assert_eq!(tagged.contains(&name), names.contains(&name), "{name} has tags when enabled");
        }
        let importing: Vec<&str> = LANGUAGES.iter().filter(|l| l.imports.is_some()).map(|l| l.name).collect();
        let broken: Vec<&str> = LANGUAGES.iter().filter(|l| l.imports.is_some() && l.imports_query().is_none()).map(|l| l.name).collect();
        assert!(broken.is_empty(), "imports query does not compile for {broken:?}");
        for name in ["rust", "javascript", "typescript", "tsx", "python", "go", "c", "cpp", "java"] {
            assert_eq!(importing.contains(&name), names.contains(&name), "{name} has imports when enabled");
        }
        let injecting: Vec<&str> = LANGUAGES.iter().filter(|l| l.injections.is_some()).map(|l| l.name).collect();
        let broken: Vec<&str> =
            LANGUAGES.iter().filter(|l| l.injections.is_some() && l.injections_query().is_none()).map(|l| l.name).collect();
        assert!(broken.is_empty(), "injections query does not compile for {broken:?}");
        for name in ["markdown", "html"] {
            assert_eq!(injecting.contains(&name), names.contains(&name), "{name} has injections when enabled");
        }
        assert!(injecting.iter().all(|n| ["markdown", "html"].contains(n)), "no other language injects: {injecting:?}");
    }

    #[cfg(feature = "lang-json")]
    #[test]
    fn json_strings_highlighted() {
        let theme = Theme::default();
        let mut syn = Syntax::for_path(Path::new("a.json"), &theme).expect("json grammar");
        let rope = Rope::from_str("{\"key\": \"value\", \"n\": 1}\n");
        let h = syn.highlights(&rope, 0, 1);
        let st = theme.capture_style("string").unwrap();
        // The value string is a plain string; the key may use a more specific capture.
        assert_eq!(h.style_at(10), Some(st));
        assert!(h.style_at(2).is_some(), "key highlighted");
        assert_eq!(h.style_at(22), theme.capture_style("number"));
    }

    #[cfg(feature = "lang-toml")]
    #[test]
    fn toml_strings_highlighted() {
        let theme = Theme::default();
        let mut syn = Syntax::for_path(Path::new("Cargo.toml"), &theme).expect("toml grammar");
        let rope = Rope::from_str("[package]\nname = \"jetl\"\n");
        let h = syn.highlights(&rope, 0, 2);
        assert_eq!(h.style_at(18), theme.capture_style("string"));
    }

    /// Style at the first char of `needle` in `src`, highlighted as `file`.
    #[allow(dead_code)]
    fn style_of(file: &str, src: &str, needle: &str) -> Option<Style> {
        let theme = Theme::default();
        let mut syn = Syntax::for_path(Path::new(file), &theme).unwrap_or_else(|| panic!("grammar for {file}"));
        let rope = Rope::from_str(src);
        let h = syn.highlights(&rope, 0, rope.len_lines());
        let at = src.find(needle).unwrap_or_else(|| panic!("{needle:?} in {src:?}"));
        h.style_at(rope.byte_to_char(at))
    }

    #[allow(dead_code)]
    fn cap(name: &str) -> Option<Style> {
        Theme::default().capture_style(name)
    }

    /// Capture names of `name`'s compiled highlight query that Darcula leaves
    /// unstyled, sorted, without `_`-prefixed helper captures.
    #[allow(dead_code)]
    fn unstyled_captures(name: &str) -> Vec<String> {
        let theme = Theme::default();
        let def = language_for_name(name).unwrap_or_else(|| panic!("grammar {name}"));
        let mut v: Vec<String> = def
            .highlight_query()
            .unwrap_or_else(|| panic!("highlight query {name}"))
            .capture_names()
            .iter()
            .filter(|n| !n.starts_with('_') && theme.capture_style(n).is_none())
            .map(|n| n.to_string())
            .collect();
        v.sort();
        v.dedup();
        v
    }

    #[cfg(feature = "lang-csharp")]
    #[test]
    fn csharp_highlighted() {
        let src = "// note\npublic class A { string s = \"hi\"; int n = 42; }\n";
        assert_eq!(style_of("A.cs", src, "// note"), cap("comment"));
        assert_eq!(style_of("A.cs", src, "public"), cap("keyword"));
        assert_eq!(style_of("A.cs", src, "\"hi"), cap("string"));
        assert_eq!(style_of("A.cs", src, "42"), cap("number"));
    }

    #[cfg(feature = "lang-yaml")]
    #[test]
    fn yaml_highlighted() {
        let src = "# c\nname: \"jetl\"\ncount: 3\n";
        assert_eq!(style_of("a.yml", src, "# c"), cap("comment"));
        assert_eq!(style_of("a.yml", src, "\"jetl"), cap("string"));
        assert_eq!(style_of("a.yml", src, "name"), cap("property"), "key is not a string");
        assert_eq!(style_of("a.yml", src, "3"), cap("number"));
    }

    #[cfg(feature = "lang-html")]
    #[test]
    fn html_highlighted() {
        let src = "<!-- c -->\n<div class=\"a\">x</div>\n";
        assert_eq!(style_of("a.html", src, "<!--"), cap("comment"));
        assert_eq!(style_of("a.html", src, "div"), cap("tag"));
        assert_eq!(style_of("a.html", src, "class"), cap("attribute"));
        assert_eq!(style_of("a.vue", src, "a\">"), cap("string"));
    }

    #[cfg(feature = "lang-css")]
    #[test]
    fn css_highlighted() {
        let src = "/* c */\n@media print { a { color: red; content: \"x\"; } }\n";
        assert_eq!(style_of("a.css", src, "/*"), cap("comment"));
        assert_eq!(style_of("a.css", src, "@media"), cap("media"));
        assert_eq!(style_of("a.css", src, "a {"), cap("tag"));
        assert_eq!(style_of("a.css", src, "color"), cap("property"));
        assert_eq!(style_of("a.css", src, "\"x"), cap("string"));
    }

    #[cfg(feature = "lang-scss")]
    #[test]
    fn scss_highlighted() {
        let src = "// c\n@use \"base\";\n.a { @include m; }\n";
        assert_eq!(style_of("a.scss", src, "// c"), cap("comment"));
        if cfg!(feature = "lang-css") {
            assert_eq!(style_of("a.scss", src, "\"base"), cap("string"), "string from the CSS query");
        }
        assert_eq!(style_of("a.scss", src, "@include"), cap("include"));
        assert!(cap("include").is_some());
    }

    #[cfg(feature = "lang-xml")]
    #[test]
    fn xml_highlighted() {
        let src = "<?xml version=\"1.0\"?>\n<!-- c -->\n<Project Sdk=\"x\"><a/></Project>\n";
        assert_eq!(style_of("a.csproj", src, "<!--"), cap("comment"));
        assert_eq!(style_of("a.csproj", src, "Project"), cap("tag"));
        assert!(style_of("a.csproj", src, "Sdk").is_some(), "attribute name highlighted");
        assert_eq!(style_of("a.csproj", src, "x\"><a"), cap("string"));
    }

    #[cfg(feature = "lang-go")]
    #[test]
    fn go_highlighted() {
        let src = "// c\npackage main\nfunc (t *T) Get() int { return len(\"hi\") + 42 }\nfunc main() { fmt.Println(nil) }\n";
        assert_eq!(style_of("main.go", src, "// c"), cap("comment"));
        assert_eq!(style_of("main.go", src, "func"), cap("keyword"));
        assert_eq!(style_of("main.go", src, "Get"), cap("function"));
        assert_eq!(style_of("main.go", src, "main()"), cap("function"));
        assert_eq!(style_of("main.go", src, "len"), cap("function.builtin"), "builtin wins over plain call");
        assert_eq!(style_of("main.go", src, "\"hi"), cap("string"));
        assert_eq!(style_of("main.go", src, "42"), cap("number"));
    }

    #[cfg(feature = "lang-c")]
    #[test]
    fn c_highlighted() {
        let src = "/* b */\n#include <stdio.h>\nstatic unsigned long add(int a) { s.f(); return printf(\"%d\", 1); }\n";
        assert_eq!(style_of("a.h", src, "/* b"), cap("comment"));
        assert_eq!(style_of("a.c", src, "#include"), cap("keyword"));
        assert_eq!(style_of("a.c", src, "static"), cap("keyword"));
        assert_eq!(style_of("a.c", src, "unsigned"), cap("type.builtin"));
        assert_eq!(style_of("a.c", src, "int a"), cap("type.builtin"));
        assert_eq!(style_of("a.c", src, "add"), cap("function"));
        assert_eq!(style_of("a.c", src, "f()"), cap("function"), "called field is a function, not a property");
        assert_eq!(style_of("a.c", src, "\"%d"), cap("string"));
        assert_eq!(style_of("a.c", src, "1)"), cap("number"));
    }

    #[cfg(feature = "lang-cpp")]
    #[test]
    fn cpp_highlighted() {
        let src = "// c\nnamespace ns { class A { public: void run(); }; }\nvoid ns::A::run() { auto v = std::vector<int>{}; v.push_back(\"x\"); a::b::go(); throw nullptr; }\n";
        assert_eq!(style_of("a.cpp", src, "// c"), cap("comment"), "comment from the C query");
        assert_eq!(style_of("a.hpp", src, "namespace"), cap("keyword"));
        assert_eq!(style_of("a.cc", src, "class"), cap("keyword"));
        assert_eq!(style_of("a.cpp", src, "run()"), cap("function"));
        assert_eq!(style_of("a.cpp", src, "run() {"), cap("function"), "two scopes deep");
        assert_eq!(style_of("a.cpp", src, "go()"), cap("function"));
        assert_eq!(style_of("a.cpp", src, "auto"), cap("type.builtin"));
        assert_eq!(style_of("a.cpp", src, "push_back"), cap("function"));
        assert_eq!(style_of("a.cpp", src, "\"x"), cap("string"));
    }

    #[cfg(feature = "lang-java")]
    #[test]
    fn java_highlighted() {
        let src = "// c\n@Override\npublic class A { void run() { System.out.println(\"hi\" + 42); } }\n";
        assert_eq!(style_of("A.java", src, "// c"), cap("comment"));
        assert_eq!(style_of("A.java", src, "Override"), cap("attribute"));
        assert_eq!(style_of("A.java", src, "public"), cap("keyword"));
        assert_eq!(style_of("A.java", src, "void"), cap("type.builtin"));
        assert_eq!(style_of("A.java", src, "run"), cap("function"));
        assert_eq!(style_of("A.java", src, "println"), cap("function"));
        assert_eq!(style_of("A.java", src, "\"hi"), cap("string"));
        assert_eq!(style_of("A.java", src, "42"), cap("number"));
    }

    #[cfg(feature = "lang-php")]
    #[test]
    fn php_highlighted() {
        let src = "<?php\n// c\nclass A { public function run() { echo strlen(\"hi\"); return 42; } }\n";
        assert_eq!(style_of("a.php", src, "<?php"), cap("tag"));
        assert_eq!(style_of("a.php", src, "// c"), cap("comment"));
        assert_eq!(style_of("a.php", src, "class"), cap("keyword"));
        assert_eq!(style_of("a.php", src, "function"), cap("keyword"));
        assert_eq!(style_of("a.php", src, "run"), cap("function"));
        assert_eq!(style_of("a.php", src, "strlen"), cap("function"));
        assert_eq!(style_of("a.php", src, "\"hi"), cap("string"));
        assert_eq!(style_of("a.php", src, "42"), cap("number"));
    }

    #[cfg(feature = "lang-lua")]
    #[test]
    fn lua_highlighted() {
        let src = "-- c\nlocal function f(x)\n  if x then print(\"hi\") end\n  for i = 1, 3 do x:go() end\n  return 42\nend\n";
        assert_eq!(style_of("a.lua", src, "-- c"), cap("comment"));
        assert_eq!(style_of("a.lua", src, "local"), cap("keyword"));
        assert_eq!(style_of("a.lua", src, "if"), cap("keyword"));
        assert_eq!(style_of("a.lua", src, "for"), cap("keyword"));
        assert_eq!(style_of("a.lua", src, "return"), cap("keyword"));
        assert_eq!(style_of("a.lua", src, "f("), cap("function"));
        assert_eq!(style_of("a.lua", src, "go"), cap("function"));
        assert_eq!(style_of("a.lua", src, "print"), cap("function.builtin"), "builtin wins over plain call");
        assert_eq!(style_of("a.lua", src, "\"hi"), cap("string"));
        assert_eq!(style_of("a.lua", src, "42"), cap("number"));
        assert!(cap("if").is_none() && cap("conditional") == cap("keyword"));
    }

    #[cfg(feature = "lang-dockerfile")]
    #[test]
    fn dockerfile_highlighted() {
        let src = "# c\nFROM rust:1.80 AS build\nENV A=b\nEXPOSE 8080\nCMD [\"jetl\"]\n";
        for file in ["Dockerfile", "Containerfile", "dev.Dockerfile"] {
            assert_eq!(detect(Path::new(file)).map(|l| l.name), Some("dockerfile"), "{file}");
        }
        assert_eq!(style_of("Dockerfile", src, "# c"), cap("comment"));
        assert_eq!(style_of("Dockerfile", src, "FROM"), cap("keyword"));
        assert_eq!(style_of("Dockerfile", src, "AS"), cap("keyword"));
        assert_eq!(style_of("Dockerfile", src, "A=b"), cap("property"));
        assert_eq!(style_of("Dockerfile", src, "8080"), cap("number"));
        assert_eq!(style_of("Dockerfile", src, "\"jetl"), cap("string"));
    }

    #[cfg(feature = "lang-make")]
    #[test]
    fn make_highlighted() {
        let src = "# c\ninclude config.mk\nCC := gcc\nifeq ($(CC),gcc)\nX = 1\nendif\nall: main.o\n\tgcc -o app main.o\n";
        for file in ["Makefile", "makefile", "GNUmakefile", "a.mk", "a.mak", "B.MK"] {
            assert_eq!(detect(Path::new(file)).map(|l| l.name), Some("make"), "{file}");
        }
        assert_eq!(style_of("Makefile", src, "# c"), cap("comment"));
        assert_eq!(style_of("Makefile", src, "include"), cap("include"));
        assert_eq!(style_of("Makefile", src, "ifeq"), cap("conditional"));
        assert_eq!(
            unstyled_captures("make"),
            ["clean", "error", "exception", "text.danger", "text.note", "text.warning"],
            "captures Darcula leaves unstyled"
        );
    }

    #[cfg(feature = "lang-ini")]
    #[test]
    fn ini_highlighted() {
        let src = "; c\n# d\n[core]\nbare = true\n";
        let names = [
            ".gitconfig",
            ".editorconfig",
            ".gitmodules",
            ".npmrc",
            ".pypirc",
            ".hgrc",
            ".pylintrc",
            ".flake8",
            ".coveragerc",
            "mimeapps.list",
        ];
        let exts = [
            "ini",
            "cfg",
            "conf",
            "desktop",
            "service",
            "socket",
            "timer",
            "mount",
            "automount",
            "swap",
            "target",
            "path",
            "slice",
            "scope",
            "network",
            "netdev",
            "link",
        ];
        let files = names
            .iter()
            .map(|n| n.to_string())
            .chain(exts.iter().map(|e| format!("a.{e}")))
            .chain(["/etc/systemd/system/x.service".into(), "A.INI".into()]);
        for file in files {
            assert_eq!(detect(Path::new(&file)).map(|l| l.name), Some("ini"), "{file}");
        }
        assert_eq!(style_of("a.ini", src, "; c"), cap("comment"));
        assert_eq!(style_of("a.ini", src, "# d"), cap("comment"));
        assert_eq!(style_of("a.ini", src, "core"), cap("keyword"));
        assert_eq!(style_of("a.ini", src, "bare"), cap("property"));
        assert_eq!(unstyled_captures("ini"), ["spell", "type"], "captures Darcula leaves unstyled");
    }

    #[cfg(feature = "lang-bash")]
    #[test]
    fn env_files_are_bash() {
        for file in [".env", ".env.local", ".env.production", "/p/app/.env.test", ".envrc"] {
            assert_eq!(detect(Path::new(file)).map(|l| l.name), Some("bash"), "{file}");
        }
        for file in [".env.", "x.env"] {
            assert_eq!(detect(Path::new(file)).map(|l| l.name), None, "{file}");
        }
        assert_eq!(style_of(".env.local", "# c\nA=1\n", "# c"), cap("comment"));
    }

    #[cfg(all(feature = "lang-bash", feature = "lang-json", feature = "lang-toml", feature = "lang-yaml", feature = "lang-xml"))]
    #[test]
    fn zero_cost_names_detect() {
        let table = [
            (".bash_aliases", "bash"),
            (".bash_logout", "bash"),
            (".zprofile", "bash"),
            (".zshenv", "bash"),
            (".zlogin", "bash"),
            (".xinitrc", "bash"),
            ("APKBUILD", "bash"),
            ("x.ebuild", "bash"),
            ("x.jsonl", "json"),
            ("a.code-workspace", "json"),
            (".babelrc", "json"),
            (".eslintrc", "json"),
            ("flake.lock", "json"),
            ("composer.lock", "json"),
            ("Pipfile", "toml"),
            ("poetry.lock", "toml"),
            ("uv.lock", "toml"),
            (".clang-format", "yaml"),
            (".clangd", "yaml"),
            (".yamllint", "yaml"),
            ("a.iml", "xml"),
            ("a.wsdl", "xml"),
            ("a.kml", "xml"),
        ];
        for (file, want) in table {
            assert_eq!(detect(Path::new(file)).map(|l| l.name), Some(want), "{file}");
        }
    }

    #[cfg(all(
        feature = "lang-rust",
        feature = "lang-js",
        feature = "lang-ts",
        feature = "lang-python",
        feature = "lang-json",
        feature = "lang-toml",
        feature = "lang-bash",
        feature = "lang-md",
        feature = "lang-html",
        feature = "lang-xml",
        feature = "lang-c",
        feature = "lang-cpp",
        feature = "lang-dockerfile"
    ))]
    #[test]
    fn existing_detection_is_unchanged() {
        let table = [
            ("src/main.rs", Some("rust")),
            ("a.MJS", Some("javascript")),
            ("a.d.ts", Some("typescript")),
            ("App.tsx", Some("tsx")),
            ("x.pyi", Some("python")),
            ("package.json", Some("json")),
            ("Cargo.toml", Some("toml")),
            ("Cargo.lock", Some("toml")),
            (".bashrc", Some("bash")),
            ("PKGBUILD", Some("bash")),
            ("run.zsh", Some("bash")),
            ("README.md", Some("markdown")),
            ("App.vue", Some("html")),
            ("a.csproj", Some("xml")),
            ("a.h", Some("c")),
            ("a.hpp", Some("cpp")),
            ("Dockerfile", Some("dockerfile")),
            ("dev.Dockerfile", Some("dockerfile")),
            ("notes.txt", None),
            ("LICENSE", None),
            (".gitignore", None),
        ];
        for (file, want) in table {
            assert_eq!(detect(Path::new(file)).map(|l| l.name), want, "{file}");
        }
    }

    #[cfg(feature = "lang-bash")]
    #[test]
    fn exact_filename_beats_an_earlier_extension() {
        let lang = || -> Language { tree_sitter_bash::LANGUAGE.into() };
        let langs = [
            make("first", &["conf"], &[], lang(), &["(comment) @comment"], None).unwrap(),
            make("second", &[], &["nginx.conf"], lang(), &["(comment) @comment"], None).unwrap(),
        ];
        assert_eq!(detect_in(&langs, Path::new("/x/nginx.conf")).map(|l| l.name), Some("second"));
        assert_eq!(detect_in(&langs, Path::new("/x/other.conf")).map(|l| l.name), Some("first"));
    }

    #[cfg(feature = "lang-bash")]
    #[test]
    fn path_rules_yield_to_another_languages_extension() {
        let lang = || -> Language { tree_sitter_bash::LANGUAGE.into() };
        let q = &["(comment) @comment"];
        let langs = [
            make("nginx", &[], &[], lang(), q, None).unwrap(),
            make("ini", &["conf"], &[], lang(), q, None).unwrap(),
            make("lua", &["lua"], &[], lang(), q, None).unwrap(),
        ];
        let table = [
            ("/etc/nginx/x.lua", "lua"),
            ("/srv/docker/etc/nginx/x.lua", "lua"),
            ("/etc/nginx/x.conf", "nginx"),
            ("/etc/nginx/default", "nginx"),
            ("/etc/nginx/mime.types", "nginx"),
            ("/etc/nginx/sites-available/example.com", "nginx"),
            ("/etc/nginx/X.CONF", "nginx"),
            ("/home/u/x.conf", "ini"),
        ];
        for (file, want) in table {
            assert_eq!(detect_in(&langs, Path::new(file)).map(|l| l.name), Some(want), "{file}");
        }
    }

    #[cfg(all(feature = "lang-make", feature = "lang-ini"))]
    #[test]
    fn make_and_ini_aliases() {
        for n in ["make", "makefile", "Makefile-mode", "gmake"] {
            assert_eq!(language_for_alias(n).map(|l| l.name), Some("make"), "{n}");
        }
        for n in ["ini", "dosini", "confini", "systemd", "gitconfig", "editorconfig"] {
            assert_eq!(language_for_alias(n).map(|l| l.name), Some("ini"), "{n}");
        }
        assert_eq!(lang("/tmp/notes", "# vim: set ft=dosini:\n"), Some("ini"));
    }

    #[cfg(feature = "lang-cmake")]
    #[test]
    fn cmake_highlighted() {
        let src = "# c\ncmake_minimum_required(VERSION 3.20)\nadd_executable(app main.c)\nif(WIN32)\nendif()\nset(NAME \"s\")\n";
        for file in ["CMakeLists.txt", "/p/sub/CMakeLists.txt", "a.cmake", "A.CMAKE"] {
            assert_eq!(lang(file, ""), Some("cmake"), "{file}");
        }
        assert_eq!(style_of("CMakeLists.txt", src, "# c"), cap("comment"));
        assert_eq!(style_of("CMakeLists.txt", src, "add_executable"), cap("function"));
        assert_eq!(style_of("CMakeLists.txt", src, "VERSION"), cap("constant"));
        assert_eq!(style_of("CMakeLists.txt", src, "app"), cap("none"), "lower-case argument is plain");
        assert_eq!(style_of("CMakeLists.txt", src, "if("), cap("keyword"));
        assert_eq!(style_of("CMakeLists.txt", src, "\"s"), cap("string"));
        assert_eq!(unstyled_captures("cmake"), ["nospell", "spell", "type", "variable"], "captures Darcula leaves unstyled");
    }

    #[cfg(feature = "lang-diff")]
    #[test]
    fn diff_highlighted() {
        let src = "diff --git a/x b/x\nindex abc1234..def5678 100644\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-old\n+new\n";
        for file in ["a.diff", "a.patch", "A.PATCH"] {
            assert_eq!(lang(file, ""), Some("diff"), "{file}");
        }
        assert_eq!(style_of("a.diff", src, "+new"), cap("string"));
        assert_eq!(style_of("a.diff", src, "-old"), cap("keyword"));
        assert_eq!(style_of("a.diff", src, "@@"), cap("attribute"));
        assert_eq!(unstyled_captures("diff"), Vec::<String>::new(), "captures Darcula leaves unstyled");
    }

    #[cfg(feature = "lang-properties")]
    #[test]
    fn properties_highlighted() {
        let src = "# c\napp.name = demo\nport: 8080\n";
        for file in ["a.properties", "A.PROPERTIES"] {
            assert_eq!(lang(file, ""), Some("properties"), "{file}");
        }
        assert_eq!(style_of("a.properties", src, "# c"), cap("comment"));
        assert_eq!(style_of("a.properties", src, "app.name"), cap("property"));
        assert_eq!(style_of("a.properties", src, "demo"), cap("string"));
        assert_eq!(unstyled_captures("properties"), Vec::<String>::new(), "captures Darcula leaves unstyled");
    }

    #[cfg(feature = "lang-requirements")]
    #[test]
    fn requirements_highlighted() {
        let src = "# c\nrequests>=2.31\n";
        for file in ["requirements.txt", "/p/requirements.txt", "requirements-dev.txt", "requirements_test.txt", "a.pip"] {
            assert_eq!(lang(file, ""), Some("requirements"), "{file}");
        }
        for file in ["requirements", "requirements.in", "requirements.txt.bak"] {
            assert_ne!(lang(file, ""), Some("requirements"), "{file}");
        }
        assert_eq!(style_of("requirements.txt", src, "# c"), cap("comment"));
        assert_eq!(style_of("requirements.txt", src, ">="), cap("operator"));
        assert_eq!(style_of("requirements.txt", src, "2.31"), cap("number"));
        assert_eq!(unstyled_captures("requirements"), ["markup.link", "markup.link.url", "variable"], "captures Darcula leaves unstyled");
    }

    #[cfg(feature = "lang-nginx")]
    #[test]
    fn nginx_highlighted() {
        let src = "# c\nworker_processes 4;\nhttp {\n    server {\n        listen 80;\n        root \"/var/www\";\n    }\n}\n";
        for file in ["nginx.conf", "/p/nginx.conf", "a.nginx", "/etc/nginx/sites-enabled/default", "/etc/nginx/mime.types"] {
            assert_eq!(lang(file, ""), Some("nginx"), "{file}");
        }
        assert_eq!(style_of("nginx.conf", src, "# c"), cap("comment"));
        assert_eq!(style_of("nginx.conf", src, "worker_processes"), cap("keyword"));
        assert_eq!(style_of("nginx.conf", src, "listen"), cap("attribute"));
        assert_eq!(style_of("nginx.conf", src, "\"/var"), cap("string"));
        assert_eq!(unstyled_captures("nginx"), ["spell", "variable"], "captures Darcula leaves unstyled");
    }

    #[cfg(feature = "lang-gitcommit")]
    #[test]
    fn gitcommit_highlighted() {
        let src = "feat(ui): add x\n\nBody line.\n\n# Please enter the commit message.\n";
        for file in ["COMMIT_EDITMSG", "/p/.git/COMMIT_EDITMSG", "MERGE_MSG", "TAG_EDITMSG"] {
            assert_eq!(lang(file, ""), Some("gitcommit"), "{file}");
        }
        assert_eq!(style_of("COMMIT_EDITMSG", src, "feat"), cap("keyword"));
        assert_eq!(style_of("COMMIT_EDITMSG", src, "add x"), cap("text.title"));
        assert_eq!(style_of("COMMIT_EDITMSG", src, "# Please"), cap("comment"));
        assert_eq!(
            unstyled_captures("gitcommit"),
            ["markup.heading", "markup.link", "nospell", "spell"],
            "captures Darcula leaves unstyled"
        );
    }

    #[cfg(all(feature = "lang-nginx", feature = "lang-ini"))]
    #[test]
    fn nginx_paths_win_over_the_conf_extension() {
        for file in ["/etc/nginx/conf.d/x.conf", "/etc/nginx/nginx.conf"] {
            assert_eq!(lang(file, ""), Some("nginx"), "{file}");
        }
        for file in ["/home/u/x.conf", "x.conf", "/etc/nginx-old.conf", "/etc/nginx/.editorconfig"] {
            assert_eq!(lang(file, ""), Some("ini"), "{file}");
        }
    }

    #[cfg(all(feature = "lang-nginx", feature = "lang-lua", feature = "lang-json", feature = "lang-bash"))]
    #[test]
    fn nginx_paths_keep_other_languages() {
        let table = [
            ("/etc/nginx/lua/x.lua", "lua"),
            ("/etc/nginx/x.json", "json"),
            ("/srv/docker/etc/nginx/hook.sh", "bash"),
            ("/etc/nginx/sites-available/example.com", "nginx"),
            ("docker/etc/nginx/conf.d/app.conf", "nginx"),
        ];
        for (file, want) in table {
            assert_eq!(lang(file, ""), Some(want), "{file}");
        }
    }

    #[cfg(all(
        feature = "lang-cmake",
        feature = "lang-diff",
        feature = "lang-properties",
        feature = "lang-requirements",
        feature = "lang-nginx",
        feature = "lang-gitcommit"
    ))]
    #[test]
    fn config_format_aliases() {
        let cases: [(&str, &[&str]); 6] = [
            ("cmake", &["cmake", "cmake-mode"]),
            ("diff", &["diff", "diff-mode", "patch", "udiff"]),
            ("properties", &["properties", "jproperties"]),
            ("requirements", &["requirements", "pip-requirements"]),
            ("nginx", &["nginx", "nginx-mode"]),
            ("gitcommit", &["gitcommit", "git-commit", "git-commit-mode"]),
        ];
        for (want, names) in cases {
            for n in names {
                assert_eq!(language_for_alias(n).map(|l| l.name), Some(want), "{n}");
            }
        }
        assert_eq!(lang("/tmp/msg", "x\n# vim: ft=gitcommit\n"), Some("gitcommit"));
    }

    #[cfg(feature = "lang-sql")]
    #[test]
    fn sql_highlighted() {
        let src = "-- c\nSELECT name FROM users WHERE id = 'hello';\n/* b */\n";
        for file in ["a.sql", "/p/db/B.SQL"] {
            assert_eq!(lang(file, ""), Some("sql"), "{file}");
        }
        let def = language_for_name("sql").unwrap();
        assert_eq!((def.line_comment, def.block_comment), (Some("--"), Some(("/*", "*/"))));
        assert_eq!(style_of("a.sql", src, "-- c"), cap("comment"));
        assert_eq!(style_of("a.sql", src, "/* b"), cap("comment"));
        assert_eq!(style_of("a.sql", src, "SELECT"), cap("keyword"));
        assert_eq!(style_of("a.sql", src, "FROM"), cap("keyword"));
        assert_eq!(style_of("a.sql", src, "'hello"), cap("string"));
        assert_eq!(
            unstyled_captures("sql"),
            ["field", "float", "parameter", "spell", "storageclass", "type", "type.qualifier", "variable"],
            "captures Darcula leaves unstyled"
        );
    }

    #[cfg(feature = "lang-ruby")]
    #[test]
    fn ruby_highlighted() {
        let src = "# c\nclass A\n  def run\n    puts \"hello\"\n  end\nend\n";
        for file in ["a.rb", "lib/tasks/a.rake", "a.gemspec", "config.ru", "Gemfile", "Rakefile", "Vagrantfile", "/p/Gemfile", "B.RB"] {
            assert_eq!(lang(file, ""), Some("ruby"), "{file}");
        }
        let def = language_for_name("ruby").unwrap();
        assert_eq!((def.line_comment, def.block_comment), (Some("#"), None));
        assert_eq!(style_of("a.rb", src, "# c"), cap("comment"));
        assert_eq!(style_of("a.rb", src, "class"), cap("keyword"));
        assert_eq!(style_of("a.rb", src, "def"), cap("keyword"));
        assert_eq!(style_of("a.rb", src, "hello"), cap("string"));
        assert_eq!(unstyled_captures("ruby"), ["constructor", "variable"], "captures Darcula leaves unstyled");
    }

    #[cfg(feature = "lang-kotlin")]
    #[test]
    fn kotlin_highlighted() {
        let src = "// c\nfun main() {\n    val s = \"hello\"\n}\n";
        for file in ["a.kt", "build.gradle.kts", "B.KT"] {
            assert_eq!(lang(file, ""), Some("kotlin"), "{file}");
        }
        let def = language_for_name("kotlin").unwrap();
        assert_eq!((def.line_comment, def.block_comment), (Some("//"), Some(("/*", "*/"))));
        assert_eq!(style_of("a.kt", src, "// c"), cap("comment"));
        assert_eq!(style_of("a.kt", src, "fun"), cap("keyword.function"));
        assert_eq!(style_of("a.kt", src, "val"), cap("keyword"));
        assert_eq!(style_of("a.kt", src, "hello"), cap("string"));
        assert_eq!(
            unstyled_captures("kotlin"),
            ["character", "constructor", "exception", "float", "parameter", "type", "variable"],
            "captures Darcula leaves unstyled"
        );
    }

    #[cfg(feature = "lang-swift")]
    #[test]
    fn swift_highlighted() {
        let src = "// c\nfunc greet() -> String {\n    let s = \"hello\"\n    return s\n}\n";
        for file in ["a.swift", "/p/Sources/App/B.SWIFT"] {
            assert_eq!(lang(file, ""), Some("swift"), "{file}");
        }
        let def = language_for_name("swift").unwrap();
        assert_eq!((def.line_comment, def.block_comment), (Some("//"), Some(("/*", "*/"))));
        assert_eq!(style_of("a.swift", src, "// c"), cap("comment"));
        assert_eq!(style_of("a.swift", src, "func"), cap("keyword.function"));
        assert_eq!(style_of("a.swift", src, "let"), cap("keyword"));
        assert_eq!(style_of("a.swift", src, "hello"), cap("string"));
        assert_eq!(
            unstyled_captures("swift"),
            ["character.special", "constructor", "spell", "type", "variable", "variable.member"],
            "captures Darcula leaves unstyled"
        );
    }

    #[cfg(feature = "lang-zig")]
    #[test]
    fn zig_highlighted() {
        let src = "// c\nconst msg = \"hello\";\nfn main() void {}\n";
        for file in ["a.zig", "build.zig", "build.zig.zon", "B.ZIG"] {
            assert_eq!(lang(file, ""), Some("zig"), "{file}");
        }
        let def = language_for_name("zig").unwrap();
        assert_eq!((def.line_comment, def.block_comment), (Some("//"), None));
        assert_eq!(style_of("a.zig", src, "// c"), cap("comment"));
        assert_eq!(style_of("a.zig", src, "const"), cap("keyword"));
        assert_eq!(style_of("a.zig", src, "fn"), cap("keyword.function"));
        assert_eq!(style_of("a.zig", src, "hello"), cap("string"));
        assert_eq!(
            unstyled_captures("zig"),
            ["character", "spell", "type", "variable", "variable.member"],
            "captures Darcula leaves unstyled"
        );
    }

    #[cfg(all(feature = "lang-sql", feature = "lang-ruby", feature = "lang-kotlin", feature = "lang-swift", feature = "lang-zig"))]
    #[test]
    fn programming_language_aliases() {
        let cases: [(&str, &[&str]); 5] = [
            ("sql", &["sql", "sql-mode"]),
            ("ruby", &["ruby", "ruby-mode", "rb"]),
            ("kotlin", &["kotlin", "kotlin-mode", "kt"]),
            ("swift", &["swift", "swift-mode"]),
            ("zig", &["zig", "zig-mode"]),
        ];
        for (want, names) in cases {
            for n in names {
                assert_eq!(language_for_alias(n).map(|l| l.name), Some(want), "{n}");
            }
        }
        assert_eq!(lang("/tmp/notes", "x\n# vim: ft=ruby\n"), Some("ruby"));
        assert_eq!(lang("/tmp/notes", "// -*- mode: kotlin -*-\n"), Some("kotlin"));
    }

    #[cfg(feature = "lang-hcl")]
    #[test]
    fn hcl_highlighted() {
        let src = "# c\nresource \"aws_instance\" \"web\" {\n  ami = upper(\"x\")\n  on = true\n}\n";
        for file in ["main.tf", "/p/x.tfvars", "a.hcl", ".terraform.lock.hcl", "A.TF"] {
            assert_eq!(lang(file, ""), Some("hcl"), "{file}");
        }
        let def = language_for_name("hcl").unwrap();
        assert_eq!((def.line_comment, def.block_comment), (Some("#"), Some(("/*", "*/"))));
        assert_eq!(style_of("a.tf", src, "# c"), cap("comment"));
        assert_eq!(style_of("a.tf", src, "resource"), cap("keyword"));
        assert_eq!(style_of("a.tf", src, "ami"), cap("property"));
        assert_eq!(style_of("a.tf", src, "upper"), cap("function"));
        assert_eq!(style_of("a.tf", src, "true"), cap("boolean"));
        assert_eq!(style_of("a.tf", src, "\"aws"), cap("string"));
        assert_eq!(unstyled_captures("hcl"), ["spell", "type", "variable", "variable.member"], "captures Darcula leaves unstyled");
    }

    #[cfg(feature = "lang-nix")]
    #[test]
    fn nix_highlighted() {
        let src = "# c\nlet\n  a = \"s\";\nin { b = 1; }\n";
        for file in ["default.nix", "/p/flake.nix", "A.NIX"] {
            assert_eq!(lang(file, ""), Some("nix"), "{file}");
        }
        let def = language_for_name("nix").unwrap();
        assert_eq!((def.line_comment, def.block_comment), (Some("#"), Some(("/*", "*/"))));
        assert_eq!(style_of("a.nix", src, "# c"), cap("comment"));
        assert_eq!(style_of("a.nix", src, "let"), cap("keyword"));
        assert_eq!(style_of("a.nix", src, "\"s"), cap("string"));
        assert_eq!(style_of("a.nix", src, "1"), cap("number"));
        assert_eq!(unstyled_captures("nix"), ["variable"], "captures Darcula leaves unstyled");
    }

    #[cfg(feature = "lang-proto")]
    #[test]
    fn proto_highlighted() {
        let src = "syntax = \"proto3\";\n// c\npackage a.b;\nmessage M {\n  int32 id = 1;\n}\nservice S {\n  rpc Get(M) returns (M);\n}\n";
        for file in ["api.proto", "A.PROTO"] {
            assert_eq!(lang(file, ""), Some("proto"), "{file}");
        }
        let def = language_for_name("proto").unwrap();
        assert_eq!((def.line_comment, def.block_comment), (Some("//"), Some(("/*", "*/"))));
        assert_eq!(style_of("a.proto", src, "// c"), cap("comment"));
        assert_eq!(style_of("a.proto", src, "syntax"), cap("keyword.directive"));
        assert_eq!(style_of("a.proto", src, "message"), cap("keyword.type"));
        assert_eq!(style_of("a.proto", src, "int32"), cap("type.builtin"));
        assert_eq!(style_of("a.proto", src, "id"), cap("property"));
        assert_eq!(style_of("a.proto", src, "rpc"), cap("keyword.function"));
        assert_eq!(unstyled_captures("proto"), ["spell", "type", "variable", "variable.member"], "captures Darcula leaves unstyled");
    }

    #[cfg(feature = "lang-graphql")]
    #[test]
    fn graphql_highlighted() {
        let src = "# c\nquery Q($id: ID!) {\n  user(id: $id) { name }\n}\ntype User @key {\n  name: String\n}\n";
        for file in ["schema.graphql", "x.graphqls", "q.gql", "A.GQL"] {
            assert_eq!(lang(file, ""), Some("graphql"), "{file}");
        }
        let def = language_for_name("graphql").unwrap();
        assert_eq!((def.line_comment, def.block_comment), (Some("#"), None));
        assert_eq!(style_of("a.graphql", src, "# c"), cap("comment"));
        assert_eq!(style_of("a.graphql", src, "query"), cap("keyword"));
        assert_eq!(style_of("a.graphql", src, "type"), cap("keyword.type"));
        assert_eq!(style_of("a.graphql", src, "name }"), cap("property"));
        assert_eq!(style_of("a.graphql", src, "@key"), cap("attribute"));
        assert_eq!(unstyled_captures("graphql"), ["spell", "type", "variable"], "captures Darcula leaves unstyled");
    }

    #[cfg(all(feature = "lang-hcl", feature = "lang-nix", feature = "lang-proto", feature = "lang-graphql"))]
    #[test]
    fn language_aliases_hcl_nix_proto_graphql() {
        let cases: [(&str, &[&str]); 4] = [
            ("hcl", &["hcl", "terraform", "tf", "terraform-mode", "hcl-mode"]),
            ("nix", &["nix", "nix-mode"]),
            ("proto", &["proto", "protobuf", "protobuf-mode"]),
            ("graphql", &["graphql", "gql", "graphql-mode"]),
        ];
        for (want, names) in cases {
            for n in names {
                assert_eq!(language_for_alias(n).map(|l| l.name), Some(want), "{n}");
            }
        }
        assert_eq!(lang("/tmp/x", "# vim: ft=terraform\n"), Some("hcl"));
    }

    #[cfg(feature = "lang-ruby")]
    #[test]
    fn ruby_shebang() {
        assert_eq!(lang("/tmp/run", "#!/usr/bin/env ruby\nputs 1\n"), Some("ruby"));
        assert_eq!(lang("/tmp/run", "#!/usr/bin/ruby3.2 -w\n"), Some("ruby"));
        assert_eq!(lang("/tmp/run", "#!/usr/bin/env -S RUBYOPT=-W0 ruby\n"), Some("ruby"));
    }

    #[test]
    fn vendored_queries_name_their_source() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/queries");
        let mut seen = Vec::new();
        for entry in std::fs::read_dir(&root).unwrap() {
            let dir = entry.unwrap().path();
            let name = dir.file_name().unwrap().to_string_lossy().into_owned();
            // jetl's own query files need no source line or licence.
            const OWN: &[&str] = &["imports.scm"];
            let names: Vec<String> =
                std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
            if !names.is_empty() && names.iter().all(|n| OWN.contains(&n.as_str())) {
                continue;
            }
            // Kotlin vendors only a tags query.
            let file = if dir.join("highlights.scm").exists() { "highlights.scm" } else { "tags.scm" };
            let scm = std::fs::read_to_string(dir.join(file)).unwrap_or_else(|e| panic!("{name}: {e}"));
            let first = scm.lines().next().unwrap_or("");
            assert!(first.starts_with("; From https://") && first.ends_with("; see LICENSE."), "{name}: {first:?}");
            let licence = std::fs::read_to_string(dir.join("LICENSE")).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert!(!licence.trim().is_empty(), "{name}: empty LICENSE");
            seen.push(name);
        }
        for want in ["nginx", "hcl", "proto", "graphql"] {
            assert!(seen.iter().any(|n| n == want), "{want} missing: {seen:?}");
        }
    }

    #[cfg_attr(not(feature = "lang-rust"), allow(dead_code))]
    fn lang(path: &str, text: &str) -> Option<&'static str> {
        detect_text(Path::new(path), text).map(|l| l.name)
    }

    #[cfg(all(
        feature = "lang-python",
        feature = "lang-bash",
        feature = "lang-js",
        feature = "lang-ts",
        feature = "lang-lua",
        feature = "lang-php"
    ))]
    #[test]
    fn shebang_names_the_interpreter() {
        assert_eq!(lang("/tmp/run", "#!/usr/bin/env python3\nprint(1)\n"), Some("python"));
        assert_eq!(lang("/tmp/run", "#!/usr/bin/python3.12 -u\n"), Some("python"));
        assert_eq!(lang("/tmp/run", "#!/bin/bash -e\nset -u\n"), Some("bash"));
        assert_eq!(lang("/tmp/run", "#! /bin/sh\n"), Some("bash"));
        assert_eq!(lang("/tmp/run", "#!/usr/bin/env zsh"), Some("bash"));
        assert_eq!(lang("/tmp/run", "#!/usr/bin/env -S deno run --allow-net\n"), Some("javascript"));
        assert_eq!(lang("/tmp/run", "#!/usr/bin/env -S NODE_ENV=prod node\n"), Some("javascript"));
        assert_eq!(lang("/tmp/run", "#!/usr/bin/env bun\n"), Some("javascript"));
        assert_eq!(lang("/tmp/run", "#!/usr/bin/env ts-node\n"), Some("typescript"));
        assert_eq!(lang("/tmp/run", "#!/usr/bin/env lua5.4\n"), Some("lua"));
        assert_eq!(lang("/tmp/run", "#!/usr/bin/php\n<?php\n"), Some("php"));
        assert_eq!(lang("/tmp/run", "#!/usr/bin/env perl\n"), None);
        assert_eq!(lang("/tmp/run", "#!/usr/bin/env\n"), None);
        assert_eq!(lang("/tmp/run", "\n#!/bin/bash\n"), None, "only on the first line");
    }

    #[cfg(all(feature = "lang-yaml", feature = "lang-python", feature = "lang-bash", feature = "lang-cpp", feature = "lang-csharp"))]
    #[test]
    fn vim_modeline_in_first_or_last_lines() {
        assert_eq!(lang("/tmp/notes", "# vim: set ft=yaml:\na: 1\n"), Some("yaml"));
        assert_eq!(lang("/tmp/notes", "a = 1\n\n\n\n\n\n\n# vim: ft=python\n"), Some("python"));
        assert_eq!(lang("/tmp/notes", "x\n# vi: ts=4 filetype=sh\n"), Some("bash"));
        assert_eq!(lang("/tmp/notes", "// ex:syntax=cpp:\n"), Some("cpp"));
        assert_eq!(lang("/tmp/notes", "/* vim: set sw=4 ft=cs: */\n"), Some("csharp"));
        assert_eq!(lang("/tmp/notes", "regex: ft=python\nindex:ft=sh\n"), None, "vi: and ex: need a blank before them");
        assert_eq!(lang("/tmp/notes", "# vim: ts=4\n"), None);
        let middle = format!("{}# vim: ft=yaml\n{}", "x\n".repeat(5), "y\n".repeat(5));
        assert_eq!(lang("/tmp/notes", &middle), None, "only the first and last 5 lines");
    }

    #[cfg(all(feature = "lang-python", feature = "lang-cpp", feature = "lang-bash"))]
    #[test]
    fn emacs_modeline() {
        assert_eq!(lang("/tmp/notes", "# -*- mode: python; coding: utf-8 -*-\n"), Some("python"));
        assert_eq!(lang("/tmp/notes", "# -*- Python -*-\n"), Some("python"));
        assert_eq!(lang("/tmp/notes", "// -*- c++ -*-\n"), Some("cpp"));
        assert_eq!(lang("/tmp/notes", "#!/usr/bin/foo\n# -*- mode: shell-script -*-\n"), Some("bash"));
        assert_eq!(lang("/tmp/notes", "# -*- coding: utf-8 -*-\n"), None);
    }

    #[cfg(feature = "lang-rust")]
    #[test]
    fn known_extension_beats_shebang_and_modeline() {
        assert_eq!(lang("/tmp/main.rs", "#!/usr/bin/env python3\n"), Some("rust"));
        assert_eq!(lang("/tmp/main.rs", "// vim: ft=python\n"), Some("rust"));
        assert_eq!(lang("/tmp/notes.txt", "plain\n"), None);
    }

    /// Style at byte `at` of `src`, highlighted as `file`.
    #[cfg(all(feature = "lang-md", feature = "lang-rust"))]
    #[test]
    fn bracket_depths_cover_injections() {
        let src = "# T\n\n```rust\nfn f() { g(1) }\n```\n";
        let (mut syn, rope) = md_syntax(src);
        let want: Vec<(usize, usize)> = [("(", 0, 0), (")", 0, 0), ("{", 0, 0), ("(", 1, 1), (")", 1, 1), ("}", 0, 0)]
            .iter()
            .map(|&(c, n, d)| (rope.byte_to_char(src.match_indices(c).nth(n).unwrap().0), d))
            .collect();
        assert_eq!(syn.bracket_depths(&rope, 0, rope.len_lines()), want);
        assert_eq!(syn.bracket_depths(&rope, 0, rope.len_lines()), want, "cached");
        syn.invalidate();
        assert_eq!(syn.bracket_depths(&rope, 0, rope.len_lines()), want, "recomputed");
    }

    #[cfg(all(feature = "lang-md", feature = "lang-rust"))]
    fn style_at(file: &str, src: &str, at: usize) -> Option<Style> {
        let theme = Theme::default();
        let mut syn = Syntax::for_path(Path::new(file), &theme).unwrap_or_else(|| panic!("grammar for {file}"));
        let rope = Rope::from_str(src);
        let h = syn.highlights(&rope, 0, rope.len_lines());
        h.style_at(rope.byte_to_char(at))
    }

    /// A Markdown `Syntax` for `src`, highlighted once.
    #[cfg(feature = "lang-md")]
    fn md_syntax(src: &str) -> (Syntax, Rope) {
        let mut syn = Syntax::for_path(Path::new("a.md"), &Theme::default()).expect("markdown grammar");
        let rope = Rope::from_str(src);
        syn.highlights(&rope, 0, rope.len_lines());
        (syn, rope)
    }

    /// Insert `text` at byte `at` of `rope` and tell `syn`.
    #[cfg(any(feature = "lang-md", feature = "lang-rust"))]
    fn insert_at(syn: &mut Syntax, rope: &mut Rope, at: usize, text: &str) {
        let c = rope.byte_to_char(at);
        rope.insert(c, text);
        syn.note_change(rope, c, 0, text.chars().count(), "", text);
    }

    #[cfg(all(feature = "lang-md", feature = "lang-rust"))]
    #[test]
    fn markdown_fence_is_highlighted_as_its_language() {
        let src = "# T\n\n```rust\nfn main() { let s = \"hi\"; }\n```\n\nprose fn here\n";
        assert_eq!(style_of("a.md", src, "fn main"), cap("keyword"));
        assert_eq!(style_of("a.md", src, "let"), cap("keyword"));
        assert_eq!(style_of("a.md", src, "\"hi"), cap("string"));
        assert_ne!(style_at("a.md", src, src.rfind("fn").unwrap()), cap("keyword"), "prose is not code");
    }

    #[cfg(feature = "lang-md")]
    #[test]
    fn unknown_fence_language_keeps_host_highlighting() {
        let src = "```nosuchlang\nfn x\n```\n";
        assert_eq!(style_of("a.md", src, "fn x"), cap("none"));
        let mut syn = Syntax::for_path(Path::new("a.md"), &Theme::default()).unwrap();
        let rope = Rope::from_str(src);
        syn.highlights(&rope, 0, rope.len_lines());
        assert!(syn.injection_langs().is_empty());
    }

    #[cfg(all(feature = "lang-html", feature = "lang-js", feature = "lang-css"))]
    #[test]
    fn html_script_style_and_vue_lang() {
        let src = "<script>let x = 1;</script>\n<style>a { color: red; }</style>\n";
        assert_eq!(style_of("a.html", src, "let"), cap("keyword"));
        assert_eq!(style_of("a.html", src, "color"), cap("property"));
        #[cfg(feature = "lang-ts")]
        {
            let vue = "<script lang=\"ts\">let n: number = 1;</script>\n";
            assert_eq!(style_of("a.vue", vue, "number"), cap("type.builtin"));
            let mut syn = Syntax::for_path(Path::new("a.vue"), &Theme::default()).unwrap();
            let rope = Rope::from_str(vue);
            syn.highlights(&rope, 0, rope.len_lines());
            assert_eq!(syn.injection_langs(), ["typescript"]);
        }
    }

    #[cfg(all(feature = "lang-md", feature = "lang-rust"))]
    #[test]
    fn editing_one_fence_reparses_only_that_fence() {
        let src = "```rust\nfn a() {}\n```\n\nprose\n\n```rust\nfn b() {}\n```\n";
        let (mut syn, mut rope) = md_syntax(src);
        let rows = rope.len_lines();
        assert_eq!(syn.inner_parses(), 2);
        let kw = cap("keyword");
        let at = src.find("{}").unwrap() + 1;
        insert_at(&mut syn, &mut rope, at, "let y = 2; ");
        let h = syn.highlights(&rope, 0, rows);
        assert_eq!(syn.inner_parses(), 3, "only the edited fence parses again");
        assert_eq!(h.style_at(rope.byte_to_char(at)), kw, "inserted let");
        let b_at = rope.to_string().find("fn b").unwrap();
        assert_eq!(h.style_at(rope.byte_to_char(b_at)), kw);
        let prose = rope.to_string().find("prose").unwrap();
        insert_at(&mut syn, &mut rope, prose, "more ");
        let h = syn.highlights(&rope, 0, rows);
        assert_eq!(syn.inner_parses(), 3, "prose edit parses no fence");
        let text = rope.to_string();
        assert_eq!(h.style_at(rope.byte_to_char(text.find("let y").unwrap())), kw);
        assert_eq!(h.style_at(rope.byte_to_char(text.find("fn b").unwrap())), kw, "shifted fence keeps its styles");
        assert_ne!(h.style_at(rope.byte_to_char(text.find("more").unwrap())), kw);
    }

    #[cfg(all(feature = "lang-md", feature = "lang-rust", feature = "lang-python"))]
    #[test]
    fn changing_the_fence_language_replaces_the_injection() {
        let src = "```rust\ndef f(): pass\n```\n";
        let (mut syn, mut rope) = md_syntax(src);
        assert_eq!(syn.injection_langs(), ["rust"]);
        let h = syn.highlights(&rope, 0, rope.len_lines());
        assert_ne!(h.style_at(rope.byte_to_char(src.find("def").unwrap())), cap("keyword"));
        let c = rope.byte_to_char(3);
        rope.remove(c..c + 4);
        syn.note_change(&rope, c, 4, 0, "rust", "");
        rope.insert(c, "python");
        syn.note_change(&rope, c, 0, 6, "", "python");
        let h = syn.highlights(&rope, 0, rope.len_lines());
        assert_eq!(syn.injection_langs(), ["python"]);
        assert_eq!(h.style_at(rope.byte_to_char(rope.to_string().find("def").unwrap())), cap("keyword"));
    }

    #[cfg(all(feature = "lang-md", feature = "lang-rust"))]
    #[test]
    fn deleting_a_fence_drops_its_injection() {
        let src = "```rust\nfn a() {}\n```\n";
        let (mut syn, mut rope) = md_syntax(src);
        assert_eq!(syn.injection_langs(), ["rust"]);
        let n = rope.len_chars();
        rope.remove(0..n);
        syn.note_change(&rope, 0, n, 0, src, "");
        let h = syn.highlights(&rope, 0, 1);
        assert!(syn.injection_langs().is_empty());
        assert!(h.spans.is_empty(), "{:?}", h.spans);
    }

    #[test]
    fn map_byte_follows_an_edit() {
        // Replace bytes 4..6 by 3 bytes.
        assert_eq!(map_byte(2, 4, 6, 7), 2, "before");
        assert_eq!(map_byte(5, 4, 6, 7), 7, "inside");
        assert_eq!(map_byte(9, 4, 6, 7), 10, "after");
        // Insertion at 4: start == old_end.
        assert_eq!(map_byte(4, 4, 4, 7), 4);
        assert_eq!(map_byte(5, 4, 4, 7), 8);
    }

    #[cfg(all(feature = "lang-md", feature = "lang-toml", feature = "lang-yaml"))]
    #[test]
    fn front_matter_delimiters_stay_out_of_the_inner_parser() {
        let toml = "+++\ntitle = \"x\"\n+++\n\n# H\n";
        let (syn, _) = md_syntax(toml);
        assert_eq!(syn.injection_langs(), ["toml"]);
        let inner = syn.trees().nth(1).unwrap();
        assert!(!inner.root_node().has_error(), "{}", inner.root_node().to_sexp());
        assert_eq!(style_of("a.md", toml, "title"), cap("property"));
        let yaml = "---\ntitle: x\n---\n\n# H\n";
        let (syn, _) = md_syntax(yaml);
        assert_eq!(syn.injection_langs(), ["yaml"]);
        assert!(!syn.trees().nth(1).unwrap().root_node().has_error());
        assert_eq!(style_of("a.md", yaml, "title"), cap("property"));
    }

    #[cfg(feature = "lang-md")]
    #[test]
    fn a_fence_in_front_matter_makes_it_markdown() {
        let src = "---\nintro\n\n```rust\nfn main() {}\n```\n\n---\n\n# H\n";
        let (syn, _) = md_syntax(src);
        let sexp = syn.tree().unwrap().root_node().to_sexp();
        assert!(sexp.contains("fenced_code_block") && sexp.contains("thematic_break"), "{sexp}");
        assert!(!sexp.contains("minus_metadata"), "{sexp}");
        assert!(cap("punctuation.delimiter").is_some());
        assert_eq!(style_of("a.md", src, "```rust"), cap("punctuation.delimiter"));
        assert_eq!(style_of("a.md", src, "# H"), cap("punctuation.special"));
        #[cfg(feature = "lang-rust")]
        {
            assert_eq!(syn.injection_langs(), ["rust"]);
            assert_eq!(style_of("a.md", src, "fn main"), cap("keyword"));
        }
        let toml = "+++\ntitle = \"x\"\n~~~\ny\n~~~\n+++\n";
        let (syn, _) = md_syntax(toml);
        let sexp = syn.tree().unwrap().root_node().to_sexp();
        assert!(!sexp.contains("plus_metadata") && sexp.contains("fenced_code_block"), "{sexp}");
    }

    #[cfg(all(feature = "lang-md", feature = "lang-yaml"))]
    #[test]
    fn front_matter_with_an_indented_fence_stays_front_matter() {
        let src = "---\nd: |\n  ```rust\n  x\n  ```\n---\n\n# H\n";
        let (syn, _) = md_syntax(src);
        assert_eq!(syn.tree().unwrap().root_node().named_child(0).unwrap().kind(), "minus_metadata");
        assert_eq!(syn.injection_langs(), ["yaml"]);
    }

    #[cfg(feature = "lang-md")]
    #[test]
    fn typing_a_fence_into_front_matter_reparses_it() {
        let src = "---\ntitle: x\n---\n\n# H\n";
        let (mut syn, mut rope) = md_syntax(src);
        let first = |syn: &Syntax| syn.tree().unwrap().root_node().named_child(0).unwrap().kind().to_string();
        assert_eq!(first(&syn), "minus_metadata");
        let at = src.find("---\n\n").unwrap();
        insert_at(&mut syn, &mut rope, at, "```\n");
        syn.highlights(&rope, 0, rope.len_lines());
        assert_eq!(first(&syn), "section");
        assert!(syn.tree().unwrap().root_node().to_sexp().contains("fenced_code_block"));
        let c = rope.byte_to_char(at);
        rope.remove(c..c + 4);
        syn.note_change(&rope, c, 4, 0, "```\n", "");
        syn.highlights(&rope, 0, rope.len_lines());
        assert_eq!(first(&syn), "minus_metadata");
        #[cfg(feature = "lang-yaml")]
        assert_eq!(syn.injection_langs(), ["yaml"]);
    }

    #[cfg(feature = "lang-md")]
    #[test]
    fn a_toml_multiline_string_may_hold_a_fence() {
        let src = "+++\ndesc = '''\n```\nx\n```\n'''\n+++\n\n# H\n";
        let (syn, _) = md_syntax(src);
        assert_eq!(syn.tree().unwrap().root_node().named_child(0).unwrap().kind(), "plus_metadata");
    }

    #[cfg(feature = "lang-md")]
    #[test]
    fn a_fence_after_a_closed_toml_string_still_rejects() {
        let src = "+++\nd = '''\n```\n'''\n```\n+++\n\n# H\n";
        let (syn, _) = md_syntax(src);
        let sexp = syn.tree().unwrap().root_node().to_sexp();
        assert!(!sexp.contains("plus_metadata") && sexp.contains("fenced_code_block"), "{sexp}");
    }

    #[cfg(feature = "lang-md")]
    #[test]
    fn a_lone_cr_line_break_ends_a_line_for_the_fence_check() {
        let src = "---\rintro\r```\rx\r```\r---\r\r# H\r";
        let (syn, _) = md_syntax(src);
        let sexp = syn.tree().unwrap().root_node().to_sexp();
        assert!(!sexp.contains("minus_metadata") && sexp.contains("fenced_code_block"), "{sexp}");
    }

    #[cfg(feature = "lang-md")]
    #[test]
    fn the_closing_rule_toggles_a_rejected_block() {
        let src = "---\nintro\n```\nx\n```\n---\n\n# H\n";
        let (mut syn, mut rope) = md_syntax(src);
        let sexp = |syn: &Syntax| syn.tree().unwrap().root_node().to_sexp();
        let state = |syn: &Syntax| (sexp(syn).starts_with("(document (section (thematic_break)"), sexp(syn).contains("metadata"));
        assert_eq!(state(&syn), (false, false), "{}", sexp(&syn));
        let at = src.rfind("---\n").unwrap();
        let c = rope.byte_to_char(at);
        rope.remove(c..c + 4);
        syn.note_change(&rope, c, 4, 0, "---\n", "");
        syn.highlights(&rope, 0, rope.len_lines());
        assert_eq!(state(&syn), (true, false), "{}", sexp(&syn));
        insert_at(&mut syn, &mut rope, at, "---\n");
        syn.highlights(&rope, 0, rope.len_lines());
        assert_eq!(state(&syn), (false, false), "{}", sexp(&syn));
    }

    #[test]
    fn nested_injection_candidates_stay_disjoint() {
        let mut found = vec![(0..10, 0, 'a'), (0..10, 1, 'b'), (2..5, 0, 'c'), (10..12, 0, 'd'), (11..20, 0, 'e'), (20..30, 0, 'f')];
        keep_disjoint(&mut found);
        assert_eq!(found.iter().map(|f| f.2).collect::<String>(), "adf");
    }

    #[cfg(feature = "lang-rust")]
    fn big_rust(n: usize) -> String {
        (0..n).map(|k| format!("fn f{k}() {{ let x = {k}; }}\n")).collect()
    }

    #[cfg(any(feature = "lang-rust", feature = "lang-md"))]
    fn sexp(syn: &Syntax) -> String {
        syn.tree().unwrap().root_node().to_sexp()
    }

    /// `sexp` of a fresh syntax for `file` after one full `reparse` of `src`.
    #[cfg(any(feature = "lang-rust", feature = "lang-md"))]
    fn baseline(file: &str, src: &str) -> String {
        let mut syn = Syntax::for_path(Path::new(file), &Theme::default()).unwrap();
        syn.reparse(&Rope::from_str(src));
        sexp(&syn)
    }

    /// Zero-budget `reparse_within` calls until one completes.
    #[cfg(any(feature = "lang-rust", feature = "lang-md"))]
    fn finish_zero_budget(syn: &mut Syntax, rope: &Rope) {
        let mut calls = 0;
        while !syn.reparse_within(rope, Instant::now()) {
            calls += 1;
            assert!(calls < 100_000, "zero-budget parse never completes");
        }
        assert!(!syn.parse_pending());
    }

    // Catches: reparse_within resetting the parser on every entry (never completes).
    #[cfg(feature = "lang-rust")]
    #[test]
    fn zero_budget_parse_completes_over_calls() {
        let src = big_rust(2000);
        let rope = Rope::from_str(&src);
        let mut syn = Syntax::for_path(Path::new("a.rs"), &Theme::default()).unwrap();
        assert!(!syn.reparse_within(&rope, Instant::now()), "precondition: one call cuts the parse");
        assert!(syn.parse_pending());
        finish_zero_budget(&mut syn, &rope);
        assert_eq!(sexp(&syn), baseline("a.rs", &src));
    }

    // Catches: note_change not resetting a pending parse (the resume keeps the old prefix).
    #[cfg(feature = "lang-rust")]
    #[test]
    fn edit_while_pending_resets_the_parse() {
        let mut rope = Rope::from_str(&big_rust(2000));
        let mut syn = Syntax::for_path(Path::new("a.rs"), &Theme::default()).unwrap();
        assert!(!syn.reparse_within(&rope, Instant::now()));
        assert!(syn.parse_pending());
        rope.insert(0, "/*");
        syn.note_change(&rope, 0, 0, 2, "", "/*");
        assert!(!syn.parse_pending());
        finish_zero_budget(&mut syn, &rope);
        assert_eq!(sexp(&syn), baseline("a.rs", &rope.to_string()));
    }

    // Catches: reparse resuming a pending parse; reparse_within lacking the length guard.
    #[cfg(feature = "lang-rust")]
    #[test]
    fn full_reparse_and_other_rope_reset_a_pending_parse() {
        let a = Rope::from_str(&big_rust(2000));
        let b_src = format!("/* B */ {}", big_rust(1999));
        let b = Rope::from_str(&b_src);
        let want = baseline("a.rs", &b_src);

        let mut syn = Syntax::for_path(Path::new("a.rs"), &Theme::default()).unwrap();
        assert!(!syn.reparse_within(&a, Instant::now()));
        syn.reparse(&b);
        assert!(!syn.parse_pending());
        assert_eq!(sexp(&syn), want);

        let mut syn = Syntax::for_path(Path::new("a.rs"), &Theme::default()).unwrap();
        assert!(!syn.reparse_within(&a, Instant::now()));
        assert!(syn.reparse_within(&b, Instant::now() + std::time::Duration::from_secs(60)));
        assert_eq!(sexp(&syn), want);
    }

    // Catches: injections (or dirty = false) running on a cut-short parse.
    #[cfg(all(feature = "lang-md", feature = "lang-rust"))]
    #[test]
    fn injections_wait_for_the_host_parse() {
        let (mut syn, mut rope) = md_syntax("# T\n\n```rust\nfn a() {}\n```\n");
        assert_eq!(syn.inner_parses(), 1);
        let at = rope.line_to_byte(3);
        let text: String = (0..400).map(|k| format!("fn b{k}() {{}}\n")).collect();
        insert_at(&mut syn, &mut rope, at, &text);
        assert!(!syn.reparse_within(&rope, Instant::now()), "precondition: one call cuts the parse");
        assert_eq!(syn.inner_parses(), 1);
        finish_zero_budget(&mut syn, &rope);
        assert_eq!(syn.inner_parses(), 2);
        assert_eq!(syn.injection_langs(), ["rust"]);
        let got = syn.highlights(&rope, 0, rope.len_lines()).spans;
        let (mut one_shot, rope2) = md_syntax(&rope.to_string());
        assert_eq!(got, one_shot.highlights(&rope2, 0, rope2.len_lines()).spans);
    }

    // Catches: reparse_within setting the tree directly, skipping the front-matter pass.
    #[cfg(feature = "lang-md")]
    #[test]
    fn budgeted_parse_keeps_the_front_matter_pass() {
        let src = format!("---\nintro\n```\nx\n```\n---\n\n# H\n{}", (0..1000).map(|k| format!("para {k}\n\n")).collect::<String>());
        let rope = Rope::from_str(&src);
        let mut syn = Syntax::for_path(Path::new("a.md"), &Theme::default()).unwrap();
        assert!(!syn.reparse_within(&rope, Instant::now()), "precondition: one call cuts the parse");
        finish_zero_budget(&mut syn, &rope);
        assert_eq!(sexp(&syn), baseline("a.md", &src));
        // The rejected block is not front matter (the plan's `starts_with` check has the opposite polarity).
        assert!(!sexp(&syn).contains("metadata"), "{}", sexp(&syn));
    }

    // Catches: a reader that parses while pending (step: bracket_depths); finish_host not invalidating the caches.
    #[cfg(feature = "lang-rust")]
    #[test]
    fn readers_use_the_old_tree_while_pending() {
        let mut rope = Rope::from_str(&big_rust(2000));
        let mut syn = Syntax::for_path(Path::new("a.rs"), &Theme::default()).unwrap();
        syn.reparse(&rope);
        let old = syn.bracket_depths(&rope, 0, 20);
        insert_at(&mut syn, &mut rope, 0, "{");
        assert!(!syn.reparse_within(&rope, Instant::now()), "precondition: one call cuts the parse");
        syn.highlights(&rope, 0, 20);
        assert!(syn.parse_pending());
        syn.bracket_depths(&rope, 0, 20);
        assert!(syn.parse_pending());
        syn.set_frame_budget(Duration::ZERO);
        let mut calls = 0;
        while syn.parse_pending() {
            syn.frame_parse(&rope);
            calls += 1;
            assert!(calls < 100_000, "frame_parse never completes");
        }
        let mut fresh = Syntax::for_path(Path::new("a.rs"), &Theme::default()).unwrap();
        fresh.reparse(&rope);
        assert_ne!(fresh.bracket_depths(&rope, 0, 20), old, "precondition: the edit changes the bracket depths");
        assert_eq!(syn.highlights(&rope, 0, 20).spans, fresh.highlights(&rope, 0, 20).spans);
        assert_eq!(syn.bracket_depths(&rope, 0, 20), fresh.bracket_depths(&rope, 0, 20));
    }

    // Catches: frame_parse cutting the first parse short.
    #[cfg(feature = "lang-rust")]
    #[test]
    fn frame_parse_runs_the_first_parse_to_the_end() {
        let src = big_rust(2000);
        let rope = Rope::from_str(&src);
        let mut syn = Syntax::for_path(Path::new("a.rs"), &Theme::default()).unwrap();
        syn.set_frame_budget(Duration::ZERO);
        syn.frame_parse(&rope);
        assert!(!syn.parse_pending());
        assert!(syn.tree().is_some());
        assert_eq!(sexp(&syn), baseline("a.rs", &src));
    }
}
