//! workspace session owning incremental state, disk cache, and analysis assembly.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use rayon::prelude::*;

use crate::cache::{CacheKey, CacheStore, ExtractionCache, Fingerprint};
use crate::extractor::{self, ExtractOptions, ExtractionIdGenerators, MAX_SOURCE_BYTES};
use crate::input;
use crate::model::{Diagnostic, FileExtraction, LangId, Severity, SnapshotId};
use crate::pipeline::{self, GraphAnalysis};

#[cfg(feature = "metacall-deploy")]
use crate::deploy::client_call::{self, ResolvedClientCall, ResolvedLoadTarget};
#[cfg(feature = "metacall-deploy")]
use crate::deploy::scanner::CallSite;

/// in-memory buffer text that overrides disk text during a workspace pass.
#[derive(Debug, Clone)]
pub struct Overlay {
    pub uri: Arc<str>,
    pub path: PathBuf,
    /// shared buffer text so ticks don't copy the full file.
    pub text: Arc<str>,
    pub version: i32,
    pub lang: LangId,
}

/// file delta counts for one workspace pass.
#[derive(Debug, Clone, Default)]
pub struct ChangeSet {
    pub files_added: usize,
    pub files_removed: usize,
    pub files_modified: usize,
    pub files_unchanged: usize,
}

#[derive(Debug, Clone, Default)]
pub struct WorkspaceOptions {
    pub languages: Option<Vec<LangId>>,
    /// disk cache dir (e.g. `root.join(".meta-ast")`); `None` keeps everything in memory.
    pub cache_dir: Option<PathBuf>,
    /// keep utf-8 source text on each `FileExtraction` so editors can convert ranges without re-reading disk.
    pub keep_text: bool,
}

/// output of one `Workspace::update` pass.
///
/// `fingerprints` and (with `metacall-deploy`) `call_sites` are parallel to
/// `analysis.extractions`, sharing the same `usize` file slot.
pub struct WorkspaceSnapshot {
    pub analysis: GraphAnalysis,
    pub fingerprints: Vec<Fingerprint>,
    pub change_set: ChangeSet,
    pub diagnostics: Vec<Diagnostic>,
    #[cfg(feature = "metacall-deploy")]
    pub call_sites: Vec<Arc<[CallSite]>>,
    #[cfg(feature = "metacall-deploy")]
    pub client_calls: Vec<ResolvedClientCall>,
    #[cfg(feature = "metacall-deploy")]
    pub load_targets: Vec<ResolvedLoadTarget>,
}

pub(crate) struct ExtractionPass {
    pub extractions: Vec<Arc<FileExtraction>>,
    pub fingerprints: Vec<Fingerprint>,
    pub change_set: ChangeSet,
    pub diagnostics: Vec<Diagnostic>,
    #[cfg(feature = "metacall-deploy")]
    pub call_sites: Vec<Arc<[CallSite]>>,
}

/// stateful session reused across editor edits and watch ticks.
pub struct Workspace {
    root: PathBuf,
    options: WorkspaceOptions,
    cache: ExtractionCache,
    store: Option<CacheStore>,
    /// last known on-disk cache key per path so prune keeps blobs for overlaid or unreadable files
    disk_keys: HashMap<PathBuf, CacheKey>,
    #[cfg(feature = "metacall-deploy")]
    call_sites: HashMap<PathBuf, Arc<[CallSite]>>,
    #[cfg(feature = "metacall-deploy")]
    empty_sites: Arc<[CallSite]>,
    snapshot_counter: u32,
}

enum FileOutcome {
    RamHit {
        path: PathBuf,
        fp: Fingerprint,
        extraction: Arc<FileExtraction>,
        #[cfg(feature = "metacall-deploy")]
        call_sites: Arc<[CallSite]>,
        cache_key: Option<CacheKey>,
    },
    Fresh {
        fp: Fingerprint,
        extraction: FileExtraction,
        #[cfg(feature = "metacall-deploy")]
        call_sites: Vec<CallSite>,
        was_modified: bool,
        cache_key: Option<CacheKey>,
        wrote_disk: bool,
    },
    Failed {
        path: PathBuf,
        lang: LangId,
        message: String,
        was_modified: bool,
    },
    ReadError {
        path: PathBuf,
        diagnostic: Diagnostic,
        retained: Option<Arc<FileExtraction>>,
        #[cfg(feature = "metacall-deploy")]
        retained_sites: Option<Arc<[CallSite]>>,
    },
}

impl Workspace {
    pub fn new(root: impl Into<PathBuf>, options: WorkspaceOptions) -> Self {
        let root = input::simplified_path(&root.into());
        let store = options.cache_dir.as_ref().map(CacheStore::open);
        Self {
            root,
            options,
            cache: ExtractionCache::new(),
            store,
            disk_keys: HashMap::new(),
            #[cfg(feature = "metacall-deploy")]
            call_sites: HashMap::new(),
            #[cfg(feature = "metacall-deploy")]
            empty_sites: Arc::from([]),
            snapshot_counter: 0,
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn cache(&self) -> &ExtractionCache {
        &self.cache
    }

    pub fn cache_mut(&mut self) -> &mut ExtractionCache {
        &mut self.cache
    }

    pub fn store(&self) -> Option<&CacheStore> {
        self.store.as_ref()
    }

    /// runs extraction, graph build, and (with `metacall-deploy`) client-call and file-load resolution.
    pub fn update(&mut self, overlays: &[Overlay]) -> Result<WorkspaceSnapshot, crate::Error> {
        let started = Instant::now();
        let pass = self.extract_pass(overlays)?;

        self.snapshot_counter = self
            .snapshot_counter
            .checked_add(1)
            .ok_or(crate::Error::IdExhausted)?;
        let snapshot_id =
            SnapshotId::new(self.snapshot_counter).ok_or(crate::Error::IdExhausted)?;

        let (analysis, graph_diagnostics) =
            pipeline::build_analysis(pass.extractions, &self.root, snapshot_id);

        let mut diagnostics = pass.diagnostics;
        diagnostics.extend(graph_diagnostics);

        #[cfg(feature = "metacall-deploy")]
        let mut analysis = analysis;
        #[cfg(feature = "metacall-deploy")]
        let (client_calls, load_targets) = {
            let refs: Vec<&CallSite> = pass
                .call_sites
                .iter()
                .flat_map(|sites| sites.iter())
                .collect();
            client_call::apply_client_calls_and_loads(
                &mut analysis,
                &refs,
                &self.root,
                &mut diagnostics,
            )
        };

        diagnostics.sort_by(|a, b| a.sort_key().cmp(&b.sort_key()));

        tracing::info!(
            total = analysis.extractions.len(),
            added = pass.change_set.files_added,
            removed = pass.change_set.files_removed,
            modified = pass.change_set.files_modified,
            unchanged = pass.change_set.files_unchanged,
            elapsed_ms = started.elapsed().as_millis(),
            "Workspace update complete",
        );

        Ok(WorkspaceSnapshot {
            analysis,
            fingerprints: pass.fingerprints,
            change_set: pass.change_set,
            diagnostics,
            #[cfg(feature = "metacall-deploy")]
            call_sites: pass.call_sites,
            #[cfg(feature = "metacall-deploy")]
            client_calls,
            #[cfg(feature = "metacall-deploy")]
            load_targets,
        })
    }

    /// incremental extraction pass: ram cache, then disk `CacheStore`, then one parse.
    pub(crate) fn extract_pass(
        &mut self,
        overlays: &[Overlay],
    ) -> Result<ExtractionPass, crate::Error> {
        let (files, discovery_diagnostics) =
            input::discover_files_with_diagnostics(&self.root, self.options.languages.as_deref())?;

        // overlay language overrides disk when both exist
        let mut target_map: BTreeMap<PathBuf, (LangId, Option<&Overlay>)> = files
            .into_iter()
            .map(|(path, lang)| (path, (lang, None)))
            .collect();
        for overlay in overlays {
            let simplified = input::simplified_path(&overlay.path);
            if simplified.starts_with(&self.root) {
                target_map.insert(simplified, (overlay.lang, Some(overlay)));
            }
        }
        let targets: Vec<(PathBuf, LangId, Option<&Overlay>)> = target_map
            .into_iter()
            .map(|(path, (lang, overlay))| (path, lang, overlay))
            .collect();

        let extract_opts = ExtractOptions {
            skip_imports_and_refs: false,
            keep_text: false,
        };
        let keep_text = self.options.keep_text;
        let cache_ref = &self.cache;
        let store_ref = self.store.as_ref();
        #[cfg(feature = "metacall-deploy")]
        let sites_ref = &self.call_sites;
        #[cfg(feature = "metacall-deploy")]
        let empty_sites = &self.empty_sites;

        // one parallel pass so each disk file is read and hashed at most once
        let outcomes: Vec<FileOutcome> = targets
            .par_iter()
            .map_init(Vec::new, |scratch, (path, lang, overlay)| {
                let local_ids = ExtractionIdGenerators::new();
                if let Some(overlay) = overlay {
                    let fp = Fingerprint::of(overlay.text.as_bytes());
                    if let Some(cached) = cache_ref.get(path)
                        && cache_ref.fingerprint_of(path) == Some(fp)
                        && cached.lang == *lang
                    {
                        return FileOutcome::RamHit {
                            path: path.clone(),
                            fp,
                            extraction: Arc::clone(cached),
                            #[cfg(feature = "metacall-deploy")]
                            call_sites: sites_ref
                                .get(path)
                                .cloned()
                                .unwrap_or_else(|| Arc::clone(empty_sites)),
                            cache_key: None,
                        };
                    }
                    let was_modified = cache_ref.fingerprint_of(path).is_some();
                    if let Err(message) = validate_overlay_uri(&overlay.uri) {
                        return FileOutcome::Failed {
                            path: path.clone(),
                            lang: *lang,
                            message,
                            was_modified,
                        };
                    }
                    if overlay.text.len() as u64 > MAX_SOURCE_BYTES {
                        return FileOutcome::Failed {
                            path: path.clone(),
                            lang: *lang,
                            message: extractor::SourceReadError::TooLarge.to_string(),
                            was_modified,
                        };
                    }
                    let mut raw = extractor::extract_source_raw(
                        path,
                        *lang,
                        overlay.text.as_bytes(),
                        &local_ids,
                        &extract_opts,
                    );
                    if keep_text {
                        raw.file.text = Some(Arc::clone(&overlay.text));
                    }
                    return FileOutcome::Fresh {
                        fp,
                        extraction: raw.file,
                        #[cfg(feature = "metacall-deploy")]
                        call_sites: raw.call_sites,
                        was_modified,
                        cache_key: None,
                        wrote_disk: false,
                    };
                }

                // read once and keep bytes for tier 2/3 and keep_text
                let bytes = match extractor::read_source_bytes(path) {
                    Ok(bytes) => bytes,
                    Err(extractor::SourceReadError::TooLarge) => {
                        return FileOutcome::Failed {
                            path: path.clone(),
                            lang: *lang,
                            message: extractor::SourceReadError::TooLarge.to_string(),
                            was_modified: cache_ref.fingerprint_of(path).is_some(),
                        };
                    }
                    Err(extractor::SourceReadError::Io(err)) => {
                        return FileOutcome::ReadError {
                            path: path.clone(),
                            diagnostic: Diagnostic {
                                path: path.clone(),
                                severity: Severity::Error,
                                message: format!("Failed to read file: {err}"),
                                source_range: None,
                            },
                            retained: cache_ref.get(path).cloned(),
                            #[cfg(feature = "metacall-deploy")]
                            retained_sites: sites_ref.get(path).cloned(),
                        };
                    }
                };
                let fp = Fingerprint::of(&bytes);

                // tier 1: ram hit
                if let Some(cached) = cache_ref.get(path)
                    && cache_ref.fingerprint_of(path) == Some(fp)
                    && cached.lang == *lang
                {
                    let cache_key = store_ref.map(|_| CacheKey::from_fingerprint(*lang, fp));
                    return FileOutcome::RamHit {
                        path: path.clone(),
                        fp,
                        extraction: Arc::clone(cached),
                        #[cfg(feature = "metacall-deploy")]
                        call_sites: sites_ref
                            .get(path)
                            .cloned()
                            .unwrap_or_else(|| Arc::clone(empty_sites)),
                        cache_key,
                    };
                }

                let was_modified = cache_ref.fingerprint_of(path).is_some();

                // tier 2: disk cache hit
                let cache_key = store_ref.map(|_| CacheKey::from_fingerprint(*lang, fp));
                if let (Some(store), Some(key)) = (store_ref, cache_key.as_ref())
                    && let Some(mut entry) = store.get(key, path, *lang, local_ids.symbols())
                {
                    if keep_text {
                        entry.file.text = String::from_utf8(bytes).ok().map(Arc::<str>::from);
                    }
                    return FileOutcome::Fresh {
                        fp,
                        extraction: entry.file,
                        #[cfg(feature = "metacall-deploy")]
                        call_sites: entry.call_sites,
                        was_modified,
                        cache_key,
                        wrote_disk: false,
                    };
                }

                // tier 3: single parse feeds symbols, imports, refs, and deploy call sites
                let mut raw =
                    extractor::extract_source_raw(path, *lang, &bytes, &local_ids, &extract_opts);
                if let (Some(store), Some(key)) = (store_ref, cache_key.as_ref()) {
                    store.put(
                        key,
                        &raw.file,
                        #[cfg(feature = "metacall-deploy")]
                        &raw.call_sites,
                        scratch,
                    );
                }
                if keep_text {
                    raw.file.text = String::from_utf8(bytes).ok().map(Arc::<str>::from);
                }
                FileOutcome::Fresh {
                    fp,
                    extraction: raw.file,
                    #[cfg(feature = "metacall-deploy")]
                    call_sites: raw.call_sites,
                    was_modified,
                    cache_key,
                    wrote_disk: store_ref.is_some(),
                }
            })
            .collect();

        // fail with an error before IdGenerator::reserve can panic past u32::MAX
        let max_id = self.cache.max_symbol_id();
        let next_symbol_id = max_id.checked_add(1).ok_or(crate::Error::IdExhausted)?;
        let fresh_symbols = outcomes
            .iter()
            .try_fold(0u32, |acc, outcome| match outcome {
                FileOutcome::Fresh { extraction, .. } => {
                    let count = u32::try_from(extraction.symbols.len()).ok()?;
                    acc.checked_add(count)
                }
                _ => Some(acc),
            });
        if fresh_symbols
            .and_then(|count| next_symbol_id.checked_add(count))
            .is_none()
        {
            return Err(crate::Error::IdExhausted);
        }
        let id_generators = ExtractionIdGenerators::with_symbol_start(next_symbol_id);

        let mut change_set = ChangeSet::default();
        let mut seen: HashSet<PathBuf> = HashSet::with_capacity(outcomes.len());
        let mut store_dirty = false;

        let mut extractions: Vec<Arc<FileExtraction>> = Vec::with_capacity(outcomes.len());
        let mut fingerprints: Vec<Fingerprint> = Vec::with_capacity(outcomes.len());
        #[cfg(feature = "metacall-deploy")]
        let mut call_sites_out: Vec<Arc<[CallSite]>> = Vec::with_capacity(outcomes.len());
        let mut extra_diagnostics: Vec<Diagnostic> = discovery_diagnostics;

        // order stays sorted by path because `targets` came from a BTreeMap
        for outcome in outcomes {
            match outcome {
                FileOutcome::RamHit {
                    path,
                    fp,
                    extraction,
                    #[cfg(feature = "metacall-deploy")]
                    call_sites,
                    cache_key,
                } => {
                    if let Some(key) = cache_key {
                        self.disk_keys.insert(path.clone(), key);
                    }
                    seen.insert(path);
                    change_set.files_unchanged += 1;
                    extractions.push(extraction);
                    fingerprints.push(fp);
                    #[cfg(feature = "metacall-deploy")]
                    call_sites_out.push(call_sites);
                }
                FileOutcome::Fresh {
                    fp,
                    mut extraction,
                    #[cfg(feature = "metacall-deploy")]
                    call_sites,
                    was_modified,
                    cache_key,
                    wrote_disk,
                } => {
                    extractor::renumber(&mut extraction, &id_generators);
                    let path = extraction.path.clone();
                    if let Some(key) = cache_key {
                        self.disk_keys.insert(path.clone(), key);
                        store_dirty |= wrote_disk;
                    }
                    if was_modified {
                        change_set.files_modified += 1;
                    } else {
                        change_set.files_added += 1;
                    }
                    let arc = Arc::new(extraction);
                    self.cache.update(path.clone(), fp, Arc::clone(&arc));
                    #[cfg(feature = "metacall-deploy")]
                    let sites_arc: Arc<[CallSite]> = if call_sites.is_empty() {
                        Arc::clone(&self.empty_sites)
                    } else {
                        let arc: Arc<[CallSite]> = call_sites.into();
                        self.call_sites.insert(path.clone(), Arc::clone(&arc));
                        arc
                    };
                    #[cfg(feature = "metacall-deploy")]
                    if sites_arc.is_empty() {
                        self.call_sites.remove(&path);
                    }
                    seen.insert(path);
                    extractions.push(arc);
                    fingerprints.push(fp);
                    #[cfg(feature = "metacall-deploy")]
                    call_sites_out.push(sites_arc);
                }
                FileOutcome::Failed {
                    path,
                    lang,
                    message,
                    was_modified,
                } => {
                    if was_modified {
                        change_set.files_modified += 1;
                    } else {
                        change_set.files_added += 1;
                    }
                    // drop any prior extraction so stale symbols do not linger after failure
                    self.cache.remove(&path);
                    self.disk_keys.remove(&path);
                    #[cfg(feature = "metacall-deploy")]
                    self.call_sites.remove(&path);
                    seen.insert(path.clone());
                    let failed = Arc::new(FileExtraction::failed(path, lang, message));
                    extractions.push(failed);
                    fingerprints.push(Fingerprint::of(&[]));
                    #[cfg(feature = "metacall-deploy")]
                    call_sites_out.push(Arc::clone(&self.empty_sites));
                }
                FileOutcome::ReadError {
                    path,
                    diagnostic,
                    retained,
                    #[cfg(feature = "metacall-deploy")]
                    retained_sites,
                } => {
                    seen.insert(path.clone());
                    extra_diagnostics.push(diagnostic);
                    if let Some(cached) = retained {
                        let fp = self
                            .cache
                            .fingerprint_of(&path)
                            .unwrap_or_else(|| Fingerprint::of(&[]));
                        change_set.files_unchanged += 1;
                        extractions.push(cached);
                        fingerprints.push(fp);
                        #[cfg(feature = "metacall-deploy")]
                        call_sites_out
                            .push(retained_sites.unwrap_or_else(|| Arc::clone(&self.empty_sites)));
                    }
                }
            }
        }

        // unreadable files stay in `seen` so the stale sweep leaves prior entries alone
        let stale: Vec<PathBuf> = self
            .cache
            .paths()
            .filter(|path| !seen.contains(*path))
            .cloned()
            .collect();
        if !stale.is_empty() {
            change_set.files_removed += stale.len();
            store_dirty = true;
            for path in &stale {
                self.cache.remove(path);
                self.disk_keys.remove(path);
                #[cfg(feature = "metacall-deploy")]
                self.call_sites.remove(path);
            }
        }

        if store_dirty && let Some(store) = &self.store {
            let live_keys: HashSet<CacheKey> = self.disk_keys.values().copied().collect();
            if let Err(err) = store.prune(&live_keys) {
                tracing::debug!(%err, "cache prune skipped");
            }
        }

        let mut diagnostics: Vec<Diagnostic> = extractions
            .iter()
            .flat_map(|file| file.diagnostics.iter().cloned())
            .collect();
        diagnostics.extend(extra_diagnostics);
        diagnostics.sort_by(|a, b| a.sort_key().cmp(&b.sort_key()));

        Ok(ExtractionPass {
            extractions,
            fingerprints,
            change_set,
            diagnostics,
            #[cfg(feature = "metacall-deploy")]
            call_sites: call_sites_out,
        })
    }
}

fn validate_overlay_uri(uri: &str) -> Result<(), String> {
    let parsed =
        url::Url::parse(uri).map_err(|error| format!("invalid source URI '{uri}': {error}"))?;
    if parsed.to_file_path().is_err() {
        return Err(format!(
            "invalid source URI '{uri}': URI must use the file scheme and contain an absolute path"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;
    use crate::model::{LineColumn, SourceRange, Symbol, SymbolId, SymbolKind};

    fn write_file(root: &Path, name: &str, content: &str) -> PathBuf {
        let path = root.join(name);
        std::fs::write(&path, content).unwrap();
        path
    }

    fn overlay(root: &Path, name: &str, content: &str) -> Overlay {
        let path = root.join(name);
        let uri = url::Url::from_file_path(&path)
            .expect("absolute path")
            .to_string();
        Overlay {
            uri: uri.into(),
            path,
            text: content.into(),
            version: 1,
            lang: LangId::Python,
        }
    }

    fn symbol_names(extractions: &[Arc<FileExtraction>]) -> Vec<String> {
        extractions
            .iter()
            .flat_map(|file| file.symbols.iter().map(|s| s.name.clone()))
            .collect()
    }

    #[cfg(unix)]
    fn writes_as_root(path: &Path) -> bool {
        std::os::unix::fs::MetadataExt::uid(&std::fs::metadata(path).unwrap()) == 0
    }

    #[test]
    fn cold_analysis_populates_state() {
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), "a.py", "def foo(): pass\n");

        let mut ws = Workspace::new(dir.path(), WorkspaceOptions::default());
        let snap = ws.update(&[]).unwrap();

        assert!(snap.diagnostics.is_empty());
        assert_eq!(snap.change_set.files_added, 1);
        assert_eq!(snap.change_set.files_unchanged, 0);
        assert_eq!(snap.analysis.graph.file_count(), 1);
        assert_eq!(snap.analysis.graph.symbol_count(), 1);
        assert_eq!(ws.cache.len(), 1);
    }

    #[test]
    fn warm_analysis_reuses_cached_unchanged_files() {
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), "a.py", "def foo(): pass\n");
        write_file(dir.path(), "b.py", "def bar(): pass\n");

        let mut ws = Workspace::new(dir.path(), WorkspaceOptions::default());
        let snap1 = ws.update(&[]).unwrap();
        assert_eq!(snap1.change_set.files_added, 2);
        assert_eq!(snap1.analysis.graph.symbol_count(), 2);

        let snap2 = ws.update(&[]).unwrap();
        assert_eq!(snap2.change_set.files_unchanged, 2);
        assert_eq!(snap2.change_set.files_modified, 0);
        assert_eq!(snap2.change_set.files_added, 0);
        assert_eq!(snap2.change_set.files_removed, 0);
        assert_eq!(snap2.analysis.graph.symbol_count(), 2);
    }

    #[test]
    fn merged_extractions_stay_path_sorted() {
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), "b.py", "def bar(): pass\n");
        write_file(dir.path(), "a.py", "def foo(): pass\n");

        let mut ws = Workspace::new(dir.path(), WorkspaceOptions::default());
        let snap = ws.update(&[]).unwrap();
        let paths: Vec<_> = snap
            .analysis
            .extractions
            .iter()
            .map(|f| f.path.clone())
            .collect();
        let mut sorted = paths.clone();
        sorted.sort();
        assert_eq!(paths, sorted);
    }

    #[test]
    fn detects_modified_file_and_re_extracts() {
        let dir = tempfile::tempdir().unwrap();
        let a = write_file(dir.path(), "a.py", "def original(): pass\n");
        write_file(dir.path(), "b.py", "def bar(): pass\n");

        let mut ws = Workspace::new(dir.path(), WorkspaceOptions::default());
        let snap1 = ws.update(&[]).unwrap();
        assert_eq!(snap1.change_set.files_added, 2);
        assert_eq!(snap1.analysis.graph.symbol_count(), 2);

        std::fs::write(&a, "def modified(): pass\ndef extra(): pass\n").unwrap();

        let snap2 = ws.update(&[]).unwrap();
        assert_eq!(snap2.change_set.files_unchanged, 1);
        assert_eq!(snap2.change_set.files_modified, 1);
        assert_eq!(snap2.analysis.graph.symbol_count(), 3);

        let names: Vec<String> = snap2
            .analysis
            .graph
            .symbols()
            .map(|(_, s)| s.name.clone())
            .collect();
        assert!(names.contains(&"modified".to_string()));
        assert!(!names.contains(&"original".to_string()));
        assert!(names.contains(&"bar".to_string()));
    }

    #[test]
    fn detects_removed_file() {
        let dir = tempfile::tempdir().unwrap();
        let a = write_file(dir.path(), "a.py", "def foo(): pass\n");
        write_file(dir.path(), "b.py", "def bar(): pass\n");

        let mut ws = Workspace::new(dir.path(), WorkspaceOptions::default());
        let snap1 = ws.update(&[]).unwrap();
        assert_eq!(snap1.change_set.files_added, 2);
        assert_eq!(snap1.analysis.graph.file_count(), 2);

        std::fs::remove_file(&a).unwrap();

        let snap2 = ws.update(&[]).unwrap();
        assert_eq!(snap2.change_set.files_removed, 1);
        assert_eq!(snap2.analysis.graph.file_count(), 1);
        assert_eq!(ws.cache.len(), 1);
    }

    #[test]
    fn detects_added_file() {
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), "a.py", "def foo(): pass\n");

        let mut ws = Workspace::new(dir.path(), WorkspaceOptions::default());
        let snap1 = ws.update(&[]).unwrap();
        assert_eq!(snap1.change_set.files_added, 1);

        write_file(dir.path(), "b.py", "def bar(): pass\n");

        let snap2 = ws.update(&[]).unwrap();
        assert_eq!(snap2.change_set.files_added, 1);
        assert_eq!(snap2.analysis.graph.file_count(), 2);
    }

    #[test]
    fn symbol_ids_no_collision_on_re_extract() {
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), "a.py", "def one(): pass\n");
        write_file(dir.path(), "b.py", "def two(): pass\n");

        let mut ws = Workspace::new(dir.path(), WorkspaceOptions::default());
        let _ = ws.update(&[]).unwrap();

        write_file(dir.path(), "c.py", "def three(): pass\n");

        let snap = ws.update(&[]).unwrap();
        let mut ids: Vec<u32> = snap
            .analysis
            .graph
            .symbols()
            .map(|(id, _)| id.to_raw())
            .collect();
        ids.sort();
        assert_eq!(ids, vec![1, 2, 3]);
    }

    #[test]
    fn diff_counts_are_exact() {
        let dir = tempfile::tempdir().unwrap();
        let a = write_file(dir.path(), "a.py", "def a(): pass\n");
        write_file(dir.path(), "b.py", "def b(): pass\n");

        let mut ws = Workspace::new(dir.path(), WorkspaceOptions::default());
        let snap1 = ws.update(&[]).unwrap();
        assert_eq!(snap1.change_set.files_added, 2);
        assert_eq!(snap1.change_set.files_removed, 0);

        std::fs::remove_file(&a).unwrap();

        let snap2 = ws.update(&[]).unwrap();
        assert_eq!(snap2.change_set.files_removed, 1);
        assert_eq!(snap2.change_set.files_added, 0);
        assert_eq!(snap2.change_set.files_modified, 0);
        assert_eq!(snap2.change_set.files_unchanged, 1);
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_file_emits_diagnostic() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let a = write_file(dir.path(), "a.py", "def a(): pass\n");
        if writes_as_root(&a) {
            return;
        }

        let mut ws = Workspace::new(dir.path(), WorkspaceOptions::default());
        assert!(ws.update(&[]).unwrap().diagnostics.is_empty());

        let mut perms = std::fs::metadata(&a).unwrap().permissions();
        perms.set_mode(0o000);
        std::fs::set_permissions(&a, perms).unwrap();

        let snap2 = ws.update(&[]).unwrap();

        let mut perms = std::fs::metadata(&a).unwrap().permissions();
        perms.set_mode(0o644);
        let _ = std::fs::set_permissions(&a, perms);

        assert!(!snap2.diagnostics.is_empty());
    }

    #[test]
    fn empty_project_handled() {
        let dir = tempfile::tempdir().unwrap();
        let mut ws = Workspace::new(dir.path(), WorkspaceOptions::default());
        let snap = ws.update(&[]).unwrap();
        assert!(snap.diagnostics.is_empty());
        assert_eq!(snap.change_set.files_added, 0);
        assert_eq!(snap.analysis.graph.node_count(), 0);
    }

    #[test]
    fn overlay_overrides_disk_text() {
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), "a.py", "def disk(): pass\n");

        let mut ws = Workspace::new(dir.path(), WorkspaceOptions::default());
        let first = overlay(dir.path(), "a.py", "def from_buffer(): pass\n");
        let snap1 = ws.update(std::slice::from_ref(&first)).unwrap();
        assert_eq!(snap1.change_set.files_added, 1);
        let names = symbol_names(&snap1.analysis.extractions);
        assert!(names.contains(&"from_buffer".to_string()));
        assert!(!names.contains(&"disk".to_string()));

        let snap2 = ws.update(&[first]).unwrap();
        assert_eq!(snap2.change_set.files_unchanged, 1);

        let snap3 = ws.update(&[]).unwrap();
        assert_eq!(snap3.change_set.files_modified, 1);
        assert!(symbol_names(&snap3.analysis.extractions).contains(&"disk".to_string()));
    }

    #[test]
    fn overlay_adds_file_not_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let mut ws = Workspace::new(dir.path(), WorkspaceOptions::default());
        let pending = overlay(dir.path(), "new.py", "def fresh(): pass\n");
        let snap = ws.update(&[pending]).unwrap();
        assert_eq!(snap.change_set.files_added, 1);
        assert_eq!(snap.analysis.extractions.len(), 1);
        assert!(symbol_names(&snap.analysis.extractions).contains(&"fresh".to_string()));
    }

    #[test]
    fn overlay_outside_root_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let mut ws = Workspace::new(dir.path(), WorkspaceOptions::default());
        let outside = Overlay {
            uri: "file:///elsewhere.py".into(),
            path: PathBuf::from("/definitely/outside/elsewhere.py"),
            text: "def ignored(): pass\n".into(),
            version: 1,
            lang: LangId::Python,
        };
        let snap = ws.update(&[outside]).unwrap();
        assert!(snap.analysis.extractions.is_empty());
        assert_eq!(snap.change_set.files_added, 0);
    }

    #[cfg(unix)]
    #[test]
    fn read_failure_keeps_the_cached_entry() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let a = write_file(dir.path(), "a.py", "def kept(): pass\n");
        if writes_as_root(&a) {
            return;
        }

        let mut ws = Workspace::new(dir.path(), WorkspaceOptions::default());
        let first = ws.update(&[]).unwrap();
        assert_eq!(first.change_set.files_added, 1);
        let id_before = first.analysis.graph.symbols().next().unwrap().0.to_raw();

        let mut perms = std::fs::metadata(&a).unwrap().permissions();
        perms.set_mode(0o000);
        std::fs::set_permissions(&a, perms).unwrap();

        let second = ws.update(&[]).unwrap();
        assert_eq!(second.change_set.files_removed, 0);
        assert_eq!(second.change_set.files_unchanged, 1);
        assert_eq!(ws.cache.len(), 1);
        assert!(!second.diagnostics.is_empty());
        assert_eq!(second.analysis.extractions.len(), 1);
        assert_eq!(second.analysis.graph.file_count(), 1);
        assert!(
            second
                .analysis
                .graph
                .symbols()
                .any(|(_, symbol)| symbol.name == "kept")
        );
        let cached = Arc::clone(ws.cache.get(&input::simplified_path(&a)).unwrap());
        assert!(Arc::ptr_eq(&second.analysis.extractions[0], &cached));

        let mut perms = std::fs::metadata(&a).unwrap().permissions();
        perms.set_mode(0o644);
        std::fs::set_permissions(&a, perms).unwrap();

        let third = ws.update(&[]).unwrap();
        assert_eq!(third.change_set.files_unchanged, 1);
        assert_eq!(
            third.analysis.graph.symbols().next().unwrap().0.to_raw(),
            id_before
        );
    }

    #[test]
    fn id_exhaustion_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), "a.py", "def a(): pass\n");

        let mut ws = Workspace::new(dir.path(), WorkspaceOptions::default());
        let mut seated = FileExtraction::empty(dir.path().join("a.py"), LangId::Python);
        seated.symbols.push(Symbol {
            id: SymbolId::new(u32::MAX).unwrap(),
            name: "seated".into(),
            kind: SymbolKind::Function,
            language: LangId::Python,
            file_path: dir.path().join("a.py"),
            source_range: SourceRange {
                byte_start: 0,
                byte_end: 0,
                start: LineColumn { line: 0, column: 0 },
                end: LineColumn { line: 0, column: 0 },
            },
            name_range: None,
            visibility: None,
            signature: None,
            docstring: None,
            is_async: false,
        });
        ws.cache_mut().update(
            dir.path().join("a.py"),
            Fingerprint::of(b"stale"),
            Arc::new(seated),
        );

        assert!(ws.update(&[]).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn overlay_verbatim_path_shares_the_discovered_key() {
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), "a.py", "def shared(): pass\n");

        let mut ws = Workspace::new(dir.path(), WorkspaceOptions::default());
        let mut verbatim = overlay(dir.path(), "a.py", "def shared(): pass\n");
        verbatim.path = PathBuf::from(format!(r"\\?\{}", verbatim.path.display()));

        let snap1 = ws.update(std::slice::from_ref(&verbatim)).unwrap();
        assert_eq!(snap1.change_set.files_added, 1);
        assert_eq!(snap1.analysis.extractions.len(), 1);

        let snap2 = ws.update(&[verbatim]).unwrap();
        assert_eq!(snap2.change_set.files_unchanged, 1);
        assert_eq!(
            snap2.change_set.files_added + snap2.change_set.files_modified,
            0
        );
    }

    #[test]
    fn cache_fingerprint_matches_extracted_bytes_after_change() {
        let dir = tempfile::tempdir().unwrap();
        let a = write_file(dir.path(), "a.py", "def one(): pass\n");
        let mut ws = Workspace::new(dir.path(), WorkspaceOptions::default());
        let _ = ws.update(&[]).unwrap();

        std::fs::write(&a, "def two(): pass\n").unwrap();
        let snap = ws.update(&[]).unwrap();
        assert_eq!(snap.change_set.files_modified, 1);

        let disk = std::fs::read(&a).unwrap();
        assert_eq!(ws.cache.fingerprint_of(&a), Some(Fingerprint::of(&disk)));
        assert!(symbol_names(&snap.analysis.extractions).contains(&"two".to_string()));
    }

    #[test]
    fn oversized_file_reports_once_and_never_counts_as_removed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("huge.py");
        let mut file = std::fs::File::create(&path).unwrap();
        let line = b"# filler line\n";
        let cap = MAX_SOURCE_BYTES as usize;
        let mut written = 0usize;
        while written <= cap {
            file.write_all(line).unwrap();
            written += line.len();
        }
        drop(file);

        let mut ws = Workspace::new(dir.path(), WorkspaceOptions::default());
        let snap1 = ws.update(&[]).unwrap();
        assert_eq!(snap1.change_set.files_added, 1);
        assert_eq!(
            snap1
                .diagnostics
                .iter()
                .filter(|d| d.severity == Severity::Error)
                .count(),
            1
        );

        let snap2 = ws.update(&[]).unwrap();
        assert_eq!(snap2.change_set.files_removed, 0);
        assert_eq!(snap2.change_set.files_modified, 0);
        assert_eq!(snap2.change_set.files_added, 1);
        assert_eq!(
            snap2
                .diagnostics
                .iter()
                .filter(|d| d.severity == Severity::Error)
                .count(),
            1
        );
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_first_tick_counts_nothing() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let a = write_file(dir.path(), "a.py", "def a(): pass\n");
        if writes_as_root(&a) {
            return;
        }
        let mut perms = std::fs::metadata(&a).unwrap().permissions();
        perms.set_mode(0o000);
        std::fs::set_permissions(&a, perms).unwrap();

        let mut ws = Workspace::new(dir.path(), WorkspaceOptions::default());
        let snap = ws.update(&[]).unwrap();

        let mut perms = std::fs::metadata(&a).unwrap().permissions();
        perms.set_mode(0o644);
        let _ = std::fs::set_permissions(&a, perms);

        assert_eq!(snap.change_set.files_added, 0);
        assert_eq!(snap.change_set.files_unchanged, 0);
        assert_eq!(snap.change_set.files_removed, 0);
        assert_eq!(
            snap.diagnostics
                .iter()
                .filter(|d| d.severity == Severity::Error)
                .count(),
            1
        );
    }

    #[test]
    fn overlay_failure_reports_once() {
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), "a.py", "def disk(): pass\n");
        let mut ws = Workspace::new(dir.path(), WorkspaceOptions::default());
        let mut bad = overlay(dir.path(), "b.py", "def broken(): pass\n");
        bad.uri = "untitled:b.py".into();

        let snap = ws.update(&[bad]).unwrap();
        assert_eq!(
            snap.diagnostics
                .iter()
                .filter(|d| d.severity == Severity::Error)
                .count(),
            1
        );
    }

    #[test]
    fn overlay_language_change_forces_reextract() {
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), "a.py", "def shared(): pass\n");
        let mut ws = Workspace::new(dir.path(), WorkspaceOptions::default());

        let mut ts = overlay(dir.path(), "a.py", "def shared(): pass\n");
        ts.lang = LangId::TypeScript;
        let snap1 = ws.update(std::slice::from_ref(&ts)).unwrap();
        assert_eq!(snap1.change_set.files_added, 1);
        assert_eq!(snap1.analysis.extractions[0].lang, LangId::TypeScript);

        let snap2 = ws.update(&[ts]).unwrap();
        assert_eq!(snap2.change_set.files_unchanged, 1);
        assert_eq!(snap2.analysis.extractions[0].lang, LangId::TypeScript);

        let snap3 = ws.update(&[]).unwrap();
        assert_eq!(snap3.change_set.files_modified, 1);
        assert_eq!(snap3.change_set.files_unchanged, 0);
        assert_eq!(snap3.analysis.extractions.len(), 1);
        assert_eq!(snap3.analysis.extractions[0].lang, LangId::Python);
    }

    #[test]
    fn snapshot_id_allocation_is_monotonic() {
        let dir = tempfile::tempdir().unwrap();
        let mut ws = Workspace::new(dir.path(), WorkspaceOptions::default());
        let s1 = ws.update(&[]).unwrap().analysis.snapshot_id;
        let s2 = ws.update(&[]).unwrap().analysis.snapshot_id;
        assert_eq!(s1.to_raw(), 1);
        assert_eq!(s2.to_raw(), 2);
    }

    #[test]
    fn snapshot_counter_exhaustion_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let mut ws = Workspace::new(dir.path(), WorkspaceOptions::default());
        ws.snapshot_counter = u32::MAX;
        assert!(matches!(ws.update(&[]), Err(crate::Error::IdExhausted)));
    }
}
