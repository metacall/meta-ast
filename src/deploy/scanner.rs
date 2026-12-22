//! MetaCall call-site scanner.
//!
//! Emits one `CallSite` per MetaCall load or client call detected by tree-sitter queries.

use crate::deploy::bindings::{Decl, FileBindings};
use crate::graph::edge::CONFIDENCE_COMPUTED;
use crate::model::LangId;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use crate::language::common::query_from;
use tree_sitter::{Node, Query, QueryCursor, StreamingIterator, Tree};

use serde::{Deserialize, Serialize};

/// Variant of a MetaCall call site: a load API or a client invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum CallSiteVariant {
    LoadFromFile,
    LoadFromMemory,
    LoadFromPackage,
    LoadFromConfiguration,
    ClientCall, // metacall, metacall_await, metacallfms, metacallv, metacallt,
                // metacall_function, metacall::metacall, Go Call/Await
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CallSite {
    pub source_file: PathBuf,
    pub caller_lang: LangId,
    pub variant: CallSiteVariant,
    pub target_lang: Option<String>,
    pub scripts: Vec<String>,
    /// literal range of each script/config path, parallel to `scripts`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub script_ranges: Vec<Option<crate::model::SourceRange>>,
    /// Invocation target function name (`ClientCall` only).
    pub function_name: Option<String>,
    /// True for `metacall_await` and Go `Await`.
    pub is_async: bool,
    /// Argument range of the call, for diagnostics.
    pub source_range: Option<crate::model::SourceRange>,
    pub confidence: f32,
}

impl CallSite {
    /// A load call site: the loaded scripts and, when the source spells one,
    /// the loader tag. A load never carries an invocation target.
    pub fn load(
        source_file: PathBuf,
        caller_lang: LangId,
        variant: CallSiteVariant,
        target_lang: Option<String>,
        scripts: Vec<String>,
        source_range: Option<crate::model::SourceRange>,
        confidence: f32,
    ) -> Self {
        Self {
            source_file,
            caller_lang,
            variant,
            target_lang,
            scripts,
            script_ranges: Vec::new(),
            function_name: None,
            is_async: false,
            source_range,
            confidence,
        }
    }

    pub fn with_script_ranges(
        mut self,
        script_ranges: Vec<Option<crate::model::SourceRange>>,
    ) -> Self {
        self.script_ranges = script_ranges;
        self
    }

    /// A client invocation: the target name is mandatory and no scripts apply.
    pub fn call(
        source_file: PathBuf,
        caller_lang: LangId,
        function_name: String,
        is_async: bool,
        source_range: Option<crate::model::SourceRange>,
        confidence: f32,
    ) -> Self {
        Self {
            source_file,
            caller_lang,
            variant: CallSiteVariant::ClientCall,
            target_lang: None,
            scripts: Vec::new(),
            script_ranges: Vec::new(),
            function_name: Some(function_name),
            is_async,
            source_range,
            confidence,
        }
    }

    /// A client invocation whose target name is not visible in the source.
    ///
    /// The site is kept: it still proves the file calls into MetaCall, and
    /// dropping it would hide the file from the deployment plan.
    pub fn call_without_target(
        source_file: PathBuf,
        caller_lang: LangId,
        is_async: bool,
        source_range: Option<crate::model::SourceRange>,
        confidence: f32,
    ) -> Self {
        Self {
            source_file,
            caller_lang,
            variant: CallSiteVariant::ClientCall,
            target_lang: None,
            scripts: Vec::new(),
            script_ranges: Vec::new(),
            function_name: None,
            is_async,
            source_range,
            confidence,
        }
    }
}

/// Exact client call names across the ports.
const CLIENT_NAMES: [&str; 20] = [
    "metacall",
    "metacall_await",
    "metacall_await_s",
    "metacall_no_arg",
    "metacall_untyped",
    "metacall_untyped_no_arg",
    "metacallfms",
    "metacallfms_await",
    "metacallv",
    "metacallv_s",
    "metacallt",
    "metacallt_s",
    "metacall_function",
    "Call",
    "CallUnsafe",
    "Await",
    "AwaitUnsafe",
    "LoadFromFile",
    "LoadFromMemory",
    "LoadFromPackage",
];

fn load_variant(suffix: &str) -> Option<CallSiteVariant> {
    match suffix {
        "file" | "single_file" => Some(CallSiteVariant::LoadFromFile),
        "memory" => Some(CallSiteVariant::LoadFromMemory),
        "package" => Some(CallSiteVariant::LoadFromPackage),
        "configuration" => Some(CallSiteVariant::LoadFromConfiguration),
        _ => None,
    }
}

impl CallSiteVariant {
    fn from_str(s: &str) -> Option<Self> {
        if let Some(suffix) = s.strip_prefix("metacall_load_from_") {
            return load_variant(suffix);
        }
        if let Some(suffix) = s.strip_prefix("from_") {
            return load_variant(suffix);
        }
        if let Some(suffix) = s.strip_prefix("load_from_") {
            return load_variant(suffix);
        }
        if let Some(suffix) = s.strip_prefix("LoadFrom") {
            return load_variant(&suffix.to_lowercase());
        }
        // metacall_handle excluded: its argument layout differs per port
        // (tag first in C/Node, handle first in Rust).
        if CLIENT_NAMES.contains(&s) {
            return Some(Self::ClientCall);
        }
        None
    }
}

fn is_async_call(name: &str) -> bool {
    matches!(
        name,
        "metacall_await" | "metacall_await_s" | "metacallfms_await" | "Await" | "AwaitUnsafe"
    )
}

/// True when a member call's receiver names the MetaCall module: the bare name,
/// a file alias, or the inline `require("metacall")`, through any wrapping
/// parentheses or TypeScript non-null assertion.
fn receiver_is_module(source: &[u8], node: Node, bindings: &FileBindings) -> bool {
    let node = crate::deploy::bindings::unwrap_value(node);
    if crate::deploy::bindings::is_require_metacall(node, source) {
        return true;
    }
    if !crate::deploy::bindings::is_name_node(node.kind()) {
        return false;
    }
    let name = crate::deploy::bindings::text(node, source);
    match bindings.resolve(node, name) {
        Some(Decl::Module) => true,
        Some(_) => false,
        // No declaration anywhere: the bare module name still counts.
        None => name == "metacall",
    }
}

/// The runtime entry point a bare call names, when any.
///
/// A renamed entry point resolves through its import; otherwise the callee
/// text must name one directly.
fn bare_target(callee: Node, name: &str, bindings: &FileBindings) -> Option<String> {
    let callee = crate::deploy::bindings::unwrap_value(callee);
    if crate::deploy::bindings::is_name_node(callee.kind()) {
        match bindings.resolve(callee, name) {
            Some(Decl::Member(member)) => {
                return CallSiteVariant::from_str(&member).map(|_| member);
            }
            Some(_) => return None,
            None => {}
        }
    }
    CallSiteVariant::from_str(name).map(|_| name.to_string())
}

fn node_source_range(node: Node) -> crate::model::SourceRange {
    let range = node.range();
    crate::model::SourceRange {
        byte_start: range.start_byte,
        byte_end: range.end_byte,
        start: crate::model::LineColumn {
            line: range.start_point.row,
            column: range.start_point.column,
        },
        end: crate::model::LineColumn {
            line: range.end_point.row,
            column: range.end_point.column,
        },
    }
}

fn collect_strings_recursive(
    node: Node,
    source: &[u8],
    scripts: &mut Vec<String>,
    script_ranges: &mut Vec<Option<crate::model::SourceRange>>,
) {
    let kind = node.kind();
    if kind.contains("string") || kind == "string_literal" {
        scripts.push(
            crate::deploy::bindings::strip_quote_pair(crate::deploy::bindings::text(node, source))
                .to_string(),
        );
        script_ranges.push(Some(node_source_range(node)));
    } else {
        let mut cursor = node.walk();
        for child in node.children(&mut cursor) {
            if child.is_named() {
                collect_strings_recursive(child, source, scripts, script_ranges);
            }
        }
    }
}

static PYTHON_QUERY: LazyLock<Result<Query, String>> = LazyLock::new(|| {
    crate::language::common::compile_query_checked(
        &tree_sitter_python::LANGUAGE.into(),
        r#"
(call
  function: [(identifier) (parenthesized_expression)] @fn_name
  arguments: (argument_list) @args)
(call
  function: (attribute
    object: [(identifier) (parenthesized_expression)] @recv
    attribute: (identifier) @fn_name)
  arguments: (argument_list) @args)
"#,
        "Python deploy",
    )
});

static JS_QUERY: LazyLock<Result<Query, String>> = LazyLock::new(|| {
    crate::language::common::compile_query_checked(
        &tree_sitter_javascript::LANGUAGE.into(),
        r#"
(call_expression
  function: [(identifier) (parenthesized_expression)] @fn_name
  arguments: (arguments) @args)
(call_expression
  function: (member_expression
    object: [(identifier) (call_expression) (parenthesized_expression)] @recv
    property: (property_identifier) @fn_name)
  arguments: (arguments) @args)
"#,
        "JS deploy",
    )
});

static TS_QUERY: LazyLock<Result<Query, String>> = LazyLock::new(|| {
    crate::language::common::compile_query_checked(
        &tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        r#"
(call_expression
  function: [(identifier) (parenthesized_expression) (non_null_expression)
               (as_expression) (satisfies_expression) (type_assertion)] @fn_name
  arguments: (arguments) @args)
(call_expression
  function: (member_expression
    object: [(identifier) (call_expression) (parenthesized_expression) (non_null_expression)
             (as_expression) (satisfies_expression) (type_assertion)] @recv
    property: (property_identifier) @fn_name)
  arguments: (arguments) @args)
"#,
        "TS deploy",
    )
});

static TSX_QUERY: LazyLock<Result<Query, String>> = LazyLock::new(|| {
    crate::language::common::compile_query_checked(
        &tree_sitter_typescript::LANGUAGE_TSX.into(),
        r#"
(call_expression
  function: [(identifier) (parenthesized_expression) (non_null_expression)
               (as_expression) (satisfies_expression)] @fn_name
  arguments: (arguments) @args)
(call_expression
  function: (member_expression
    object: [(identifier) (call_expression) (parenthesized_expression) (non_null_expression)
             (as_expression) (satisfies_expression)] @recv
    property: (property_identifier) @fn_name)
  arguments: (arguments) @args)
"#,
        "TSX deploy",
    )
});

static C_QUERY: LazyLock<Result<Query, String>> = LazyLock::new(|| {
    crate::language::common::compile_query_checked(
        &tree_sitter_c::LANGUAGE.into(),
        r#"
(call_expression
  function: [(identifier) (parenthesized_expression)] @fn_name
  arguments: (argument_list) @args)
"#,
        "C deploy",
    )
});

static CPP_QUERY: LazyLock<Result<Query, String>> = LazyLock::new(|| {
    crate::language::common::compile_query_checked(
        &tree_sitter_cpp::LANGUAGE.into(),
        r#"
(call_expression
  function: [(identifier) (parenthesized_expression)] @fn_name
  arguments: (argument_list) @args)
(call_expression
  function: (qualified_identifier
    scope: (namespace_identifier) @recv
    name: (identifier) @fn_name)
  arguments: (argument_list) @args)
"#,
        "CPP deploy",
    )
});

static RUST_QUERY: LazyLock<Result<Query, String>> = LazyLock::new(|| {
    crate::language::common::compile_query_checked(
        &tree_sitter_rust::LANGUAGE.into(),
        r#"
(call_expression
  function: [
    (scoped_identifier
        path: (identifier) @recv
        name: (identifier) @fn_name)
    (scoped_identifier
        path: (scoped_identifier path: (identifier) @recv name: (identifier))
        name: (identifier) @fn_name)
  ]
  arguments: (arguments) @args)
(call_expression
  function: [(identifier) (parenthesized_expression)] @fn_name
  arguments: (arguments) @args)
"#,
        "Rust deploy",
    )
});

static GO_QUERY: LazyLock<Result<Query, String>> = LazyLock::new(|| {
    crate::language::common::compile_query_checked(
        &tree_sitter_go::LANGUAGE.into(),
        r#"
(call_expression
  function: (selector_expression
    operand: [(identifier) (parenthesized_expression)] @recv
    field: (field_identifier) @fn_name)
  arguments: (argument_list) @args)

; A one argument call parses as a type conversion in this grammar.
(type_conversion_expression
  (qualified_type
    (package_identifier) @recv
    (type_identifier) @fn_name)
  operand: (_) @args)
"#,
        "Go deploy",
    )
});

static RUBY_QUERY: LazyLock<Result<Query, String>> = LazyLock::new(|| {
    crate::language::common::compile_query_checked(
        &tree_sitter_ruby::LANGUAGE.into(),
        r#"
(call
  !receiver
  method: (identifier) @fn_name
  arguments: (argument_list) @args)
(call
  receiver: [(identifier) (parenthesized_statements)] @recv
  method: (identifier) @fn_name
  arguments: (argument_list) @args)
"#,
        "Ruby deploy",
    )
});

pub fn scan_file(
    id: LangId,
    tree: &Tree,
    source: &[u8],
    path: &Path,
) -> Result<Vec<CallSite>, crate::Error> {
    let query = match id {
        LangId::Python => query_from(&PYTHON_QUERY, id)?,
        LangId::JavaScript => query_from(&JS_QUERY, id)?,
        LangId::TypeScript => query_from(&TS_QUERY, id)?,
        LangId::Tsx => query_from(&TSX_QUERY, id)?,
        LangId::C => query_from(&C_QUERY, id)?,
        LangId::Cpp => query_from(&CPP_QUERY, id)?,
        LangId::Rust => query_from(&RUST_QUERY, id)?,
        LangId::Go => query_from(&GO_QUERY, id)?,
        LangId::Ruby => query_from(&RUBY_QUERY, id)?,
    };

    let mut cursor = QueryCursor::new();
    let mut matches = cursor.matches(query, tree.root_node(), source);

    let mut call_sites = Vec::new();

    // Capture indices are static query-shape facts; a missing name means a
    // malformed query constant, not runtime data. Bail out rather than panic.
    let Some(fn_name_idx) = query.capture_index_for_name("fn_name") else {
        return Ok(call_sites);
    };
    let Some(args_idx) = query.capture_index_for_name("args") else {
        return Ok(call_sites);
    };
    let recv_idx = query.capture_index_for_name("recv");
    let bindings = FileBindings::collect(id, tree, source);

    while let Some(mat) = matches.next() {
        let mut target_lang = None;
        let mut scripts = Vec::new();
        let mut script_ranges = Vec::new();
        let mut confidence = 1.0;
        let mut name = "";

        let mut args_node = None;
        let mut receiver = None;
        let mut callee = None;

        for capture in mat.captures() {
            if capture.index == fn_name_idx {
                callee = Some(capture.node);
                name = crate::deploy::bindings::text(
                    crate::deploy::bindings::unwrap_value(capture.node),
                    source,
                );
            } else if capture.index == args_idx {
                args_node = Some(capture.node);
            } else if recv_idx == Some(capture.index) {
                receiver = Some(capture.node);
            }
        }

        // A member call counts only on the MetaCall module; a bare call counts
        // when it names an entry point, directly or through a rename.
        let resolved = match receiver {
            Some(node) => receiver_is_module(source, node, &bindings).then(|| name.to_string()),
            None => callee.and_then(|node| bare_target(node, name, &bindings)),
        };
        let Some(resolved) = resolved else {
            continue;
        };
        let resolved = resolved.as_str();
        let Some(variant) = CallSiteVariant::from_str(resolved) else {
            continue;
        };

        if let Some(args) = args_node {
            let is_async = is_async_call(resolved);
            let source_range = Some(node_source_range(args));

            // Process arguments
            let mut named_children = Vec::new();
            let mut cursor = args.walk();
            for child in args.children(&mut cursor) {
                if child.is_named() {
                    named_children.push(child);
                }
            }

            let mut function_name = None;

            if variant == CallSiteVariant::ClientCall {
                // First argument is the target function name; computed names
                // keep the source text at computed confidence.
                if let Some(fn_node) = named_children.first() {
                    if let Some(literal) = crate::deploy::bindings::string_text(*fn_node, source) {
                        function_name = Some(literal.to_string());
                    } else {
                        function_name =
                            Some(crate::deploy::bindings::text(*fn_node, source).to_string());
                        confidence = CONFIDENCE_COMPUTED;
                    }
                }
            } else if variant == CallSiteVariant::LoadFromConfiguration {
                // A configuration load takes one argument: the config path.
                // It travels in scripts, where both config readers look;
                // the tag stays empty because the language comes from the
                // configuration itself.
                if let Some(path_node) = named_children.first()
                    && let Some(path_text) =
                        crate::deploy::bindings::string_text(*path_node, source)
                {
                    scripts.push(path_text.to_string());
                    script_ranges.push(Some(node_source_range(*path_node)));
                }
            } else {
                if let Some(lang_node) = named_children.first() {
                    if let Some(tag) = crate::deploy::bindings::string_text(*lang_node, source) {
                        target_lang = Some(tag.to_string());
                    } else {
                        // A Rust loader path spells `Tag::NodeJS`: the tag is
                        // the last segment. A known tag stays certain.
                        let raw = crate::deploy::bindings::text(*lang_node, source);
                        let segment = raw.rsplit("::").next().unwrap_or(raw);
                        target_lang = Some(segment.to_string());
                        if crate::deploy::tags::from_metacall_tag(segment).is_none() {
                            confidence = CONFIDENCE_COMPUTED;
                        }
                    }
                }

                if let Some(scripts_node) = named_children.get(1) {
                    let kind = scripts_node.kind();
                    if kind == "list"
                        || kind == "array"
                        || kind == "array_expression"
                        || kind == "literal_value"
                        || kind == "composite_literal"
                    {
                        collect_strings_recursive(
                            *scripts_node,
                            source,
                            &mut scripts,
                            &mut script_ranges,
                        );
                    } else if let Some(script) =
                        crate::deploy::bindings::string_text(*scripts_node, source)
                    {
                        scripts.push(script.to_string());
                        script_ranges.push(Some(node_source_range(*scripts_node)));
                    }
                    // Anything else names a variable holding the scripts, such
                    // as the C array pointer in (tag, paths, size, handle).
                    // Its text is not a path, so it contributes no scripts
                    // instead of a phantom node named after the variable.
                }
            }

            let site = if variant == CallSiteVariant::ClientCall {
                match function_name {
                    Some(function_name) => CallSite::call(
                        path.to_path_buf(),
                        id,
                        function_name,
                        is_async,
                        source_range,
                        confidence,
                    ),
                    None => CallSite::call_without_target(
                        path.to_path_buf(),
                        id,
                        is_async,
                        source_range,
                        confidence,
                    ),
                }
            } else {
                CallSite::load(
                    path.to_path_buf(),
                    id,
                    variant,
                    target_lang,
                    scripts,
                    source_range,
                    confidence,
                )
                .with_script_ranges(script_ranges)
            };
            call_sites.push(site);
        }
    }

    Ok(call_sites)
}

fn scan_error_diagnostic(path: &Path, error: impl std::fmt::Display) -> crate::model::Diagnostic {
    crate::model::Diagnostic {
        path: path.to_path_buf(),
        severity: crate::model::Severity::Error,
        message: format!("deploy call site scan failed: {error}"),
        source_range: None,
    }
}

/// Scan extracted files for MetaCall call sites in parallel.
///
/// Reuses retained source text when present and reads from disk otherwise,
/// recording any read, parse, or query error in `diagnostics`.
pub fn scan_extractions<F>(
    extractions: &[F],
    diagnostics: &mut Vec<crate::model::Diagnostic>,
) -> Vec<CallSite>
where
    F: std::borrow::Borrow<crate::model::FileExtraction> + Sync,
{
    use rayon::prelude::*;

    let per_file: Vec<(Vec<CallSite>, Option<crate::model::Diagnostic>)> = extractions
        .par_iter()
        .map(|entry| {
            let file = entry.borrow();
            let owned;
            let source = match &file.text {
                Some(text) => text.as_bytes(),
                None => match crate::extractor::read_source_bytes(&file.path) {
                    Ok(bytes) => {
                        owned = bytes;
                        owned.as_slice()
                    }
                    Err(error) => {
                        return (Vec::new(), Some(scan_error_diagnostic(&file.path, error)));
                    }
                },
            };
            let tree = match crate::parser::parse_tree(file.lang, source, &file.path) {
                Ok(tree) => tree,
                Err(error) => return (Vec::new(), Some(scan_error_diagnostic(&file.path, error))),
            };
            match scan_file(file.lang, &tree, source, &file.path) {
                Ok(sites) => (sites, None),
                Err(error) => (Vec::new(), Some(scan_error_diagnostic(&file.path, error))),
            }
        })
        .collect();

    let mut sites = Vec::new();
    for (file_sites, maybe_diag) in per_file {
        sites.extend(file_sites);
        if let Some(diag) = maybe_diag {
            diagnostics.push(diag);
        }
    }
    sites.sort_by(|a, b| {
        (
            &a.source_file,
            a.source_range.as_ref().map(|r| (r.byte_start, r.byte_end)),
            &a.function_name,
            &a.target_lang,
            &a.scripts,
        )
            .cmp(&(
                &b.source_file,
                b.source_range.as_ref().map(|r| (r.byte_start, r.byte_end)),
                &b.function_name,
                &b.target_lang,
                &b.scripts,
            ))
    });
    sites
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A built-in query must compile; a failure is a defect, not test data.
    fn scan_sites(id: LangId, tree: &Tree, source: &[u8], path: &str) -> Vec<CallSite> {
        let result = scan_file(id, tree, source, Path::new(path));
        assert!(
            result.is_ok(),
            "the built-in query compiles: {:?}",
            result.as_ref().err()
        );
        result.unwrap()
    }
    use crate::language::grammar_for;

    fn parse(id: LangId, source: &[u8]) -> Tree {
        let mut parser = tree_sitter::Parser::new();
        parser.set_language(&grammar_for(id)).unwrap();
        parser.parse(source, None).unwrap()
    }

    #[test]
    fn scan_load_variants() {
        type LoadCase<'a> = (
            LangId,
            &'a str,
            &'a [u8],
            CallSiteVariant,
            Option<&'a str>,
            Option<&'a [&'a str]>,
            f32,
        );
        let cases: &[LoadCase<'_>] = &[
            (
                LangId::Python,
                "test.py",
                b"metacall_load_from_file('node', ['sum.js'])",
                CallSiteVariant::LoadFromFile,
                Some("node"),
                Some(&["sum.js"]),
                1.0,
            ),
            (
                LangId::JavaScript,
                "test.js",
                b"metacall_load_from_file('py', ['sum.py'])",
                CallSiteVariant::LoadFromFile,
                Some("py"),
                Some(&["sum.py"]),
                1.0,
            ),
            (
                LangId::Rust,
                "lib.rs",
                b"metacall::load_from_file(\"py\", [\"sum.py\"])",
                CallSiteVariant::LoadFromFile,
                Some("py"),
                Some(&["sum.py"]),
                1.0,
            ),
            (
                LangId::Python,
                "test.py",
                b"metacall_load_from_file(LANG, ['sum.js'])",
                CallSiteVariant::LoadFromFile,
                Some("LANG"),
                Some(&["sum.js"]),
                0.4,
            ),
            // After `use metacall::metacall_load_from_file`, the call is bare.
            (
                LangId::Rust,
                "lib.rs",
                b"metacall_load_from_file(\"py\", [\"sum.py\"])",
                CallSiteVariant::LoadFromFile,
                Some("py"),
                Some(&["sum.py"]),
                1.0,
            ),
            (
                LangId::Python,
                "test.py",
                b"metacall_load_from_memory('node', 'console.log(\"hi\")')",
                CallSiteVariant::LoadFromMemory,
                Some("node"),
                None,
                1.0,
            ),
            (
                LangId::Python,
                "test.py",
                b"metacall_load_from_package('node', 'express')",
                CallSiteVariant::LoadFromPackage,
                Some("node"),
                Some(&["express"]),
                1.0,
            ),
            (
                LangId::Python,
                "test.py",
                b"metacall_load_from_configuration('cfg/deploy.json')",
                CallSiteVariant::LoadFromConfiguration,
                None,
                Some(&["cfg/deploy.json"]),
                1.0,
            ),
            (
                LangId::Go,
                "main.go",
                b"metacall.LoadFromMemory(\"node\", []string{\"const x = 1;\"})",
                CallSiteVariant::LoadFromMemory,
                Some("node"),
                None,
                1.0,
            ),
            (
                LangId::C,
                "test.c",
                b"metacall_load_from_file(\"node\", paths, size, &handle);",
                CallSiteVariant::LoadFromFile,
                Some("node"),
                Some(&[]),
                1.0,
            ),
            (
                LangId::Python,
                "test.py",
                b"metacall_load_from_file('node', scripts)",
                CallSiteVariant::LoadFromFile,
                Some("node"),
                Some(&[]),
                1.0,
            ),
            (
                LangId::Rust,
                "lib.rs",
                b"metacall::load::from_file(Tag::NodeJS, [\"index.js\"], None)",
                CallSiteVariant::LoadFromFile,
                Some("NodeJS"),
                Some(&["index.js"]),
                1.0,
            ),
            (
                LangId::Python,
                "test.py",
                b"metacall.load_from_file('node', ['a.py'])",
                CallSiteVariant::LoadFromFile,
                Some("node"),
                Some(&["a.py"]),
                1.0,
            ),
            (
                LangId::JavaScript,
                "test.js",
                b"metacall.load_from_file('node', ['a.js'])",
                CallSiteVariant::LoadFromFile,
                Some("node"),
                Some(&["a.js"]),
                1.0,
            ),
            (
                LangId::Cpp,
                "test.cpp",
                b"metacall::load_from_file(\"node\", scripts);",
                CallSiteVariant::LoadFromFile,
                Some("node"),
                Some(&[]),
                1.0,
            ),
            (
                LangId::JavaScript,
                "test.js",
                b"const mc = require(\"metacall\");\nmc.metacall_load_from_file(\"py\", [\"x.py\"]);",
                CallSiteVariant::LoadFromFile,
                Some("py"),
                Some(&["x.py"]),
                1.0,
            ),
            (
                LangId::TypeScript,
                "test.ts",
                b"import * as mc from \"metacall\";\n(mc).metacall_load_from_file(\"py\", [\"x.py\"]);",
                CallSiteVariant::LoadFromFile,
                Some("py"),
                Some(&["x.py"]),
                1.0,
            ),
            (
                LangId::Rust,
                "lib.rs",
                b"metacall::load::from_single_file(\"py\", \"x.py\")",
                CallSiteVariant::LoadFromFile,
                Some("py"),
                Some(&["x.py"]),
                1.0,
            ),
            (
                LangId::Rust,
                "lib.rs",
                b"use metacall::load_from_file as load;\n\nfn main() { load(\"py\", \"x.py\"); }",
                CallSiteVariant::LoadFromFile,
                Some("py"),
                Some(&["x.py"]),
                1.0,
            ),
            (
                LangId::Cpp,
                "main.cpp",
                b"namespace mc = metacall;\nmc::load_from_file(\"py\", \"x.py\");",
                CallSiteVariant::LoadFromFile,
                Some("py"),
                Some(&["x.py"]),
                1.0,
            ),
        ];

        for &(lang, path, source, ref variant, target_lang, expected_scripts, confidence) in cases {
            let tree = parse(lang, source);
            let sites = scan_sites(lang, &tree, source, path);
            assert_eq!(sites.len(), 1, "case {path}: {sites:?}");
            assert_eq!(sites[0].variant, *variant, "case {path}");
            assert_eq!(sites[0].target_lang.as_deref(), target_lang, "case {path}");
            if let Some(scripts) = expected_scripts {
                assert_eq!(sites[0].scripts, scripts, "case {path}");
            }
            assert_eq!(sites[0].confidence, confidence, "case {path}");
        }
    }

    #[test]
    fn scan_client_calls() {
        type ClientCase<'a> = (LangId, &'a str, &'a [u8], &'a str, bool, f32);
        let cases: &[ClientCase<'_>] = &[
            (
                LangId::Python,
                "test.py",
                b"metacall('sum', 1, 2)",
                "sum",
                false,
                1.0,
            ),
            (
                LangId::Python,
                "test.py",
                b"metacall_await('sum', 1)",
                "sum",
                true,
                1.0,
            ),
            (
                LangId::Python,
                "test.py",
                b"metacall(fn_name, 1)",
                "fn_name",
                false,
                0.4,
            ),
            (
                LangId::Python,
                "test.py",
                b"metacall(f'fn_{suffix}', 1)",
                "f'fn_{suffix}'",
                false,
                0.4,
            ),
            (
                LangId::Python,
                "test.py",
                b"import metacall as mc\n(mc).metacall(\"sum\", 1, 2)",
                "sum",
                false,
                1.0,
            ),
            (
                LangId::Python,
                "test.py",
                b"from metacall import metacall as m\n((m))(\"sum\", 1, 2)",
                "sum",
                false,
                1.0,
            ),
            (
                LangId::Python,
                "test.py",
                b"import metacall as mc\nmc.metacall(\"sum\", 1, 2)",
                "sum",
                false,
                1.0,
            ),
            (
                LangId::Python,
                "test.py",
                b"from metacall import metacall as m\nm(\"sum\", 1, 2)",
                "sum",
                false,
                1.0,
            ),
            (
                LangId::JavaScript,
                "test.js",
                b"metacall('sum', 1, 2)",
                "sum",
                false,
                1.0,
            ),
            (
                LangId::JavaScript,
                "test.js",
                b"metacallfms('sum', '{\"a\":1}')",
                "sum",
                false,
                1.0,
            ),
            (
                LangId::JavaScript,
                "test.js",
                b"metacall(`fn_${suffix}`, 1)",
                "`fn_${suffix}`",
                false,
                0.4,
            ),
            (
                LangId::JavaScript,
                "test.js",
                b"const mc = require(\"metacall\");\nmc.metacall(\"sum\", 1, 2);",
                "sum",
                false,
                1.0,
            ),
            (
                LangId::JavaScript,
                "test.js",
                b"const { metacall: m } = require(\"metacall\");\nm(\"sum\", 1, 2);",
                "sum",
                false,
                1.0,
            ),
            (
                LangId::JavaScript,
                "test.mjs",
                b"import * as mc from \"metacall\";\nmc.metacall(\"sum\", 1, 2);",
                "sum",
                false,
                1.0,
            ),
            (
                LangId::JavaScript,
                "test.mjs",
                b"import mc from \"metacall\";\nmc.metacall(\"sum\", 1, 2);",
                "sum",
                false,
                1.0,
            ),
            (
                LangId::JavaScript,
                "test.mjs",
                b"import { metacall as m } from \"metacall\";\nm(\"sum\", 1, 2);",
                "sum",
                false,
                1.0,
            ),
            (
                LangId::JavaScript,
                "test.js",
                b"require(\"metacall\").metacall(\"sum\", 1, 2);",
                "sum",
                false,
                1.0,
            ),
            (
                LangId::JavaScript,
                "test.js",
                b"const mc = require(\"metacall\");\n(mc).metacall(\"sum\", 1, 2);",
                "sum",
                false,
                1.0,
            ),
            (
                LangId::JavaScript,
                "test.js",
                b"(metacall)(\"sum\", 1, 2);",
                "sum",
                false,
                1.0,
            ),
            (
                LangId::TypeScript,
                "test.ts",
                b"metacall('sum', 1, 2)",
                "sum",
                false,
                1.0,
            ),
            (
                LangId::TypeScript,
                "test.ts",
                b"import * as mc from \"metacall\";\nmc!.metacall(\"sum\", 1, 2);",
                "sum",
                false,
                1.0,
            ),
            (
                LangId::TypeScript,
                "test.ts",
                b"import * as mc from \"metacall\";\n(mc).metacall(\"sum\", 1, 2);",
                "sum",
                false,
                1.0,
            ),
            (
                LangId::TypeScript,
                "test.ts",
                b"import * as mc from \"metacall\";\n((mc!)).metacall(\"sum\", 1, 2);",
                "sum",
                false,
                1.0,
            ),
            (
                LangId::TypeScript,
                "test.ts",
                b"(require(\"metacall\")).metacall(\"sum\", 1, 2);",
                "sum",
                false,
                1.0,
            ),
            (
                LangId::TypeScript,
                "test.ts",
                b"import * as mc from \"metacall\";\n(mc as any).metacall(\"sum\", 1, 2);",
                "sum",
                false,
                1.0,
            ),
            (
                LangId::TypeScript,
                "test.ts",
                b"import * as mc from \"metacall\";\n(mc satisfies Shape).metacall(\"sum\", 1, 2);",
                "sum",
                false,
                1.0,
            ),
            (
                LangId::TypeScript,
                "test.ts",
                b"import * as mc from \"metacall\";\n(<any>mc).metacall(\"sum\", 1, 2);",
                "sum",
                false,
                1.0,
            ),
            (
                LangId::TypeScript,
                "test.ts",
                b"import * as mc from \"metacall\";\n((mc! as any)).metacall(\"sum\", 1, 2);",
                "sum",
                false,
                1.0,
            ),
            (
                LangId::TypeScript,
                "test.ts",
                b"import * as mc from \"metacall\";\nmc.metacall(\"sum\", 1, 2);",
                "sum",
                false,
                1.0,
            ),
            (
                LangId::TypeScript,
                "test.ts",
                b"(metacall as any)(\"sum\", 1, 2);",
                "sum",
                false,
                1.0,
            ),
            (
                LangId::Tsx,
                "test.tsx",
                b"metacall('sum', 1, 2)",
                "sum",
                false,
                1.0,
            ),
            (
                LangId::Tsx,
                "test.tsx",
                b"import * as mc from \"metacall\";\nmc!.metacall(\"sum\", 1, 2);",
                "sum",
                false,
                1.0,
            ),
            (
                LangId::Tsx,
                "test.tsx",
                b"import * as mc from \"metacall\";\n(mc as any).metacall(\"sum\", 1, 2);",
                "sum",
                false,
                1.0,
            ),
            (
                LangId::Tsx,
                "test.tsx",
                b"const mc = require(\"metacall\");\nmc.metacall(\"sum\", 1, 2);",
                "sum",
                false,
                1.0,
            ),
            (
                LangId::C,
                "test.c",
                b"metacallv_s(\"sum\", args, size);",
                "sum",
                false,
                1.0,
            ),
            (
                LangId::C,
                "test.c",
                b"metacall_await_s(\"sum\", args, size, resolve, reject, data);",
                "sum",
                true,
                1.0,
            ),
            (
                LangId::C,
                "test.c",
                b"void f() { (metacall)(\"sum\", 1, 2); }",
                "sum",
                false,
                1.0,
            ),
            (
                LangId::Cpp,
                "test.cpp",
                b"metacall(\"sum\", 1, 2);",
                "sum",
                false,
                1.0,
            ),
            (
                LangId::Cpp,
                "test.cpp",
                b"void f() { (metacall)(\"sum\", 1, 2); }",
                "sum",
                false,
                1.0,
            ),
            (
                LangId::Go,
                "main.go",
                b"metacall.Call(\"sum\", 1, 2)",
                "sum",
                false,
                1.0,
            ),
            (
                LangId::Go,
                "main.go",
                b"metacall.Await(\"sum\", resolve, reject, ctx, 1)",
                "sum",
                true,
                1.0,
            ),
            (
                LangId::Go,
                "main.go",
                b"metacall.CallUnsafe(\"sum\", 1, 2)",
                "sum",
                false,
                1.0,
            ),
            (
                LangId::Go,
                "main.go",
                b"metacall.AwaitUnsafe(\"sum\", resolve, reject, ctx)",
                "sum",
                true,
                1.0,
            ),
            (
                LangId::Go,
                "main.go",
                b"package main\nfunc main() { metacall.Call(handler) }",
                "handler",
                false,
                0.4,
            ),
            (
                LangId::Go,
                "main.go",
                b"import mc \"metacall\"\n\nfunc main() { (mc).Call(\"sum\", 1, 2) }",
                "sum",
                false,
                1.0,
            ),
            (
                LangId::Go,
                "main.go",
                b"import mc \"metacall\"\n\nfunc main() { mc.Call(\"sum\", 1, 2) }",
                "sum",
                false,
                1.0,
            ),
            (
                LangId::Rust,
                "lib.rs",
                b"metacall::metacall_no_arg(\"greet\")",
                "greet",
                false,
                1.0,
            ),
            (
                LangId::Rust,
                "lib.rs",
                b"metacall::metacall_untyped_no_arg(\"greet\")",
                "greet",
                false,
                1.0,
            ),
            (
                LangId::Rust,
                "lib.rs",
                b"metacall::metacall(\"sum\", &[1, 2])",
                "sum",
                false,
                1.0,
            ),
            (
                LangId::Rust,
                "lib.rs",
                b"fn main() { (metacall)(\"sum\", &[1, 2]); }",
                "sum",
                false,
                1.0,
            ),
            (
                LangId::Rust,
                "lib.rs",
                b"use metacall as mc;\n\nfn main() { mc::metacall(\"sum\", &[1, 2]); }",
                "sum",
                false,
                1.0,
            ),
            (
                LangId::Ruby,
                "test.rb",
                b"metacall(\"sum\", 1, 2)\n",
                "sum",
                false,
                1.0,
            ),
            (
                LangId::Ruby,
                "test.rb",
                b"metacall.metacall(\"sum\", 1, 2)\n",
                "sum",
                false,
                1.0,
            ),
            (
                LangId::Ruby,
                "test.rb",
                b"(metacall).metacall(\"sum\", 1, 2)\n",
                "sum",
                false,
                1.0,
            ),
        ];

        for &(lang, path, source, expected_fn, is_async, confidence) in cases {
            let tree = parse(lang, source);
            let sites = scan_sites(lang, &tree, source, path);
            assert_eq!(sites.len(), 1, "case {path}: {sites:?}");
            assert_eq!(sites[0].variant, CallSiteVariant::ClientCall, "case {path}");
            assert_eq!(
                sites[0].function_name.as_deref(),
                Some(expected_fn),
                "case {path}"
            );
            assert_eq!(sites[0].is_async, is_async, "case {path}");
            assert_eq!(sites[0].confidence, confidence, "case {path}");
            assert!(sites[0].scripts.is_empty(), "case {path}");
            assert!(sites[0].source_range.is_some(), "case {path}");
        }
    }

    #[test]
    fn scan_multi_call_and_api_lists() {
        let c_source = b"metacall(\"sum\", 1, 2);\nmetacallv(\"sum\", args);";
        let c_tree = parse(LangId::C, c_source);
        let c_sites = scan_sites(LangId::C, &c_tree, c_source, "test.c");
        assert_eq!(c_sites.len(), 2);
        assert!(
            c_sites
                .iter()
                .all(|s| s.variant == CallSiteVariant::ClientCall)
        );
        assert_eq!(c_sites[0].function_name.as_deref(), Some("sum"));

        let py_source = br#"
metacallv("multiply", 2, 3)
metacallt("multiply", "int", "int")
metacall_no_arg()
metacall_untyped("multiply", 2, 3)
metacallfms_await("x")
metacall_await_s("x", 1)
"#;
        let py_tree = parse(LangId::Python, py_source);
        let py_sites = scan_sites(LangId::Python, &py_tree, py_source, "test.py");
        assert_eq!(
            py_sites.len(),
            6,
            "every client API name must be scanned: {py_sites:?}"
        );
    }

    #[test]
    fn scan_ignores_non_metacall_and_lookalike_calls() {
        let ignored: &[(LangId, &str, &[u8])] = &[
            (LangId::Python, "test.py", b"metacall_handle('node', 'sum')"),
            (LangId::C, "test.c", b"metacall_handle(\"node\", \"sum\");"),
            (LangId::Python, "test.py", b"metacall_inspect()"),
            (LangId::Python, "test.py", b"db.Call('x')"),
            (LangId::JavaScript, "test.js", b"db.Call('x')"),
            (LangId::Go, "main.go", b"metacallmock.Call(\"x\", 1)"),
            (LangId::Rust, "lib.rs", b"other::load_from_file(\"py\", [\"sum.py\"])"),
            (
                LangId::Rust,
                "lib.rs",
                br#"
fn f() { let a = reader.read_from_file("a"); }
fn g() { let b = loader.load_from_memory_cache("b"); }
fn h() { let c = copy_from_file_buffer("c"); }
fn i() { let d = cache_from_configuration("d"); }
"#,
            ),
            (
                LangId::Ruby,
                "test.rb",
                b"db.metacall('x')\nlogger.metacall_load_from_file('py', ['x.py'])\n",
            ),
            (LangId::JavaScript, "test.js", b"(db)(\"x\");\n(log)(1);\n"),
            (
                LangId::Rust,
                "lib.rs",
                b"use metacall as mc;\nfn main() { (mc)::metacall(\"sum\", &[1, 2]); }",
            ),
            (
                LangId::Cpp,
                "main.cpp",
                b"namespace mc = metacall;\nvoid f() { (mc)::load_from_file(\"py\", \"x.py\"); }",
            ),
            (
                LangId::TypeScript,
                "test.ts",
                b"const db = require(\"db\");\n(db).Call('x');\n(require(\"metacall-client\")).metacall('x');\n(db!).Call('x');",
            ),
            (
                LangId::JavaScript,
                "test.js",
                b"const db = require(\"db\");\ndb.Call('x');\nconst m = require(\"metacall-client\");\nm.metacall('x');",
            ),
        ];

        for &(lang, path, source) in ignored {
            let tree = parse(lang, source);
            let sites = scan_sites(lang, &tree, source, path);
            assert!(sites.is_empty(), "expected no sites for {path}: {sites:?}");
        }
    }

    #[test]
    fn strip_quotes_strips_one_pair() {
        let strip = crate::deploy::bindings::strip_quote_pair;
        assert_eq!(strip("\"react\""), "react");
        assert_eq!(strip("\"\"x\"\""), "\"x\"");
        assert_eq!(strip("'a'"), "a");
    }
}
