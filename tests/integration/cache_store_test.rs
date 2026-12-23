//! integration tests for the content-addressed `CacheStore`.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use meta_ast::model::{
    Diagnostic, FileExtraction, IdGenerator, LangId, LineColumn, Severity, SourceRange, Symbol,
    SymbolId, SymbolKind, Visibility,
};
use meta_ast::{CacheKey, CacheStore, Fingerprint};

fn sample_range() -> SourceRange {
    SourceRange {
        byte_start: 0,
        byte_end: 14,
        start: LineColumn { line: 0, column: 0 },
        end: LineColumn {
            line: 0,
            column: 14,
        },
    }
}

fn sample_extraction(path: &Path) -> FileExtraction {
    let mut file = FileExtraction::empty(path.to_path_buf(), LangId::Python);
    file.symbols.push(Symbol {
        id: SymbolId::new(42).unwrap(),
        name: "encrypt".to_string(),
        kind: SymbolKind::Function,
        language: LangId::Python,
        file_path: path.to_path_buf(),
        source_range: sample_range(),
        name_range: Some(sample_range()),
        visibility: Some(Visibility::Public),
        signature: Some("def encrypt(x)".to_string()),
        docstring: Some("doc".to_string()),
        is_async: true,
    });
    file.diagnostics.push(Diagnostic {
        path: path.to_path_buf(),
        severity: Severity::Warning,
        message: "warn".to_string(),
        source_range: None,
    });
    file.ast_node_count = 9;
    file.text = Some(Arc::from("# source text must never persist"));
    file
}

#[test]
fn round_trip_regenerates_ids_and_omits_source_text() {
    let dir = tempfile::tempdir().unwrap();
    let store = CacheStore::open(dir.path().join(".meta-ast"));
    let src_path = Path::new("src/crypto.py");
    let key = CacheKey::from_fingerprint(LangId::Python, Fingerprint::of(b"def encrypt(x): pass"));
    let extraction = sample_extraction(src_path);
    let mut scratch = Vec::new();

    store.put(
        &key,
        &extraction,
        #[cfg(feature = "metacall-deploy")]
        &[],
        &mut scratch,
    );

    assert!(
        !scratch
            .windows(b"source text must never".len())
            .any(|w| w == b"source text must never"),
        "cache blobs must not store source text"
    );

    let hit = store
        .get(
            &key,
            src_path,
            LangId::Python,
            &IdGenerator::with_start(700),
        )
        .expect("cache hit");
    assert_eq!(hit.file.symbols.len(), 1);
    assert_eq!(hit.file.symbols[0].id, SymbolId::new(700).unwrap());
    assert_eq!(hit.file.symbols[0].name, "encrypt");
    assert_eq!(hit.file.symbols[0].docstring.as_deref(), Some("doc"));
    assert!(hit.file.symbols[0].is_async);
    assert_eq!(hit.file.diagnostics.len(), 1);
    assert_eq!(hit.file.diagnostics[0].path, src_path);
    assert!(hit.file.text.is_none());
}

#[test]
fn corrupt_blob_returns_none_and_self_heals_on_put() {
    let dir = tempfile::tempdir().unwrap();
    let cache_dir = dir.path().join(".meta-ast");
    let store = CacheStore::open(&cache_dir);
    let src_path = Path::new("a.py");
    let key = CacheKey::from_fingerprint(LangId::Python, Fingerprint::of(b"def a(): pass"));
    let mut scratch = Vec::new();

    store.put(
        &key,
        &sample_extraction(src_path),
        #[cfg(feature = "metacall-deploy")]
        &[],
        &mut scratch,
    );

    let mut corrupted = 0;
    for bucket in std::fs::read_dir(&cache_dir).unwrap().flatten() {
        for blob in std::fs::read_dir(bucket.path()).unwrap().flatten() {
            std::fs::write(blob.path(), b"\xff\xff\x01").unwrap();
            corrupted += 1;
        }
    }
    assert_eq!(corrupted, 1);

    assert!(
        store
            .get(&key, src_path, LangId::Python, &IdGenerator::new())
            .is_none(),
        "corrupt blob must miss cleanly"
    );

    store.put(
        &key,
        &sample_extraction(src_path),
        #[cfg(feature = "metacall-deploy")]
        &[],
        &mut scratch,
    );
    assert!(
        store
            .get(&key, src_path, LangId::Python, &IdGenerator::new())
            .is_some(),
        "rewrite must self-heal the entry"
    );
}

#[test]
fn prune_removes_stale_blobs_above_threshold() {
    let dir = tempfile::tempdir().unwrap();
    let store = CacheStore::open(dir.path().join(".meta-ast"));
    let src_path = Path::new("a.py");
    let extraction = sample_extraction(src_path);
    let mut scratch = Vec::new();
    let mut live = HashSet::new();

    for i in 0..260u32 {
        let key = CacheKey::from_fingerprint(LangId::Python, Fingerprint::of(&i.to_le_bytes()));
        store.put(
            &key,
            &extraction,
            #[cfg(feature = "metacall-deploy")]
            &[],
            &mut scratch,
        );
        if i == 0 {
            live.insert(key);
        }
    }

    let removed = store.prune(&live).unwrap();
    assert_eq!(removed, 259);
    assert!(
        store
            .get(
                live.iter().next().unwrap(),
                src_path,
                LangId::Python,
                &IdGenerator::new(),
            )
            .is_some()
    );
}

#[cfg(feature = "metacall-deploy")]
#[test]
fn call_sites_and_script_ranges_round_trip() {
    use meta_ast::deploy::scanner::{CallSite, CallSiteVariant};

    let dir = tempfile::tempdir().unwrap();
    let store = CacheStore::open(dir.path().join(".meta-ast"));
    let src_path = Path::new("caller.ts");
    let key = CacheKey::from_fingerprint(LangId::TypeScript, Fingerprint::of(b"load"));
    let site = CallSite::load(
        src_path.to_path_buf(),
        LangId::TypeScript,
        CallSiteVariant::LoadFromFile,
        Some("py".to_string()),
        vec!["pricing.py".to_string()],
        Some(sample_range()),
        1.0,
    )
    .with_script_ranges(vec![Some(sample_range())]);
    let mut scratch = Vec::new();

    store.put(
        &key,
        &sample_extraction(src_path),
        std::slice::from_ref(&site),
        &mut scratch,
    );

    let hit = store
        .get(&key, src_path, LangId::TypeScript, &IdGenerator::new())
        .expect("cache hit");
    assert_eq!(hit.call_sites, vec![site]);
}
