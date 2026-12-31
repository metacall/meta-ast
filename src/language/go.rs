use crate::input::simplified_path;
use crate::language::pack::define_language_pack;
use crate::language::{DefaultVisibility, DocCommentConfig};
use crate::model::LangId;
use crate::model::Visibility;
use std::path::{Path, PathBuf};

fn resolve_go_import(raw: &str, _source_dir: &Path, project_root: &Path) -> Option<PathBuf> {
    use crate::language::import_resolver::{find_go_module, strip_import_quotes};
    let raw = strip_import_quotes(raw);
    if raw.is_empty() || raw.starts_with('.') {
        // Go modules reject relative imports, so there is no path to build.
        return None;
    }

    let (dir, module_name) = find_go_module(project_root)?;
    let relative = raw
        .strip_prefix(module_name.as_str())
        .filter(|rest| rest.starts_with('/'))?
        .trim_start_matches('/');
    if relative.is_empty() {
        // A package is a directory. One file cannot represent it.
        return None;
    }
    let candidate = dir.join(relative).with_extension("go");
    candidate.is_file().then(|| simplified_path(&candidate))
}

const GO_IMPORT_QUERY_STR: &str = r#"
(import_spec
  name: (_)? @import.alias
  path:     (interpreted_string_literal) @import.path)
"#;

const GO_REFERENCE_QUERY_STR: &str = r#"
(call_expression
  function: (identifier) @reference.name)
(call_expression
  function: (selector_expression
    field: (field_identifier) @reference.name))
(call_expression
  function: (selector_expression
    operand: (identifier) @reference.name))
"#;

define_language_pack!(
    spec: GO_SPEC,
    label: "Go",
    lang: LangId::Go,
    grammar: tree_sitter_go::LANGUAGE,
    extensions: ["go"],
    resolver: resolve_go_import,
    symbols: {
        static: GO_QUERY,
        accessor: go_query,
        query: r#"
(function_declaration
  name: (identifier) @name
  parameters: (parameter_list) @signature
) @kind.function

(method_declaration
  name: (field_identifier) @name
  parameters: (parameter_list) @signature
) @kind.method

(type_declaration
  (type_spec
    name: (type_identifier) @name
    type: (struct_type)
  )
) @kind.struct

(type_declaration
  (type_spec
    name: (type_identifier) @name
    type: (interface_type)
  )
) @kind.interface

(type_declaration
  (type_spec
    name: (type_identifier) @name
    type: [
      (type_identifier)
      (pointer_type)
      (function_type)
      (array_type)
      (slice_type)
      (map_type)
      (channel_type)
      (qualified_type)
      (generic_type)
      (parenthesized_type)
    ]
  )
) @kind.type_alias

(type_declaration
  (type_alias
    name: (type_identifier) @name
  ) @kind.type_alias
)

(const_spec
  (identifier) @name
) @kind.constant

(var_spec
  name: (identifier) @name
) @kind.object
"#,
    },
    imports_refs: {
        static: GO_IMPORT_REF_QUERY,
        accessor: go_import_ref_query,
        import: GO_IMPORT_QUERY_STR,
        reference: GO_REFERENCE_QUERY_STR,
    },
    import_statement_kinds: ["import_declaration"],
    class_like_parents: [],
    ancestors: [],
    visibility_from_name: Some(|name| {
        name.starts_with(|c: char| c.is_uppercase())
            .then_some(Visibility::Public)
    }),
    default_visibility: DefaultVisibility::PrivateByDefault,
    doc_comment: Some(DocCommentConfig {
        line_prefixes: &["//"],
        block_open: None,
        block_close: "",
        strip_continuation_marker: false,
    }),
    fixture: "tests/fixtures/go/methods.go",
    snapshot: go_insta_snapshot,
    tests {
            use crate::model::SymbolKind;


            #[test]
            fn extract_function() {
                let src = b"package main\n\nfunc Hello() {}";
                let tree = parse(src);
                let symbols = extract_symbols_for(LangId::Go, &tree, src);
                assert_eq!(symbols.len(), 1);
                assert_eq!(symbols[0].name, "Hello");
                assert!(matches!(symbols[0].kind, SymbolKind::Function));
            }

            #[test]
            fn extract_struct() {
                let src = b"package main\n\ntype Rect struct {\n\tWidth float64\n}";
                let tree = parse(src);
                let symbols = extract_symbols_for(LangId::Go, &tree, src);
                assert_eq!(symbols.len(), 1);
                assert_eq!(symbols[0].name, "Rect");
                assert!(matches!(symbols[0].kind, SymbolKind::Struct));
            }

            #[test]
            fn extract_method_with_receiver() {
                let src = b"package main\n\nfunc (r *Rect) Area() float64 { return 0 }";
                let tree = parse(src);
                let symbols = extract_symbols_for(LangId::Go, &tree, src);
                assert_eq!(symbols.len(), 1);
                assert_eq!(symbols[0].name, "Area");
                assert!(matches!(symbols[0].kind, SymbolKind::Method));
            }

            #[test]
            fn extract_import_no_alias() {
                use crate::language::extract_imports_and_references_for;
                let src = b"package main\n\nimport \"fmt\"\n";
                let tree = parse(src);
                let (imports, _, _) = extract_imports_and_references_for(
                    LangId::Go,
                    &tree,
                    src,
                    &std::path::PathBuf::from("test.go"),
                );
                assert_eq!(
                    imports.len(),
                    1,
                    "expected 1 import record for non-aliased import"
                );
                assert_eq!(imports[0].import_specifier, "fmt");
                assert!(imports[0].alias.is_none());
            }

            #[test]
            fn extract_aliased_import_no_duplicates() {
                use crate::language::extract_imports_and_references_for;
                let src = b"package main\n\nimport alias \"fmt\"\n";
                let tree = parse(src);
                let (imports, _, _) = extract_imports_and_references_for(
                    LangId::Go,
                    &tree,
                    src,
                    &std::path::PathBuf::from("test.go"),
                );
                assert_eq!(
                    imports.len(),
                    1,
                    "expected 1 import record, not 2 (CR-03 regression check)"
                );
                assert_eq!(imports[0].import_specifier, "fmt");
                assert_eq!(imports[0].alias.as_deref(), Some("alias"));
            }

            #[test]
            fn extract_multiple_named_imports_no_aliases() {
                use crate::language::extract_imports_and_references_for;
                let src = b"package main\n\nimport (\n\t\"fmt\"\n\t\"os\"\n)\n";
                let tree = parse(src);
                let (imports, _, _) = extract_imports_and_references_for(
                    LangId::Go,
                    &tree,
                    src,
                    &std::path::PathBuf::from("test.go"),
                );
                assert_eq!(imports.len(), 2, "expected 2 import records for fmt and os");
                assert_eq!(imports[0].import_specifier, "fmt");
                assert_eq!(imports[1].import_specifier, "os");
            }

            use crate::language::RawSymbol;

            fn name_starts(symbols: &[RawSymbol<'_>]) -> Vec<usize> {
                symbols
                    .iter()
                    .map(|s| s.name_range.as_ref().expect("every symbol keeps a name range").byte_start)
                    .collect()
            }

            #[test]
            fn go_multi_name_var_declaration_keeps_every_name() {
                let src = b"package main\n\nvar A, B, C int\n";
                let tree = parse(src);
                let symbols = extract_symbols_for(LangId::Go, &tree, src);
                assert_eq!(symbols.len(), 3, "one symbol per name: {symbols:?}");
                let names: Vec<_> = symbols.iter().map(|s| s.name.to_string()).collect();
                assert_eq!(names, vec!["A", "B", "C"]);
                for symbol in &symbols {
                    assert_eq!(
                        symbol.kind,
                        SymbolKind::Object,
                        "var declares objects: {:?}",
                        symbol.kind
                    );
                }
                let mut starts = name_starts(&symbols);
                starts.sort_unstable();
                starts.dedup();
                assert_eq!(starts.len(), 3, "name ranges must be distinct");
            }

            #[test]
            fn go_multi_name_const_declaration_keeps_every_name() {
                let src = b"package main\n\nconst D, E = 1, 2\n";
                let tree = parse(src);
                let symbols = extract_symbols_for(LangId::Go, &tree, src);
                assert_eq!(symbols.len(), 2, "one symbol per name: {symbols:?}");
                let names: Vec<_> = symbols.iter().map(|s| s.name.to_string()).collect();
                assert_eq!(names, vec!["D", "E"]);
                for symbol in &symbols {
                    assert_eq!(
                        symbol.kind,
                        SymbolKind::Constant,
                        "const declares constants: {:?}",
                        symbol.kind
                    );
                }
                let mut starts = name_starts(&symbols);
                starts.sort_unstable();
                starts.dedup();
                assert_eq!(starts.len(), 2, "name ranges must be distinct");
            }

            #[test]
            fn go_multi_name_declarations_do_not_capture_rhs_identifiers() {
                let src = b"package main\n\nconst (\n\tA = iota\n\tB\n)\n\nconst C, D = X, Y\n";
                let tree = parse(src);
                let symbols = extract_symbols_for(LangId::Go, &tree, src);
                let names: Vec<_> = symbols.iter().map(|s| s.name.to_string()).collect();
                assert_eq!(
                    names,
                    vec!["A", "B", "C", "D"],
                    "only the declared names, never iota or the values: {names:?}"
                );
            }

            #[test]
            fn go_multi_name_var_declaration_keeps_visibility_per_name() {
                let src = b"package main\n\nvar A, b int\n";
                let tree = parse(src);
                let symbols = extract_symbols_for(LangId::Go, &tree, src);
                assert_eq!(symbols.len(), 2, "one symbol per name: {symbols:?}");
                let exported = symbols.iter().find(|s| s.name == "A").expect("A");
                let unexported = symbols.iter().find(|s| s.name == "b").expect("b");
                assert_eq!(
                    exported.visibility,
                    Some(crate::model::Visibility::Public),
                    "A is exported"
                );
                assert_eq!(unexported.visibility, None, "b is not exported");
            }

            #[test]
            fn go_docstring_extraction() {
                let src = b"package main\n\n// Godoc comment.\nfunc Documented() {}";
                let tree = parse(src);
                let symbols = extract_symbols_for(LangId::Go, &tree, src);
                let func = symbols.iter().find(|s| s.name == "Documented").unwrap();
                assert!(func.docstring.is_some(), "Documented should have docstring");
                assert!(func.docstring.as_ref().unwrap().contains("Godoc comment"));
            }

            #[test]
            fn go_type_alias_is_extracted() {
                // A file whose only declarations are aliases must still yield one
                // type_alias symbol per alias, next to the struct beside them.
                let src = b"package aliases\n\ntype UserID = string\n\ntype Row = []string\n\ntype IntPair = Pair[int, int]\n\ntype Pair[K comparable, V any] struct {\n\tKey K\n\tVal V\n}\n";
                let tree = parse(src);
                let symbols = extract_symbols_for(LangId::Go, &tree, src);
                assert_eq!(
                    symbols.len(),
                    4,
                    "three aliases and one struct: {symbols:?}"
                );
                let names: Vec<_> = symbols.iter().map(|s| s.name.to_string()).collect();
                assert_eq!(names, vec!["UserID", "Row", "IntPair", "Pair"]);
                for symbol in &symbols[..3] {
                    assert_eq!(
                        symbol.kind,
                        SymbolKind::TypeAlias,
                        "an alias declares a type alias: {:?}",
                        symbol.kind
                    );
                }
                assert_eq!(
                    symbols[3].kind,
                    SymbolKind::Struct,
                    "the generic struct keeps its struct kind: {:?}",
                    symbols[3].kind
                );
                let mut starts = name_starts(&symbols);
                starts.sort_unstable();
                starts.dedup();
                assert_eq!(starts.len(), 4, "name ranges must be distinct");
            }

            #[test]
            fn go_defined_type_forms_are_extracted() {
                // #163: a defined type over a qualified name, a generic instantiation or a
                // parenthesized type fell through the type_spec alternation, while struct
                // and interface declarations kept their own kinds.
                let src = b"package forms\n\nimport \"github.com/google/uuid\"\n\ntype OrderID uuid.UUID\n\ntype ItemList List[Item]\n\ntype Wrapped (int)\n\ntype ItemID string\n\ntype Record struct {\n\tID OrderID\n}\n\ntype Describer interface {\n\tDescribe() string\n}\n";
                let tree = parse(src);
                let symbols = extract_symbols_for(LangId::Go, &tree, src);
                assert_eq!(
                    symbols.len(),
                    6,
                    "one symbol per defined type, no duplicates: {symbols:?}"
                );
                for name in ["OrderID", "ItemList", "Wrapped", "ItemID"] {
                    let symbol = symbols.iter().find(|s| s.name == name).expect(name);
                    assert_eq!(
                        symbol.kind,
                        SymbolKind::TypeAlias,
                        "{name} is a defined type and must be a type alias: {:?}",
                        symbol.kind
                    );
                }
                let record = symbols.iter().find(|s| s.name == "Record").expect("Record");
                assert_eq!(record.kind, SymbolKind::Struct, "struct keeps its kind");
                let describer = symbols
                    .iter()
                    .find(|s| s.name == "Describer")
                    .expect("Describer");
                assert_eq!(
                    describer.kind,
                    SymbolKind::Interface,
                    "interface keeps its kind"
                );
            }

            #[test]
            fn go_type_alias_forms_are_extracted() {
                let src = b"package forms\n\nimport \"time\"\n\n// Plain doc.\ntype Plain = string\n\ntype (\n\t// First block doc.\n\thidden = string\n\t// Second block doc.\n\tAlpha = int\n)\n\ntype Imported = time.Time\n\ntype Chain = Plain\n\ntype Generic[T comparable] = map[T]struct{}\n\ntype Anon = struct {\n\tN int\n}\n\nfunc scoped() {\n\ttype Local = int\n\t_ = Local(0)\n}\n";
                let tree = parse(src);
                let symbols = extract_symbols_for(LangId::Go, &tree, src);
                assert_eq!(
                    symbols.len(),
                    9,
                    "eight aliases and scoped func, no duplicates or spurious symbols: {symbols:?}"
                );
                let aliases: Vec<_> = symbols
                    .iter()
                    .filter(|s| s.kind == SymbolKind::TypeAlias)
                    .collect();
                let alias_names: Vec<_> = aliases.iter().map(|s| s.name.to_string()).collect();
                assert_eq!(
                    alias_names,
                    vec![
                        "Plain", "hidden", "Alpha", "Imported", "Chain", "Generic", "Anon", "Local"
                    ],
                    "every alias form must be extracted in source order: {symbols:?}"
                );

                let plain = aliases.iter().find(|s| s.name == "Plain").unwrap();
                assert_eq!(plain.visibility, Some(crate::model::Visibility::Public));
                assert_eq!(plain.docstring.as_deref(), Some("Plain doc."));

                let hidden = aliases.iter().find(|s| s.name == "hidden").unwrap();
                let alpha = aliases.iter().find(|s| s.name == "Alpha").unwrap();
                assert_ne!(
                    hidden.source_range.byte_start, alpha.source_range.byte_start,
                    "grouped aliases must keep their own source ranges"
                );
                assert_eq!(hidden.docstring.as_deref(), Some("First block doc."));
                assert_eq!(alpha.docstring.as_deref(), Some("Second block doc."));
                assert_eq!(hidden.visibility, None);
                assert_eq!(alpha.visibility, Some(crate::model::Visibility::Public));
            }
    },
);
