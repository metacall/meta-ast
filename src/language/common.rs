//! Shared extraction engine for all language packs.
//!
//! Provides `extract_with_spec` (symbols) and the combined
//! `extract_imports_and_references_with_spec` that runs a single
//! tree-sitter query traversal for both imports and references.

use super::{LanguageSpec, RawSymbol};
use crate::model::{LineColumn, SourceRange, SymbolKind, Visibility};
use tree_sitter::StreamingIterator;

/// Compile a query without panicking.
///
/// A broken query is a programming error, but the release profile aborts on
/// panic, so the failure travels as a value: the analysis turns it into a
/// per-file diagnostic and the process keeps running.
/// Imports, references and the diagnostics for text that cannot be decoded.
///
/// The diagnostic channel travels with the extraction so a file with an
/// undecodable specifier reports it without a second pass.
pub(crate) type ImportExtraction = (
    Vec<crate::model::UnresolvedImport>,
    Vec<crate::model::UnresolvedReference>,
    Vec<crate::model::Diagnostic>,
);

pub(crate) fn compile_query_checked(
    lang: &tree_sitter::Language,
    src: &str,
    label: &str,
) -> Result<tree_sitter::Query, String> {
    tree_sitter::Query::new(lang, src)
        .map_err(|error| format!("query compilation failed for {label}: {error}"))
}

/// Borrow a compiled query from a lazily initialized slot.
pub(crate) fn query_from(
    cached: &Result<tree_sitter::Query, String>,
    language: crate::model::LangId,
) -> Result<&tree_sitter::Query, crate::error::Error> {
    cached
        .as_ref()
        .map_err(|message| crate::error::Error::Query {
            language,
            message: message.clone(),
        })
}

#[inline]
pub(crate) fn source_range_from_node(node: &tree_sitter::Node) -> SourceRange {
    SourceRange {
        byte_start: node.start_byte(),
        byte_end: node.end_byte(),
        start: LineColumn {
            line: node.start_position().row,
            column: node.start_position().column,
        },
        end: LineColumn {
            line: node.end_position().row,
            column: node.end_position().column,
        },
    }
}
fn clean_docstring(text: &str) -> &str {
    let s = text.trim();
    if s.is_empty() {
        return "";
    }
    for delim in ["\"\"\"", "'''"] {
        if let Some(inner) = s.strip_prefix(delim)
            && let Some(inner) = inner.strip_suffix(delim)
        {
            return inner.trim();
        }
    }
    for delim in ["\"", "'"] {
        if let Some(inner) = s.strip_prefix(delim)
            && let Some(inner) = inner.strip_suffix(delim)
        {
            return inner.trim();
        }
    }
    s
}

#[cfg(test)]
#[inline]
pub(super) fn field_text<'a>(
    node: &tree_sitter::Node<'a>,
    field_name: &str,
    source: &'a [u8],
) -> Option<std::borrow::Cow<'a, str>> {
    let field = node.child_by_field_name(field_name)?;
    field.utf8_text(source).ok().map(|s| s.into())
}

pub(crate) fn extract_with_spec<'a>(
    tree: &'a tree_sitter::Tree,
    source: &'a [u8],
    spec: &LanguageSpec,
    file_path: &std::path::Path,
) -> Result<(Vec<RawSymbol<'a>>, Vec<crate::model::Diagnostic>), crate::error::Error> {
    use std::collections::HashMap;
    let mut symbols_map: HashMap<usize, (RawSymbol<'a>, usize)> = HashMap::new();
    let mut diagnostics: Vec<crate::model::Diagnostic> = Vec::new();
    let mut query_cursor = tree_sitter::QueryCursor::new();
    let query = (spec.query_fn)()?;
    let mut matches = query_cursor.matches(query, tree.root_node(), source);

    while let Some(m) = matches.next() {
        let mut name: Option<std::borrow::Cow<'a, str>> = None;
        let mut kind: Option<SymbolKind> = None;
        let mut signature: Option<std::borrow::Cow<'a, str>> = None;
        let mut docstring: Option<std::borrow::Cow<'a, str>> = None;
        let mut is_async = false;
        let mut visibility: Option<Visibility> = None;
        let mut primary_node: Option<tree_sitter::Node<'a>> = None;
        let mut name_range: Option<SourceRange> = None;
        let mut name_node_id: Option<usize> = None;

        let capture_count = m.captures().len();

        for capture in m.captures() {
            let capture_name = query.capture_names()[capture.index as usize];
            match capture_name {
                "name" => match capture.node.utf8_text(source) {
                    Ok(text) => {
                        name = Some(std::borrow::Cow::Borrowed(text));
                        name_range = Some(source_range_from_node(&capture.node));
                        name_node_id = Some(capture.node.id());
                    }
                    Err(_) => diagnostics.push(undecodable(
                        file_path,
                        source_range_from_node(&capture.node),
                        "the symbol name",
                    )),
                },
                "signature" => match capture.node.utf8_text(source) {
                    Ok(text) => signature = Some(std::borrow::Cow::Borrowed(text)),
                    Err(_) => diagnostics.push(undecodable(
                        file_path,
                        source_range_from_node(&capture.node),
                        "the symbol signature",
                    )),
                },
                "docstring" => match capture.node.utf8_text(source) {
                    Ok(text) => {
                        let cleaned = clean_docstring(text);
                        docstring = Some(std::borrow::Cow::Borrowed(cleaned));
                    }
                    Err(_) => diagnostics.push(undecodable(
                        file_path,
                        source_range_from_node(&capture.node),
                        "the docstring",
                    )),
                },
                "async" => is_async = true,
                "visibility.public" => {
                    if capture.node.named_child_count() == 0 {
                        visibility = Some(Visibility::Public);
                    }
                }
                "visibility.private" => visibility = Some(Visibility::Private),
                c if c.starts_with("kind.") => {
                    let k = match &c[5..] {
                        "function" => SymbolKind::Function,
                        "method" => SymbolKind::Method,
                        "class" => SymbolKind::Class,
                        "struct" => SymbolKind::Struct,
                        "interface" => SymbolKind::Interface,
                        "trait" => SymbolKind::Trait,
                        "enum" => SymbolKind::Enum,
                        "constant" => SymbolKind::Constant,
                        "static" => SymbolKind::Static,
                        "module" => SymbolKind::Module,
                        "namespace" => SymbolKind::Namespace,
                        "type_alias" => SymbolKind::TypeAlias,
                        "declaration" => SymbolKind::Declaration,
                        "object" => SymbolKind::Object,
                        _ => continue,
                    };
                    kind = Some(k);
                    primary_node = Some(capture.node);
                }
                _ => {}
            }
        }

        if let (Some(name), Some(mut kind), Some(node)) = (name, kind, primary_node) {
            // Key the symbol by its name node. A declaration that introduces several
            // names, such as Go's `var a, b int`, produces one match per name with the
            // same primary node, and keying on the primary node collapsed them into a
            // single symbol.
            let node_id = name_node_id.unwrap_or_else(|| node.id());

            if kind == SymbolKind::Function {
                let mut parent = node.parent();
                while let Some(p) = parent {
                    if spec.class_like_parents.contains(&p.kind()) {
                        kind = SymbolKind::Method;
                        break;
                    }
                    parent = p.parent();
                }
            }

            if visibility.is_none() && !spec.ancestor_visibility_rules.is_empty() {
                let mut parent = node.parent();
                while let Some(p) = parent {
                    for (ancestor_kind, vis) in spec.ancestor_visibility_rules {
                        if p.kind() == *ancestor_kind {
                            visibility = Some(*vis);
                            break;
                        }
                    }
                    if visibility.is_some() {
                        break;
                    }
                    parent = p.parent();
                }
            }

            if visibility.is_none()
                && let Some(f) = spec.visibility_from_name
            {
                visibility = f(&name);
            }

            let symbol = RawSymbol {
                name,
                kind,
                source_range: source_range_from_node(&node),
                name_range,
                visibility,
                signature,
                docstring,
                is_async,
            };

            if let Some((_, existing_count)) = symbols_map.get(&node_id) {
                if capture_count > *existing_count {
                    symbols_map.insert(node_id, (symbol, capture_count));
                }
            } else {
                symbols_map.insert(node_id, (symbol, capture_count));
            }
        }
    }

    let mut result: Vec<_> = symbols_map.into_values().map(|(s, _)| s).collect();
    associate_docstrings(&mut result, source, tree, spec);
    // tie-break same-start symbols so hash order never reaches ids or outputs
    result.sort_by(|a, b| {
        (
            a.source_range.byte_start,
            a.source_range.byte_end,
            a.name.as_ref(),
            a.kind.as_str(),
        )
            .cmp(&(
                b.source_range.byte_start,
                b.source_range.byte_end,
                b.name.as_ref(),
                b.kind.as_str(),
            ))
    });
    Ok((result, diagnostics))
}

/// Associate doc comments with symbols via post-processing.
///
/// For languages where doc comments are tree-sitter extras (Rust, JS/TS, etc.),
/// this function scans the source for comment nodes and associates them with
/// the nearest following symbol based on proximity.
pub(crate) fn associate_docstrings<'a>(
    symbols: &mut Vec<RawSymbol<'a>>,
    source: &'a [u8],
    tree: &'a tree_sitter::Tree,
    spec: &LanguageSpec,
) {
    let Some(config) = &spec.doc_comment_config else {
        return;
    };

    let comments = collect_comment_nodes(tree, source, config);

    for sym in symbols.iter_mut() {
        if sym.docstring.is_some() {
            continue;
        }
        let sym_start = sym.source_range.byte_start;
        let doc = find_preceding_docstring(sym_start, &comments, source, config);
        if let Some(text) = doc {
            sym.docstring = Some(std::borrow::Cow::Owned(text));
        }
    }
}

fn collect_comment_nodes<'a>(
    tree: &'a tree_sitter::Tree,
    source: &'a [u8],
    config: &super::DocCommentConfig,
) -> Vec<(usize, usize, bool)> {
    let mut result = Vec::new();
    let root = tree.root_node();
    let mut cursor = root.walk();

    loop {
        let node = cursor.node();
        let kind = node.kind();
        if (kind == "comment" || kind == "line_comment" || kind == "block_comment")
            && let Ok(text) = node.utf8_text(source)
        {
            let is_doc = config.line_prefixes.iter().any(|p| text.starts_with(p))
                || config.block_open.is_some_and(|o| text.starts_with(o));
            result.push((node.start_byte(), node.end_byte(), is_doc));
        }

        if cursor.goto_first_child() {
            continue;
        }
        if cursor.goto_next_sibling() {
            continue;
        }
        loop {
            if !cursor.goto_parent() {
                return result;
            }
            if cursor.goto_next_sibling() {
                break;
            }
        }
    }
}

fn find_preceding_docstring(
    symbol_start: usize,
    comments: &[(usize, usize, bool)],
    source: &[u8],
    config: &super::DocCommentConfig,
) -> Option<String> {
    let mut doc_comments: Vec<&str> = Vec::new();
    let mut reference_point = symbol_start;

    for &(start, end, is_doc) in comments.iter().rev() {
        if end > symbol_start {
            continue;
        }
        if end < reference_point {
            let gap = &source[end..reference_point.min(source.len())];
            let newline_count = gap.iter().filter(|&&b| b == b'\n').count();
            if newline_count > 1 {
                break;
            }
        }
        if !is_doc {
            break;
        }
        if let Ok(text) = std::str::from_utf8(&source[start..end]) {
            doc_comments.push(text);
        }
        reference_point = start;
    }

    if doc_comments.is_empty() {
        return None;
    }

    doc_comments.reverse();
    let raw = doc_comments.join("\n");
    Some(clean_comment_docstring(&raw, config))
}

fn clean_comment_docstring(text: &str, config: &super::DocCommentConfig) -> String {
    let mut result = String::new();
    for line in text.lines() {
        let line = line.trim();
        let mut stripped = line;

        for prefix in config.line_prefixes {
            if let Some(rest) = stripped.strip_prefix(prefix) {
                stripped = rest.trim_start();
                break;
            }
        }

        if let Some(o) = config.block_open
            && let Some(rest) = stripped.strip_prefix(o)
        {
            stripped = rest.trim_start();
        }
        if !config.block_close.is_empty() && stripped.ends_with(config.block_close) {
            let end = stripped.len() - config.block_close.len();
            stripped = stripped[..end].trim_end();
        }

        if config.strip_continuation_marker
            && stripped.starts_with('*')
            && !stripped.starts_with("**")
        {
            stripped = stripped[1..].trim_start();
        }

        if !result.is_empty() {
            result.push('\n');
        }
        result.push_str(stripped);
    }
    result
}

fn resolve_import_path_from_symbol_node<'a>(
    node: tree_sitter::Node<'a>,
    source: &'a [u8],
    spec: &LanguageSpec,
) -> Option<(usize, usize)> {
    let mut ancestor = node;
    loop {
        if spec.import_statement_kinds.contains(&ancestor.kind()) {
            if let Some(source_node) = ancestor.child_by_field_name("source")
                && source_node.utf8_text(source).is_ok()
            {
                let rng = source_range_from_node(&source_node);
                return Some((rng.byte_start, rng.byte_end));
            }
            return None;
        }
        ancestor = ancestor.parent()?;
    }
}

/// Byte span of the specifier inside an import node.
///
/// Import statements wrap the specifier in a string literal or, for C and C++
/// system headers, in angle brackets. Consumers want the bare form, so the wrap
/// characters are trimmed here, at the single place the value is produced. A
/// leading quote implies a string literal and always closes the span; angle
/// brackets only count when they wrap the whole specifier, because a qualified
/// Rust path can start with `<`.
fn bare_span(source: &[u8], (start, end): (usize, usize)) -> (usize, usize) {
    let Some(&first) = source.get(start) else {
        return (start, end);
    };
    match first {
        b'\'' | b'"' => {
            let end = if end > start && source[end - 1] == first {
                end - 1
            } else {
                end
            };
            (start + 1, end)
        }
        b'<' if end > start + 1 && source[end - 1] == b'>' => (start + 1, end - 1),
        _ => (start, end),
    }
}

/// One warning for a text range that is not valid UTF-8.
///
/// The range travels as a diagnostic instead of a placeholder string, so a
/// consumer can point at the defect instead of parsing a sentinel.
fn undecodable(path: &std::path::Path, range: SourceRange, what: &str) -> crate::model::Diagnostic {
    crate::model::Diagnostic {
        path: path.to_path_buf(),
        severity: crate::model::Severity::Warning,
        message: format!("{what} is not valid UTF-8"),
        source_range: Some(range),
    }
}

pub(crate) fn extract_imports_and_references_with_spec<'a>(
    id: super::LangId,
    tree: &'a tree_sitter::Tree,
    source: &'a [u8],
    spec: &LanguageSpec,
    file_path: &std::path::Path,
) -> Result<ImportExtraction, crate::error::Error> {
    let query = (spec.import_ref_query_fn)()?;
    let Some(path_idx) = query.capture_index_for_name("import.path") else {
        return Ok((Vec::new(), Vec::new(), Vec::new()));
    };
    let alias_idx = query.capture_index_for_name("import.alias");
    let symbol_idx = query.capture_index_for_name("import.symbol");
    let star_idx = query.capture_index_for_name("import.star");
    let call_idx = query.capture_index_for_name("import.call");
    let Some(ref_idx) = query.capture_index_for_name("reference.name") else {
        return Ok((Vec::new(), Vec::new(), Vec::new()));
    };

    let mut query_cursor = tree_sitter::QueryCursor::new();
    let mut matches = query_cursor.matches(query, tree.root_node(), source);

    let mut undecodable_captures: Vec<(crate::model::SourceRange, &'static str)> = Vec::new();
    let decode = |node: tree_sitter::Node| -> Option<&'a str> {
        std::str::from_utf8(&source[node.byte_range()]).ok()
    };

    struct RawImport {
        range: crate::model::SourceRange,
        namespace: Option<(usize, usize)>,
        alias: Option<(usize, usize)>,
        symbol: Option<(usize, usize)>,
        star: bool,
    }
    let mut raw_imports: Vec<RawImport> = Vec::new();
    let mut ref_ranges: Vec<crate::model::SourceRange> = Vec::new();

    while let Some(m) = matches.next() {
        let mut namespace: Option<(usize, usize)> = None;
        let mut alias: Option<(usize, usize)> = None;
        let mut symbol: Option<(usize, usize)> = None;
        let mut star = false;
        let mut rejected = false;
        let mut node: Option<tree_sitter::Node<'a>> = None;

        for capture in m.captures() {
            let idx = capture.index;
            if idx == path_idx {
                let rng = source_range_from_node(&capture.node);
                namespace = Some((rng.byte_start, rng.byte_end));
                node = Some(capture.node);
            } else if let Some(alias_idx) = alias_idx
                && idx == alias_idx
            {
                let rng = source_range_from_node(&capture.node);
                alias = Some((rng.byte_start, rng.byte_end));
            } else if let Some(symbol_idx) = symbol_idx
                && idx == symbol_idx
            {
                let rng = source_range_from_node(&capture.node);
                symbol = Some((rng.byte_start, rng.byte_end));
                if node.is_none() {
                    node = Some(capture.node);
                }
            } else if let Some(star_idx) = star_idx
                && idx == star_idx
            {
                star = true;
            } else if Some(idx) == call_idx {
                match decode(capture.node) {
                    Some(name) => rejected = !import_call_accepted(id, name),
                    None => undecodable_captures
                        .push((source_range_from_node(&capture.node), "the import callee")),
                }
            } else if idx == ref_idx {
                match decode(capture.node) {
                    Some(name) if reference_accepted(id, name) => {
                        ref_ranges.push(source_range_from_node(&capture.node));
                    }
                    Some(_) => {}
                    None => ref_ranges.push(source_range_from_node(&capture.node)),
                }
            }
        }

        if rejected {
            continue;
        }
        if let Some(ns) = namespace {
            let range = source_range_from_node(&node.unwrap_or_else(|| tree.root_node()));
            raw_imports.push(RawImport {
                range,
                namespace: Some(ns),
                alias,
                symbol,
                star,
            });
        } else if symbol_idx.is_some()
            && (symbol.is_some() || star)
            && let Some(capture_node) = node
            && let Some(ns) = resolve_import_path_from_symbol_node(capture_node, source, spec)
        {
            let range = source_range_from_node(&capture_node);
            raw_imports.push(RawImport {
                range,
                namespace: Some(ns),
                alias,
                symbol,
                star,
            });
        }
    }

    let text =
        |(s, e): (usize, usize)| -> Option<&'a str> { std::str::from_utf8(&source[s..e]).ok() };
    let mut diagnostics: Vec<crate::model::Diagnostic> = undecodable_captures
        .into_iter()
        .map(|(range, what)| undecodable(file_path, range, what))
        .collect();
    let mut imports: Vec<crate::model::UnresolvedImport> = Vec::with_capacity(raw_imports.len());
    for r in raw_imports {
        let Some(ns) = r.namespace else {
            continue;
        };
        let Some(specifier) = text(bare_span(source, ns)) else {
            diagnostics.push(undecodable(
                file_path,
                r.range.clone(),
                "the import specifier",
            ));
            continue;
        };
        let alias = match r.alias.map(&text) {
            Some(Some(a)) => Some(a.to_string()),
            Some(None) => {
                diagnostics.push(undecodable(file_path, r.range.clone(), "the import alias"));
                None
            }
            None => None,
        };
        let symbol = match r.symbol.map(&text) {
            Some(Some(s)) => Some(s.to_string()),
            Some(None) => {
                diagnostics.push(undecodable(file_path, r.range.clone(), "the import symbol"));
                None
            }
            None => None,
        };
        imports.push(crate::model::UnresolvedImport {
            import_specifier: specifier.to_string(),
            alias,
            symbol,
            star: r.star,
            range: r.range,
        });
    }

    let mut references: Vec<crate::model::UnresolvedReference> =
        Vec::with_capacity(ref_ranges.len());
    for range in ref_ranges {
        match std::str::from_utf8(&source[range.byte_start..range.byte_end]) {
            Ok(name) => references.push(crate::model::UnresolvedReference {
                name: name.to_string(),
                range,
            }),
            Err(_) => diagnostics.push(undecodable(file_path, range, "the reference name")),
        }
    }

    imports.sort_by_key(|i| i.range.byte_start);
    references.sort_by_key(|r| r.range.byte_start);

    Ok((imports, references, diagnostics))
}

fn import_call_accepted(id: super::LangId, name: &str) -> bool {
    match id {
        super::LangId::Ruby => matches!(name, "require" | "require_relative"),
        super::LangId::JavaScript | super::LangId::TypeScript | super::LangId::Tsx => {
            name == "require"
        }
        _ => true,
    }
}

fn reference_accepted(id: super::LangId, name: &str) -> bool {
    match id {
        super::LangId::Ruby => !matches!(name, "require" | "require_relative"),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use tree_sitter::Parser;

    use crate::model::LangId;

    use super::{bare_span, clean_docstring, field_text, source_range_from_node};

    #[test]
    fn undecodable_docstring_warns_and_keeps_symbol() {
        let source: &[u8] = b"def f():\n    \"\"\"\xff\"\"\"\n    pass\n";
        let mut parser = Parser::new();
        parser
            .set_language(&crate::language::grammar_for(LangId::Python))
            .unwrap();
        let tree = parser.parse(source, None).unwrap();
        let (symbols, diagnostics) = super::extract_with_spec(
            &tree,
            source,
            crate::language::spec_for(LangId::Python),
            std::path::Path::new("<test>"),
        )
        .unwrap();
        assert_eq!(symbols.len(), 1);
        assert_eq!(symbols[0].docstring, None);
        assert!(
            diagnostics
                .iter()
                .any(|d| d.message.contains("docstring is not valid UTF-8")),
            "expected a docstring UTF-8 warning, got {diagnostics:?}"
        );
    }

    #[test]
    fn undecodable_import_specifier_warns() {
        let source: &[u8] = b"#include \"\xff\"\n";
        let mut parser = Parser::new();
        parser
            .set_language(&crate::language::grammar_for(LangId::C))
            .unwrap();
        let tree = parser.parse(source, None).unwrap();
        let (imports, _references, diagnostics) = super::extract_imports_and_references_with_spec(
            LangId::C,
            &tree,
            source,
            crate::language::spec_for(LangId::C),
            std::path::Path::new("<test>"),
        )
        .unwrap();
        assert!(imports.is_empty());
        assert!(
            diagnostics
                .iter()
                .any(|d| d.message.contains("import specifier is not valid UTF-8")),
            "expected an import specifier UTF-8 warning, got {diagnostics:?}"
        );
    }

    #[test]
    fn source_range_tracks_node_positions() {
        let mut parser = Parser::new();
        parser
            .set_language(&crate::language::grammar_for(LangId::JavaScript))
            .unwrap();

        let source = b"function hello(a, b) {}";
        let tree = parser.parse(source, None).unwrap();
        let root = tree.root_node();
        let function = root.named_child(0).unwrap();

        let range = source_range_from_node(&function);
        assert_eq!(range.byte_start, function.start_byte());
        assert_eq!(range.byte_end, function.end_byte());
    }

    #[test]
    fn field_text_extracts_name_field() {
        let mut parser = Parser::new();
        parser
            .set_language(&crate::language::grammar_for(LangId::JavaScript))
            .unwrap();

        let source = b"function hello(a, b) {}";
        let tree = parser.parse(source, None).unwrap();
        let root = tree.root_node();
        let function = root.named_child(0).unwrap();

        let name = field_text(&function, "name", source).unwrap();
        assert_eq!(name, "hello");
    }

    #[test]
    fn name_range_is_the_identifier_inside_the_symbol() {
        for (lang, source, name) in [
            (
                LangId::Python,
                "def greet(value):\n    return value\n",
                "greet",
            ),
            (
                LangId::Rust,
                "fn greet(value: usize) -> usize { value }\n",
                "greet",
            ),
            (
                LangId::C,
                "int greet(int value) { return value; }\n",
                "greet",
            ),
        ] {
            let mut parser = Parser::new();
            parser
                .set_language(&crate::language::grammar_for(lang))
                .unwrap();
            let tree = parser.parse(source, None).unwrap();
            let (symbols, _) = super::extract_with_spec(
                &tree,
                source.as_bytes(),
                crate::language::spec_for(lang),
                std::path::Path::new("<test>"),
            )
            .unwrap();
            let symbol = symbols
                .iter()
                .find(|symbol| symbol.name == name)
                .unwrap_or_else(|| panic!("{lang:?} did not extract {name}"));
            let name_range = symbol.name_range.clone().expect("name range");
            assert!(name_range.byte_start >= symbol.source_range.byte_start);
            assert!(name_range.byte_end <= symbol.source_range.byte_end);
            assert_eq!(&source[name_range.byte_start..name_range.byte_end], name);
        }
    }

    #[test]
    fn bare_span_strips_only_the_wrapping_delimiters() {
        let quoted = b"'react'";
        assert_eq!(bare_span(quoted, (0, quoted.len())), (1, 6));

        let system_header = b"<stdio.h>";
        assert_eq!(bare_span(system_header, (0, system_header.len())), (1, 8));

        let bare = b"json";
        assert_eq!(bare_span(bare, (0, bare.len())), (0, 4));

        // An unterminated literal still loses its opening quote.
        let unterminated = b"'foo";
        assert_eq!(bare_span(unterminated, (0, unterminated.len())), (1, 4));

        // A qualified path that starts with an angle bracket is not a wrap.
        let qualified = b"<T as Trait>::x";
        assert_eq!(
            bare_span(qualified, (0, qualified.len())),
            (0, qualified.len())
        );
    }

    #[test]
    fn clean_docstring_triple_double_quote() {
        assert_eq!(clean_docstring(r#""""hello world""""#), "hello world");
    }

    #[test]
    fn clean_docstring_triple_single_quote() {
        assert_eq!(clean_docstring("'''hello world'''"), "hello world");
    }

    #[test]
    fn clean_docstring_single_double_quote() {
        assert_eq!(clean_docstring(r#""hello world""#), "hello world");
    }

    #[test]
    fn clean_docstring_single_single_quote() {
        assert_eq!(clean_docstring("'hello world'"), "hello world");
    }

    #[test]
    fn clean_docstring_no_quotes() {
        assert_eq!(clean_docstring("some bare text"), "some bare text");
    }

    #[test]
    fn clean_docstring_empty() {
        assert_eq!(clean_docstring(""), "");
    }

    #[test]
    fn clean_docstring_empty_triple() {
        assert_eq!(clean_docstring(r#""""""""#), "");
    }

    #[test]
    fn clean_docstring_leading_whitespace() {
        assert_eq!(clean_docstring(r#"  """  hello  """  "#), "hello");
    }

    #[test]
    fn clean_docstring_multiline_content() {
        assert_eq!(clean_docstring("line1\nline2"), "line1\nline2");
    }

    #[test]
    fn clean_docstring_only_whitespace() {
        let result = clean_docstring("   ");
        assert_eq!(result, "");
    }

    #[test]
    fn clean_docstring_mismatched_quotes() {
        let result = clean_docstring(r#""""hello'"#);
        assert_eq!(result, r#""""hello'"#);
    }
}
