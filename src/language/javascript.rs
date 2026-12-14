use crate::language::DefaultVisibility;
use crate::language::pack::define_language_pack;
use crate::model::LangId;
use crate::model::Visibility;
use std::path::{Path, PathBuf};

fn resolve_js_import(raw: &str, source_dir: &Path, _project_root: &Path) -> Option<PathBuf> {
    use crate::language::import_resolver::{JS_EXTS, resolve_js_family_import};
    resolve_js_family_import(raw, source_dir, JS_EXTS, &|p| p.is_file())
}

const JS_IMPORT_QUERY_STR: &str = r#"
(import_statement
  source: (string) @import.path)
(import_statement
  (import_clause
    (named_imports
      (import_specifier
        name: (identifier) @import.symbol
        alias: (identifier)? @import.alias))))
(import_statement
  (import_clause
    (identifier) @import.symbol))
(import_statement
  (import_clause
    (namespace_import
      (identifier) @import.symbol)))
(call_expression
  function: (identifier) @import.call
  arguments: (arguments . (string) @import.path .))
"#;

const JS_REFERENCE_QUERY_STR: &str = crate::language::typescript::TS_FAMILY_REFERENCE_QUERY;

define_language_pack!(
    spec: JS_SPEC,
    label: "JavaScript",
    lang: LangId::JavaScript,
    grammar: tree_sitter_javascript::LANGUAGE,
    extensions: ["js", "mjs", "cjs"],
    resolver: resolve_js_import,
    symbols: {
        static: JS_QUERY,
        accessor: js_query,
        query: r#"
(function_declaration
  "async"? @async
  name: (identifier) @name
  parameters: (formal_parameters) @signature
) @kind.function

(generator_function_declaration
  "async"? @async
  name: (identifier) @name
  parameters: (formal_parameters) @signature
) @kind.function

(class_declaration
  name: (identifier) @name
) @kind.class

(method_definition
  "async"? @async
  name: [
    (property_identifier)
    (identifier)
  ] @name
  parameters: (formal_parameters) @signature
) @kind.method

(export_statement
  [
    (function_declaration
      "async"? @async
      name: (identifier) @name
      parameters: (formal_parameters) @signature
    ) @kind.function
    (class_declaration
      name: (identifier) @name
    ) @kind.class
  ]
)

(variable_declarator
  name: (identifier) @name
  value: (arrow_function
    "async"? @async
    [
      parameter: (identifier)
      parameters: (formal_parameters)
    ] @signature)
) @kind.function

(variable_declarator
  name: (identifier) @name
  value: (function_expression
    "async"? @async
    parameters: (formal_parameters) @signature)
) @kind.function
"#,
    },
    imports_refs: {
        static: JS_IMPORT_REF_QUERY,
        accessor: js_import_ref_query,
        import: JS_IMPORT_QUERY_STR,
        reference: JS_REFERENCE_QUERY_STR,
    },
    import_statement_kinds: ["import_statement"],
    class_like_parents: ["class_declaration", "class"],
    ancestors: [("export_statement", Visibility::Public)],
    visibility_from_name: None,
    default_visibility: DefaultVisibility::PrivateByDefault,
    doc_comment: Some(crate::language::C_LIKE_DOC_COMMENT),
    fixture: "tests/fixtures/javascript/functions.js",
    snapshot: js_insta_snapshot,
    tests {
            use crate::model::{SymbolKind, Visibility};


            #[test]
            fn extract_function_declaration() {
                let src = b"function hello() {}";
                let tree = parse(src);
                let symbols = extract_symbols_for(LangId::JavaScript, &tree, src);
                assert_eq!(symbols.len(), 1);
                assert_eq!(symbols[0].name, "hello");
                assert!(matches!(symbols[0].kind, SymbolKind::Function));
            }

            #[test]
            fn extract_async_function() {
                let src = b"async function fetch() {}";
                let tree = parse(src);
                let symbols = extract_symbols_for(LangId::JavaScript, &tree, src);
                assert_eq!(symbols.len(), 1);
                assert!(symbols[0].is_async);
            }

            #[test]
            fn extract_class_and_methods() {
                let src = b"class Foo {\n  constructor() {}\n  bar() {}\n}";
                let tree = parse(src);
                let symbols = extract_symbols_for(LangId::JavaScript, &tree, src);
                let class = symbols.iter().find(|s| s.name == "Foo").unwrap();
                assert!(matches!(class.kind, SymbolKind::Class));
                let methods: Vec<_> = symbols
                    .iter()
                    .filter(|s| matches!(s.kind, SymbolKind::Method))
                    .collect();
                assert_eq!(methods.len(), 2);
            }

            #[test]
            fn extract_exported_class() {
                let src = b"export class Foo { bar() {} }";
                let tree = parse(src);
                let symbols = extract_symbols_for(LangId::JavaScript, &tree, src);
                let class = symbols.iter().find(|s| s.name == "Foo").unwrap();
                assert_eq!(class.visibility, Some(Visibility::Public));
            }

            #[test]
            fn extract_named_imports() {
                use crate::language::extract_imports_and_references_for;
                let src = b"import { foo, bar } from 'utils';";
                let tree = parse(src);
                let (imports, _, _) = extract_imports_and_references_for(
                    LangId::JavaScript,
                    &tree,
                    src,
                    &std::path::PathBuf::from("test.js"),
                );
                let named: Vec<_> = imports.iter().filter(|i| i.symbol.is_some()).collect();
                assert_eq!(
                    named.len(),
                    2,
                    "expected 2 named import records for foo and bar"
                );
                for imp in &named {
                    assert_eq!(imp.import_specifier, "utils");
                }
                assert_eq!(named[0].symbol.as_deref(), Some("foo"));
                assert_eq!(named[1].symbol.as_deref(), Some("bar"));
            }

            #[test]
            fn extract_default_import() {
                use crate::language::extract_imports_and_references_for;
                let src = b"import React from 'react';";
                let tree = parse(src);
                let (imports, _, _) = extract_imports_and_references_for(
                    LangId::JavaScript,
                    &tree,
                    src,
                    &std::path::PathBuf::from("test.js"),
                );
                let named: Vec<_> = imports.iter().filter(|i| i.symbol.is_some()).collect();
                assert_eq!(named.len(), 1);
                assert_eq!(named[0].import_specifier, "react");
                assert_eq!(named[0].symbol.as_deref(), Some("React"));
            }

            #[test]
            fn extract_side_effect_import() {
                use crate::language::extract_imports_and_references_for;
                let src = b"import 'styles.css';";
                let tree = parse(src);
                let (imports, _, _) = extract_imports_and_references_for(
                    LangId::JavaScript,
                    &tree,
                    src,
                    &std::path::PathBuf::from("test.js"),
                );
                assert_eq!(imports.len(), 1);
                assert_eq!(imports[0].import_specifier, "styles.css");
                assert!(imports[0].symbol.is_none());
            }

            #[test]
            fn only_require_is_an_import() {
                use crate::language::extract_imports_and_references_for;
                let src = b"load('utils');\nconst x = require('m');";
                let tree = parse(src);
                let (imports, _, _) = extract_imports_and_references_for(
                    LangId::JavaScript,
                    &tree,
                    src,
                    &std::path::PathBuf::from("test.js"),
                );
                let specifiers: Vec<&str> = imports
                    .iter()
                    .map(|import| import.import_specifier.as_str())
                    .collect();
                assert_eq!(specifiers, vec!["m"], "a computed call is not an import");
            }

            #[test]
            fn js_docstring_extraction() {
                let src = b"/** JSDoc comment. */\nfunction documented() {}";
                let tree = parse(src);
                let symbols = extract_symbols_for(LangId::JavaScript, &tree, src);
                let func = symbols.iter().find(|s| s.name == "documented").unwrap();
                assert!(func.docstring.is_some(), "documented should have docstring");
                assert!(func.docstring.as_ref().unwrap().contains("JSDoc comment"));
            }

            fn symbol_names(symbols: &[crate::language::RawSymbol<'_>]) -> Vec<String> {
                symbols.iter().map(|s| s.name.to_string()).collect()
            }

            #[test]
            fn extract_arrow_function_assigned_to_const() {
                let src = b"const compute = (a, b) => a + b;";
                let tree = parse(src);
                let symbols = extract_symbols_for(LangId::JavaScript, &tree, src);
                let found = symbols.iter().find(|s| s.name == "compute");
                assert!(
                    found.is_some(),
                    "missing compute: {:?}",
                    symbol_names(&symbols)
                );
                let found = found.unwrap();
                assert!(matches!(found.kind, SymbolKind::Function));
                assert_eq!(found.signature.as_deref(), Some("(a, b)"));
            }

            #[test]
            fn extract_exported_async_arrow_function() {
                let src = b"export const handler = async () => {};";
                let tree = parse(src);
                let symbols = extract_symbols_for(LangId::JavaScript, &tree, src);
                let found = symbols.iter().find(|s| s.name == "handler");
                assert!(
                    found.is_some(),
                    "missing handler: {:?}",
                    symbol_names(&symbols)
                );
                let found = found.unwrap();
                assert!(matches!(found.kind, SymbolKind::Function));
                assert!(found.is_async);
                assert_eq!(found.visibility, Some(Visibility::Public));
            }

            #[test]
            fn extract_function_expression_assigned_to_const() {
                let src = b"const greet = function inner(x) { return x; };";
                let tree = parse(src);
                let symbols = extract_symbols_for(LangId::JavaScript, &tree, src);
                let found = symbols.iter().find(|s| s.name == "greet");
                assert!(
                    found.is_some(),
                    "missing greet: {:?}",
                    symbol_names(&symbols)
                );
                assert!(!symbols.iter().any(|s| s.name == "inner"));
                assert_eq!(found.unwrap().signature.as_deref(), Some("(x)"));
            }

            #[test]
            fn js_bare_import_is_a_miss() {
                let spec = crate::language::spec_for(LangId::JavaScript);
                let dir = std::path::Path::new("/proj/src");
                let root = std::path::Path::new("/proj");
                assert_eq!(
                    (spec.import_path_resolver)("react", dir, root),
                    None,
                    "a bare specifier is a miss, the builder names the external node"
                );
                let resolver = crate::language::import_resolver::make_resolver(LangId::JavaScript);
                assert_eq!(
                    resolver.resolve("react", dir, root),
                    None,
                    "stateless and stateful resolvers agree on a bare miss"
                );
            }

            #[test]
            fn js_relative_miss_is_none_and_hit_resolves() {
                let project = tempfile::tempdir().unwrap();
                let root = project.path();
                let spec = crate::language::spec_for(LangId::JavaScript);
                let resolver = crate::language::import_resolver::make_resolver(LangId::JavaScript);
                assert_eq!(
                    (spec.import_path_resolver)("./does-not-exist", root, root),
                    None,
                    "a missing relative file is a miss"
                );
                assert_eq!(
                    resolver.resolve("./does-not-exist", root, root),
                    None,
                    "stateless and stateful resolvers agree on a relative miss"
                );
                std::fs::write(root.join("util.js"), "export const x = 1;\n").unwrap();
                assert_eq!(
                    (spec.import_path_resolver)("./util", root, root),
                    Some(root.join("util.js"))
                );
                assert_eq!(
                    resolver.resolve("./util", root, root),
                    Some(root.join("util.js"))
                );
            }

            #[test]
            fn js_dotted_basename_resolves() {
                let project = tempfile::tempdir().unwrap();
                let root = project.path();
                std::fs::write(root.join("util.test.js"), "export const x = 1;\n").unwrap();
                let spec = crate::language::spec_for(LangId::JavaScript);
                assert_eq!(
                    (spec.import_path_resolver)("./util.test", root, root),
                    Some(root.join("util.test.js")),
                    "extension probing appends so the dotted basename wins"
                );
            }
    },
);
