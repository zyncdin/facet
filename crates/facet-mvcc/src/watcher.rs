use facet_core::FacetError;
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use crate::MvccCoordinator;

/// Live OS filesystem watcher handle (`notify` crate). Dropping this handle cleanly stops
/// background watching and releases the OS directory handle.
pub struct WorkspaceWatcherHandle {
    _watcher: RecommendedWatcher,
}

/// Spawns a recursive OS filesystem watcher on `repo_root` with a 40ms debounce window.
/// Whenever a human or external tool saves an indexed file, calls
/// [`MvccCoordinator::ingest_external_file_changes`] to incrementally re-parse ONLY the
/// modified file(s), advance `lsn`, flag impacted active agent `SIREAD` locks, and push
/// live `ExternalHumanEdit` + `BoundaryInvalidated` events to the HUD & MCP streams.
pub fn spawn_workspace_watcher(
    repo_root: PathBuf,
    coord: Arc<Mutex<MvccCoordinator>>,
) -> Result<WorkspaceWatcherHandle, FacetError> {
    let canonical_root = std::fs::canonicalize(&repo_root).unwrap_or_else(|_| repo_root.clone());
    let (tx, rx) = mpsc::channel::<Vec<PathBuf>>();

    let mut watcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
        if let Ok(event) = res {
            if !event.paths.is_empty() {
                let _ = tx.send(event.paths);
            }
        }
    })
    .map_err(|e| FacetError::Internal(format!("failed to create OS file watcher: {e}")))?;

    watcher
        .watch(&canonical_root, RecursiveMode::Recursive)
        .map_err(|e| FacetError::Internal(format!("failed to watch repo root: {e}")))?;

    std::thread::Builder::new()
        .name("facet-fs-watcher".to_owned())
        .spawn(move || {
            let debounce = Duration::from_millis(40);
            let mut pending: BTreeSet<String> = BTreeSet::new();
            let mut deadline: Option<Instant> = None;

            loop {
                let wait = deadline.map_or(Duration::from_millis(250), |d| {
                    d.saturating_duration_since(Instant::now())
                });
                match rx.recv_timeout(wait) {
                    Ok(paths) => {
                        for abs in paths {
                            let rel_opt = abs
                                .strip_prefix(&canonical_root)
                                .or_else(|_| abs.strip_prefix(&repo_root))
                                .ok();
                            if let Some(rel) = rel_opt {
                                let rel_str = rel.to_string_lossy().replace('\\', "/");
                                if !should_ignore_watch_path(&rel_str) {
                                    pending.insert(rel_str);
                                }
                            }
                        }
                        if !pending.is_empty() && deadline.is_none() {
                            deadline = Some(Instant::now() + debounce);
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if let Some(d) = deadline {
                            if Instant::now() >= d && !pending.is_empty() {
                                let batch: Vec<String> = pending.iter().cloned().collect();
                                pending.clear();
                                deadline = None;
                                if let Ok(mut guard) = coord.lock() {
                                    let _ = guard.ingest_external_file_changes(&batch);
                                }
                            }
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        })
        .map_err(|e| FacetError::Internal(format!("failed to spawn watcher thread: {e}")))?;

    Ok(WorkspaceWatcherHandle { _watcher: watcher })
}

fn should_ignore_watch_path(rel: &str) -> bool {
    rel.is_empty()
        || rel.starts_with(".git/")
        || rel == ".git"
        || rel.starts_with(".facet/")
        || rel == ".facet"
        || rel.contains("/node_modules/")
        || rel.starts_with("node_modules/")
        || rel.contains("/target/")
        || rel.starts_with("target/")
        || rel.contains("/.next/")
}
