//! workspace session owning incremental state, disk cache, and analysis assembly.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use rayon::prelude::*;

use crate::cache::{CacheKey, CacheStore, ExtractionCache, Fingerprint};
use crate::extractor::{self, ExtractOptions, MAX_SOURCE_BYTES};
use crate::input;
use crate::model::{
    Diagnostic, FileExtraction, IdGenerator, LangId, Severity, SnapshotId, SymbolId,
};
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

const PRUNE_WRITE_INTERVAL: usize = 64;

/// stateful session reused across editor edits and watch ticks.
pub struct Workspace {
    root: PathBuf,
    options: WorkspaceOptions,
    cache: ExtractionCache,
    store: Option<CacheStore>,
    /// disk keys preserved when a failed overlay temporarily evicts an in-ram entry
    preserved_disk_keys: HashMap<PathBuf, CacheKey>,
    /// disk files currently over the size cap so repeated ticks count unchanged, not added
    failed_disk: HashSet<PathBuf>,
    /// disk writes and removals accumulated since the last `store.prune`
    dirty_writes: usize,
    #[cfg(feature = "metacall-deploy")]
    empty_sites: Arc<[CallSite]>,
    snapshot_counter: u32,
}

enum FileOutcome {
    RamHit {
        fp: Fingerprint,
        extraction: Arc<FileExtraction>,
        #[cfg(feature = "metacall-deploy")]
        call_sites: Arc<[CallSite]>,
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
        from_overlay: bool,
        already_failed: bool,
    },
    ReadError {
        diagnostic: Diagnostic,
        retained: Option<(Fingerprint, Arc<FileExtraction>)>,
        #[cfg(feature = "metacall-deploy")]
        retained_sites: Option<Arc<[CallSite]>>,
    },
}

impl Workspace {
    pub fn new(root: impl Into<PathBuf>, options: WorkspaceOptions) -> Self {
        let raw_root = root.into();
        // only absolutize relative roots and only rebuild when `.` or `..` are present,
        // so already-clean absolute paths keep the exact form one-shot discovery uses on Windows
        let abs_root = if raw_root.is_absolute() {
            raw_root
        } else {
            std::path::absolute(&raw_root).unwrap_or(raw_root)
        };
        let normalized = if abs_root.components().any(|c| {
            matches!(
                c,
                std::path::Component::CurDir | std::path::Component::ParentDir
            )
        }) {
            normalize_lexical(&abs_root)
        } else {
            abs_root
        };
        let root = input::simplified_path(&normalized);
        let store = options.cache_dir.as_ref().map(CacheStore::open);
        Self {
            root,
            options,
            cache: ExtractionCache::new(),
            store,
            preserved_disk_keys: HashMap::new(),
            failed_disk: HashSet::new(),
            dirty_writes: 0,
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

    #[cfg(test)]
    pub(crate) fn cache_mut(&mut self) -> &mut ExtractionCache {
        &mut self.cache
    }

    pub fn store(&self) -> Option<&CacheStore> {
        self.store.as_ref()
    }

    fn live_disk_keys(&self) -> HashSet<CacheKey> {
        self.cache
            .disk_keys()
            .chain(self.preserved_disk_keys.values().copied())
            .collect()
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

        let mut diagnostics = pass.diagnostics;
        let analysis =
            pipeline::build_analysis(pass.extractions, &self.root, snapshot_id, &mut diagnostics);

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

        // skip BTreeMap when there are no overlays because discovery already returns sorted paths
        let targets: Vec<(PathBuf, LangId, Option<&Overlay>)> = if overlays.is_empty() {
            files
                .into_iter()
                .map(|(path, lang)| (path, lang, None))
                .collect()
        } else {
            // overlay language overrides disk when both exist
            let mut target_map: BTreeMap<PathBuf, (LangId, Option<&Overlay>)> = files
                .into_iter()
                .map(|(path, lang)| (path, (lang, None)))
                .collect();
            for overlay in overlays {
                if self
                    .options
                    .languages
                    .as_deref()
                    .is_some_and(|langs| !langs.contains(&overlay.lang))
                {
                    continue;
                }
                let simplified = input::simplified_path(&overlay.path);
                if simplified.starts_with(&self.root) {
                    target_map.insert(simplified, (overlay.lang, Some(overlay)));
                }
            }
            target_map
                .into_iter()
                .map(|(path, (lang, overlay))| (path, lang, overlay))
                .collect()
        };

        let extract_opts = ExtractOptions {
            skip_imports_and_refs: false,
            keep_text: false,
        };
        let keep_text = self.options.keep_text;
        let cache_ref = &self.cache;
        let failed_disk_ref = &self.failed_disk;
        let store_ref = self.store.as_ref();
        #[cfg(feature = "metacall-deploy")]
        let empty_sites = &self.empty_sites;

        // one parallel pass so each disk file is read and hashed at most once
        let outcomes: Vec<FileOutcome> = targets
            .par_iter()
            .map_init(Vec::new, |scratch, (path, lang, overlay)| {
                let local_ids = IdGenerator::<SymbolId>::new();
                let cached_entry = cache_ref.entry(path);
                if let Some(overlay) = overlay {
                    let was_modified = cached_entry.is_some() || failed_disk_ref.contains(path);
                    // validate uri and size before hashing or checking ram cache
                    if let Err(message) = validate_overlay_uri(&overlay.uri, path) {
                        return FileOutcome::Failed {
                            path: path.clone(),
                            lang: *lang,
                            message,
                            was_modified,
                            from_overlay: true,
                            already_failed: false,
                        };
                    }
                    if overlay.text.len() as u64 > MAX_SOURCE_BYTES {
                        return FileOutcome::Failed {
                            path: path.clone(),
                            lang: *lang,
                            message: extractor::SourceReadError::TooLarge.to_string(),
                            was_modified,
                            from_overlay: true,
                            already_failed: false,
                        };
                    }
                    let fp = Fingerprint::of(overlay.text.as_bytes());
                    if let Some(entry) = cached_entry
                        && entry.fp == fp
                        && entry.extraction.lang == *lang
                    {
                        return FileOutcome::RamHit {
                            fp,
                            extraction: Arc::clone(&entry.extraction),
                            #[cfg(feature = "metacall-deploy")]
                            call_sites: entry
                                .call_sites
                                .clone()
                                .unwrap_or_else(|| Arc::clone(empty_sites)),
                        };
                    }
                    let mut raw = extractor::extract_source_raw(
                        path,
                        *lang,
                        overlay.text.as_bytes(),
                        &local_ids,
                        &extract_opts,
                        #[cfg(feature = "metacall-deploy")]
                        true,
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
                            was_modified: cached_entry.is_some(),
                            from_overlay: false,
                            already_failed: failed_disk_ref.contains(path),
                        };
                    }
                    Err(extractor::SourceReadError::Io(err)) => {
                        return FileOutcome::ReadError {
                            diagnostic: Diagnostic {
                                path: path.clone(),
                                severity: Severity::Error,
                                message: format!("Failed to read file: {err}"),
                                source_range: None,
                            },
                            retained: cached_entry
                                .map(|entry| (entry.fp, Arc::clone(&entry.extraction))),
                            #[cfg(feature = "metacall-deploy")]
                            retained_sites: cached_entry.and_then(|entry| entry.call_sites.clone()),
                        };
                    }
                };
                let fp = Fingerprint::of(&bytes);

                // tier 1: ram hit
                if let Some(entry) = cached_entry
                    && entry.fp == fp
                    && entry.extraction.lang == *lang
                {
                    return FileOutcome::RamHit {
                        fp,
                        extraction: Arc::clone(&entry.extraction),
                        #[cfg(feature = "metacall-deploy")]
                        call_sites: entry
                            .call_sites
                            .clone()
                            .unwrap_or_else(|| Arc::clone(empty_sites)),
                    };
                }

                let was_modified = cached_entry.is_some() || failed_disk_ref.contains(path);

                // tier 2: disk cache hit
                let cache_key = store_ref.map(|_| CacheKey::from_fingerprint(*lang, fp));
                if let (Some(store), Some(key)) = (store_ref, cache_key.as_ref())
                    && let Some(mut entry) = store.get(key, path, *lang, &local_ids)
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
                let mut raw = extractor::extract_source_raw(
                    path,
                    *lang,
                    &bytes,
                    &local_ids,
                    &extract_opts,
                    #[cfg(feature = "metacall-deploy")]
                    true,
                );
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

        // skip id reservation when no fresh symbols were produced, so max_id == u32::MAX still succeeds on zero-delta ticks
        let fresh_symbols = outcomes
            .iter()
            .try_fold(0u32, |acc, outcome| match outcome {
                FileOutcome::Fresh { extraction, .. } => {
                    let count = u32::try_from(extraction.symbols.len()).ok()?;
                    acc.checked_add(count)
                }
                _ => Some(acc),
            })
            .ok_or(crate::Error::IdExhausted)?;

        let symbol_ids = if fresh_symbols > 0 {
            let max_id = self.cache.max_symbol_id();
            let next_symbol_id = max_id.checked_add(1).ok_or(crate::Error::IdExhausted)?;
            if next_symbol_id.checked_add(fresh_symbols).is_none() {
                return Err(crate::Error::IdExhausted);
            }
            Some(IdGenerator::<SymbolId>::with_start(next_symbol_id))
        } else {
            None
        };

        let mut change_set = ChangeSet::default();
        // borrow target paths directly so ram hits allocate zero PathBufs
        let seen: HashSet<&Path> = targets.iter().map(|(path, _, _)| path.as_path()).collect();

        let mut extractions: Vec<Arc<FileExtraction>> = Vec::with_capacity(outcomes.len());
        let mut fingerprints: Vec<Fingerprint> = Vec::with_capacity(outcomes.len());
        #[cfg(feature = "metacall-deploy")]
        let mut call_sites_out: Vec<Arc<[CallSite]>> = Vec::with_capacity(outcomes.len());
        let mut extra_diagnostics: Vec<Diagnostic> = discovery_diagnostics;

        // order stays sorted by path because `targets` came from sorted discovery or BTreeMap
        for outcome in outcomes {
            match outcome {
                FileOutcome::RamHit {
                    fp,
                    extraction,
                    #[cfg(feature = "metacall-deploy")]
                    call_sites,
                } => {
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
                    if let Some(ids) = &symbol_ids {
                        extractor::renumber(&mut extraction, ids);
                    }
                    let path = extraction.path.clone();
                    self.failed_disk.remove(&path);
                    let preserved = self.preserved_disk_keys.remove(&path);
                    let effective_disk_key = cache_key.or(preserved);
                    if wrote_disk {
                        self.dirty_writes = self.dirty_writes.saturating_add(1);
                    }
                    if was_modified {
                        change_set.files_modified += 1;
                    } else {
                        change_set.files_added += 1;
                    }
                    let arc = Arc::new(extraction);
                    #[cfg(feature = "metacall-deploy")]
                    let (sites_opt, sites_arc): (
                        Option<Arc<[CallSite]>>,
                        Arc<[CallSite]>,
                    ) = if call_sites.is_empty() {
                        (None, Arc::clone(&self.empty_sites))
                    } else {
                        let arc: Arc<[CallSite]> = call_sites.into();
                        (Some(Arc::clone(&arc)), arc)
                    };
                    self.cache.update_entry(
                        path,
                        fp,
                        Arc::clone(&arc),
                        effective_disk_key,
                        #[cfg(feature = "metacall-deploy")]
                        sites_opt,
                    );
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
                    from_overlay,
                    already_failed,
                } => {
                    if already_failed {
                        change_set.files_unchanged += 1;
                    } else if was_modified {
                        change_set.files_modified += 1;
                    } else {
                        change_set.files_added += 1;
                    }
                    // drop prior extraction so stale symbols do not linger; keep disk_key when only an overlay failed
                    if from_overlay {
                        if let Some(key) = self.cache.remove_returning_disk_key(&path) {
                            self.preserved_disk_keys.insert(path.clone(), key);
                        }
                    } else {
                        self.cache.remove(&path);
                        self.preserved_disk_keys.remove(&path);
                        self.failed_disk.insert(path.clone());
                    }
                    let failed = Arc::new(FileExtraction::failed(path, lang, message));
                    extractions.push(failed);
                    fingerprints.push(Fingerprint::of(&[]));
                    #[cfg(feature = "metacall-deploy")]
                    call_sites_out.push(Arc::clone(&self.empty_sites));
                }
                FileOutcome::ReadError {
                    diagnostic,
                    retained,
                    #[cfg(feature = "metacall-deploy")]
                    retained_sites,
                } => {
                    extra_diagnostics.push(diagnostic);
                    if let Some((fp, cached)) = retained {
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

        // unreadable files stay in `seen` so the stale sweep leaves prior entries alone.
        // cache, failed_disk, and preserved_disk_keys are mutually disjoint per path.
        let stale: Vec<PathBuf> = self
            .cache
            .paths()
            .chain(self.failed_disk.iter())
            .chain(self.preserved_disk_keys.keys())
            .filter(|path| !seen.contains(path.as_path()))
            .cloned()
            .collect();
        if !stale.is_empty() {
            change_set.files_removed += stale.len();
            if self.store.is_some() {
                self.dirty_writes = self.dirty_writes.saturating_add(stale.len());
            }
            for path in &stale {
                self.cache.remove(path);
                self.failed_disk.remove(path);
                self.preserved_disk_keys.remove(path);
            }
        }

        if self.dirty_writes >= PRUNE_WRITE_INTERVAL
            && let Some(store) = &self.store
        {
            let live_keys = self.live_disk_keys();
            if let Err(err) = store.prune(&live_keys) {
                tracing::debug!(%err, "cache prune skipped");
            } else {
                self.dirty_writes = 0;
            }
        }

        let mut diagnostics: Vec<Diagnostic> = extractions
            .iter()
            .flat_map(|file| file.diagnostics.iter().cloned())
            .collect();
        diagnostics.extend(extra_diagnostics);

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

/// collapse `.` and `..` lexically without resolving symlinks, matching editor URIs.
fn normalize_lexical(path: &Path) -> PathBuf {
    use std::path::Component;

    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn validate_overlay_uri(uri: &str, expected_path: &Path) -> Result<(), String> {
    let parsed =
        url::Url::parse(uri).map_err(|error| format!("invalid source URI '{uri}': {error}"))?;
    let uri_path = parsed.to_file_path().map_err(|()| {
        format!(
            "invalid source URI '{uri}': URI must use the file scheme and contain an absolute path"
        )
    })?;
    let simplified_uri_path = input::simplified_path(&uri_path);
    if simplified_uri_path != expected_path {
        return Err(format!(
            "overlay URI '{uri}' resolves to '{}' which does not match overlay path '{}'",
            simplified_uri_path.display(),
            expected_path.display()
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
        assert_eq!(snap2.change_set.files_added, 0);
        assert_eq!(snap2.change_set.files_unchanged, 1);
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

    #[test]
    fn relative_workspace_root_accepts_absolute_overlay() {
        // create tempdir under cwd so the relative path stays on the same drive on Windows
        let cwd = std::env::current_dir().unwrap();
        let dir = tempfile::tempdir_in(&cwd).unwrap();
        let name = dir.path().file_name().unwrap();
        let rel = PathBuf::from(".").join(name).join("..").join(name);
        assert!(!rel.is_absolute(), "test must pass a genuine relative root");

        let mut ws = Workspace::new(rel, WorkspaceOptions::default());
        assert!(ws.root().is_absolute());
        assert!(
            !ws.root()
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        );

        let ov = overlay(ws.root(), "virt.py", "def from_overlay(): pass\n");
        let snap = ws.update(&[ov]).unwrap();
        assert!(symbol_names(&snap.analysis.extractions).contains(&"from_overlay".to_string()));
    }

    #[test]
    fn overlays_respect_language_filter() {
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), "a.py", "def py_fn(): pass\n");
        let mut ws = Workspace::new(
            dir.path(),
            WorkspaceOptions {
                languages: Some(vec![LangId::Python]),
                ..Default::default()
            },
        );
        let mut js = overlay(dir.path(), "b.js", "function js_fn() {}\n");
        js.lang = LangId::JavaScript;

        let snap = ws.update(&[js]).unwrap();
        let names = symbol_names(&snap.analysis.extractions);
        assert!(names.contains(&"py_fn".to_string()));
        assert!(!names.contains(&"js_fn".to_string()));
    }

    #[test]
    fn failed_overlay_preserves_disk_cache_key_across_prune() {
        let dir = tempfile::tempdir().unwrap();
        let cache_dir = dir.path().join(".meta-ast");
        let a = write_file(dir.path(), "a.py", "def disk_a(): pass\n");
        let b = write_file(dir.path(), "b.py", "def disk_b(): pass\n");
        let mut ws = Workspace::new(
            dir.path(),
            WorkspaceOptions {
                cache_dir: Some(cache_dir),
                ..Default::default()
            },
        );
        ws.update(&[]).unwrap();

        // seed >256 stale blobs and prime dirty_writes so the next tick actually runs prune
        let store = ws.store().unwrap().clone();
        let mut scratch = Vec::new();
        let dummy = FileExtraction::empty(a.clone(), LangId::Python);
        let mut stale_key = None;
        for i in 0..260u32 {
            let key = CacheKey::from_fingerprint(LangId::Python, Fingerprint::of(&i.to_le_bytes()));
            if i == 0 {
                stale_key = Some(key);
            }
            store.put(
                &key,
                &dummy,
                #[cfg(feature = "metacall-deploy")]
                &[],
                &mut scratch,
            );
        }
        ws.dirty_writes = PRUNE_WRITE_INTERVAL - 1;

        let mut bad = overlay(dir.path(), "a.py", "def broken(): pass\n");
        bad.uri = "untitled:a.py".into();
        std::fs::write(&b, "def disk_b_v2(): pass\n").unwrap();
        ws.update(&[bad]).unwrap();

        let disk_key =
            CacheKey::from_fingerprint(LangId::Python, Fingerprint::of(b"def disk_a(): pass\n"));
        assert!(
            store
                .get(
                    &stale_key.unwrap(),
                    &a,
                    LangId::Python,
                    &crate::model::IdGenerator::new()
                )
                .is_none(),
            "prune must have run and removed stale blobs"
        );
        assert!(
            store
                .get(
                    &disk_key,
                    &a,
                    LangId::Python,
                    &crate::model::IdGenerator::new()
                )
                .is_some(),
            "failed overlay must not evict underlying disk cache blob"
        );

        // deleting a.py after a failed overlay must clean preserved_disk_keys and count removal
        std::fs::remove_file(&a).unwrap();
        let snap = ws.update(&[]).unwrap();
        assert_eq!(snap.change_set.files_removed, 1);
        assert!(!ws.live_disk_keys().contains(&disk_key));
    }

    #[test]
    fn mismatched_overlay_uri_is_rejected_even_on_matching_cached_text() {
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), "a.py", "def a(): pass\n");
        let mut ws = Workspace::new(dir.path(), WorkspaceOptions::default());
        ws.update(&[]).unwrap();

        let mut ov = overlay(dir.path(), "a.py", "def a(): pass\n");
        ov.uri = url::Url::from_file_path(dir.path().join("other.py"))
            .unwrap()
            .to_string()
            .into();

        let snap = ws.update(&[ov]).unwrap();
        assert_eq!(
            snap.diagnostics
                .iter()
                .filter(|d| d.severity == Severity::Error)
                .count(),
            1
        );
        assert!(snap.analysis.extractions[0].symbols.is_empty());
    }

    #[test]
    fn oversized_disk_file_recovers_when_shrunk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("huge.py");
        let mut file = std::fs::File::create(&path).unwrap();
        let line = b"# filler line\n";
        let mut written = 0usize;
        while written <= MAX_SOURCE_BYTES as usize {
            file.write_all(line).unwrap();
            written += line.len();
        }
        drop(file);

        let mut ws = Workspace::new(dir.path(), WorkspaceOptions::default());
        let snap1 = ws.update(&[]).unwrap();
        assert_eq!(snap1.change_set.files_added, 1);

        std::fs::write(&path, "def recovered(): pass\n").unwrap();
        let snap2 = ws.update(&[]).unwrap();
        assert_eq!(snap2.change_set.files_modified, 1);
        assert_eq!(snap2.change_set.files_added, 0);
        assert!(symbol_names(&snap2.analysis.extractions).contains(&"recovered".to_string()));
    }

    #[test]
    fn id_exhaustion_across_fresh_symbols_returns_error() {
        let dir = tempfile::tempdir().unwrap();
        write_file(dir.path(), "a.py", "def one(): pass\ndef two(): pass\n");
        let b = write_file(dir.path(), "b.py", "def seated(): pass\n");

        let mut ws = Workspace::new(dir.path(), WorkspaceOptions::default());
        let mut seated = FileExtraction::empty(b.clone(), LangId::Python);
        seated.symbols.push(Symbol {
            id: SymbolId::new(u32::MAX - 1).unwrap(),
            name: "seated".into(),
            kind: SymbolKind::Function,
            language: LangId::Python,
            file_path: b.clone(),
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
            b,
            Fingerprint::of(b"def seated(): pass\n"),
            Arc::new(seated),
        );

        assert!(matches!(ws.update(&[]), Err(crate::Error::IdExhausted)));
    }

    #[test]
    fn zero_delta_tick_succeeds_at_max_symbol_id() {
        let dir = tempfile::tempdir().unwrap();
        let b = write_file(dir.path(), "b.py", "def seated(): pass\n");
        let mut ws = Workspace::new(dir.path(), WorkspaceOptions::default());

        let mut seated = FileExtraction::empty(b.clone(), LangId::Python);
        seated.symbols.push(Symbol {
            id: SymbolId::new(u32::MAX).unwrap(),
            name: "seated".into(),
            kind: SymbolKind::Function,
            language: LangId::Python,
            file_path: b.clone(),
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
            b,
            Fingerprint::of(b"def seated(): pass\n"),
            Arc::new(seated),
        );

        // zero fresh symbols must not trigger IdExhausted
        let snap = ws.update(&[]).unwrap();
        assert_eq!(snap.change_set.files_unchanged, 1);

        // adding a new symbol at u32::MAX must fail cleanly with IdExhausted
        write_file(dir.path(), "a.py", "def one(): pass\n");
        assert!(matches!(ws.update(&[]), Err(crate::Error::IdExhausted)));
    }
}
