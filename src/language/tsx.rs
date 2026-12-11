use crate::language::DefaultVisibility;
use crate::language::LangId;
use crate::language::pack::define_language_pack;
use crate::language::typescript::{
    TS_FAMILY_IMPORT_QUERY, TS_FAMILY_QUERY, TS_FAMILY_REFERENCE_QUERY,
};
use crate::model::Visibility;
use std::path::{Path, PathBuf};

fn resolve_tsx_import(raw: &str, source_dir: &Path, _project_root: &Path) -> Option<PathBuf> {
    use crate::language::import_resolver::{TS_EXTS, resolve_js_family_import};
    // Bare specifiers miss, the builder names the external node.
    // Relative paths resolve only when the file exists.
    resolve_js_family_import(raw, source_dir, TS_EXTS, &|p| p.is_file())
}

define_language_pack!(
    spec: TSX_SPEC,
    label: "TSX",
    lang: LangId::Tsx,
    grammar: tree_sitter_typescript::LANGUAGE_TSX,
    extensions: ["tsx"],
    resolver: resolve_tsx_import,
    symbols: {
        static: TSX_QUERY,
        accessor: tsx_query,
        query: TS_FAMILY_QUERY,
    },
    imports_refs: {
        static: TSX_IMPORT_REF_QUERY,
        accessor: tsx_import_ref_query,
        import: TS_FAMILY_IMPORT_QUERY,
        reference: TS_FAMILY_REFERENCE_QUERY,
    },
    import_statement_kinds: ["import_statement"],
    class_like_parents: ["class_declaration", "class"],
    ancestors: [("export_statement", Visibility::Public)],
    visibility_from_name: None,
    default_visibility: DefaultVisibility::PrivateByDefault,
    doc_comment: Some(crate::language::C_LIKE_DOC_COMMENT),
    fixture: "tests/fixtures/tsx/components.tsx",
    snapshot: tsx_insta_snapshot,
    tests {
            use crate::model::{SymbolKind, Visibility};


            #[test]
            fn extract_tsx_function() {
                let src = b"function App(): JSX.Element { return <div/>; }";
                let tree = parse(src);
                let symbols = extract_symbols_for(LangId::Tsx, &tree, src);
                assert_eq!(symbols.len(), 1);
                assert_eq!(symbols[0].name, "App");
                assert!(matches!(symbols[0].kind, SymbolKind::Function));
            }

            #[test]
            fn extract_tsx_exported_class() {
                let src = b"export class Foo extends React.Component { render() { return <div/>; } }";
                let tree = parse(src);
                let symbols = extract_symbols_for(LangId::Tsx, &tree, src);
                let class = symbols.iter().find(|s| s.name == "Foo").unwrap();
                assert!(matches!(class.kind, SymbolKind::Class));
                assert_eq!(class.visibility, Some(Visibility::Public));
            }

            #[test]
            fn tsx_docstring_extraction() {
                let src = b"/** Component doc. */\nfunction App() {}";
                let tree = parse(src);
                let symbols = extract_symbols_for(LangId::Tsx, &tree, src);
                let func = symbols.iter().find(|s| s.name == "App").unwrap();
                assert!(func.docstring.is_some(), "App should have docstring");
                assert!(func.docstring.as_ref().unwrap().contains("Component doc"));
            }


            #[test]
            fn tsx_bare_import_is_a_miss() {
                use crate::language::LangId;
                let spec = crate::language::spec_for(LangId::Tsx);
                let out = (spec.import_path_resolver)(
                    "react",
                    std::path::Path::new("/proj/src"),
                    std::path::Path::new("/proj"),
                );
                assert_eq!(
                    out, None,
                    "a bare specifier is a miss, the builder names the external node"
                );
                let resolver = crate::language::import_resolver::make_resolver(LangId::Tsx);
                assert_eq!(
                    resolver.resolve(
                        "react",
                        std::path::Path::new("/proj/src"),
                        std::path::Path::new("/proj")
                    ),
                    None,
                    "stateless and stateful resolvers agree on a bare miss"
                );
            }

            #[test]
            fn tsx_relative_miss_is_none_and_hit_resolves() {
                use crate::language::LangId;
                let project = tempfile::tempdir().unwrap();
                let root = project.path();
                let spec = crate::language::spec_for(LangId::Tsx);
                let resolver = crate::language::import_resolver::make_resolver(LangId::Tsx);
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
                std::fs::write(root.join("comp.tsx"), "export const x = 1;\n").unwrap();
                assert_eq!(
                    (spec.import_path_resolver)("./comp", root, root),
                    Some(root.join("comp.tsx"))
                );
                assert_eq!(
                    resolver.resolve("./comp", root, root),
                    Some(root.join("comp.tsx"))
                );
            }

            #[test]
            fn tsx_dotted_basename_resolves() {
                use crate::language::LangId;
                let project = tempfile::tempdir().unwrap();
                let root = project.path();
                std::fs::write(root.join("comp.test.tsx"), "export const x = 1;\n").unwrap();
                let spec = crate::language::spec_for(LangId::Tsx);
                assert_eq!(
                    (spec.import_path_resolver)("./comp.test", root, root),
                    Some(root.join("comp.test.tsx")),
                    "extension probing appends so the dotted basename wins"
                );
            }
    },
);
