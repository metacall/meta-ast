//! extraction cache, blake3 fingerprinting, and content-addressed disk store.

pub mod store;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::model::FileExtraction;

pub use store::{CacheKey, CacheStore, CachedEntry, INDEX_DIR_NAME};

/// 32-byte blake3 digest of a file's raw bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Fingerprint([u8; 32]);

impl Fingerprint {
    pub fn of(bytes: &[u8]) -> Self {
        Self(*blake3::hash(bytes).as_bytes())
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

pub fn fingerprint(bytes: &[u8]) -> Fingerprint {
    Fingerprint::of(bytes)
}

/// cached per-file extractions keyed by path.
///
/// cached symbol ids stay pinned, so new extractions must start above `max_symbol_id()`.
#[derive(Debug, Default)]
pub struct ExtractionCache {
    pub(crate) extractions: HashMap<PathBuf, Arc<FileExtraction>>,
    pub(crate) fingerprints: HashMap<PathBuf, Fingerprint>,
}

impl ExtractionCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, path: &Path) -> Option<&Arc<FileExtraction>> {
        self.extractions.get(path)
    }

    pub fn fingerprint_of(&self, path: &Path) -> Option<Fingerprint> {
        self.fingerprints.get(path).copied()
    }

    pub fn max_symbol_id(&self) -> u32 {
        self.extractions
            .values()
            .flat_map(|ext| ext.symbols.iter().map(|s| s.id.to_raw()))
            .max()
            .unwrap_or(0)
    }

    pub fn update(&mut self, path: PathBuf, fp: Fingerprint, extraction: Arc<FileExtraction>) {
        self.fingerprints.insert(path.clone(), fp);
        self.extractions.insert(path, extraction);
    }

    pub fn remove(&mut self, path: &Path) {
        self.fingerprints.remove(path);
        self.extractions.remove(path);
    }

    pub fn len(&self) -> usize {
        self.extractions.len()
    }

    pub fn is_empty(&self) -> bool {
        self.extractions.is_empty()
    }

    pub fn paths(&self) -> impl Iterator<Item = &PathBuf> {
        self.extractions.keys()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blake3_fingerprint_is_deterministic() {
        let content = b"fn main() { println!(\"hello\"); }";
        let fp1 = fingerprint(content);
        let fp2 = fingerprint(content);
        assert_eq!(fp1, fp2);
        assert_eq!(blake3::hash(content).as_bytes(), fp1.as_bytes());
    }

    #[test]
    fn cache_update_and_remove() {
        let mut cache = ExtractionCache::new();
        let path = PathBuf::from("foo.py");
        let fp = fingerprint(b"def foo(): pass\n");
        let extraction = Arc::new(FileExtraction::empty(
            path.clone(),
            crate::model::LangId::Python,
        ));

        cache.update(path.clone(), fp, Arc::clone(&extraction));
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.fingerprint_of(&path), Some(fp));
        assert!(Arc::ptr_eq(&extraction, cache.get(&path).unwrap()));

        cache.remove(&path);
        assert!(cache.is_empty());
        assert!(cache.fingerprint_of(&path).is_none());
    }
}
