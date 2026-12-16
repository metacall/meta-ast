//! A Go declaration that introduces several names must keep every name in the
//! graph, so a reference to the second name resolves to its own symbol.

use std::path::{Path, PathBuf};

use meta_ast::extractor::extract;
use meta_ast::graph::{CodeGraph, GraphBuilder, NodeData, edge::EdgeKind};
use meta_ast::input::discover_files;
use meta_ast::model::SnapshotId;
use petgraph::visit::EdgeRef;

fn project(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("meta_ast_go_multi_name_{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn write(root: &Path, relative: &str, body: &str) {
    let path = root.join(relative);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, body).unwrap();
}

fn analyze(root: &Path) -> CodeGraph {
    let files = discover_files(root, None).unwrap();
    let extractions = extract(&files).files;
    let mut diagnostics = Vec::new();
    let snapshot_id = SnapshotId::new(1).expect("1 is a valid snapshot id");
    let (graph, _scc) =
        GraphBuilder::from_extractions(&extractions, root, snapshot_id, &mut diagnostics);
    graph
}

#[test]
fn reference_to_the_second_name_in_a_var_declaration_keeps_its_edge() {
    let root = project("reference");
    write(&root, "go.mod", "module probe\n\ngo 1.22\n");
    write(
        &root,
        "main.go",
        "package main\n\nvar A, B func()\n\nfunc use() {\n\tB()\n}\n",
    );

    let graph = analyze(&root);

    let named = |wanted: &str| {
        graph
            .graph()
            .node_indices()
            .find(|index| match &graph.graph()[*index] {
                NodeData::Symbol(symbol) => symbol.name == wanted,
                _ => false,
            })
    };

    let a = named("A").expect("A must be a symbol node");
    let b = named("B").expect("B must be a symbol node");
    assert_ne!(a, b, "each name is its own node");

    let reference_edges: Vec<_> = graph
        .graph()
        .edges_directed(b, petgraph::Direction::Incoming)
        .filter(|edge| edge.weight().kind == EdgeKind::Reference)
        .map(|edge| edge.source())
        .collect();
    assert!(
        !reference_edges.is_empty(),
        "the call to B must keep a reference edge to B's symbol"
    );

    let use_node = named("use").expect("use must be a symbol node");
    assert!(
        reference_edges.contains(&use_node),
        "the reference edge must come from use, got {reference_edges:?}"
    );
}
