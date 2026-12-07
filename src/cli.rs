use std::{
    collections::{BTreeMap, HashSet},
    ffi::OsString,
    io::{self, IsTerminal, Write},
    path::PathBuf,
    str::FromStr,
    time::SystemTime,
};

use anyhow::{Context, Result, anyhow};
use clap::{Args, Parser, Subcommand, ValueEnum};
use serde::Serialize;

use crate::{
    activity::{ActiveContext, available_disk_bytes, macos_local_snapshots_count},
    clean::{execute_delete_with_progress, plan_delete_targets},
    format::{display_tilde_path, format_bytes, render_proportional_bar},
    report::{
        JsonCleanError, JsonCleanReport, PrintOptions, RepoReport, ReportSort,
        build_json_scan_report, collect_reports, print_scan_report, sort_reports, source_ansi,
    },
    scan::ArtifactMatcher,
    sources::{ScanPlan, SourceKind, build_scan_plan},
    tui::TuiOptions,
    update::{UpdateOptions, run_update},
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
#[command(name = "offcut", version)]
#[command(
    about = "Reclaim gitignored build artifacts across cwd, AI agent worktrees, and temp dirs."
)]
pub struct Cli {
    #[command(flatten)]
    common: CommonArgs,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
enum ColorChoice {
    Auto,
    Always,
    Never,
}

impl ColorChoice {
    fn enabled_for_stdout(self) -> bool {
        match self {
            Self::Always => true,
            Self::Never => false,
            Self::Auto => io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none(),
        }
    }
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
enum SortArg {
    Size,
    Age,
    Source,
}

impl From<SortArg> for ReportSort {
    fn from(value: SortArg) -> Self {
        match value {
            SortArg::Size => ReportSort::Size,
            SortArg::Age => ReportSort::Age,
            SortArg::Source => ReportSort::Source,
        }
    }
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
enum CleanPreset {
    /// Non-active agent worktrees and /tmp repos older than 1 day.
    Ephemeral1d,
    /// Non-active agent worktrees and /tmp repos older than 7 days.
    Ephemeral7d,
    /// Non-active repos across all sources older than 30 days.
    Old30d,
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

    /// Rayon worker threads for scanning and deletion (default: auto).
    #[arg(long, global = true, value_name = "N")]
    threads: Option<usize>,

    /// Additional artifact dir name or simple prefix*/\*suffix pattern (repeatable).
    #[arg(long = "artifact", global = true, value_name = "NAME")]
    artifacts: Vec<String>,

    #[arg(long, global = true)]
    no_default_artifacts: bool,

    /// Color output mode for CLI reports.
    #[arg(long, global = true, value_enum, default_value_t = ColorChoice::Auto)]
    color: ColorChoice,
}

#[derive(Subcommand, Debug, Clone)]
enum Command {
    /// Print a scan report without deleting anything.
    Scan(ScanArgs),

    /// Scan, preview, and delete artifacts from matching repos without a TUI.
    Clean(CleanArgs),

    /// Launch the interactive TUI (default when no subcommand is given).
    Tui(TuiArgs),

    /// Show discovered scan roots, disk free space, and environment diagnostics.
    Roots(RootsArgs),

    /// Check for updates and self-update the offcut binary from GitHub Releases.
    Update(UpdateArgs),
}

#[derive(Args, Debug, Clone)]
struct UpdateArgs {
    /// Only check whether a newer release is available without installing it.
    #[arg(long)]
    check: bool,

    /// Install a specific release version (e.g. 0.4.0 or v0.4.0).
    #[arg(long, value_name = "VERSION")]
    version: Option<String>,

    /// Reinstall even if the current binary is already up to date.
    #[arg(long)]
    force: bool,

    /// Output machine-readable JSON to stdout.
    #[arg(long)]
    json: bool,
}

#[derive(Args, Debug, Clone)]
struct RootsArgs {
    /// Output machine-readable JSON to stdout.
    #[arg(long)]
    json: bool,
}

#[derive(Args, Debug, Clone)]
struct ScanArgs {
    /// Output machine-readable JSON to stdout (suitable for AI agents and scripts).
    #[arg(long)]
    json: bool,

    /// Minimum total artifact size per repo to include in the report.
    #[arg(long, default_value = "0B")]
    min_size: ByteSize,

    /// Only include repos whose newest artifact modification is at least N days old.
    #[arg(long, value_name = "DAYS")]
    older_than: Option<u64>,

    /// Sort order for displayed repos.
    #[arg(long, value_enum, default_value_t = SortArg::Size)]
    sort: SortArg,

    /// Show only the top N repos after sorting.
    #[arg(short = 'n', long, value_name = "N")]
    top: Option<usize>,

    /// Print only the per-source summary table and top 10 biggest repos.
    #[arg(long)]
    summary: bool,

    /// Only show repos marked as active.
    #[arg(long, conflicts_with = "exclude_active")]
    active_only: bool,

    /// Hide repos marked as active.
    #[arg(long)]
    exclude_active: bool,
}

#[derive(Args, Debug, Clone)]
struct CleanArgs {
    /// Minimum total artifact size per repo.
    #[arg(long, default_value = "1MiB")]
    min_size: ByteSize,

    /// Minimum age in days of the newest artifact modification per repo (0 disables age filtering).
    #[arg(long, default_value_t = 180)]
    older_than: u64,

    /// Built-in cleanup preset (overrides --older-than and source ephemerality filter).
    #[arg(long, value_enum)]
    preset: Option<CleanPreset>,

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
    let use_color = cli.common.color.enabled_for_stdout();

    let command = cli.command.unwrap_or_else(|| {
        Command::Tui(TuiArgs {
            min_size: ByteSize::from_str("1MiB").unwrap_or(ByteSize(1024 * 1024)),
            dry_run: false,
        })
    });

    if let Command::Update(args) = command {
        return run_update(&UpdateOptions {
            check_only: args.check,
            target_version: args.version,
            force: args.force,
            json: args.json,
            use_color,
        });
    }

    if let Command::Roots(args) = command {
        return run_roots(&plan, args.json, use_color);
    }

    let matcher = build_artifact_matcher(&cli.common)?;

    match command {
        Command::Scan(args) => {
            let run_scan = || -> Result<()> {
                let now = SystemTime::now();
                let active_ctx = ActiveContext::capture();
                let mut reports = collect_reports(&plan, &matcher, &active_ctx, now, !args.json);

                if args.min_size.as_u64() > 0 {
                    reports.retain(|r| r.total_size_bytes >= args.min_size.as_u64());
                }
                if let Some(days) = args.older_than {
                    reports.retain(|r| {
                        r.newest_mtime
                            .and_then(|m| now.duration_since(m).ok())
                            .is_some_and(|age| age.as_secs() / 86_400 >= days)
                    });
                }
                if args.active_only {
                    reports.retain(|r| r.is_active());
                } else if args.exclude_active {
                    reports.retain(|r| !r.is_active());
                }

                sort_reports(&mut reports, args.sort.into());

                if args.json {
                    let slice = match args.top {
                        Some(n) => &reports[..reports.len().min(n)],
                        None => &reports,
                    };
                    let json = build_json_scan_report(&plan, slice, now);
                    write_json_stdout(&json)?;
                } else {
                    print_scan_report(
                        &plan,
                        &reports,
                        now,
                        &PrintOptions {
                            use_color,
                            summary_only: args.summary,
                            top: args.top,
                        },
                    );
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
                let reports = collect_reports(&plan, &matcher, &active_ctx, now, !args.json);
                run_clean(&plan, reports, &args, now, use_color, cli.common.threads)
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
        Command::Roots(_) | Command::Update(_) => unreachable!(),
    }
}

#[derive(Serialize)]
struct JsonRootsInfo {
    roots: Vec<JsonRootDetail>,
    reverse_discover_worktrees: bool,
    volume_free_bytes: Option<u64>,
    macos_local_snapshots: Option<usize>,
}

#[derive(Serialize)]
struct JsonRootDetail {
    source: SourceKind,
    path: String,
    owner_uid_filtered: bool,
}

fn run_roots(plan: &ScanPlan, json: bool, use_color: bool) -> Result<()> {
    let cwd = std::env::current_dir().ok();
    let free = cwd.as_deref().and_then(available_disk_bytes);
    let snapshots = macos_local_snapshots_count();

    if json {
        let info = JsonRootsInfo {
            roots: plan
                .attribution_roots
                .iter()
                .map(|r| JsonRootDetail {
                    source: r.kind,
                    path: r.path.display().to_string(),
                    owner_uid_filtered: r.require_owner_uid,
                })
                .collect(),
            reverse_discover_worktrees: plan.reverse_discover_worktrees,
            volume_free_bytes: free,
            macos_local_snapshots: snapshots,
        };
        return write_json_stdout(&info);
    }

    let reset = if use_color { "\x1b[0m" } else { "" };
    let bold = if use_color { "\x1b[1m" } else { "" };
    let dim = if use_color { "\x1b[2m" } else { "" };
    let yellow = if use_color { "\x1b[1;93m" } else { "" };

    let mut out = io::BufWriter::new(io::stdout().lock());
    let _ = writeln!(
        out,
        "{bold}Discovered scan roots ({}):{reset}",
        plan.attribution_roots.len()
    );
    for root in &plan.attribution_roots {
        let color = if use_color {
            source_ansi(root.kind)
        } else {
            ""
        };
        let guard = if root.require_owner_uid {
            format!(" {dim}(owner-uid only){reset}")
        } else {
            String::new()
        };
        let _ = writeln!(
            out,
            "  {color}[{:<9}]{reset} {}{guard}",
            root.kind.as_str(),
            display_tilde_path(&root.path)
        );
    }
    let _ = writeln!(out);
    if plan.reverse_discover_worktrees {
        let _ = writeln!(
            out,
            "{dim}Reverse worktree discovery: enabled (.git/worktrees/*/gitdir){reset}"
        );
    }
    if let Some(bytes) = free {
        let _ = writeln!(
            out,
            "{bold}Volume available space:{reset} {}",
            format_bytes(bytes)
        );
    }
    if let Some(count) = snapshots
        && count > 0
    {
        let _ = writeln!(
            out,
            "{yellow}macOS Time Machine local snapshots:{reset} {count} {dim}(may hold space from deleted files){reset}"
        );
    }
    let _ = out.flush();
    Ok(())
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

    if let Some(preset) = args.preset {
        if !args.include_active && report.is_active() {
            return false;
        }
        let (ephemeral_only, min_days) = match preset {
            CleanPreset::Ephemeral1d => (true, 1u64),
            CleanPreset::Ephemeral7d => (true, 7u64),
            CleanPreset::Old30d => (false, 30u64),
        };
        if ephemeral_only && !report.source.is_ephemeral() {
            return false;
        }
        return report
            .newest_mtime
            .and_then(|mtime| now.duration_since(mtime).ok())
            .is_some_and(|age| age.as_secs() / 86_400 >= min_days);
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
    use_color: bool,
    worker_threads: Option<usize>,
) -> Result<()> {
    let skipped_active = if !args.include_active {
        reports
            .iter()
            .filter(|r| {
                !r.artifacts.is_empty()
                    && r.total_size_bytes >= args.min_size.as_u64()
                    && if args.preset.is_some() {
                        r.is_active()
                    } else {
                        r.has_live_active_signal()
                    }
            })
            .count()
    } else {
        0
    };

    reports.retain(|report| matches_clean_filters(report, args, now));
    let targets = plan_delete_targets(reports.iter().map(|report| (report, true)));

    if !args.json {
        print_scan_report(
            plan,
            &reports,
            now,
            &PrintOptions {
                use_color,
                summary_only: false,
                top: None,
            },
        );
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
        let mut by_source: BTreeMap<SourceKind, (usize, usize, u64)> = BTreeMap::new();
        for report in &reports {
            let e = by_source.entry(report.source).or_default();
            e.0 += 1;
            e.1 += report.artifacts.len();
            e.2 = e.2.saturating_add(report.total_size_bytes);
        }
        if by_source.len() > 1 {
            println!("Plan breakdown by source:");
            for (source, (r, d, b)) in &by_source {
                let color = if use_color { source_ansi(*source) } else { "" };
                let reset = if use_color { "\x1b[0m" } else { "" };
                println!(
                    "  {color}[{:<9}]{reset} {:>3} repos, {:>4} dirs, {}",
                    source.as_str(),
                    r,
                    d,
                    format_bytes(*b)
                );
            }
        }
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

    let show_delete_bar = !args.json && !args.dry_run && io::stderr().is_terminal();
    let summary = execute_delete_with_progress(
        &targets,
        args.dry_run,
        worker_threads,
        || false,
        |progress| {
            if show_delete_bar {
                let bar =
                    render_proportional_bar(progress.processed as u64, progress.total as u64, 20);
                let mut err = io::stderr().lock();
                let _ = write!(
                    err,
                    "\r\x1b[2KCleaning [{bar}] {}/{}  reclaimed {}",
                    progress.processed,
                    progress.total,
                    format_bytes(progress.deleted_bytes)
                );
                let _ = err.flush();
            }
        },
    );
    if show_delete_bar {
        let mut err = io::stderr().lock();
        let _ = write!(err, "\r\x1b[2K");
        let _ = err.flush();
    }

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
                "Note: detected {count} macOS Time Machine local snapshot(s) that may still hold reclaimed blocks."
            );
            println!("Reclaim space now:");
            println!("  tmutil thinlocalsnapshots / 999999999999 4");
        }
        if summary.deleted_node_modules_bytes >= 500 * 1024 * 1024 {
            println!("Tip: if you use pnpm, reclaim unreferenced global store packages:");
            println!("  pnpm store prune");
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
    use crate::{
        activity::ActiveReason, report::ArtifactRecord, scan::DirStats, sources::SourceKind,
    };
    use std::time::Duration;

    #[test]
    fn cleanup_age_filter_handles_boundary_missing_and_future_times() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(200 * 86_400);
        let args = CleanArgs {
            min_size: ByteSize(1),
            older_than: 180,
            preset: None,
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
    fn preset_ephemeral_1d_filters_ephemeral_non_active_repos() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(100 * 86_400);
        let args = CleanArgs {
            min_size: ByteSize(1),
            older_than: 180,
            preset: Some(CleanPreset::Ephemeral1d),
            dry_run: true,
            yes: false,
            include_active: false,
            json: false,
        };
        let base = RepoReport {
            source: SourceKind::Gemini,
            source_root: PathBuf::from("/gemini"),
            repo_root: PathBuf::from("/gemini/wt1"),
            head: None,
            artifacts: vec![ArtifactRecord {
                path: PathBuf::from("/gemini/wt1/target"),
                stats: DirStats::default(),
            }],
            total_size_bytes: 1024,
            newest_mtime: Some(now - Duration::from_secs(2 * 86_400)),
            active_reasons: vec![],
            require_owner_uid: false,
        };

        assert!(matches_clean_filters(&base, &args, now));

        let mut cwd_repo = base.clone();
        cwd_repo.source = SourceKind::Cwd;
        assert!(!matches_clean_filters(&cwd_repo, &args, now));

        let mut active_repo = base.clone();
        active_repo.active_reasons = vec![ActiveReason::RunningProcess];
        assert!(!matches_clean_filters(&active_repo, &args, now));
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
