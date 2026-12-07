use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io::{self, IsTerminal, Write},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use rayon::prelude::*;
use serde::Serialize;

use crate::{
    activity::{ActiveContext, ActiveReason},
    format::{
        display_rel_path, display_tilde_path, format_age_compact, format_bytes,
        format_semantic_location, render_proportional_bar,
    },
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportSort {
    Size,
    Age,
    Source,
}

pub fn sort_reports(reports: &mut [RepoReport], sort: ReportSort) {
    match sort {
        ReportSort::Size => {
            reports.sort_by(|a, b| {
                b.total_size_bytes
                    .cmp(&a.total_size_bytes)
                    .then_with(|| a.repo_root.cmp(&b.repo_root))
            });
        }
        ReportSort::Age => {
            reports.sort_by(|a, b| {
                match (a.newest_mtime, b.newest_mtime) {
                    (Some(am), Some(bm)) => am.cmp(&bm),
                    (Some(_), None) => std::cmp::Ordering::Less,
                    (None, Some(_)) => std::cmp::Ordering::Greater,
                    (None, None) => std::cmp::Ordering::Equal,
                }
                .then_with(|| b.total_size_bytes.cmp(&a.total_size_bytes))
                .then_with(|| a.repo_root.cmp(&b.repo_root))
            });
        }
        ReportSort::Source => {
            reports.sort_by(|a, b| {
                a.source
                    .cmp(&b.source)
                    .then_with(|| b.total_size_bytes.cmp(&a.total_size_bytes))
                    .then_with(|| a.repo_root.cmp(&b.repo_root))
            });
        }
    }
}

pub fn collect_reports(
    plan: &ScanPlan,
    matcher: &ArtifactMatcher,
    active_ctx: &ActiveContext,
    now: SystemTime,
    show_stderr_progress: bool,
) -> Vec<RepoReport> {
    let show_progress = show_stderr_progress && io::stderr().is_terminal();
    let stop_spinner = Arc::new(AtomicBool::new(false));
    let total_repos = Arc::new(AtomicUsize::new(0));
    let done_repos = Arc::new(AtomicUsize::new(0));
    let found_bytes = Arc::new(AtomicU64::new(0));
    let phase_sizing = Arc::new(AtomicBool::new(false));
    let roots_count = plan.attribution_roots.len();

    let spinner_handle = if show_progress {
        let stop = Arc::clone(&stop_spinner);
        let total = Arc::clone(&total_repos);
        let done = Arc::clone(&done_repos);
        let bytes = Arc::clone(&found_bytes);
        let sizing = Arc::clone(&phase_sizing);
        Some(thread::spawn(move || {
            const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
            let started = Instant::now();
            let mut tick = 0usize;
            while !stop.load(Ordering::Relaxed) {
                let frame = FRAMES[tick % FRAMES.len()];
                tick += 1;
                let elapsed = started.elapsed().as_secs_f64();
                let mut err = io::stderr().lock();
                if sizing.load(Ordering::Relaxed) {
                    let _ = write!(
                        err,
                        "\r\x1b[2K\x1b[36m{frame}\x1b[0m Sizing {}/{} repos  {} found  ({elapsed:.1}s)",
                        done.load(Ordering::Relaxed),
                        total.load(Ordering::Relaxed),
                        format_bytes(bytes.load(Ordering::Relaxed))
                    );
                } else {
                    let _ = write!(
                        err,
                        "\r\x1b[2K\x1b[36m{frame}\x1b[0m Discovering repos across {roots_count} root(s)... ({elapsed:.1}s)"
                    );
                }
                let _ = err.flush();
                thread::sleep(Duration::from_millis(80));
            }
            let mut err = io::stderr().lock();
            let _ = write!(err, "\r\x1b[2K");
            let _ = err.flush();
        }))
    } else {
        None
    };

    let candidates = scan_plan_candidates(plan, matcher);
    let mut by_repo: HashMap<PathBuf, Vec<DiscoveredCandidate>> = HashMap::new();
    for candidate in candidates {
        by_repo
            .entry(candidate.repo_root.clone())
            .or_default()
            .push(candidate);
    }

    total_repos.store(by_repo.len(), Ordering::Relaxed);
    phase_sizing.store(true, Ordering::Relaxed);

    let seen_inodes = Arc::new(ShardedInodeSet::new());

    let mut reports: Vec<RepoReport> = by_repo
        .into_par_iter()
        .filter_map(|(repo_root, repo_candidates)| {
            let report = build_repo_report(
                repo_root,
                repo_candidates,
                plan,
                matcher,
                active_ctx,
                &seen_inodes,
                now,
            );
            done_repos.fetch_add(1, Ordering::Relaxed);
            if let Some(ref r) = report {
                found_bytes.fetch_add(r.total_size_bytes, Ordering::Relaxed);
            }
            report
        })
        .collect();

    stop_spinner.store(true, Ordering::Relaxed);
    if let Some(handle) = spinner_handle {
        let _ = handle.join();
    }

    sort_reports(&mut reports, ReportSort::Size);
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
        .into_par_iter()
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

pub struct PrintOptions {
    pub use_color: bool,
    pub summary_only: bool,
    pub top: Option<usize>,
}

pub fn print_scan_report(
    plan: &ScanPlan,
    reports: &[RepoReport],
    now: SystemTime,
    opts: &PrintOptions,
) {
    let mut out = io::BufWriter::new(io::stdout().lock());
    let _ = write_scan_report(&mut out, plan, reports, now, opts);
    let _ = out.flush();
}

fn ansi(use_color: bool, code: &str) -> &str {
    if use_color { code } else { "" }
}

pub fn source_ansi(source: SourceKind) -> &'static str {
    match source {
        SourceKind::Cwd | SourceKind::Root => "\x1b[1;92m",
        SourceKind::Lody => "\x1b[1;95m",
        SourceKind::Gemini => "\x1b[1;94m",
        SourceKind::Codex => "\x1b[1;93m",
        SourceKind::Cursor => "\x1b[1;36m",
        SourceKind::Claude => "\x1b[1;35m",
        SourceKind::Tmp => "\x1b[1;90m",
        _ => "\x1b[1;96m",
    }
}

fn size_ansi(bytes: u64) -> &'static str {
    const MIB: u64 = 1024 * 1024;
    const GIB: u64 = 1024 * MIB;
    if bytes >= 10 * GIB {
        "\x1b[1;91m"
    } else if bytes >= GIB {
        "\x1b[91m"
    } else if bytes >= 100 * MIB {
        "\x1b[93m"
    } else {
        "\x1b[0m"
    }
}

fn write_scan_report(
    out: &mut impl Write,
    plan: &ScanPlan,
    reports: &[RepoReport],
    now: SystemTime,
    opts: &PrintOptions,
) -> io::Result<()> {
    let c = opts.use_color;
    let reset = ansi(c, "\x1b[0m");
    let bold = ansi(c, "\x1b[1m");
    let dim = ansi(c, "\x1b[2m");
    let cyan = ansi(c, "\x1b[36m");
    let yellow = ansi(c, "\x1b[1;93m");

    let total_bytes = reports.iter().map(|r| r.total_size_bytes).sum::<u64>();
    let total_dirs = reports.iter().map(|r| r.artifacts.len()).sum::<usize>();
    let active_count = reports.iter().filter(|r| r.is_active()).count();

    if plan.attribution_roots.len() == 1 {
        writeln!(
            out,
            "{bold}Scan root:{reset} {}",
            display_tilde_path(&plan.attribution_roots[0].path)
        )?;
    } else {
        writeln!(
            out,
            "{bold}Scanned roots ({}):{reset}",
            plan.attribution_roots.len()
        )?;
        let mut by_source: BTreeMap<SourceKind, (usize, usize, u64)> = BTreeMap::new();
        for report in reports {
            let entry = by_source.entry(report.source).or_default();
            entry.0 += 1;
            entry.1 += report.artifacts.len();
            entry.2 = entry.2.saturating_add(report.total_size_bytes);
        }
        let mut ordered: Vec<(SourceKind, usize, usize, u64)> = by_source
            .into_iter()
            .map(|(s, (r, d, b))| (s, r, d, b))
            .collect();
        ordered.sort_by_key(|a| std::cmp::Reverse(a.3));
        let max_source_bytes = ordered.first().map(|x| x.3).unwrap_or(0);

        for (source, repo_count, dir_count, bytes) in &ordered {
            let pct = if total_bytes > 0 {
                (*bytes as f64 / total_bytes as f64) * 100.0
            } else {
                0.0
            };
            let bar = render_proportional_bar(*bytes, max_source_bytes, 14);
            let s_color = ansi(c, source_ansi(*source));
            let sz_color = ansi(c, size_ansi(*bytes));
            writeln!(
                out,
                "  {s_color}[{:<9}]{reset} {sz_color}{:>10}{reset}  {dim}{bar} {pct:>4.1}%  {:>3} repos  {:>4} dirs{reset}",
                source.as_str(),
                format_bytes(*bytes),
                repo_count,
                dir_count
            )?;
        }
    }

    let active_note = if active_count > 0 {
        format!("  {yellow}({active_count} active){reset}")
    } else {
        String::new()
    };
    writeln!(
        out,
        "{bold}Repos with gitignored artifacts: {}  Dirs: {}  Total: {}{}{reset}",
        reports.len(),
        total_dirs,
        format_bytes(total_bytes),
        active_note
    )?;
    writeln!(out)?;

    let display_limit = if opts.summary_only {
        Some(opts.top.unwrap_or(10))
    } else {
        opts.top
    };
    let slice = match display_limit {
        Some(n) => &reports[..reports.len().min(n)],
        None => reports,
    };

    if opts.summary_only && !slice.is_empty() {
        writeln!(out, "{bold}Top {} repos:{reset}", slice.len())?;
    }

    let max_repo_bytes = reports
        .iter()
        .map(|r| r.total_size_bytes)
        .max()
        .unwrap_or(0);

    for report in slice {
        let s_color = ansi(c, source_ansi(report.source));
        let sz_color = ansi(c, size_ansi(report.total_size_bytes));
        let age = format_age_compact(report.newest_mtime, now);

        let semantic =
            format_semantic_location(report.source, &report.source_root, &report.repo_root);
        let full_path = if plan.attribution_roots.len() == 1 {
            display_rel_path(&plan.attribution_roots[0].path, &report.repo_root)
        } else {
            display_tilde_path(&report.repo_root)
        };

        let branch_tag = report
            .head
            .as_ref()
            .and_then(|h| h.branch.as_deref())
            .map(|b| format!(" {cyan}@{b}{reset}"))
            .unwrap_or_default();

        let active_tag = if report.active_reasons.is_empty() {
            String::new()
        } else {
            let labels: Vec<&str> = report.active_reasons.iter().map(|r| r.label()).collect();
            format!("  {yellow}[active: {}]{reset}", labels.join(", "))
        };

        if opts.summary_only {
            let bar = render_proportional_bar(report.total_size_bytes, max_repo_bytes, 10);
            writeln!(
                out,
                "  {s_color}[{:<9}]{reset} {sz_color}{:>10}{reset}  {dim}{bar} {:>4}{reset}  {bold}{semantic}{reset}{branch_tag}{active_tag}",
                report.source.as_str(),
                format_bytes(report.total_size_bytes),
                age
            )?;
            continue;
        }

        let head_meta = report
            .head
            .as_ref()
            .map(|head| {
                let short_hash = head.hash.get(0..8).unwrap_or(&head.hash);
                format!("{} {short_hash}", head.iso8601)
            })
            .unwrap_or_else(|| "no commits".to_string());

        writeln!(
            out,
            "{s_color}[{}]{reset} {bold}{semantic}{reset}{branch_tag}  {sz_color}{}{reset}  {dim}age {age} · {head_meta}{reset}{active_tag}",
            report.source.as_str(),
            format_bytes(report.total_size_bytes)
        )?;
        if semantic != full_path {
            writeln!(out, "  {dim}{full_path}{reset}")?;
        }
        for artifact in &report.artifacts {
            let rel = display_rel_path(&report.repo_root, &artifact.path);
            let art_color = ansi(c, size_ansi(artifact.stats.size_bytes));
            writeln!(
                out,
                "  {art_color}{:>10}{reset}  {rel}",
                format_bytes(artifact.stats.size_bytes)
            )?;
        }
        writeln!(out)?;
    }

    if let Some(limit) = display_limit
        && reports.len() > limit
    {
        writeln!(
            out,
            "{dim}... and {} more repo(s) (omit --top / --summary to list all){reset}",
            reports.len() - limit
        )?;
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
    pub label: String,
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
                label: format_semantic_location(r.source, &r.source_root, &r.repo_root),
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
