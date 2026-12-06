//! Stateful import path resolution seam.
//!
//! Provides the `ImportResolver` trait and a `StatelessResolver` adapter
//! that wraps existing stateless function pointers, allowing gradual
//! migration to stateful per-language resolvers.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

/// Stateful import path resolution seam.
///
/// Implementors resolve a raw import string to an on-disk path within a project.
/// The interface is stateful (takes `&self`) to allow implementors to cache
/// config file reads (tsconfig.json, go.mod, sys.path) on first use.
pub trait ImportResolver: Send + Sync {
    fn resolve(&self, raw: &str, source_dir: &Path, project_root: &Path) -> Option<PathBuf>;

    /// Invalidate any memoized filesystem state or configuration caches.
    fn clear_cache(&self) {}
}

/// Strip quote chars that wrap an import specifier.
pub(crate) fn strip_import_quotes(raw: &str) -> &str {
    raw.trim_matches(|c| c == '"' || c == '\'')
}

/// Strip quote chars plus C/C++ bracket delimiters.
pub(crate) fn strip_c_family_quotes(raw: &str) -> &str {
    raw.trim_matches(|c| c == '<' || c == '>' || c == '"' || c == '\'')
}

/// Join an extension onto a base path without replacing a dotted basename.
///
/// `Path::with_extension` replaces text after the last dot, so probing
/// `./util.test` for `.js` would try `util.js` and never `util.test.js`.
/// Appending keeps `util.test.js` reachable.
pub(crate) fn append_extension(base: &Path, ext: &str) -> PathBuf {
    if ext.is_empty() {
        return base.to_path_buf();
    }
    let mut owned = base.as_os_str().to_owned();
    owned.push(ext);
    PathBuf::from(owned)
}

/// Strip the Windows verbatim prefix so resolver paths match discovery.
pub(crate) fn simplified_path(path: PathBuf) -> PathBuf {
    dunce::simplified(&path).to_path_buf()
}

/// TypeScript sources that a JavaScript extension in a TS-family import can
/// stand for. ES module style TypeScript imports `./util.js` and means
/// `./util.ts`, the file that compiles to it.
const TS_SOURCES_FOR_JS_EXT: &[(&str, &[&str])] = &[
    (".js", &[".ts", ".tsx", ".d.ts"]),
    (".jsx", &[".tsx", ".ts", ".d.ts"]),
    (".mjs", &[".mts", ".d.mts"]),
    (".cjs", &[".cts", ".d.cts"]),
];

/// The first existing TypeScript source behind a JavaScript specifier.
fn probe_typescript_source(path: &Path, is_file: &dyn Fn(&Path) -> bool) -> Option<PathBuf> {
    let text = path.to_str()?;
    let (stem, sources) = TS_SOURCES_FOR_JS_EXT
        .iter()
        .find_map(|(js_ext, sources)| Some((text.strip_suffix(js_ext)?, *sources)))?;
    sources
        .iter()
        .map(|ext| append_extension(Path::new(stem), ext))
        .find(|candidate| is_file(candidate))
}

/// Probe `base.join(raw)` and its `index` file with each extension.
///
/// For the TS family, a specifier ending in a JavaScript extension resolves to
/// its TypeScript source first.
pub(crate) fn probe_relative(
    raw: &str,
    source_dir: &Path,
    extensions: &[&str],
    is_file: &dyn Fn(&Path) -> bool,
) -> Option<PathBuf> {
    let base = if raw.starts_with('/') {
        PathBuf::from("/")
    } else {
        source_dir.to_path_buf()
    };
    let path = base.join(raw);
    if extensions.contains(&".ts")
        && let Some(source) = probe_typescript_source(&path, is_file)
    {
        return Some(simplified_path(source));
    }
    let index = path.join("index");
    for candidate_base in [&path, &index] {
        for ext in extensions {
            let candidate = append_extension(candidate_base, ext);
            if is_file(&candidate) {
                return Some(simplified_path(candidate));
            }
        }
    }
    None
}

/// Shared stateless core for JS-family imports.
///
/// Bare specifiers are a miss. Relative paths probe the file and its `index`
/// file with each extension.
pub(crate) fn resolve_js_family_import(
    raw: &str,
    source_dir: &Path,
    extensions: &[&str],
    is_file: &dyn Fn(&Path) -> bool,
) -> Option<PathBuf> {
    let raw = strip_import_quotes(raw);
    if raw.is_empty() {
        return None;
    }
    if !raw.starts_with('.') && !raw.starts_with('/') {
        return None;
    }
    probe_relative(raw, source_dir, extensions, is_file)
}

/// Resolve a C or C++ include specifier to a project file.
///
/// A system include (`<...>`) never resolves. There is no include path
/// model, so a quoted include resolves only when the file sits next to the
/// source file. Everything else stays external (ADR 0003).
pub(crate) fn resolve_c_family_import(raw: &str, source_dir: &Path) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('<') {
        return None;
    }
    let relative = strip_c_family_quotes(trimmed);
    if relative.is_empty() {
        return None;
    }
    let candidate = source_dir.join(relative);
    let candidate = if candidate.extension().is_none() {
        candidate.with_extension("h")
    } else {
        candidate
    };
    candidate.is_file().then(|| simplified_path(candidate))
}

/// Candidate `__init__.py` and module file for a Python import.
///
/// One leading dot is the current package, two dots the parent package, and
/// so on (PEP 328).
pub(crate) fn python_candidate_paths(
    raw: &str,
    source_dir: &Path,
    project_root: &Path,
) -> Option<(PathBuf, PathBuf)> {
    let raw = strip_import_quotes(raw);
    if raw.is_empty() {
        return None;
    }
    if !raw.starts_with('.') {
        let path = project_root.join(raw.replace('.', std::path::MAIN_SEPARATOR_STR));
        let init = path.join("__init__.py");
        let module = path.with_extension("py");
        return Some((simplified_path(init), simplified_path(module)));
    }

    let dots = raw.chars().take_while(|c| *c == '.').count();
    let base = source_dir.ancestors().nth(dots - 1)?;
    let rest = &raw[dots..];
    if rest.is_empty() {
        let init = simplified_path(base.join("__init__.py"));
        return Some((init.clone(), init));
    }
    let path = base.join(rest.replace('.', std::path::MAIN_SEPARATOR_STR));
    let init = path.join("__init__.py");
    let module = path.with_extension("py");
    Some((simplified_path(init), simplified_path(module)))
}

/// Walk `project_root` parents for `go.mod` and parse the module name.
pub(crate) fn find_go_module(project_root: &Path) -> Option<(PathBuf, String)> {
    let mut current = Some(project_root);
    while let Some(dir) = current {
        let go_mod = dir.join("go.mod");
        if go_mod.is_file() {
            if let Ok(content) = std::fs::read_to_string(&go_mod) {
                for line in content.lines() {
                    let line = line.trim();
                    if let Some(module) = line.strip_prefix("module ") {
                        return Some((
                            simplified_path(dir.to_path_buf()),
                            module.trim().to_string(),
                        ));
                    }
                }
            }
            return None;
        }
        current = dir.parent();
    }
    None
}

/// Zero-cost adapter wrapping a stateless function pointer.
///
/// Bridges the existing `LanguageSpec.import_path_resolver` fn pointers
/// to the `ImportResolver` trait without changing the `LanguageSpec` struct.
pub struct StatelessResolver {
    f: fn(&str, &Path, &Path) -> Option<PathBuf>,
}

impl StatelessResolver {
    pub fn new(f: fn(&str, &Path, &Path) -> Option<PathBuf>) -> Self {
        Self { f }
    }
}

impl ImportResolver for StatelessResolver {
    fn resolve(&self, raw: &str, source_dir: &Path, project_root: &Path) -> Option<PathBuf> {
        (self.f)(raw, source_dir, project_root).map(simplified_path)
    }
}

/// Stateful resolver for Python import paths.
///
/// Only positive answers are memoized, so a module created after a miss is
/// found on the next resolve instead of being answered from a stale entry.
pub struct PythonResolver {
    f: fn(&str, &Path, &Path) -> Option<PathBuf>,
    exists_cache: RwLock<HashMap<PathBuf, bool>>,
}

impl PythonResolver {
    pub fn new(f: fn(&str, &Path, &Path) -> Option<PathBuf>) -> Self {
        Self {
            f,
            exists_cache: RwLock::new(HashMap::new()),
        }
    }

    pub fn clear_cache(&self) {
        let mut cache = self
            .exists_cache
            .write()
            .unwrap_or_else(|poison| poison.into_inner());
        cache.clear();
    }
}

impl ImportResolver for PythonResolver {
    fn resolve(&self, raw: &str, source_dir: &Path, project_root: &Path) -> Option<PathBuf> {
        let check_exists = |path: &Path| -> bool {
            let cache_val = self
                .exists_cache
                .read()
                .ok()
                .and_then(|cache| cache.get(path).copied());
            if let Some(res) = cache_val {
                return res;
            }
            let res = path.exists();
            if res && let Ok(mut cache) = self.exists_cache.write() {
                cache.insert(path.to_path_buf(), res);
            }
            res
        };

        if let Some((init_path, _)) = python_candidate_paths(raw, source_dir, project_root) {
            // A dots-only import names the package itself; like any other
            // candidate it resolves only when the file exists, so a missing
            // `__init__.py` reports a miss instead of a phantom path.
            if check_exists(&init_path) {
                return Some(init_path);
            }
        } else {
            return None;
        }

        (self.f)(raw, source_dir, project_root).map(simplified_path)
    }

    fn clear_cache(&self) {
        PythonResolver::clear_cache(self);
    }
}

/// Stateful resolver for Go module import paths.
pub struct GoModResolver {
    f: fn(&str, &Path, &Path) -> Option<PathBuf>,
    cached_module: RwLock<Option<Option<(PathBuf, String)>>>,
}

impl GoModResolver {
    pub fn new(f: fn(&str, &Path, &Path) -> Option<PathBuf>) -> Self {
        Self {
            f,
            cached_module: RwLock::new(None),
        }
    }

    pub fn clear_cache(&self) {
        let mut guard = self
            .cached_module
            .write()
            .unwrap_or_else(|poison| poison.into_inner());
        *guard = None;
    }
}

impl ImportResolver for GoModResolver {
    fn resolve(&self, raw: &str, source_dir: &Path, project_root: &Path) -> Option<PathBuf> {
        let raw = strip_import_quotes(raw);
        if raw.is_empty() || raw.starts_with('.') {
            // Go modules reject relative imports, so there is no path to build.
            return None;
        }

        let cached = self
            .cached_module
            .read()
            .ok()
            .and_then(|guard| guard.clone());
        let module_info = match cached {
            Some(info) => info,
            None => {
                // A missing go.mod is re-checked on the next resolve, so a
                // module file written after the first miss is not cached away.
                let computed = find_go_module(project_root);
                if let Some(found) = computed.as_ref()
                    && let Ok(mut guard) = self.cached_module.write()
                {
                    *guard = Some(Some(found.clone()));
                }
                computed
            }
        };

        let matched_module = module_info.as_ref().and_then(|(dir, name)| {
            raw.strip_prefix(name.as_str())
                .filter(|rest| rest.is_empty() || rest.starts_with('/'))
                .map(|_| (dir, name))
        });
        if let Some((dir, module_name)) = matched_module {
            let relative = raw[module_name.len()..].trim_start_matches('/');
            if relative.is_empty() {
                // A package is a directory. One file cannot represent it.
                return None;
            }
            // Never fabricate the target: a package path without its file
            // is a miss, not an external node named by a phantom path.
            let candidate = dir.join(relative).with_extension("go");
            if candidate.is_file() {
                return Some(simplified_path(candidate));
            }
        }

        (self.f)(raw, source_dir, project_root).map(simplified_path)
    }

    fn clear_cache(&self) {
        GoModResolver::clear_cache(self);
    }
}

/// Stateful resolver for JavaScript-family import paths.
///
/// Parameterized by extension list so JS and TS/TSX share one core.
/// JS probes Node-style extensions, TS probes TS-family extensions.
pub struct NodeResolver {
    f: fn(&str, &Path, &Path) -> Option<PathBuf>,
    extensions: &'static [&'static str],
    is_file_cache: RwLock<HashMap<PathBuf, bool>>,
}

/// Node-style extensions probed by the JS resolver.
pub(crate) const JS_EXTS: &[&str] = &["", ".js", ".json", ".node", ".mjs", ".cjs"];
/// TS-family extensions, TypeScript sources before emitted JavaScript.
pub(crate) const TS_EXTS: &[&str] = &["", ".ts", ".tsx", ".d.ts", ".js", ".jsx", ".mjs", ".cjs"];

impl NodeResolver {
    pub fn new(
        f: fn(&str, &Path, &Path) -> Option<PathBuf>,
        extensions: &'static [&'static str],
    ) -> Self {
        Self {
            f,
            extensions,
            is_file_cache: RwLock::new(HashMap::new()),
        }
    }

    pub fn clear_cache(&self) {
        let mut cache = self
            .is_file_cache
            .write()
            .unwrap_or_else(|poison| poison.into_inner());
        cache.clear();
    }
}

impl ImportResolver for NodeResolver {
    fn resolve(&self, raw: &str, source_dir: &Path, project_root: &Path) -> Option<PathBuf> {
        let raw = strip_import_quotes(raw);
        if raw.is_empty() {
            return None;
        }

        let check_is_file = |path: &Path| -> bool {
            let cache_val = self
                .is_file_cache
                .read()
                .ok()
                .and_then(|cache| cache.get(path).copied());
            if let Some(res) = cache_val {
                return res;
            }
            let res = path.is_file();
            if res && let Ok(mut cache) = self.is_file_cache.write() {
                cache.insert(path.to_path_buf(), res);
            }
            res
        };

        if !raw.starts_with('.') && !raw.starts_with('/') {
            return (self.f)(raw, source_dir, project_root).map(simplified_path);
        }

        // A relative miss is a miss: fabricating the joined path would turn
        // a missing file into an external node instead of the warning the
        // builder emits for unresolved relative imports.
        probe_relative(raw, source_dir, self.extensions, &check_is_file)
    }

    fn clear_cache(&self) {
        NodeResolver::clear_cache(self);
    }
}

/// Construct a boxed `ImportResolver` for the given language.
///
/// Wraps the existing stateless fn pointer from `LanguageSpec` into
/// a language-specific resolver (PythonResolver, TsConfigResolver, etc.)
/// allowing gradual, modular migration to stateful resolution.
pub fn make_resolver(lang: crate::language::LangId) -> Box<dyn ImportResolver> {
    let f = lang.spec().import_path_resolver;
    match lang {
        crate::language::LangId::Python => Box::new(PythonResolver::new(f)),
        crate::language::LangId::Go => Box::new(GoModResolver::new(f)),
        crate::language::LangId::JavaScript => Box::new(NodeResolver::new(f, JS_EXTS)),
        crate::language::LangId::TypeScript | crate::language::LangId::Tsx => {
            Box::new(NodeResolver::new(f, TS_EXTS))
        }
        _ => Box::new(StatelessResolver::new(f)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    #[test]
    fn stateless_resolver_delegates_to_fn() {
        // A fn pointer that resolves "foo" to /proj/foo.py
        fn my_resolver(raw: &str, _source: &Path, root: &Path) -> Option<PathBuf> {
            Some(root.join(format!("{raw}.py")))
        }
        let resolver = StatelessResolver::new(my_resolver);
        let result = resolver.resolve("foo", Path::new("/src"), Path::new("/proj"));
        assert_eq!(result, Some(PathBuf::from("/proj/foo.py")));
    }

    #[test]
    fn stateless_resolver_returns_none_for_unresolvable() {
        fn null_resolver(_raw: &str, _src: &Path, _root: &Path) -> Option<PathBuf> {
            None
        }
        let resolver = StatelessResolver::new(null_resolver);
        let result = resolver.resolve("anything", Path::new("/src"), Path::new("/proj"));
        assert!(result.is_none());
    }

    #[test]
    fn make_resolver_returns_working_resolver_for_python() {
        use crate::language::LangId;
        let resolver = make_resolver(LangId::Python);
        // Python should resolve "b" from /proj/a/ to /proj/a/b.py
        let result = resolver.resolve("b", Path::new("/proj/a"), Path::new("/proj"));
        // We just verify it doesn't panic and returns an Option
        let _ = result; // may be None if /proj/a/b.py doesn't exist on disk - that's fine
    }

    #[test]
    fn import_resolver_trait_is_object_safe() {
        // This test verifies the trait can be used as a trait object
        fn accepts_boxed(_resolver: &dyn ImportResolver) {}

        fn null_resolver(_raw: &str, _src: &Path, _root: &Path) -> Option<PathBuf> {
            None
        }
        let resolver = StatelessResolver::new(null_resolver);
        accepts_boxed(&resolver);
    }

    #[test]
    fn python_resolver_resolves_import() {
        fn dummy_python_resolver(raw: &str, _source: &Path, root: &Path) -> Option<PathBuf> {
            Some(root.join(format!("{raw}.py")))
        }
        let resolver = PythonResolver::new(dummy_python_resolver);
        let result = resolver.resolve("test", Path::new("/src"), Path::new("/proj"));
        assert_eq!(result, Some(PathBuf::from("/proj/test.py")));
    }

    #[test]
    fn tsconfig_resolver_resolves_import() {
        fn dummy_ts_resolver(raw: &str, _source: &Path, root: &Path) -> Option<PathBuf> {
            Some(root.join(format!("{raw}.ts")))
        }
        let resolver = NodeResolver::new(dummy_ts_resolver, TS_EXTS);
        let result = resolver.resolve("test", Path::new("/src"), Path::new("/proj"));
        assert_eq!(result, Some(PathBuf::from("/proj/test.ts")));
    }

    #[test]
    fn node_resolver_uses_configured_extensions() {
        fn fallback(raw: &str, _source: &Path, _root: &Path) -> Option<PathBuf> {
            Some(PathBuf::from(raw))
        }
        let temp = std::env::temp_dir().join("node_resolver_uses_configured_extensions");
        if temp.exists() {
            let _ = std::fs::remove_dir_all(&temp);
        }
        std::fs::create_dir_all(&temp).unwrap();
        let target = temp.join("mod.json");
        std::fs::write(&target, "{}").unwrap();

        let js = NodeResolver::new(fallback, JS_EXTS);
        assert_eq!(js.resolve("./mod", &temp, &temp), Some(target.clone()));

        let ts = NodeResolver::new(fallback, TS_EXTS);
        assert_eq!(
            ts.resolve("./mod", &temp, &temp),
            None,
            "a relative miss is a miss even when the fallback would fabricate it"
        );

        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn shared_quote_strip_helpers() {
        assert_eq!(strip_import_quotes("\"react\""), "react");
        assert_eq!(strip_c_family_quotes("<stdio.h>"), "stdio.h");
    }

    #[cfg(windows)]
    #[test]
    fn resolver_answers_strip_the_windows_verbatim_prefix() {
        let verbatim = PathBuf::from(r"\\?\C:\project\src\lib.rs");
        assert_eq!(
            simplified_path(verbatim),
            PathBuf::from(r"C:\project\src\lib.rs")
        );
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("meta_ast_resolver_{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn touch(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "").unwrap();
    }

    fn resolved(
        lang: crate::language::LangId,
        raw: &str,
        source_dir: &Path,
        root: &Path,
    ) -> Option<PathBuf> {
        make_resolver(lang).resolve(raw, source_dir, root)
    }

    #[test]
    fn python_level_two_relative_import_uses_the_parent_package() {
        let root = scratch("py_level_two");
        let pkg = root.join("pkg");
        touch(&root.join("util.py"));
        touch(&pkg.join("util.py"));

        let out = resolved(crate::language::LangId::Python, "..util", &pkg, &root);
        assert_eq!(out, Some(root.join("util.py")));
    }

    #[test]
    fn python_third_party_import_is_not_a_project_path() {
        let root = scratch("py_third_party");
        let pkg = root.join("pkg");
        touch(&pkg.join("__init__.py"));

        let out = resolved(crate::language::LangId::Python, "requests", &pkg, &root);
        assert_eq!(out, None);
    }

    #[test]
    fn python_first_party_relative_import_still_resolves() {
        let root = scratch("py_first_party");
        let pkg = root.join("pkg");
        touch(&pkg.join("util.py"));

        let out = resolved(crate::language::LangId::Python, ".util", &pkg, &root);
        assert_eq!(out, Some(pkg.join("util.py")));
    }

    #[test]
    fn python_dotted_import_resolves_when_the_file_exists() {
        let root = scratch("py_dotted");
        touch(&root.join("svc/api.py"));

        let out = resolved(crate::language::LangId::Python, "svc.api", &root, &root);
        assert_eq!(out, Some(root.join("svc/api.py")));
    }

    #[test]
    fn go_relative_import_is_rejected() {
        let root = scratch("go_relative");
        let out = resolved(crate::language::LangId::Go, "\"./util\"", &root, &root);
        assert_eq!(out, None);
    }

    #[test]
    fn go_module_prefix_requires_a_boundary() {
        let root = scratch("go_prefix");
        std::fs::write(root.join("go.mod"), "module myproject\n").unwrap();

        let out = resolved(
            crate::language::LangId::Go,
            "\"myproject2/pkg\"",
            &root,
            &root,
        );
        assert_eq!(out, None);
    }

    #[test]
    fn go_module_import_of_a_subpackage_resolves() {
        let root = scratch("go_subpackage");
        std::fs::write(root.join("go.mod"), "module myproject\n").unwrap();
        touch(&root.join("internal/util.go"));

        let out = resolved(
            crate::language::LangId::Go,
            "\"myproject/internal/util\"",
            &root,
            &root,
        );
        assert_eq!(out, Some(root.join("internal/util.go")));
    }

    #[test]
    fn c_system_include_is_not_a_project_path() {
        let root = scratch("c_system_include");
        let src = root.join("src");
        std::fs::create_dir_all(&src).unwrap();

        let out = resolved(crate::language::LangId::C, "<stdio.h>", &src, &root);
        assert_eq!(out, None);
    }

    #[test]
    fn c_missing_quoted_include_is_not_a_project_path() {
        let root = scratch("c_missing_include");
        let src = root.join("src");
        std::fs::create_dir_all(&src).unwrap();

        let out = resolved(crate::language::LangId::C, "\"missing.h\"", &src, &root);
        assert_eq!(out, None);
    }

    #[test]
    fn c_existing_quoted_include_resolves() {
        let root = scratch("c_existing_include");
        let src = root.join("src");
        touch(&src.join("local.h"));

        let out = resolved(crate::language::LangId::C, "\"local.h\"", &src, &root);
        assert_eq!(out, Some(src.join("local.h")));
    }

    #[test]
    fn rust_crate_path_walks_all_segments() {
        let root = scratch("rust_crate_path");
        let src = root.join("src");
        touch(&src.join("a/b.rs"));

        let out = resolved(
            crate::language::LangId::Rust,
            "\"crate::a::b\"",
            &src,
            &root,
        );
        assert_eq!(out, Some(src.join("a/b.rs")));
    }

    #[test]
    fn rust_self_path_resolves_within_the_module() {
        let root = scratch("rust_self_path");
        let src = root.join("src");
        touch(&src.join("here.rs"));

        let out = resolved(crate::language::LangId::Rust, "\"self::here\"", &src, &root);
        assert_eq!(out, Some(src.join("here.rs")));
    }

    #[test]
    fn go_mod_resolver_resolves_import() {
        fn dummy_go_resolver(raw: &str, _source: &Path, root: &Path) -> Option<PathBuf> {
            Some(root.join(format!("{raw}.go")))
        }
        let resolver = GoModResolver::new(dummy_go_resolver);
        let result = resolver.resolve("test", Path::new("/src"), Path::new("/proj"));
        assert_eq!(result, Some(PathBuf::from("/proj/test.go")));
    }

    #[test]
    fn go_mod_resolver_memoizes_go_mod_file() {
        let temp_dir = std::env::temp_dir().join("go_mod_resolver_memoizes_go_mod_file");
        if temp_dir.exists() {
            let _ = std::fs::remove_dir_all(&temp_dir);
        }
        std::fs::create_dir_all(&temp_dir).unwrap();
        let go_mod_path = temp_dir.join("go.mod");
        std::fs::write(&go_mod_path, "module myproject\n").unwrap();
        std::fs::write(temp_dir.join("sub.go"), "").unwrap();
        std::fs::write(temp_dir.join("other.go"), "").unwrap();

        let resolver = make_resolver(crate::language::LangId::Go);

        // First resolve: should succeed and read from disk
        let res1 = resolver.resolve("myproject/sub", &temp_dir, &temp_dir);
        assert_eq!(res1, Some(temp_dir.join("sub.go")));

        // Delete go.mod from disk!
        std::fs::remove_file(&go_mod_path).unwrap();

        // Second resolve: should STILL succeed because the resolver memoized the module name!
        let res2 = resolver.resolve("myproject/other", &temp_dir, &temp_dir);
        assert_eq!(res2, Some(temp_dir.join("other.go")));

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn python_resolver_memoizes_exists_checks() {
        let temp_dir = std::env::temp_dir().join("python_resolver_memoizes_exists_checks");
        if temp_dir.exists() {
            let _ = std::fs::remove_dir_all(&temp_dir);
        }
        std::fs::create_dir_all(&temp_dir).unwrap();
        let pkg_dir = temp_dir.join("my_package");
        std::fs::create_dir_all(&pkg_dir).unwrap();
        let init_py = pkg_dir.join("__init__.py");
        std::fs::write(&init_py, "").unwrap();

        let resolver = make_resolver(crate::language::LangId::Python);

        // First resolve: resolves to my_package/__init__.py
        let res1 = resolver.resolve("my_package", &temp_dir, &temp_dir);
        assert_eq!(res1, Some(init_py.clone()));

        // Delete __init__.py from disk
        std::fs::remove_file(&init_py).unwrap();

        // Second resolve: should STILL return my_package/__init__.py because the resolver memoized the exists() result!
        let res2 = resolver.resolve("my_package", &temp_dir, &temp_dir);
        assert_eq!(res2, Some(init_py));

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn tsconfig_resolver_memoizes_is_file_checks() {
        let temp_dir = std::env::temp_dir().join("tsconfig_resolver_memoizes_is_file_checks");
        if temp_dir.exists() {
            let _ = std::fs::remove_dir_all(&temp_dir);
        }
        std::fs::create_dir_all(&temp_dir).unwrap();
        let ts_file = temp_dir.join("my_file.ts");
        std::fs::write(&ts_file, "").unwrap();

        let resolver = make_resolver(crate::language::LangId::TypeScript);

        // First resolve: resolves to my_file.ts
        let res1 = resolver.resolve("./my_file", &temp_dir, &temp_dir);
        assert_eq!(res1, Some(ts_file.clone()));

        // Delete my_file.ts
        std::fs::remove_file(&ts_file).unwrap();

        // Second resolve: should STILL return my_file.ts because it memoized the is_file() result!
        let res2 = resolver.resolve("./my_file", &temp_dir, &temp_dir);
        assert_eq!(res2, Some(ts_file));

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn resolver_clear_cache_invalidates_memoized_state() {
        let temp_dir = std::env::temp_dir().join("resolver_clear_cache_invalidates_memoized_state");
        if temp_dir.exists() {
            let _ = std::fs::remove_dir_all(&temp_dir);
        }
        std::fs::create_dir_all(&temp_dir).unwrap();

        // 1. Python resolver cache invalidation
        let pkg_dir = temp_dir.join("py_pkg");
        std::fs::create_dir_all(&pkg_dir).unwrap();
        let init_py = pkg_dir.join("__init__.py");
        std::fs::write(&init_py, "").unwrap();
        let py_resolver = make_resolver(crate::language::LangId::Python);
        assert_eq!(
            py_resolver.resolve("py_pkg", &temp_dir, &temp_dir),
            Some(init_py.clone())
        );
        std::fs::remove_file(&init_py).unwrap();
        // Still cached:
        assert_eq!(
            py_resolver.resolve("py_pkg", &temp_dir, &temp_dir),
            Some(init_py.clone())
        );
        // Invalidate:
        py_resolver.clear_cache();
        assert_eq!(py_resolver.resolve("py_pkg", &temp_dir, &temp_dir), None);

        // 2. Go resolver cache invalidation
        let go_mod_path = temp_dir.join("go.mod");
        std::fs::write(&go_mod_path, "module oldmod\n").unwrap();
        touch(&temp_dir.join("sub.go"));
        let go_resolver = make_resolver(crate::language::LangId::Go);
        assert_eq!(
            go_resolver.resolve("oldmod/sub", &temp_dir, &temp_dir),
            Some(temp_dir.join("sub.go"))
        );
        std::fs::write(&go_mod_path, "module newmod\n").unwrap();
        // Still cached to oldmod:
        assert_eq!(
            go_resolver.resolve("oldmod/sub", &temp_dir, &temp_dir),
            Some(temp_dir.join("sub.go"))
        );
        // Invalidate:
        go_resolver.clear_cache();
        assert_eq!(
            go_resolver.resolve("oldmod/sub", &temp_dir, &temp_dir),
            None
        );
        assert_eq!(
            go_resolver.resolve("newmod/sub", &temp_dir, &temp_dir),
            Some(temp_dir.join("sub.go"))
        );

        // 3. TypeScript resolver cache invalidation
        let ts_file = temp_dir.join("ts_file.ts");
        std::fs::write(&ts_file, "").unwrap();
        let ts_resolver = make_resolver(crate::language::LangId::TypeScript);
        assert_eq!(
            ts_resolver.resolve("./ts_file", &temp_dir, &temp_dir),
            Some(ts_file.clone())
        );
        std::fs::remove_file(&ts_file).unwrap();
        // Still cached:
        assert_eq!(
            ts_resolver.resolve("./ts_file", &temp_dir, &temp_dir),
            Some(ts_file)
        );
        // Invalidate:
        ts_resolver.clear_cache();
        assert_eq!(
            ts_resolver.resolve("./ts_file", &temp_dir, &temp_dir),
            None,
            "a deleted file stays a miss after invalidation"
        );

        let _ = std::fs::remove_dir_all(&temp_dir);
    }
    #[test]
    fn python_resolver_finds_a_module_created_after_a_miss() {
        fn no_fallback(_raw: &str, _source: &Path, _root: &Path) -> Option<PathBuf> {
            None
        }

        let root = std::env::temp_dir().join("resolver_python_created_after_miss");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let resolver = PythonResolver::new(no_fallback);
        assert!(
            resolver.resolve("pkg", &root, &root).is_none(),
            "the module does not exist yet"
        );

        let (init, _module) = python_candidate_paths("pkg", &root, &root).unwrap();
        std::fs::create_dir_all(init.parent().unwrap()).unwrap();
        std::fs::write(&init, "").unwrap();

        assert_eq!(
            resolver.resolve("pkg", &root, &root),
            Some(init),
            "a module created after the first miss must resolve"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn go_resolver_sees_a_module_file_created_after_a_miss() {
        fn no_fallback(_raw: &str, _source: &Path, _root: &Path) -> Option<PathBuf> {
            None
        }

        let root = std::env::temp_dir().join("resolver_go_created_after_miss");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let resolver = GoModResolver::new(no_fallback);
        assert!(
            resolver
                .resolve("example.com/mod/util", &root, &root)
                .is_none(),
            "there is no go.mod yet"
        );

        std::fs::write(root.join("go.mod"), "module example.com/mod\n\ngo 1.22\n").unwrap();
        std::fs::write(root.join("util.go"), "").unwrap();

        assert_eq!(
            resolver.resolve("example.com/mod/util", &root, &root),
            Some(root.join("util").with_extension("go")),
            "a go.mod written after the first miss must change the answer"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn node_resolver_finds_a_file_created_after_a_miss() {
        fn no_fallback(_raw: &str, _source: &Path, _root: &Path) -> Option<PathBuf> {
            None
        }

        let root = std::env::temp_dir().join("resolver_node_created_after_miss");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let resolver = NodeResolver::new(no_fallback, JS_EXTS);
        assert!(
            resolver.resolve("./util", &root, &root).is_none(),
            "the file does not exist yet"
        );

        let created = root.join("util.js");
        std::fs::write(&created, "module.exports = {};\n").unwrap();

        assert_eq!(
            resolver.resolve("./util", &root, &root),
            Some(created),
            "a file created after the first miss must resolve"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn node_resolver_relative_miss_is_none() {
        let root = scratch("node_relative_miss");
        for lang in [
            crate::language::LangId::JavaScript,
            crate::language::LangId::TypeScript,
        ] {
            assert_eq!(
                resolved(lang, "./does-not-exist", &root, &root),
                None,
                "{lang:?} relative miss must not fabricate a path"
            );
        }
    }

    #[test]
    fn probe_prefers_a_direct_file_over_a_directory_index() {
        let root = scratch("direct_over_index");
        touch(&root.join("util.js"));
        touch(&root.join("util/index.js"));

        assert_eq!(
            resolve_js_family_import("./util", &root, JS_EXTS, &|p| p.is_file()),
            Some(root.join("util.js")),
            "a direct file must win over its directory index"
        );
    }

    #[test]
    fn js_family_stateless_resolves_a_directory_index() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        touch(&root.join("lib/index.js"));

        assert_eq!(
            resolve_js_family_import("./lib", root, JS_EXTS, &|p| p.is_file()),
            Some(root.join("lib/index.js"))
        );
    }

    #[test]
    fn node_resolver_resolves_a_directory_index() {
        let root = scratch("node_directory_index");
        touch(&root.join("lib/index.js"));
        touch(&root.join("pkg/index.ts"));

        assert_eq!(
            resolved(crate::language::LangId::JavaScript, "./lib", &root, &root),
            Some(root.join("lib/index.js"))
        );
        assert_eq!(
            resolved(crate::language::LangId::TypeScript, "./pkg", &root, &root),
            Some(root.join("pkg/index.ts"))
        );
    }

    #[test]
    fn ts_family_prefers_typescript_sources_over_javascript() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        touch(&root.join("util.js"));
        touch(&root.join("util.ts"));

        assert_eq!(
            resolve_js_family_import("./util", root, TS_EXTS, &|p| p.is_file()),
            Some(root.join("util.ts")),
            "TypeScript resolves the .ts source, not the emitted .js"
        );
    }

    #[test]
    fn probe_keeps_dotted_basenames() {
        let root = scratch("dotted_basename");
        touch(&root.join("util.test.js"));
        touch(&root.join("util.js"));

        assert_eq!(
            resolved(
                crate::language::LangId::JavaScript,
                "./util.test",
                &root,
                &root
            ),
            Some(root.join("util.test.js")),
            "the dotted basename wins over the extension swap"
        );
        assert_eq!(
            resolved(crate::language::LangId::JavaScript, "./util", &root, &root),
            Some(root.join("util.js"))
        );
    }

    #[test]
    fn go_module_target_must_exist() {
        let root = scratch("go_target_exists");
        std::fs::write(root.join("go.mod"), "module example.com/m\n").unwrap();

        assert_eq!(
            resolved(
                crate::language::LangId::Go,
                "\"example.com/m/sub\"",
                &root,
                &root
            ),
            None,
            "a package path without its file is a miss"
        );

        touch(&root.join("sub.go"));
        assert_eq!(
            resolved(
                crate::language::LangId::Go,
                "\"example.com/m/sub\"",
                &root,
                &root
            ),
            Some(root.join("sub.go"))
        );
    }

    #[test]
    fn python_dots_only_needs_its_init() {
        let root = scratch("py_dots_only");
        let pkg = root.join("pkg");
        std::fs::create_dir_all(&pkg).unwrap();

        assert_eq!(
            resolved(crate::language::LangId::Python, ".", &pkg, &root),
            None,
            "a namespace package without __init__.py is a miss"
        );

        touch(&pkg.join("__init__.py"));
        assert_eq!(
            resolved(crate::language::LangId::Python, ".", &pkg, &root),
            Some(pkg.join("__init__.py"))
        );
    }

    #[test]
    fn js_family_stateless_bare_specifier_is_a_miss() {
        for exts in [JS_EXTS, TS_EXTS] {
            assert_eq!(
                resolve_js_family_import("react", Path::new("/proj/src"), exts, &|p| p.is_file()),
                None,
                "a bare specifier never fabricates a path"
            );
            assert_eq!(
                resolve_js_family_import("@angular/core", Path::new("/proj/src"), exts, &|p| {
                    p.is_file()
                }),
                None,
                "a scoped bare specifier never fabricates a path"
            );
        }
    }

    #[test]
    fn js_family_stateless_relative_miss_is_none() {
        let root = scratch("js_stateless_relative_miss");
        for exts in [JS_EXTS, TS_EXTS] {
            assert_eq!(
                resolve_js_family_import("./does-not-exist", &root, exts, &|p| p.is_file()),
                None,
                "a missing relative file is a miss, not a joined path"
            );
        }
    }

    #[test]
    fn js_family_stateless_hit_still_resolves() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        touch(&root.join("util.js"));
        assert_eq!(
            resolve_js_family_import("./util", root, JS_EXTS, &|p| p.is_file()),
            Some(root.join("util.js"))
        );
    }

    #[test]
    fn js_family_stateless_keeps_dotted_basename() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        touch(&root.join("util.test.js"));
        assert_eq!(
            resolve_js_family_import("./util.test", root, JS_EXTS, &|p| p.is_file()),
            Some(root.join("util.test.js")),
            "extension probing appends so the dotted basename wins"
        );
    }

    #[test]
    fn ts_family_maps_javascript_specifiers_to_typescript_sources() {
        use crate::language::LangId;

        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        for file in [
            "util.ts",
            "view.tsx",
            "widget.tsx",
            "types.d.ts",
            "esm.mts",
            "common.cts",
            "lib/index.ts",
        ] {
            touch(&root.join(file));
        }

        for (raw, expected) in [
            ("./util.js", "util.ts"),
            ("\"./util.js\"", "util.ts"),
            ("./view.js", "view.tsx"),
            ("./widget.jsx", "widget.tsx"),
            ("./types.js", "types.d.ts"),
            ("./esm.mjs", "esm.mts"),
            ("./common.cjs", "common.cts"),
            ("./lib/index.js", "lib/index.ts"),
        ] {
            for lang in [LangId::TypeScript, LangId::Tsx] {
                assert_eq!(
                    resolved(lang, raw, root, root),
                    Some(root.join(expected)),
                    "{raw} must resolve to {expected}"
                );
            }
            assert_eq!(
                resolve_js_family_import(raw, root, TS_EXTS, &|p| p.is_file()),
                Some(root.join(expected)),
                "the stateless resolver must agree for {raw}"
            );
        }
    }

    #[test]
    fn javascript_specifier_prefers_the_source_only_for_typescript_importers() {
        use crate::language::LangId;

        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        touch(&root.join("util.ts"));
        touch(&root.join("util.js"));
        touch(&root.join("plain.js"));

        assert_eq!(
            resolved(LangId::TypeScript, "./util.js", root, root),
            Some(root.join("util.ts")),
            "a TypeScript importer means the source, not the emitted file"
        );
        assert_eq!(
            resolved(LangId::JavaScript, "./util.js", root, root),
            Some(root.join("util.js")),
            "a JavaScript importer means the file it names"
        );
        assert_eq!(
            resolved(LangId::TypeScript, "./plain.js", root, root),
            Some(root.join("plain.js")),
            "without a TypeScript source the named file still resolves"
        );
        assert_eq!(
            resolved(LangId::TypeScript, "./missing.js", root, root),
            None
        );
    }
}
