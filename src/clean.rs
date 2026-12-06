use std::{
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
};

use anyhow::anyhow;

use crate::{
    activity::{available_disk_bytes, macos_local_snapshots_count},
    git::{has_tracked_files, is_git_ignored},
    report::RepoReport,
    sources::SourceKind,
};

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

pub fn execute_delete_with_progress<C, F>(
    targets: &[DeleteTarget],
    dry_run: bool,
    should_cancel: C,
    mut on_progress: F,
) -> DeleteSummary
where
    C: Fn() -> bool,
    F: FnMut(DeleteProgress),
{
    let planned_bytes = targets.iter().map(|t| t.planned_bytes).sum::<u64>();
    let mut summary = DeleteSummary {
        planned_paths: targets.len(),
        planned_bytes,
        ..DeleteSummary::default()
    };

    let probe_path = targets.first().map(|t| t.repo_root.as_path());
    let free_before = if !dry_run {
        probe_path.and_then(available_disk_bytes)
    } else {
        None
    };

    for (index, target) in targets.iter().enumerate() {
        let processed = index + 1;
        let total = summary.planned_paths;

        if should_cancel() {
            break;
        }

        if is_blocked_path(&target.path) {
            summary.skipped_paths += 1;
            summary.errors.push((
                target.path.clone(),
                anyhow!("refusing to delete blocked path"),
            ));
            emit_progress(&mut on_progress, processed, total, &summary);
            continue;
        }

        // Verify target is a real directory (not swapped for a symlink) and owned by us in shared tmp.
        match verify_target_metadata(&target.path, target.require_owner_uid) {
            Ok(TargetCheck::Ready) => {}
            Ok(TargetCheck::Missing) => {
                summary.skipped_paths += 1;
                emit_progress(&mut on_progress, processed, total, &summary);
                continue;
            }
            Err(err) => {
                summary.skipped_paths += 1;
                summary.errors.push((target.path.clone(), err));
                emit_progress(&mut on_progress, processed, total, &summary);
                continue;
            }
        }

        match is_git_ignored(&target.repo_root, &target.path) {
            Ok(true) => {}
            Ok(false) => {
                summary.skipped_paths += 1;
                emit_progress(&mut on_progress, processed, total, &summary);
                continue;
            }
            Err(err) => {
                summary.skipped_paths += 1;
                summary.errors.push((target.path.clone(), err));
                emit_progress(&mut on_progress, processed, total, &summary);
                continue;
            }
        }

        // Guard against force-tracked files inside a gitignored directory (`git add -f`).
        match has_tracked_files(&target.repo_root, &target.path) {
            Ok(false) => {}
            Ok(true) => {
                summary.skipped_paths += 1;
                emit_progress(&mut on_progress, processed, total, &summary);
                continue;
            }
            Err(err) => {
                summary.skipped_paths += 1;
                summary.errors.push((target.path.clone(), err));
                emit_progress(&mut on_progress, processed, total, &summary);
                continue;
            }
        }

        if dry_run {
            emit_progress(&mut on_progress, processed, total, &summary);
            continue;
        }

        match fs::remove_dir_all(&target.path) {
            Ok(()) => {
                summary.deleted_paths += 1;
                summary.deleted_bytes = summary.deleted_bytes.saturating_add(target.planned_bytes);
                if target.path.file_name() == Some(OsStr::new("node_modules")) {
                    summary.deleted_node_modules_bytes = summary
                        .deleted_node_modules_bytes
                        .saturating_add(target.planned_bytes);
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                summary.skipped_paths += 1;
            }
            Err(err) => {
                summary.errors.push((target.path.clone(), err.into()));
            }
        }

        emit_progress(&mut on_progress, processed, total, &summary);
    }

    if !dry_run
        && summary.deleted_paths > 0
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
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(TargetCheck::Missing),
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
