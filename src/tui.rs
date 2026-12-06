use std::{
    cmp::Ordering as CmpOrdering,
    collections::{BTreeMap, HashMap},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context, Result};
use crossterm::{
    cursor::{Hide, Show},
    event::{self, Event, KeyCode, KeyEvent, KeyModifiers},
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use ratatui::{
    Frame,
    backend::CrosstermBackend,
    layout::{Alignment, Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{
        Block, Borders, Cell, Clear, HighlightSpacing, Paragraph, Row, Table, TableState, Wrap,
    },
};
use rayon::prelude::*;

use crate::{
    activity::ActiveContext,
    clean::{
        DeleteProgress, DeleteSummary, DeleteTarget, execute_delete_with_progress,
        plan_delete_targets,
    },
    format::{
        display_rel_path, display_tilde_path, format_age_compact, format_bytes, middle_truncate,
    },
    report::{RepoReport, build_repo_report},
    scan::{ArtifactMatcher, DiscoveredCandidate, ShardedInodeSet, scan_plan_candidates},
    sources::{ScanPlan, SourceKind},
};

#[derive(Debug, Clone)]
pub struct TuiOptions {
    pub min_size_bytes: u64,
    pub dry_run: bool,
}

pub fn run(
    plan: ScanPlan,
    matcher: ArtifactMatcher,
    threads: Option<usize>,
    options: TuiOptions,
) -> Result<()> {
    let now = SystemTime::now();
    let active_ctx = ActiveContext::capture();
    let roots_count = plan.attribution_roots.len();

    let (tx, rx) = mpsc::channel::<AppEvent>();
    let scan_cancel = Arc::new(AtomicBool::new(false));
    let clean_cancel = Arc::new(AtomicBool::new(false));
    spawn_scan_worker(
        plan,
        matcher,
        active_ctx,
        now,
        threads,
        Arc::clone(&scan_cancel),
        tx.clone(),
    );

    let mut app = App::new(now, roots_count);
    let mut terminal = TerminalGuard::enter().context("failed to initialize terminal")?;

    loop {
        while let Ok(event) = rx.try_recv() {
            app.apply_event(&options, event);
        }

        terminal.draw(|frame| render(frame, &options, &mut app))?;

        if event::poll(Duration::from_millis(50)).context("failed to poll terminal events")? {
            let event = event::read().context("failed to read terminal event")?;
            if let Event::Key(key) = event
                && handle_key(&options, &scan_cancel, &clean_cancel, &tx, &mut app, key)?
            {
                break;
            }
        }
    }

    scan_cancel.store(true, Ordering::Relaxed);
    clean_cancel.store(true, Ordering::Relaxed);
    Ok(())
}

fn spawn_scan_worker(
    plan: ScanPlan,
    matcher: ArtifactMatcher,
    active_ctx: ActiveContext,
    now: SystemTime,
    threads: Option<usize>,
    cancel: Arc<AtomicBool>,
    tx: mpsc::Sender<AppEvent>,
) {
    thread::spawn(move || {
        let run = || scan_worker(plan, matcher, active_ctx, now, cancel, tx);

        let result = match threads {
            Some(threads) => rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .build()
                .context("failed to build rayon thread pool")
                .and_then(|pool| pool.install(run)),
            None => run(),
        };

        if let Err(err) = result {
            eprintln!("scan worker error: {err:#}");
        }
    });
}

fn scan_worker(
    plan: ScanPlan,
    matcher: ArtifactMatcher,
    active_ctx: ActiveContext,
    now: SystemTime,
    cancel: Arc<AtomicBool>,
    tx: mpsc::Sender<AppEvent>,
) -> Result<()> {
    if cancel.load(Ordering::Relaxed) {
        return Ok(());
    }

    let candidates = scan_plan_candidates(&plan, &matcher);
    let mut by_repo: HashMap<PathBuf, Vec<DiscoveredCandidate>> = HashMap::new();
    for candidate in candidates {
        by_repo
            .entry(candidate.repo_root.clone())
            .or_default()
            .push(candidate);
    }

    let total_repos = by_repo.len();
    let _ = tx.send(AppEvent::Scan(ScanEvent::ReposTotal { total: total_repos }));
    if total_repos == 0 {
        let _ = tx.send(AppEvent::Scan(ScanEvent::Finished));
        return Ok(());
    }

    let processed = AtomicUsize::new(0);
    let seen_inodes = Arc::new(ShardedInodeSet::new());
    let repo_batches: Vec<(PathBuf, Vec<DiscoveredCandidate>)> = by_repo.into_iter().collect();

    repo_batches
        .into_par_iter()
        .for_each(|(repo_root, repo_candidates)| {
            if cancel.load(Ordering::Relaxed) {
                return;
            }

            if let Some(report) = build_repo_report(
                repo_root,
                repo_candidates,
                &plan,
                &matcher,
                &active_ctx,
                &seen_inodes,
                now,
            ) {
                let _ = tx.send(AppEvent::Scan(ScanEvent::RepoFound { report }));
            }

            let processed_count = processed.fetch_add(1, Ordering::Relaxed) + 1;
            if processed_count == total_repos || processed_count.is_multiple_of(8) {
                let _ = tx.send(AppEvent::Scan(ScanEvent::RepoProcessed {
                    processed: processed_count,
                }));
            }
        });

    let _ = tx.send(AppEvent::Scan(ScanEvent::RepoProcessed {
        processed: total_repos,
    }));
    let _ = tx.send(AppEvent::Scan(ScanEvent::Finished));
    Ok(())
}

#[derive(Debug)]
enum AppEvent {
    Scan(ScanEvent),
    Clean(CleanEvent),
}

#[derive(Debug)]
enum ScanEvent {
    ReposTotal { total: usize },
    RepoProcessed { processed: usize },
    RepoFound { report: RepoReport },
    Finished,
}

#[derive(Debug)]
enum CleanEvent {
    Progress {
        progress: DeleteProgress,
        current: DeleteTarget,
    },
    Finished {
        summary: DeleteSummary,
        canceled: bool,
    },
}

#[derive(Debug)]
struct App {
    now: SystemTime,
    roots_count: usize,

    sort_mode: SortMode,
    sort_frozen: bool,
    unsorted_arrivals: usize,
    scope_filter: Option<SourceKind>,

    items: Vec<RepoItem>,
    table_state: TableState,

    screen: Screen,
    result_lines: Vec<String>,
    status_notice: Option<String>,

    scan_started_at: Instant,
    scan_elapsed_final: Option<Duration>,
    scan_total: Option<usize>,
    scan_processed: usize,
    scan_done: bool,
    artifacts_found: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SortMode {
    Size,
    Age,
    Source,
}

impl SortMode {
    fn next(self) -> Self {
        match self {
            Self::Size => Self::Age,
            Self::Age => Self::Source,
            Self::Source => Self::Size,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Size => "size",
            Self::Age => "age",
            Self::Source => "source",
        }
    }
}

impl App {
    fn new(now: SystemTime, roots_count: usize) -> Self {
        let mut table_state = TableState::default();
        table_state.select(None);

        Self {
            now,
            roots_count,
            sort_mode: SortMode::Size,
            sort_frozen: false,
            unsorted_arrivals: 0,
            scope_filter: None,
            items: Vec::new(),
            table_state,
            screen: Screen::Main,
            result_lines: Vec::new(),
            status_notice: None,
            scan_started_at: Instant::now(),
            scan_elapsed_final: None,
            scan_total: None,
            scan_processed: 0,
            scan_done: false,
            artifacts_found: 0,
        }
    }

    fn toggle_sort_mode(&mut self, options: &TuiOptions) {
        self.sort_mode = self.sort_mode.next();
        self.sort_frozen = false;
        self.unsorted_arrivals = 0;
        self.status_notice = None;
        self.sort_keep_cursor(options);
    }

    fn resort_now(&mut self, options: &TuiOptions) {
        self.sort_frozen = false;
        self.unsorted_arrivals = 0;
        self.status_notice = None;
        self.sort_keep_cursor(options);
    }

    fn mark_user_interacted(&mut self) {
        if !self.scan_done {
            self.sort_frozen = true;
        }
    }

    fn apply_event(&mut self, options: &TuiOptions, event: AppEvent) {
        match event {
            AppEvent::Scan(event) => self.apply_scan_event(options, event),
            AppEvent::Clean(event) => self.apply_clean_event(options, event),
        }
    }

    fn apply_scan_event(&mut self, options: &TuiOptions, event: ScanEvent) {
        match event {
            ScanEvent::ReposTotal { total } => {
                self.scan_total = Some(total);
                self.scan_processed = 0;
                self.scan_elapsed_final = None;
            }
            ScanEvent::RepoProcessed { processed } => {
                self.scan_processed = processed;
            }
            ScanEvent::RepoFound { report } => {
                self.artifacts_found += report.artifacts.len();
                self.insert_repo(options, report);
            }
            ScanEvent::Finished => {
                self.scan_done = true;
                self.scan_elapsed_final = Some(self.scan_started_at.elapsed());
                if let Some(total) = self.scan_total {
                    self.scan_processed = total;
                }
            }
        }
    }

    fn apply_clean_event(&mut self, options: &TuiOptions, event: CleanEvent) {
        match event {
            CleanEvent::Progress { progress, current } => {
                let Screen::Cleaning(cleaning) = &mut self.screen else {
                    return;
                };

                cleaning.processed = progress.processed;
                cleaning.total = progress.total;
                cleaning.deleted_paths = progress.deleted_paths;
                cleaning.deleted_bytes = progress.deleted_bytes;
                cleaning.skipped_paths = progress.skipped_paths;
                cleaning.error_count = progress.error_count;
                cleaning.current = Some(format!(
                    "[{}] {}",
                    current.source.as_str(),
                    display_tilde_path(&current.path)
                ));
            }
            CleanEvent::Finished { summary, canceled } => {
                self.screen = Screen::Result;
                self.result_lines = format_delete_summary(&summary, options.dry_run, canceled);
            }
        }
    }

    fn insert_repo(&mut self, options: &TuiOptions, report: RepoReport) {
        if self
            .items
            .iter()
            .any(|item| item.report.repo_root == report.repo_root)
        {
            return;
        }

        let location_short = format_repo_location(&report);
        self.items.push(RepoItem {
            report,
            selected: false, // Default 0 auto-selected (user uses presets 1/2/3 or Space/a).
            location_short,
        });

        if self.sort_frozen {
            self.unsorted_arrivals += 1;
            self.ensure_selection_valid(options);
        } else {
            self.sort_keep_cursor(options);
            self.ensure_selection_valid(options);
        }
    }

    fn sort_keep_cursor(&mut self, options: &TuiOptions) {
        let current_repo_root = self.selected_repo_root(options);

        match self.sort_mode {
            SortMode::Size => {
                self.items.sort_by(|a, b| {
                    b.report
                        .total_size_bytes
                        .cmp(&a.report.total_size_bytes)
                        .then_with(|| cmp_time_key(a.report.newest_mtime, b.report.newest_mtime))
                        .then_with(|| a.report.repo_root.cmp(&b.report.repo_root))
                });
            }
            SortMode::Age => {
                self.items.sort_by(|a, b| {
                    cmp_time_key(a.report.newest_mtime, b.report.newest_mtime)
                        .then_with(|| b.report.total_size_bytes.cmp(&a.report.total_size_bytes))
                        .then_with(|| a.report.repo_root.cmp(&b.report.repo_root))
                });
            }
            SortMode::Source => {
                self.items.sort_by(|a, b| {
                    a.report
                        .source
                        .cmp(&b.report.source)
                        .then_with(|| b.report.total_size_bytes.cmp(&a.report.total_size_bytes))
                        .then_with(|| a.report.repo_root.cmp(&b.report.repo_root))
                });
            }
        }

        self.restore_selection(options, current_repo_root);
    }

    fn available_scopes(&self, options: &TuiOptions) -> Vec<Option<SourceKind>> {
        let mut by_source: BTreeMap<SourceKind, u64> = BTreeMap::new();
        for item in &self.items {
            if is_size_visible(&item.report, options) {
                *by_source.entry(item.report.source).or_default() += item.report.total_size_bytes;
            }
        }
        let mut ordered: Vec<(SourceKind, u64)> = by_source.into_iter().collect();
        ordered.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

        let mut scopes = Vec::with_capacity(ordered.len() + 1);
        scopes.push(None); // All
        for (source, _) in ordered {
            scopes.push(Some(source));
        }
        scopes
    }

    fn cycle_scope(&mut self, options: &TuiOptions, delta: isize) {
        self.mark_user_interacted();
        let scopes = self.available_scopes(options);
        if scopes.len() <= 1 {
            self.scope_filter = None;
            return;
        }
        let current_idx = scopes
            .iter()
            .position(|s| *s == self.scope_filter)
            .unwrap_or(0) as isize;
        let len = scopes.len() as isize;
        let next_idx = ((current_idx + delta) % len + len) % len;
        self.scope_filter = scopes[next_idx as usize];
        self.status_notice = None;
        self.ensure_selection_valid(options);
    }

    fn is_row_visible(&self, report: &RepoReport, options: &TuiOptions) -> bool {
        if !is_size_visible(report, options) {
            return false;
        }
        match self.scope_filter {
            None => true,
            Some(source) => report.source == source,
        }
    }

    fn visible_indices(&self, options: &TuiOptions) -> Vec<usize> {
        self.items
            .iter()
            .enumerate()
            .filter(|(_, item)| self.is_row_visible(&item.report, options))
            .map(|(idx, _)| idx)
            .collect()
    }

    fn ensure_selection_valid(&mut self, options: &TuiOptions) {
        let visible_len = self.visible_indices(options).len();
        if visible_len == 0 {
            self.table_state.select(None);
            return;
        }
        let selected = self.table_state.selected();
        if selected.is_some_and(|idx| idx < visible_len) {
            return;
        }
        self.table_state.select(Some(0));
    }

    fn restore_selection(&mut self, options: &TuiOptions, repo_root: Option<PathBuf>) {
        let visible = self.visible_indices(options);
        if visible.is_empty() {
            self.table_state.select(None);
            return;
        }
        if let Some(repo_root) = repo_root {
            for (row, idx) in visible.iter().enumerate() {
                if self.items[*idx].report.repo_root == repo_root {
                    self.table_state.select(Some(row));
                    return;
                }
            }
        }
        self.table_state.select(Some(0));
    }

    fn selected_repo_root(&self, options: &TuiOptions) -> Option<PathBuf> {
        self.highlighted_item(options)
            .map(|item| item.report.repo_root.clone())
    }

    fn highlighted_item(&self, options: &TuiOptions) -> Option<&RepoItem> {
        let selected_row = self.table_state.selected()?;
        let visible = self.visible_indices(options);
        let idx = *visible.get(selected_row)?;
        self.items.get(idx)
    }

    fn move_cursor_by(&mut self, options: &TuiOptions, delta: isize) {
        self.mark_user_interacted();
        let visible_len = self.visible_indices(options).len();
        if visible_len == 0 {
            self.table_state.select(None);
            return;
        }
        let current = self.table_state.selected().unwrap_or(0) as isize;
        let max = (visible_len - 1) as isize;
        let next = (current + delta).clamp(0, max) as usize;
        self.table_state.select(Some(next));
    }

    fn toggle_current(&mut self, options: &TuiOptions) {
        self.mark_user_interacted();
        let Some(selected_row) = self.table_state.selected() else {
            return;
        };
        let visible = self.visible_indices(options);
        if let Some(&idx) = visible.get(selected_row) {
            self.items[idx].selected = !self.items[idx].selected;
            self.status_notice = None;
        }
    }

    fn select_visible(&mut self, options: &TuiOptions, value: bool) {
        self.mark_user_interacted();
        let visible = self.visible_indices(options);
        let mut changed = 0usize;
        let mut skipped_active = 0usize;

        for idx in visible {
            if value && self.items[idx].report.is_active() {
                skipped_active += 1;
                continue;
            }
            self.items[idx].selected = value;
            changed += 1;
        }

        if value {
            self.status_notice = Some(if skipped_active > 0 {
                format!(
                    "Selected {changed} repo(s) in view (skipped {skipped_active} active; press Space to toggle manually)"
                )
            } else {
                format!("Selected {changed} repo(s) in view")
            });
        } else {
            self.status_notice = Some(format!("Cleared selection for {changed} repo(s) in view"));
        }
    }

    fn apply_preset(&mut self, options: &TuiOptions, preset: SelectionPreset) {
        self.mark_user_interacted();
        let visible = self.visible_indices(options);
        let mut matched = 0usize;
        let mut skipped_active = 0usize;

        for idx in &visible {
            self.items[*idx].selected = false;
        }

        for idx in visible {
            let report = &self.items[idx].report;
            let source_ok = match preset {
                SelectionPreset::Ephemeral1d | SelectionPreset::Ephemeral7d => {
                    report.source.is_ephemeral()
                }
                SelectionPreset::Any180d => true,
            };
            if !source_ok {
                continue;
            }

            let min_days = preset.min_days();
            let age_ok = repo_age_days(report, self.now).is_some_and(|d| d >= min_days);
            if !age_ok {
                continue;
            }

            if report.is_active() {
                skipped_active += 1;
                continue;
            }

            self.items[idx].selected = true;
            matched += 1;
        }

        self.status_notice = Some(if skipped_active > 0 {
            format!(
                "Preset [{}]: selected {matched} repo(s) (skipped {skipped_active} active)",
                preset.label()
            )
        } else {
            format!("Preset [{}]: selected {matched} repo(s)", preset.label())
        });
    }
}

#[derive(Debug, Clone, Copy)]
enum SelectionPreset {
    Ephemeral1d,
    Ephemeral7d,
    Any180d,
}

impl SelectionPreset {
    fn min_days(self) -> u64 {
        match self {
            Self::Ephemeral1d => 1,
            Self::Ephemeral7d => 7,
            Self::Any180d => 180,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Ephemeral1d => ">1d agent/tmp",
            Self::Ephemeral7d => ">7d agent/tmp",
            Self::Any180d => ">180d all",
        }
    }
}

#[derive(Debug)]
struct RepoItem {
    report: RepoReport,
    selected: bool,
    location_short: String,
}

#[derive(Debug)]
enum Screen {
    Main,
    Confirm(ConfirmData),
    Cleaning(CleaningData),
    Result,
}

#[derive(Debug, Clone, Copy)]
enum ScreenKind {
    Main,
    Confirm,
    Cleaning,
    Result,
}

#[derive(Debug)]
struct ConfirmData {
    targets: Vec<DeleteTarget>,
    selected_repos: usize,
    planned_dirs: usize,
    planned_bytes: u64,
    by_source: Vec<(SourceKind, usize, usize, u64)>, // (source, repos, dirs, bytes)
    active_selected: usize,
    cwd_selected: usize,
}

#[derive(Debug)]
struct CleaningData {
    total: usize,
    planned_bytes: u64,
    processed: usize,
    deleted_paths: usize,
    deleted_bytes: u64,
    skipped_paths: usize,
    error_count: usize,
    current: Option<String>,
    started_at: Instant,
    cancel_requested: bool,
}

fn handle_key(
    options: &TuiOptions,
    scan_cancel: &Arc<AtomicBool>,
    clean_cancel: &Arc<AtomicBool>,
    tx: &mpsc::Sender<AppEvent>,
    app: &mut App,
    key: KeyEvent,
) -> Result<bool> {
    let screen_kind = match &app.screen {
        Screen::Main => ScreenKind::Main,
        Screen::Confirm(_) => ScreenKind::Confirm,
        Screen::Cleaning(_) => ScreenKind::Cleaning,
        Screen::Result => ScreenKind::Result,
    };

    if matches!(
        key,
        KeyEvent {
            code: KeyCode::Char('c'),
            modifiers: KeyModifiers::CONTROL,
            ..
        }
    ) {
        if matches!(screen_kind, ScreenKind::Cleaning) {
            clean_cancel.store(true, Ordering::Relaxed);
            if let Screen::Cleaning(cleaning) = &mut app.screen {
                cleaning.cancel_requested = true;
            }
            return Ok(false);
        }
        return Ok(true);
    }

    match screen_kind {
        ScreenKind::Main => handle_key_main(options, app, key),
        ScreenKind::Confirm => handle_key_confirm(options, scan_cancel, clean_cancel, tx, app, key),
        ScreenKind::Cleaning => handle_key_cleaning(clean_cancel, app, key),
        ScreenKind::Result => Ok(true),
    }
}

fn handle_key_main(options: &TuiOptions, app: &mut App, key: KeyEvent) -> Result<bool> {
    match key.code {
        KeyCode::Char('q') | KeyCode::Esc => return Ok(true),
        KeyCode::Up | KeyCode::Char('k') => app.move_cursor_by(options, -1),
        KeyCode::Down | KeyCode::Char('j') => app.move_cursor_by(options, 1),
        KeyCode::PageUp => app.move_cursor_by(options, -10),
        KeyCode::PageDown => app.move_cursor_by(options, 10),
        KeyCode::Left | KeyCode::Char('h') => app.cycle_scope(options, -1),
        KeyCode::Right | KeyCode::Char('l') | KeyCode::Char('f') => app.cycle_scope(options, 1),
        KeyCode::Char(' ') => app.toggle_current(options),
        KeyCode::Char('1') => app.apply_preset(options, SelectionPreset::Ephemeral1d),
        KeyCode::Char('2') => app.apply_preset(options, SelectionPreset::Ephemeral7d),
        KeyCode::Char('3') => app.apply_preset(options, SelectionPreset::Any180d),
        KeyCode::Char('a') => app.select_visible(options, true),
        KeyCode::Char('n') => app.select_visible(options, false),
        KeyCode::Tab => app.toggle_sort_mode(options),
        KeyCode::Char('r') => app.resort_now(options),
        KeyCode::Enter => {
            let selected_items: Vec<&RepoItem> = app
                .items
                .iter()
                .filter(|item| item.selected && is_size_visible(&item.report, options))
                .collect();

            let targets =
                plan_delete_targets(selected_items.iter().map(|item| (&item.report, true)));

            if targets.is_empty() {
                app.status_notice = Some(
                    "Nothing selected. Press Space, 1 (>1d), 2 (>7d), 3 (>180d), or a (all)."
                        .to_string(),
                );
                return Ok(false);
            }

            let mut by_source_map: BTreeMap<SourceKind, (usize, usize, u64)> = BTreeMap::new();
            let mut active_selected = 0usize;
            let mut cwd_selected = 0usize;
            for item in &selected_items {
                let entry = by_source_map.entry(item.report.source).or_default();
                entry.0 += 1;
                entry.1 += item.report.artifacts.len();
                entry.2 = entry.2.saturating_add(item.report.total_size_bytes);
                if item.report.is_active() {
                    active_selected += 1;
                }
                if matches!(item.report.source, SourceKind::Cwd | SourceKind::Root) {
                    cwd_selected += 1;
                }
            }
            let mut by_source: Vec<(SourceKind, usize, usize, u64)> = by_source_map
                .into_iter()
                .map(|(s, (r, d, b))| (s, r, d, b))
                .collect();
            by_source.sort_by(|a, b| b.3.cmp(&a.3));

            let planned_dirs = targets.len();
            let planned_bytes = targets.iter().map(|t| t.planned_bytes).sum::<u64>();

            app.screen = Screen::Confirm(ConfirmData {
                targets,
                selected_repos: selected_items.len(),
                planned_dirs,
                planned_bytes,
                by_source,
                active_selected,
                cwd_selected,
            });
        }
        _ => {}
    }

    Ok(false)
}

fn handle_key_confirm(
    options: &TuiOptions,
    scan_cancel: &Arc<AtomicBool>,
    clean_cancel: &Arc<AtomicBool>,
    tx: &mpsc::Sender<AppEvent>,
    app: &mut App,
    key: KeyEvent,
) -> Result<bool> {
    let targets = match &app.screen {
        Screen::Confirm(confirm) => confirm.targets.clone(),
        _ => return Ok(false),
    };

    match key.code {
        KeyCode::Char('y') | KeyCode::Char('Y') => {
            scan_cancel.store(true, Ordering::Relaxed);
            clean_cancel.store(false, Ordering::Relaxed);
            spawn_clean_worker(
                targets.clone(),
                options.dry_run,
                Arc::clone(clean_cancel),
                tx.clone(),
            );

            let planned_bytes = targets.iter().map(|t| t.planned_bytes).sum::<u64>();
            let current = targets.first().map(|target| {
                format!(
                    "[{}] {}",
                    target.source.as_str(),
                    display_tilde_path(&target.path)
                )
            });
            app.screen = Screen::Cleaning(CleaningData {
                total: targets.len(),
                planned_bytes,
                processed: 0,
                deleted_paths: 0,
                deleted_bytes: 0,
                skipped_paths: 0,
                error_count: 0,
                current,
                started_at: Instant::now(),
                cancel_requested: false,
            });
            Ok(false)
        }
        KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('n') | KeyCode::Char('N') => {
            app.screen = Screen::Main;
            Ok(false)
        }
        _ => Ok(false),
    }
}

fn handle_key_cleaning(
    clean_cancel: &Arc<AtomicBool>,
    app: &mut App,
    key: KeyEvent,
) -> Result<bool> {
    match key.code {
        KeyCode::Char('q') | KeyCode::Esc => {
            clean_cancel.store(true, Ordering::Relaxed);
            if let Screen::Cleaning(cleaning) = &mut app.screen {
                cleaning.cancel_requested = true;
            }
        }
        _ => {}
    }

    Ok(false)
}

fn render(frame: &mut Frame, options: &TuiOptions, app: &mut App) {
    match &app.screen {
        Screen::Main => render_main(frame, options, app),
        Screen::Confirm(confirm) => render_confirm(frame, options, confirm),
        Screen::Cleaning(cleaning) => render_cleaning(frame, options, cleaning),
        Screen::Result => render_result(frame, app),
    }
}

fn render_main(frame: &mut Frame, options: &TuiOptions, app: &mut App) {
    let area = frame.area();
    let inspector_height = if area.height < 18 { 2 } else { 4 };
    let layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(4),
            Constraint::Length(inspector_height),
            Constraint::Length(3),
        ])
        .split(area);

    let (planned_dirs, reclaim_bytes, selected_repos) = summarize_selection(&app.items, options);
    let visible_indices = app.visible_indices(options);
    let dry_run_label = if options.dry_run { " DRY RUN" } else { "" };
    let freeze_label = if app.sort_frozen && app.unsorted_arrivals > 0 {
        format!("  (+{} new, 'r' to re-sort)", app.unsorted_arrivals)
    } else {
        String::new()
    };

    let header = Paragraph::new(Text::from(vec![
        Line::from(vec![
            Span::styled(
                "clean-my-code",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(format!(
                "  show>={}  sort={}  est. reclaim: {} ({} dirs / {} repos){}{}",
                format_bytes(options.min_size_bytes),
                app.sort_mode.label(),
                format_bytes(reclaim_bytes),
                planned_dirs,
                selected_repos,
                dry_run_label,
                freeze_label
            )),
        ]),
        render_scope_bar(app, options),
        Line::from(""),
    ]));
    frame.render_widget(header, layout[0]);

    if visible_indices.is_empty() {
        let threshold = format_bytes(options.min_size_bytes);
        let message = if app.scan_done {
            format!("No gitignored artifacts >= {threshold} found in current view.")
        } else {
            "Scanning...".to_string()
        };
        frame.render_widget(Paragraph::new(message), layout[1]);
        app.table_state.select(None);
    } else {
        app.ensure_selection_valid(options);

        // Fixed columns: Sel(3) + Size(10) + Age(6) + Source(9) + spacing(4) = 32.
        let loc_width = area.width.saturating_sub(34).max(16) as usize;
        let rows: Vec<Row<'static>> = visible_indices
            .iter()
            .map(|&idx| render_repo_row(&app.items[idx], app.now, loc_width))
            .collect();

        let (size_label, age_label, source_label) = match app.sort_mode {
            SortMode::Size => ("Size*", "Age", "Source"),
            SortMode::Age => ("Size", "Age*", "Source"),
            SortMode::Source => ("Size", "Age", "Source*"),
        };

        let table_header = Row::new(vec![
            Cell::from("Sel"),
            Cell::from(Text::from(size_label).alignment(Alignment::Right)),
            Cell::from(Text::from(age_label).alignment(Alignment::Right)),
            Cell::from(source_label),
            Cell::from("Location"),
        ])
        .style(
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        );

        let widths = [
            Constraint::Length(3),
            Constraint::Length(10),
            Constraint::Length(6),
            Constraint::Length(9),
            Constraint::Min(16),
        ];

        let table = Table::new(rows, widths)
            .header(table_header)
            .column_spacing(1)
            .highlight_spacing(HighlightSpacing::Never)
            .row_highlight_style(
                Style::default()
                    .bg(Color::DarkGray)
                    .add_modifier(Modifier::BOLD),
            );
        frame.render_stateful_widget(table, layout[1], &mut app.table_state);
    }

    render_inspector(frame, layout[2], options, app);

    let bottom_line = app
        .status_notice
        .clone()
        .unwrap_or_else(|| progress_line(app));
    let footer = Paragraph::new(Text::from(vec![help_line(), Line::from(bottom_line)]))
        .wrap(Wrap { trim: true });
    frame.render_widget(footer, layout[3]);
}

fn render_scope_bar(app: &App, options: &TuiOptions) -> Line<'static> {
    let mut totals: BTreeMap<SourceKind, u64> = BTreeMap::new();
    let mut grand_total = 0u64;
    for item in &app.items {
        if is_size_visible(&item.report, options) {
            grand_total = grand_total.saturating_add(item.report.total_size_bytes);
            *totals.entry(item.report.source).or_default() += item.report.total_size_bytes;
        }
    }

    let mut spans = vec![Span::styled(
        "Scopes: ",
        Style::default().fg(Color::DarkGray),
    )];

    let all_active = app.scope_filter.is_none();
    let all_label = format!("All {}", format_bytes(grand_total));
    spans.push(scope_chip(&all_label, all_active, Color::Cyan));
    spans.push(Span::raw("  "));

    let mut ordered: Vec<(SourceKind, u64)> = totals.into_iter().collect();
    ordered.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    for (source, bytes) in ordered {
        let is_active = app.scope_filter == Some(source);
        let label = format!("{} {}", source.as_str(), format_bytes(bytes));
        spans.push(scope_chip(&label, is_active, source_color(source)));
        spans.push(Span::raw("  "));
    }

    Line::from(spans)
}

fn scope_chip(label: &str, active: bool, color: Color) -> Span<'static> {
    if active {
        Span::styled(
            format!("[{label}]"),
            Style::default()
                .fg(Color::Black)
                .bg(color)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        Span::styled(label.to_string(), Style::default().fg(color))
    }
}

fn render_repo_row(item: &RepoItem, now: SystemTime, max_loc_chars: usize) -> Row<'static> {
    let checkbox = if item.selected { "[x]" } else { "[ ]" };
    let bytes = item.report.total_size_bytes;
    let size = format_bytes(bytes);
    let age = format_age_compact(item.report.newest_mtime, now);
    let source = item.report.source;

    let active_suffix = if item.report.is_active() {
        " [active]"
    } else {
        ""
    };
    let path_budget = max_loc_chars.saturating_sub(active_suffix.len()).max(10);
    let display_loc = middle_truncate(&item.location_short, path_budget);

    let loc_cell = if item.report.is_active() {
        Cell::from(Line::from(vec![
            Span::raw(display_loc),
            Span::styled(
                active_suffix.to_string(),
                Style::default()
                    .fg(Color::LightYellow)
                    .add_modifier(Modifier::BOLD),
            ),
        ]))
    } else {
        Cell::from(display_loc)
    };

    Row::new(vec![
        Cell::from(checkbox.to_string()),
        Cell::from(Text::from(size).alignment(Alignment::Right)).style(size_style(bytes)),
        Cell::from(Text::from(age).alignment(Alignment::Right)),
        Cell::from(source.as_str().to_string()).style(
            Style::default()
                .fg(source_color(source))
                .add_modifier(Modifier::BOLD),
        ),
        loc_cell,
    ])
}

fn render_inspector(frame: &mut Frame, area: Rect, options: &TuiOptions, app: &App) {
    let block = Block::default()
        .borders(Borders::TOP)
        .border_style(Style::default().fg(Color::DarkGray));

    let Some(item) = app.highlighted_item(options) else {
        frame.render_widget(Paragraph::new("No item highlighted.").block(block), area);
        return;
    };

    let full_path = display_tilde_path(&item.report.repo_root);
    let path_line = Line::from(vec![
        Span::styled("Path: ", Style::default().fg(Color::Cyan)),
        Span::raw(full_path),
    ]);

    if area.height <= 2 {
        frame.render_widget(
            Paragraph::new(Text::from(vec![path_line])).block(block),
            area,
        );
        return;
    }

    let max_artifacts_shown = 5;
    let mut parts: Vec<String> = item
        .report
        .artifacts
        .iter()
        .take(max_artifacts_shown)
        .map(|a| {
            format!(
                "{} ({})",
                display_rel_path(&item.report.repo_root, &a.path),
                format_bytes(a.stats.size_bytes)
            )
        })
        .collect();
    if item.report.artifacts.len() > max_artifacts_shown {
        parts.push(format!(
            "+{} more",
            item.report.artifacts.len() - max_artifacts_shown
        ));
    }

    let artifacts_line = Line::from(vec![
        Span::styled(
            format!("Artifacts ({}): ", item.report.artifacts.len()),
            Style::default().fg(Color::Cyan),
        ),
        Span::raw(parts.join(", ")),
    ]);

    let git_info = item
        .report
        .head
        .as_ref()
        .map(|head| {
            let short = head.hash.get(0..8).unwrap_or(&head.hash);
            let date = head.iso8601.get(0..10).unwrap_or(&head.iso8601);
            match &head.branch {
                Some(b) => format!("@{b} · {date} {short}"),
                None => format!("{date} {short}"),
            }
        })
        .unwrap_or_else(|| "no commits".to_string());

    let mut meta_spans = vec![
        Span::styled("Git: ", Style::default().fg(Color::Cyan)),
        Span::raw(git_info),
        Span::raw("   "),
        Span::styled("Status: ", Style::default().fg(Color::Cyan)),
    ];
    if item.report.active_reasons.is_empty() {
        meta_spans.push(Span::styled("idle", Style::default().fg(Color::DarkGray)));
    } else {
        let reasons: Vec<&str> = item
            .report
            .active_reasons
            .iter()
            .map(|r| r.label())
            .collect();
        meta_spans.push(Span::styled(
            format!("active ({})", reasons.join(", ")),
            Style::default()
                .fg(Color::LightYellow)
                .add_modifier(Modifier::BOLD),
        ));
    }

    let meta_line = Line::from(meta_spans);
    frame.render_widget(
        Paragraph::new(Text::from(vec![path_line, artifacts_line, meta_line])).block(block),
        area,
    );
}

fn format_repo_location(report: &RepoReport) -> String {
    let rel = display_rel_path(&report.source_root, &report.repo_root);
    if rel == "." {
        display_tilde_path(&report.repo_root)
    } else {
        rel
    }
}

fn source_color(source: SourceKind) -> Color {
    match source {
        SourceKind::Cwd | SourceKind::Root => Color::LightGreen,
        SourceKind::Lody => Color::LightMagenta,
        SourceKind::Gemini => Color::LightBlue,
        SourceKind::Codex => Color::LightYellow,
        SourceKind::Cursor => Color::Cyan,
        SourceKind::Claude => Color::Magenta,
        SourceKind::Tmp => Color::Gray,
        _ => Color::LightCyan,
    }
}

fn size_style(bytes: u64) -> Style {
    const MIB: u64 = 1024 * 1024;
    const GIB: u64 = 1024 * MIB;
    const BRIGHT_BYTES: u64 = 100 * MIB;
    const LOUD_BYTES: u64 = GIB;
    const EXTRA_BOLD_BYTES: u64 = 10 * GIB;

    if bytes >= EXTRA_BOLD_BYTES {
        Style::default()
            .fg(Color::LightRed)
            .add_modifier(Modifier::BOLD)
    } else if bytes >= LOUD_BYTES {
        Style::default().fg(Color::LightRed)
    } else if bytes >= BRIGHT_BYTES {
        Style::default().fg(Color::LightYellow)
    } else {
        Style::default()
    }
}

fn render_confirm(frame: &mut Frame, options: &TuiOptions, confirm: &ConfirmData) {
    let area = frame.area();
    let dry_run_label = if options.dry_run { " (dry run)" } else { "" };

    let mut lines = vec![
        Line::from(format!(
            "Plan: delete {} artifact dirs from {} repos, est. reclaim {}{}",
            confirm.planned_dirs,
            confirm.selected_repos,
            format_bytes(confirm.planned_bytes),
            dry_run_label
        )),
        Line::from(""),
        Line::from(Span::styled(
            "Breakdown by source:",
            Style::default().fg(Color::Cyan),
        )),
    ];

    for (source, repos, dirs, bytes) in &confirm.by_source {
        lines.push(Line::from(vec![
            Span::styled(
                format!("  [{:<9}] ", source.as_str()),
                Style::default()
                    .fg(source_color(*source))
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(format!(
                "{repos:>3} repos, {dirs:>4} dirs, {}",
                format_bytes(*bytes)
            )),
        ]));
    }

    if confirm.active_selected > 0 || confirm.cwd_selected > 0 {
        lines.push(Line::from(""));
        let mut warn_parts = Vec::new();
        if confirm.active_selected > 0 {
            warn_parts.push(format!("{} active workspace(s)", confirm.active_selected));
        }
        if confirm.cwd_selected > 0 {
            warn_parts.push(format!("{} cwd/root repo(s)", confirm.cwd_selected));
        }
        lines.push(Line::from(Span::styled(
            format!("WARNING: selection includes {}!", warn_parts.join(" and ")),
            Style::default()
                .fg(Color::LightRed)
                .add_modifier(Modifier::BOLD),
        )));
    }

    lines.push(Line::from(""));
    lines.push(Line::from("Press 'y' to confirm, 'n' to cancel."));

    let popup = centered_rect(82, 55, area);
    frame.render_widget(Clear, popup);
    frame.render_widget(
        Paragraph::new(Text::from(lines))
            .block(Block::default().borders(Borders::ALL).title("Confirm"))
            .alignment(Alignment::Left)
            .wrap(Wrap { trim: true }),
        popup,
    );
}

fn render_cleaning(frame: &mut Frame, options: &TuiOptions, cleaning: &CleaningData) {
    let area = frame.area();
    let popup = centered_rect(90, 42, area);

    let elapsed = cleaning.started_at.elapsed();
    let elapsed = if elapsed.as_secs() == 0 {
        format!("{}ms", elapsed.as_millis())
    } else {
        format!("{:.1}s", elapsed.as_secs_f64())
    };

    let dry_run_label = if options.dry_run { " (dry run)" } else { "" };
    let cancel_label = if cleaning.cancel_requested {
        " cancel requested"
    } else {
        ""
    };

    let current = cleaning
        .current
        .as_deref()
        .unwrap_or("starting...")
        .to_string();

    let text = Text::from(vec![
        Line::from(format!(
            "plan: {} dirs, est. reclaim {}{}",
            cleaning.total,
            format_bytes(cleaning.planned_bytes),
            dry_run_label
        )),
        Line::from(format!(
            "progress: {}/{}  deleted: {} ({})  skipped: {}  errors: {}  elapsed: {}{}",
            cleaning.processed,
            cleaning.total,
            cleaning.deleted_paths,
            format_bytes(cleaning.deleted_bytes),
            cleaning.skipped_paths,
            cleaning.error_count,
            elapsed,
            cancel_label
        )),
        Line::from(""),
        Line::from(format!("current: {current}")),
        Line::from(""),
        Line::from("Press Ctrl+C to cancel."),
    ]);

    frame.render_widget(Clear, popup);
    frame.render_widget(
        Paragraph::new(text)
            .block(Block::default().borders(Borders::ALL).title("Cleaning"))
            .alignment(Alignment::Left)
            .wrap(Wrap { trim: true }),
        popup,
    );
}

fn render_result(frame: &mut Frame, app: &App) {
    let area = frame.area();
    let popup = centered_rect(84, 62, area);
    frame.render_widget(Clear, popup);

    let text = app
        .result_lines
        .iter()
        .map(|line| Line::from(line.as_str()))
        .collect::<Vec<_>>();

    frame.render_widget(
        Paragraph::new(Text::from(text))
            .block(Block::default().borders(Borders::ALL).title("Result"))
            .wrap(Wrap { trim: true }),
        popup,
    );
}

fn format_delete_summary(summary: &DeleteSummary, dry_run: bool, canceled: bool) -> Vec<String> {
    let dry_run_label = if dry_run { " (dry run)" } else { "" };

    let mut lines = Vec::new();
    if canceled {
        lines.push("status: canceled".to_string());
    }
    lines.push(format!(
        "planned: {} dirs, est. reclaim {}{}",
        summary.planned_paths,
        format_bytes(summary.planned_bytes),
        dry_run_label
    ));
    lines.push(format!(
        "deleted: {} dirs, removed {}",
        summary.deleted_paths,
        format_bytes(summary.deleted_bytes)
    ));
    lines.push(format!("skipped: {} dirs", summary.skipped_paths));

    if let Some(delta) = summary.disk_free_delta_bytes {
        let sign = if delta >= 0 { "+" } else { "-" };
        lines.push(format!(
            "volume free space delta: {sign}{}",
            format_bytes(delta.unsigned_abs())
        ));
    }

    if let Some(count) = summary.macos_local_snapshots {
        lines.push(String::new());
        lines.push(format!(
            "Note: {count} macOS Time Machine local snapshot(s) detected — they may still hold reclaimed blocks."
        ));
        lines.push(
            "Run `tmutil thinlocalsnapshots / 999999999999 4` to reclaim space immediately."
                .to_string(),
        );
    }

    if summary.deleted_node_modules_bytes >= 500 * 1024 * 1024 {
        lines.push(String::new());
        lines.push(
            "Tip: if you use pnpm, run `pnpm store prune` to reclaim unreferenced store packages."
                .to_string(),
        );
    }

    if !summary.errors.is_empty() {
        lines.push(String::new());
        lines.push(format!("errors ({}):", summary.errors.len()));
        for (path, err) in &summary.errors {
            lines.push(format!("- {}: {err}", display_tilde_path(path)));
        }
    }

    lines.push(String::new());
    lines.push("Press any key to exit.".to_string());
    lines
}

fn centered_rect(percent_x: u16, percent_y: u16, area: Rect) -> Rect {
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(area);

    let horizontal = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(vertical[1]);

    horizontal[1]
}

fn repo_age_days(report: &RepoReport, now: SystemTime) -> Option<u64> {
    let newest = report.newest_mtime?;
    now.duration_since(newest)
        .ok()
        .map(|d| d.as_secs() / (24 * 60 * 60))
}

fn cmp_time_key(a: Option<SystemTime>, b: Option<SystemTime>) -> CmpOrdering {
    match (a, b) {
        (Some(a), Some(b)) => a.cmp(&b),
        (Some(_), None) => CmpOrdering::Less,
        (None, Some(_)) => CmpOrdering::Greater,
        (None, None) => CmpOrdering::Equal,
    }
}

fn is_size_visible(report: &RepoReport, options: &TuiOptions) -> bool {
    report.total_size_bytes >= options.min_size_bytes && !report.artifacts.is_empty()
}

fn summarize_selection(items: &[RepoItem], options: &TuiOptions) -> (usize, u64, usize) {
    let mut planned_dirs = 0usize;
    let mut reclaim_bytes = 0u64;
    let mut selected_repos = 0usize;

    for item in items {
        if !is_size_visible(&item.report, options) || !item.selected {
            continue;
        }
        selected_repos += 1;
        planned_dirs += item.report.artifacts.len();
        reclaim_bytes = reclaim_bytes.saturating_add(item.report.total_size_bytes);
    }

    (planned_dirs, reclaim_bytes, selected_repos)
}

fn progress_line(app: &App) -> String {
    let elapsed = app
        .scan_elapsed_final
        .unwrap_or_else(|| app.scan_started_at.elapsed());
    let elapsed_ms = elapsed.as_millis();
    let elapsed = if elapsed_ms < 1000 {
        format!("{elapsed_ms}ms")
    } else {
        format!("{:.1}s", elapsed.as_secs_f64())
    };

    let done = if app.scan_done { " done" } else { "" };

    match app.scan_total {
        Some(total) => format!(
            "scan: {}/{} repos  roots: {}  artifacts: {}  elapsed: {}{}",
            app.scan_processed, total, app.roots_count, app.artifacts_found, elapsed, done
        ),
        None => format!(
            "scan: discovering repos across {} root(s)  artifacts: {}  elapsed: {}{}",
            app.roots_count, app.artifacts_found, elapsed, done
        ),
    }
}

fn help_line() -> Line<'static> {
    let key_style = Style::default().fg(Color::LightBlue);
    Line::from(vec![
        Span::styled("↑/↓", key_style),
        Span::raw(" move  "),
        Span::styled("←/→", key_style),
        Span::raw(" scope  "),
        Span::styled("Space", key_style),
        Span::raw(" toggle  "),
        Span::styled("1", key_style),
        Span::raw(" >1d tmp/agent  "),
        Span::styled("2", key_style),
        Span::raw(" >7d  "),
        Span::styled("3", key_style),
        Span::raw(" >180d  "),
        Span::styled("a/n", key_style),
        Span::raw(" all/none  "),
        Span::styled("Tab", key_style),
        Span::raw(" sort  "),
        Span::styled("⏎", key_style),
        Span::raw(" clean  "),
        Span::styled("q", key_style),
        Span::raw(" quit"),
    ])
}

fn spawn_clean_worker(
    targets: Vec<DeleteTarget>,
    dry_run: bool,
    cancel: Arc<AtomicBool>,
    tx: mpsc::Sender<AppEvent>,
) {
    thread::spawn(move || {
        let mut last_processed = 0usize;
        let total = targets.len();

        let summary = execute_delete_with_progress(
            &targets,
            dry_run,
            || cancel.load(Ordering::Relaxed),
            |progress| {
                last_processed = progress.processed;
                let idx = progress.processed.saturating_sub(1);
                let current = targets.get(idx).cloned().unwrap_or_else(|| DeleteTarget {
                    source: SourceKind::Root,
                    repo_root: PathBuf::new(),
                    path: PathBuf::new(),
                    planned_bytes: 0,
                    require_owner_uid: false,
                });

                let _ = tx.send(AppEvent::Clean(CleanEvent::Progress { progress, current }));
            },
        );

        let canceled = cancel.load(Ordering::Relaxed) && last_processed < total;
        let _ = tx.send(AppEvent::Clean(CleanEvent::Finished { summary, canceled }));
    });
}

struct TerminalGuard {
    terminal: ratatui::Terminal<CrosstermBackend<std::io::Stdout>>,
}

impl TerminalGuard {
    fn enter() -> Result<Self> {
        enable_raw_mode().context("enable_raw_mode failed")?;

        let mut stdout = std::io::stdout();
        execute!(stdout, EnterAlternateScreen, Hide).context("enter alternate screen failed")?;
        let backend = CrosstermBackend::new(stdout);
        let terminal = ratatui::Terminal::new(backend).context("failed to create terminal")?;

        Ok(Self { terminal })
    }

    fn draw<F>(&mut self, f: F) -> Result<()>
    where
        F: FnOnce(&mut Frame),
    {
        self.terminal.draw(f).context("terminal draw failed")?;
        Ok(())
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let mut stdout = std::io::stdout();
        let _ = execute!(stdout, Show, LeaveAlternateScreen);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{activity::ActiveReason, report::ArtifactRecord, scan::DirStats};

    fn make_report(
        source: SourceKind,
        repo: &str,
        bytes: u64,
        age_days: u64,
        now: SystemTime,
        active_reasons: Vec<ActiveReason>,
    ) -> RepoReport {
        let mtime = now - Duration::from_secs(age_days * 86_400 + 60);
        RepoReport {
            source,
            source_root: PathBuf::from("/"),
            repo_root: PathBuf::from(repo),
            head: None,
            artifacts: vec![ArtifactRecord {
                path: PathBuf::from(format!("{repo}/target")),
                stats: DirStats {
                    size_bytes: bytes,
                    newest_mtime: Some(mtime),
                },
            }],
            total_size_bytes: bytes,
            newest_mtime: Some(mtime),
            active_reasons,
            require_owner_uid: false,
        }
    }

    #[test]
    fn tui_defaults_to_zero_selected_sorted_by_size_and_presets_skip_active() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(400 * 86_400);
        let options = TuiOptions {
            min_size_bytes: 1024,
            dry_run: true,
        };
        let mut app = App::new(now, 3);

        app.insert_repo(
            &options,
            make_report(SourceKind::Cwd, "/code/old", 5_000, 200, now, vec![]),
        );
        app.insert_repo(
            &options,
            make_report(SourceKind::Gemini, "/gemini/wt1", 20_000, 2, now, vec![]),
        );
        app.insert_repo(
            &options,
            make_report(
                SourceKind::Tmp,
                "/tmp/live",
                50_000,
                3,
                now,
                vec![ActiveReason::RunningProcess],
            ),
        );
        app.insert_repo(
            &options,
            make_report(SourceKind::Codex, "/codex/wt2", 10_000, 10, now, vec![]),
        );

        // Default: sorted by Size descending, 0 selected.
        assert_eq!(app.items[0].report.repo_root, PathBuf::from("/tmp/live"));
        assert_eq!(app.items[1].report.repo_root, PathBuf::from("/gemini/wt1"));
        assert!(app.items.iter().all(|i| !i.selected));

        // Preset 1 (>1d agent/tmp): selects gemini/wt1 (2d) and codex/wt2 (10d),
        // skips tmp/live (active) and code/old (cwd).
        app.apply_preset(&options, SelectionPreset::Ephemeral1d);
        let selected: Vec<PathBuf> = app
            .items
            .iter()
            .filter(|i| i.selected)
            .map(|i| i.report.repo_root.clone())
            .collect();
        assert_eq!(
            selected,
            vec![PathBuf::from("/gemini/wt1"), PathBuf::from("/codex/wt2")]
        );

        // Preset 2 (>7d agent/tmp): selects only codex/wt2 (10d).
        app.apply_preset(&options, SelectionPreset::Ephemeral7d);
        let selected: Vec<PathBuf> = app
            .items
            .iter()
            .filter(|i| i.selected)
            .map(|i| i.report.repo_root.clone())
            .collect();
        assert_eq!(selected, vec![PathBuf::from("/codex/wt2")]);

        // Preset 3 (>180d any source): selects only code/old (200d).
        app.apply_preset(&options, SelectionPreset::Any180d);
        let selected: Vec<PathBuf> = app
            .items
            .iter()
            .filter(|i| i.selected)
            .map(|i| i.report.repo_root.clone())
            .collect();
        assert_eq!(selected, vec![PathBuf::from("/code/old")]);
    }
}
