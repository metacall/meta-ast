//! Command implementations for the CLI.
//!
//! The entry point parses arguments and dispatches here. Each command owns its
//! configuration, its pipeline call, its diagnostic policy and its emission,
//! so the entry point never grows a second responsibility.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

#[cfg(feature = "metacall-deploy")]
use crate::interface::args::DeployArgs;
use crate::interface::args::{GraphArgs, InspectArgs};
use crate::interface::report::report_diagnostics_with;
use crate::model::SnapshotId;
use crate::output::emitter::{EmitConfig, emit_graph, emit_inspect};

/// Extract symbols and print or write the inspection document.
pub fn inspect(args: InspectArgs) -> Result<ExitCode, crate::Error> {
    let languages = args.language.map(|language| [language]);
    let (files, mut discovery_diagnostics) = crate::input::discover_files_with_diagnostics(
        &args.path,
        languages.as_ref().map(|a| a.as_slice()),
    )?;

    let result = crate::extractor::extract_with_options(
        &files,
        &crate::extractor::ExtractOptions {
            skip_imports_and_refs: true,
            keep_text: false,
        },
    );

    let mut diagnostics = Vec::new();
    diagnostics.append(&mut discovery_diagnostics);
    let mut symbols = Vec::new();
    for file in result.files {
        diagnostics.extend(file.diagnostics.iter().cloned());
        symbols.extend(file.symbols);
    }

    report_diagnostics_with(&diagnostics, args.fail_on, args.diagnostics)?;

    let config = EmitConfig::from(&args);
    emit_inspect(&mut symbols, &config)?;

    Ok(ExitCode::SUCCESS)
}

/// Build the dependency graph, report its diagnostics and emit it.
pub fn graph(args: GraphArgs) -> Result<ExitCode, crate::Error> {
    #[cfg(feature = "watch")]
    if args.watch {
        return watch(&args);
    }

    let snapshot_id = SnapshotId::from(std::num::NonZeroU32::MIN);
    let languages = args.language.map(|language| [language]);
    let (analysis, diagnostics) = crate::pipeline::analyze_graph(
        &args.path,
        snapshot_id,
        languages.as_ref().map(|a| a.as_slice()),
    )?;

    report_diagnostics_with(&diagnostics, args.fail_on, args.diagnostics)?;

    let mut config = EmitConfig::from(&args);
    if config.html && config.output.is_none() {
        config.output = Some(default_dashboard_path(&args.path));
    }
    emit_graph(&analysis, &config)?;

    Ok(ExitCode::SUCCESS)
}

/// Scan for cross-language call sites and write the deployment manifests.
#[cfg(feature = "metacall-deploy")]
pub fn deploy(args: DeployArgs) -> Result<ExitCode, crate::Error> {
    let config = crate::deploy::DeployConfig {
        root: args.path,
        out: args.out,
        format: args.format,
        check: args.check,
        max_pod_size: args.max_pod_size,
    };

    let diagnostics = crate::deploy::run_deploy(config)?;
    report_diagnostics_with(&diagnostics, args.fail_on, args.diagnostics)?;

    Ok(ExitCode::SUCCESS)
}

/// Default dashboard path: the input name with a `.metast` suffix.
fn default_dashboard_path(path: &Path) -> PathBuf {
    let name = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().to_string())
        .unwrap_or_else(|| "project".to_string());
    PathBuf::from(format!("{name}.metast"))
}

/// Watch the project and emit a fresh document on every rebuild.
#[cfg(feature = "watch")]
fn watch(args: &GraphArgs) -> Result<ExitCode, crate::Error> {
    let config = crate::watch::WatchConfig {
        debounce: std::time::Duration::from_millis(args.watch_debounce),
        languages: args.language.map(|language| vec![language]),
    };

    let emit = EmitConfig::from(args);
    let fail_on = args.fail_on;
    let diag_format = args.diagnostics;
    crate::watch::run_watch(
        args.path.clone(),
        config,
        move |analysis, change_set, diagnostics| {
            // report per tick before emitting; watch keeps running until stopped
            let policy = report_diagnostics_with(diagnostics, fail_on, diag_format);
            emit_graph(analysis, &emit)?;
            log_rebuild(analysis, change_set);
            policy
        },
    )?;

    Ok(ExitCode::SUCCESS)
}

/// Report one watch rebuild at info level.
#[cfg(feature = "watch")]
fn log_rebuild(
    analysis: &crate::pipeline::GraphAnalysis,
    change_set: &crate::reanalyze::ChangeSet,
) {
    let cyclic = analysis
        .scc
        .components
        .iter()
        .filter(|component| component.is_cyclic)
        .count();
    tracing::info!(
        snapshot = analysis.snapshot_id.to_raw(),
        files = analysis.graph.file_count(),
        symbols = analysis.graph.symbol_count(),
        edges = analysis.graph.edge_count(),
        sccs = analysis.scc.components.len(),
        cyclic = cyclic,
        added = change_set.files_added,
        removed = change_set.files_removed,
        modified = change_set.files_modified,
        unchanged = change_set.files_unchanged,
        "Re-analyzed",
    );
}
