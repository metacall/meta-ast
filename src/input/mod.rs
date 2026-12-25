//! File discovery and language detection.
//!
//! Walks a directory tree, maps file extensions to `LangId` via a
//! pre-computed extension map, and returns sorted file lists.

use std::path::Path;

use crate::language::spec_for;
use crate::model::LangId;

use std::collections::HashMap;
use std::sync::LazyLock;

static EXT_MAP: LazyLock<HashMap<&'static str, LangId>> = LazyLock::new(|| {
    LangId::all()
        .iter()
        .flat_map(|&id| {
            let spec = spec_for(id);
            spec.extensions.iter().map(move |&ext| (ext, id))
        })
        .collect()
});

pub fn detect_language(path: &Path) -> Option<LangId> {
    let ext = path.extension()?.to_str()?;
    // stack-lowercase ascii extensions to avoid a heap String per walked file
    let bytes = ext.as_bytes();
    if bytes.len() > 16 || !bytes.is_ascii() {
        return None;
    }
    let mut buf = [0u8; 16];
    for (dst, &src) in buf.iter_mut().zip(bytes) {
        *dst = src.to_ascii_lowercase();
    }
    let lower = std::str::from_utf8(&buf[..bytes.len()]).ok()?;
    EXT_MAP.get(lower).copied()
}

/// Strip Windows verbatim prefix via `dunce` and return an owned path.
///
/// Use for filesystem walks and reads so downstream `std::fs` calls see a
/// consistent path on all platforms.
pub fn simplified_path(path: &Path) -> std::path::PathBuf {
    dunce::simplified(path).to_path_buf()
}

/// Return a portable display string for a path.
///
/// Applies `dunce::simplified`, converts lossy to UTF-8, and normalizes
/// backslashes to `/` on Windows only. On Unix a backslash stays a valid
/// filename char, so `a\b.py` and `a/b.py` remain distinct.
pub fn portable_path(path: &Path) -> String {
    let simplified = dunce::simplified(path);
    let value = simplified.to_string_lossy();
    #[cfg(windows)]
    {
        value.replace('\\', "/")
    }
    #[cfg(not(windows))]
    {
        value.into_owned()
    }
}

/// Discovered source files with the walk diagnostics collected alongside.
///
/// A file the walk cannot read is skipped with one Warning per path, so a
/// partial scan never looks complete.
pub type DiscoveryOutput = (
    Vec<(std::path::PathBuf, LangId)>,
    Vec<crate::model::Diagnostic>,
);

pub fn discover_files(
    root: &Path,
    languages: Option<&[LangId]>,
) -> Result<Vec<(std::path::PathBuf, LangId)>, std::io::Error> {
    discover_files_with_diagnostics(root, languages).map(|(files, _)| files)
}

/// Walk a directory tree like [`discover_files`], keeping walk errors.
///
/// A file the walk cannot read is skipped, and one Warning per skipped path
/// travels with the result, so a partial scan never looks complete.
/// Callers that report diagnostics take this variant; `discover_files` is
/// the best-effort listing for callers that cannot.
pub fn discover_files_with_diagnostics(
    root: &Path,
    languages: Option<&[LangId]>,
) -> Result<DiscoveryOutput, std::io::Error> {
    // Keep the root in the same form as the discovered paths.
    let root = simplified_path(root);
    let mut results = Vec::new();
    let mut diagnostics = Vec::new();

    if root.is_file() {
        if let Some(lang_id) = detect_language(&root)
            && languages.is_none_or(|langs| langs.contains(&lang_id))
        {
            // The walk branch strips the Windows verbatim prefix; the single file
            // branch must hand out the same key form.
            results.push((root.clone(), lang_id));
        }
        return Ok((results, diagnostics));
    }

    if !root.exists() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("path does not exist: {}", root.display()),
        ));
    }

    for entry in ignore::WalkBuilder::new(&root).build() {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                // WithPath carries the unreadable path; anything else
                // belongs to the walk root itself.
                let path = match &error {
                    ignore::Error::WithPath { path, .. } => simplified_path(path),
                    _ => root.clone(),
                };
                diagnostics.push(crate::model::Diagnostic {
                    path,
                    severity: crate::model::Severity::Warning,
                    message: format!("skipped during discovery: {error}"),
                    source_range: None,
                });
                continue;
            }
        };
        // check d_type and extension before allocating a simplified PathBuf; only stat symlinks
        let is_file = entry
            .file_type()
            .is_some_and(|ft| ft.is_file() || (ft.is_symlink() && entry.path().is_file()));
        if !is_file {
            continue;
        }
        let Some(lang_id) = detect_language(entry.path()) else {
            continue;
        };
        if languages.is_some_and(|langs| !langs.contains(&lang_id)) {
            continue;
        }
        results.push((simplified_path(entry.path()), lang_id));
    }

    results.sort_by(|a, b| a.0.cmp(&b.0));
    diagnostics.sort_by(|a, b| a.sort_key().cmp(&b.sort_key()));
    Ok((results, diagnostics))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::model::LangId;

    #[test]
    fn detect_python_extensions() {
        assert_eq!(
            detect_language(&PathBuf::from("foo.py")),
            Some(LangId::Python)
        );
        assert_eq!(
            detect_language(&PathBuf::from("foo.pyi")),
            Some(LangId::Python)
        );
    }

    #[test]
    fn detect_javascript_extensions() {
        assert_eq!(
            detect_language(&PathBuf::from("foo.js")),
            Some(LangId::JavaScript)
        );
        assert_eq!(
            detect_language(&PathBuf::from("foo.mjs")),
            Some(LangId::JavaScript)
        );
        assert_eq!(
            detect_language(&PathBuf::from("foo.cjs")),
            Some(LangId::JavaScript)
        );
    }

    #[test]
    fn detect_typescript_extensions() {
        assert_eq!(
            detect_language(&PathBuf::from("foo.ts")),
            Some(LangId::TypeScript)
        );
        assert_eq!(
            detect_language(&PathBuf::from("foo.cts")),
            Some(LangId::TypeScript)
        );
        assert_eq!(
            detect_language(&PathBuf::from("foo.mts")),
            Some(LangId::TypeScript)
        );
    }

    #[test]
    fn detect_tsx_extension() {
        assert_eq!(
            detect_language(&PathBuf::from("foo.tsx")),
            Some(LangId::Tsx)
        );
        assert_ne!(
            detect_language(&PathBuf::from("foo.tsx")),
            Some(LangId::TypeScript)
        );
    }

    #[test]
    fn detect_c_cpp_extensions() {
        assert_eq!(detect_language(&PathBuf::from("foo.c")), Some(LangId::C));
        assert_eq!(detect_language(&PathBuf::from("foo.cc")), Some(LangId::Cpp));
        assert_eq!(
            detect_language(&PathBuf::from("foo.cpp")),
            Some(LangId::Cpp)
        );
        assert_eq!(
            detect_language(&PathBuf::from("foo.cxx")),
            Some(LangId::Cpp)
        );
    }

    #[test]
    fn detect_rust_go() {
        assert_eq!(
            detect_language(&PathBuf::from("foo.rs")),
            Some(LangId::Rust)
        );
        assert_eq!(detect_language(&PathBuf::from("foo.go")), Some(LangId::Go));
    }

    #[test]
    fn detect_unknown_returns_none() {
        assert_eq!(detect_language(&PathBuf::from("foo.md")), None);
        assert_eq!(detect_language(&PathBuf::from("foo.txt")), None);
        assert_eq!(detect_language(&PathBuf::from("README")), None);
    }

    #[test]
    fn detect_case_insensitive() {
        assert_eq!(
            detect_language(&PathBuf::from("foo.PY")),
            Some(LangId::Python)
        );
        assert_eq!(
            detect_language(&PathBuf::from("foo.Rs")),
            Some(LangId::Rust)
        );
    }

    #[test]
    fn discover_files_finds_fixtures() {
        let root = PathBuf::from("tests/fixtures/python");
        let files = discover_files(&root, None).unwrap();
        assert!(!files.is_empty());
        assert!(files.iter().all(|(_, lang)| *lang == LangId::Python));
    }

    #[test]
    fn discover_files_filters_by_language() {
        let root = PathBuf::from("tests/fixtures/mixed");
        let files = discover_files(&root, Some(&[LangId::Python])).unwrap();
        assert!(files.iter().all(|(_, lang)| *lang == LangId::Python));
        assert!(!files.is_empty());
    }

    #[test]
    fn discover_files_empty_dir() {
        let tmp = std::env::temp_dir().join("meta_ast_test_empty");
        std::fs::create_dir_all(&tmp).unwrap();
        let files = discover_files(&tmp, None).unwrap();
        assert!(files.is_empty());
        std::fs::remove_dir(&tmp).unwrap();
    }

    #[test]
    fn discover_single_file() {
        let path = PathBuf::from("tests/fixtures/python/simple_functions.py");
        let files = discover_files(&path, None).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].1, LangId::Python);
    }

    #[test]
    fn discover_single_file_honors_language_filter() {
        let path = PathBuf::from("tests/fixtures/mixed/app.py");
        let matching = discover_files(&path, Some(&[LangId::Python])).unwrap();
        assert_eq!(matching.len(), 1);
        assert_eq!(matching[0].1, LangId::Python);

        let excluded = discover_files(&path, Some(&[LangId::Go])).unwrap();
        assert!(excluded.is_empty());
    }

    #[test]
    fn discover_files_respects_gitignore() {
        let root = PathBuf::from("tests/fixtures/mixed");
        let files = discover_files(&root, None).unwrap();
        let paths: Vec<_> = files
            .iter()
            .map(|(p, _)| p.file_name().unwrap().to_str().unwrap())
            .collect();
        assert!(
            !paths.contains(&"test.generated.py"),
            "gitignored file should be excluded"
        );
    }

    #[test]
    fn discover_files_sorted() {
        let root = PathBuf::from("tests/fixtures/mixed");
        let files = discover_files(&root, None).unwrap();
        let paths: Vec<_> = files.iter().map(|(p, _)| p).collect();
        let mut sorted = paths.clone();
        sorted.sort();
        assert_eq!(paths, sorted);
    }

    #[test]
    fn ext_map_covers_all_catalog_extensions() {
        for id in LangId::all() {
            let spec = spec_for(id);
            for &ext in spec.extensions {
                assert_eq!(
                    detect_language(&PathBuf::from(format!("foo.{ext}"))),
                    Some(id),
                    "extension {ext:?} should map to {id:?}"
                );
            }
        }
    }

    #[test]
    fn portable_path_uses_dunce_and_preserves_unix_backslash() {
        use std::path::Path;
        let slash = portable_path(Path::new("a/b.py"));
        let backslash = portable_path(Path::new("a\\b.py"));
        assert_eq!(slash, "a/b.py");
        #[cfg(not(windows))]
        assert_ne!(backslash, slash);
        #[cfg(windows)]
        assert_eq!(backslash, slash);
    }

    #[test]
    fn simplified_path_returns_owned_path() {
        use std::path::Path;
        let out = simplified_path(Path::new("a/b.py"));
        assert_eq!(out, PathBuf::from("a/b.py"));
    }

    #[test]
    fn header_extensions_are_detected() {
        assert_eq!(detect_language(&PathBuf::from("foo.h")), Some(LangId::C));
        assert_eq!(
            detect_language(&PathBuf::from("foo.hpp")),
            Some(LangId::Cpp)
        );
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_directory_reports_a_warning() {
        let root = std::env::temp_dir().join("meta_ast_discovery_unreadable");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.py"), "def a(): pass\n").unwrap();
        let sub = root.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("b.py"), "def b(): pass\n").unwrap();

        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&sub).unwrap().permissions();
        perms.set_mode(0o000);
        std::fs::set_permissions(&sub, perms).unwrap();

        // Root reads through permissions: nothing to provoke here.
        if std::fs::read_dir(&sub).is_ok() {
            let mut perms = std::fs::metadata(&sub).unwrap().permissions();
            perms.set_mode(0o755);
            let _ = std::fs::set_permissions(&sub, perms);
            let _ = std::fs::remove_dir_all(&root);
            return;
        }

        let (files, diagnostics) = discover_files_with_diagnostics(&root, None).unwrap();

        let mut perms = std::fs::metadata(&sub).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&sub, perms).unwrap();

        assert!(
            files.iter().any(|(path, _)| path.ends_with("a.py")),
            "the readable file is still listed"
        );
        assert!(
            files.iter().all(|(path, _)| !path.ends_with("b.py")),
            "the unreadable file is skipped"
        );
        assert_eq!(
            diagnostics.len(),
            1,
            "one skip, one warning: {diagnostics:?}"
        );
        assert_eq!(diagnostics[0].severity, crate::model::Severity::Warning);

        let _ = std::fs::remove_dir_all(&root);
    }
}
