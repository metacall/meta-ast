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

#[test]
fn js_parent_relative_require_links_discovered_file() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    write(
        root,
        "src/app/main.js",
        "const lib = require('../lib/log');\n",
    );
    write(root, "src/lib/log.js", "export function log() {}\n");

    let (graph, diagnostics) = analyze(root);
    assert!(
        import_edge_exists(&graph, "src/app/main.js", "src/lib/log.js"),
        "externals: {:?}, diagnostics: {diagnostics:?}",
        external_paths(&graph)
    );
    assert!(external_paths(&graph).is_empty());
}

#[test]
fn ts_parent_relative_import_prefers_typescript_source() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    write(
        root,
        "src/app/main.ts",
        "import { log } from '../lib/log.js';\nlog();\n",
    );
    write(root, "src/lib/log.ts", "export function log() {}\n");
    write(root, "src/lib/log.js", "export function log() {}\n");

    let (graph, diagnostics) = analyze(root);
    assert!(
        import_edge_exists(&graph, "src/app/main.ts", "src/lib/log.ts"),
        "externals: {:?}, diagnostics: {diagnostics:?}",
        external_paths(&graph)
    );
    assert!(!import_edge_exists(
        &graph,
        "src/app/main.ts",
        "src/lib/log.js"
    ));
    assert!(external_paths(&graph).is_empty());
}

#[test]
fn c_parent_relative_quoted_include_links_discovered_header() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    write(
        root,
        "src/main.c",
        "#include \"../include/util.h\"\nint main(void) { return 0; }\n",
    );
    write(root, "include/util.h", "int helper(void);\n");

    let (graph, diagnostics) = analyze(root);
    assert!(
        import_edge_exists(&graph, "src/main.c", "include/util.h"),
        "externals: {:?}, diagnostics: {diagnostics:?}",
        external_paths(&graph)
    );
    assert!(external_paths(&graph).is_empty());
}

#[test]
fn cpp_parent_relative_quoted_include_links_discovered_header() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    write(
        root,
        "src/main.cpp",
        "#include \"../include/util.hpp\"\nint main() { return 0; }\n",
    );
    write(root, "include/util.hpp", "int helper();\n");

    let (graph, diagnostics) = analyze(root);
    assert!(
        import_edge_exists(&graph, "src/main.cpp", "include/util.hpp"),
        "externals: {:?}, diagnostics: {diagnostics:?}",
        external_paths(&graph)
    );
    assert!(external_paths(&graph).is_empty());
}
