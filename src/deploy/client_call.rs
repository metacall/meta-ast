//! Client-call resolution: map `metacall('fn', ...)` invocations to symbol nodes.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::deploy::scanner::{CallSite, CallSiteVariant};
use crate::graph::edge::{
    CONFIDENCE_CLIENT_MULTI_GLOBAL, CONFIDENCE_CLIENT_MULTI_LOAD, CONFIDENCE_CLIENT_UNIQUE_GLOBAL,
    CONFIDENCE_CLIENT_UNIQUE_LOAD,
};
use crate::graph::{CodeGraph, NodeData};
use crate::model::LangId;
use crate::model::{Diagnostic, Severity};
use crate::model::{FileExtraction, FileId, SymbolId};
use petgraph::graph::NodeIndex;

/// Resolve ClientCall sites to target symbol nodes.
///
/// Phase A (load-aware): resolves against symbols loaded by the source file (unique = 1.0, multiple = 0.8).
/// Phase B (global fallback): searches all project symbols (unique = 0.6, multiple = 0.5).
/// Computed function names cap confidence at 0.4. Unresolved names emit a Warning diagnostic.
fn resolve_sites<'a, F>(
    graph: &CodeGraph,
    extractions: &'a [F],
    call_sites: &[&'a CallSite],
    root: &Path,
    index: &super::index::DeployIndex,
) -> (Vec<ResolvedClientCall>, Vec<Diagnostic>)
where
    F: std::borrow::Borrow<FileExtraction> + Sync,
{
    let path_to_idx = &index.path_to_idx;
    let path_to_file_id = &index.path_to_file_id;

    // borrow directly from extractions to avoid cloning every symbol name and path
    let mut name_index: HashMap<&'a str, Vec<(SymbolId, &'a Path)>> = HashMap::new();
    for extraction in extractions {
        let extraction = extraction.borrow();
        let file_path = extraction.path.as_path();
        for symbol in &extraction.symbols {
            name_index
                .entry(symbol.name.as_str())
                .or_default()
                .push((symbol.id, file_path));
        }
    }

    let mut resolved: Vec<ResolvedClientCall> = Vec::new();
    let mut diagnostics: Vec<Diagnostic> = Vec::new();
    let mut configs = super::config::ConfigCache::default();

    // Files each source file loads, in load-site order (deduplicated). The
    // tag (when present) constrains Phase A candidates to that language.
    let mut loaded_by_source: HashMap<&'a Path, Vec<(FileId, Option<LangId>)>> = HashMap::new();
    for &site in call_sites {
        match site.variant {
            CallSiteVariant::LoadFromFile => {
                let tag = site
                    .target_lang
                    .as_deref()
                    .and_then(crate::deploy::tags::from_metacall_tag);
                let loaded = loaded_by_source
                    .entry(site.source_file.as_path())
                    .or_default();
                for script in &site.scripts {
                    let Some(file_idx) = index.resolve_script(root, script, &site.source_file)
                    else {
                        continue;
                    };
                    if let NodeData::File(f) = &graph.graph()[file_idx]
                        && !loaded.iter().any(|(fid, _)| *fid == f.id)
                    {
                        loaded.push((f.id, tag));
                    }
                }
            }
            CallSiteVariant::LoadFromConfiguration => {
                let res = match configs.resolve(site, root) {
                    Ok(res) => res,
                    Err(Some(diagnostic)) => {
                        diagnostics.push(diagnostic);
                        continue;
                    }
                    Err(None) => continue,
                };
                let tag = res
                    .config
                    .language_id
                    .as_deref()
                    .and_then(crate::deploy::tags::from_metacall_tag);
                let loaded = loaded_by_source
                    .entry(site.source_file.as_path())
                    .or_default();
                for script in &res.config.scripts {
                    let Some(file_idx) = index.resolve_script(&res.base, script, &site.source_file)
                    else {
                        continue;
                    };
                    if let NodeData::File(f) = &graph.graph()[file_idx]
                        && !loaded.iter().any(|(fid, _)| *fid == f.id)
                    {
                        loaded.push((f.id, tag));
                    }
                }
            }
            _ => continue,
        }
    }

    for &site in call_sites {
        if site.variant != CallSiteVariant::ClientCall {
            continue;
        }
        let Some(fn_name) = site.function_name.as_deref() else {
            continue;
        };
        if !path_to_idx.contains_key(&site.source_file) {
            continue;
        }

        // Phase A: symbols in files this source file loads.
        let mut candidates: Vec<SymbolId> = Vec::new();
        if let Some(loaded) = loaded_by_source.get(site.source_file.as_path())
            && let Some(entries) = name_index.get(fn_name)
        {
            candidates.extend(
                entries
                    .iter()
                    .filter(|(_, path)| {
                        let Some(&fid) = path_to_file_id.get(*path) else {
                            return false;
                        };
                        loaded.iter().any(|&(loaded_fid, tag)| {
                            loaded_fid == fid
                                && match tag {
                                    // Untagged load: path membership is the signal.
                                    None => true,
                                    // Tagged load: the file must be loaded under its
                                    // own language, so a 'node' tag never matches a py
                                    // file with the same name.
                                    Some(tag_lang) => {
                                        graph.file_node(fid).is_some_and(|f| f.language == tag_lang)
                                    }
                                }
                        })
                    })
                    .map(|(sid, _)| *sid),
            );
        }

        // Phase B: global fallback when no loaded file defines the name.
        let global = candidates.is_empty();
        if global && let Some(entries) = name_index.get(fn_name) {
            candidates.extend(entries.iter().map(|(sid, _)| *sid));
        }

        if candidates.is_empty() {
            diagnostics.push(unresolved_diagnostic(site, fn_name));
            continue;
        }

        let base: f32 = if global {
            if candidates.len() == 1 {
                CONFIDENCE_CLIENT_UNIQUE_GLOBAL
            } else {
                CONFIDENCE_CLIENT_MULTI_GLOBAL
            }
        } else if candidates.len() == 1 {
            CONFIDENCE_CLIENT_UNIQUE_LOAD
        } else {
            CONFIDENCE_CLIENT_MULTI_LOAD
        };
        let confidence = base.min(site.confidence);

        let mut emitted = 0;
        for sid in candidates {
            if graph.symbol_node_index(sid).is_some() {
                resolved.push(ResolvedClientCall {
                    source_file: site.source_file.clone(),
                    source_range: site.source_range.clone(),
                    target: sid,
                    confidence,
                });
                emitted += 1;
            }
        }
        if emitted == 0 {
            diagnostics.push(unresolved_diagnostic(site, fn_name));
        }
    }

    (resolved, diagnostics)
}

/// One resolved invocation target, with the call site that produced it.
///
/// The caller projections name the calling file and the enclosing symbol; this
/// record keeps the call-site range too, so a consumer can point at the
/// invocation instead of re-deriving it from the graph.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedClientCall {
    /// File that contains the call site, as extracted.
    pub source_file: PathBuf,
    /// Range of the call site, when the source spelled one.
    pub source_range: Option<crate::model::SourceRange>,
    /// Symbol the invocation resolves to.
    pub target: SymbolId,
    /// Ladder confidence: 1.0 unique load-confirmed, 0.8 multiple
    /// load-confirmed, 0.6 unique global, 0.5 multiple global, 0.4 computed.
    pub confidence: f32,
}

/// Both call-edge projections of one resolution pass.
#[derive(Debug)]
pub struct ClientCallProjections {
    /// File node to symbol node. Deployment needs the calling file, because a
    /// top-level call has no enclosing symbol.
    pub file_edges: Vec<(NodeIndex, NodeIndex, f32)>,
    /// Symbol node to symbol node. Navigation keys on the caller symbol.
    pub symbol_edges: Vec<(SymbolId, SymbolId, f32)>,
    /// One entry per resolved target, in resolution order.
    pub resolved: Vec<ResolvedClientCall>,
    pub diagnostics: Vec<Diagnostic>,
}

/// resolved file-load script literal for go-to-file and document links.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedLoadTarget {
    pub source_file: PathBuf,
    pub source_range: crate::model::SourceRange,
    pub target_file: PathBuf,
    pub target_lang: Option<LangId>,
    pub confidence: f32,
}

pub fn resolve_load_targets(
    graph: &CodeGraph,
    call_sites: &[&CallSite],
    root: &Path,
) -> Vec<ResolvedLoadTarget> {
    let index = super::index::DeployIndex::build(graph);
    resolve_load_targets_with_index(graph, call_sites, root, &index)
}

fn resolve_load_targets_with_index(
    graph: &CodeGraph,
    call_sites: &[&CallSite],
    root: &Path,
    index: &super::index::DeployIndex,
) -> Vec<ResolvedLoadTarget> {
    let mut out = Vec::new();
    for &site in call_sites {
        match site.variant {
            CallSiteVariant::LoadFromFile => {
                let target_lang = site
                    .target_lang
                    .as_deref()
                    .and_then(crate::deploy::tags::from_metacall_tag);
                for (i, script) in site.scripts.iter().enumerate() {
                    let Some(source_range) = site.script_ranges.get(i).and_then(Option::as_ref)
                    else {
                        continue;
                    };
                    let Some(file_idx) = index.resolve_script(root, script, &site.source_file)
                    else {
                        continue;
                    };
                    if let NodeData::File(file) = &graph.graph()[file_idx] {
                        out.push(ResolvedLoadTarget {
                            source_file: site.source_file.clone(),
                            source_range: source_range.clone(),
                            target_file: file.path.clone(),
                            target_lang,
                            confidence: site.confidence,
                        });
                    }
                }
            }
            CallSiteVariant::LoadFromConfiguration => {
                let Some(config_script) = site.scripts.first() else {
                    continue;
                };
                let Some(source_range) = site.script_ranges.first().and_then(Option::as_ref) else {
                    continue;
                };
                let Some(config_file) = super::config::join_contained(root, config_script) else {
                    continue;
                };
                if config_file.is_file() {
                    out.push(ResolvedLoadTarget {
                        source_file: site.source_file.clone(),
                        source_range: source_range.clone(),
                        target_file: config_file,
                        target_lang: None,
                        confidence: site.confidence,
                    });
                }
            }
            _ => {}
        }
    }
    out
}

/// Resolve ClientCall sites once and emit both projections.
pub fn resolve_client_call_projections<F, S>(
    graph: &CodeGraph,
    extractions: &[F],
    call_sites: &[S],
    root: &Path,
) -> ClientCallProjections
where
    F: std::borrow::Borrow<FileExtraction> + Sync,
    S: std::borrow::Borrow<CallSite>,
{
    let refs: Vec<&CallSite> = call_sites.iter().map(std::borrow::Borrow::borrow).collect();
    let index = super::index::DeployIndex::build(graph);
    let (resolved, diagnostics) = resolve_sites(graph, extractions, &refs, root, &index);
    build_projections(graph, extractions, resolved, diagnostics, &index)
}

pub(crate) fn apply_client_calls_and_loads(
    analysis: &mut crate::pipeline::GraphAnalysis,
    call_sites: &[&CallSite],
    root: &Path,
    diagnostics: &mut Vec<Diagnostic>,
) -> (Vec<ResolvedClientCall>, Vec<ResolvedLoadTarget>) {
    if call_sites.is_empty() {
        return (Vec::new(), Vec::new());
    }
    // build DeployIndex once for both client-call and file-load resolution
    let index = super::index::DeployIndex::build(&analysis.graph);
    let projections = {
        let (resolved, site_diags) = resolve_sites(
            &analysis.graph,
            &analysis.extractions,
            call_sites,
            root,
            &index,
        );
        build_projections(
            &analysis.graph,
            &analysis.extractions,
            resolved,
            site_diags,
            &index,
        )
    };
    let loads = resolve_load_targets_with_index(&analysis.graph, call_sites, root, &index);
    let resolved = insert_projections(analysis, projections, diagnostics);
    (resolved, loads)
}

fn insert_projections(
    analysis: &mut crate::pipeline::GraphAnalysis,
    projections: ClientCallProjections,
    diagnostics: &mut Vec<Diagnostic>,
) -> Vec<ResolvedClientCall> {
    diagnostics.extend(projections.diagnostics);
    for (from, to, confidence) in projections.file_edges {
        analysis.graph.add_edge_normalized(
            from,
            to,
            crate::graph::edge::EdgeKind::Reference,
            confidence,
        );
    }
    for (from, to, confidence) in projections.symbol_edges {
        if let (Some(from_idx), Some(to_idx)) = (
            analysis.graph.symbol_node_index(from),
            analysis.graph.symbol_node_index(to),
        ) {
            analysis.graph.add_edge_normalized(
                from_idx,
                to_idx,
                crate::graph::edge::EdgeKind::Reference,
                confidence,
            );
        }
    }
    if !projections.resolved.is_empty() {
        analysis.scc = crate::graph::scc::SccAnalysis::analyze(analysis.graph.graph());
    }
    projections.resolved
}

fn build_projections<F>(
    graph: &CodeGraph,
    extractions: &[F],
    resolved: Vec<ResolvedClientCall>,
    diagnostics: Vec<Diagnostic>,
    index: &super::index::DeployIndex,
) -> ClientCallProjections
where
    F: std::borrow::Borrow<FileExtraction> + Sync,
{
    let path_to_idx = &index.path_to_idx;

    let path_to_extraction: HashMap<&Path, &FileExtraction> = extractions
        .iter()
        .map(std::borrow::Borrow::borrow)
        .map(|extraction| (extraction.path.as_path(), extraction))
        .collect();
    let mut enclosing_cache: HashMap<&Path, crate::graph::resolver::EnclosingSymbolIndex> =
        HashMap::new();

    let mut file_edges = Vec::with_capacity(resolved.len());
    let mut symbol_edges = Vec::with_capacity(resolved.len());
    for call in &resolved {
        if let (Some(&caller_idx), Some(target_idx)) = (
            path_to_idx.get(&call.source_file),
            graph.symbol_node_index(call.target),
        ) {
            file_edges.push((caller_idx, target_idx, call.confidence));
        }
        if let Some(caller) = enclosing_symbol(
            &path_to_extraction,
            &mut enclosing_cache,
            &call.source_file,
            call.source_range.as_ref(),
        ) {
            symbol_edges.push((caller, call.target, call.confidence));
        }
    }

    ClientCallProjections {
        file_edges,
        symbol_edges,
        resolved,
        diagnostics,
    }
}

/// Resolve client call sites, insert file and symbol `Reference` edges, and
/// append unresolved-target diagnostics.
pub fn apply_client_calls_to_graph<F>(
    graph: &mut CodeGraph,
    extractions: &[F],
    call_sites: &[CallSite],
    root: &Path,
    diagnostics: &mut Vec<Diagnostic>,
) -> Vec<ResolvedClientCall>
where
    F: std::borrow::Borrow<FileExtraction> + Sync,
{
    if call_sites.is_empty() {
        return Vec::new();
    }
    let projections = resolve_client_call_projections(graph, extractions, call_sites, root);
    diagnostics.extend(projections.diagnostics);
    for (from, to, confidence) in projections.file_edges {
        graph.add_edge_normalized(
            from,
            to,
            crate::graph::edge::EdgeKind::Reference,
            confidence,
        );
    }
    for (from, to, confidence) in projections.symbol_edges {
        if let (Some(from_idx), Some(to_idx)) =
            (graph.symbol_node_index(from), graph.symbol_node_index(to))
        {
            graph.add_edge_normalized(
                from_idx,
                to_idx,
                crate::graph::edge::EdgeKind::Reference,
                confidence,
            );
        }
    }
    projections.resolved
}

/// Apply client call edges to an existing analysis and recompute SCCs when any
/// call site resolved to a graph edge.
pub fn apply_client_calls(
    analysis: &mut crate::pipeline::GraphAnalysis,
    call_sites: &[CallSite],
    root: &Path,
    diagnostics: &mut Vec<Diagnostic>,
) -> Vec<ResolvedClientCall> {
    if call_sites.is_empty() {
        return Vec::new();
    }
    let projections =
        resolve_client_call_projections(&analysis.graph, &analysis.extractions, call_sites, root);
    insert_projections(analysis, projections, diagnostics)
}

fn enclosing_symbol<'a>(
    path_to_extraction: &HashMap<&'a Path, &'a FileExtraction>,
    cache: &mut HashMap<&'a Path, crate::graph::resolver::EnclosingSymbolIndex>,
    path: &Path,
    range: Option<&crate::model::SourceRange>,
) -> Option<SymbolId> {
    let range = range?;
    let (&key, file) = path_to_extraction.get_key_value(path)?;
    let index = cache.entry(key).or_insert_with(|| {
        crate::graph::resolver::EnclosingSymbolIndex::from_symbols(&file.symbols)
    });
    index.find(range)
}

/// Build the Warning diagnostic for an invocation whose target could not be
/// resolved to any symbol.
fn unresolved_diagnostic(site: &CallSite, fn_name: &str) -> Diagnostic {
    Diagnostic {
        path: site.source_file.clone(),
        severity: Severity::Warning,
        message: format!("unresolved MetaCall invocation target: '{fn_name}'"),
        source_range: site.source_range.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::node::{FileNode, SymbolNode};
    use crate::model::LangId;
    use crate::model::{LineColumn, SnapshotId, SourceRange, Symbol, SymbolKind, Visibility};
    use std::path::PathBuf;
    use std::sync::Arc;

    fn test_range() -> SourceRange {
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

    fn symbol(id: u32, name: &str, path: &str, lang: LangId) -> Symbol {
        Symbol {
            id: SymbolId::new(id).unwrap(),
            name: name.to_string(),
            kind: SymbolKind::Function,
            language: lang,
            file_path: PathBuf::from(path),
            source_range: test_range(),
            name_range: None,
            visibility: Some(Visibility::Public),
            signature: None,
            docstring: None,
            is_async: false,
        }
    }

    fn extraction(path: &str, lang: LangId, symbols: Vec<Symbol>) -> Arc<FileExtraction> {
        let mut out = FileExtraction::empty(PathBuf::from(path), lang);
        out.symbols = symbols;
        Arc::new(out)
    }

    fn load_from_file(source: &str, scripts: Vec<&str>) -> CallSite {
        CallSite {
            source_file: PathBuf::from(source),
            caller_lang: LangId::Python,
            variant: CallSiteVariant::LoadFromFile,
            target_lang: Some("node".to_string()),
            scripts: scripts.into_iter().map(str::to_string).collect(),
            script_ranges: Vec::new(),
            function_name: None,
            is_async: false,
            source_range: None,
            confidence: 1.0,
        }
    }

    fn client_call(source: &str, fn_name: &str, confidence: f32) -> CallSite {
        CallSite {
            source_file: PathBuf::from(source),
            caller_lang: LangId::Python,
            variant: CallSiteVariant::ClientCall,
            target_lang: None,
            scripts: vec![],
            script_ranges: Vec::new(),
            function_name: Some(fn_name.to_string()),
            is_async: false,
            source_range: None,
            confidence,
        }
    }

    /// Synthetic graph plus extractions for resolution tests.
    struct Fixture {
        graph: CodeGraph,
        extractions: Vec<Arc<FileExtraction>>,
    }

    impl Fixture {
        fn new() -> Self {
            Self {
                graph: CodeGraph::new(SnapshotId::new(1).unwrap()),
                extractions: Vec::new(),
            }
        }

        fn add_file(&mut self, path: &str, lang: LangId) -> (FileId, NodeIndex) {
            let id = FileId::new(self.graph.file_count() as u32 + 1).unwrap();
            let idx = self.graph.add_node(NodeData::File(FileNode::new(
                id,
                PathBuf::from(path),
                lang,
                SnapshotId::new(1).unwrap(),
            )));
            (id, idx)
        }

        fn add_symbol(
            &mut self,
            sym: &Symbol,
            file_id: FileId,
            path: &str,
            lang: LangId,
        ) -> NodeIndex {
            let idx = self
                .graph
                .add_node(NodeData::Symbol(SymbolNode::from_symbol(sym, file_id)));
            self.extractions
                .push(extraction(path, lang, vec![sym.clone()]));
            idx
        }
    }

    impl Default for Fixture {
        fn default() -> Self {
            Self::new()
        }
    }

    #[test]
    fn load_aware_unique_match() {
        let mut fx = Fixture::new();
        let (py_id, _) = fx.add_file("orchestrator.py", LangId::Python);
        let (js_id, _) = fx.add_file("math.js", LangId::JavaScript);
        let multiply = symbol(1, "multiply", "math.js", LangId::JavaScript);
        let sym_idx = fx.add_symbol(&multiply, js_id, "math.js", LangId::JavaScript);

        let call_sites = vec![
            load_from_file("orchestrator.py", vec!["math.js"]),
            client_call("orchestrator.py", "multiply", 1.0),
        ];
        let resolution = resolve_client_call_projections(
            &fx.graph,
            &fx.extractions,
            &call_sites,
            Path::new("."),
        );

        assert_eq!(resolution.file_edges.len(), 1);
        let (from, to, confidence) = resolution.file_edges[0];
        let py_idx = fx.graph.file_node_index(py_id).unwrap();
        assert_eq!(from, py_idx);
        assert_eq!(to, sym_idx);
        assert_eq!(confidence, 1.0);
        assert!(resolution.diagnostics.is_empty());
    }

    #[test]
    fn resolved_targets_keep_the_call_site_range() {
        let mut fx = Fixture::new();
        let (py_id, _) = fx.add_file("orchestrator.py", LangId::Python);
        let (js_id, _) = fx.add_file("math.js", LangId::JavaScript);
        let multiply = symbol(1, "multiply", "math.js", LangId::JavaScript);
        fx.add_symbol(&multiply, js_id, "math.js", LangId::JavaScript);
        let run = symbol(2, "run", "orchestrator.py", LangId::Python);
        fx.add_symbol(&run, py_id, "orchestrator.py", LangId::Python);
        let mut call = client_call("orchestrator.py", "multiply", 1.0);
        call.source_range = Some(test_range());

        let resolution = resolve_client_call_projections(
            &fx.graph,
            &fx.extractions,
            &[load_from_file("orchestrator.py", vec!["math.js"]), call],
            Path::new("."),
        );

        assert_eq!(resolution.resolved.len(), 1);
        let record = &resolution.resolved[0];
        assert_eq!(record.target, SymbolId::new(1).unwrap());
        assert_eq!(record.source_range, Some(test_range()));
        assert_eq!(record.confidence, 1.0);
        assert_eq!(
            resolution.symbol_edges,
            vec![(SymbolId::new(2).unwrap(), SymbolId::new(1).unwrap(), 1.0)],
            "the symbol projection keys on the enclosing caller"
        );
    }

    #[test]
    fn phase_a_language_tag_filter_excludes_mistagged_files() {
        // math.js is loaded under its own 'node' tag; weird.py defines the
        // same name but is loaded under a mismatched 'node' tag, so its
        // symbols must not become Phase A candidates.
        let mut fx = Fixture::new();
        let (_py_id, _) = fx.add_file("orchestrator.py", LangId::Python);
        let (js_id, _) = fx.add_file("math.js", LangId::JavaScript);
        let (weird_id, _) = fx.add_file("weird.py", LangId::Python);
        let js_multiply = symbol(1, "multiply", "math.js", LangId::JavaScript);
        let py_multiply = symbol(2, "multiply", "weird.py", LangId::Python);
        let js_sym = fx.add_symbol(&js_multiply, js_id, "math.js", LangId::JavaScript);
        let _py_sym = fx.add_symbol(&py_multiply, weird_id, "weird.py", LangId::Python);

        let mistagged_load = CallSite {
            source_file: PathBuf::from("orchestrator.py"),
            caller_lang: LangId::Python,
            variant: CallSiteVariant::LoadFromFile,
            target_lang: Some("node".to_string()),
            scripts: vec!["weird.py".to_string()],
            script_ranges: Vec::new(),
            function_name: None,
            is_async: false,
            source_range: None,
            confidence: 1.0,
        };
        let call_sites = vec![
            load_from_file("orchestrator.py", vec!["math.js"]),
            mistagged_load,
            client_call("orchestrator.py", "multiply", 1.0),
        ];
        let resolution = resolve_client_call_projections(
            &fx.graph,
            &fx.extractions,
            &call_sites,
            Path::new("."),
        );

        assert_eq!(resolution.file_edges.len(), 1);
        assert_eq!(resolution.file_edges[0].1, js_sym);
        assert_eq!(resolution.file_edges[0].2, 1.0);
        assert!(resolution.diagnostics.is_empty());
    }

    #[test]
    fn phase_a_ambiguous_across_languages_stays_ambiguous() {
        // Both math.js (node) and math.py (py) are loaded under their own
        // tags and both define 'multiply'. The call does not name a language,
        // so both candidates remain, at 0.8 each.
        let mut fx = Fixture::new();
        let (_orchestrator_id, _) = fx.add_file("orchestrator.py", LangId::Python);
        let (js_id, _) = fx.add_file("math.js", LangId::JavaScript);
        let (py_math_id, _) = fx.add_file("math.py", LangId::Python);
        let js_multiply = symbol(1, "multiply", "math.js", LangId::JavaScript);
        let py_multiply = symbol(2, "multiply", "math.py", LangId::Python);
        let js_sym = fx.add_symbol(&js_multiply, js_id, "math.js", LangId::JavaScript);
        let py_sym = fx.add_symbol(&py_multiply, py_math_id, "math.py", LangId::Python);

        let py_load = CallSite {
            target_lang: Some("py".to_string()),
            scripts: vec!["math.py".to_string()],
            ..load_from_file("orchestrator.py", vec![])
        };
        let call_sites = vec![
            load_from_file("orchestrator.py", vec!["math.js"]),
            py_load,
            client_call("orchestrator.py", "multiply", 1.0),
        ];
        let resolution = resolve_client_call_projections(
            &fx.graph,
            &fx.extractions,
            &call_sites,
            Path::new("."),
        );

        let mut targets: Vec<_> = resolution.file_edges.iter().map(|(_, to, _)| *to).collect();
        targets.sort();
        let mut expected = vec![js_sym, py_sym];
        expected.sort();
        assert_eq!(targets, expected);
        assert!(resolution.file_edges.iter().all(|(_, _, c)| *c == 0.8));
    }

    #[test]
    fn config_parse_failure_emits_diagnostic() {
        let mut fx = Fixture::new();
        fx.add_file("orchestrator.py", LangId::Python);
        let config_site = CallSite {
            source_file: PathBuf::from("orchestrator.py"),
            caller_lang: LangId::Python,
            variant: CallSiteVariant::LoadFromConfiguration,
            target_lang: None,
            scripts: vec!["missing.conf.json".to_string()],
            script_ranges: Vec::new(),
            function_name: None,
            is_async: false,
            source_range: None,
            confidence: 1.0,
        };
        let resolution = resolve_client_call_projections(
            &fx.graph,
            &fx.extractions,
            &[config_site],
            Path::new("."),
        );
        assert!(resolution.file_edges.is_empty());
        assert_eq!(resolution.diagnostics.len(), 1);
        assert_eq!(resolution.diagnostics[0].severity, Severity::Warning);
        assert_eq!(
            resolution.diagnostics[0].path,
            PathBuf::from(".").join("missing.conf.json")
        );
    }

    #[test]
    fn shared_broken_config_reports_once() {
        let mut fx = Fixture::new();
        fx.add_file("orchestrator.py", LangId::Python);
        let site = |source: &str| CallSite {
            source_file: PathBuf::from(source),
            caller_lang: LangId::Python,
            variant: CallSiteVariant::LoadFromConfiguration,
            target_lang: None,
            scripts: vec!["missing.conf.json".to_string()],
            script_ranges: Vec::new(),
            function_name: None,
            is_async: false,
            source_range: None,
            confidence: 1.0,
        };
        let resolution = resolve_client_call_projections(
            &fx.graph,
            &fx.extractions,
            &[site("orchestrator.py"), site("other.py")],
            Path::new("."),
        );
        assert_eq!(
            resolution.diagnostics.len(),
            1,
            "one file, one failure, one diagnostic: {:?}",
            resolution.diagnostics
        );
    }

    #[test]
    fn load_aware_multiple_matches() {
        let mut fx = Fixture::new();
        let (py_id, _) = fx.add_file("orchestrator.py", LangId::Python);
        let (js_id, _) = fx.add_file("math.js", LangId::JavaScript);
        let (utils_id, _) = fx.add_file("utils.js", LangId::JavaScript);
        let m1 = symbol(1, "multiply", "math.js", LangId::JavaScript);
        let m2 = symbol(2, "multiply", "utils.js", LangId::JavaScript);
        let s1 = fx.add_symbol(&m1, js_id, "math.js", LangId::JavaScript);
        let s2 = fx.add_symbol(&m2, utils_id, "utils.js", LangId::JavaScript);

        let call_sites = vec![
            load_from_file("orchestrator.py", vec!["math.js", "utils.js"]),
            client_call("orchestrator.py", "multiply", 1.0),
        ];
        let resolution = resolve_client_call_projections(
            &fx.graph,
            &fx.extractions,
            &call_sites,
            Path::new("."),
        );

        assert_eq!(resolution.file_edges.len(), 2);
        let py_idx = fx.graph.file_node_index(py_id).unwrap();
        let mut targets: Vec<NodeIndex> =
            resolution.file_edges.iter().map(|(_, to, _)| *to).collect();
        targets.sort();
        let mut expected = vec![s1, s2];
        expected.sort();
        assert_eq!(targets, expected);
        for (from, _, confidence) in &resolution.file_edges {
            assert_eq!(*from, py_idx);
            assert_eq!(*confidence, 0.8);
        }
        assert!(resolution.diagnostics.is_empty());
    }

    #[test]
    fn global_fallback_unique() {
        let mut fx = Fixture::new();
        let (py_id, _) = fx.add_file("orchestrator.py", LangId::Python);
        let (js_id, _) = fx.add_file("helpers.js", LangId::JavaScript);
        let helper = symbol(1, "helper", "helpers.js", LangId::JavaScript);
        let sym_idx = fx.add_symbol(&helper, js_id, "helpers.js", LangId::JavaScript);

        let call_sites = vec![client_call("orchestrator.py", "helper", 1.0)];
        let resolution = resolve_client_call_projections(
            &fx.graph,
            &fx.extractions,
            &call_sites,
            Path::new("."),
        );

        assert_eq!(resolution.file_edges.len(), 1);
        let (from, to, confidence) = resolution.file_edges[0];
        let py_idx = fx.graph.file_node_index(py_id).unwrap();
        assert_eq!(from, py_idx);
        assert_eq!(to, sym_idx);
        assert_eq!(confidence, 0.6);
        assert!(resolution.diagnostics.is_empty());
    }

    #[test]
    fn global_fallback_ambiguous() {
        let mut fx = Fixture::new();
        let (py_id, _) = fx.add_file("orchestrator.py", LangId::Python);
        let (a_id, _) = fx.add_file("helpers.js", LangId::JavaScript);
        let (b_id, _) = fx.add_file("utils.js", LangId::JavaScript);
        let h1 = symbol(1, "helper", "helpers.js", LangId::JavaScript);
        let h2 = symbol(2, "helper", "utils.js", LangId::JavaScript);
        let s1 = fx.add_symbol(&h1, a_id, "helpers.js", LangId::JavaScript);
        let s2 = fx.add_symbol(&h2, b_id, "utils.js", LangId::JavaScript);

        let call_sites = vec![client_call("orchestrator.py", "helper", 1.0)];
        let resolution = resolve_client_call_projections(
            &fx.graph,
            &fx.extractions,
            &call_sites,
            Path::new("."),
        );

        assert_eq!(resolution.file_edges.len(), 2);
        let py_idx = fx.graph.file_node_index(py_id).unwrap();
        let mut targets: Vec<NodeIndex> =
            resolution.file_edges.iter().map(|(_, to, _)| *to).collect();
        targets.sort();
        let mut expected = vec![s1, s2];
        expected.sort();
        assert_eq!(targets, expected);
        for (from, _, confidence) in &resolution.file_edges {
            assert_eq!(*from, py_idx);
            assert_eq!(*confidence, 0.5);
        }
        assert!(resolution.diagnostics.is_empty());
    }

    #[test]
    fn computed_name_cap() {
        let mut fx = Fixture::new();
        let (py_id, _) = fx.add_file("orchestrator.py", LangId::Python);
        let (js_id, _) = fx.add_file("lib.js", LangId::JavaScript);
        let target = symbol(1, "fn_var", "lib.js", LangId::JavaScript);
        let sym_idx = fx.add_symbol(&target, js_id, "lib.js", LangId::JavaScript);

        // A computed first argument keeps the source text as function_name and
        // drops the site confidence to 0.4 (scanner convention).
        let call_sites = vec![client_call("orchestrator.py", "fn_var", 0.4)];
        let resolution = resolve_client_call_projections(
            &fx.graph,
            &fx.extractions,
            &call_sites,
            Path::new("."),
        );

        assert_eq!(resolution.file_edges.len(), 1);
        let (from, to, confidence) = resolution.file_edges[0];
        let py_idx = fx.graph.file_node_index(py_id).unwrap();
        assert_eq!(from, py_idx);
        assert_eq!(to, sym_idx);
        assert_eq!(confidence, 0.4);
        assert!(resolution.diagnostics.is_empty());
    }

    #[test]
    fn unresolved_emits_diagnostic() {
        let mut fx = Fixture::new();
        let _ = fx.add_file("orchestrator.py", LangId::Python);

        let call_sites = vec![client_call("orchestrator.py", "no_such_fn", 1.0)];
        let resolution = resolve_client_call_projections(
            &fx.graph,
            &fx.extractions,
            &call_sites,
            Path::new("."),
        );

        assert!(resolution.file_edges.is_empty());
        assert_eq!(resolution.diagnostics.len(), 1);
        let diag = &resolution.diagnostics[0];
        assert_eq!(diag.path, PathBuf::from("orchestrator.py"));
        assert_eq!(diag.severity, Severity::Warning);
        assert_eq!(
            diag.message,
            "unresolved MetaCall invocation target: 'no_such_fn'"
        );
        assert!(diag.source_range.is_none());
    }

    /// Characterization: a file-to-symbol client-call edge can never be
    /// absorbed by a scope-resolved symbol-to-symbol reference (endpoint node
    /// types differ, so `(src, dst, kind)` triples never collide).
    #[test]
    fn computed_name_client_call_survives_alongside_scope_reference() {
        use crate::graph::edge::EdgeKind;

        let mut fx = Fixture::new();
        let (py_id, py_idx) = fx.add_file("orchestrator.py", LangId::Python);
        let (js_id, _) = fx.add_file("math.js", LangId::JavaScript);
        let multiply = symbol(1, "multiply", "math.js", LangId::JavaScript);
        let sym_idx = fx.add_symbol(&multiply, js_id, "math.js", LangId::JavaScript);
        let caller = symbol(2, "caller", "orchestrator.py", LangId::Python);
        let caller_idx = fx.add_symbol(&caller, py_id, "orchestrator.py", LangId::Python);

        // Scope-resolved reference (what GraphBuilder produces): sym -> sym @ 1.0.
        fx.graph
            .add_edge_normalized(caller_idx, sym_idx, EdgeKind::Reference, 1.0);

        // Computed-name client call: file -> sym @ 0.4.
        let call_sites = vec![client_call("orchestrator.py", "multiply", 0.4)];
        let resolution = resolve_client_call_projections(
            &fx.graph,
            &fx.extractions,
            &call_sites,
            Path::new("."),
        );
        assert_eq!(resolution.file_edges.len(), 1);
        let (from, to, confidence) = resolution.file_edges[0];
        assert_eq!((from, to, confidence), (py_idx, sym_idx, 0.4));
        fx.graph
            .add_edge_normalized(from, to, EdgeKind::Reference, confidence);

        // Both edges coexist with their own confidences.
        let client_edge = fx.graph.graph().find_edge(py_idx, sym_idx).unwrap();
        let scope_edge = fx.graph.graph().find_edge(caller_idx, sym_idx).unwrap();
        assert_ne!(client_edge, scope_edge);
        assert_eq!(
            fx.graph
                .graph()
                .edge_weight(client_edge)
                .unwrap()
                .confidence,
            0.4
        );
        assert_eq!(
            fx.graph.graph().edge_weight(scope_edge).unwrap().confidence,
            1.0
        );
        assert!(resolution.diagnostics.is_empty());
    }

    #[test]
    fn client_call_stage_projects_the_call_onto_its_symbol() {
        use crate::graph::edge::EdgeKind;

        let mut fx = Fixture::new();
        fx.add_file("/proj/orchestrator.py", LangId::Python);
        let (_, math_idx) = fx.add_file("/proj/math.js", LangId::JavaScript);
        let mut caller_ext =
            FileExtraction::empty(PathBuf::from("/proj/orchestrator.py"), LangId::Python);
        caller_ext.symbols = vec![symbol(
            1,
            "compute",
            "/proj/orchestrator.py",
            LangId::Python,
        )];
        fx.extractions.push(Arc::new(caller_ext));
        fx.graph.add_node(NodeData::Symbol(SymbolNode::from_symbol(
            &symbol(1, "compute", "/proj/orchestrator.py", LangId::Python),
            FileId::new(1).unwrap(),
        )));
        let _ = math_idx;
        let target_sym = symbol(2, "multiply", "/proj/math.js", LangId::JavaScript);
        fx.add_symbol(
            &target_sym,
            FileId::new(2).unwrap(),
            "/proj/math.js",
            LangId::JavaScript,
        );

        let call_sites = vec![CallSite::call(
            PathBuf::from("/proj/orchestrator.py"),
            LangId::Python,
            "multiply".to_string(),
            false,
            Some(test_range()),
            1.0,
        )];
        let mut diagnostics = Vec::new();
        let resolved = apply_client_calls_to_graph(
            &mut fx.graph,
            &fx.extractions,
            &call_sites,
            Path::new("/proj"),
            &mut diagnostics,
        );

        let edge = fx
            .graph
            .reference_edges()
            .find(|(source, target, _)| {
                *source == SymbolId::new(1).unwrap() && *target == SymbolId::new(2).unwrap()
            })
            .expect("the invocation must project onto its symbol");
        assert_eq!(resolved.len(), 1, "the pass hands back its records");
        assert_eq!(resolved[0].target, edge.1);
        assert_eq!(
            resolved[0].confidence, edge.2,
            "the record carries the confidence of the edge it produced"
        );
        let _ = EdgeKind::Reference;
    }
}
