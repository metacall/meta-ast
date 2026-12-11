//! Canonical symbol model and IR types.
//!
//! Defines `Symbol`, `UnresolvedImport`, `UnresolvedReference`,
//! `FileExtraction`, and supporting types (`SymbolKind`, `Visibility`,
//! `SourceRange`, `LineColumn`). This is the core data model with
//! zero knowledge of parsing, I/O, or language specifics.

pub mod ids;
pub mod output;

use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

pub use ids::{FileId, IdGenerator, SnapshotId, SymbolId};
pub use output::{ClassEntry, FuncEntry, InspectOutput, ObjectEntry};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(rename_all = "snake_case")]
#[repr(usize)]
pub enum LangId {
    Python,
    #[serde(rename = "javascript")]
    JavaScript,
    #[serde(rename = "typescript")]
    TypeScript,
    Tsx,
    C,
    Cpp,
    Rust,
    Go,
    Ruby,
}

impl LangId {
    pub const COUNT: usize = 9;

    pub fn all() -> [LangId; Self::COUNT] {
        [
            LangId::Python,
            LangId::JavaScript,
            LangId::TypeScript,
            LangId::Tsx,
            LangId::C,
            LangId::Cpp,
            LangId::Rust,
            LangId::Go,
            LangId::Ruby,
        ]
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            LangId::Python => "python",
            LangId::JavaScript => "javascript",
            LangId::TypeScript => "typescript",
            LangId::Tsx => "tsx",
            LangId::C => "c",
            LangId::Cpp => "cpp",
            LangId::Rust => "rust",
            LangId::Go => "go",
            LangId::Ruby => "ruby",
        }
    }
}

impl AsRef<str> for LangId {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for LangId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for LangId {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "python" => Ok(LangId::Python),
            "javascript" => Ok(LangId::JavaScript),
            "typescript" => Ok(LangId::TypeScript),
            "tsx" => Ok(LangId::Tsx),
            "c" => Ok(LangId::C),
            "cpp" => Ok(LangId::Cpp),
            "rust" => Ok(LangId::Rust),
            "go" => Ok(LangId::Go),
            "ruby" => Ok(LangId::Ruby),
            _ => Err(format!("unknown language: {s}")),
        }
    }
}

/// Severity of a diagnostic.
///
/// Variant names (`Warning`, `Error`) match the serialized shard schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum Severity {
    Warning,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Diagnostic {
    pub path: PathBuf,
    pub severity: Severity,
    pub message: String,
    pub source_range: Option<SourceRange>,
}

impl Diagnostic {
    /// Total ordering key: path, message, then the source position.
    pub fn sort_key(&self) -> (&std::path::Path, &str, usize) {
        (
            self.path.as_path(),
            self.message.as_str(),
            self.source_range
                .as_ref()
                .map_or(usize::MAX, |range| range.byte_start),
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnresolvedImport {
    pub import_specifier: String,
    pub alias: Option<String>,
    pub symbol: Option<String>,
    pub star: bool,
    pub range: SourceRange,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnresolvedReference {
    pub name: String,
    pub range: SourceRange,
}

#[derive(Debug, Clone, Serialize)]
pub struct FileExtraction {
    pub path: PathBuf,
    pub lang: LangId,
    pub symbols: Vec<Symbol>,
    pub imports: Vec<UnresolvedImport>,
    pub references: Vec<UnresolvedReference>,
    pub diagnostics: Vec<Diagnostic>,
    /// Total number of tree-sitter AST nodes in the parse tree.
    pub ast_node_count: usize,
    /// Analyzed source text, retained only when the caller asked for it and the
    /// bytes are valid UTF-8. Ranges index these bytes, so a lossy copy would
    /// shift every offset; consumers convert positions against this text
    /// instead of re-reading the file. Never serialized: shard records carry
    /// symbol data, not source.
    #[serde(skip)]
    pub text: Option<std::sync::Arc<str>>,
    #[cfg(feature = "metacall-deploy")]
    pub call_sites: Vec<crate::deploy::scanner::CallSite>,
}

impl FileExtraction {
    /// Empty extraction for a path. Use as base and assign fields.
    ///
    /// Adding a new gated field only updates this constructor.
    /// Callers assign real values after construction.
    pub fn empty(path: PathBuf, lang: LangId) -> Self {
        Self {
            path,
            lang,
            symbols: Vec::new(),
            imports: Vec::new(),
            references: Vec::new(),
            diagnostics: Vec::new(),
            ast_node_count: 0,
            text: None,
            #[cfg(feature = "metacall-deploy")]
            call_sites: Vec::new(),
        }
    }

    /// Failed extraction with a single error diagnostic.
    pub fn failed(path: PathBuf, lang: LangId, message: String) -> Self {
        let mut out = Self::empty(path.clone(), lang);
        out.diagnostics.push(Diagnostic {
            path,
            severity: Severity::Error,
            message,
            source_range: None,
        });
        out
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineColumn {
    pub line: usize,
    pub column: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceRange {
    pub byte_start: usize,
    pub byte_end: usize,
    pub start: LineColumn,
    pub end: LineColumn,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(rename_all = "snake_case")]
pub enum SymbolKind {
    Function,
    Method,
    Class,
    Struct,
    Interface,
    Trait,
    Enum,
    Object,
    Constant,
    Static,
    Module,
    Namespace,
    TypeAlias,
    /// Function or method declaration without a body (C and C++ prototypes).
    Declaration,
}

impl SymbolKind {
    /// Canonical lowercase name, shared by every writer: graph output, inspect
    /// output and the stable shard names.
    pub fn as_str(self) -> &'static str {
        match self {
            SymbolKind::Function => "function",
            SymbolKind::Method => "method",
            SymbolKind::Class => "class",
            SymbolKind::Struct => "struct",
            SymbolKind::Interface => "interface",
            SymbolKind::Trait => "trait",
            SymbolKind::Enum => "enum",
            SymbolKind::Object => "object",
            SymbolKind::Constant => "constant",
            SymbolKind::Static => "static",
            SymbolKind::Module => "module",
            SymbolKind::Namespace => "namespace",
            SymbolKind::TypeAlias => "type_alias",
            SymbolKind::Declaration => "declaration",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(rename_all = "snake_case")]
pub enum Visibility {
    Public,
    Private,
}

impl Visibility {
    /// Canonical lowercase name, shared by every writer.
    pub fn as_str(self) -> &'static str {
        match self {
            Visibility::Public => "public",
            Visibility::Private => "private",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Symbol {
    pub id: SymbolId,
    pub name: String,
    pub kind: SymbolKind,
    pub language: LangId,
    pub file_path: PathBuf,
    pub source_range: SourceRange,
    /// Range of the symbol name, when the language pack captured one.
    ///
    /// Selection ranges and definition links point at the name, not at the
    /// whole declaration, so an editor reveals the identifier.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name_range: Option<SourceRange>,
    pub visibility: Option<Visibility>,
    pub signature: Option<String>,
    pub docstring: Option<String>,
    pub is_async: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json;

    fn sample_source_range() -> SourceRange {
        SourceRange {
            byte_start: 0,
            byte_end: 10,
            start: LineColumn { line: 1, column: 0 },
            end: LineColumn {
                line: 1,
                column: 10,
            },
        }
    }

    #[test]
    fn symbol_construction_all_fields() {
        let sym = Symbol {
            id: SymbolId::new(42).unwrap(),
            name: "my_func".into(),
            kind: SymbolKind::Function,
            language: LangId::Rust,
            file_path: PathBuf::from("src/main.rs"),
            source_range: sample_source_range(),
            name_range: None,
            visibility: Some(Visibility::Public),
            signature: Some("fn my_func() -> bool".into()),
            docstring: Some("does a thing".into()),
            is_async: true,
        };
        assert_eq!(sym.id, SymbolId::new(42).unwrap());
        assert_eq!(sym.name, "my_func");
        assert!(matches!(sym.kind, SymbolKind::Function));
        assert_eq!(sym.language, LangId::Rust);
        assert_eq!(sym.file_path, PathBuf::from("src/main.rs"));
        assert_eq!(sym.visibility, Some(Visibility::Public));
        assert_eq!(sym.signature.as_deref(), Some("fn my_func() -> bool"));
        assert_eq!(sym.docstring.as_deref(), Some("does a thing"));
        assert!(sym.is_async);
    }

    #[test]
    fn symbol_with_optional_fields_none() {
        let sym = Symbol {
            id: SymbolId::new(1).unwrap(),
            name: "x".into(),
            kind: SymbolKind::Constant,
            language: LangId::Python,
            file_path: PathBuf::from("a.py"),
            source_range: sample_source_range(),
            name_range: None,
            visibility: None,
            signature: None,
            docstring: None,
            is_async: false,
        };
        assert!(sym.visibility.is_none());
        assert!(sym.signature.is_none());
        assert!(sym.docstring.is_none());
        assert!(!sym.is_async);
    }

    #[test]
    fn source_range_fields() {
        let sr = sample_source_range();
        assert_eq!(sr.byte_start, 0);
        assert_eq!(sr.byte_end, 10);
        assert_eq!(sr.start, LineColumn { line: 1, column: 0 });
        assert_eq!(
            sr.end,
            LineColumn {
                line: 1,
                column: 10
            }
        );
    }

    #[test]
    fn line_column_zero_indexed() {
        let lc = LineColumn { line: 0, column: 0 };
        assert_eq!(lc.line, 0);
        assert_eq!(lc.column, 0);
    }

    #[test]
    fn visibility_serialization() {
        assert_eq!(
            serde_json::to_string(&Visibility::Public).unwrap(),
            "\"public\""
        );
        assert_eq!(
            serde_json::to_string(&Visibility::Private).unwrap(),
            "\"private\""
        );
    }

    #[test]
    fn symbol_kind_all_variants_serialize() {
        let variants: Vec<SymbolKind> = vec![
            SymbolKind::Function,
            SymbolKind::Method,
            SymbolKind::Class,
            SymbolKind::Struct,
            SymbolKind::Interface,
            SymbolKind::Trait,
            SymbolKind::Enum,
            SymbolKind::Object,
            SymbolKind::Constant,
            SymbolKind::Static,
            SymbolKind::Module,
            SymbolKind::Namespace,
            SymbolKind::TypeAlias,
            SymbolKind::Declaration,
        ];
        for v in &variants {
            let json = serde_json::to_string(v).unwrap();
            assert!(
                json.starts_with('"') && json.ends_with('"'),
                "expected a JSON string, got: {json}"
            );
            assert!(
                json.len() > 2,
                "expected non-empty variant name, got: {json}"
            );
            assert!(
                json.chars()
                    .all(|c| c.is_ascii_lowercase() || c == '_' || c == '"'),
                "kind names are lowercase snake_case, got: {json}"
            );
        }
    }

    #[test]
    fn symbol_serde_roundtrip() {
        let sym = Symbol {
            id: SymbolId::new(7).unwrap(),
            name: "roundtrip_fn".into(),
            kind: SymbolKind::Method,
            language: LangId::Go,
            file_path: PathBuf::from("main.go"),
            source_range: sample_source_range(),
            name_range: None,
            visibility: Some(Visibility::Private),
            signature: Some("func (t T) roundtripFn()".into()),
            docstring: Some("doc".into()),
            is_async: false,
        };
        let json = serde_json::to_string(&sym).unwrap();
        let val: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(val["name"], "roundtrip_fn");
        assert_eq!(val["kind"], "method");
        assert_eq!(val["is_async"], false);
    }

    #[test]
    fn lang_id_vocabulary_and_round_trip() {
        let expected = [
            "python",
            "javascript",
            "typescript",
            "tsx",
            "c",
            "cpp",
            "rust",
            "go",
            "ruby",
        ];
        let all = LangId::all();
        assert_eq!(all.len(), LangId::COUNT);
        let actual: Vec<&str> = all.iter().map(|l| l.as_ref()).collect();
        assert_eq!(actual, expected);
        for id in all {
            assert_eq!(LangId::from_str(id.as_ref()), Ok(id));
            assert_eq!(format!("{id}"), id.as_str());
        }
        assert_eq!(
            serde_json::to_string(&LangId::JavaScript).unwrap(),
            "\"javascript\""
        );
        assert_eq!(
            serde_json::to_string(&LangId::TypeScript).unwrap(),
            "\"typescript\""
        );
    }

    #[test]
    fn diagnostic_and_severity_contracts() {
        let d = Diagnostic {
            path: PathBuf::from("test.rs"),
            severity: Severity::Error,
            message: "undefined variable".into(),
            source_range: Some(sample_source_range()),
        };
        assert_eq!(d.path, PathBuf::from("test.rs"));
        assert_eq!(d.severity, Severity::Error);
        assert_eq!(
            serde_json::to_string(&Severity::Warning).unwrap(),
            "\"Warning\""
        );
        assert_eq!(
            serde_json::to_string(&Severity::Error).unwrap(),
            "\"Error\""
        );
    }
}
