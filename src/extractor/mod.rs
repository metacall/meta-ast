//! Parallel file extraction orchestration.
//!
//! Uses rayon `par_iter` to read, parse, and extract symbols/imports/
//! references across files concurrently. Each file is processed
//! independently; errors are accumulated as diagnostics per file.
//!
//! Set `ExtractOptions::skip_imports_and_refs` to `true` when only
//! symbol listing is needed (e.g. inspect mode); skips the import and
//! reference query passes, roughly halving per-file extraction time.
//!
//! Set `ExtractOptions::keep_text` to `true` to retain the analyzed source text
//! on each extraction. An editor or language server needs it to convert ranges
//! against the exact bytes the analysis read, instead of re-reading a file that
//! may have changed. Off by default: the CLI does not need it and the text is
//! held for the lifetime of every extraction.

use std::path::Path;

use rayon::prelude::*;

use crate::model::LangId;
use crate::model::{Diagnostic, Severity};
use crate::model::{IdGenerator, Symbol, SymbolId};
use crate::parser;

pub use crate::model::FileExtraction;

/// Largest source file the extractor reads, in bytes.
///
/// A generated file above this size is reported and skipped: parsing it would
/// spike memory for a result no consumer can use, and the diagnostic keeps the
/// skip visible instead of silently dropping the file.
pub const MAX_SOURCE_BYTES: u64 = 8 * 1024 * 1024;

/// Why a source file could not be read.
#[derive(Debug)]
pub(crate) enum SourceReadError {
    /// The file could not be opened or read.
    Io(std::io::Error),
    /// The file exceeds `MAX_SOURCE_BYTES`.
    TooLarge,
}

impl std::fmt::Display for SourceReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SourceReadError::Io(error) => write!(f, "failed to read file: {error}"),
            SourceReadError::TooLarge => write!(
                f,
                "file is over the {MAX_SOURCE_BYTES} byte limit for a single source"
            ),
        }
    }
}

/// read one source file with the size cap enforced before and during the read.
///
/// metadata avoids reading 8 MiB on already-oversized files; `take` guards against
/// files that grow between stat and read.
pub(crate) fn read_source_bytes(path: &Path) -> Result<Vec<u8>, SourceReadError> {
    use std::io::Read;
    let file = std::fs::File::open(path).map_err(SourceReadError::Io)?;
    let initial_cap = match file.metadata() {
        Ok(meta) if meta.len() > MAX_SOURCE_BYTES => return Err(SourceReadError::TooLarge),
        // +1 avoids a 2x realloc when `read_to_end` probes for EOF
        Ok(meta) => (meta.len() as usize).saturating_add(1),
        Err(_) => 0,
    };
    let mut bounded = file.take(MAX_SOURCE_BYTES + 1);
    let mut bytes = Vec::with_capacity(initial_cap);
    bounded
        .read_to_end(&mut bytes)
        .map_err(SourceReadError::Io)?;
    if bytes.len() as u64 > MAX_SOURCE_BYTES {
        return Err(SourceReadError::TooLarge);
    }
    Ok(bytes)
}

/// Controls what the extraction pass produces.
#[derive(Debug, Clone, Copy, Default)]
pub struct ExtractOptions {
    /// Skip import and reference extraction entirely; only extract symbols
    /// and AST node counts. Halves per-file extraction cost for pure
    /// symbol-inspection workflows.
    pub skip_imports_and_refs: bool,
    /// Retain the analyzed source text on each extraction. Off by default:
    /// the CLI does not need it, and an editor or language server uses it to
    /// convert ranges against the exact text the analysis read.
    pub keep_text: bool,
}

pub struct ExtractionResult {
    pub files: Vec<FileExtraction>,
}

pub fn extract(files: &[(std::path::PathBuf, LangId)]) -> ExtractionResult {
    extract_with_options(files, &ExtractOptions::default())
}

pub fn extract_with_options(
    files: &[(std::path::PathBuf, LangId)],
    opts: &ExtractOptions,
) -> ExtractionResult {
    // phase one parses in parallel with file-local numbering; phase two numbers in path order
    let mut file_extractions: Vec<FileExtraction> = files
        .par_iter()
        .map(|(path, lang)| {
            let local_ids = IdGenerator::<SymbolId>::new();
            extract_single_file(path, lang, &local_ids, opts)
        })
        .collect();

    file_extractions.sort_by(|a, b| a.path.cmp(&b.path));

    let symbol_ids = IdGenerator::<SymbolId>::new();
    for file in &mut file_extractions {
        renumber(file, &symbol_ids);
    }

    ExtractionResult {
        files: file_extractions,
    }
}

/// map file-local ids onto the shared generator in deterministic symbol order.
pub(crate) fn renumber(file: &mut FileExtraction, symbol_ids: &IdGenerator<SymbolId>) {
    if file.symbols.is_empty() {
        return;
    }
    let start = symbol_ids.reserve(file.symbols.len() as u32);
    // single-threaded over an already-reserved contiguous range, so no atomics needed
    for (offset, symbol) in file.symbols.iter_mut().enumerate() {
        symbol.id = SymbolId::new(start + offset as u32)
            .expect("reserved symbol id range stays within NonZeroU32");
    }
}

fn extract_single_file(
    path: &Path,
    lang: &LangId,
    symbol_ids: &IdGenerator<SymbolId>,
    opts: &ExtractOptions,
) -> FileExtraction {
    let source = match read_source_bytes(path) {
        Ok(source) => source,
        Err(error) => {
            return FileExtraction::failed(path.to_path_buf(), *lang, error.to_string());
        }
    };

    extract_source_raw(
        path,
        *lang,
        &source,
        symbol_ids,
        opts,
        #[cfg(feature = "metacall-deploy")]
        false,
    )
    .file
}

pub(crate) struct RawExtraction {
    pub file: FileExtraction,
    #[cfg(feature = "metacall-deploy")]
    pub call_sites: Vec<crate::deploy::scanner::CallSite>,
}

pub(crate) fn extract_source_raw(
    path: &Path,
    lang: LangId,
    source: &[u8],
    symbol_ids: &IdGenerator<SymbolId>,
    opts: &ExtractOptions,
    #[cfg(feature = "metacall-deploy")] scan_deploy_calls: bool,
) -> RawExtraction {
    let tree = match crate::parser::parse_tree(lang, source, path) {
        Ok(t) => t,
        Err(e) => {
            return RawExtraction {
                file: FileExtraction::failed(path.to_path_buf(), lang, e.to_string()),
                #[cfg(feature = "metacall-deploy")]
                call_sites: Vec::new(),
            };
        }
    };

    let metrics = parser::tree_metrics(&tree, source);
    let mut diags = Vec::new();

    if tree.root_node().has_error() {
        diags.push(Diagnostic {
            path: path.to_path_buf(),
            severity: Severity::Warning,
            message: format!(
                "file has {:.0}% parse errors, results may be incomplete",
                metrics.error_ratio * 100.0
            ),
            source_range: None,
        });
    }

    let (raw_symbols, symbol_diagnostics) =
        match crate::language::extract_symbols_for_checked(lang, &tree, source, path) {
            Ok(extracted) => extracted,
            Err(error) => {
                diags.push(Diagnostic {
                    path: path.to_path_buf(),
                    severity: Severity::Error,
                    message: format!("symbol extraction failed: {error}"),
                    source_range: None,
                });
                (Vec::new(), Vec::new())
            }
        };
    diags.extend(symbol_diagnostics);
    let symbols = raw_symbols
        .into_iter()
        .map(|raw| Symbol {
            id: symbol_ids.next(),
            name: raw.name.into_owned(),
            kind: raw.kind,
            language: lang,
            file_path: path.to_path_buf(),
            source_range: raw.source_range,
            name_range: raw.name_range,
            visibility: raw.visibility,
            signature: raw.signature.map(|s| s.into_owned()),
            docstring: raw.docstring.map(|s| s.into_owned()),
            is_async: raw.is_async,
        })
        .collect();

    let (imports, references, text_diagnostics) = if opts.skip_imports_and_refs {
        (Vec::new(), Vec::new(), Vec::new())
    } else {
        match crate::language::extract_imports_and_references_for_checked(lang, &tree, source, path)
        {
            Ok(extracted) => extracted,
            Err(error) => {
                diags.push(Diagnostic {
                    path: path.to_path_buf(),
                    severity: Severity::Error,
                    message: format!("import and reference extraction failed: {error}"),
                    source_range: None,
                });
                (Vec::new(), Vec::new(), Vec::new())
            }
        }
    };

    #[cfg(feature = "metacall-deploy")]
    let call_sites = if !scan_deploy_calls || opts.skip_imports_and_refs {
        Vec::new()
    } else {
        match crate::deploy::scanner::scan_file(lang, &tree, source, path) {
            Ok(sites) => sites,
            Err(error) => {
                diags.push(Diagnostic {
                    path: path.to_path_buf(),
                    severity: Severity::Error,
                    message: format!("deploy call site scan failed: {error}"),
                    source_range: None,
                });
                Vec::new()
            }
        }
    };

    let mut out = FileExtraction::empty(path.to_path_buf(), lang);
    out.symbols = symbols;
    out.imports = imports;
    out.references = references;
    out.diagnostics = diags;
    out.diagnostics.extend(text_diagnostics);
    out.ast_node_count = metrics.node_count;
    // Ranges index the analyzed bytes, so a lossy copy would shift every
    // offset. A file that is not valid UTF-8 keeps no text and the consumer
    // falls back to its own source lookup.
    if opts.keep_text {
        out.text = std::str::from_utf8(source)
            .ok()
            .map(std::sync::Arc::<str>::from);
    }
    RawExtraction {
        file: out,
        #[cfg(feature = "metacall-deploy")]
        call_sites,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn test_dir() -> PathBuf {
        let dir = std::env::temp_dir().join("meta_ast_test_extractor");
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    fn write_temp(name: &str, content: &[u8]) -> PathBuf {
        let path = test_dir().join(name);
        std::fs::write(&path, content).unwrap();
        path
    }

    #[test]
    fn symbol_ids_are_contiguous_in_path_order() {
        let dir = test_dir().join("numbering");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let mut files = Vec::new();
        for index in (0..24).rev() {
            let path = dir.join(format!("f{index:02}.py"));
            let body: String = (0..5)
                .map(|n| format!("def g{index}_{n}(): pass\n"))
                .collect();
            std::fs::write(&path, body).unwrap();
            files.push((path, LangId::Python));
        }

        let result = extract(&files);
        let mut per_file: Vec<(PathBuf, Vec<u32>)> = result
            .files
            .iter()
            .map(|file| {
                (
                    file.path.clone(),
                    file.symbols.iter().map(|s| s.id.to_raw()).collect(),
                )
            })
            .collect();
        per_file.sort_by(|a, b| a.0.cmp(&b.0));

        let mut next = 1u32;
        for (path, ids) in &per_file {
            assert_eq!(ids.len(), 5, "{}", path.display());
            assert_eq!(
                ids.first().copied(),
                Some(next),
                "ids of {} must start at {next} in path order",
                path.display()
            );
            let last = ids.last().copied().unwrap();
            assert_eq!(
                last,
                next + ids.len() as u32 - 1,
                "ids of {} must be contiguous",
                path.display()
            );
            next = last + 1;
        }
    }

    #[test]
    fn symbol_ids_are_stable_across_runs() {
        let dir = test_dir().join("stable_numbering");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let mut files = Vec::new();
        for index in 0..8 {
            let path = dir.join(format!("s{index}.py"));
            std::fs::write(
                &path,
                format!("def h{index}(): pass\ndef k{index}(): pass\n"),
            )
            .unwrap();
            files.push((path, LangId::Python));
        }

        let map = |result: ExtractionResult| {
            let mut entries: Vec<(String, u32)> = result
                .files
                .iter()
                .flat_map(|file| file.symbols.iter().map(|s| (s.name.clone(), s.id.to_raw())))
                .collect();
            entries.sort();
            entries
        };

        assert_eq!(map(extract(&files)), map(extract(&files)));
    }

    #[test]
    fn extract_single_python_file() {
        let path = write_temp("single.py", b"def hello(): pass\n");
        let result = extract(&[(path.clone(), LangId::Python)]);
        assert_eq!(result.files.len(), 1);
        assert!(!result.files[0].symbols.is_empty());
        assert!(result.files[0].diagnostics.is_empty());
        let names: Vec<&str> = result.files[0]
            .symbols
            .iter()
            .map(|s| s.name.as_str())
            .collect();
        assert!(names.contains(&"hello"));
    }

    #[test]
    fn extract_multiple_files_parallel() {
        let p1 = write_temp("file_a.py", b"def alpha(): pass\n");
        let p2 = write_temp("file_b.py", b"def beta(): pass\ndef gamma(): pass\n");
        let p3 = write_temp("file_c.py", b"class Delta: pass\n");

        let files = vec![
            (p1.clone(), LangId::Python),
            (p2.clone(), LangId::Python),
            (p3.clone(), LangId::Python),
        ];
        let result = extract(&files);
        let all_names: Vec<&str> = result
            .files
            .iter()
            .flat_map(|f| f.symbols.iter().map(|s| s.name.as_str()))
            .collect();
        assert!(all_names.contains(&"alpha"), "missing alpha: {all_names:?}");
        assert!(all_names.contains(&"beta"), "missing beta: {all_names:?}");
        assert!(all_names.contains(&"gamma"), "missing gamma: {all_names:?}");
        assert!(all_names.contains(&"Delta"), "missing Delta: {all_names:?}");
    }

    #[test]
    fn accumulate_diagnostics_on_malformed() {
        let path = test_dir().join("nonexistent_broken.py");
        let _ = std::fs::remove_file(&path);
        let result = extract(&[(path, LangId::Python)]);
        assert!(!result.files[0].diagnostics.is_empty());
    }

    #[test]
    fn partial_extraction_on_errors() {
        let valid = write_temp("valid_partial.py", b"def works(): pass\n");
        let broken = write_temp(
            "broken_partial.py",
            b"def broken(\n   # missing close paren and colon\n",
        );
        let result = extract(&[(valid.clone(), LangId::Python), (broken, LangId::Python)]);
        let names: Vec<&str> = result
            .files
            .iter()
            .flat_map(|f| f.symbols.iter().map(|s| s.name.as_str()))
            .collect();
        assert!(
            names.contains(&"works"),
            "valid file symbols should be present: {names:?}"
        );
    }

    #[test]
    fn output_deterministic() {
        let path = write_temp("deterministic.py", b"def foo(): pass\ndef bar(): pass\n");
        let files = vec![(path.clone(), LangId::Python)];

        let r1 = extract(&files);
        let r2 = extract(&files);

        let names1: Vec<String> = r1
            .files
            .iter()
            .flat_map(|f| f.symbols.iter().map(|s| s.name.clone()))
            .collect();
        let names2: Vec<String> = r2
            .files
            .iter()
            .flat_map(|f| f.symbols.iter().map(|s| s.name.clone()))
            .collect();
        assert_eq!(names1, names2);
    }

    #[test]
    fn text_retention_is_opt_in() {
        let path = test_dir().join("retained.py");
        let source = "def retained(): pass\n";
        std::fs::write(&path, source).unwrap();
        let files = [(path.clone(), LangId::Python)];

        let without = extract_with_options(&files, &ExtractOptions::default());
        assert_eq!(without.files[0].text, None);

        let opts = ExtractOptions {
            keep_text: true,
            ..ExtractOptions::default()
        };
        let from_disk = extract_with_options(&files, &opts);
        assert_eq!(from_disk.files[0].text.as_deref(), Some(source));
    }

    #[test]
    fn symbols_assigned_ids() {
        let path = write_temp("ids.py", b"def a(): pass\ndef b(): pass\ndef c(): pass\n");
        let result = extract(&[(path, LangId::Python)]);
        let ids: Vec<u32> = result.files[0]
            .symbols
            .iter()
            .map(|s| s.id.to_raw())
            .collect();
        let mut sorted_ids = ids.clone();
        sorted_ids.sort();
        assert_eq!(ids, sorted_ids, "IDs should be sequential");

        for window in sorted_ids.windows(2) {
            assert_eq!(window[1] - window[0], 1, "IDs should be consecutive");
        }

        let unique: std::collections::HashSet<u32> = ids.iter().copied().collect();
        assert_eq!(
            unique.len(),
            result.files[0].symbols.len(),
            "all IDs must be unique"
        );
    }

    #[test]
    fn parse_errors_are_reported_for_any_broken_tree() {
        let clean = write_temp("parse_clean.py", b"def ok(): pass\n");
        let slightly_broken = write_temp("parse_broken.py", b"def broken(\n   # no close paren\n");
        let heavily_broken = write_temp("parse_heavily_broken.py", b"@@@ ??? (((\n");
        let result = extract(&[
            (clean.clone(), LangId::Python),
            (slightly_broken.clone(), LangId::Python),
            (heavily_broken.clone(), LangId::Python),
        ]);

        let parse_diagnostics = |path: &PathBuf| -> usize {
            result
                .files
                .iter()
                .find(|f| &f.path == path)
                .unwrap()
                .diagnostics
                .iter()
                .filter(|d| d.message.contains("parse errors"))
                .count()
        };

        assert_eq!(parse_diagnostics(&clean), 0);
        assert!(parse_diagnostics(&slightly_broken) > 0);
        assert!(parse_diagnostics(&heavily_broken) > 0);
    }
    #[test]
    fn a_source_over_the_size_cap_is_reported_once() {
        use std::io::Write;

        let dir = test_dir().join("oversized");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("huge.py");

        let mut file = std::fs::File::create(&path).unwrap();
        let line = b"# filler line\n";
        let cap = 8 * 1024 * 1024;
        let mut written = 0usize;
        while written <= cap {
            file.write_all(line).unwrap();
            written += line.len();
        }
        drop(file);
        assert!(written > cap, "the file is over the cap");

        let result = extract_with_options(
            &[(path.clone(), LangId::Python)],
            &ExtractOptions::default(),
        );
        let extraction = &result.files[0];

        assert!(
            extraction.symbols.is_empty(),
            "an oversized file contributes no symbols"
        );
        let errors: Vec<&Diagnostic> = extraction
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.severity == Severity::Error)
            .collect();
        assert_eq!(
            errors.len(),
            1,
            "an oversized file reports exactly one error"
        );
        assert!(
            errors[0].message.contains("8388608"),
            "the error names the cap: {}",
            errors[0].message
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn two_passes_over_a_tree_agree() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/multi");
        let files = crate::input::discover_files(&root, None).unwrap();
        assert!(!files.is_empty(), "the fixture tree has files");

        let describe = |result: &ExtractionResult| -> Vec<String> {
            let mut described = Vec::new();
            for file in &result.files {
                described.push(format!("file {} {:?}", file.path.display(), file.lang));
                for symbol in &file.symbols {
                    described.push(format!(
                        "symbol {} {} {:?} {}",
                        symbol.id.to_raw(),
                        symbol.name,
                        symbol.kind,
                        symbol.source_range.byte_start
                    ));
                }
                for import in &file.imports {
                    described.push(format!(
                        "import {} {}",
                        import.import_specifier, import.range.byte_start
                    ));
                }
                for reference in &file.references {
                    described.push(format!(
                        "reference {} {}",
                        reference.name, reference.range.byte_start
                    ));
                }
            }
            described
        };

        let first = extract_with_options(&files, &ExtractOptions::default());
        let second = extract_with_options(&files, &ExtractOptions::default());

        assert_eq!(
            describe(&first),
            describe(&second),
            "two passes over the same tree produce the same extraction"
        );
    }
}
