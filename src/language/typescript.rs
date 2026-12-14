use crate::language::DefaultVisibility;
use crate::language::pack::define_language_pack;
use crate::model::LangId;
use crate::model::Visibility;
use std::path::{Path, PathBuf};

fn resolve_ts_import(raw: &str, source_dir: &Path, _project_root: &Path) -> Option<PathBuf> {
    use crate::language::import_resolver::{TS_EXTS, resolve_js_family_import};
    resolve_js_family_import(raw, source_dir, TS_EXTS, &|p| p.is_file())
}

pub(crate) const TS_FAMILY_QUERY: &str = r#"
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
  (type_identifier) @name
) @kind.class

(abstract_class_declaration
  (type_identifier) @name
) @kind.class

(interface_declaration
  (type_identifier) @name
) @kind.interface

(enum_declaration
  (identifier) @name
) @kind.enum

(type_alias_declaration
  (type_identifier) @name
) @kind.type_alias

(method_definition
  "async"? @async
  name: (_) @name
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
      (type_identifier) @name
    ) @kind.class
    (abstract_class_declaration
      (type_identifier) @name
    ) @kind.class
    (interface_declaration
      (type_identifier) @name
    ) @kind.interface
    (enum_declaration
      (identifier) @name
    ) @kind.enum
    (type_alias_declaration
      (type_identifier) @name
    ) @kind.type_alias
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
"#;

pub(crate) const TS_FAMILY_IMPORT_QUERY: &str = r#"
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

pub(crate) const TS_FAMILY_REFERENCE_QUERY: &str = r#"
(call_expression
  function: (identifier) @reference.name)
(call_expression
  function: (member_expression
    property: (property_identifier) @reference.name))
(call_expression
  function: (member_expression
    object: (identifier) @reference.name))
"#;

define_language_pack!(
    spec: TS_SPEC,
    label: "TypeScript",
    lang: LangId::TypeScript,
    grammar: tree_sitter_typescript::LANGUAGE_TYPESCRIPT,
    extensions: ["ts", "cts", "mts"],
    resolver: resolve_ts_import,
    symbols: {
        static: TS_QUERY,
        accessor: ts_query,
        query: TS_FAMILY_QUERY,
    },
    imports_refs: {
        static: TS_IMPORT_REF_QUERY,
        accessor: ts_import_ref_query,
        import: TS_FAMILY_IMPORT_QUERY,
        reference: TS_FAMILY_REFERENCE_QUERY,
    },
    import_statement_kinds: ["import_statement"],
    class_like_parents: ["class_declaration", "class"],
    ancestors: [("export_statement", Visibility::Public)],
    visibility_from_name: None,
    default_visibility: DefaultVisibility::PrivateByDefault,
    doc_comment: Some(crate::language::C_LIKE_DOC_COMMENT),
    fixture: "tests/fixtures/typescript/interfaces.ts",
    snapshot: ts_insta_snapshot,
    tests {
            use crate::model::SymbolKind;


            #[test]
            fn extract_interface() {
                let src = b"interface Foo { bar(): void; }";
                let tree = parse(src);
                let symbols = extract_symbols_for(LangId::TypeScript, &tree, src);
                assert_eq!(symbols.len(), 1);
                assert_eq!(symbols[0].name, "Foo");
                assert!(matches!(symbols[0].kind, SymbolKind::Interface));
            }

            #[test]
            fn extract_type_alias() {
                let src = b"type Point = { x: number; };";
                let tree = parse(src);
                let symbols = extract_symbols_for(LangId::TypeScript, &tree, src);
                assert_eq!(symbols.len(), 1);
                assert_eq!(symbols[0].name, "Point");
                assert!(matches!(symbols[0].kind, SymbolKind::TypeAlias));
            }

            #[test]
            fn extract_enum() {
                let src = b"enum Dir { A, B }";
                let tree = parse(src);
                let symbols = extract_symbols_for(LangId::TypeScript, &tree, src);
                assert_eq!(symbols.len(), 1);
                assert_eq!(symbols[0].name, "Dir");
                assert!(matches!(symbols[0].kind, SymbolKind::Enum));
            }

            #[test]
            fn extract_ts_named_imports() {
                use crate::language::extract_imports_and_references_for;
                let src = b"import { Component, OnInit } from '@angular/core';";
                let tree = parse(src);
                let (imports, _, _) = extract_imports_and_references_for(
                    LangId::TypeScript,
                    &tree,
                    src,
                    &std::path::PathBuf::from("test.ts"),
                );
                let named: Vec<_> = imports.iter().filter(|i| i.symbol.is_some()).collect();
                assert_eq!(named.len(), 2);
                for imp in &named {
                    assert_eq!(imp.import_specifier, "@angular/core");
                }
                assert_eq!(named[0].symbol.as_deref(), Some("Component"));
                assert_eq!(named[1].symbol.as_deref(), Some("OnInit"));
            }

            #[test]
            fn extract_ts_default_import() {
                use crate::language::extract_imports_and_references_for;
                let src = b"import React from 'react';";
                let tree = parse(src);
                let (imports, _, _) = extract_imports_and_references_for(
                    LangId::TypeScript,
                    &tree,
                    src,
                    &std::path::PathBuf::from("test.ts"),
                );
                let named: Vec<_> = imports.iter().filter(|i| i.symbol.is_some()).collect();
                assert_eq!(named.len(), 1);
                assert_eq!(named[0].import_specifier, "react");
                assert_eq!(named[0].symbol.as_deref(), Some("React"));
            }

            #[test]
            fn only_require_is_an_import() {
                use crate::language::extract_imports_and_references_for;
                let src = b"load('utils');\nconst x = require('m');";
                let tree = parse(src);
                let (imports, _, _) = extract_imports_and_references_for(
                    LangId::TypeScript,
                    &tree,
                    src,
                    &std::path::PathBuf::from("test.ts"),
                );
                let specifiers: Vec<&str> = imports
                    .iter()
                    .map(|import| import.import_specifier.as_str())
                    .collect();
                assert_eq!(specifiers, vec!["m"], "a computed call is not an import");
            }

            #[test]
            fn ts_docstring_extraction() {
                let src = b"/** TSDoc comment. */\nfunction documented() {}";
                let tree = parse(src);
                let symbols = extract_symbols_for(LangId::TypeScript, &tree, src);
                let func = symbols.iter().find(|s| s.name == "documented").unwrap();
                assert!(func.docstring.is_some(), "documented should have docstring");
                assert!(func.docstring.as_ref().unwrap().contains("TSDoc comment"));
            }

            fn symbol_names(symbols: &[crate::language::RawSymbol<'_>]) -> Vec<String> {
                symbols.iter().map(|s| s.name.to_string()).collect()
            }

            #[test]
            fn extract_annotated_arrow_function() {
                let src = b"const f: T = () => {};";
                let tree = parse(src);
                let symbols = extract_symbols_for(LangId::TypeScript, &tree, src);
                let found = symbols.iter().find(|s| s.name == "f");
                assert!(found.is_some(), "missing f: {:?}", symbol_names(&symbols));
                let found = found.unwrap();
                assert!(matches!(found.kind, SymbolKind::Function));
                assert_eq!(found.signature.as_deref(), Some("()"));
            }

            #[test]
            fn extract_exported_annotated_arrow_function() {
                let src = b"export const handler: Handler = async () => {};";
                let tree = parse(src);
                let symbols = extract_symbols_for(LangId::TypeScript, &tree, src);
                let found = symbols.iter().find(|s| s.name == "handler");
                assert!(
                    found.is_some(),
                    "missing handler: {:?}",
                    symbol_names(&symbols)
                );
                let found = found.unwrap();
                assert!(matches!(found.kind, SymbolKind::Function));
                assert!(found.is_async);
            }

            #[test]
            fn extract_typed_function_expression() {
                let src = b"const g = function n(): void {};";
                let tree = parse(src);
                let symbols = extract_symbols_for(LangId::TypeScript, &tree, src);
                assert!(
                    symbols.iter().any(|s| s.name == "g"),
                    "missing g: {:?}",
                    symbol_names(&symbols)
                );
                assert!(!symbols.iter().any(|s| s.name == "n"));
            }

            #[test]
            fn ts_bare_import_is_a_miss() {
                let spec = crate::language::spec_for(LangId::TypeScript);
                let dir = std::path::Path::new("/proj/src");
                let root = std::path::Path::new("/proj");
                assert_eq!(
                    (spec.import_path_resolver)("react", dir, root),
                    None,
                    "a bare specifier is a miss, the builder names the external node"
                );
                let resolver = crate::language::import_resolver::make_resolver(LangId::TypeScript);
                assert_eq!(
                    resolver.resolve("react", dir, root),
                    None,
                    "stateless and stateful resolvers agree on a bare miss"
                );
            }

            #[test]
            fn ts_relative_miss_is_none_and_hit_resolves() {
                let project = tempfile::tempdir().unwrap();
                let root = project.path();
                let spec = crate::language::spec_for(LangId::TypeScript);
                let resolver = crate::language::import_resolver::make_resolver(LangId::TypeScript);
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
                std::fs::write(root.join("util.ts"), "export const x = 1;\n").unwrap();
                assert_eq!(
                    (spec.import_path_resolver)("./util", root, root),
                    Some(root.join("util.ts"))
                );
                assert_eq!(
                    resolver.resolve("./util", root, root),
                    Some(root.join("util.ts"))
                );
            }

            #[test]
            fn ts_dotted_basename_resolves() {
                let project = tempfile::tempdir().unwrap();
                let root = project.path();
                std::fs::write(root.join("util.test.ts"), "export const x = 1;\n").unwrap();
                let spec = crate::language::spec_for(LangId::TypeScript);
                assert_eq!(
                    (spec.import_path_resolver)("./util.test", root, root),
                    Some(root.join("util.test.ts")),
                    "extension probing appends so the dotted basename wins"
                );
            }
    },
);
