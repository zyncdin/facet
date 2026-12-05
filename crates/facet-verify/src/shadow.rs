//! The copy of the repository a compiler runs against: HEAD, optionally with one transaction's
//! staged edits on top.
//!
//! It lives outside the repository (see [`shadow_home`]), so tools that scan the repository
//! never meet a second copy of its sources, and it is updated in place, touching only the
//! files whose content differs, so a compiler's incremental state stays valid from one check
//! to the next. Build output goes to a directory next to it, never to the project's own.

use crate::context::TxVerifyContext;
use facet_core::PhysicalChangeKind;
use facet_graph::{user_cache_dir, PolyglotGraph};
use facet_policy::PolicyEngine;
use std::collections::HashSet;
use std::fs::File;
use std::path::{Path, PathBuf};

/// Exclusive use of the shadow workspace. Other checks, in this process or another, wait until
/// it is dropped.
pub(crate) struct ShadowWorkspace {
    /// Directory holding the mirrored files.
    pub root: PathBuf,
    /// Where compilers run here put their build output.
    pub target_dir: PathBuf,
    _lock: File,
}

/// The directory that holds everything a compiler check of `repo_root` keeps between runs:
/// `verify.shadow_dir` when it is set, else a per-repository directory in the user's cache.
pub(crate) fn shadow_home(repo_root: &Path, policy: &PolicyEngine) -> PathBuf {
    match policy.config().verify.shadow_dir.as_deref() {
        Some(dir) if !dir.trim().is_empty() => repo_root.join(dir.trim()),
        _ => user_cache_dir(repo_root).join("shadow-check"),
    }
}

/// The files the index holds, as `(path, text)` pairs: HEAD, or with `with_staged` HEAD as the
/// transaction leaves it. Staged text replaces the original, files the transaction creates are
/// added, and files it deletes are left out.
pub(crate) fn indexed_files(
    ctx: &TxVerifyContext,
    with_staged: bool,
) -> impl Iterator<Item = (&str, &str)> {
    let head = &ctx.head_graph.files;
    let staged = ctx.tx.staged_output.as_ref().filter(|_| with_staged);
    let kept = head.iter().filter_map(move |(rel, content)| {
        match staged.and_then(|s| s.file_changes.get(rel)) {
            Some(fc) if fc.change_kind == PhysicalChangeKind::Deleted => None,
            Some(fc) => Some((rel.as_str(), fc.after_content.as_str())),
            None => Some((rel.as_str(), &**content)),
        }
    });
    let created = staged
        .into_iter()
        .flat_map(|s| &s.file_changes)
        .filter(move |(rel, fc)| {
            fc.change_kind != PhysicalChangeKind::Deleted && !head.contains_key(*rel)
        })
        .map(|(rel, fc)| (rel.as_str(), fc.after_content.as_str()));
    kept.chain(created)
}

impl ShadowWorkspace {
    /// Opens the shadow workspace of `repo_root`, waiting for any check that is using it.
    pub(crate) fn open(repo_root: &Path, policy: &PolicyEngine) -> Result<Self, String> {
        let base = shadow_home(repo_root, policy);
        let root = base.join("workspace");
        std::fs::create_dir_all(&root)
            .map_err(|e| format!("could not create {}: {e}", root.display()))?;
        let lock_path = base.join("lock");
        let lock = File::create(&lock_path)
            .map_err(|e| format!("could not create {}: {e}", lock_path.display()))?;
        lock.lock()
            .map_err(|e| format!("could not lock {}: {e}", lock_path.display()))?;
        Ok(Self {
            root,
            target_dir: base.join("target"),
            _lock: lock,
        })
    }

    /// Makes the workspace hold exactly the repository at HEAD, with the transaction's staged
    /// edits applied when `with_staged` is set.
    pub(crate) fn mirror(
        &self,
        repo_root: &Path,
        ctx: &TxVerifyContext,
        with_staged: bool,
    ) -> Result<(), String> {
        let staged = ctx.tx.staged_output.as_ref().filter(|_| with_staged);
        let change = |rel: &str| staged.and_then(|s| s.file_changes.get(rel));
        let mut wanted: HashSet<String> = HashSet::new();

        for (rel, text) in indexed_files(ctx, with_staged) {
            write_if_changed(&self.root.join(rel), text.as_bytes())?;
            wanted.insert(rel.to_owned());
        }

        // Files the index does not read (documents a crate embeds, assets) are needed to build.
        // A shadow directory configured inside the repository must not be copied into itself.
        let home = shadow_home(repo_root, &ctx.policy);
        for file in PolyglotGraph::discover_all_files(repo_root, &ctx.policy) {
            if wanted.contains(&file.rel_path)
                || change(&file.rel_path).is_some()
                || file.abs_path.starts_with(&home)
            {
                continue;
            }
            copy_if_newer(&file.abs_path, &self.root.join(&file.rel_path), file.len)?;
            wanted.insert(file.rel_path);
        }

        // Cargo reads these next to a manifest even where the repository does not track them:
        // the lock file pins dependency versions, the configuration sets linkers and flags.
        let package_dirs: HashSet<&str> = wanted
            .iter()
            .filter_map(|rel| rel.strip_suffix("Cargo.toml"))
            .chain([""])
            .collect();
        let untracked: Vec<String> = package_dirs
            .iter()
            .flat_map(|dir| {
                ["Cargo.lock", ".cargo/config.toml", ".cargo/config"]
                    .map(|name| format!("{dir}{name}"))
            })
            .filter(|rel| !wanted.contains(rel) && change(rel).is_none())
            .collect();
        for rel in untracked {
            let source = repo_root.join(&rel);
            if let Ok(meta) = std::fs::metadata(&source) {
                copy_if_newer(&source, &self.root.join(&rel), meta.len())?;
                wanted.insert(rel);
            }
        }

        remove_unwanted(&self.root, "", &wanted);
        Ok(())
    }
}

/// Writes `bytes` to `path` unless the file already holds them, so its modification time
/// changes only when its content does.
pub(crate) fn write_if_changed(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let unchanged = std::fs::metadata(path).is_ok_and(|meta| meta.len() == bytes.len() as u64)
        && std::fs::read(path).is_ok_and(|existing| existing == bytes);
    if unchanged {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("could not create {}: {e}", parent.display()))?;
    }
    std::fs::write(path, bytes).map_err(|e| format!("could not write {}: {e}", path.display()))
}

/// Copies `source` over `dest` unless `dest` is already a copy at least as new.
fn copy_if_newer(source: &Path, dest: &Path, source_len: u64) -> Result<(), String> {
    let modified = |path: &Path| {
        std::fs::metadata(path)
            .and_then(|meta| meta.modified())
            .ok()
    };
    let up_to_date = std::fs::metadata(dest).is_ok_and(|meta| meta.len() == source_len)
        && matches!((modified(source), modified(dest)), (Some(src), Some(dst)) if src <= dst);
    if up_to_date {
        return Ok(());
    }
    // Rewritten rather than copied so the copy's modification time is the time it changed.
    let Ok(bytes) = std::fs::read(source) else {
        // The file vanished or cannot be read; a compiler that needs it will say so.
        return Ok(());
    };
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("could not create {}: {e}", parent.display()))?;
    }
    std::fs::write(dest, bytes).map_err(|e| format!("could not write {}: {e}", dest.display()))
}

/// Deletes every file under `dir` whose workspace-relative path is not in `wanted`, then the
/// directories that left empty. Returns whether `dir` still holds anything.
fn remove_unwanted(dir: &Path, rel_dir: &str, wanted: &HashSet<String>) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return true;
    };
    let mut keeps_something = false;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let rel = if rel_dir.is_empty() {
            name
        } else {
            format!("{rel_dir}/{name}")
        };
        let path = entry.path();
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            if remove_unwanted(&path, &rel, wanted) {
                keeps_something = true;
            } else {
                let _ = std::fs::remove_dir(&path);
            }
        } else if wanted.contains(&rel) || std::fs::remove_file(&path).is_err() {
            // Wanted, or it could not be removed and so is still there.
            keeps_something = true;
        }
    }
    keeps_something
}

#[cfg(test)]
mod tests {
    use super::{remove_unwanted, write_if_changed};
    use std::collections::HashSet;

    #[test]
    fn a_file_that_already_holds_the_content_keeps_its_modification_time() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("src/lib.rs");
        write_if_changed(&path, b"fn a() {}\n").expect("first write");
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .and_then(|file| file.set_modified(old))
            .expect("set mtime");

        write_if_changed(&path, b"fn a() {}\n").expect("same content");
        let untouched = std::fs::metadata(&path)
            .and_then(|m| m.modified())
            .expect("mtime");
        assert_eq!(untouched, old);

        write_if_changed(&path, b"fn b() {}\n").expect("new content");
        let rewritten = std::fs::metadata(&path)
            .and_then(|m| m.modified())
            .expect("mtime");
        assert!(rewritten > old);
    }

    #[test]
    fn files_that_are_no_longer_wanted_are_removed_with_their_empty_directories() {
        let dir = tempfile::tempdir().expect("tempdir");
        for rel in ["src/lib.rs", "src/bin/stale.rs", "old/gone.rs"] {
            write_if_changed(&dir.path().join(rel), b"//\n").expect("write");
        }
        let wanted: HashSet<String> = HashSet::from(["src/lib.rs".to_owned()]);

        remove_unwanted(dir.path(), "", &wanted);

        assert!(dir.path().join("src/lib.rs").is_file());
        assert!(!dir.path().join("src/bin").exists());
        assert!(!dir.path().join("old").exists());
    }
}
