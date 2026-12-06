use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io::{self, Write},
    path::PathBuf,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use rayon::prelude::*;
use serde::Serialize;

use crate::{
    activity::{ActiveContext, ActiveReason},
    format::{display_rel_path, display_tilde_path, format_age_compact, format_bytes},
    git::{GitHead, filter_cleanable_artifacts, git_head},
    scan::{
        ArtifactMatcher, DirStats, DiscoveredCandidate, ShardedInodeSet, dir_stats_with_dedup,
        rescan_inside_rejected_dir, scan_plan_candidates,
    },
    sources::{ScanPlan, SourceKind},
};

#[derive(Debug, Clone)]
pub struct ArtifactRecord {
    pub path: PathBuf,
    pub stats: DirStats,
}

#[derive(Debug, Clone)]
pub struct RepoReport {
    pub source: SourceKind,
    pub source_root: PathBuf,
    pub repo_root: PathBuf,
    pub head: Option<GitHead>,
    pub artifacts: Vec<ArtifactRecord>,
    pub total_size_bytes: u64,
    pub newest_mtime: Option<SystemTime>,
    pub active_reasons: Vec<ActiveReason>,
    pub require_owner_uid: bool,
}

impl RepoReport {
    pub fn is_active(&self) -> bool {
        !self.active_reasons.is_empty()
    }

    pub fn has_live_active_signal(&self) -> bool {
        self.active_reasons.iter().any(|r| r.is_live_signal())
    }
}

pub fn collect_reports(
    plan: &ScanPlan,
    matcher: &ArtifactMatcher,
    active_ctx: &ActiveContext,
    now: SystemTime,
) -> Vec<RepoReport> {
    let candidates = scan_plan_candidates(plan, matcher);
    let mut by_repo: HashMap<PathBuf, Vec<DiscoveredCandidate>> = HashMap::new();
    for candidate in candidates {
        by_repo
            .entry(candidate.repo_root.clone())
            .or_default()
            .push(candidate);
    }

    let seen_inodes = Arc::new(ShardedInodeSet::new());

    let mut reports: Vec<RepoReport> = by_repo
        .into_par_iter()
        .filter_map(|(repo_root, repo_candidates)| {
            build_repo_report(
                repo_root,
                repo_candidates,
                plan,
                matcher,
                active_ctx,
                &seen_inodes,
                now,
            )
        })
        .collect();

    reports.sort_by(|a, b| {
        b.total_size_bytes
            .cmp(&a.total_size_bytes)
            .then_with(|| a.repo_root.cmp(&b.repo_root))
    });

    reports
}

/// Validates candidates inside one repository (including one-level fallback rescan
/// for rejected container dirs like tracked `build/tools/node_modules`) and computes stats.
pub fn build_repo_report(
    repo_root: PathBuf,
    repo_candidates: Vec<DiscoveredCandidate>,
    plan: &ScanPlan,
    matcher: &ArtifactMatcher,
    active_ctx: &ActiveContext,
    seen_inodes: &Arc<ShardedInodeSet>,
    now: SystemTime,
) -> Option<RepoReport> {
    let require_owner_uid = repo_candidates.iter().any(|c| c.require_owner_uid);
    let initial_paths: Vec<PathBuf> = repo_candidates.into_iter().map(|c| c.path).collect();
    let mut cleanable = filter_cleanable_artifacts(&repo_root, &initial_paths);

    // If any candidate was rejected (e.g. a tracked `build/` folder), peek inside it
    // once for nested ignored artifacts like `build/tools/node_modules`.
    let accepted_set: HashSet<PathBuf> = cleanable.iter().cloned().collect();
    let mut nested_candidates = Vec::new();
    for path in &initial_paths {
        if !accepted_set.contains(path) {
            let nested = rescan_inside_rejected_dir(
                &repo_root,
                path,
                require_owner_uid,
                matcher,
                &plan.exclude_paths,
            );
            for c in nested {
                if c.repo_root == repo_root {
                    nested_candidates.push(c.path);
                }
            }
        }
    }
    if !nested_candidates.is_empty() {
        nested_candidates.sort();
        nested_candidates.dedup();
        cleanable.extend(filter_cleanable_artifacts(&repo_root, &nested_candidates));
    }

    cleanable.sort();
    cleanable.dedup();
    if cleanable.is_empty() {
        return None;
    }

    let mut artifacts: Vec<ArtifactRecord> = cleanable
        .into_iter()
        .filter_map(|path| {
            let stats = dir_stats_with_dedup(&path, seen_inodes).ok()?;
            Some(ArtifactRecord { path, stats })
        })
        .collect();

    if artifacts.is_empty() {
        return None;
    }

    artifacts.sort_by(|a, b| {
        b.stats
            .size_bytes
            .cmp(&a.stats.size_bytes)
            .then_with(|| a.path.cmp(&b.path))
    });

    let total_size_bytes = artifacts.iter().map(|a| a.stats.size_bytes).sum::<u64>();
    let newest_mtime = artifacts.iter().filter_map(|a| a.stats.newest_mtime).max();
    let artifact_paths: Vec<PathBuf> = artifacts.iter().map(|a| a.path.clone()).collect();
    let active_reasons = active_ctx.detect_reasons(&repo_root, &artifact_paths, newest_mtime, now);
    let head = git_head(&repo_root).ok().flatten();
    let (source, source_root) = plan.classify_repo(&repo_root);

    Some(RepoReport {
        source,
        source_root,
        repo_root,
        head,
        artifacts,
        total_size_bytes,
        newest_mtime,
        active_reasons,
        require_owner_uid,
    })
}

pub fn print_scan_report(plan: &ScanPlan, reports: &[RepoReport], now: SystemTime) {
    let mut out = io::BufWriter::new(io::stdout().lock());
    let _ = write_scan_report(&mut out, plan, reports, now);
    let _ = out.flush();
}

fn write_scan_report(
    out: &mut impl Write,
    plan: &ScanPlan,
    reports: &[RepoReport],
    now: SystemTime,
) -> io::Result<()> {
    let total_bytes = reports.iter().map(|r| r.total_size_bytes).sum::<u64>();

    if plan.attribution_roots.len() == 1 {
        writeln!(
            out,
            "Scan root: {}",
            display_tilde_path(&plan.attribution_roots[0].path)
        )?;
    } else {
        writeln!(out, "Scanned roots ({}):", plan.attribution_roots.len())?;
        let mut by_source: BTreeMap<SourceKind, (usize, u64)> = BTreeMap::new();
        for report in reports {
            let entry = by_source.entry(report.source).or_default();
            entry.0 += 1;
            entry.1 = entry.1.saturating_add(report.total_size_bytes);
        }
        for (source, (count, bytes)) in &by_source {
            writeln!(
                out,
                "  [{:<9}] {:>4} repos  {:>10}",
                source.as_str(),
                count,
                format_bytes(*bytes)
            )?;
        }
    }

    writeln!(
        out,
        "Repos with gitignored artifacts: {}  Total: {}",
        reports.len(),
        format_bytes(total_bytes)
    )?;
    writeln!(out)?;

    for report in reports {
        let repo_display = if plan.attribution_roots.len() == 1 {
            display_rel_path(&plan.attribution_roots[0].path, &report.repo_root)
        } else {
            display_tilde_path(&report.repo_root)
        };
        let age = format_age_compact(report.newest_mtime, now);
        let head_display = report
            .head
            .as_ref()
            .map(|head| {
                let short_hash = head.hash.get(0..8).unwrap_or(&head.hash);
                match &head.branch {
                    Some(branch) => format!("@{branch} {} {short_hash}", head.iso8601),
                    None => format!("{} {short_hash}", head.iso8601),
                }
            })
            .unwrap_or_else(|| "no commits".to_string());
        let active_tag = if report.active_reasons.is_empty() {
            String::new()
        } else {
            let labels: Vec<&str> = report.active_reasons.iter().map(|r| r.label()).collect();
            format!("  [active: {}]", labels.join(", "))
        };

        writeln!(
            out,
            "[{}] {}  age {}  {}  total {}{}",
            report.source.as_str(),
            repo_display,
            age,
            head_display,
            format_bytes(report.total_size_bytes),
            active_tag
        )?;
        for artifact in &report.artifacts {
            let rel = display_rel_path(&report.repo_root, &artifact.path);
            writeln!(
                out,
                "  {}  {}",
                format_bytes(artifact.stats.size_bytes),
                rel
            )?;
        }
        writeln!(out)?;
    }
    Ok(())
}

#[derive(Debug, Serialize)]
pub struct JsonRootEntry {
    pub source: SourceKind,
    pub path: String,
}

#[derive(Debug, Serialize)]
pub struct JsonSourceSummary {
    pub source: SourceKind,
    pub repos: usize,
    pub artifacts: usize,
    pub total_size_bytes: u64,
}

#[derive(Debug, Serialize)]
pub struct JsonArtifactEntry {
    pub path: String,
    pub relative_path: String,
    pub size_bytes: u64,
    pub newest_mtime_unix: Option<u64>,
}

#[derive(Debug, Serialize)]
pub struct JsonRepoEntry {
    pub source: SourceKind,
    pub source_root: String,
    pub repo_root: String,
    pub total_size_bytes: u64,
    pub newest_mtime_unix: Option<u64>,
    pub age_days: Option<u64>,
    pub active: bool,
    pub active_reasons: Vec<ActiveReason>,
    pub head: Option<GitHead>,
    pub artifacts: Vec<JsonArtifactEntry>,
}

#[derive(Debug, Serialize)]
pub struct JsonScanReport {
    pub roots: Vec<JsonRootEntry>,
    pub total_repos: usize,
    pub total_artifacts: usize,
    pub total_size_bytes: u64,
    pub by_source: Vec<JsonSourceSummary>,
    pub repos: Vec<JsonRepoEntry>,
}

#[derive(Debug, Serialize)]
pub struct JsonCleanError {
    pub path: String,
    pub error: String,
}

#[derive(Debug, Serialize)]
pub struct JsonCleanReport {
    pub dry_run: bool,
    pub planned_dirs: usize,
    pub planned_bytes: u64,
    pub deleted_dirs: usize,
    pub deleted_bytes: u64,
    pub skipped_dirs: usize,
    pub disk_free_delta_bytes: Option<i64>,
    pub macos_local_snapshots: Option<usize>,
    pub errors: Vec<JsonCleanError>,
    pub scan: JsonScanReport,
}

pub fn build_json_scan_report(
    plan: &ScanPlan,
    reports: &[RepoReport],
    now: SystemTime,
) -> JsonScanReport {
    let mut by_source_map: BTreeMap<SourceKind, (usize, usize, u64)> = BTreeMap::new();
    let mut total_artifacts = 0usize;
    let mut total_size_bytes = 0u64;

    let repos: Vec<JsonRepoEntry> = reports
        .iter()
        .map(|r| {
            let entry = by_source_map.entry(r.source).or_default();
            entry.0 += 1;
            entry.1 += r.artifacts.len();
            entry.2 = entry.2.saturating_add(r.total_size_bytes);
            total_artifacts += r.artifacts.len();
            total_size_bytes = total_size_bytes.saturating_add(r.total_size_bytes);

            let age_days = r
                .newest_mtime
                .and_then(|m| now.duration_since(m).ok())
                .map(|d| d.as_secs() / 86_400);

            JsonRepoEntry {
                source: r.source,
                source_root: r.source_root.display().to_string(),
                repo_root: r.repo_root.display().to_string(),
                total_size_bytes: r.total_size_bytes,
                newest_mtime_unix: system_time_to_unix(r.newest_mtime),
                age_days,
                active: r.is_active(),
                active_reasons: r.active_reasons.clone(),
                head: r.head.clone(),
                artifacts: r
                    .artifacts
                    .iter()
                    .map(|a| JsonArtifactEntry {
                        path: a.path.display().to_string(),
                        relative_path: display_rel_path(&r.repo_root, &a.path),
                        size_bytes: a.stats.size_bytes,
                        newest_mtime_unix: system_time_to_unix(a.stats.newest_mtime),
                    })
                    .collect(),
            }
        })
        .collect();

    let by_source = by_source_map
        .into_iter()
        .map(
            |(source, (repos, artifacts, total_size_bytes))| JsonSourceSummary {
                source,
                repos,
                artifacts,
                total_size_bytes,
            },
        )
        .collect();

    let roots = plan
        .attribution_roots
        .iter()
        .map(|r| JsonRootEntry {
            source: r.kind,
            path: r.path.display().to_string(),
        })
        .collect();

    JsonScanReport {
        roots,
        total_repos: repos.len(),
        total_artifacts,
        total_size_bytes,
        by_source,
        repos,
    }
}

fn system_time_to_unix(time: Option<SystemTime>) -> Option<u64> {
    time.and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
}
