//! Ruby language pack: symbol, import, and reference extraction.
//!
//! Resolves Ruby symbols from `method`, `singleton_method`, `class`,
//! `module`, and constant `assignment` nodes. Resolves `require` and
//! `require_relative` call imports and bare-call references.
//!
//! `require` names resolve against the project `lib/` and `app/`
//! directories, then the source directory. A gem-like name that resolves
//! nowhere is returned as-is so the graph builder creates an external node.
//! `require_relative` names resolve against the source directory only.
//!
//! Documented limitations:
//! - `=begin...=end` block comments are not treated as docstrings.
//! - `attr_reader`, `alias`, `include`, and `extend` are not handled.
//! - Extension-less `Gemfile` and `Rakefile` are not detected.

use crate::input::simplified_path;
use crate::language::pack::define_language_pack;
use crate::language::{DefaultVisibility, DocCommentConfig};
use crate::model::LangId;
use std::path::{Component, Path, PathBuf};

fn resolve_ruby_candidate(path: PathBuf) -> Option<PathBuf> {
    if path.is_file() {
        return Some(simplified_path(&path));
    }
    let rb = path.with_extension("rb");
    if rb.is_file() {
        return Some(simplified_path(&rb));
    }
    let so = path.with_extension("so");
    if so.is_file() {
        return Some(simplified_path(&so));
    }
    None
}

/// Join a relative `require_relative` specifier onto its source directory,
/// folding the specifier's own `.`/`..` components lexically.
///
/// `..` pops the trailing component whenever that component is `Normal`, so a
/// specifier climbs through `source_dir`'s path segments the way
/// `std::fs::canonicalize` would, but without touching the file system (which
/// preserves the macOS `/var` -> `/private/var` overlay parity `canonicalize`
/// breaks). Nothing clamps the climb at `source_dir` or `project_root`: a `..`
/// stops only at a non-`Normal` boundary — a root, a leading `.`/`..`, or an
/// empty path — where it is pushed literally instead. A specifier with enough
/// `..` therefore climbs out of the project tree, where it matches no
/// discovered file and so contributes no import edge.
///
/// Folding is what lets a resolved require match a discovered file: `Path`
/// equality folds an interior `.` but never a `..`, so an unfolded `..` would
/// make the graph builder's path lookup miss and misfile the import as an
/// external node. The loop keeps the lexical form discovery produced for
/// `source_dir` (for example a leading `./` under a relative root), so the
/// folded result lines up with the discovered file paths.
fn join_relative(source_dir: &Path, raw: &str) -> PathBuf {
    let mut out = source_dir.to_path_buf();
    for component in Path::new(raw).components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir
                if matches!(out.components().next_back(), Some(Component::Normal(_))) =>
            {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn resolve_ruby_import(raw: &str, source_dir: &Path, project_root: &Path) -> Option<PathBuf> {
    let raw = raw.trim_matches(|c| c == '"' || c == '\'');
    if raw.is_empty() {
        return None;
    }

    if raw.starts_with('.') {
        return resolve_ruby_candidate(join_relative(source_dir, raw));
    }

    for base in [
        project_root.join("lib"),
        project_root.join("app"),
        source_dir.to_path_buf(),
    ] {
        if let Some(path) = resolve_ruby_candidate(base.join(raw)) {
            return Some(path);
        }
    }

    Some(PathBuf::from(raw))
}

const RUBY_IMPORT_QUERY_STR: &str = r#"
(call
  method: (identifier) @import.call
  arguments: (argument_list . (string) @import.path .))
"#;

const RUBY_REFERENCE_QUERY_STR: &str = r#"
(call
  method: (identifier) @reference.name)
(call
  receiver: (constant) @reference.name)
(call
  receiver: (scope_resolution) @reference.name)
(scope_resolution
  name: (constant) @reference.name)
"#;

define_language_pack!(
    spec: RUBY_SPEC,
    label: "Ruby",
    lang: LangId::Ruby,
    grammar: tree_sitter_ruby::LANGUAGE,
    extensions: ["rb", "gemspec"],
    resolver: resolve_ruby_import,
    symbols: {
        static: RUBY_QUERY,
        accessor: ruby_query,
        query: r#"
(method
  name: (identifier) @name
  parameters: (method_parameters)? @signature
) @kind.function

(singleton_method
  name: (identifier) @name
  parameters: (method_parameters)? @signature
) @kind.method

(class
  name: (constant) @name
) @kind.class

(module
  name: (constant) @name
) @kind.module

(assignment
  left: (constant) @name
) @kind.constant
"#,
    },
    imports_refs: {
        static: RUBY_IMPORT_REF_QUERY,
        accessor: ruby_import_ref_query,
        import: RUBY_IMPORT_QUERY_STR,
        reference: RUBY_REFERENCE_QUERY_STR,
    },
    import_statement_kinds: [],
    class_like_parents: ["class", "module"],
    ancestors: [],
    visibility_from_name: None,
    default_visibility: DefaultVisibility::PublicByDefault,
    doc_comment: Some(DocCommentConfig {
        line_prefixes: &["#"],
        block_open: None,
        block_close: "",
        strip_continuation_marker: false,
    }),
    fixture: "tests/fixtures/ruby/classes_and_modules.rb",
    snapshot: ruby_insta_snapshot,
    tests {
        use crate::language::extract_imports_and_references_for;
            use crate::model::SymbolKind;
            use std::path::PathBuf;


            #[test]
            fn ruby_grammar_loads() {
                let _ = grammar_for(LangId::Ruby);
            }

            #[test]
            fn extract_method_with_signature() {
                let src = b"def greet(name)\n  \"hi #{name}\"\nend";
                let tree = parse(src);
                let symbols = extract_symbols_for(LangId::Ruby, &tree, src);
                assert_eq!(symbols.len(), 1);
                assert_eq!(symbols[0].name, "greet");
                assert!(matches!(symbols[0].kind, SymbolKind::Function));
                assert!(symbols[0].signature.as_deref().unwrap().contains("(name)"));
            }

            #[test]
            fn extract_singleton_method() {
                let src = b"class Calc\n  def self.square(x)\n    x * x\n  end\nend";
                let tree = parse(src);
                let symbols = extract_symbols_for(LangId::Ruby, &tree, src);
                let square = symbols.iter().find(|s| s.name == "square").unwrap();
                assert!(matches!(square.kind, SymbolKind::Method));
            }

            #[test]
            fn require_is_the_only_import_and_never_a_reference() {
                use crate::language::extract_imports_and_references_for;
                let src = b"helper(\"x\")\nrequire \"y\"\nrequire_relative \"z\"\n";
                let tree = parse(src);
                let (imports, references, _) = extract_imports_and_references_for(
                    LangId::Ruby,
                    &tree,
                    src,
                    &std::path::PathBuf::from("test.rb"),
                );
                let specifiers: Vec<&str> = imports
                    .iter()
                    .map(|import| import.import_specifier.as_str())
                    .collect();
                assert_eq!(specifiers, vec!["y", "z"], "only the loaders are imports");
                assert!(
                    references
                        .iter()
                        .all(|reference| !reference.name.starts_with("require")),
                    "the loader call is not a reference: {references:?}"
                );
            }

            #[test]
            fn extract_class_and_module() {
                let src = b"module Util\n  class Helper\n  end\nend";
                let tree = parse(src);
                let symbols = extract_symbols_for(LangId::Ruby, &tree, src);
                let util = symbols.iter().find(|s| s.name == "Util").unwrap();
                assert!(matches!(util.kind, SymbolKind::Module));
                let helper = symbols.iter().find(|s| s.name == "Helper").unwrap();
                assert!(matches!(helper.kind, SymbolKind::Class));
            }

            #[test]
            fn extract_method_promoted_inside_class() {
                let src = b"class Foo\n  def bar\n  end\nend";
                let tree = parse(src);
                let symbols = extract_symbols_for(LangId::Ruby, &tree, src);
                let bar = symbols.iter().find(|s| s.name == "bar").unwrap();
                assert!(matches!(bar.kind, SymbolKind::Method));
            }

            #[test]
            fn extract_constant_assignment() {
                let src = b"MAX_SIZE = 1024";
                let tree = parse(src);
                let symbols = extract_symbols_for(LangId::Ruby, &tree, src);
                assert_eq!(symbols.len(), 1);
                assert_eq!(symbols[0].name, "MAX_SIZE");
                assert!(matches!(symbols[0].kind, SymbolKind::Constant));
            }

            #[test]
            fn extract_docstring_from_comment() {
                let src = b"# Adds two numbers.\ndef add(a, b)\n  a + b\nend";
                let tree = parse(src);
                let symbols = extract_symbols_for(LangId::Ruby, &tree, src);
                let add = symbols.iter().find(|s| s.name == "add").unwrap();
                assert!(
                    add.docstring
                        .as_deref()
                        .unwrap()
                        .contains("Adds two numbers.")
                );
            }

            #[test]
            fn extract_require_import() {
                let src = b"require 'json'";
                let tree = parse(src);
                let (imports, _, _) =
                    extract_imports_and_references_for(LangId::Ruby, &tree, src, &PathBuf::from("test.rb"));
                assert_eq!(imports.len(), 1);
                assert_eq!(imports[0].import_specifier, "json");
                assert!(imports[0].symbol.is_none());
            }

            #[test]
            fn extract_require_relative_import() {
                let src = b"require_relative './helper'";
                let tree = parse(src);
                let (imports, _, _) =
                    extract_imports_and_references_for(LangId::Ruby, &tree, src, &PathBuf::from("test.rb"));
                assert_eq!(imports.len(), 1);
                assert_eq!(imports[0].import_specifier, "./helper");
            }

            #[test]
            fn require_calls_do_not_leak_as_references() {
                let src = b"require 'json'\nputs 'hi'";
                let tree = parse(src);
                let (imports, references, _) =
                    extract_imports_and_references_for(LangId::Ruby, &tree, src, &PathBuf::from("test.rb"));
                assert_eq!(imports.len(), 1);
                assert!(references.iter().any(|r| r.name == "puts"));
                assert!(!references.iter().any(|r| r.name == "require"));
            }

            #[test]
            fn extract_bare_call_reference() {
                let src = b"calc_total(items)";
                let tree = parse(src);
                let (_, references, _) =
                    extract_imports_and_references_for(LangId::Ruby, &tree, src, &PathBuf::from("test.rb"));
                assert!(references.iter().any(|r| r.name == "calc_total"));
            }

            #[test]
            fn extract_constant_receiver_reference() {
                let src = b"Math.sqrt(4)";
                let tree = parse(src);
                let (_, references, _) =
                    extract_imports_and_references_for(LangId::Ruby, &tree, src, &PathBuf::from("test.rb"));
                assert!(references.iter().any(|r| r.name == "Math"));
                assert!(references.iter().any(|r| r.name == "sqrt"));
            }

            #[test]
            fn resolve_ruby_import_bare_gem_name() {
                let source_dir = PathBuf::from("/tmp/src");
                let project_root = PathBuf::from("/tmp/project");
                let result = super::resolve_ruby_import("json", &source_dir, &project_root);
                assert_eq!(result, Some(PathBuf::from("json")));
            }

            #[test]
            fn resolve_ruby_import_relative_joins_source_dir() {
                let source_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ruby");
                let project_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
                let result =
                    super::resolve_ruby_import("./classes_and_modules", &source_dir, &project_root);
                assert_eq!(
                    result,
                    Some(
                        source_dir
                            .join("./classes_and_modules")
                            .with_extension("rb")
                    )
                );
            }

            fn multi_relative_root() -> std::path::PathBuf {
                std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join("tests/fixtures/ruby/multi_relative")
            }

            /// A graph file node's path relative to the fixture root, in
            /// `/`-separated form, so the projection is identical on every OS.
            fn rel(root: &std::path::Path, path: &std::path::Path) -> String {
                crate::input::portable_path(path.strip_prefix(root).unwrap_or(path))
            }

            /// Multi-file snapshot: symbols across nested modules, the resolved
            /// relative-require import edges, and the confidence-scored
            /// cross-file reference edges. The projection is sorted and holds no
            /// absolute paths or numeric ids, so it is stable across machines.
            #[test]
            fn ruby_multi_relative_require_snapshot() {
                use crate::graph::edge::EdgeKind;
                use crate::model::SnapshotId;
                use petgraph::visit::EdgeRef;

                let root = multi_relative_root();
                let (analysis, _diagnostics) =
                    crate::pipeline::analyze_graph(&root, SnapshotId::new(1).unwrap(), None)
                        .unwrap();
                let graph = &analysis.graph;

                let mut lines: Vec<String> = Vec::new();

                for (_, symbol) in graph.symbols() {
                    let file = graph.file_node(symbol.file_id).unwrap();
                    lines.push(format!(
                        "symbol {}::{} {}",
                        rel(&root, &file.path),
                        symbol.name,
                        symbol.kind.as_str()
                    ));
                }

                // A regressed resolution would surface here as an `external:`
                // endpoint instead of a file, visible in the snapshot diff.
                let endpoint = |idx: petgraph::graph::NodeIndex| {
                    let node = &graph.graph()[idx];
                    if let Some(file) = node.as_file() {
                        rel(&root, &file.path)
                    } else if let Some(external) = node.as_external() {
                        format!("external:{}", external.raw_path)
                    } else {
                        "symbol".to_string()
                    }
                };
                for edge in graph.graph().edge_references() {
                    if edge.weight().kind == EdgeKind::Import {
                        lines.push(format!(
                            "import {} -> {} @{:.1}",
                            endpoint(edge.source()),
                            endpoint(edge.target()),
                            edge.weight().confidence
                        ));
                    }
                }

                for (from, to, confidence) in graph.reference_edges() {
                    let from = graph.symbol_node(from).unwrap();
                    let to = graph.symbol_node(to).unwrap();
                    lines.push(format!(
                        "ref {} -> {} @{confidence:.1}",
                        from.name, to.name
                    ));
                }

                lines.sort();
                insta::assert_json_snapshot!(lines);
            }

            /// The behavioral contract behind the snapshot: every relative
            /// require resolves to a project file (including the parent-relative
            /// `../helpers/utils`), import edges carry full confidence, and the
            /// reference-edge confidence decays from a direct call (1.0) to a
            /// transitively reached one (0.8).
            ///
            /// Runs against an absolute root and two relative roots. Only the
            /// specifier's dots are folded; the root is left as discovery
            /// produced it, so a relative root such as `meta-ast graph .` keeps
            /// resolving. A whole-path normalization would strip the root's own
            /// leading `.`/`..` and misfile every relative import as external.
            #[test]
            fn ruby_multi_relative_resolves_parent_relative_requires() {
                use crate::graph::edge::EdgeKind;
                use crate::model::{Severity, SnapshotId};
                use petgraph::visit::EdgeRef;

                let roots = [
                    multi_relative_root(),
                    std::path::PathBuf::from("./tests/fixtures/ruby/multi_relative"),
                    std::path::PathBuf::from("tests/../tests/fixtures/ruby/multi_relative"),
                ];

                for root in roots {
                    let (analysis, diagnostics) =
                        crate::pipeline::analyze_graph(&root, SnapshotId::new(1).unwrap(), None)
                            .unwrap();
                    let graph = &analysis.graph;

                    assert_eq!(
                        graph.external_count(),
                        0,
                        "every relative require resolves to a project file (root {root:?})"
                    );

                    let import_targets: std::collections::BTreeSet<(String, String)> = graph
                        .graph()
                        .edge_references()
                        .filter(|edge| edge.weight().kind == EdgeKind::Import)
                        .map(|edge| {
                            let from = graph.graph()[edge.source()].as_file().unwrap();
                            let to = graph.graph()[edge.target()].as_file().unwrap();
                            (rel(&root, &from.path), rel(&root, &to.path))
                        })
                        .collect();
                    for (from, to) in [
                        ("main.rb", "lib/app.rb"),
                        ("lib/app.rb", "lib/core.rb"),
                        ("lib/core.rb", "lib/services/labels.rb"),
                        ("lib/services/labels.rb", "lib/helpers/utils.rb"),
                    ] {
                        assert!(
                            import_targets.contains(&(from.to_string(), to.to_string())),
                            "expected import edge {from} -> {to} (root {root:?}), \
                             got {import_targets:?}"
                        );
                    }

                    assert!(
                        graph
                            .graph()
                            .edge_references()
                            .filter(|edge| edge.weight().kind == EdgeKind::Import)
                            .all(|edge| edge.weight().confidence == 1.0),
                        "same-language import edges carry full confidence (root {root:?})"
                    );

                    let reference = |from: &str, to: &str| -> Option<f32> {
                        graph.reference_edges().find_map(|(src, dst, confidence)| {
                            let src = graph.symbol_node(src)?;
                            let dst = graph.symbol_node(dst)?;
                            (src.name == from && dst.name == to).then_some(confidence)
                        })
                    };
                    assert_eq!(
                        reference("launch", "boot"),
                        Some(1.0),
                        "app.rb imports core.rb directly, so the call is full confidence \
                         (root {root:?})"
                    );
                    assert_eq!(
                        reference("start", "boot"),
                        Some(0.8),
                        "main.rb reaches core.rb only through app.rb, so the call decays \
                         (root {root:?})"
                    );

                    // A resolved require must not warn, and the tree is acyclic.
                    // Unresolved *reference* warnings (such as a qualified
                    // `Helpers::Utils` receiver) are an orthogonal, documented
                    // extractor limitation and are not asserted here.
                    let offending: Vec<&str> = diagnostics
                        .iter()
                        .filter(|d| d.severity == Severity::Warning)
                        .map(|d| d.message.as_str())
                        .filter(|message| {
                            message.contains("unresolved relative import")
                                || message.contains("circular import")
                        })
                        .collect();
                    assert!(
                        offending.is_empty(),
                        "no unresolved relative imports or cycles (root {root:?}): {offending:?}"
                    );
                }
            }
    },
);
