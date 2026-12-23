//! Integration tests for the incremental re-analysis engine and
//! debounced watch mode.

use std::io::Write;
use std::path::Path;

/// Creates a unique temporary directory that is cleaned up on drop.
struct TmpDir {
    path: std::path::PathBuf,
    _guard: tempfile::TempDir,
}

impl TmpDir {
    fn new() -> Self {
        let guard = tempfile::TempDir::new().unwrap();
        let path = guard.path().to_path_buf();
        Self {
            path,
            _guard: guard,
        }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

fn write_file(root: &Path, name: &str, content: &str) -> std::path::PathBuf {
    let path = root.join(name);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut f = std::fs::File::create(&path).unwrap();
    f.write_all(content.as_bytes()).unwrap();
    path
}

/// Real notify debouncer: initial tick, then one added file.
#[test]
fn debounced_watcher_smoke() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let tmp = TmpDir::new();
    let root = tmp.path();
    write_file(root, "a.py", "def start(): pass\n");

    let config = meta_ast::watch::WatchConfig {
        debounce: std::time::Duration::from_millis(300),
        languages: None,
    };

    let (tx, rx) = std::sync::mpsc::channel();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let stop = Arc::new(AtomicBool::new(false));
    let watch_root = root.to_path_buf();
    let watch_stop = Arc::clone(&stop);
    let handle = std::thread::spawn(move || {
        let result = meta_ast::watch::watcher::run_watch_until(
            watch_root,
            config,
            &watch_stop,
            move |analysis, _, _| {
                let _ = tx.send(analysis.graph.node_count());
                Ok(())
            },
        );
        let _ = done_tx.send(result.is_ok());
    });

    let first = rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
    assert!(first > 0);

    std::thread::sleep(std::time::Duration::from_millis(500));
    write_file(root, "b.py", "def added(): pass\n");

    let second = rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
    assert!(second > first, "graph should grow after adding a file");

    stop.store(true, Ordering::Relaxed);
    assert!(
        done_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap_or(false)
    );
    handle.join().unwrap();
}

/// Watch configuration for the policy tests: fast debounce, no language filter.
#[cfg(feature = "cli")]
fn policy_config() -> meta_ast::watch::WatchConfig {
    meta_ast::watch::WatchConfig {
        debounce: std::time::Duration::from_millis(50),
        languages: None,
    }
}

/// Run the watcher over a project with one unparsable file and return the
/// result of the loop once it stops.
#[cfg(feature = "cli")]
fn run_policy_watch(
    root: &Path,
    fail_on: meta_ast::interface::report::FailOn,
) -> Result<(), meta_ast::Error> {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let stop = Arc::new(AtomicBool::new(false));
    let (seen_tx, seen_rx) = std::sync::mpsc::channel();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let root_clone = root.to_path_buf();
    let stop_clone = Arc::clone(&stop);

    let handle = std::thread::spawn(move || {
        let result = meta_ast::watch::watcher::run_watch_until(
            root_clone,
            policy_config(),
            &stop_clone,
            move |_analysis, _change_set, diagnostics| {
                let _ = seen_tx.send(());
                meta_ast::interface::report::report_diagnostics_with(
                    diagnostics,
                    fail_on,
                    meta_ast::interface::report::DiagnosticFormat::Text,
                )
            },
        );
        let _ = done_tx.send(());
        result
    });

    seen_rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("the initial analysis reaches the callback");
    stop.store(true, Ordering::Relaxed);
    done_rx
        .recv_timeout(std::time::Duration::from_secs(15))
        .expect("the watch loop must stop once the flag is set");

    handle.join().unwrap()
}

#[cfg(feature = "cli")]
#[test]
fn a_tripped_policy_fails_the_watch_run_when_it_stops() {
    let tmp = TmpDir::new();
    let root = tmp.path();
    write_file(root, "broken.py", "def oops(:\n");

    let result = run_policy_watch(root, meta_ast::interface::report::FailOn::Warning);

    assert!(
        result.is_err(),
        "the warning policy must fail a watch run that reported a warning"
    );
}

#[cfg(feature = "cli")]
#[test]
fn a_warning_keeps_a_default_watch_run_alive() {
    let tmp = TmpDir::new();
    let root = tmp.path();
    write_file(root, "broken.py", "def oops(:\n");

    let result = run_policy_watch(root, meta_ast::interface::report::FailOn::Error);

    assert!(
        result.is_ok(),
        "a parse warning must not fail the default policy: {result:?}"
    );
}

/// The stop flag must end the loop promptly, even while a burst of changes is
/// still being debounced, and it must leave a tree that still analyzes to a
/// deterministic graph.
#[test]
fn the_stop_flag_ends_the_loop_during_a_change_burst() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let tmp = TmpDir::new();
    let root = tmp.path();
    write_file(root, "a.py", "def alpha(): pass\n");

    let config = meta_ast::watch::WatchConfig {
        debounce: std::time::Duration::from_millis(50),
        languages: None,
    };

    let stop = Arc::new(AtomicBool::new(false));
    let (tx, rx) = std::sync::mpsc::channel();
    let (done_tx, done_rx) = std::sync::mpsc::channel();

    let root_clone = root.to_path_buf();
    let stop_clone = Arc::clone(&stop);
    let handle = std::thread::spawn(move || {
        let result = meta_ast::watch::watcher::run_watch_until(
            root_clone,
            config,
            &stop_clone,
            move |analysis, _change_set, _| {
                let _ = tx.send(analysis.graph.file_count());
                Ok(())
            },
        );
        let _ = done_tx.send(result.is_ok());
    });

    let files = rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("the initial analysis reaches the callback");
    assert_eq!(files, 1);

    for index in 0..24 {
        write_file(root, &format!("burst_{index}.py"), "def burst(): pass\n");
    }
    std::fs::remove_file(root.join("burst_0.py")).unwrap();

    let stop_requested = std::time::Instant::now();
    stop.store(true, Ordering::Relaxed);
    let stopped = done_rx.recv_timeout(std::time::Duration::from_secs(15));
    assert!(
        matches!(stopped, Ok(true)),
        "the watch loop must end cleanly once the stop flag is set"
    );
    let stop_latency = stop_requested.elapsed();
    assert!(
        stop_latency < std::time::Duration::from_secs(10),
        "the watch loop took {stop_latency:?} to stop"
    );
    handle.join().unwrap();

    let mut ws = meta_ast::Workspace::new(root, meta_ast::WorkspaceOptions::default());
    let snap = ws.update(&[]).unwrap();
    assert_eq!(
        snap.change_set.files_added,
        snap.analysis.graph.file_count(),
        "every remaining file must join the graph"
    );

    let mut cold = meta_ast::Workspace::new(root, meta_ast::WorkspaceOptions::default());
    let repeated = cold.update(&[]).unwrap();
    assert_eq!(
        snap.analysis.graph.file_count(),
        repeated.analysis.graph.file_count()
    );
    assert_eq!(
        snap.analysis.graph.edge_count(),
        repeated.analysis.graph.edge_count()
    );
    assert_eq!(
        snap.analysis.graph.symbol_count(),
        repeated.analysis.graph.symbol_count()
    );
}
