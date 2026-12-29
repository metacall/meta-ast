//! OS filesystem event watcher loop.
//!
//! Listens for file-system events using `notify-debouncer-mini`, triggers
//! incremental re-analysis, and invokes the change callback.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use notify_debouncer_mini::DebouncedEventBatch;

use crate::input;
use crate::model::{Diagnostic, LangId};
use crate::pipeline::GraphAnalysis;
use crate::watch::config::WatchConfig;
use crate::workspace::{ChangeSet, Workspace, WorkspaceOptions};

/// How long the loop waits for events before it checks the stop flag again.
const IDLE_POLL: Duration = Duration::from_millis(100);

/// Start a debounced file-system watcher on `root` and re-analyse on changes.
///
/// The `on_change` closure is called after initial analysis and after
/// every subsequent incremental re-analysis.
///
/// This function blocks until the watcher channel disconnects, or until a
/// failed tick is the only outcome left. Interrupts terminate the process.
/// Use [`run_watch_until`] to stop the loop from another thread.
pub fn run_watch(
    root: PathBuf,
    config: WatchConfig,
    on_change: impl FnMut(&GraphAnalysis, &ChangeSet, &[Diagnostic]) -> Result<(), crate::Error>,
) -> Result<(), crate::Error> {
    let stop = AtomicBool::new(false);
    run_watch_until(root, config, &stop, on_change)
}

/// Like [`run_watch`], but the loop also stops when `stop` is set.
///
/// A tick that fails its callback or re-analysis is counted and reported once
/// the loop ends, so a long watch run cannot hide a broken output path or policy failure.
pub fn run_watch_until(
    root: PathBuf,
    config: WatchConfig,
    stop: &AtomicBool,
    mut on_change: impl FnMut(&GraphAnalysis, &ChangeSet, &[Diagnostic]) -> Result<(), crate::Error>,
) -> Result<(), crate::Error> {
    use notify_debouncer_mini::{DebounceEventResult, new_debouncer};

    let mut workspace = Workspace::new(
        &root,
        WorkspaceOptions {
            languages: config.languages.clone(),
            cache_dir: None,
            keep_text: false,
        },
    );

    let languages = config.languages.as_deref();
    let debounce = config.debounce();
    let mut failures = 0usize;
    let mut watch_failures = 0usize;

    tracing::info!(root = %root.display(), "Running initial analysis");
    let snap = workspace.update(&[])?;

    if let Err(e) = on_change(&snap.analysis, &snap.change_set, &snap.diagnostics) {
        failures += 1;
        if !matches!(e, crate::Error::Diagnostics { .. }) {
            tracing::error!("Emit error: {e}");
        }
    }

    // Shared tick; a rescan can arrive without any paths.
    let mut tick = || match workspace.update(&[]) {
        Ok(snap) => {
            if let Err(e) = on_change(&snap.analysis, &snap.change_set, &snap.diagnostics) {
                failures += 1;
                if !matches!(e, crate::Error::Diagnostics { .. }) {
                    tracing::error!("Emit error: {e}");
                }
            }
        }
        Err(e) => {
            failures += 1;
            tracing::error!("Re-analysis error: {e}");
        }
    };

    let (tx, rx) = std::sync::mpsc::channel::<DebounceEventResult>();
    let mut debouncer = new_debouncer(debounce, move |res| {
        let _ = tx.send(res);
    })?;

    debouncer.watcher().watch(
        &root,
        notify_debouncer_mini::notify::RecursiveMode::Recursive,
    )?;

    tracing::info!(
        root = %root.display(),
        debounce_ms = debounce.as_millis(),
        "Watching for file changes",
    );

    while !stop.load(Ordering::Relaxed) {
        let res = match rx.recv_timeout(IDLE_POLL) {
            Ok(res) => res,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        };

        match res {
            Ok(batch) => {
                if !batch_requires_tick(&batch, languages) {
                    continue;
                }
                match &batch {
                    DebouncedEventBatch::Events(events) => {
                        tracing::debug!(count = events.len(), "Debounced change detected");
                    }
                    DebouncedEventBatch::Rescan => {
                        tracing::debug!("Filesystem rescan requested");
                    }
                    _ => {}
                }
                tick();
            }
            Err(e) => {
                watch_failures += 1;
                tracing::error!("Watch error: {e}");
            }
        }
    }

    failures += watch_failures;
    if failures > 0 {
        return Err(crate::Error::Watch(format!(
            "watch stopped after {failures} failed tick(s)"
        )));
    }

    Ok(())
}

/// Whether a batch warrants a pass; rescans always do.
fn batch_requires_tick(batch: &DebouncedEventBatch, languages: Option<&[LangId]>) -> bool {
    match batch {
        DebouncedEventBatch::Events(events) => {
            has_relevant_path(events.iter().map(|event| event.path.as_path()), languages)
        }
        DebouncedEventBatch::Rescan => true,
        _ => false,
    }
}

/// Whether any path names an ignore-rule file or a source file of a wanted language.
fn has_relevant_path<'a>(
    paths: impl Iterator<Item = &'a Path>,
    languages: Option<&[LangId]>,
) -> bool {
    paths.into_iter().any(|path| {
        // Ignore-rule changes alter discovery even when they are not source files.
        matches!(
            path.file_name().and_then(|name| name.to_str()),
            Some(".ignore" | ".gitignore")
        ) || path.ends_with(".git/info/exclude")
            || input::detect_language(path)
                .is_some_and(|lang| languages.is_none_or(|langs| langs.contains(&lang)))
    })
}

#[cfg(test)]
mod tests {
    use notify_debouncer_mini::{DebouncedEvent, DebouncedEventKind};

    use super::*;

    fn event_batch(paths: &[&Path]) -> DebouncedEventBatch {
        DebouncedEventBatch::Events(
            paths
                .iter()
                .map(|path| DebouncedEvent::new(path.to_path_buf(), DebouncedEventKind::Any))
                .collect(),
        )
    }

    #[test]
    fn rescan_always_requires_a_tick() {
        let batch = DebouncedEventBatch::Rescan;
        assert!(batch_requires_tick(&batch, None));
        assert!(batch_requires_tick(&batch, Some(&[LangId::Rust])));
    }

    #[test]
    fn event_batches_use_the_path_filter() {
        let source = event_batch(&[Path::new("/tmp/project/main.py")]);
        assert!(batch_requires_tick(&source, None));
        assert!(batch_requires_tick(&source, Some(&[LangId::Python])));
        assert!(!batch_requires_tick(&source, Some(&[LangId::Rust])));

        let empty = event_batch(&[Path::new("/tmp/project")]);
        assert!(!batch_requires_tick(&empty, None));
    }

    #[test]
    fn ignore_rule_changes_require_a_tick_regardless_of_language_filter() {
        for path in [
            "/tmp/project/.ignore",
            "/tmp/project/sub/.gitignore",
            "/tmp/project/.git/info/exclude",
        ] {
            let batch = event_batch(&[Path::new(path)]);
            assert!(batch_requires_tick(&batch, None), "{path}");
            assert!(
                batch_requires_tick(&batch, Some(&[LangId::Python])),
                "{path}"
            );
        }

        for path in [
            "/tmp/project/exclude",
            "/tmp/project/notes.txt",
            "/tmp/project/main.rs",
        ] {
            let batch = event_batch(&[Path::new(path)]);
            assert!(
                !batch_requires_tick(&batch, Some(&[LangId::Python])),
                "{path}"
            );
        }
    }

    #[test]
    fn ignore_rule_ticks_remove_and_restore_discovered_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let source = root.join("helper.py");
        let ignore_file = root.join(".ignore");
        std::fs::write(&source, "def helper(): pass\n").unwrap();
        let languages = vec![LangId::Python];
        let mut workspace = Workspace::new(
            root,
            WorkspaceOptions {
                languages: Some(languages.clone()),
                cache_dir: None,
                keep_text: false,
            },
        );

        let initial = workspace.update(&[]).unwrap();
        assert_eq!(initial.analysis.graph.file_count(), 1);
        std::fs::write(&ignore_file, "helper.py\n").unwrap();
        let batch = event_batch(&[&ignore_file]);
        assert!(batch_requires_tick(&batch, Some(&languages)));
        let ignored = workspace.update(&[]).unwrap();
        assert_eq!(ignored.analysis.graph.file_count(), 0);

        // Unlink events have the same path, even though it no longer exists.
        std::fs::remove_file(&ignore_file).unwrap();
        let batch = event_batch(&[&ignore_file]);
        assert!(batch_requires_tick(&batch, Some(&languages)));
        let restored = workspace.update(&[]).unwrap();
        assert_eq!(restored.analysis.graph.file_count(), 1);
    }

    #[test]
    fn directory_events_are_not_relevant() {
        let paths = [Path::new("/tmp/project"), Path::new("/tmp/project/sub")];
        assert!(!has_relevant_path(paths.iter().copied(), None));
    }

    #[test]
    fn source_events_are_relevant() {
        let paths = [Path::new("/tmp/project"), Path::new("/tmp/project/main.py")];
        assert!(has_relevant_path(paths.iter().copied(), None));
    }

    #[test]
    fn language_filter_applies_to_events() {
        let paths = [Path::new("/tmp/project/main.py")];
        assert!(!has_relevant_path(
            paths.iter().copied(),
            Some(&[LangId::Rust])
        ));
        assert!(has_relevant_path(
            paths.iter().copied(),
            Some(&[LangId::Python])
        ));
    }
}
