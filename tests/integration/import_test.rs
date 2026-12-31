//! Import resolution at the graph level: discovery, extraction, edges.

use std::path::{Path, PathBuf};

use meta_ast::extractor::extract;
use meta_ast::graph::{CodeGraph, GraphBuilder, NodeData, edge::EdgeKind};
use meta_ast::input::{discover_files, portable_path};
use meta_ast::model::Severity;
use meta_ast::model::SnapshotId;

fn project(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("meta_ast_import_{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn write(root: &Path, relative: &str, body: &str) {
    let path = root.join(relative);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, body).unwrap();
}

fn analyze(root: &Path) -> (CodeGraph, Vec<meta_ast::Diagnostic>) {
    let files = discover_files(root, None).unwrap();
    let extractions = extract(&files).files;
    let mut diagnostics = Vec::new();
    let snapshot_id = SnapshotId::new(1).unwrap();
    let (graph, _scc) =
        GraphBuilder::from_extractions(&extractions, root, snapshot_id, &mut diagnostics);
    (graph, diagnostics)
}

fn import_edge_exists(graph: &CodeGraph, from: &str, to: &str) -> bool {
    let file_id = |suffix: &str| {
        graph
            .files()
            .find(|(_, file)| portable_path(&file.path).ends_with(suffix))
            .map(|(id, _)| id)
    };
    let (Some(from_id), Some(to_id)) = (file_id(from), file_id(to)) else {
        return false;
    };
    let (Some(from_idx), Some(to_idx)) =
        (graph.file_node_index(from_id), graph.file_node_index(to_id))
    else {
        return false;
    };
    graph
        .edges_of_kind(EdgeKind::Import)
        .any(|(source, target)| source == from_idx && target == to_idx)
}

fn external_paths(graph: &CodeGraph) -> Vec<String> {
    graph
        .graph()
        .node_indices()
        .filter_map(|index| match &graph.graph()[index] {
            NodeData::External(node) => Some(node.raw_path.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn python_named_import_resolves_calls_without_exposing_other_names() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "utils.py",
        "def helper(): pass\ndef unrelated(): pass\n",
    );
    write(
        root,
        "app.py",
        "from utils import helper\ndef run():\n    helper()\n    unrelated()\n",
    );

    let (analysis, diagnostics) =
        meta_ast::pipeline::analyze_graph(root, SnapshotId::new(1).unwrap(), None).unwrap();
    let graph = &analysis.graph;
    let app_id = graph
        .files()
        .find(|(_, file)| file.path == root.join("app.py"))
        .map(|(id, _)| id)
        .unwrap();
    let resolved = analysis.scope.resolve(app_id, "helper");
    assert!(resolved.is_some(), "{diagnostics:?}");
    assert_eq!(resolved.unwrap().len(), 1);
    assert!(analysis.scope.resolve(app_id, "unrelated").is_none());
    assert!(
        graph
            .edges_of_kind(EdgeKind::Reference)
            .any(|(source, target)| {
                matches!(
                    (&graph.graph()[source], &graph.graph()[target]),
                    (NodeData::Symbol(from), NodeData::Symbol(to))
                        if from.name == "run" && to.name == "helper"
                )
            }),
        "{diagnostics:?}"
    );
}

#[test]
fn python_relative_import_creates_an_edge_to_the_submodule() {
    let root = project("py_relative_edge");
    write(&root, "pkg/__init__.py", "");
    write(&root, "pkg/util.py", "def helper(): pass\n");
    write(&root, "pkg/mod.py", "from . import util\n");

    let (graph, _diagnostics) = analyze(&root);

    assert!(
        import_edge_exists(&graph, "pkg/mod.py", "pkg/util.py"),
        "externals: {:?}",
        external_paths(&graph)
    );
    assert!(external_paths(&graph).is_empty());
}

#[test]
fn python_double_dot_import_resolves_to_the_parent_package() {
    let root = project("py_double_dot");
    write(&root, "pkg/__init__.py", "");
    write(&root, "pkg/mod.py", "from ..util import helper\n");
    write(&root, "util.py", "def helper(): pass\n");

    let (graph, _diagnostics) = analyze(&root);

    assert!(
        import_edge_exists(&graph, "pkg/mod.py", "util.py"),
        "externals: {:?}",
        external_paths(&graph)
    );
}

#[test]
fn python_third_party_import_becomes_a_bare_external_node() {
    let root = project("py_third_party");
    write(&root, "app.py", "import requests\n");

    let (graph, _diagnostics) = analyze(&root);

    assert!(
        external_paths(&graph).contains(&"requests".to_string()),
        "externals: {:?}",
        external_paths(&graph)
    );
}

#[test]
fn c_system_include_becomes_a_bare_external_node() {
    let root = project("c_system_include");
    write(
        &root,
        "src/a.c",
        "#include <stdio.h>\nint main(void) { return 0; }\n",
    );

    let (graph, _diagnostics) = analyze(&root);

    assert!(
        external_paths(&graph).contains(&"stdio.h".to_string()),
        "externals: {:?}",
        external_paths(&graph)
    );
}

#[test]
fn unresolved_relative_import_emits_a_warning() {
    let root = project("py_unresolved_relative");
    write(&root, "app.py", "from .missing import thing\n");

    let (graph, diagnostics) = analyze(&root);

    assert!(
        diagnostics
            .iter()
            .any(|d| d.severity == Severity::Warning && d.path.ends_with("app.py")),
        "diagnostics: {diagnostics:?}"
    );
    assert!(
        !external_paths(&graph)
            .iter()
            .any(|path| path.contains("missing")),
        "externals: {:?}",
        external_paths(&graph)
    );
}

#[test]
fn python_absolute_first_party_import_still_resolves() {
    let root = project("py_absolute_first_party");
    write(&root, "pkg/__init__.py", "");
    write(&root, "pkg/util.py", "def helper(): pass\n");
    write(&root, "pkg/mod.py", "from pkg.util import helper\n");

    let (graph, _diagnostics) = analyze(&root);

    assert!(
        import_edge_exists(&graph, "pkg/mod.py", "pkg/util.py"),
        "externals: {:?}",
        external_paths(&graph)
    );
}

#[test]
fn js_relative_directory_import_resolves_index() {
    let root = project("js_directory_index");
    write(
        &root,
        "app.js",
        "import { helper } from \"./lib\";\nhelper();\n",
    );
    write(&root, "lib/index.js", "export function helper() {}\n");

    let (graph, diagnostics) = analyze(&root);

    assert!(
        import_edge_exists(&graph, "app.js", "lib/index.js"),
        "externals: {:?}, diagnostics: {diagnostics:?}",
        external_paths(&graph)
    );
    assert!(
        !diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.contains("unresolved")),
        "a directory index import is not unresolved: {diagnostics:?}"
    );
}

#[test]
fn ts_relative_directory_import_resolves_index() {
    let root = project("ts_directory_index");
    write(
        &root,
        "app.ts",
        "import { helper } from \"./pkg\";\nhelper();\n",
    );
    write(&root, "pkg/index.ts", "export function helper() {}\n");

    let (graph, diagnostics) = analyze(&root);

    assert!(
        import_edge_exists(&graph, "app.ts", "pkg/index.ts"),
        "externals: {:?}, diagnostics: {diagnostics:?}",
        external_paths(&graph)
    );
    assert!(
        !diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.contains("unresolved")),
        "a directory index import is not unresolved: {diagnostics:?}"
    );
}

#[test]
fn ts_relative_import_prefers_the_typescript_source() {
    let root = project("ts_source_precedence");
    write(
        &root,
        "app.ts",
        "import { thing } from \"./util\";\nthing();\n",
    );
    write(&root, "util.js", "export function thing() {}\n");
    write(&root, "util.ts", "export function thing() {}\n");

    let (graph, diagnostics) = analyze(&root);

    assert!(
        import_edge_exists(&graph, "app.ts", "util.ts"),
        "externals: {:?}, diagnostics: {diagnostics:?}",
        external_paths(&graph)
    );
    assert!(
        !import_edge_exists(&graph, "app.ts", "util.js"),
        "TypeScript must not resolve the emitted JavaScript over the source"
    );
}

// `from <package> import <name>`: the name may be an attribute of the package's
// `__init__.py` or the submodule `<package>/<name>`. Python checks the
// attribute first and imports the submodule when it is absent, and which one
// wins cannot be known without executing `__init__.py`, so the submodule edge
// is added alongside the package edge.

#[test]
fn python_from_package_import_binds_the_submodule_and_the_package() {
    let root = project("py_from_pkg_submodule");
    write(&root, "app/__init__.py", "");
    write(&root, "app/db.py", "def connect(): pass\n");
    write(&root, "main.py", "from app import db\n");

    let (graph, _diagnostics) = analyze(&root);

    assert!(
        import_edge_exists(&graph, "main.py", "app/db.py"),
        "the imported submodule is the real dependency; externals: {:?}",
        external_paths(&graph)
    );
    assert!(
        import_edge_exists(&graph, "main.py", "app/__init__.py"),
        "importing a package still executes its __init__.py"
    );
    assert!(external_paths(&graph).is_empty());
}

#[test]
fn python_namespace_package_submodule_resolves_instead_of_going_external() {
    let root = project("py_from_pkg_namespace");
    write(&root, "app/db.py", "def connect(): pass\n");
    write(&root, "main.py", "from app import db\n");

    let (graph, _diagnostics) = analyze(&root);

    assert!(
        import_edge_exists(&graph, "main.py", "app/db.py"),
        "a namespace package has no __init__.py, so the submodule is all there is"
    );
    assert!(
        external_paths(&graph).is_empty(),
        "a first-party file must not be reported as a third-party dependency: {:?}",
        external_paths(&graph)
    );
}

#[test]
fn python_relative_named_import_binds_the_submodule() {
    let root = project("py_from_relative_pkg");
    write(&root, "app/__init__.py", "");
    write(&root, "app/sub/__init__.py", "");
    write(&root, "app/sub/mod.py", "def go(): pass\n");
    write(&root, "app/svc.py", "from .sub import mod\n");

    let (graph, diagnostics) = analyze(&root);

    assert!(
        import_edge_exists(&graph, "app/svc.py", "app/sub/mod.py"),
        "externals: {:?}",
        external_paths(&graph)
    );
    assert!(import_edge_exists(
        &graph,
        "app/svc.py",
        "app/sub/__init__.py"
    ));
    assert!(
        !diagnostics
            .iter()
            .any(|d| d.severity == Severity::Warning
                && d.message.contains("unresolved relative import")),
        "a resolved relative import must not warn: {diagnostics:?}"
    );
}

#[test]
fn python_relative_named_import_binds_a_namespace_submodule() {
    let root = project("py_from_relative_namespace");
    write(&root, "app/__init__.py", "");
    write(&root, "app/sub/mod.py", "def go(): pass\n");
    write(&root, "app/svc.py", "from .sub import mod\n");

    let (graph, diagnostics) = analyze(&root);

    assert!(
        import_edge_exists(&graph, "app/svc.py", "app/sub/mod.py"),
        "externals: {:?}",
        external_paths(&graph)
    );
    assert!(
        !diagnostics
            .iter()
            .any(|d| d.severity == Severity::Warning
                && d.message.contains("unresolved relative import")),
        "a resolved relative import must not warn: {diagnostics:?}"
    );
}

#[test]
fn python_from_package_import_covers_every_name_and_alias() {
    let root = project("py_from_pkg_multi");
    write(&root, "app/__init__.py", "");
    write(&root, "app/a.py", "def x(): pass\n");
    write(&root, "app/b.py", "def y(): pass\n");
    write(&root, "app/c.py", "def z(): pass\n");
    write(
        &root,
        "main.py",
        "from app import a, b\nfrom app import c as renamed\n",
    );

    let (graph, _diagnostics) = analyze(&root);

    for target in ["app/a.py", "app/b.py", "app/c.py"] {
        assert!(
            import_edge_exists(&graph, "main.py", target),
            "missing edge to {target}; externals: {:?}",
            external_paths(&graph)
        );
    }
}

#[test]
fn python_from_package_import_binds_a_subpackage() {
    let root = project("py_from_pkg_subpackage");
    write(&root, "app/__init__.py", "");
    write(&root, "app/inner/__init__.py", "def ready(): pass\n");
    write(&root, "main.py", "from app import inner\n");

    let (graph, _diagnostics) = analyze(&root);

    assert!(
        import_edge_exists(&graph, "main.py", "app/inner/__init__.py"),
        "a regular package is a valid submodule target; externals: {:?}",
        external_paths(&graph)
    );
}

#[test]
fn python_from_package_import_cycle_is_detected() {
    let root = project("py_from_pkg_cycle");
    write(&root, "app/__init__.py", "");
    write(&root, "app/a.py", "from app import b\n\ndef fa(): b.fb()\n");
    write(&root, "app/b.py", "from app import a\n\ndef fb(): a.fa()\n");

    let (graph, diagnostics) = analyze(&root);

    assert!(import_edge_exists(&graph, "app/a.py", "app/b.py"));
    assert!(import_edge_exists(&graph, "app/b.py", "app/a.py"));
    assert!(
        diagnostics
            .iter()
            .any(|d| d.severity == Severity::Warning && d.message.contains("circular import")),
        "two modules importing each other form a real cycle: {diagnostics:?}"
    );
}

#[test]
fn python_attribute_only_import_adds_no_submodule_edge() {
    let root = project("py_from_pkg_attribute");
    write(&root, "app/__init__.py", "def helper(): pass\n");
    write(&root, "app/other.py", "def unrelated(): pass\n");
    write(&root, "main.py", "from app import helper\n");

    let (graph, _diagnostics) = analyze(&root);

    assert!(import_edge_exists(&graph, "main.py", "app/__init__.py"));
    assert!(
        !import_edge_exists(&graph, "main.py", "app/other.py"),
        "no submodule named `helper` exists, so no submodule edge belongs here"
    );
    assert!(external_paths(&graph).is_empty());
}

#[test]
fn python_imported_class_name_does_not_match_a_file_by_case() {
    let root = project("py_from_pkg_case");
    write(&root, "app/__init__.py", "");
    write(&root, "app/models/__init__.py", "from .user import User\n");
    write(&root, "app/models/user.py", "class User: pass\n");
    write(&root, "main.py", "from app.models import User\n");

    let (graph, _diagnostics) = analyze(&root);

    assert!(import_edge_exists(
        &graph,
        "main.py",
        "app/models/__init__.py"
    ));
    assert!(
        !import_edge_exists(&graph, "main.py", "app/models/user.py"),
        "`User` is a class, not a submodule: a case-insensitive file system \
         must not turn it into an edge to user.py"
    );
    assert!(
        external_paths(&graph).is_empty(),
        "externals: {:?}",
        external_paths(&graph)
    );
}

fn reference_edge_exists(graph: &CodeGraph, from_name: &str, to_name: &str) -> bool {
    graph
        .edges_of_kind(EdgeKind::Reference)
        .any(|(source, target)| {
            matches!(
                (&graph.graph()[source], &graph.graph()[target]),
                (NodeData::Symbol(from), NodeData::Symbol(to))
                    if from.name == from_name && to.name == to_name
            )
        })
}

// A package that re-exports its submodule is the common Python shape, and its
// names used to be reachable transitively through `__init__.py`. The submodule
// edge is nearer than that transitive path, so binding it with a name filter
// would hide every name the module defines except its own.

#[test]
fn python_submodule_edge_keeps_reexported_names_reachable() {
    let root = project("py_reexport_module");
    write(&root, "app/__init__.py", "from . import db\n");
    write(&root, "app/db.py", "def connect(): pass\n");
    write(
        &root,
        "main.py",
        "from app import db\n\ndef run():\n    db.connect()\n",
    );

    let (graph, diagnostics) = analyze(&root);

    assert!(
        import_edge_exists(&graph, "main.py", "app/db.py"),
        "externals: {:?}",
        external_paths(&graph)
    );
    assert!(
        reference_edge_exists(&graph, "run", "connect"),
        "the submodule's own names must stay reachable through it: {diagnostics:?}"
    );
}

#[test]
fn python_submodule_edge_keeps_reexported_symbol_names_reachable() {
    let root = project("py_reexport_symbol");
    write(&root, "app/__init__.py", "from .db import connect\n");
    write(&root, "app/db.py", "def connect(): pass\n");
    write(
        &root,
        "main.py",
        "from app import db, connect\n\ndef run():\n    connect()\n",
    );

    let (graph, diagnostics) = analyze(&root);

    assert!(
        reference_edge_exists(&graph, "run", "connect"),
        "a name re-exported by __init__.py must not be hidden by the new \
         submodule edge: {diagnostics:?}"
    );
}
