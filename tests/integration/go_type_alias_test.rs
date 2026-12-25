//! Go type aliases must reach the graph, so a project whose declarations are
//! aliases still exposes those names as symbols.

use std::path::{Path, PathBuf};

use meta_ast::extractor::extract;
use meta_ast::graph::{CodeGraph, GraphBuilder, NodeData};
use meta_ast::input::discover_files;
use meta_ast::model::{SnapshotId, SymbolKind};

fn project(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("meta_ast_go_type_alias_{name}"));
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
fn aliases_only_project_exposes_alias_symbols_in_the_graph() {
    let root = project("aliases");
    write(&root, "go.mod", "module probe\n\ngo 1.24\n");
    write(
        &root,
        "types.go",
        "package aliases\n\ntype UserID = string\n\ntype Row = []string\n\ntype IntPair = Pair[int, int]\n\ntype Pair[K comparable, V any] struct {\n\tKey K\n\tVal V\n}\n",
    );

    let graph = analyze(&root);

    let kind_of = |wanted: &str| {
        graph
            .graph()
            .node_indices()
            .find_map(|index| match &graph.graph()[index] {
                NodeData::Symbol(symbol) if symbol.name == wanted => Some(symbol.kind),
                _ => None,
            })
    };

    for alias in ["UserID", "Row", "IntPair"] {
        assert_eq!(
            kind_of(alias),
            Some(SymbolKind::TypeAlias),
            "{alias} must be a type_alias symbol node"
        );
    }
    assert_eq!(
        kind_of("Pair"),
        Some(SymbolKind::Struct),
        "the generic struct beside the aliases keeps its struct kind"
    );
}
