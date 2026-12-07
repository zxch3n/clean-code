use std::{
    collections::{HashMap, HashSet},
    ffi::OsStr,
    fs, io,
    path::{Path, PathBuf},
    sync::mpsc,
    thread,
};

use anyhow::anyhow;
use rayon::prelude::*;

use crate::{
    activity::{available_disk_bytes, macos_local_snapshots_count},
    git::filter_cleanable_artifacts,
    report::RepoReport,
    sources::SourceKind,
};

/// Directories at or above this size are sharded across worker threads by
/// fanning out their top-level (and, when sparse, second-level) subdirectories.
const SHARD_THRESHOLD_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct DeleteTarget {
    pub source: SourceKind,
    pub repo_root: PathBuf,
    pub path: PathBuf,
    pub planned_bytes: u64,
    pub require_owner_uid: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct DeleteProgress {
    pub processed: usize,
    pub total: usize,
    pub deleted_paths: usize,
    pub deleted_bytes: u64,
    pub skipped_paths: usize,
    pub error_count: usize,
}

#[derive(Debug, Default)]
pub struct DeleteSummary {
    pub planned_paths: usize,
    pub planned_bytes: u64,
    pub deleted_paths: usize,
    pub deleted_bytes: u64,
    pub skipped_paths: usize,
    pub disk_free_delta_bytes: Option<i64>,
    pub macos_local_snapshots: Option<usize>,
    pub deleted_node_modules_bytes: u64,
    pub errors: Vec<(PathBuf, anyhow::Error)>,
}

pub fn plan_delete_targets<'a, I>(reports: I) -> Vec<DeleteTarget>
where
    I: IntoIterator<Item = (&'a RepoReport, bool)>,
{
    let mut targets = Vec::new();
    for (report, is_selected) in reports {
        if !is_selected {
            continue;
        }

        for artifact in &report.artifacts {
            targets.push(DeleteTarget {
                source: report.source,
                repo_root: report.repo_root.clone(),
                path: artifact.path.clone(),
                planned_bytes: artifact.stats.size_bytes,
                require_owner_uid: report.require_owner_uid,
            });
        }
    }
    targets.sort_by(|a, b| a.path.cmp(&b.path));
    targets.dedup_by(|a, b| a.path == b.path);
    targets
}

/// Choose a bounded concurrency level for filesystem deletions.
///
/// On macOS APFS, high thread counts (>8) contend on the container metadata
/// lock and regress throughput; 6-8 workers hit the sweet spot.
fn delete_worker_count() -> usize {
    let cpus = thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    #[cfg(target_os = "macos")]
    let cap = 8usize;
    #[cfg(not(target_os = "macos"))]
    let cap = 12usize;
    cpus.clamp(2, cap)
}

enum TargetOutcome {
    Deleted { bytes: u64, is_node_modules: bool },
    Skipped,
    SkippedWithError(PathBuf, anyhow::Error),
    DeleteError(PathBuf, anyhow::Error),
    DryRun,
    Canceled,
}

pub fn execute_delete_with_progress<C, F>(
    targets: &[DeleteTarget],
    dry_run: bool,
    should_cancel: C,
    mut on_progress: F,
) -> DeleteSummary
where
    C: Fn() -> bool + Sync,
    F: FnMut(DeleteProgress),
{
    let planned_bytes = targets.iter().map(|t| t.planned_bytes).sum::<u64>();
    let total = targets.len();
    let mut summary = DeleteSummary {
        planned_paths: total,
        planned_bytes,
        ..DeleteSummary::default()
    };

    if targets.is_empty() {
        return summary;
    }

    let probe_path = targets.first().map(|t| t.repo_root.as_path());
    let free_before = if !dry_run {
        probe_path.and_then(available_disk_bytes)
    } else {
        None
    };

    let mut processed = 0usize;
    let mut apply_outcome =
        |outcome: TargetOutcome, summary: &mut DeleteSummary, on_progress: &mut F| {
            match outcome {
                TargetOutcome::Canceled => return,
                TargetOutcome::Deleted {
                    bytes,
                    is_node_modules,
                } => {
                    summary.deleted_paths += 1;
                    summary.deleted_bytes = summary.deleted_bytes.saturating_add(bytes);
                    if is_node_modules {
                        summary.deleted_node_modules_bytes =
                            summary.deleted_node_modules_bytes.saturating_add(bytes);
                    }
                }
                TargetOutcome::Skipped => {
                    summary.skipped_paths += 1;
                }
                TargetOutcome::SkippedWithError(path, err) => {
                    summary.skipped_paths += 1;
                    summary.errors.push((path, err));
                }
                TargetOutcome::DeleteError(path, err) => {
                    summary.errors.push((path, err));
                }
                TargetOutcome::DryRun => {}
            }
            processed += 1;
            emit_progress(on_progress, processed, total, summary);
        };

    // Phase 1: Fast local metadata & blocked-path check, grouping valid targets by repo_root.
    let mut by_repo: HashMap<&Path, Vec<&DeleteTarget>> = HashMap::new();
    for target in targets {
        if should_cancel() {
            break;
        }
        if is_blocked_path(&target.path) {
            apply_outcome(
                TargetOutcome::SkippedWithError(
                    target.path.clone(),
                    anyhow!("refusing to delete blocked path"),
                ),
                &mut summary,
                &mut on_progress,
            );
            continue;
        }
        match verify_target_metadata(&target.path, target.require_owner_uid) {
            Ok(TargetCheck::Ready) => {
                by_repo
                    .entry(target.repo_root.as_path())
                    .or_default()
                    .push(target);
            }
            Ok(TargetCheck::Missing) => {
                apply_outcome(TargetOutcome::Skipped, &mut summary, &mut on_progress);
            }
            Err(err) => {
                apply_outcome(
                    TargetOutcome::SkippedWithError(target.path.clone(), err),
                    &mut summary,
                    &mut on_progress,
                );
            }
        }
    }

    if should_cancel() || by_repo.is_empty() {
        return summary;
    }

    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(delete_worker_count())
        .build()
        .ok();

    // Phase 2: Batched, parallel Git verification (`git check-ignore` + `git ls-files`)
    // — at most 2 `git` calls per repo instead of 2 per artifact directory.
    let repo_batches: Vec<(&Path, Vec<&DeleteTarget>)> = by_repo.into_iter().collect();
    let verify_all = || {
        repo_batches
            .par_iter()
            .flat_map_iter(|(repo_root, repo_targets)| {
                if should_cancel() {
                    return Vec::new();
                }
                let candidate_paths: Vec<PathBuf> =
                    repo_targets.iter().map(|t| t.path.clone()).collect();
                let cleanable: HashSet<PathBuf> =
                    filter_cleanable_artifacts(repo_root, &candidate_paths)
                        .into_iter()
                        .collect();

                repo_targets
                    .iter()
                    .map(|target| (*target, cleanable.contains(&target.path)))
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<(&DeleteTarget, bool)>>()
    };

    let verified_results = match &pool {
        Some(p) => p.install(verify_all),
        None => verify_all(),
    };

    let mut verified_targets: Vec<&DeleteTarget> = Vec::with_capacity(verified_results.len());
    for (target, is_cleanable) in verified_results {
        if !is_cleanable {
            apply_outcome(TargetOutcome::Skipped, &mut summary, &mut on_progress);
        } else if dry_run {
            apply_outcome(TargetOutcome::DryRun, &mut summary, &mut on_progress);
        } else {
            verified_targets.push(target);
        }
    }

    if dry_run || should_cancel() || verified_targets.is_empty() {
        return summary;
    }

    // Phase 3: Longest-Processing-Time-First (largest dirs first) parallel deletion
    // with subdirectory sharding for large directories.
    verified_targets.sort_by(|a, b| {
        b.planned_bytes
            .cmp(&a.planned_bytes)
            .then_with(|| a.path.cmp(&b.path))
    });

    let (tx, rx) = mpsc::channel::<TargetOutcome>();
    thread::scope(|scope| {
        let cancel_ref = &should_cancel;
        let pool_ref = pool.as_ref();
        let targets_ref = &verified_targets;

        scope.spawn(move || {
            let run_deletes = || {
                targets_ref.par_iter().for_each_with(tx, |sender, target| {
                    if cancel_ref() {
                        let _ = sender.send(TargetOutcome::Canceled);
                        return;
                    }
                    // Final symlink/ownership re-check right before unlinking.
                    let outcome =
                        match verify_target_metadata(&target.path, target.require_owner_uid) {
                            Ok(TargetCheck::Ready) => {
                                match remove_dir_all_fast(
                                    &target.path,
                                    target.planned_bytes,
                                    cancel_ref,
                                ) {
                                    Ok(RemoveStatus::Removed) => TargetOutcome::Deleted {
                                        bytes: target.planned_bytes,
                                        is_node_modules: target.path.file_name()
                                            == Some(OsStr::new("node_modules")),
                                    },
                                    Ok(RemoveStatus::NotFound) => TargetOutcome::Skipped,
                                    Ok(RemoveStatus::Canceled) => TargetOutcome::Canceled,
                                    Err(err) => {
                                        TargetOutcome::DeleteError(target.path.clone(), err.into())
                                    }
                                }
                            }
                            Ok(TargetCheck::Missing) => TargetOutcome::Skipped,
                            Err(err) => TargetOutcome::SkippedWithError(target.path.clone(), err),
                        };
                    let _ = sender.send(outcome);
                });
            };

            match pool_ref {
                Some(p) => p.install(run_deletes),
                None => run_deletes(),
            }
        });

        for outcome in rx {
            apply_outcome(outcome, &mut summary, &mut on_progress);
        }
    });

    if summary.deleted_paths > 0
        && let (Some(before), Some(after)) =
            (free_before, probe_path.and_then(available_disk_bytes))
    {
        let delta = (after as i128 - before as i128).clamp(i64::MIN as i128, i64::MAX as i128);
        summary.disk_free_delta_bytes = Some(delta as i64);

        // On macOS, if we deleted >= 500 MiB yet free disk space barely moved,
        // check read-only for Time Machine local snapshots so we can explain why.
        const SNAPSHOT_HINT_THRESHOLD: u64 = 500 * 1024 * 1024;
        if summary.deleted_bytes >= SNAPSHOT_HINT_THRESHOLD
            && delta < (summary.deleted_bytes as i128 / 2)
            && let Some(count) = macos_local_snapshots_count()
            && count > 0
        {
            summary.macos_local_snapshots = Some(count);
        }
    }

    summary
}

enum RemoveStatus {
    Removed,
    NotFound,
    Canceled,
}

/// Removes a directory tree quickly by sharding large directories across Rayon
/// worker threads while preserving symlink safety (`entry.file_type()` never
/// follows symlinks, and `fs::remove_dir_all` uses `openat`/`unlinkat`).
fn remove_dir_all_fast<C: Fn() -> bool + Sync>(
    root: &Path,
    planned_bytes: u64,
    should_cancel: &C,
) -> io::Result<RemoveStatus> {
    if should_cancel() {
        return Ok(RemoveStatus::Canceled);
    }

    if planned_bytes < SHARD_THRESHOLD_BYTES {
        return match fs::remove_dir_all(root) {
            Ok(()) => Ok(RemoveStatus::Removed),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(RemoveStatus::NotFound),
            Err(err) => Err(err),
        };
    }

    let shards = match collect_delete_shards(root) {
        Ok(shards) => shards,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(RemoveStatus::NotFound),
        Err(err) => return Err(err),
    };

    if shards.len() > 1 {
        let first_err: Option<io::Error> = shards
            .par_iter()
            .filter_map(|shard| {
                if should_cancel() {
                    return None;
                }
                match fs::remove_dir_all(shard) {
                    Ok(()) => None,
                    Err(err) if err.kind() == io::ErrorKind::NotFound => None,
                    Err(err) => Some(err),
                }
            })
            .find_any(|_| true);

        if let Some(err) = first_err {
            return Err(err);
        }
        if should_cancel() {
            return Ok(RemoveStatus::Canceled);
        }
    }

    match fs::remove_dir_all(root) {
        Ok(()) => Ok(RemoveStatus::Removed),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(RemoveStatus::Removed),
        Err(err) => Err(err),
    }
}

/// Collects real subdirectory shards from `root` (and 1 level deeper if `root`
/// has few immediate subdirectories, such as Rust `target/{debug,release}` or
/// scoped `node_modules/@scope`). Immediate files/symlinks are unlinked in place
/// without ever following symlinks.
fn collect_delete_shards(root: &Path) -> io::Result<Vec<PathBuf>> {
    let mut level1_dirs = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = match entry {
            Ok(e) => e,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        };
        let ft = match entry.file_type() {
            Ok(ft) => ft,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        };
        let path = entry.path();
        if ft.is_dir() && !ft.is_symlink() {
            level1_dirs.push(path);
        } else {
            let _ = fs::remove_file(&path);
        }
    }

    // If there are already plenty of top-level subdirs (e.g. flat node_modules),
    // sharding level 1 directly gives great parallelism with minimal overhead.
    if level1_dirs.len() > 8 || level1_dirs.is_empty() {
        return Ok(level1_dirs);
    }

    // Otherwise (e.g. `target/debug`, `target/release`), expand one more level
    // so `deps/`, `incremental/`, `build/`, etc. delete concurrently.
    let mut level2_dirs = Vec::new();
    for dir in level1_dirs {
        let Ok(read_dir) = fs::read_dir(&dir) else {
            level2_dirs.push(dir);
            continue;
        };
        let mut child_dirs = Vec::new();
        for entry in read_dir.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if ft.is_dir() && !ft.is_symlink() {
                child_dirs.push(path);
            } else {
                let _ = fs::remove_file(&path);
            }
        }
        if child_dirs.is_empty() {
            level2_dirs.push(dir);
        } else {
            level2_dirs.extend(child_dirs);
        }
    }
    Ok(level2_dirs)
}

fn emit_progress<F: FnMut(DeleteProgress)>(
    on_progress: &mut F,
    processed: usize,
    total: usize,
    summary: &DeleteSummary,
) {
    on_progress(DeleteProgress {
        processed,
        total,
        deleted_paths: summary.deleted_paths,
        deleted_bytes: summary.deleted_bytes,
        skipped_paths: summary.skipped_paths,
        error_count: summary.errors.len(),
    });
}

enum TargetCheck {
    Ready,
    Missing,
}

fn verify_target_metadata(path: &Path, require_owner_uid: bool) -> anyhow::Result<TargetCheck> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(TargetCheck::Missing),
        Err(err) => return Err(err.into()),
    };

    if meta.file_type().is_symlink() {
        return Err(anyhow!("refusing to delete symlink"));
    }
    if !meta.is_dir() {
        return Err(anyhow!("refusing to delete non-directory path"));
    }

    #[cfg(unix)]
    if require_owner_uid {
        use std::os::unix::fs::MetadataExt;
        let euid = unsafe { libc::geteuid() as u32 };
        if meta.uid() != euid {
            return Err(anyhow!(
                "refusing to delete directory owned by another user"
            ));
        }
    }
    #[cfg(not(unix))]
    let _ = require_owner_uid;

    Ok(TargetCheck::Ready)
}

fn is_blocked_path(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name == OsStr::new(".git"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sharded_delete_removes_nested_tree_without_following_symlinks() {
        let base =
            std::env::temp_dir().join(format!("offcut-clean-shard-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let outside = base.join("outside_keep");
        let victim = base.join("target");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("precious.txt"), b"do not delete").unwrap();

        for sub in ["debug/deps", "debug/incremental", "release/build"] {
            let dir = victim.join(sub);
            fs::create_dir_all(&dir).unwrap();
            for i in 0..10 {
                fs::write(dir.join(format!("file-{i}.o")), b"artifact").unwrap();
            }
        }

        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, victim.join("link_to_outside")).unwrap();

        let status = remove_dir_all_fast(&victim, SHARD_THRESHOLD_BYTES * 2, &|| false).unwrap();
        assert!(matches!(status, RemoveStatus::Removed));
        assert!(!victim.exists());
        assert!(outside.join("precious.txt").exists());

        let _ = fs::remove_dir_all(&base);
    }
}
