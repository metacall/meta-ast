//! content-addressed cache for per-file extractions under `.meta-ast/`.
//!
//! blobs live at `<dir>/<xx>/<62-hex-chars>`, keyed by
//! `blake3(BUILD_STAMP || lang || fingerprint)` and encoded with `postcard`.
//! version or feature changes shift every key automatically; corrupt or
//! truncated blobs miss silently and get rewritten on the next pass.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::cache::Fingerprint;
use crate::model::{
    Diagnostic, FileExtraction, IdGenerator, LangId, Severity, SourceRange, Symbol, SymbolId,
    SymbolKind, UnresolvedImport, UnresolvedReference, Visibility,
};
use crate::output::write_atomic_unsynced;

#[cfg(feature = "metacall-deploy")]
use crate::deploy::scanner::{CallSite, CallSiteVariant};

pub const INDEX_DIR_NAME: &str = ".meta-ast";

const MIN_PRUNE_BLOBS: usize = 256;

// bump `layout=N` whenever `CachedFile` or any serialized model layout changes within one crate version.
#[cfg(feature = "metacall-deploy")]
const BUILD_STAMP: &[u8] = concat!(env!("CARGO_PKG_VERSION"), ":deploy=1:layout=1").as_bytes();
#[cfg(not(feature = "metacall-deploy"))]
const BUILD_STAMP: &[u8] = concat!(env!("CARGO_PKG_VERSION"), ":deploy=0:layout=1").as_bytes();

/// blake3 key for one cached file entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CacheKey([u8; 32]);

impl CacheKey {
    /// derive the key from an already-hashed fingerprint so source bytes are hashed once.
    pub fn from_fingerprint(lang: LangId, fp: Fingerprint) -> Self {
        Self::with_stamp(BUILD_STAMP, lang, fp)
    }

    pub(crate) fn with_stamp(stamp: &[u8], lang: LangId, fp: Fingerprint) -> Self {
        let mut hasher = blake3::Hasher::new();
        hasher.update(stamp);
        hasher.update(&[lang as u8]);
        hasher.update(fp.as_bytes());
        Self(*hasher.finalize().as_bytes())
    }

    /// stack hex buffer to avoid allocating a key string on every lookup.
    fn to_hex_buf(self) -> [u8; 64] {
        const DIGITS: &[u8; 16] = b"0123456789abcdef";
        let mut out = [0u8; 64];
        for (i, &byte) in self.0.iter().enumerate() {
            out[i * 2] = DIGITS[(byte >> 4) as usize];
            out[i * 2 + 1] = DIGITS[(byte & 0x0f) as usize];
        }
        out
    }

    fn from_hex_parts(prefix: &str, rest: &str) -> Option<Self> {
        if prefix.len() != 2 || rest.len() != 62 {
            return None;
        }
        let p = prefix.as_bytes();
        let r = rest.as_bytes();
        let mut out = [0u8; 32];
        out[0] = (hex_val(p[0])? << 4) | hex_val(p[1])?;
        for (i, slot) in out[1..].iter_mut().enumerate() {
            *slot = (hex_val(r[i * 2])? << 4) | hex_val(r[i * 2 + 1])?;
        }
        Some(Self(out))
    }
}

fn hex_val(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

pub struct CachedEntry {
    pub file: FileExtraction,
    #[cfg(feature = "metacall-deploy")]
    pub call_sites: Vec<CallSite>,
}

/// content-addressed disk store for per-file extractions.
#[derive(Debug, Clone)]
pub struct CacheStore {
    dir: PathBuf,
}

impl CacheStore {
    /// bucket dirs are created lazily on write, so opening a store touches nothing.
    pub fn open(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// returns `None` on missing, unreadable, or corrupt blobs so callers re-extract and heal in place.
    pub fn get(
        &self,
        key: &CacheKey,
        path: &Path,
        lang: LangId,
        id_gen: &IdGenerator<SymbolId>,
    ) -> Option<CachedEntry> {
        let blob_path = self.blob_path(key);
        let bytes = match fs::read(&blob_path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return None,
            Err(err) => {
                tracing::debug!(path = %blob_path.display(), %err, "cache read missed");
                return None;
            }
        };
        let decoded: CachedFile = match postcard::from_bytes(&bytes) {
            Ok(decoded) => decoded,
            Err(err) => {
                tracing::debug!(path = %blob_path.display(), %err, "cache decode missed");
                return None;
            }
        };
        Some(decoded.into_entry(path, lang, id_gen))
    }

    /// serializes borrowed slices into `scratch` to avoid cloning strings/vecs before the atomic write.
    pub fn put(
        &self,
        key: &CacheKey,
        extraction: &FileExtraction,
        #[cfg(feature = "metacall-deploy")] call_sites: &[CallSite],
        scratch: &mut Vec<u8>,
    ) {
        let payload = CachedFileRef::new(
            extraction,
            #[cfg(feature = "metacall-deploy")]
            call_sites,
        );
        scratch.clear();
        let buf = std::mem::take(scratch);
        match postcard::to_extend(&payload, buf) {
            Ok(filled) => *scratch = filled,
            Err(err) => {
                tracing::debug!(%err, "cache encode skipped");
                return;
            }
        }
        let blob_path = self.blob_path(key);
        if let Some(parent) = blob_path.parent()
            && let Err(err) = fs::create_dir_all(parent)
        {
            tracing::debug!(path = %parent.display(), %err, "cache mkdir skipped");
            return;
        }
        if let Err(err) = write_atomic_unsynced(&blob_path, scratch) {
            tracing::debug!(path = %blob_path.display(), %err, "cache write skipped");
        }
    }

    /// prunes stale blobs once total count exceeds `max(256, 2 * live_keys.len())`,
    /// leaving some slack so branch switches stay warm.
    pub fn prune(&self, live_keys: &HashSet<CacheKey>) -> io::Result<usize> {
        let entries = match fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(err) => return Err(err),
        };
        let threshold = live_keys.len().saturating_mul(2).max(MIN_PRUNE_BLOBS);
        let mut total = 0usize;
        let mut stale: Vec<PathBuf> = Vec::new();
        let mut buckets: Vec<PathBuf> = Vec::new();

        for entry in entries.flatten() {
            let bucket_path = entry.path();
            if !entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                continue;
            }
            let Some(prefix) = bucket_path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if prefix.len() != 2 || !prefix.bytes().all(|b| hex_val(b).is_some()) {
                continue;
            }
            let Ok(children) = fs::read_dir(&bucket_path) else {
                continue;
            };
            buckets.push(bucket_path.clone());
            for child in children.flatten() {
                if !child.file_type().is_ok_and(|ft| ft.is_file()) {
                    continue;
                }
                total += 1;
                let file_name = child.file_name();
                let is_live = file_name
                    .to_str()
                    .and_then(|rest| CacheKey::from_hex_parts(prefix, rest))
                    .is_some_and(|key| live_keys.contains(&key));
                if !is_live {
                    stale.push(child.path());
                }
            }
        }

        if total <= threshold {
            return Ok(0);
        }

        let mut removed = 0usize;
        for path in stale {
            if fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        }
        for bucket in buckets {
            // ignore non-empty bucket dirs
            let _ = fs::remove_dir(&bucket);
        }
        Ok(removed)
    }

    fn blob_path(&self, key: &CacheKey) -> PathBuf {
        let hex = key.to_hex_buf();
        let (prefix, rest) = hex.split_at(2);
        let prefix = std::str::from_utf8(prefix).unwrap_or("00");
        let rest = std::str::from_utf8(rest).unwrap_or("");
        // single allocation instead of two chained `Path::join` calls
        let mut out = PathBuf::with_capacity(self.dir.as_os_str().len() + 66);
        out.push(&self.dir);
        out.push(prefix);
        out.push(rest);
        out
    }
}

// write side borrows slices and drops fields the caller already knows (id, path, lang).
#[derive(Serialize)]
struct CachedFileRef<'a> {
    symbols: SymbolSliceRef<'a>,
    imports: &'a [UnresolvedImport],
    references: &'a [UnresolvedReference],
    diagnostics: DiagnosticSliceRef<'a>,
    ast_node_count: usize,
    #[cfg(feature = "metacall-deploy")]
    call_sites: CallSiteSliceRef<'a>,
}

impl<'a> CachedFileRef<'a> {
    fn new(
        extraction: &'a FileExtraction,
        #[cfg(feature = "metacall-deploy")] call_sites: &'a [CallSite],
    ) -> Self {
        Self {
            symbols: SymbolSliceRef(&extraction.symbols),
            imports: &extraction.imports,
            references: &extraction.references,
            diagnostics: DiagnosticSliceRef(&extraction.diagnostics),
            ast_node_count: extraction.ast_node_count,
            #[cfg(feature = "metacall-deploy")]
            call_sites: CallSiteSliceRef(call_sites),
        }
    }
}

struct SymbolSliceRef<'a>(&'a [Symbol]);

impl Serialize for SymbolSliceRef<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(self.0.iter().map(SymbolRef))
    }
}

#[derive(Serialize)]
struct SymbolRef<'a>(#[serde(with = "symbol_ref_serde")] &'a Symbol);

mod symbol_ref_serde {
    use super::*;
    use serde::ser::SerializeStruct;

    pub fn serialize<S: serde::Serializer>(sym: &&Symbol, s: S) -> Result<S::Ok, S::Error> {
        let mut st = s.serialize_struct("CachedSymbol", 8)?;
        st.serialize_field("name", &sym.name)?;
        st.serialize_field("kind", &sym.kind)?;
        st.serialize_field("source_range", &sym.source_range)?;
        st.serialize_field("name_range", &sym.name_range)?;
        st.serialize_field("visibility", &sym.visibility)?;
        st.serialize_field("signature", &sym.signature)?;
        st.serialize_field("docstring", &sym.docstring)?;
        st.serialize_field("is_async", &sym.is_async)?;
        st.end()
    }
}

struct DiagnosticSliceRef<'a>(&'a [Diagnostic]);

impl Serialize for DiagnosticSliceRef<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(self.0.iter().map(DiagnosticRef))
    }
}

#[derive(Serialize)]
struct DiagnosticRef<'a>(#[serde(with = "diagnostic_ref_serde")] &'a Diagnostic);

mod diagnostic_ref_serde {
    use super::*;
    use serde::ser::SerializeStruct;

    pub fn serialize<S: serde::Serializer>(diag: &&Diagnostic, s: S) -> Result<S::Ok, S::Error> {
        let mut st = s.serialize_struct("CachedDiagnostic", 3)?;
        st.serialize_field("severity", &diag.severity)?;
        st.serialize_field("message", &diag.message)?;
        st.serialize_field("source_range", &diag.source_range)?;
        st.end()
    }
}

#[cfg(feature = "metacall-deploy")]
struct CallSiteSliceRef<'a>(&'a [CallSite]);

#[cfg(feature = "metacall-deploy")]
impl Serialize for CallSiteSliceRef<'_> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(self.0.iter().map(CallSiteRef))
    }
}

#[cfg(feature = "metacall-deploy")]
#[derive(Serialize)]
struct CallSiteRef<'a>(#[serde(with = "call_site_ref_serde")] &'a CallSite);

#[cfg(feature = "metacall-deploy")]
mod call_site_ref_serde {
    use super::*;
    use serde::ser::SerializeStruct;

    pub fn serialize<S: serde::Serializer>(site: &&CallSite, s: S) -> Result<S::Ok, S::Error> {
        let mut st = s.serialize_struct("CachedCallSite", 8)?;
        st.serialize_field("variant", &site.variant)?;
        st.serialize_field("target_lang", &site.target_lang)?;
        st.serialize_field("scripts", &site.scripts)?;
        st.serialize_field("script_ranges", &site.script_ranges)?;
        st.serialize_field("function_name", &site.function_name)?;
        st.serialize_field("is_async", &site.is_async)?;
        st.serialize_field("source_range", &site.source_range)?;
        st.serialize_field("confidence", &site.confidence)?;
        st.end()
    }
}

// read side field order and types must stay byte-identical to CachedFileRef.
#[derive(Deserialize)]
struct CachedFile {
    symbols: Vec<CachedSymbol>,
    imports: Vec<UnresolvedImport>,
    references: Vec<UnresolvedReference>,
    diagnostics: Vec<CachedDiagnostic>,
    ast_node_count: usize,
    #[cfg(feature = "metacall-deploy")]
    call_sites: Vec<CachedCallSite>,
}

#[derive(Deserialize)]
struct CachedSymbol {
    name: String,
    kind: SymbolKind,
    source_range: SourceRange,
    name_range: Option<SourceRange>,
    visibility: Option<Visibility>,
    signature: Option<String>,
    docstring: Option<String>,
    is_async: bool,
}

#[derive(Deserialize)]
struct CachedDiagnostic {
    severity: Severity,
    message: String,
    source_range: Option<SourceRange>,
}

#[cfg(feature = "metacall-deploy")]
#[derive(Deserialize)]
struct CachedCallSite {
    variant: CallSiteVariant,
    target_lang: Option<String>,
    scripts: Vec<String>,
    script_ranges: Vec<Option<SourceRange>>,
    function_name: Option<String>,
    is_async: bool,
    source_range: Option<SourceRange>,
    confidence: f32,
}

impl CachedFile {
    fn into_entry(self, path: &Path, lang: LangId, id_gen: &IdGenerator<SymbolId>) -> CachedEntry {
        let symbols = self
            .symbols
            .into_iter()
            .map(|sym| Symbol {
                id: id_gen.next(),
                name: sym.name,
                kind: sym.kind,
                language: lang,
                file_path: path.to_path_buf(),
                source_range: sym.source_range,
                name_range: sym.name_range,
                visibility: sym.visibility,
                signature: sym.signature,
                docstring: sym.docstring,
                is_async: sym.is_async,
            })
            .collect();
        let diagnostics = self
            .diagnostics
            .into_iter()
            .map(|diag| Diagnostic {
                path: path.to_path_buf(),
                severity: diag.severity,
                message: diag.message,
                source_range: diag.source_range,
            })
            .collect();
        let file = FileExtraction {
            path: path.to_path_buf(),
            lang,
            symbols,
            imports: self.imports,
            references: self.references,
            diagnostics,
            ast_node_count: self.ast_node_count,
            text: None,
        };
        #[cfg(feature = "metacall-deploy")]
        let call_sites = self
            .call_sites
            .into_iter()
            .map(|site| CallSite {
                source_file: path.to_path_buf(),
                caller_lang: lang,
                variant: site.variant,
                target_lang: site.target_lang,
                scripts: site.scripts,
                script_ranges: site.script_ranges,
                function_name: site.function_name,
                is_async: site.is_async,
                source_range: site.source_range,
                confidence: site.confidence,
            })
            .collect();
        CachedEntry {
            file,
            #[cfg(feature = "metacall-deploy")]
            call_sites,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_key_hex_round_trip() {
        let fp = Fingerprint::of(b"def f(): pass\n");
        let key = CacheKey::from_fingerprint(LangId::Python, fp);
        let hex = key.to_hex_buf();
        let s = std::str::from_utf8(&hex).unwrap();
        let decoded = CacheKey::from_hex_parts(&s[..2], &s[2..]).unwrap();
        assert_eq!(key, decoded);
        assert!(CacheKey::from_hex_parts("zz", &s[2..]).is_none());
        assert!(CacheKey::from_hex_parts(&s[..2], "short").is_none());
    }

    #[test]
    fn cache_key_distinguishes_stamp_and_lang() {
        let fp = Fingerprint::of(b"x = 1\n");
        assert_ne!(
            CacheKey::with_stamp(b"v1", LangId::Python, fp),
            CacheKey::with_stamp(b"v2", LangId::Python, fp)
        );
        assert_ne!(
            CacheKey::with_stamp(b"v1", LangId::Python, fp),
            CacheKey::with_stamp(b"v1", LangId::JavaScript, fp)
        );
    }
}
