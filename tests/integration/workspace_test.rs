//! integration tests for `Workspace` and disk-cache reuse.

use std::path::Path;

use meta_ast::{INDEX_DIR_NAME, LangId, Overlay, Workspace, WorkspaceOptions};

fn write(root: &Path, rel: &str, body: &str) -> std::path::PathBuf {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(&path, body).unwrap();
    path
}

#[test]
fn cold_start_reuses_content_addressed_cache_without_version_files() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "a.py", "def greet():\n    return 1\n");
    write(dir.path(), "b.py", "def other():\n    return 2\n");
    let cache_dir = dir.path().join(INDEX_DIR_NAME);

    let mut first_ws = Workspace::new(
        dir.path(),
        WorkspaceOptions {
            languages: None,
            cache_dir: Some(cache_dir.clone()),
            keep_text: true,
        },
    );
    let snap1 = first_ws.update(&[]).unwrap();
    assert_eq!(snap1.change_set.files_added, 2);
    assert_eq!(snap1.analysis.extractions.len(), 2);
    assert_eq!(snap1.fingerprints.len(), 2);
    assert!(snap1.analysis.extractions[0].text.is_some());

    assert!(!cache_dir.join("header.json").exists());
    assert!(!cache_dir.join("manifest.jsonl").exists());
    assert!(!cache_dir.join("shards").exists());

    let snap2 = first_ws.update(&[]).unwrap();
    assert_eq!(snap2.change_set.files_unchanged, 2);

    let mut second_ws = Workspace::new(
        dir.path(),
        WorkspaceOptions {
            languages: None,
            cache_dir: Some(cache_dir),
            keep_text: true,
        },
    );
    let snap3 = second_ws.update(&[]).unwrap();
    assert_eq!(snap3.analysis.graph.symbol_count(), 2);
    assert!(
        snap3.analysis.extractions[0]
            .text
            .as_deref()
            .is_some_and(|t| t.contains("greet"))
    );
}

#[test]
fn overlay_is_never_persisted_and_handles_unsaved_files() {
    let dir = tempfile::tempdir().unwrap();
    let cache_dir = dir.path().join(INDEX_DIR_NAME);
    let path = dir.path().join("unsaved.py");
    let overlay = Overlay {
        uri: format!("file://{}", path.display()).into(),
        path: path.clone(),
        text: "def ghost(): pass\n".into(),
        version: 1,
        lang: LangId::Python,
    };

    let mut ws = Workspace::new(
        dir.path(),
        WorkspaceOptions {
            languages: None,
            cache_dir: Some(cache_dir.clone()),
            keep_text: true,
        },
    );
    let snap = ws.update(&[overlay]).unwrap();
    assert_eq!(snap.analysis.extractions.len(), 1);
    assert_eq!(snap.analysis.extractions[0].symbols[0].name, "ghost");
    assert!(
        !cache_dir.exists(),
        "overlays must never write to disk cache"
    );
}

#[test]
fn file_removal_and_outside_overlay_are_handled() {
    let dir = tempfile::tempdir().unwrap();
    let a = write(dir.path(), "a.py", "def a(): pass\n");
    write(dir.path(), "b.py", "def b(): pass\n");
    let mut ws = Workspace::new(dir.path(), WorkspaceOptions::default());
    let snap1 = ws.update(&[]).unwrap();
    assert_eq!(snap1.analysis.extractions.len(), 2);

    std::fs::remove_file(&a).unwrap();
    let outside = Overlay {
        uri: "file:///outside/x.py".into(),
        path: Path::new("/outside/x.py").to_path_buf(),
        text: "def ignored(): pass\n".into(),
        version: 1,
        lang: LangId::Python,
    };
    let snap2 = ws.update(&[outside]).unwrap();
    assert_eq!(snap2.change_set.files_removed, 1);
    assert_eq!(snap2.analysis.extractions.len(), 1);
}

#[cfg(feature = "metacall-deploy")]
#[test]
fn overlay_metacall_and_load_targets_resolve_without_disk_reread() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "pricing.py",
        "def multiply(a, b):\n    return a * b\n",
    );
    let caller_path = dir.path().join("caller.ts");
    let caller_text = concat!(
        "metacall_load_from_file(\"py\", [\"pricing.py\"]);\n",
        "export function run(a: number, b: number) {\n",
        "    return metacall(\"multiply\", a, b);\n",
        "}\n",
    );
    let overlay = Overlay {
        uri: format!("file://{}", caller_path.display()).into(),
        path: caller_path.clone(),
        text: caller_text.into(),
        version: 1,
        lang: LangId::TypeScript,
    };

    let mut ws = Workspace::new(
        dir.path(),
        WorkspaceOptions {
            languages: None,
            cache_dir: None,
            keep_text: true,
        },
    );
    let snap = ws.update(&[overlay]).unwrap();

    assert!(
        snap.client_calls
            .iter()
            .any(|call| call.source_file == caller_path),
        "expected resolved client call from overlay"
    );

    let load = snap
        .load_targets
        .iter()
        .find(|t| t.source_file == caller_path)
        .expect("expected resolved load target");
    assert!(load.target_file.ends_with("pricing.py"));
    let slice = &caller_text[load.source_range.byte_start..load.source_range.byte_end];
    assert!(
        slice.contains("pricing.py"),
        "expected literal range to cover pricing.py, got {slice:?}"
    );
}

#[test]
fn growing_file_past_cap_evicts_stale_cache_entry() {
    let dir = tempfile::tempdir().unwrap();
    let path = write(dir.path(), "a.py", "def old(): pass\n");
    let mut ws = Workspace::new(dir.path(), WorkspaceOptions::default());
    let first = ws.update(&[]).unwrap();
    assert_eq!(first.analysis.extractions[0].symbols.len(), 1);
    assert!(ws.cache().get(&path).is_some());

    let mut huge = Vec::with_capacity(meta_ast::extractor::MAX_SOURCE_BYTES as usize + 16);
    while huge.len() <= meta_ast::extractor::MAX_SOURCE_BYTES as usize {
        huge.extend_from_slice(b"# filler line\n");
    }
    std::fs::write(&path, &huge).unwrap();

    let second = ws.update(&[]).unwrap();
    assert_eq!(second.change_set.files_modified, 1);
    assert!(second.analysis.extractions[0].symbols.is_empty());
    assert!(ws.cache().get(&path).is_none());
}

#[test]
fn prune_preserves_disk_blob_for_overlaid_file() {
    let dir = tempfile::tempdir().unwrap();
    let cache_dir = dir.path().join(INDEX_DIR_NAME);
    let a = write(dir.path(), "a.py", "def disk_a(): pass\n");
    let b = write(dir.path(), "b.py", "def disk_b(): pass\n");
    let mut ws = Workspace::new(
        dir.path(),
        WorkspaceOptions {
            languages: None,
            cache_dir: Some(cache_dir.clone()),
            keep_text: false,
        },
    );
    ws.update(&[]).unwrap();

    // seed >256 stale blobs so prune crosses MIN_PRUNE_BLOBS
    let store = ws.store().unwrap().clone();
    let mut scratch = Vec::new();
    let dummy = meta_ast::FileExtraction::empty(a.clone(), LangId::Python);
    for i in 0..260u32 {
        let key = meta_ast::CacheKey::from_fingerprint(
            LangId::Python,
            meta_ast::Fingerprint::of(&i.to_le_bytes()),
        );
        store.put(
            &key,
            &dummy,
            #[cfg(feature = "metacall-deploy")]
            &[],
            &mut scratch,
        );
    }

    let overlay = Overlay {
        uri: format!("file://{}", a.display()).into(),
        path: a.clone(),
        text: "def buf_a(): pass\n".into(),
        version: 1,
        lang: LangId::Python,
    };
    std::fs::write(&b, "def disk_b_v2(): pass\n").unwrap();
    ws.update(&[overlay]).unwrap();

    let a_key = meta_ast::CacheKey::from_fingerprint(
        LangId::Python,
        meta_ast::Fingerprint::of(b"def disk_a(): pass\n"),
    );
    assert!(
        store
            .get(
                &a_key,
                &a,
                LangId::Python,
                &meta_ast::model::IdGenerator::new(),
            )
            .is_some(),
        "disk blob for overlaid file must survive prune"
    );
}

#[test]
fn id_exhaustion_across_fresh_symbols_returns_error() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "a.py", "def one(): pass\ndef two(): pass\n");
    let b = write(dir.path(), "b.py", "def seated(): pass\n");

    let mut ws = Workspace::new(dir.path(), WorkspaceOptions::default());
    let mut seated = meta_ast::FileExtraction::empty(b.clone(), LangId::Python);
    seated.symbols.push(meta_ast::Symbol {
        id: meta_ast::SymbolId::new(u32::MAX - 1).unwrap(),
        name: "seated".into(),
        kind: meta_ast::SymbolKind::Function,
        language: LangId::Python,
        file_path: b.clone(),
        source_range: meta_ast::model::SourceRange {
            byte_start: 0,
            byte_end: 0,
            start: meta_ast::model::LineColumn { line: 0, column: 0 },
            end: meta_ast::model::LineColumn { line: 0, column: 0 },
        },
        name_range: None,
        visibility: None,
        signature: None,
        docstring: None,
        is_async: false,
    });
    ws.cache_mut().update(
        b,
        meta_ast::Fingerprint::of(b"def seated(): pass\n"),
        std::sync::Arc::new(seated),
    );

    assert!(matches!(ws.update(&[]), Err(meta_ast::Error::IdExhausted)));
}

#[cfg(feature = "metacall-deploy")]
#[test]
fn aliased_member_call_keeps_load_aware_confidence() {
    let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/mixed/aliased_client_call");
    let mut ws = Workspace::new(&root, WorkspaceOptions::default());
    let snap = ws.update(&[]).unwrap();

    let caller = snap
        .analysis
        .extractions
        .iter()
        .filter(|e| e.path.ends_with("orchestrator.js"))
        .flat_map(|e| e.symbols.iter())
        .find(|s| s.name == "compute_total")
        .unwrap()
        .id;
    let target = snap
        .analysis
        .extractions
        .iter()
        .filter(|e| e.path.ends_with("math.py"))
        .flat_map(|e| e.symbols.iter())
        .find(|s| s.name == "multiply")
        .unwrap()
        .id;
    let edge = snap
        .analysis
        .graph
        .reference_edges()
        .find(|(s, t, _)| *s == caller && *t == target);
    assert_eq!(
        edge.map(|(_, _, c)| c),
        Some(meta_ast::graph::edge::CONFIDENCE_CLIENT_UNIQUE_LOAD)
    );
    assert!(
        snap.diagnostics
            .iter()
            .any(|d| d.message.contains("no_such_function"))
    );
}
