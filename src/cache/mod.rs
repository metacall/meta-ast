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

/// cached per-file extractions keyed by path.
///
/// cached symbol ids stay pinned, so new extractions must start above `max_symbol_id()`.
#[derive(Debug, Default)]
pub struct ExtractionCache {
    entries: HashMap<PathBuf, CacheEntry>,
    /// monotonic high-water mark so `max_symbol_id()` is O(1) and removed ids are never reused.
    max_symbol_id: u32,
}

#[derive(Debug)]
pub(crate) struct CacheEntry {
    pub(crate) fp: Fingerprint,
    pub(crate) extraction: Arc<FileExtraction>,
    pub(crate) disk_key: Option<CacheKey>,
    #[cfg(feature = "metacall-deploy")]
    pub(crate) call_sites: Option<Arc<[crate::deploy::scanner::CallSite]>>,
}

impl ExtractionCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, path: &Path) -> Option<&Arc<FileExtraction>> {
        self.entries.get(path).map(|entry| &entry.extraction)
    }

    pub fn fingerprint_of(&self, path: &Path) -> Option<Fingerprint> {
        self.entries.get(path).map(|entry| entry.fp)
    }

    pub(crate) fn entry(&self, path: &Path) -> Option<&CacheEntry> {
        self.entries.get(path)
    }

    pub(crate) fn disk_keys(&self) -> impl Iterator<Item = CacheKey> + '_ {
        self.entries.values().filter_map(|entry| entry.disk_key)
    }

    pub fn max_symbol_id(&self) -> u32 {
        self.max_symbol_id
    }

    pub fn update(&mut self, path: PathBuf, fp: Fingerprint, extraction: Arc<FileExtraction>) {
        self.update_entry(
            path,
            fp,
            extraction,
            None,
            #[cfg(feature = "metacall-deploy")]
            None,
        );
    }

    pub(crate) fn update_entry(
        &mut self,
        path: PathBuf,
        fp: Fingerprint,
        extraction: Arc<FileExtraction>,
        disk_key: Option<CacheKey>,
        #[cfg(feature = "metacall-deploy")] call_sites: Option<
            Arc<[crate::deploy::scanner::CallSite]>,
        >,
    ) {
        if let Some(file_max) = extraction.symbols.iter().map(|s| s.id.to_raw()).max() {
            self.max_symbol_id = self.max_symbol_id.max(file_max);
        }
        // preserve prior on-disk key when an overlay replaces a disk entry in ram
        let disk_key = disk_key.or_else(|| self.entries.get(&path).and_then(|e| e.disk_key));
        self.entries.insert(
            path,
            CacheEntry {
                fp,
                extraction,
                disk_key,
                #[cfg(feature = "metacall-deploy")]
                call_sites,
            },
        );
    }

    pub fn remove(&mut self, path: &Path) {
        self.entries.remove(path);
    }

    /// remove entry and return any prior on-disk cache key so failed overlays don't drop it.
    pub(crate) fn remove_returning_disk_key(&mut self, path: &Path) -> Option<CacheKey> {
        self.entries.remove(path).and_then(|entry| entry.disk_key)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn paths(&self) -> impl Iterator<Item = &PathBuf> {
        self.entries.keys()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blake3_fingerprint_is_deterministic() {
        let content = b"fn main() { println!(\"hello\"); }";
        let fp1 = Fingerprint::of(content);
        let fp2 = Fingerprint::of(content);
        assert_eq!(fp1, fp2);
        assert_eq!(blake3::hash(content).as_bytes(), fp1.as_bytes());
    }

    #[test]
    fn cache_update_and_remove() {
        let mut cache = ExtractionCache::new();
        let path = PathBuf::from("foo.py");
        let fp = Fingerprint::of(b"def foo(): pass\n");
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
