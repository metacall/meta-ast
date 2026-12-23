//! Polyglot static analysis: symbol extraction and cross-language dependency
//! graphs from nine source languages, with optional MetaCall deployment
//! manifests.
pub(crate) mod cache;
pub mod error;
pub mod extractor;
pub mod graph;
pub mod input;
#[cfg(feature = "cli")]
pub mod interface;
pub mod language;
pub mod model;
pub mod output;
pub(crate) mod parser;
pub mod pipeline;
pub mod workspace;

#[cfg(feature = "watch")]
pub mod watch;

#[cfg(feature = "metacall-deploy")]
pub mod deploy;

pub use cache::{
    CacheKey, CacheStore, CachedEntry, ExtractionCache, Fingerprint, INDEX_DIR_NAME, fingerprint,
};
pub use error::Error;
pub use extractor::{
    ExtractOptions, ExtractionIdGenerators, ExtractionResult, InMemorySource, VersionedExtraction,
    extract_text_with_id_gen, extract_with_id_gen,
};
pub use input::detect_language;
pub use language::LanguageSpec;
pub use model::{
    Diagnostic, FileExtraction, LangId, Severity, Symbol, SymbolId, SymbolKind, UnresolvedImport,
    UnresolvedReference, Visibility,
};
pub use workspace::{ChangeSet, Overlay, Workspace, WorkspaceOptions, WorkspaceSnapshot};

// Graph module re-exports
pub use graph::{
    CodeGraph,
    builder::{AnalysisParts, GraphBuilder},
    edge::{ConfidenceTier, EdgeData, EdgeKind, confidence_tier},
    node::{ExternalNode, FileNode, NodeData, SymbolNode},
    resolver::{
        FlattenedScopeCache, ImportBinding, ResolvedReference, ScopeMap, import_binding_for,
        reference_edges, resolve_references_detailed,
    },
    scc::{DeployabilityHint, Scc, SccAnalysis},
};

#[cfg(feature = "metacall-deploy")]
pub use deploy::client_call::{ResolvedClientCall, ResolvedLoadTarget};
pub use pipeline::GraphAnalysis;

// Watch-mode re-exports
#[cfg(feature = "watch")]
pub use watch::{WatchConfig, run_watch};
