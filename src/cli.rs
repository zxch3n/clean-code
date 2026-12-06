use std::{
    collections::HashSet,
    ffi::OsString,
    io::{self, IsTerminal, Write},
    path::PathBuf,
    str::FromStr,
    time::SystemTime,
};

use anyhow::{Context, Result, anyhow};
use clap::{Args, Parser, Subcommand};

use crate::{
    activity::ActiveContext,
    clean::{execute_delete_with_progress, plan_delete_targets},
    format::format_bytes,
    report::{
        JsonCleanError, JsonCleanReport, RepoReport, build_json_scan_report, collect_reports,
        print_scan_report,
    },
    scan::ArtifactMatcher,
    sources::{ScanPlan, build_scan_plan},
    tui::TuiOptions,
};

const DEFAULT_ARTIFACT_DIR_NAMES: &[&str] = &[
    // General build outputs.
    "target",
    "dist",
    "build",
    "out",
    "obj",
    "Debug",
    "Release",
    // Frontend / JS / Node.
    "node_modules",
    "bower_components",
    "elm-stuff",
    ".next",
    ".nuxt",
    ".svelte-kit",
    ".astro",
    "storybook-static",
    "_site",
    ".turbo",
    ".parcel-cache",
    ".vite",
    ".vitest",
    ".nx",
    ".open-next",
    ".nitro",
    ".output",
    ".vinxi",
    ".react-router",
    ".rsbuild",
    ".metro-cache",
    ".angular",
    "playwright-report",
    "test-results",
    // Python / tooling.
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".tox",
    ".nox",
    ".venv",
    "venv",
    ".pixi",
    ".ipynb_checkpoints",
    "htmlcov",
    ".pyre",
    ".pytype",
    // JVM / Android / Haskell / Elixir / Zig / build tools.
    ".gradle",
    ".cxx",
    ".kotlin",
    "dist-newstyle",
    ".stack-work",
    "_build",
    ".elixir_ls",
    ".zig-cache",
    "zig-cache",
    "zig-out",
    // .NET / Visual Studio.
    ".vs",
    // CMake / C++ (CLion / vcpkg).
    "CMakeFiles",
    "cmake-build-debug",
    "cmake-build-release",
    "cmake-build-relwithdebinfo",
    "cmake-build-minsizerel",
    "_deps",
    "vcpkg_installed",
    // Apple platforms.
    "Pods",
    "Carthage",
    ".swiftpm",
    ".build",
    "DerivedData",
    // Mobile / Flutter.
    ".dart_tool",
    // Misc.
    "coverage",
];

const DEFAULT_ARTIFACT_PREFIXES: &[&str] = &["target-", "cmake-build-"];
const DEFAULT_ARTIFACT_SUFFIXES: &[&str] = &[".egg-info"];

#[derive(Parser, Debug)]
#[command(name = "clean-my-code")]
#[command(
    about = "Scan and clean gitignored build artifacts across cwd, agent worktrees, and temp dirs."
)]
pub struct Cli {
    #[command(flatten)]
    common: CommonArgs,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Args, Debug, Clone)]
struct CommonArgs {
    /// Explicit scan root(s) (repeatable). When omitted, scans cwd + discovered agent worktrees + /tmp & /var/tmp.
    #[arg(long = "root", global = true, value_name = "PATH")]
    roots: Vec<PathBuf>,

    /// Only scan the current working directory (disable default agent/tmp discovery).
    #[arg(long, global = true, conflicts_with = "roots")]
    cwd_only: bool,

    /// Limit default discovery to specific source(s) (repeatable: cwd, agents, lody, gemini, codex, cursor, claude, windsurf, conductor, superset, t3, emdash, opencode, vibe, worktree, tmp).
    #[arg(
        long = "source",
        global = true,
        value_name = "SOURCE",
        conflicts_with = "roots"
    )]
    sources: Vec<String>,

    /// Exclude directory path prefix(es) from scanning (repeatable).
    #[arg(long = "exclude", global = true, value_name = "PATH")]
    excludes: Vec<PathBuf>,

    #[arg(long, global = true, value_name = "N")]
    threads: Option<usize>,

    /// Additional artifact dir name or simple prefix*/\*suffix pattern (repeatable).
    #[arg(long = "artifact", global = true, value_name = "NAME")]
    artifacts: Vec<String>,

    #[arg(long, global = true)]
    no_default_artifacts: bool,
}

#[derive(Subcommand, Debug, Clone)]
enum Command {
    /// Print a scan report without deleting anything.
    Scan(ScanArgs),

    /// Scan, preview, and delete artifacts from matching repos without a TUI.
    Clean(CleanArgs),

    /// Launch the interactive TUI (default when no subcommand is given).
    Tui(TuiArgs),
}

#[derive(Args, Debug, Clone)]
struct ScanArgs {
    /// Output machine-readable JSON to stdout (suitable for AI agents and scripts).
    #[arg(long)]
    json: bool,

    /// Minimum total artifact size per repo to include in the report.
    #[arg(long, default_value = "0B")]
    min_size: ByteSize,
}

#[derive(Args, Debug, Clone)]
struct CleanArgs {
    /// Minimum total artifact size per repo.
    #[arg(long, default_value = "1MiB")]
    min_size: ByteSize,

    /// Minimum age in days of the newest artifact modification per repo (0 disables age filtering).
    #[arg(long, default_value_t = 180)]
    older_than: u64,

    /// Preview matching paths without deleting anything or asking for confirmation.
    #[arg(long)]
    dry_run: bool,

    /// Delete without prompting (required for non-interactive use).
    #[arg(short = 'y', long)]
    yes: bool,

    /// Also clean repos with live active signals (running process, cargo/git lock, current dir).
    #[arg(long)]
    include_active: bool,

    /// Output machine-readable JSON to stdout (requires --yes or --dry-run).
    #[arg(long)]
    json: bool,
}

#[derive(Args, Debug, Clone)]
struct TuiArgs {
    #[arg(long, default_value = "1MiB")]
    min_size: ByteSize,

    #[arg(long)]
    dry_run: bool,
}

#[derive(Debug, Clone, Copy)]
struct ByteSize(u64);

impl ByteSize {
    fn as_u64(self) -> u64 {
        self.0
    }
}

impl FromStr for ByteSize {
    type Err = anyhow::Error;

    fn from_str(input: &str) -> Result<Self> {
        let input = input.trim();
        if input.is_empty() {
            return Err(anyhow!("size cannot be empty"));
        }

        let input_lower = input.to_ascii_lowercase();
        let unit_start = input_lower
            .find(|c: char| c.is_ascii_alphabetic())
            .unwrap_or(input_lower.len());
        let (value_raw, unit_raw) = input_lower.split_at(unit_start);

        let value_raw = value_raw.trim().replace('_', "");
        let value: f64 = value_raw
            .parse()
            .with_context(|| format!("invalid size number: {value_raw:?}"))?;

        if !value.is_finite() || value < 0.0 {
            return Err(anyhow!("size must be a finite non-negative number"));
        }

        let multiplier = match unit_raw.trim() {
            "" | "b" => 1u64,
            "k" | "kb" => 1_000u64,
            "m" | "mb" => 1_000_000u64,
            "g" | "gb" => 1_000_000_000u64,
            "t" | "tb" => 1_000_000_000_000u64,
            "p" | "pb" => 1_000_000_000_000_000u64,
            "kib" => 1024u64,
            "mib" => 1024u64.pow(2),
            "gib" => 1024u64.pow(3),
            "tib" => 1024u64.pow(4),
            "pib" => 1024u64.pow(5),
            unit => return Err(anyhow!("unsupported size unit: {unit:?}")),
        };

        let bytes = value * (multiplier as f64);
        if bytes > (u64::MAX as f64) {
            return Err(anyhow!("size is too large"));
        }

        Ok(ByteSize(bytes as u64))
    }
}

pub fn run() -> Result<()> {
    let cli = Cli::parse();
    run_with_cli(cli)
}

fn build_artifact_matcher(common: &CommonArgs) -> Result<ArtifactMatcher> {
    let mut exact: HashSet<OsString> = HashSet::new();
    let mut prefixes: Vec<String> = Vec::new();
    let mut suffixes: Vec<String> = Vec::new();

    if !common.no_default_artifacts {
        exact.extend(
            DEFAULT_ARTIFACT_DIR_NAMES
                .iter()
                .copied()
                .map(OsString::from),
        );
        prefixes.extend(DEFAULT_ARTIFACT_PREFIXES.iter().map(|s| (*s).to_string()));
        suffixes.extend(DEFAULT_ARTIFACT_SUFFIXES.iter().map(|s| (*s).to_string()));
    }

    let mut matcher = ArtifactMatcher::new(exact, prefixes, suffixes);
    for custom in &common.artifacts {
        matcher.add_pattern(custom);
    }

    if matcher.is_empty() {
        anyhow::bail!("no artifact directory names configured");
    }

    Ok(matcher)
}

fn run_with_cli(cli: Cli) -> Result<()> {
    let plan = build_scan_plan(
        &cli.common.roots,
        cli.common.cwd_only,
        &cli.common.sources,
        &cli.common.excludes,
    )?;
    let matcher = build_artifact_matcher(&cli.common)?;

    let command = cli.command.unwrap_or_else(|| {
        Command::Tui(TuiArgs {
            min_size: ByteSize::from_str("1MiB").unwrap_or(ByteSize(1024 * 1024)),
            dry_run: false,
        })
    });

    match command {
        Command::Scan(args) => {
            let run_scan = || -> Result<()> {
                let now = SystemTime::now();
                let active_ctx = ActiveContext::capture();
                let mut reports = collect_reports(&plan, &matcher, &active_ctx, now);
                if args.min_size.as_u64() > 0 {
                    reports.retain(|r| r.total_size_bytes >= args.min_size.as_u64());
                }
                if args.json {
                    let json = build_json_scan_report(&plan, &reports, now);
                    write_json_stdout(&json)?;
                } else {
                    print_scan_report(&plan, &reports, now);
                }
                Ok(())
            };
            run_with_threads(cli.common.threads, run_scan)
        }
        Command::Clean(args) => {
            if args.json && !args.dry_run && !args.yes {
                anyhow::bail!("--json with clean requires --yes or --dry-run");
            }
            let run_task = || -> Result<()> {
                let now = SystemTime::now();
                let active_ctx = ActiveContext::capture();
                let reports = collect_reports(&plan, &matcher, &active_ctx, now);
                run_clean(&plan, reports, &args, now)
            };
            run_with_threads(cli.common.threads, run_task)
        }
        Command::Tui(args) => crate::tui::run(
            plan,
            matcher,
            cli.common.threads,
            TuiOptions {
                min_size_bytes: args.min_size.as_u64(),
                dry_run: args.dry_run,
            },
        ),
    }
}

fn write_json_stdout<T: serde::Serialize>(value: &T) -> Result<()> {
    let mut out = io::BufWriter::new(io::stdout().lock());
    match serde_json::to_writer_pretty(&mut out, value)
        .map_err(io::Error::from)
        .and_then(|()| writeln!(out))
        .and_then(|()| out.flush())
    {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        Err(err) => Err(err.into()),
    }
}

fn run_with_threads<F: FnOnce() -> Result<()> + Send>(threads: Option<usize>, f: F) -> Result<()> {
    match threads {
        Some(threads) => {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .build()
                .context("failed to build rayon thread pool")?;
            pool.install(f)
        }
        None => f(),
    }
}

fn matches_clean_filters(report: &RepoReport, args: &CleanArgs, now: SystemTime) -> bool {
    if report.artifacts.is_empty() || report.total_size_bytes < args.min_size.as_u64() {
        return false;
    }
    if !args.include_active && report.has_live_active_signal() {
        return false;
    }
    if args.older_than == 0 {
        return true;
    }
    report
        .newest_mtime
        .and_then(|mtime| now.duration_since(mtime).ok())
        .is_some_and(|age| age.as_secs() / 86_400 >= args.older_than)
}

fn run_clean(
    plan: &ScanPlan,
    mut reports: Vec<RepoReport>,
    args: &CleanArgs,
    now: SystemTime,
) -> Result<()> {
    let skipped_active = if !args.include_active {
        reports
            .iter()
            .filter(|r| {
                !r.artifacts.is_empty()
                    && r.total_size_bytes >= args.min_size.as_u64()
                    && r.has_live_active_signal()
            })
            .count()
    } else {
        0
    };

    reports.retain(|report| matches_clean_filters(report, args, now));
    let targets = plan_delete_targets(reports.iter().map(|report| (report, true)));

    if !args.json {
        print_scan_report(plan, &reports, now);
        if skipped_active > 0 {
            eprintln!(
                "Note: skipped {skipped_active} active workspace(s) (pass --include-active to include them)."
            );
        }
    }

    if targets.is_empty() {
        if args.json {
            let payload = JsonCleanReport {
                dry_run: args.dry_run,
                planned_dirs: 0,
                planned_bytes: 0,
                deleted_dirs: 0,
                deleted_bytes: 0,
                skipped_dirs: 0,
                disk_free_delta_bytes: None,
                macos_local_snapshots: None,
                errors: Vec::new(),
                scan: build_json_scan_report(plan, &reports, now),
            };
            write_json_stdout(&payload)?;
        } else {
            println!("Nothing to clean for the current filters.");
        }
        return Ok(());
    }

    let planned_bytes: u64 = targets.iter().map(|target| target.planned_bytes).sum();

    if !args.json {
        println!(
            "Plan: delete {} artifact dirs from {} repos ({}){}",
            targets.len(),
            reports.len(),
            format_bytes(planned_bytes),
            if args.dry_run { " [dry-run]" } else { "" }
        );
    }

    if !args.dry_run && !args.yes {
        if !io::stdin().is_terminal() {
            anyhow::bail!(
                "confirmation requires a terminal; use --yes to delete or --dry-run to preview"
            );
        }
        print!("Delete these directories? [y/N] ");
        io::stdout().flush()?;
        let mut answer = String::new();
        io::stdin().read_line(&mut answer)?;
        if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            println!("Canceled. Nothing deleted.");
            return Ok(());
        }
    }

    let summary = execute_delete_with_progress(&targets, args.dry_run, || false, |_| {});

    if args.json {
        let payload = JsonCleanReport {
            dry_run: args.dry_run,
            planned_dirs: summary.planned_paths,
            planned_bytes: summary.planned_bytes,
            deleted_dirs: summary.deleted_paths,
            deleted_bytes: summary.deleted_bytes,
            skipped_dirs: summary.skipped_paths,
            disk_free_delta_bytes: summary.disk_free_delta_bytes,
            macos_local_snapshots: summary.macos_local_snapshots,
            errors: summary
                .errors
                .iter()
                .map(|(path, err)| JsonCleanError {
                    path: path.display().to_string(),
                    error: format!("{err:#}"),
                })
                .collect(),
            scan: build_json_scan_report(plan, &reports, now),
        };
        write_json_stdout(&payload)?;
    } else if args.dry_run {
        println!(
            "Dry run complete. Nothing deleted. Skipped: {}",
            summary.skipped_paths
        );
    } else {
        println!(
            "Deleted: {} dirs ({})  Skipped: {}  Errors: {}",
            summary.deleted_paths,
            format_bytes(summary.deleted_bytes),
            summary.skipped_paths,
            summary.errors.len()
        );
        if let Some(delta) = summary.disk_free_delta_bytes {
            let sign = if delta >= 0 { "+" } else { "-" };
            println!(
                "Volume free space delta: {sign}{}",
                format_bytes(delta.unsigned_abs())
            );
        }
        if let Some(count) = summary.macos_local_snapshots {
            println!(
                "Note: detected {count} macOS Time Machine local snapshot(s) that may still hold reclaimed blocks. Run `tmutil thinlocalsnapshots / 999999999999 4` to reclaim immediately."
            );
        }
        if summary.deleted_node_modules_bytes >= 500 * 1024 * 1024 {
            println!(
                "Tip: if you use pnpm, run `pnpm store prune` to reclaim unreferenced global store packages."
            );
        }
        for (path, err) in &summary.errors {
            eprintln!("error: {}: {err:#}", path.display());
        }
    }

    if !summary.errors.is_empty() {
        anyhow::bail!("cleanup encountered {} error(s)", summary.errors.len());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{report::ArtifactRecord, scan::DirStats, sources::SourceKind};
    use std::time::Duration;

    #[test]
    fn cleanup_age_filter_handles_boundary_missing_and_future_times() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(200 * 86_400);
        let args = CleanArgs {
            min_size: ByteSize(1),
            older_than: 180,
            dry_run: true,
            yes: false,
            include_active: false,
            json: false,
        };
        let mut report = RepoReport {
            source: SourceKind::Root,
            source_root: PathBuf::from("."),
            repo_root: PathBuf::from("repo"),
            head: None,
            artifacts: vec![ArtifactRecord {
                path: PathBuf::from("repo/target"),
                stats: DirStats::default(),
            }],
            total_size_bytes: 1,
            newest_mtime: None,
            active_reasons: vec![],
            require_owner_uid: false,
        };
        for (mtime, expected) in [
            (None, false),
            (Some(now + Duration::from_secs(1)), false),
            (Some(now - Duration::from_secs(180 * 86_400 - 1)), false),
            (Some(now - Duration::from_secs(180 * 86_400)), true),
        ] {
            report.newest_mtime = mtime;
            assert_eq!(matches_clean_filters(&report, &args, now), expected);
        }
        report.newest_mtime = None;
        assert!(matches_clean_filters(
            &report,
            &CleanArgs {
                older_than: 0,
                ..args
            },
            now
        ));
    }

    #[test]
    fn default_artifacts_exclude_stateful_or_user_managed_dirs() {
        for name in [
            ".terraform",
            ".direnv",
            ".vercel",
            ".serverless",
            ".wrangler",
            ".claude",
            ".codex",
            ".cursor",
            ".gemini",
            ".cache",
            "public",
            "packages",
            "bin",
            "vendor",
            "bazel-out",
            "bazel-bin",
            "env",
            "ENV",
            "tmp",
            "temp",
        ] {
            assert!(
                !DEFAULT_ARTIFACT_DIR_NAMES.contains(&name),
                "default artifacts must not include {name} because it may contain local state, secrets, or user-managed data"
            );
        }
    }
}
