//! Reference resolution via FlattenedScopeCache.
//!
//! Pre-computes the visible scope per file by BFS-ing the import graph
//! once, then resolves references with O(1) lookups instead of
//! per-reference graph traversals.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use rayon::prelude::*;

use crate::graph::edge::{
    CONFIDENCE_CROSS_LANGUAGE, CONFIDENCE_OWN_OR_DIRECT, CONFIDENCE_TRANSITIVE, finite_max,
};
use crate::model::LangId;
use crate::model::{Diagnostic, Severity};
use crate::model::{FileExtraction, FileId, SourceRange, SymbolId, Visibility};

pub type ScopeMap = HashMap<String, Vec<(SymbolId, f32)>>;
pub(crate) type SymbolIndexEntry = (SymbolId, String, LangId, Option<Visibility>);
pub(crate) type SymbolIndex = HashMap<FileId, Vec<SymbolIndexEntry>>;

/// Staging entry after minimum rank filtering.
struct Staged<'a> {
    symbol: SymbolId,
    confidence: f32,
    rank: u8,
    path: &'a Path,
}

/// How one resolved import exposes the target file's names.
///
/// Built from the extracted alias, symbol, and star fields at the single
/// place imports resolve. Bindings refine direct imports only; deeper
/// levels stay file-level because re-export analysis is out of scope.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ImportBinding {
    /// `from x import *`: every public name is visible.
    Star,
    /// `from x import helper`, `import {helper as h}`: one original name
    /// under one local spelling.
    Named { original: String, local: String },
    /// Anything else (plain and namespace imports, side effects): names
    /// stay file-level, as before. Attribute uses such as `ns.func`
    /// resolve through the bare name today; suppressing them needs
    /// base-aware references, which extraction does not produce yet.
    Unfiltered,
}

/// Classify one extracted import into its binding.
///
/// A star import opens the whole target. A captured symbol names the
/// original; the alias, when present, renames it locally. Python
/// from-imports always capture the name, so a missing alias means the
/// local spelling equals the original. Every other shape keeps the
/// file-level behavior.
pub fn import_binding_for(lang: LangId, import: &crate::model::UnresolvedImport) -> ImportBinding {
    if import.star {
        return ImportBinding::Star;
    }
    match (&import.symbol, &import.alias) {
        (Some(original), Some(alias)) => ImportBinding::Named {
            original: original.clone(),
            local: alias.clone(),
        },
        (Some(original), None) if lang == LangId::Python => ImportBinding::Named {
            original: original.clone(),
            local: original.clone(),
        },
        _ => ImportBinding::Unfiltered,
    }
}

/// Bundles the data needed for scope resolution across files.
pub struct ResolutionContext {
    pub symbol_index: SymbolIndex,
    pub import_adjacency: HashMap<FileId, Vec<FileId>>,
    pub file_languages: HashMap<FileId, LangId>,
    pub file_paths: HashMap<FileId, PathBuf>,
    /// Resolved direct imports with their bindings, grouped by importer.
    /// Absent entries behave as `Unfiltered`.
    pub import_bindings: HashMap<FileId, Vec<(FileId, ImportBinding)>>,
}

impl ResolutionContext {
    /// Build a ResolutionContext from extraction results and graph data.
    pub fn from_extractions<F>(
        extractions: &[F],
        path_to_file_id: &HashMap<PathBuf, FileId>,
        import_adjacency: HashMap<FileId, Vec<FileId>>,
        import_bindings: Vec<(FileId, FileId, ImportBinding)>,
    ) -> Self
    where
        F: std::borrow::Borrow<FileExtraction>,
    {
        let symbol_index = build_symbol_index(extractions, path_to_file_id);
        let file_languages: HashMap<_, _> = extractions
            .iter()
            .filter_map(|f| {
                let f = f.borrow();
                Some((path_to_file_id.get(&f.path)?.to_owned(), f.lang))
            })
            .collect();
        let file_paths: HashMap<_, _> = path_to_file_id
            .iter()
            .map(|(path, &fid)| (fid, path.clone()))
            .collect();

        Self {
            symbol_index,
            import_adjacency,
            file_languages,
            file_paths,
            import_bindings: group_bindings(import_bindings),
        }
    }
}

/// Group resolved bindings by importer, dropping exact duplicates.
fn group_bindings(
    bindings: Vec<(FileId, FileId, ImportBinding)>,
) -> HashMap<FileId, Vec<(FileId, ImportBinding)>> {
    let mut seen: HashSet<(FileId, FileId, ImportBinding)> = HashSet::with_capacity(bindings.len());
    let mut grouped: HashMap<FileId, Vec<(FileId, ImportBinding)>> = HashMap::new();
    for (source, target, binding) in bindings {
        if seen.insert((source, target, binding.clone())) {
            grouped.entry(source).or_default().push((target, binding));
        }
    }
    grouped
}

#[derive(Clone, Copy)]
struct PubSym<'a> {
    file_id: FileId,
    symbol: SymbolId,
    lang: LangId,
    path: &'a Path,
    name: &'a str,
}

#[derive(Clone, Copy)]
struct TransitiveEntry<'a> {
    file_id: FileId,
    symbol: SymbolId,
    lang: LangId,
    path: &'a Path,
}

struct ImportCondensation<'a> {
    scc_of: HashMap<FileId, usize>,
    scc_own_pub: Vec<Vec<PubSym<'a>>>,
    shared_scc_map: Vec<Option<HashMap<&'a str, Vec<TransitiveEntry<'a>>>>>,
    reachable_sccs: Vec<Vec<usize>>,
}

fn push_ranked<'a>(
    staged: &mut HashMap<&'a str, (u8, Vec<Staged<'a>>)>,
    name: &'a str,
    symbol: SymbolId,
    confidence: f32,
    rank: u8,
    path: &'a Path,
) {
    match staged.get_mut(name) {
        Some((best, group)) => {
            if rank > *best {
                return;
            }
            if rank < *best {
                *best = rank;
                group.clear();
            }
            group.push(Staged {
                symbol,
                confidence,
                rank,
                path,
            });
        }
        None => {
            staged.insert(
                name,
                (
                    rank,
                    vec![Staged {
                        symbol,
                        confidence,
                        rank,
                        path,
                    }],
                ),
            );
        }
    }
}

/// Condense the import graph into SCCs, emit cycle diagnostics once, and index
/// public symbols per SCC for O(1) shadowed skips during scope builds.
fn condense_imports<'a>(
    ctx: &'a ResolutionContext,
    diagnostics: &mut Vec<Diagnostic>,
) -> ImportCondensation<'a> {
    use petgraph::algo::tarjan_scc;
    use petgraph::graph::DiGraph;

    let mut id_to_node = HashMap::with_capacity(ctx.symbol_index.len());
    let mut import_graph = DiGraph::<FileId, (), u32>::with_capacity(
        ctx.symbol_index.len(),
        ctx.import_adjacency.values().map(Vec::len).sum(),
    );

    let ensure_node = |fid: FileId,
                       map: &mut HashMap<FileId, petgraph::graph::NodeIndex<u32>>,
                       graph: &mut DiGraph<FileId, (), u32>| {
        *map.entry(fid).or_insert_with(|| graph.add_node(fid))
    };

    for &fid in ctx.symbol_index.keys() {
        ensure_node(fid, &mut id_to_node, &mut import_graph);
    }
    for (&from, neighbors) in &ctx.import_adjacency {
        let from_idx = ensure_node(from, &mut id_to_node, &mut import_graph);
        for &to in neighbors {
            let to_idx = ensure_node(to, &mut id_to_node, &mut import_graph);
            import_graph.add_edge(from_idx, to_idx, ());
        }
    }

    let sccs = tarjan_scc(&import_graph);
    let num_sccs = sccs.len();
    let mut scc_of = HashMap::with_capacity(import_graph.node_count());
    let mut scc_own_pub: Vec<Vec<PubSym<'a>>> = vec![Vec::new(); num_sccs];

    for (scc_id, members) in sccs.iter().enumerate() {
        for &node_idx in members {
            let fid = import_graph[node_idx];
            scc_of.insert(fid, scc_id);

            let Some(symbols) = ctx.symbol_index.get(&fid) else {
                continue;
            };
            let default_vis = ctx
                .file_languages
                .get(&fid)
                .map(|&lang| crate::language::spec_for(lang).default_visibility)
                .unwrap_or(crate::language::DefaultVisibility::PublicByDefault);
            let path: &Path = ctx
                .file_paths
                .get(&fid)
                .map(PathBuf::as_path)
                .unwrap_or_else(|| Path::new(""));
            let pub_by_default = matches!(
                default_vis,
                crate::language::DefaultVisibility::PublicByDefault
            );
            for (sym_id, name, sym_lang, visibility) in symbols {
                let is_public = match visibility {
                    Some(Visibility::Public) => true,
                    Some(Visibility::Private) => false,
                    None => pub_by_default,
                };
                if is_public {
                    scc_own_pub[scc_id].push(PubSym {
                        file_id: fid,
                        symbol: *sym_id,
                        lang: *sym_lang,
                        path,
                        name: name.as_str(),
                    });
                }
            }
        }
    }

    // Collect circular-import diagnostics deterministically in (target path, source path) order.
    let mut cycle_diags: Vec<(&Path, Diagnostic)> = Vec::new();
    let mut scc_deps: Vec<Vec<usize>> = vec![Vec::new(); num_sccs];
    for (&u, neighbors) in &ctx.import_adjacency {
        let Some(&scc_u) = scc_of.get(&u) else {
            continue;
        };
        for &v in neighbors {
            let Some(&scc_v) = scc_of.get(&v) else {
                continue;
            };
            if scc_u == scc_v {
                if ctx.symbol_index.contains_key(&v) {
                    let u_path = ctx
                        .file_paths
                        .get(&u)
                        .cloned()
                        .unwrap_or_else(|| PathBuf::from("<unknown>"));
                    let v_path = ctx
                        .file_paths
                        .get(&v)
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "<unknown>".to_string());
                    let sort_target = ctx
                        .file_paths
                        .get(&v)
                        .map(PathBuf::as_path)
                        .unwrap_or_else(|| Path::new(""));
                    cycle_diags.push((
                        sort_target,
                        Diagnostic {
                            path: u_path.clone(),
                            severity: Severity::Warning,
                            message: format!(
                                "circular import detected: {} imports {}, closing a dependency cycle",
                                u_path.display(),
                                v_path
                            ),
                            source_range: None,
                        },
                    ));
                }
            } else {
                scc_deps[scc_u].push(scc_v);
            }
        }
    }
    cycle_diags.sort_by(|a, b| a.0.cmp(b.0).then(a.1.path.cmp(&b.1.path)));
    diagnostics.extend(cycle_diags.into_iter().map(|(_, d)| d));

    for deps in &mut scc_deps {
        deps.sort_unstable();
        deps.dedup();
    }

    // tarjan_scc emits SCCs in reverse topological order: deps have indices < c.
    let words = num_sccs.div_ceil(64);
    let mut reach_bits: Vec<Vec<u64>> = vec![vec![0u64; words]; num_sccs];
    let mut reachable_sccs: Vec<Vec<usize>> = vec![Vec::new(); num_sccs];
    for c in 0..num_sccs {
        reach_bits[c][c / 64] |= 1u64 << (c % 64);
        for &dep in &scc_deps[c] {
            let (low, high) = reach_bits.split_at_mut(c);
            for (dst, src) in high[0].iter_mut().zip(low[dep].iter()) {
                *dst |= *src;
            }
        }
        let mut list = Vec::new();
        for (w, &word) in reach_bits[c].iter().enumerate() {
            let mut bits = word;
            while bits != 0 {
                let tz = bits.trailing_zeros() as usize;
                list.push(w * 64 + tz);
                bits &= bits - 1;
            }
        }
        reachable_sccs[c] = list;
    }

    // Build shared name-bucketed maps only for multi-file SCCs, where many files
    // query the same reachable symbols and rank-0/1 shadowing skips entire buckets.
    let mut shared_scc_map: Vec<Option<HashMap<&'a str, Vec<TransitiveEntry<'a>>>>> =
        vec![None; num_sccs];
    for (c, members) in sccs.iter().enumerate() {
        if members.len() > 1 {
            let mut by_name: HashMap<&'a str, Vec<TransitiveEntry<'a>>> = HashMap::new();
            for &dep in &reachable_sccs[c] {
                for sym in &scc_own_pub[dep] {
                    by_name.entry(sym.name).or_default().push(TransitiveEntry {
                        file_id: sym.file_id,
                        symbol: sym.symbol,
                        lang: sym.lang,
                        path: sym.path,
                    });
                }
            }
            shared_scc_map[c] = Some(by_name);
        }
    }

    ImportCondensation {
        scc_of,
        scc_own_pub,
        shared_scc_map,
        reachable_sccs,
    }
}

fn transitive_rank(source_lang: Option<LangId>, sym_lang: LangId) -> (f32, u8) {
    let same_lang = source_lang.is_some() && source_lang == Some(sym_lang);
    let diff_lang = source_lang.is_some() && source_lang != Some(sym_lang);
    let confidence = if diff_lang {
        CONFIDENCE_CROSS_LANGUAGE
    } else {
        CONFIDENCE_TRANSITIVE
    };
    let rank = if same_lang { 2 } else { 3 };
    (confidence, rank)
}

/// Pre-computed visible scope for each file.
///
/// Scope = own symbols + public symbols from imported files transitively.
/// Local symbols take priority over imported (shadowing).
#[derive(Debug, Clone, Default)]
pub struct FlattenedScopeCache {
    scopes: HashMap<FileId, ScopeMap>,
}

impl FlattenedScopeCache {
    /// Build the scope cache from the file->symbols index and import adjacency.
    ///
    /// Uses SCC condensation over the import graph and rank-gated symbol staging
    /// while preserving exact direct-import bindings and cycle diagnostics:
    /// - 1.0: own file or direct import, same language
    /// - 0.8: transitive import, same language
    /// - 0.6: cross-language imports
    pub fn build(ctx: &ResolutionContext, diagnostics: &mut Vec<Diagnostic>) -> Self {
        let cond = condense_imports(ctx, diagnostics);
        let scopes: HashMap<FileId, ScopeMap> = ctx
            .symbol_index
            .par_iter()
            .map(|(&file_id, _)| (file_id, Self::compute_scope(file_id, ctx, &cond)))
            .collect();

        Self { scopes }
    }

    fn compute_scope(
        file_id: FileId,
        ctx: &ResolutionContext,
        cond: &ImportCondensation<'_>,
    ) -> ScopeMap {
        let source_lang = ctx.file_languages.get(&file_id).copied();
        let own_path = ctx
            .file_paths
            .get(&file_id)
            .map(PathBuf::as_path)
            .unwrap_or_else(|| Path::new(""));

        let mut staged: HashMap<&str, (u8, Vec<Staged<'_>>)> = HashMap::new();

        // Rank 0: own symbols (public and private).
        if let Some(own_symbols) = ctx.symbol_index.get(&file_id) {
            for (sym_id, name, _, _) in own_symbols {
                push_ranked(
                    &mut staged,
                    name.as_str(),
                    *sym_id,
                    CONFIDENCE_OWN_OR_DIRECT,
                    0,
                    own_path,
                );
            }
        }

        // Collect deduplicated direct import targets (distance 1).
        let mut direct_set: HashSet<FileId> = HashSet::new();
        let mut direct_targets: Vec<FileId> = Vec::new();
        if let Some(neighbors) = ctx.import_adjacency.get(&file_id) {
            for &neighbor in neighbors {
                if neighbor != file_id && direct_set.insert(neighbor) {
                    direct_targets.push(neighbor);
                }
            }
        }

        if !direct_targets.is_empty() {
            let mut direct: HashMap<FileId, Vec<&ImportBinding>> = HashMap::new();
            if let Some(edges) = ctx.import_bindings.get(&file_id) {
                for (target, binding) in edges {
                    let entry = direct.entry(*target).or_default();
                    if !entry.contains(&binding) {
                        entry.push(binding);
                    }
                }
            }

            for &target in &direct_targets {
                let Some(symbols) = ctx.symbol_index.get(&target) else {
                    continue;
                };
                let default_vis = ctx
                    .file_languages
                    .get(&target)
                    .map(|&lang| crate::language::spec_for(lang).default_visibility)
                    .unwrap_or(crate::language::DefaultVisibility::PublicByDefault);
                let pub_by_default = matches!(
                    default_vis,
                    crate::language::DefaultVisibility::PublicByDefault
                );
                let path: &Path = ctx
                    .file_paths
                    .get(&target)
                    .map(PathBuf::as_path)
                    .unwrap_or_else(|| Path::new(""));
                let bindings = direct.get(&target).map(Vec::as_slice);
                let precise = bindings.is_some_and(|list| {
                    !list.is_empty()
                        && list
                            .iter()
                            .all(|b| matches!(b, ImportBinding::Star | ImportBinding::Named { .. }))
                });
                let open = !precise
                    || bindings
                        .is_some_and(|list| list.iter().any(|b| matches!(b, ImportBinding::Star)));

                for (sym_id, name, sym_lang, visibility) in symbols {
                    let is_public = match visibility {
                        Some(Visibility::Public) => true,
                        Some(Visibility::Private) => false,
                        None => pub_by_default,
                    };
                    if !is_public {
                        continue;
                    }

                    let same_lang = source_lang.is_some() && source_lang == Some(*sym_lang);
                    let diff_lang = source_lang.is_some() && source_lang != Some(*sym_lang);
                    let confidence = if same_lang {
                        CONFIDENCE_OWN_OR_DIRECT
                    } else if diff_lang {
                        CONFIDENCE_CROSS_LANGUAGE
                    } else {
                        CONFIDENCE_TRANSITIVE
                    };
                    let rank = if same_lang { 1 } else { 3 };

                    if open {
                        push_ranked(&mut staged, name, *sym_id, confidence, rank, path);
                    }
                    if let Some(bindings) = bindings {
                        for local in local_spellings(name, open, bindings) {
                            push_ranked(&mut staged, local, *sym_id, confidence, rank, path);
                        }
                    }
                }
            }

            // Distance >= 2: transitive reachable SCCs, excluding self and direct imports.
            if let Some(&scc_id) = cond.scc_of.get(&file_id) {
                if let Some(by_name) = &cond.shared_scc_map[scc_id] {
                    for (&name, entries) in by_name {
                        if staged.get(name).is_some_and(|(best, _)| *best <= 1) {
                            continue;
                        }
                        for entry in entries {
                            if entry.file_id == file_id || direct_set.contains(&entry.file_id) {
                                continue;
                            }
                            let (confidence, rank) = transitive_rank(source_lang, entry.lang);
                            push_ranked(
                                &mut staged,
                                name,
                                entry.symbol,
                                confidence,
                                rank,
                                entry.path,
                            );
                        }
                    }
                } else {
                    for &dep in &cond.reachable_sccs[scc_id] {
                        if dep == scc_id {
                            continue;
                        }
                        for sym in &cond.scc_own_pub[dep] {
                            if sym.file_id == file_id || direct_set.contains(&sym.file_id) {
                                continue;
                            }
                            if staged.get(sym.name).is_some_and(|(best, _)| *best <= 1) {
                                continue;
                            }
                            let (confidence, rank) = transitive_rank(source_lang, sym.lang);
                            push_ranked(
                                &mut staged,
                                sym.name,
                                sym.symbol,
                                confidence,
                                rank,
                                sym.path,
                            );
                        }
                    }
                }
            }
        }

        // Remaining candidates keep a deterministic total order: rank, confidence,
        // path, then raw identifier.
        let mut scope: ScopeMap = HashMap::with_capacity(staged.len());
        for (name, (_, mut group)) in staged {
            group.sort_by(|a, b| {
                a.rank
                    .cmp(&b.rank)
                    .then(b.confidence.total_cmp(&a.confidence))
                    .then(a.path.cmp(b.path))
                    .then(a.symbol.to_raw().cmp(&b.symbol.to_raw()))
            });
            scope.insert(
                name.to_string(),
                group
                    .into_iter()
                    .map(|candidate| (candidate.symbol, candidate.confidence))
                    .collect(),
            );
        }

        scope
    }

    /// Look up a name in a file's flattened scope.
    ///
    /// Returns matching symbols with confidence scores, or None if not found.
    pub fn resolve(&self, file_id: FileId, name: &str) -> Option<&[(SymbolId, f32)]> {
        self.scopes
            .get(&file_id)
            .and_then(|s| s.get(name).map(|v| v.as_slice()))
    }

    /// Full scope for a file: name to candidates with confidence.
    pub fn scope(&self, file_id: FileId) -> Option<&ScopeMap> {
        self.scopes.get(&file_id)
    }

    /// Iterate over every file scope.
    pub fn iter_scopes(&self) -> impl Iterator<Item = (FileId, &ScopeMap)> {
        self.scopes.iter().map(|(&file_id, scope)| (file_id, scope))
    }

    /// Returns the number of scopes in the cache.
    pub fn len(&self) -> usize {
        self.scopes.len()
    }

    /// Returns true if the cache is empty.
    pub fn is_empty(&self) -> bool {
        self.scopes.is_empty()
    }
}

/// One resolved use of a name, with the site that produced it.
///
/// The graph edge alone names the source and target symbols; this record keeps
/// the reference range too, so a consumer can point at the exact use instead of
/// re-deriving the mapping from names.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedReference {
    /// Path of the referencing file, as extracted.
    pub file_path: PathBuf,
    /// Range of the unresolved reference itself.
    pub range: SourceRange,
    /// Symbol that contains the reference.
    pub source: SymbolId,
    /// Symbol the name resolves to.
    pub target: SymbolId,
    /// Confidence threaded from the scope cache.
    pub confidence: f32,
}

#[derive(Clone, Copy)]
struct SpanEntry {
    byte_start: usize,
    byte_end: usize,
    orig_idx: usize,
    id: SymbolId,
}

/// Prefix-max-end interval index over a file's symbols for fast innermost
/// enclosing-symbol queries.
pub(crate) struct EnclosingSymbolIndex {
    entries: Vec<SpanEntry>,
    prefix_max_end: Vec<usize>,
}

impl EnclosingSymbolIndex {
    pub(crate) fn from_symbols(symbols: &[crate::model::Symbol]) -> Self {
        let mut entries: Vec<SpanEntry> = symbols
            .iter()
            .enumerate()
            .map(|(orig_idx, symbol)| SpanEntry {
                byte_start: symbol.source_range.byte_start,
                byte_end: symbol.source_range.byte_end,
                orig_idx,
                id: symbol.id,
            })
            .collect();
        entries.sort_by_key(|entry| (entry.byte_start, entry.orig_idx));

        let mut prefix_max_end = Vec::with_capacity(entries.len());
        let mut running_max = 0usize;
        for entry in &entries {
            running_max = running_max.max(entry.byte_end);
            prefix_max_end.push(running_max);
        }

        Self {
            entries,
            prefix_max_end,
        }
    }

    pub(crate) fn find(&self, range: &SourceRange) -> Option<SymbolId> {
        let upper = self
            .entries
            .partition_point(|entry| entry.byte_start <= range.byte_start);
        let mut best: Option<(usize, usize, SymbolId)> = None;
        for i in (0..upper).rev() {
            if self.prefix_max_end[i] < range.byte_end {
                break;
            }
            let entry = self.entries[i];
            if entry.byte_end >= range.byte_end {
                let len = entry.byte_end - entry.byte_start;
                let replace = match best {
                    None => true,
                    Some((best_len, best_idx, _)) => {
                        len < best_len || (len == best_len && entry.orig_idx < best_idx)
                    }
                };
                if replace {
                    best = Some((len, entry.orig_idx, entry.id));
                }
            }
        }
        best.map(|(_, _, id)| id)
    }
}

/// Resolve every reference and keep its use site.
///
/// Records follow extraction order and, within one file, reference order. A
/// reference with no scope match emits one Warning and no record; the warnings
/// are appended to `diagnostics` exactly as `resolve_all_references` reports
/// them. Confidence is threaded from the `FlattenedScopeCache` (1.0
/// local/direct, 0.8 transitive, 0.6 cross-language).
///
/// A self-recursive reference, such as a function that calls itself, keeps
/// `source == target`. The record is a real use site; the graph folds it into a
/// self-loop `Reference` edge, which is what classifies a self-recursive unit
/// as a `SelfLoop` deployability hint.
pub fn resolve_references_detailed<F>(
    extractions: &[F],
    path_to_file_id: &HashMap<PathBuf, FileId>,
    scope_cache: &FlattenedScopeCache,
    diagnostics: &mut Vec<Diagnostic>,
) -> Vec<ResolvedReference>
where
    F: std::borrow::Borrow<FileExtraction> + Sync,
{
    #[allow(clippy::type_complexity)]
    let results: Vec<(Vec<ResolvedReference>, Vec<Diagnostic>)> = extractions
        .par_iter()
        .map(|file_ext| {
            let file_ext = file_ext.borrow();
            let mut local_refs = Vec::new();
            let mut local_diags = Vec::new();

            let file_id = match path_to_file_id.get(&file_ext.path) {
                Some(&id) => id,
                None => return (local_refs, local_diags),
            };

            let file_path = &file_ext.path;
            let enclosing = (!file_ext.references.is_empty())
                .then(|| EnclosingSymbolIndex::from_symbols(&file_ext.symbols));
            for ref_ in &file_ext.references {
                if let Some(matches) = scope_cache.resolve(file_id, &ref_.name) {
                    if let Some(source_id) =
                        enclosing.as_ref().and_then(|idx| idx.find(&ref_.range))
                    {
                        for &(target_id, confidence) in matches {
                            local_refs.push(ResolvedReference {
                                file_path: file_path.clone(),
                                range: ref_.range.clone(),
                                source: source_id,
                                target: target_id,
                                confidence,
                            });
                        }
                    }
                } else {
                    local_diags.push(Diagnostic {
                        path: file_path.clone(),
                        severity: Severity::Warning,
                        message: format!("unresolved reference: '{}'", ref_.name),
                        source_range: Some(ref_.range.clone()),
                    });
                }
            }
            (local_refs, local_diags)
        })
        .collect();

    let mut resolved = Vec::new();
    for (mut local_refs, local_diags) in results {
        resolved.append(&mut local_refs);
        diagnostics.extend(local_diags);
    }
    resolved
}

/// Fold resolved use sites into one edge per `(source, target)` pair.
///
/// Duplicates max-merge their confidence and the result is ordered by symbol
/// id, so the edge list does not depend on discovery or resolution order. A
/// self-recursive use site folds into a self edge, which is intended: the SCC
/// pass reports such a unit as a `SelfLoop` hint.
pub fn reference_edges(resolved: &[ResolvedReference]) -> Vec<(SymbolId, SymbolId, f32)> {
    let mut seen: HashMap<(SymbolId, SymbolId), f32> = HashMap::with_capacity(resolved.len());
    for reference in resolved {
        seen.entry((reference.source, reference.target))
            .and_modify(|confidence| {
                *confidence = finite_max(*confidence, reference.confidence);
            })
            .or_insert(reference.confidence);
    }
    let mut edges: Vec<_> = seen
        .into_iter()
        .map(|((source, target), confidence)| (source, target, confidence))
        .collect();
    edges.sort_by_key(|(source, target, _)| (source.to_raw(), target.to_raw()));
    edges
}

/// Resolve all references across extracted files.
///
/// Returns a list of (source_symbol_id, target_symbol_id, confidence) triples
/// representing ReferenceEdges to add. Confidence is threaded from the
/// FlattenedScopeCache (1.0 local/direct, 0.8 transitive, 0.6 cross-language).
/// Warnings for unresolved references are appended to `diagnostics`.
pub fn resolve_all_references<F>(
    extractions: &[F],
    path_to_file_id: &HashMap<PathBuf, FileId>,
    scope_cache: &FlattenedScopeCache,
    diagnostics: &mut Vec<Diagnostic>,
) -> Vec<(SymbolId, SymbolId, f32)>
where
    F: std::borrow::Borrow<FileExtraction> + Sync,
{
    let resolved =
        resolve_references_detailed(extractions, path_to_file_id, scope_cache, diagnostics);
    reference_edges(&resolved)
}

/// Build a symbol index from extracted files and a path-to-FileId mapping.
///
/// Returns: SymbolIndex
pub fn build_symbol_index<F>(
    extractions: &[F],
    path_to_file_id: &HashMap<PathBuf, FileId>,
) -> SymbolIndex
where
    F: std::borrow::Borrow<FileExtraction>,
{
    let mut index: SymbolIndex = HashMap::new();

    for file_ext in extractions {
        let file_ext = file_ext.borrow();
        if let Some(&file_id) = path_to_file_id.get(&file_ext.path) {
            let entries: Vec<_> = file_ext
                .symbols
                .iter()
                .map(|s| (s.id, s.name.clone(), s.language, s.visibility))
                .collect();
            index.entry(file_id).or_default().extend(entries);
        }
    }

    index
}

/// Local spellings a direct import adds for one declared name.
///
/// A precise pair exposes exactly its declared names, so an identity rename
/// still contributes its spelling. An open pair already carries the declared
/// name, so only a real rename adds a second spelling. Exact duplicates cannot
/// occur: the binding list is deduplicated when it is grouped by target.
fn local_spellings<'a>(
    declared: &str,
    open: bool,
    bindings: &[&'a ImportBinding],
) -> impl Iterator<Item = &'a str> {
    bindings.iter().filter_map(move |binding| match binding {
        ImportBinding::Named { original, local }
            if original == declared && (!open || local != declared) =>
        {
            Some(local.as_str())
        }
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn empty_cache() {
        let cache = FlattenedScopeCache {
            scopes: HashMap::new(),
        };
        assert!(cache.is_empty());
        assert_eq!(cache.len(), 0);
        assert!(cache.resolve(FileId::new(1).unwrap(), "foo").is_none());
    }

    #[test]
    fn detailed_resolution_keeps_each_use_site_and_the_triples_are_unchanged() {
        use crate::model::{LineColumn, Symbol, SymbolKind, UnresolvedReference};

        fn range(start: usize, end: usize) -> SourceRange {
            SourceRange {
                byte_start: start,
                byte_end: end,
                start: LineColumn {
                    line: 0,
                    column: start,
                },
                end: LineColumn {
                    line: 0,
                    column: end,
                },
            }
        }

        fn symbol(id: u32, name: &str, start: usize, end: usize, path: &std::path::Path) -> Symbol {
            Symbol {
                id: SymbolId::new(id).unwrap(),
                name: name.to_string(),
                kind: SymbolKind::Function,
                language: LangId::Python,
                file_path: path.to_path_buf(),
                source_range: range(start, end),
                name_range: None,
                visibility: None,
                signature: None,
                docstring: None,
                is_async: false,
            }
        }

        let path = PathBuf::from("a.py");
        let file_id = FileId::new(1).unwrap();
        let mut file = FileExtraction::empty(path.clone(), LangId::Python);
        file.symbols = vec![
            symbol(1, "caller", 0, 100, &path),
            symbol(2, "helper", 200, 210, &path),
        ];
        file.references = vec![
            UnresolvedReference {
                name: "helper".into(),
                range: range(10, 16),
            },
            UnresolvedReference {
                name: "helper".into(),
                range: range(30, 36),
            },
        ];
        let mut symbol_index: SymbolIndex = HashMap::new();
        symbol_index.insert(
            file_id,
            vec![
                (
                    SymbolId::new(1).unwrap(),
                    "caller".into(),
                    LangId::Python,
                    None,
                ),
                (
                    SymbolId::new(2).unwrap(),
                    "helper".into(),
                    LangId::Python,
                    None,
                ),
            ],
        );
        let ctx = ResolutionContext {
            symbol_index,
            import_adjacency: HashMap::new(),
            file_languages: HashMap::from([(file_id, LangId::Python)]),
            file_paths: HashMap::from([(file_id, path.clone())]),
            import_bindings: HashMap::new(),
        };
        let cache = FlattenedScopeCache::build(&ctx, &mut Vec::new());
        let extractions = vec![file];
        let paths = HashMap::from([(path, file_id)]);

        let mut diagnostics = Vec::new();
        let resolved = resolve_references_detailed(&extractions, &paths, &cache, &mut diagnostics);

        assert!(diagnostics.is_empty());
        assert_eq!(resolved.len(), 2, "one record per use site");
        assert_eq!(resolved[0].range.byte_start, 10);
        assert_eq!(resolved[1].range.byte_start, 30);
        assert!(
            resolved
                .iter()
                .all(|record| record.source == SymbolId::new(1).unwrap())
        );
        assert!(
            resolved.iter().all(
                |record| record.target == SymbolId::new(2).unwrap() && record.confidence == 1.0
            )
        );

        let mut wrapper_diagnostics = Vec::new();
        let triples =
            resolve_all_references(&extractions, &paths, &cache, &mut wrapper_diagnostics);
        assert!(wrapper_diagnostics.is_empty());
        assert_eq!(
            triples,
            vec![(SymbolId::new(1).unwrap(), SymbolId::new(2).unwrap(), 1.0)],
            "the wrapper max-merges the two use sites into one edge"
        );
    }

    #[test]
    fn reference_edge_fold_ignores_non_finite_input_in_either_order() {
        use crate::model::{LineColumn, SourceRange};

        fn record(source: u32, target: u32, confidence: f32) -> ResolvedReference {
            ResolvedReference {
                file_path: PathBuf::from("/proj/a.py"),
                range: SourceRange {
                    byte_start: 0,
                    byte_end: 1,
                    start: LineColumn { line: 0, column: 0 },
                    end: LineColumn { line: 0, column: 1 },
                },
                source: SymbolId::new(source).unwrap(),
                target: SymbolId::new(target).unwrap(),
                confidence,
            }
        }

        let forward = vec![record(1, 2, f32::NAN), record(1, 2, 0.5)];
        let backward = vec![record(1, 2, 0.5), record(1, 2, f32::NAN)];
        for resolved in [forward, backward] {
            assert_eq!(
                reference_edges(&resolved),
                vec![(SymbolId::new(1).unwrap(), SymbolId::new(2).unwrap(), 0.5)],
                "the fold result must not depend on arrival order"
            );
        }
    }

    #[test]
    fn scope_cache_resolve_own_file() {
        let mut symbol_index: SymbolIndex = HashMap::new();
        symbol_index.insert(
            FileId::new(1).unwrap(),
            vec![(
                SymbolId::new(10).unwrap(),
                "main".into(),
                LangId::Python,
                None,
            )],
        );

        let ctx = ResolutionContext {
            symbol_index,
            import_adjacency: HashMap::new(),
            file_languages: HashMap::from([(FileId::new(1).unwrap(), LangId::Python)]),
            file_paths: HashMap::new(),
            import_bindings: HashMap::new(),
        };

        let cache = FlattenedScopeCache::build(&ctx, &mut Vec::new());
        let result = cache.resolve(FileId::new(1).unwrap(), "main");
        assert!(result.is_some());
        let matches = result.unwrap();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].0, SymbolId::new(10).unwrap());
        assert_eq!(matches[0].1, 1.0);
    }

    #[test]
    fn scope_cache_resolve_imported_symbol() {
        let mut symbol_index = HashMap::new();
        symbol_index.insert(FileId::new(1).unwrap(), vec![]);
        symbol_index.insert(
            FileId::new(2).unwrap(),
            vec![(
                SymbolId::new(20).unwrap(),
                "helper".into(),
                LangId::Python,
                Some(Visibility::Public),
            )],
        );

        let ctx = ResolutionContext {
            symbol_index,
            import_adjacency: HashMap::from([(
                FileId::new(1).unwrap(),
                vec![FileId::new(2).unwrap()],
            )]),
            file_languages: HashMap::from([
                (FileId::new(1).unwrap(), LangId::Python),
                (FileId::new(2).unwrap(), LangId::Python),
            ]),
            file_paths: HashMap::new(),
            import_bindings: HashMap::new(),
        };

        let cache = FlattenedScopeCache::build(&ctx, &mut Vec::new());
        let result = cache.resolve(FileId::new(1).unwrap(), "helper");
        assert!(result.is_some());
        let matches = result.unwrap();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].0, SymbolId::new(20).unwrap());
        assert_eq!(matches[0].1, 1.0);
    }

    #[test]
    fn scope_cache_missing_symbol() {
        let mut symbol_index = HashMap::new();
        symbol_index.insert(
            FileId::new(1).unwrap(),
            vec![(
                SymbolId::new(10).unwrap(),
                "foo".into(),
                LangId::Python,
                None,
            )],
        );

        let ctx = ResolutionContext {
            symbol_index,
            import_adjacency: HashMap::new(),
            file_languages: HashMap::from([(FileId::new(1).unwrap(), LangId::Python)]),
            file_paths: HashMap::new(),
            import_bindings: HashMap::new(),
        };

        let cache = FlattenedScopeCache::build(&ctx, &mut Vec::new());
        assert!(cache.resolve(FileId::new(1).unwrap(), "bar").is_none());
    }

    #[test]
    fn scope_cache_cycle_safe() {
        let mut symbol_index = HashMap::new();
        symbol_index.insert(
            FileId::new(1).unwrap(),
            vec![(
                SymbolId::new(10).unwrap(),
                "a".into(),
                LangId::Python,
                Some(Visibility::Public),
            )],
        );
        symbol_index.insert(
            FileId::new(2).unwrap(),
            vec![(
                SymbolId::new(20).unwrap(),
                "b".into(),
                LangId::Python,
                Some(Visibility::Public),
            )],
        );

        // Cycle: 0 -> 1 -> 0
        let ctx = ResolutionContext {
            symbol_index,
            import_adjacency: HashMap::from([
                (FileId::new(1).unwrap(), vec![FileId::new(2).unwrap()]),
                (FileId::new(2).unwrap(), vec![FileId::new(1).unwrap()]),
            ]),
            file_languages: HashMap::from([
                (FileId::new(1).unwrap(), LangId::Python),
                (FileId::new(2).unwrap(), LangId::Python),
            ]),
            file_paths: HashMap::new(),
            import_bindings: HashMap::new(),
        };

        let cache = FlattenedScopeCache::build(&ctx, &mut Vec::new());
        // Should not infinite loop
        assert!(cache.resolve(FileId::new(1).unwrap(), "b").is_some());
        assert!(cache.resolve(FileId::new(2).unwrap(), "a").is_some());
    }

    #[test]
    fn scope_cache_cross_language_confidence() {
        let mut symbol_index = HashMap::new();
        symbol_index.insert(FileId::new(1).unwrap(), vec![]);
        symbol_index.insert(
            FileId::new(2).unwrap(),
            vec![(
                SymbolId::new(20).unwrap(),
                "util".into(),
                LangId::Rust,
                Some(Visibility::Public),
            )],
        );

        let ctx = ResolutionContext {
            symbol_index,
            import_adjacency: HashMap::from([(
                FileId::new(1).unwrap(),
                vec![FileId::new(2).unwrap()],
            )]),
            file_languages: HashMap::from([
                (FileId::new(1).unwrap(), LangId::Python),
                (FileId::new(2).unwrap(), LangId::Rust),
            ]),
            file_paths: HashMap::new(),
            import_bindings: HashMap::new(),
        };

        let cache = FlattenedScopeCache::build(&ctx, &mut Vec::new());
        let result = cache.resolve(FileId::new(1).unwrap(), "util");
        assert!(result.is_some());
        assert_eq!(result.unwrap()[0].1, 0.6);
    }

    #[test]
    fn resolve_references_creates_edges() {
        use crate::model::{LineColumn, SourceRange, Symbol, SymbolKind, UnresolvedReference};

        let sym_a = Symbol {
            id: SymbolId::new(1).unwrap(),
            name: "caller".into(),
            kind: SymbolKind::Function,
            language: LangId::Python,
            file_path: PathBuf::from("/proj/a.py"),
            source_range: SourceRange {
                byte_start: 0,
                byte_end: 50,
                start: LineColumn { line: 0, column: 0 },
                end: LineColumn { line: 2, column: 0 },
            },
            name_range: None,
            visibility: None,
            signature: None,
            docstring: None,
            is_async: false,
        };

        let mut file = FileExtraction::empty(PathBuf::from("/proj/a.py"), LangId::Python);
        file.symbols = vec![sym_a];
        file.references = vec![UnresolvedReference {
            name: "helper".into(),
            range: SourceRange {
                byte_start: 20,
                byte_end: 26,
                start: LineColumn { line: 1, column: 4 },
                end: LineColumn {
                    line: 1,
                    column: 10,
                },
            },
        }];

        let mut path_to_file_id = HashMap::new();
        path_to_file_id.insert(PathBuf::from("/proj/a.py"), FileId::new(1).unwrap());

        let mut scopes: HashMap<FileId, ScopeMap> = HashMap::new();
        let mut scope = HashMap::new();
        scope.insert("helper".into(), vec![(SymbolId::new(99).unwrap(), 1.0)]);
        scopes.insert(FileId::new(1).unwrap(), scope);

        let cache = FlattenedScopeCache { scopes };

        let edges = resolve_all_references(&[file], &path_to_file_id, &cache, &mut Vec::new());
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].0, SymbolId::new(1).unwrap());
        assert_eq!(edges[0].1, SymbolId::new(99).unwrap());
        assert_eq!(edges[0].2, 1.0);
    }

    #[test]
    fn resolve_references_selects_innermost_enclosing_symbol_regardless_of_vector_order() {
        use crate::model::{LineColumn, SourceRange, Symbol, SymbolKind, UnresolvedReference};

        // Inner method (span 40: 10..50)
        let inner_method = Symbol {
            id: SymbolId::new(1).unwrap(),
            name: "inner_method".into(),
            kind: SymbolKind::Method,
            language: LangId::Python,
            file_path: PathBuf::from("/proj/a.py"),
            source_range: SourceRange {
                byte_start: 10,
                byte_end: 50,
                start: LineColumn { line: 1, column: 0 },
                end: LineColumn { line: 3, column: 0 },
            },
            name_range: None,
            visibility: None,
            signature: None,
            docstring: None,
            is_async: false,
        };

        // Outer class (span 100: 0..100) placed AFTER inner_method in vector
        let outer_class = Symbol {
            id: SymbolId::new(2).unwrap(),
            name: "OuterClass".into(),
            kind: SymbolKind::Class,
            language: LangId::Python,
            file_path: PathBuf::from("/proj/a.py"),
            source_range: SourceRange {
                byte_start: 0,
                byte_end: 100,
                start: LineColumn { line: 0, column: 0 },
                end: LineColumn { line: 5, column: 0 },
            },
            name_range: None,
            visibility: None,
            signature: None,
            docstring: None,
            is_async: false,
        };

        let mut file = FileExtraction::empty(PathBuf::from("/proj/a.py"), LangId::Python);
        file.symbols = vec![inner_method, outer_class]; // Order: inner first, outer second
        file.references = vec![UnresolvedReference {
            name: "helper".into(),
            range: SourceRange {
                byte_start: 20,
                byte_end: 26,
                start: LineColumn { line: 2, column: 4 },
                end: LineColumn {
                    line: 2,
                    column: 10,
                },
            },
        }];

        let mut path_to_file_id = HashMap::new();
        path_to_file_id.insert(PathBuf::from("/proj/a.py"), FileId::new(1).unwrap());

        let mut scopes: HashMap<FileId, ScopeMap> = HashMap::new();
        let mut scope = HashMap::new();
        scope.insert("helper".into(), vec![(SymbolId::new(99).unwrap(), 1.0)]);
        scopes.insert(FileId::new(1).unwrap(), scope);

        let cache = FlattenedScopeCache { scopes };

        let edges = resolve_all_references(&[file], &path_to_file_id, &cache, &mut Vec::new());
        assert_eq!(edges.len(), 1);
        // Must resolve from SymbolId(1) (inner_method), NOT SymbolId(2) (outer_class)
        assert_eq!(
            edges[0].0,
            SymbolId::new(1).unwrap(),
            "Reference should attach to innermost symbol SymbolId(1), but attached to SymbolId({})",
            edges[0].0.to_raw()
        );
        assert_eq!(edges[0].1, SymbolId::new(99).unwrap());
    }

    #[test]
    fn local_symbol_shadows_the_imported_symbol() {
        let mut symbol_index: SymbolIndex = HashMap::new();
        symbol_index.insert(
            FileId::new(1).unwrap(),
            vec![(
                SymbolId::new(10).unwrap(),
                "helper".into(),
                LangId::Python,
                Some(Visibility::Public),
            )],
        );
        symbol_index.insert(
            FileId::new(2).unwrap(),
            vec![(
                SymbolId::new(20).unwrap(),
                "helper".into(),
                LangId::Python,
                Some(Visibility::Public),
            )],
        );

        let ctx = ResolutionContext {
            symbol_index,
            import_adjacency: HashMap::from([(
                FileId::new(1).unwrap(),
                vec![FileId::new(2).unwrap()],
            )]),
            file_languages: HashMap::from([
                (FileId::new(1).unwrap(), LangId::Python),
                (FileId::new(2).unwrap(), LangId::Python),
            ]),
            file_paths: HashMap::from([
                (FileId::new(1).unwrap(), PathBuf::from("/proj/main.py")),
                (FileId::new(2).unwrap(), PathBuf::from("/proj/lib.py")),
            ]),
            import_bindings: HashMap::new(),
        };

        let cache = FlattenedScopeCache::build(&ctx, &mut Vec::new());
        let matches = cache.resolve(FileId::new(1).unwrap(), "helper").unwrap();
        assert_eq!(
            matches.len(),
            1,
            "the local definition must shadow the imported one"
        );
        assert_eq!(matches[0].0, SymbolId::new(10).unwrap());
        assert_eq!(matches[0].1, 1.0);
    }

    #[test]
    fn imported_candidates_are_ranked_by_path_not_by_id() {
        let mut symbol_index: SymbolIndex = HashMap::new();
        symbol_index.insert(FileId::new(1).unwrap(), vec![]);
        // File 2 sorts before file 3 by path but holds the higher symbol id.
        symbol_index.insert(
            FileId::new(2).unwrap(),
            vec![(
                SymbolId::new(30).unwrap(),
                "util".into(),
                LangId::Python,
                Some(Visibility::Public),
            )],
        );
        symbol_index.insert(
            FileId::new(3).unwrap(),
            vec![(
                SymbolId::new(20).unwrap(),
                "util".into(),
                LangId::Python,
                Some(Visibility::Public),
            )],
        );

        let ctx = ResolutionContext {
            symbol_index,
            import_adjacency: HashMap::from([(
                FileId::new(1).unwrap(),
                vec![FileId::new(2).unwrap(), FileId::new(3).unwrap()],
            )]),
            file_languages: HashMap::from([
                (FileId::new(1).unwrap(), LangId::Python),
                (FileId::new(2).unwrap(), LangId::Python),
                (FileId::new(3).unwrap(), LangId::Python),
            ]),
            file_paths: HashMap::from([
                (FileId::new(1).unwrap(), PathBuf::from("/proj/app.py")),
                (FileId::new(2).unwrap(), PathBuf::from("/proj/a_util.py")),
                (FileId::new(3).unwrap(), PathBuf::from("/proj/z_util.py")),
            ]),
            import_bindings: HashMap::new(),
        };

        let cache = FlattenedScopeCache::build(&ctx, &mut Vec::new());
        let matches = cache.resolve(FileId::new(1).unwrap(), "util").unwrap();
        assert_eq!(
            matches.len(),
            2,
            "an ambiguous import keeps both candidates"
        );
        assert_eq!(
            matches[0].0,
            SymbolId::new(30).unwrap(),
            "candidate order must follow the file path, not the raw symbol id"
        );
    }

    fn binding_ctx(
        bindings: Vec<(FileId, FileId, ImportBinding)>,
    ) -> (ResolutionContext, FileId, SymbolId) {
        let app = FileId::new(1).unwrap();
        let lib = FileId::new(2).unwrap();
        let foo = SymbolId::new(20).unwrap();
        let mut symbol_index: SymbolIndex = HashMap::new();
        symbol_index.insert(app, vec![]);
        symbol_index.insert(
            lib,
            vec![
                (
                    foo,
                    "foo".into(),
                    LangId::JavaScript,
                    Some(Visibility::Public),
                ),
                (
                    SymbolId::new(21).unwrap(),
                    "other".into(),
                    LangId::JavaScript,
                    Some(Visibility::Public),
                ),
            ],
        );
        let mut grouped: HashMap<FileId, Vec<(FileId, ImportBinding)>> = HashMap::new();
        for (source, target, binding) in bindings {
            grouped.entry(source).or_default().push((target, binding));
        }
        let ctx = ResolutionContext {
            symbol_index,
            import_adjacency: HashMap::from([(app, vec![lib])]),
            file_languages: HashMap::from([(app, LangId::JavaScript), (lib, LangId::JavaScript)]),
            file_paths: HashMap::from([
                (app, PathBuf::from("/proj/app.js")),
                (lib, PathBuf::from("/proj/utils.js")),
            ]),
            import_bindings: grouped,
        };
        (ctx, app, foo)
    }

    #[test]
    fn named_binding_exposes_the_local_spelling_only() {
        let (ctx, app, foo) = binding_ctx(vec![(
            FileId::new(1).unwrap(),
            FileId::new(2).unwrap(),
            ImportBinding::Named {
                original: "foo".into(),
                local: "bar".into(),
            },
        )]);
        let cache = FlattenedScopeCache::build(&ctx, &mut Vec::new());

        let bar = cache.resolve(app, "bar").unwrap();
        assert_eq!(bar.len(), 1);
        assert_eq!(bar[0].0, foo);
        assert_eq!(bar[0].1, 1.0);
        assert!(
            cache.resolve(app, "foo").is_none(),
            "the original spelling is not in scope under a rename"
        );
        assert!(
            cache.resolve(app, "other").is_none(),
            "names outside the import stay out of scope"
        );
    }

    #[test]
    fn identity_binding_exposes_the_declared_name_once() {
        let binding = ImportBinding::Named {
            original: "helper".into(),
            local: "helper".into(),
        };
        let bindings = [&binding];
        assert_eq!(
            local_spellings("helper", false, &bindings).collect::<Vec<_>>(),
            ["helper"],
            "a precise pair exposes its declared spelling"
        );
        assert!(
            local_spellings("helper", true, &bindings).next().is_none(),
            "an open pair already carries the declared name"
        );
    }

    #[test]
    fn star_binding_exposes_everything() {
        let (ctx, app, foo) = binding_ctx(vec![(
            FileId::new(1).unwrap(),
            FileId::new(2).unwrap(),
            ImportBinding::Star,
        )]);
        let cache = FlattenedScopeCache::build(&ctx, &mut Vec::new());

        assert_eq!(cache.resolve(app, "foo").unwrap()[0].0, foo);
        assert!(
            cache.resolve(app, "other").is_some(),
            "a star import opens the whole target"
        );
    }

    #[test]
    fn unfiltered_binding_keeps_file_scope() {
        let (ctx, app, foo) = binding_ctx(vec![(
            FileId::new(1).unwrap(),
            FileId::new(2).unwrap(),
            ImportBinding::Unfiltered,
        )]);
        let cache = FlattenedScopeCache::build(&ctx, &mut Vec::new());

        assert_eq!(cache.resolve(app, "foo").unwrap()[0].0, foo);
        assert!(
            cache.resolve(app, "other").is_some(),
            "plain imports keep the file-level behavior"
        );
    }

    #[test]
    fn mixed_pair_adds_the_local_spelling_without_narrowing() {
        let (ctx, app, foo) = binding_ctx(vec![
            (
                FileId::new(1).unwrap(),
                FileId::new(2).unwrap(),
                ImportBinding::Unfiltered,
            ),
            (
                FileId::new(1).unwrap(),
                FileId::new(2).unwrap(),
                ImportBinding::Named {
                    original: "foo".into(),
                    local: "bar".into(),
                },
            ),
        ]);
        let cache = FlattenedScopeCache::build(&ctx, &mut Vec::new());

        let bar = cache.resolve(app, "bar").unwrap();
        assert_eq!(bar.len(), 1);
        assert_eq!(bar[0].0, foo);
        assert!(
            cache.resolve(app, "foo").is_some(),
            "the unfiltered record keeps the own spelling"
        );
        assert!(
            cache.resolve(app, "other").is_some(),
            "the unfiltered record keeps the rest of the file"
        );
    }

    #[test]
    fn import_binding_for_classifies_extraction_shapes() {
        use crate::model::UnresolvedImport;

        fn import(symbol: Option<&str>, alias: Option<&str>, star: bool) -> UnresolvedImport {
            UnresolvedImport {
                import_specifier: "target".into(),
                alias: alias.map(str::to_owned),
                symbol: symbol.map(str::to_owned),
                star,
                range: crate::model::SourceRange {
                    byte_start: 0,
                    byte_end: 6,
                    start: crate::model::LineColumn { line: 0, column: 0 },
                    end: crate::model::LineColumn { line: 0, column: 6 },
                },
            }
        }

        assert_eq!(
            import_binding_for(LangId::Python, &import(None, None, true)),
            ImportBinding::Star
        );
        assert_eq!(
            import_binding_for(LangId::JavaScript, &import(Some("foo"), Some("bar"), false)),
            ImportBinding::Named {
                original: "foo".into(),
                local: "bar".into()
            }
        );
        assert_eq!(
            import_binding_for(LangId::Python, &import(Some("helper"), None, false)),
            ImportBinding::Named {
                original: "helper".into(),
                local: "helper".into()
            }
        );
        assert_eq!(
            import_binding_for(LangId::JavaScript, &import(Some("ns"), None, false)),
            ImportBinding::Unfiltered,
            "a bare captured name without alias keeps file scope"
        );
        assert_eq!(
            import_binding_for(LangId::Python, &import(None, None, false)),
            ImportBinding::Unfiltered
        );
        assert_eq!(
            import_binding_for(LangId::Go, &import(None, Some("alias"), false)),
            ImportBinding::Unfiltered
        );
    }

    #[test]
    fn direct_named_import_keeps_filtering_even_with_transitive_path() {
        let a = FileId::new(1).unwrap();
        let b = FileId::new(2).unwrap();
        let c = FileId::new(3).unwrap();
        let foo = SymbolId::new(10).unwrap();
        let bar = SymbolId::new(11).unwrap();

        let ctx = ResolutionContext {
            symbol_index: HashMap::from([
                (a, vec![]),
                (
                    b,
                    vec![
                        (foo, "foo".into(), LangId::Python, Some(Visibility::Public)),
                        (bar, "bar".into(), LangId::Python, Some(Visibility::Public)),
                    ],
                ),
                (c, vec![]),
            ]),
            import_adjacency: HashMap::from([(a, vec![b, c]), (c, vec![b])]),
            file_languages: HashMap::from([
                (a, LangId::Python),
                (b, LangId::Python),
                (c, LangId::Python),
            ]),
            file_paths: HashMap::from([
                (a, PathBuf::from("a.py")),
                (b, PathBuf::from("b.py")),
                (c, PathBuf::from("c.py")),
            ]),
            import_bindings: HashMap::from([(
                a,
                vec![(
                    b,
                    ImportBinding::Named {
                        original: "foo".into(),
                        local: "foo".into(),
                    },
                )],
            )]),
        };

        let mut diagnostics = Vec::new();
        let cache = FlattenedScopeCache::build(&ctx, &mut diagnostics);
        assert!(diagnostics.is_empty());
        assert_eq!(
            cache.resolve(a, "foo"),
            Some(&[(foo, CONFIDENCE_OWN_OR_DIRECT)][..])
        );
        assert!(
            cache.resolve(a, "bar").is_none(),
            "transitive path through c must not leak unimported b.bar"
        );
    }

    #[test]
    fn scc_condensation_emits_circular_diagnostics_and_resolves_cycle() {
        let a = FileId::new(1).unwrap();
        let b = FileId::new(2).unwrap();
        let fa = SymbolId::new(10).unwrap();
        let fb = SymbolId::new(20).unwrap();

        let ctx = ResolutionContext {
            symbol_index: HashMap::from([
                (
                    a,
                    vec![(fa, "alpha".into(), LangId::Python, Some(Visibility::Public))],
                ),
                (
                    b,
                    vec![(fb, "beta".into(), LangId::Python, Some(Visibility::Public))],
                ),
            ]),
            import_adjacency: HashMap::from([(a, vec![b]), (b, vec![a])]),
            file_languages: HashMap::from([(a, LangId::Python), (b, LangId::Python)]),
            file_paths: HashMap::from([(a, PathBuf::from("a.py")), (b, PathBuf::from("b.py"))]),
            import_bindings: HashMap::new(),
        };

        let mut diagnostics = Vec::new();
        let cache = FlattenedScopeCache::build(&ctx, &mut diagnostics);
        assert_eq!(diagnostics.len(), 2);
        assert!(
            diagnostics
                .iter()
                .all(|d| d.message.contains("circular import detected"))
        );
        assert_eq!(
            cache.resolve(a, "beta"),
            Some(&[(fb, CONFIDENCE_OWN_OR_DIRECT)][..])
        );
        assert_eq!(
            cache.resolve(b, "alpha"),
            Some(&[(fa, CONFIDENCE_OWN_OR_DIRECT)][..])
        );
    }

    #[test]
    fn enclosing_symbol_index_matches_linear_scan_on_nested_and_tied_spans() {
        use crate::model::{LineColumn, Symbol, SymbolKind};

        fn sym(id: u32, start: usize, end: usize) -> Symbol {
            Symbol {
                id: SymbolId::new(id).unwrap(),
                name: format!("s{id}"),
                kind: SymbolKind::Function,
                language: LangId::Rust,
                file_path: PathBuf::from("a.rs"),
                source_range: SourceRange {
                    byte_start: start,
                    byte_end: end,
                    start: LineColumn {
                        line: 0,
                        column: start,
                    },
                    end: LineColumn {
                        line: 0,
                        column: end,
                    },
                },
                name_range: None,
                visibility: Some(Visibility::Public),
                signature: None,
                docstring: None,
                is_async: false,
            }
        }

        let symbols = vec![
            sym(1, 0, 100),
            sym(2, 20, 60),
            sym(3, 20, 60),
            sym(4, 30, 45),
        ];
        let index = EnclosingSymbolIndex::from_symbols(&symbols);

        for (start, end, expected) in [
            (32, 40, Some(4)),
            (22, 28, Some(2)),
            (5, 10, Some(1)),
            (105, 110, None),
            (15, 70, Some(1)),
        ] {
            let q = SourceRange {
                byte_start: start,
                byte_end: end,
                start: LineColumn {
                    line: 0,
                    column: start,
                },
                end: LineColumn {
                    line: 0,
                    column: end,
                },
            };
            assert_eq!(
                index.find(&q),
                expected.map(|id| SymbolId::new(id).unwrap())
            );
        }
    }
}
