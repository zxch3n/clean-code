use std::{
    cmp::Ordering as CmpOrdering,
    collections::BTreeMap,
    io::Write as _,
    path::{Path, PathBuf},
    process::{Command, Stdio},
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
    event::{
        self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyModifiers,
        MouseButton, MouseEvent, MouseEventKind,
    },
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use ratatui::{
    Frame,
    backend::CrosstermBackend,
    layout::{Alignment, Constraint, Direction, Layout, Margin, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{
        Block, BorderType, Borders, Cell, Clear, Gauge, HighlightSpacing, Paragraph, Row,
        Scrollbar, ScrollbarOrientation, ScrollbarState, Table, TableState, Wrap,
    },
};

use crate::{
    activity::ActiveContext,
    clean::{DeleteProgress, DeleteSummary, DeleteTarget, execute_delete_with_progress},
    format::{
        display_rel_path, display_tilde_path, format_age_compact, format_bytes,
        format_semantic_location, middle_truncate,
    },
    report::{RepoReport, build_repo_report},
    scan::{ArtifactMatcher, DirStats, ShardedInodeSet, stream_plan_repo_batches},
    sources::{ScanPlan, SourceKind},
};

const SPINNER_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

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
    let mut terminal = TerminalGuard::enter().context("failed to initialize terminal")?;

    let mut scan_cancel = Arc::new(AtomicBool::new(false));
    let clean_cancel = Arc::new(AtomicBool::new(false));
    let (mut tx, mut rx) = mpsc::channel::<AppEvent>();
    let mut app = start_fresh_scan(&plan, &matcher, threads, &mut scan_cancel, &mut tx, &mut rx);
    let mut final_result_lines: Vec<String> = Vec::new();

    loop {
        while let Ok(event) = rx.try_recv() {
            app.apply_event(&options, event);
        }
        app.tick = app.tick.wrapping_add(1);

        terminal.draw(|frame| render(frame, &options, &mut app))?;

        if event::poll(Duration::from_millis(60)).context("failed to poll terminal events")? {
            let event = event::read().context("failed to read terminal event")?;
            match event {
                Event::Key(key) => {
                    match handle_key(&options, &scan_cancel, &clean_cancel, &tx, &mut app, key)? {
                        Action::Continue => {}
                        Action::Quit => {
                            if matches!(&app.screen, Screen::Result) {
                                final_result_lines = app.result_lines.clone();
                            }
                            break;
                        }
                        Action::Rescan => {
                            scan_cancel.store(true, Ordering::Relaxed);
                            app = start_fresh_scan(
                                &plan,
                                &matcher,
                                threads,
                                &mut scan_cancel,
                                &mut tx,
                                &mut rx,
                            );
                        }
                    }
                }
                Event::Mouse(mouse) => {
                    handle_mouse(&options, &mut app, mouse);
                }
                _ => {}
            }
        }
    }

    scan_cancel.store(true, Ordering::Relaxed);
    clean_cancel.store(true, Ordering::Relaxed);

    // Leave the alternate screen before printing: terminal text after a TUI is
    // normally selectable/copyable, unlike content drawn inside the TUI.
    drop(terminal);
    if !final_result_lines.is_empty() {
        println!();
        println!("Cleanup summary (selectable/copyable):");
        for line in &final_result_lines {
            println!("{line}");
        }
        println!();
    }
    Ok(())
}

fn start_fresh_scan(
    plan: &ScanPlan,
    matcher: &ArtifactMatcher,
    threads: Option<usize>,
    scan_cancel: &mut Arc<AtomicBool>,
    tx: &mut mpsc::Sender<AppEvent>,
    rx: &mut mpsc::Receiver<AppEvent>,
) -> App {
    let now = SystemTime::now();
    let active_ctx = ActiveContext::capture();
    let (new_tx, new_rx) = mpsc::channel::<AppEvent>();
    *tx = new_tx;
    *rx = new_rx;
    *scan_cancel = Arc::new(AtomicBool::new(false));

    spawn_scan_worker(
        plan.clone(),
        matcher.clone(),
        active_ctx,
        now,
        threads,
        Arc::clone(scan_cancel),
        tx.clone(),
    );

    App::new(now, plan.attribution_roots.len(), threads)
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

    let seen_inodes = Arc::new(ShardedInodeSet::new());
    let repos_checked = AtomicUsize::new(0);

    stream_plan_repo_batches(&plan, &matcher, |repo_root, repo_candidates| {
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
        let done = repos_checked.fetch_add(1, Ordering::Relaxed) + 1;
        if done.is_multiple_of(4) {
            let _ = tx.send(AppEvent::Scan(ScanEvent::ReposChecked { checked: done }));
        }
    });

    let _ = tx.send(AppEvent::Scan(ScanEvent::ReposChecked {
        checked: repos_checked.load(Ordering::Relaxed),
    }));
    let _ = tx.send(AppEvent::Scan(ScanEvent::Finished));
    Ok(())
}

enum Action {
    Continue,
    Quit,
    Rescan,
}

#[derive(Debug)]
enum AppEvent {
    Scan(ScanEvent),
    Clean(CleanEvent),
}

#[derive(Debug)]
enum ScanEvent {
    ReposChecked { checked: usize },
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

#[derive(Debug)]
struct RepoItem {
    report: RepoReport,
    /// Per-artifact selection flags (1:1 with `report.artifacts`).
    selected_artifacts: Vec<bool>,
    semantic_label: String,
    full_tilde_path: String,
    search_haystack: String,
}

impl RepoItem {
    fn from_report(report: RepoReport) -> Self {
        let count = report.artifacts.len();
        let semantic_label =
            format_semantic_location(report.source, &report.source_root, &report.repo_root);
        let full_tilde_path = display_tilde_path(&report.repo_root);

        let mut hay = format!(
            "{} {} {}",
            report.source.as_str(),
            semantic_label,
            full_tilde_path
        );
        if let Some(branch) = report.head.as_ref().and_then(|h| h.branch.as_deref()) {
            hay.push(' ');
            hay.push_str(branch);
        }
        for a in &report.artifacts {
            hay.push(' ');
            hay.push_str(&display_rel_path(&report.repo_root, &a.path));
        }

        Self {
            report,
            selected_artifacts: vec![false; count],
            semantic_label,
            full_tilde_path,
            search_haystack: hay.to_ascii_lowercase(),
        }
    }

    fn selected_count(&self) -> usize {
        self.selected_artifacts.iter().filter(|&&b| b).count()
    }

    fn is_fully_selected(&self) -> bool {
        !self.selected_artifacts.is_empty() && self.selected_artifacts.iter().all(|&b| b)
    }

    fn is_any_selected(&self) -> bool {
        self.selected_artifacts.iter().any(|&b| b)
    }

    fn selected_bytes(&self) -> u64 {
        self.report
            .artifacts
            .iter()
            .zip(&self.selected_artifacts)
            .filter(|(_, sel)| **sel)
            .map(|(a, _)| a.stats.size_bytes)
            .sum()
    }

    fn set_all_selected(&mut self, value: bool) {
        self.selected_artifacts.fill(value);
    }

    fn toggle_all(&mut self) {
        let next = !self.is_any_selected();
        self.set_all_selected(next);
    }

    fn toggle_artifact(&mut self, idx: usize) {
        if let Some(flag) = self.selected_artifacts.get_mut(idx) {
            *flag = !*flag;
        }
    }

    fn checkbox_label(&self) -> (&'static str, Color) {
        if self.is_fully_selected() {
            ("[x]", Color::LightGreen)
        } else if self.is_any_selected() {
            ("[~]", Color::LightYellow)
        } else {
            ("[ ]", Color::DarkGray)
        }
    }
}

#[derive(Debug)]
struct App {
    now: SystemTime,
    roots_count: usize,
    tick: usize,

    sort_mode: SortMode,
    scope_filter: Option<SourceKind>,

    search_active: bool,
    search_query: String,

    items: Vec<RepoItem>,
    table_state: TableState,
    artifact_table_state: TableState,
    last_table_rect: Rect,

    screen: Screen,
    result_lines: Vec<String>,
    result_commands: Vec<String>,
    status_notice: Option<String>,
    active_preset: Option<SelectionPreset>,

    delete_threads: Option<usize>,
    scan_started_at: Instant,
    scan_elapsed_final: Option<Duration>,
    scan_checked: usize,
    scan_done: bool,
    artifacts_found: usize,
}

impl App {
    fn new(now: SystemTime, roots_count: usize, delete_threads: Option<usize>) -> Self {
        let mut table_state = TableState::default();
        table_state.select(None);
        let mut artifact_table_state = TableState::default();
        artifact_table_state.select(None);

        Self {
            now,
            roots_count,
            tick: 0,
            sort_mode: SortMode::Size,
            scope_filter: None,
            search_active: false,
            search_query: String::new(),
            items: Vec::new(),
            table_state,
            artifact_table_state,
            last_table_rect: Rect::default(),
            screen: Screen::Main,
            result_lines: Vec::new(),
            result_commands: Vec::new(),
            status_notice: None,
            active_preset: None,
            delete_threads,
            scan_started_at: Instant::now(),
            scan_elapsed_final: None,
            scan_checked: 0,
            scan_done: false,
            artifacts_found: 0,
        }
    }

    fn toggle_sort_mode(&mut self, options: &TuiOptions) {
        self.sort_mode = self.sort_mode.next();
        self.status_notice = Some(format!("Sorted by {}", self.sort_mode.label()));
        self.sort_keep_cursor(options);
    }

    fn apply_event(&mut self, options: &TuiOptions, event: AppEvent) {
        match event {
            AppEvent::Scan(event) => self.apply_scan_event(options, event),
            AppEvent::Clean(event) => self.apply_clean_event(options, event),
        }
    }

    fn apply_scan_event(&mut self, options: &TuiOptions, event: ScanEvent) {
        match event {
            ScanEvent::ReposChecked { checked } => {
                self.scan_checked = checked;
            }
            ScanEvent::RepoFound { report } => {
                self.artifacts_found += report.artifacts.len();
                self.insert_repo(options, report);
            }
            ScanEvent::Finished => {
                self.scan_done = true;
                self.scan_elapsed_final = Some(self.scan_started_at.elapsed());
                if self.active_preset.is_some() {
                    self.refresh_preset_notice(options);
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
                self.status_notice = None;
                let (lines, commands) = format_delete_summary(&summary, options.dry_run, canceled);
                self.result_lines = lines;
                self.result_commands = commands;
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

        let repo_root = report.repo_root.clone();
        self.items.push(RepoItem::from_report(report));
        self.sort_keep_cursor(options);
        self.ensure_selection_valid(options);

        // A preset pressed while the scan is still streaming should also cover
        // rows that arrive later, otherwise the final selection silently depends
        // on how fast the user pressed the key.
        if let Some(preset) = self.active_preset
            && let Some(idx) = self
                .items
                .iter()
                .position(|item| item.report.repo_root == repo_root)
            && self.is_row_visible(&self.items[idx], options)
        {
            select_matching_artifacts(&mut self.items[idx], preset, self.now);
            self.refresh_preset_notice(options);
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
        scopes.push(None);
        for (source, _) in ordered {
            scopes.push(Some(source));
        }
        scopes
    }

    fn cycle_scope(&mut self, options: &TuiOptions, delta: isize) {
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
        let prev_preset = self.active_preset.take();
        self.status_notice = if !self.scan_done {
            prev_preset.map(|preset| {
                format!(
                    "Preset [{}] paused on scope change while scanning; press {} to re-apply",
                    preset.label(),
                    preset.key_label()
                )
            })
        } else {
            None
        };
        self.ensure_selection_valid(options);
    }

    fn is_row_visible(&self, item: &RepoItem, options: &TuiOptions) -> bool {
        if !is_size_visible(&item.report, options) {
            return false;
        }
        if let Some(source) = self.scope_filter
            && item.report.source != source
        {
            return false;
        }
        if !self.search_query.is_empty() {
            let needle = self.search_query.to_ascii_lowercase();
            // Support multi-term space-separated AND search.
            for term in needle.split_whitespace() {
                if !item.search_haystack.contains(term) {
                    return false;
                }
            }
        }
        true
    }

    fn visible_indices(&self, options: &TuiOptions) -> Vec<usize> {
        self.items
            .iter()
            .enumerate()
            .filter(|(_, item)| self.is_row_visible(item, options))
            .map(|(idx, _)| idx)
            .collect()
    }

    fn ensure_selection_valid(&mut self, options: &TuiOptions) {
        let visible_len = self.visible_indices(options).len();
        if visible_len == 0 {
            self.table_state.select(None);
            self.artifact_table_state.select(None);
            if matches!(self.screen, Screen::Inspect) {
                self.screen = Screen::Main;
            }
            return;
        }
        let selected = self.table_state.selected();
        if selected.is_none_or(|idx| idx >= visible_len) {
            self.table_state.select(Some(0));
            self.artifact_table_state.select(Some(0));
        }
        self.sync_artifact_cursor(options);
    }

    fn sync_artifact_cursor(&mut self, options: &TuiOptions) {
        let Some(item) = self.highlighted_item(options) else {
            self.artifact_table_state.select(None);
            return;
        };
        let len = item.report.artifacts.len();
        if len == 0 {
            self.artifact_table_state.select(None);
        } else if self
            .artifact_table_state
            .selected()
            .is_none_or(|i| i >= len)
        {
            self.artifact_table_state.select(Some(0));
        }
    }

    fn restore_selection(&mut self, options: &TuiOptions, repo_root: Option<PathBuf>) {
        let visible = self.visible_indices(options);
        if visible.is_empty() {
            self.table_state.select(None);
            self.artifact_table_state.select(None);
            return;
        }
        if let Some(repo_root) = repo_root {
            for (row, idx) in visible.iter().enumerate() {
                if self.items[*idx].report.repo_root == repo_root {
                    self.table_state.select(Some(row));
                    self.sync_artifact_cursor(options);
                    return;
                }
            }
        }
        self.table_state.select(Some(0));
        self.sync_artifact_cursor(options);
    }

    fn selected_repo_root(&self, options: &TuiOptions) -> Option<PathBuf> {
        self.highlighted_item(options)
            .map(|item| item.report.repo_root.clone())
    }

    fn highlighted_item_index(&self, options: &TuiOptions) -> Option<usize> {
        let selected_row = self.table_state.selected()?;
        let visible = self.visible_indices(options);
        visible.get(selected_row).copied()
    }

    fn highlighted_item(&self, options: &TuiOptions) -> Option<&RepoItem> {
        let idx = self.highlighted_item_index(options)?;
        self.items.get(idx)
    }

    fn move_cursor_by(&mut self, options: &TuiOptions, delta: isize) {
        let visible_len = self.visible_indices(options).len();
        if visible_len == 0 {
            self.table_state.select(None);
            return;
        }
        let current = self.table_state.selected().unwrap_or(0) as isize;
        let max = (visible_len - 1) as isize;
        let next = (current + delta).clamp(0, max) as usize;
        self.table_state.select(Some(next));
        self.artifact_table_state.select(Some(0));
    }

    fn move_artifact_cursor_by(&mut self, options: &TuiOptions, delta: isize) {
        let len = self
            .highlighted_item(options)
            .map(|i| i.report.artifacts.len())
            .unwrap_or(0);
        if len == 0 {
            self.artifact_table_state.select(None);
            return;
        }
        let current = self.artifact_table_state.selected().unwrap_or(0) as isize;
        let max = (len - 1) as isize;
        let next = (current + delta).clamp(0, max) as usize;
        self.artifact_table_state.select(Some(next));
    }

    fn after_single_item_toggle(&mut self, options: &TuiOptions) {
        if !self.scan_done && self.active_preset.is_some() {
            self.refresh_preset_notice(options);
        } else {
            self.active_preset = None;
            self.status_notice = None;
        }
    }

    fn toggle_current(&mut self, options: &TuiOptions) {
        let Some(idx) = self.highlighted_item_index(options) else {
            return;
        };
        self.items[idx].toggle_all();
        self.after_single_item_toggle(options);
    }

    fn toggle_current_artifact(&mut self, options: &TuiOptions) {
        let Some(idx) = self.highlighted_item_index(options) else {
            return;
        };
        let art_idx = self.artifact_table_state.selected().unwrap_or(0);
        self.items[idx].toggle_artifact(art_idx);
        self.after_single_item_toggle(options);
    }

    fn set_current_repo_all_selected(&mut self, options: &TuiOptions, value: bool) {
        let Some(idx) = self.highlighted_item_index(options) else {
            return;
        };
        self.items[idx].set_all_selected(value);
        self.after_single_item_toggle(options);
    }

    fn open_inspector(&mut self, options: &TuiOptions) {
        if self.highlighted_item(options).is_none() {
            return;
        }
        self.sync_artifact_cursor(options);
        self.screen = Screen::Inspect;
    }

    fn select_visible(&mut self, options: &TuiOptions, value: bool) {
        let visible = self.visible_indices(options);
        let mut changed = 0usize;
        let mut skipped_active = 0usize;
        self.active_preset = None;

        for idx in visible {
            if value && self.items[idx].report.is_active() {
                skipped_active += 1;
                continue;
            }
            self.items[idx].set_all_selected(value);
            changed += 1;
        }

        if value {
            self.status_notice = Some(if skipped_active > 0 {
                format!(
                    "Selected {changed} repo(s) in view (skipped {skipped_active} active; Space toggles manually)"
                )
            } else {
                format!("Selected {changed} repo(s) in view")
            });
        } else {
            self.status_notice = Some(format!("Cleared selection for {changed} repo(s) in view"));
        }
    }

    fn apply_preset(&mut self, options: &TuiOptions, preset: SelectionPreset) {
        let visible = self.visible_indices(options);

        // Presets are an explicit "replace selection" action. Clear every repo,
        // including rows hidden by the current search/scope filter, so a stale
        // hidden selection can never be carried into the confirmation screen
        // and deleted by accident.
        for item in &mut self.items {
            item.set_all_selected(false);
        }

        let now = self.now;
        for idx in visible {
            select_matching_artifacts(&mut self.items[idx], preset, now);
        }

        self.active_preset = Some(preset);
        self.refresh_preset_notice(options);
    }

    fn refresh_preset_notice(&mut self, options: &TuiOptions) {
        let Some(preset) = self.active_preset else {
            return;
        };
        let now = self.now;
        let mut matched_repos = 0usize;
        let mut matched_dirs = 0usize;
        let mut skipped_active = 0usize;

        for idx in self.visible_indices(options) {
            let item = &self.items[idx];
            let dirs = item.selected_count();
            if dirs > 0 {
                matched_repos += 1;
                matched_dirs += dirs;
            } else if item.report.is_active() && count_matching_artifacts(item, preset, now) > 0 {
                skipped_active += 1;
            }
        }

        let in_view = if self.search_query.is_empty() && self.scope_filter.is_none() {
            ""
        } else {
            " in view"
        };
        let active_note = if skipped_active > 0 {
            format!(" (skipped {skipped_active} active)")
        } else {
            String::new()
        };
        self.status_notice = Some(if self.scan_done {
            format!(
                "Preset [{}]: selected {matched_dirs} dir(s) in {matched_repos} repo(s){in_view}{active_note}",
                preset.label()
            )
        } else {
            format!(
                "Preset [{}] active: {matched_dirs} dir(s) in {matched_repos} repo(s) so far{in_view}{active_note}; new matching results are added automatically",
                preset.label()
            )
        });
    }

    fn plan_selected_targets(&self, options: &TuiOptions) -> (Vec<DeleteTarget>, ConfirmStats) {
        let mut targets = Vec::new();
        let mut by_source_map: BTreeMap<SourceKind, (usize, usize, u64)> = BTreeMap::new();
        let mut selected_repos = 0usize;
        let mut active_selected = 0usize;
        let mut cwd_selected = 0usize;
        let mut top_preview: Vec<(SourceKind, String, u64)> = Vec::new();

        for item in &self.items {
            if !is_size_visible(&item.report, options) || !item.is_any_selected() {
                continue;
            }
            selected_repos += 1;
            let sel_dirs = item.selected_count();
            let sel_bytes = item.selected_bytes();
            let entry = by_source_map.entry(item.report.source).or_default();
            entry.0 += 1;
            entry.1 += sel_dirs;
            entry.2 = entry.2.saturating_add(sel_bytes);

            if item.report.is_active() {
                active_selected += 1;
            }
            if matches!(item.report.source, SourceKind::Cwd | SourceKind::Root) {
                cwd_selected += 1;
            }
            top_preview.push((item.report.source, item.semantic_label.clone(), sel_bytes));

            for (artifact, &is_sel) in item.report.artifacts.iter().zip(&item.selected_artifacts) {
                if !is_sel {
                    continue;
                }
                targets.push(DeleteTarget {
                    source: item.report.source,
                    repo_root: item.report.repo_root.clone(),
                    path: artifact.path.clone(),
                    planned_bytes: artifact.stats.size_bytes,
                    planned_entries: artifact.stats.entries,
                    require_owner_uid: item.report.require_owner_uid,
                });
            }
        }

        targets.sort_by(|a, b| a.path.cmp(&b.path));
        targets.dedup_by(|a, b| a.path == b.path);

        let mut by_source: Vec<(SourceKind, usize, usize, u64)> = by_source_map
            .into_iter()
            .map(|(s, (r, d, b))| (s, r, d, b))
            .collect();
        by_source.sort_by_key(|a| std::cmp::Reverse(a.3));

        top_preview.sort_by_key(|a| std::cmp::Reverse(a.2));
        top_preview.truncate(5);

        let stats = ConfirmStats {
            selected_repos,
            by_source,
            active_selected,
            cwd_selected,
            top_preview,
        };
        (targets, stats)
    }
}

struct ConfirmStats {
    selected_repos: usize,
    by_source: Vec<(SourceKind, usize, usize, u64)>,
    active_selected: usize,
    cwd_selected: usize,
    top_preview: Vec<(SourceKind, String, u64)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SelectionPreset {
    OlderThan1d,
    OlderThan7d,
    OlderThan30d,
}

fn count_matching_artifacts(item: &RepoItem, preset: SelectionPreset, now: SystemTime) -> usize {
    let min_days = preset.min_days();
    item.report
        .artifacts
        .iter()
        .filter(|artifact| {
            artifact_age_days(&artifact.stats, now).is_some_and(|days| days >= min_days)
        })
        .count()
}

fn select_matching_artifacts(
    item: &mut RepoItem,
    preset: SelectionPreset,
    now: SystemTime,
) -> usize {
    if item.report.is_active() {
        return 0;
    }
    let min_days = preset.min_days();
    let mut selected_dirs = 0usize;
    for (artifact, selected) in item
        .report
        .artifacts
        .iter()
        .zip(item.selected_artifacts.iter_mut())
    {
        // Age is evaluated per artifact directory, not per repo: a repo with an
        // old `node_modules` and a fresh `target` should still contribute its
        // old directory to a >1d/>7d preset.
        if artifact_age_days(&artifact.stats, now).is_some_and(|days| days >= min_days) {
            *selected = true;
            selected_dirs += 1;
        }
    }
    selected_dirs
}

impl SelectionPreset {
    fn min_days(self) -> u64 {
        match self {
            Self::OlderThan1d => 1,
            Self::OlderThan7d => 7,
            Self::OlderThan30d => 30,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::OlderThan1d => ">1d",
            Self::OlderThan7d => ">7d",
            Self::OlderThan30d => ">30d",
        }
    }

    fn key_label(self) -> &'static str {
        match self {
            Self::OlderThan1d => "1",
            Self::OlderThan7d => "2",
            Self::OlderThan30d => "3",
        }
    }
}

#[derive(Debug)]
enum Screen {
    Main,
    Inspect,
    Help,
    Confirm(ConfirmData),
    Cleaning(CleaningData),
    Result,
}

#[derive(Debug, Clone, Copy)]
enum ScreenKind {
    Main,
    Inspect,
    Help,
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
    by_source: Vec<(SourceKind, usize, usize, u64)>,
    active_selected: usize,
    cwd_selected: usize,
    top_preview: Vec<(SourceKind, String, u64)>,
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

fn handle_mouse(options: &TuiOptions, app: &mut App, mouse: MouseEvent) {
    if matches!(app.screen, Screen::Inspect) {
        match mouse.kind {
            MouseEventKind::ScrollUp => app.move_artifact_cursor_by(options, -3),
            MouseEventKind::ScrollDown => app.move_artifact_cursor_by(options, 3),
            _ => {}
        }
        return;
    }
    if !matches!(app.screen, Screen::Main) {
        return;
    }
    match mouse.kind {
        MouseEventKind::ScrollUp => app.move_cursor_by(options, -3),
        MouseEventKind::ScrollDown => app.move_cursor_by(options, 3),
        MouseEventKind::Down(MouseButton::Left) => {
            let rect = app.last_table_rect;
            // Inside bordered table body: top border (+1) + header (+1) = +2.
            if mouse.column >= rect.x
                && mouse.column < rect.x + rect.width
                && mouse.row >= rect.y + 2
                && mouse.row < rect.y + rect.height.saturating_sub(1)
            {
                let clicked_offset = (mouse.row - (rect.y + 2)) as usize;
                let row = app.table_state.offset() + clicked_offset;
                let visible_len = app.visible_indices(options).len();
                if row < visible_len {
                    app.table_state.select(Some(row));
                    app.artifact_table_state.select(Some(0));
                }
            }
        }
        _ => {}
    }
}

fn handle_key(
    options: &TuiOptions,
    scan_cancel: &Arc<AtomicBool>,
    clean_cancel: &Arc<AtomicBool>,
    tx: &mpsc::Sender<AppEvent>,
    app: &mut App,
    key: KeyEvent,
) -> Result<Action> {
    let screen_kind = match &app.screen {
        Screen::Main => ScreenKind::Main,
        Screen::Inspect => ScreenKind::Inspect,
        Screen::Help => ScreenKind::Help,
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
            return Ok(Action::Continue);
        }
        return Ok(Action::Quit);
    }

    match screen_kind {
        ScreenKind::Main => handle_key_main(options, app, key),
        ScreenKind::Inspect => handle_key_inspect(options, app, key),
        ScreenKind::Help => {
            app.screen = Screen::Main;
            Ok(Action::Continue)
        }
        ScreenKind::Confirm => handle_key_confirm(options, scan_cancel, clean_cancel, tx, app, key),
        ScreenKind::Cleaning => handle_key_cleaning(clean_cancel, app, key),
        ScreenKind::Result => match key.code {
            KeyCode::Char('c') => {
                let has_commands = !app.result_commands.is_empty();
                let text = result_copy_text(&app.result_lines, &app.result_commands);
                match copy_to_clipboard(&text) {
                    Ok(()) => {
                        app.status_notice = Some(if has_commands {
                            "Copied command(s) to clipboard".to_string()
                        } else {
                            "Copied summary to clipboard".to_string()
                        });
                    }
                    Err(err) => {
                        app.status_notice = Some(format!("Copy failed: {err}"));
                    }
                }
                Ok(Action::Continue)
            }
            KeyCode::Char('r') | KeyCode::Char('b') => Ok(Action::Rescan),
            _ => Ok(Action::Quit),
        },
    }
}

fn handle_key_inspect(options: &TuiOptions, app: &mut App, key: KeyEvent) -> Result<Action> {
    match key.code {
        KeyCode::Esc | KeyCode::Char('i') | KeyCode::Char('q') => {
            app.screen = Screen::Main;
        }
        KeyCode::Up | KeyCode::Char('k') => app.move_artifact_cursor_by(options, -1),
        KeyCode::Down | KeyCode::Char('j') => app.move_artifact_cursor_by(options, 1),
        KeyCode::Char('g') => app.move_artifact_cursor_by(options, isize::MIN / 2),
        KeyCode::Char('G') => app.move_artifact_cursor_by(options, isize::MAX / 2),
        KeyCode::PageUp => app.move_artifact_cursor_by(options, -8),
        KeyCode::PageDown => app.move_artifact_cursor_by(options, 8),
        KeyCode::Char(' ') => app.toggle_current_artifact(options),
        KeyCode::Char('a') => app.set_current_repo_all_selected(options, true),
        KeyCode::Char('n') => app.set_current_repo_all_selected(options, false),
        KeyCode::Char('o') => {
            if let Some(item) = app.highlighted_item(options) {
                let path = item.report.repo_root.clone();
                match reveal_in_file_manager(&path) {
                    Ok(()) => {
                        app.status_notice = Some(format!("Opened {}", display_tilde_path(&path)));
                    }
                    Err(err) => {
                        app.status_notice = Some(format!("Open failed: {err}"));
                    }
                }
            }
        }
        KeyCode::Char('c') => {
            if let Some(item) = app.highlighted_item(options) {
                let path_str = item.report.repo_root.display().to_string();
                match copy_to_clipboard(&path_str) {
                    Ok(()) => {
                        app.status_notice = Some(format!("Copied: {}", item.full_tilde_path));
                    }
                    Err(err) => {
                        app.status_notice = Some(format!("Copy failed: {err}"));
                    }
                }
            }
        }
        _ => {}
    }
    Ok(Action::Continue)
}

fn handle_key_main(options: &TuiOptions, app: &mut App, key: KeyEvent) -> Result<Action> {
    if app.search_active {
        match key.code {
            KeyCode::Esc => {
                app.search_active = false;
                app.search_query.clear();
                app.active_preset = None;
                app.ensure_selection_valid(options);
            }
            KeyCode::Enter => {
                app.search_active = false;
                app.ensure_selection_valid(options);
            }
            KeyCode::Backspace => {
                app.search_query.pop();
                app.active_preset = None;
                app.ensure_selection_valid(options);
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                app.search_query.clear();
                app.active_preset = None;
                app.ensure_selection_valid(options);
            }
            KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                app.search_query.push(ch);
                app.active_preset = None;
                app.ensure_selection_valid(options);
            }
            _ => {}
        }
        return Ok(Action::Continue);
    }

    match key.code {
        KeyCode::Char('q') => return Ok(Action::Quit),
        KeyCode::Esc => {
            if !app.search_query.is_empty() {
                app.search_query.clear();
                app.active_preset = None;
                app.ensure_selection_valid(options);
            } else {
                return Ok(Action::Quit);
            }
        }
        KeyCode::Char('/') => {
            app.search_active = true;
        }
        KeyCode::Char('?') => {
            app.screen = Screen::Help;
        }
        KeyCode::Char('i') => app.open_inspector(options),
        KeyCode::Up | KeyCode::Char('k') => app.move_cursor_by(options, -1),
        KeyCode::Down | KeyCode::Char('j') => app.move_cursor_by(options, 1),
        KeyCode::Char('g') => app.move_cursor_by(options, isize::MIN / 2),
        KeyCode::Char('G') => app.move_cursor_by(options, isize::MAX / 2),
        KeyCode::PageUp => app.move_cursor_by(options, -12),
        KeyCode::PageDown => app.move_cursor_by(options, 12),
        KeyCode::Left | KeyCode::Char('h') => app.cycle_scope(options, -1),
        KeyCode::Right | KeyCode::Char('l') | KeyCode::Char('f') => app.cycle_scope(options, 1),
        KeyCode::Char(' ') => app.toggle_current(options),
        KeyCode::Char('1') => app.apply_preset(options, SelectionPreset::OlderThan1d),
        KeyCode::Char('2') => app.apply_preset(options, SelectionPreset::OlderThan7d),
        KeyCode::Char('3') => app.apply_preset(options, SelectionPreset::OlderThan30d),
        KeyCode::Char('a') => app.select_visible(options, true),
        KeyCode::Char('n') => app.select_visible(options, false),
        KeyCode::Tab => app.toggle_sort_mode(options),
        KeyCode::Char('o') => {
            if let Some(item) = app.highlighted_item(options) {
                let path = item.report.repo_root.clone();
                match reveal_in_file_manager(&path) {
                    Ok(()) => {
                        app.status_notice = Some(format!("Opened {}", display_tilde_path(&path)));
                    }
                    Err(err) => {
                        app.status_notice = Some(format!("Open failed: {err}"));
                    }
                }
            }
        }
        KeyCode::Char('c') => {
            if let Some(item) = app.highlighted_item(options) {
                let path_str = item.report.repo_root.display().to_string();
                match copy_to_clipboard(&path_str) {
                    Ok(()) => {
                        app.status_notice = Some(format!("Copied: {}", item.full_tilde_path));
                    }
                    Err(err) => {
                        app.status_notice = Some(format!("Copy failed: {err}"));
                    }
                }
            }
        }
        KeyCode::Enter => {
            let (targets, stats) = app.plan_selected_targets(options);
            if targets.is_empty() {
                app.status_notice = Some(
                    "Nothing selected. Press Space, 1 (>1d), 2 (>7d), 3 (>30d), or a (all)."
                        .to_string(),
                );
                return Ok(Action::Continue);
            }

            let planned_dirs = targets.len();
            let planned_bytes = targets.iter().map(|t| t.planned_bytes).sum::<u64>();

            app.screen = Screen::Confirm(ConfirmData {
                targets,
                selected_repos: stats.selected_repos,
                planned_dirs,
                planned_bytes,
                by_source: stats.by_source,
                active_selected: stats.active_selected,
                cwd_selected: stats.cwd_selected,
                top_preview: stats.top_preview,
            });
        }
        _ => {}
    }

    Ok(Action::Continue)
}

fn handle_key_confirm(
    options: &TuiOptions,
    scan_cancel: &Arc<AtomicBool>,
    clean_cancel: &Arc<AtomicBool>,
    tx: &mpsc::Sender<AppEvent>,
    app: &mut App,
    key: KeyEvent,
) -> Result<Action> {
    let targets = match &app.screen {
        Screen::Confirm(confirm) => confirm.targets.clone(),
        _ => return Ok(Action::Continue),
    };

    match key.code {
        KeyCode::Char('y') | KeyCode::Char('Y') => {
            scan_cancel.store(true, Ordering::Relaxed);
            clean_cancel.store(false, Ordering::Relaxed);
            spawn_clean_worker(
                targets.clone(),
                options.dry_run,
                app.delete_threads,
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
            Ok(Action::Continue)
        }
        KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('n') | KeyCode::Char('N') => {
            app.screen = Screen::Main;
            Ok(Action::Continue)
        }
        _ => Ok(Action::Continue),
    }
}

fn handle_key_cleaning(
    clean_cancel: &Arc<AtomicBool>,
    app: &mut App,
    key: KeyEvent,
) -> Result<Action> {
    match key.code {
        KeyCode::Char('q') | KeyCode::Esc => {
            clean_cancel.store(true, Ordering::Relaxed);
            if let Screen::Cleaning(cleaning) = &mut app.screen {
                cleaning.cancel_requested = true;
            }
        }
        _ => {}
    }

    Ok(Action::Continue)
}

fn render(frame: &mut Frame, options: &TuiOptions, app: &mut App) {
    render_main(frame, options, app);
    match &app.screen {
        Screen::Main => {}
        Screen::Inspect => render_inspect_modal(frame, options, app),
        Screen::Help => render_help_modal(frame),
        Screen::Confirm(confirm) => render_confirm(frame, options, confirm),
        Screen::Cleaning(cleaning) => render_cleaning(frame, options, cleaning),
        Screen::Result => render_result(frame, app),
    }
}

fn render_main(frame: &mut Frame, options: &TuiOptions, app: &mut App) {
    let area = frame.area();
    let show_search_row = app.search_active || !app.search_query.is_empty();
    let top_height = if show_search_row { 3 } else { 2 };
    let show_status_row = app.status_notice.is_some() || !app.scan_done;
    let footer_height = if show_status_row { 2 } else { 1 };

    let outer = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(top_height),
            Constraint::Min(6),
            Constraint::Length(footer_height),
        ])
        .split(area);

    render_top_bar(frame, outer[0], options, app);
    render_repo_table(frame, outer[1], options, app);
    render_footer(frame, outer[2], app);
}

fn render_top_bar(frame: &mut Frame, area: Rect, options: &TuiOptions, app: &App) {
    let (_planned_dirs, reclaim_bytes, selected_repos) = summarize_selection(&app.items, options);
    let total_visible_bytes: u64 = app
        .items
        .iter()
        .filter(|i| is_size_visible(&i.report, options))
        .map(|i| i.report.total_size_bytes)
        .sum();
    let total_visible_repos = app
        .items
        .iter()
        .filter(|i| is_size_visible(&i.report, options))
        .count();

    let mut title_spans = vec![
        Span::styled(
            " offcut ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
    ];

    if app.scan_done {
        title_spans.push(Span::styled("✓ ", Style::default().fg(Color::LightGreen)));
    } else {
        let spinner = SPINNER_FRAMES[(app.tick / 2) % SPINNER_FRAMES.len()];
        title_spans.push(Span::styled(
            format!("{spinner} "),
            Style::default().fg(Color::LightYellow),
        ));
    }

    title_spans.push(Span::styled(
        format!(
            "{} · {total_visible_repos} repos",
            format_bytes(total_visible_bytes)
        ),
        Style::default().add_modifier(Modifier::BOLD),
    ));

    if selected_repos > 0 {
        title_spans.push(Span::raw("  │  "));
        title_spans.push(Span::styled(
            format!(
                "Selected {} ({selected_repos} repos)",
                format_bytes(reclaim_bytes)
            ),
            Style::default()
                .fg(Color::LightGreen)
                .add_modifier(Modifier::BOLD),
        ));
    }

    if options.dry_run {
        title_spans.push(Span::raw("  "));
        title_spans.push(Span::styled(
            " DRY RUN ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::LightYellow)
                .add_modifier(Modifier::BOLD),
        ));
    }

    let mut lines = vec![Line::from(title_spans), render_scope_bar(app, options)];

    if app.search_active {
        lines.push(Line::from(vec![
            Span::styled(
                " / ",
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::LightBlue)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(" "),
            Span::styled(
                format!("{}▌", app.search_query),
                Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "   (Enter apply · Esc clear)",
                Style::default().fg(Color::DarkGray),
            ),
        ]));
    } else if !app.search_query.is_empty() {
        let shown = app.visible_indices(options).len();
        lines.push(Line::from(vec![
            Span::styled(
                format!(
                    " Filter: \"{}\" ({shown}/{total_visible_repos}) ",
                    app.search_query
                ),
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::LightBlue)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled("  / edit · Esc clear", Style::default().fg(Color::DarkGray)),
        ]));
    }

    frame.render_widget(Paragraph::new(Text::from(lines)), area);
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

    let mut spans = vec![Span::raw(" ")];

    let all_active = app.scope_filter.is_none();
    let all_label = format!("All {}", format_bytes(grand_total));
    spans.push(scope_chip(&all_label, all_active, Color::Cyan));
    spans.push(Span::raw(" "));

    let mut ordered: Vec<(SourceKind, u64)> = totals.into_iter().collect();
    ordered.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    for (source, bytes) in ordered {
        let is_active = app.scope_filter == Some(source);
        let label = format!("{} {}", source.as_str(), format_bytes(bytes));
        spans.push(scope_chip(&label, is_active, source_color(source)));
        spans.push(Span::raw(" "));
    }

    Line::from(spans)
}

fn scope_chip(label: &str, active: bool, color: Color) -> Span<'static> {
    if active {
        Span::styled(
            format!(" {label} "),
            Style::default()
                .fg(Color::Black)
                .bg(color)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        Span::styled(format!(" {label} "), Style::default().fg(color))
    }
}

fn render_repo_table(frame: &mut Frame, area: Rect, options: &TuiOptions, app: &mut App) {
    app.last_table_rect = area;
    let visible_indices = app.visible_indices(options);
    let border_color = Color::Cyan;

    let scope_title = match app.scope_filter {
        None => "Workspaces".to_string(),
        Some(s) => format!("Workspaces [{}]", s.as_str()),
    };
    let title = format!(" {scope_title} ({}) ", visible_indices.len());
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(border_color))
        .title(Span::styled(
            title,
            Style::default()
                .fg(border_color)
                .add_modifier(Modifier::BOLD),
        ));

    if visible_indices.is_empty() {
        let threshold = format_bytes(options.min_size_bytes);
        let message = if !app.search_query.is_empty() {
            format!("No workspaces matching \"{}\".", app.search_query)
        } else if app.scan_done {
            format!("No gitignored artifacts >= {threshold} found in this scope.")
        } else {
            let spinner = SPINNER_FRAMES[(app.tick / 2) % SPINNER_FRAMES.len()];
            format!(
                "{spinner} Scanning {} root(s)... repos will appear as they are discovered.",
                app.roots_count
            )
        };
        frame.render_widget(
            Paragraph::new(message)
                .block(block)
                .alignment(Alignment::Center),
            area,
        );
        app.table_state.select(None);
        return;
    }

    app.ensure_selection_valid(options);

    let fixed_width: u16 = 32;
    let loc_width = area.width.saturating_sub(fixed_width).max(14) as usize;

    let rows: Vec<Row<'static>> = visible_indices
        .iter()
        .map(|&idx| render_repo_row(&app.items[idx], app.now, loc_width))
        .collect();

    let (size_label, age_label, source_label) = match app.sort_mode {
        SortMode::Size => ("Size↓", "Age", "Source"),
        SortMode::Age => ("Size", "Age↑", "Source"),
        SortMode::Source => ("Size", "Age", "Source↑"),
    };

    let header_cells = vec![
        Cell::from("Sel"),
        Cell::from(Text::from(size_label).alignment(Alignment::Right)),
        Cell::from(Text::from(age_label).alignment(Alignment::Right)),
        Cell::from(source_label),
        Cell::from("Workspace"),
    ];
    let widths = [
        Constraint::Length(3),
        Constraint::Length(10),
        Constraint::Length(5),
        Constraint::Length(9),
        Constraint::Min(14),
    ];

    let table_header = Row::new(header_cells).style(
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    );

    let table = Table::new(rows, widths)
        .block(block)
        .header(table_header)
        .column_spacing(1)
        .highlight_spacing(HighlightSpacing::Never)
        .row_highlight_style(
            Style::default()
                .bg(Color::Indexed(238))
                .add_modifier(Modifier::BOLD),
        );

    frame.render_stateful_widget(table, area, &mut app.table_state);

    // Render vertical scrollbar on the right border when list exceeds viewport.
    let inner_rows = area.height.saturating_sub(3) as usize;
    if visible_indices.len() > inner_rows {
        let mut sb_state = ScrollbarState::new(visible_indices.len())
            .position(app.table_state.selected().unwrap_or(0));
        let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .begin_symbol(None)
            .end_symbol(None);
        frame.render_stateful_widget(
            scrollbar,
            area.inner(Margin {
                vertical: 1,
                horizontal: 0,
            }),
            &mut sb_state,
        );
    }
}

fn render_repo_row(item: &RepoItem, now: SystemTime, max_loc_chars: usize) -> Row<'static> {
    let (cb_text, cb_color) = item.checkbox_label();
    let bytes = item.report.total_size_bytes;
    let size = format_bytes(bytes);
    let age = format_age_compact(item.report.newest_mtime, now);
    let source = item.report.source;

    let active_suffix = if item.report.is_active() {
        " [active]"
    } else {
        ""
    };
    let branch_text = item
        .report
        .head
        .as_ref()
        .and_then(|h| h.branch.as_deref())
        .map(|b| format!(" @{b}"))
        .unwrap_or_default();

    let reserved = active_suffix.len();
    let available = max_loc_chars.saturating_sub(reserved).max(10);

    let mut loc_spans: Vec<Span<'static>> = Vec::new();
    if !branch_text.is_empty() && item.semantic_label.chars().count() + 8 < available {
        let branch_budget = available.saturating_sub(item.semantic_label.chars().count());
        let branch_fit = middle_truncate(&branch_text, branch_budget);
        loc_spans.push(Span::raw(item.semantic_label.clone()));
        loc_spans.push(Span::styled(
            branch_fit,
            Style::default().fg(Color::DarkGray),
        ));
    } else {
        loc_spans.push(Span::raw(middle_truncate(&item.semantic_label, available)));
    }

    if item.report.is_active() {
        loc_spans.push(Span::styled(
            active_suffix.to_string(),
            Style::default()
                .fg(Color::LightYellow)
                .add_modifier(Modifier::BOLD),
        ));
    }

    Row::new(vec![
        Cell::from(cb_text.to_string()).style(Style::default().fg(cb_color)),
        Cell::from(Text::from(size).alignment(Alignment::Right)).style(size_style(bytes)),
        Cell::from(Text::from(age).alignment(Alignment::Right)),
        Cell::from(source.as_str().to_string()).style(
            Style::default()
                .fg(source_color(source))
                .add_modifier(Modifier::BOLD),
        ),
        Cell::from(Line::from(loc_spans)),
    ])
}

fn render_inspect_modal(frame: &mut Frame, options: &TuiOptions, app: &mut App) {
    let area = frame.area();
    let popup = centered_rect(84, 78, area);
    frame.render_widget(Clear, popup);

    let Some(idx) = app.highlighted_item_index(options) else {
        return;
    };

    let item = &app.items[idx];
    let title = format!(
        " Inspect · [{}] {} ",
        item.report.source.as_str(),
        middle_truncate(&item.semantic_label, 48)
    );

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::Cyan))
        .title(Span::styled(
            title,
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ));

    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    let sections = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(5),
            Constraint::Min(3),
            Constraint::Length(1),
        ])
        .split(inner);

    let git_info = format_git_info(&item.report);
    let age = format_age_compact(item.report.newest_mtime, app.now);
    let mut status_spans = vec![Span::styled("Status: ", Style::default().fg(Color::Cyan))];
    if item.report.active_reasons.is_empty() {
        status_spans.push(Span::styled("idle", Style::default().fg(Color::LightGreen)));
    } else {
        let reasons: Vec<&str> = item
            .report
            .active_reasons
            .iter()
            .map(|r| r.label())
            .collect();
        status_spans.push(Span::styled(
            format!("ACTIVE ({})", reasons.join(", ")),
            Style::default()
                .fg(Color::LightYellow)
                .add_modifier(Modifier::BOLD),
        ));
    }

    let meta_lines = vec![
        Line::from(vec![
            Span::styled("Path:   ", Style::default().fg(Color::Cyan)),
            Span::raw(item.full_tilde_path.clone()),
        ]),
        Line::from(vec![
            Span::styled("Git:    ", Style::default().fg(Color::Cyan)),
            Span::raw(git_info),
        ]),
        Line::from(vec![
            Span::styled("Age:    ", Style::default().fg(Color::Cyan)),
            Span::raw(format!(
                "{age}   Total: {}   Selected: {}/{}",
                format_bytes(item.report.total_size_bytes),
                item.selected_count(),
                item.report.artifacts.len()
            )),
        ]),
        Line::from(status_spans),
    ];

    frame.render_widget(
        Paragraph::new(Text::from(meta_lines)).wrap(Wrap { trim: true }),
        sections[0],
    );

    // Per-artifact table (no Share column).
    let path_budget = sections[1].width.saturating_sub(16).max(10) as usize;
    let art_rows: Vec<Row<'static>> = item
        .report
        .artifacts
        .iter()
        .zip(&item.selected_artifacts)
        .map(|(art, &sel)| {
            let (cb, cb_col) = if sel {
                ("[x]", Color::LightGreen)
            } else {
                ("[ ]", Color::DarkGray)
            };
            let rel = display_rel_path(&item.report.repo_root, &art.path);
            Row::new(vec![
                Cell::from(cb.to_string()).style(Style::default().fg(cb_col)),
                Cell::from(
                    Text::from(format_bytes(art.stats.size_bytes)).alignment(Alignment::Right),
                )
                .style(size_style(art.stats.size_bytes)),
                Cell::from(middle_truncate(&rel, path_budget)),
            ])
        })
        .collect();

    let art_header = Row::new(vec![
        Cell::from("Sel"),
        Cell::from(Text::from("Size").alignment(Alignment::Right)),
        Cell::from("Artifact Dir"),
    ])
    .style(
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    );

    let art_table = Table::new(
        art_rows,
        [
            Constraint::Length(3),
            Constraint::Length(10),
            Constraint::Min(10),
        ],
    )
    .header(art_header)
    .column_spacing(1)
    .highlight_spacing(HighlightSpacing::Never)
    .row_highlight_style(
        Style::default()
            .bg(Color::Indexed(238))
            .add_modifier(Modifier::BOLD),
    );

    frame.render_stateful_widget(art_table, sections[1], &mut app.artifact_table_state);

    let key_style = Style::default()
        .fg(Color::LightBlue)
        .add_modifier(Modifier::BOLD);
    let hint = Line::from(vec![
        Span::styled("↑↓", key_style),
        Span::raw(" move  "),
        Span::styled("Space", key_style),
        Span::raw(" toggle  "),
        Span::styled("a/n", key_style),
        Span::raw(" all/none  "),
        Span::styled("o", key_style),
        Span::raw(" open  "),
        Span::styled("c", key_style),
        Span::raw(" copy  "),
        Span::styled("Esc/i", key_style),
        Span::raw(" close"),
    ]);
    frame.render_widget(Paragraph::new(hint), sections[2]);
}

fn render_footer(frame: &mut Frame, area: Rect, app: &App) {
    let mut lines = vec![help_line(app.active_preset)];
    if area.height >= 2 {
        let status = app
            .status_notice
            .clone()
            .unwrap_or_else(|| progress_line(app));
        lines.push(Line::from(Span::styled(
            status,
            Style::default().fg(Color::DarkGray),
        )));
    }
    frame.render_widget(Paragraph::new(Text::from(lines)), area);
}

fn format_git_info(report: &RepoReport) -> String {
    report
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
        .unwrap_or_else(|| "no commits".to_string())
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

fn render_help_modal(frame: &mut Frame) {
    let area = frame.area();
    let popup = centered_rect(72, 72, area);
    frame.render_widget(Clear, popup);

    let key = |k: &'static str, desc: &'static str| {
        Line::from(vec![
            Span::styled(
                format!("  {k:<16}"),
                Style::default()
                    .fg(Color::LightBlue)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(desc),
        ])
    };

    let lines = vec![
        Line::from(Span::styled(
            "Navigation & Filtering",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )),
        key("↑/↓  j/k", "Move cursor (mouse wheel & click supported)"),
        key("g / G", "Jump to top / bottom"),
        key("PgUp / PgDn", "Scroll by page"),
        key(
            "←/→  h/l  f",
            "Switch source scope tab (All, cwd, lody, gemini, tmp...)",
        ),
        key(
            "/",
            "Live search across repo name, path, branch, and artifacts",
        ),
        key(
            "Tab",
            "Cycle sort (size / age / source); new results stay sorted",
        ),
        Line::from(""),
        Line::from(Span::styled(
            "Selection & Presets (all presets skip [active] repos)",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )),
        key(
            "Space",
            "Toggle selection (manually overrides [active] if desired)",
        ),
        key(
            "i",
            "Inspect repo details (path, git, status & individual artifacts)",
        ),
        key("1", "Select non-active artifact dirs >= 1 day old"),
        key("2", "Select non-active artifact dirs >= 7 days old"),
        key("3", "Select non-active artifact dirs >= 30 days old"),
        key("a / n", "Select all non-active / clear all in current view"),
        Line::from(""),
        Line::from(Span::styled(
            "Actions",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )),
        key("o", "Reveal highlighted repo in Finder / file manager"),
        key(
            "c",
            "Copy full repo path to clipboard (result screen: copy summary)",
        ),
        key(
            "Enter",
            "Review per-source confirmation & clean selected artifacts",
        ),
        key("q / Esc", "Quit (or close Inspector / clear active search)"),
        Line::from(""),
        Line::from(Span::styled(
            "  Press any key to close.",
            Style::default().fg(Color::DarkGray),
        )),
    ];

    frame.render_widget(
        Paragraph::new(Text::from(lines))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(Color::Cyan))
                    .title(Span::styled(
                        " Keybindings & Help ",
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD),
                    )),
            )
            .wrap(Wrap { trim: true }),
        popup,
    );
}

fn render_confirm(frame: &mut Frame, options: &TuiOptions, confirm: &ConfirmData) {
    let area = frame.area();
    let dry_run_label = if options.dry_run { " [DRY RUN]" } else { "" };

    let mut lines = vec![
        Line::from(vec![
            Span::raw("Delete "),
            Span::styled(
                format!("{} artifact dir(s)", confirm.planned_dirs),
                Style::default()
                    .fg(Color::LightRed)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(format!(
                " across {} repo(s) · est. reclaim ",
                confirm.selected_repos
            )),
            Span::styled(
                format_bytes(confirm.planned_bytes),
                Style::default()
                    .fg(Color::LightGreen)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                dry_run_label.to_string(),
                Style::default().fg(Color::LightYellow),
            ),
        ]),
        Line::from(""),
        Line::from(Span::styled(
            "Breakdown by source:",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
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

    if !confirm.top_preview.is_empty() {
        lines.push(Line::from(""));
        lines.push(
            Span::styled(
                "Largest selected workspaces:",
                Style::default().fg(Color::DarkGray),
            )
            .into(),
        );
        for (source, label, bytes) in &confirm.top_preview {
            lines.push(Line::from(vec![
                Span::styled(
                    format!("  {:>10}  ", format_bytes(*bytes)),
                    size_style(*bytes),
                ),
                Span::styled(
                    format!("[{}] ", source.as_str()),
                    Style::default().fg(source_color(*source)),
                ),
                Span::raw(label.clone()),
            ]));
        }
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
            format!(
                "⚠ WARNING: selection includes {}!",
                warn_parts.join(" and ")
            ),
            Style::default()
                .fg(Color::LightRed)
                .add_modifier(Modifier::BOLD),
        )));
    }

    lines.push(Line::from(""));
    lines.push(Line::from(vec![
        Span::styled(
            " [y] Confirm Delete ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::LightRed)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("   "),
        Span::styled(
            " [n / Esc] Cancel ",
            Style::default().fg(Color::White).bg(Color::DarkGray),
        ),
    ]));

    let popup = centered_rect(82, 68, area);
    frame.render_widget(Clear, popup);
    frame.render_widget(
        Paragraph::new(Text::from(lines))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(Color::LightRed))
                    .title(Span::styled(
                        " Confirm Cleanup ",
                        Style::default()
                            .fg(Color::LightRed)
                            .add_modifier(Modifier::BOLD),
                    )),
            )
            .alignment(Alignment::Left)
            .wrap(Wrap { trim: true }),
        popup,
    );
}

fn render_cleaning(frame: &mut Frame, options: &TuiOptions, cleaning: &CleaningData) {
    let area = frame.area();
    let popup = centered_rect(86, 44, area);
    frame.render_widget(Clear, popup);

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::Cyan))
        .title(Span::styled(
            " Cleaning ",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    let sections = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(3), Constraint::Min(4)])
        .split(inner);

    let ratio = if cleaning.total > 0 {
        (cleaning.processed as f64 / cleaning.total as f64).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let gauge = Gauge::default()
        .gauge_style(
            Style::default()
                .fg(Color::LightGreen)
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        )
        .ratio(ratio)
        .label(format!(
            "{}/{} ({:.0}%)  reclaimed {}",
            cleaning.processed,
            cleaning.total,
            ratio * 100.0,
            format_bytes(cleaning.deleted_bytes)
        ));
    frame.render_widget(gauge, sections[0]);

    let elapsed = cleaning.started_at.elapsed();
    let elapsed_str = if elapsed.as_secs() == 0 {
        format!("{}ms", elapsed.as_millis())
    } else {
        format!("{:.1}s", elapsed.as_secs_f64())
    };
    let dry_run_label = if options.dry_run { " (dry run)" } else { "" };
    let cancel_label = if cleaning.cancel_requested {
        " · canceling..."
    } else {
        ""
    };
    let current = cleaning.current.as_deref().unwrap_or("starting...");

    let info = Text::from(vec![
        Line::from(format!(
            "plan: {} dirs ({}){}  deleted: {}  skipped: {}  errors: {}  elapsed: {}{}",
            cleaning.total,
            format_bytes(cleaning.planned_bytes),
            dry_run_label,
            cleaning.deleted_paths,
            cleaning.skipped_paths,
            cleaning.error_count,
            elapsed_str,
            cancel_label
        )),
        Line::from(""),
        Line::from(vec![
            Span::styled("current: ", Style::default().fg(Color::Cyan)),
            Span::raw(current.to_string()),
        ]),
        Line::from(""),
        Line::from(Span::styled(
            "Press Ctrl+C or Esc to cancel.",
            Style::default().fg(Color::DarkGray),
        )),
    ]);

    frame.render_widget(Paragraph::new(info).wrap(Wrap { trim: true }), sections[1]);
}

fn render_result(frame: &mut Frame, app: &App) {
    let area = frame.area();
    let popup = centered_rect(84, 66, area);
    frame.render_widget(Clear, popup);

    let mut text: Vec<Line<'_>> = app
        .result_lines
        .iter()
        .map(|line| {
            if line.starts_with("Note:") {
                Line::from(Span::styled(
                    line.as_str(),
                    Style::default()
                        .fg(Color::LightYellow)
                        .add_modifier(Modifier::BOLD),
                ))
            } else if line.starts_with("deleted:") || line.starts_with("volume free") {
                Line::from(Span::styled(
                    line.as_str(),
                    Style::default().fg(Color::LightGreen),
                ))
            } else {
                Line::from(line.as_str())
            }
        })
        .collect();

    text.push(Line::from(""));
    text.push(Line::from(Span::styled(
        " c copy command(s)/summary  ·  r rescan  ·  any other key exit",
        Style::default().fg(Color::DarkGray),
    )));
    if let Some(notice) = &app.status_notice {
        text.push(Line::from(Span::styled(
            format!(" {notice}"),
            Style::default().fg(Color::LightGreen),
        )));
    }

    frame.render_widget(
        Paragraph::new(Text::from(text))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(Color::LightGreen))
                    .title(Span::styled(
                        " Cleanup Complete ",
                        Style::default()
                            .fg(Color::LightGreen)
                            .add_modifier(Modifier::BOLD),
                    )),
            )
            .wrap(Wrap { trim: true }),
        popup,
    );
}

fn format_delete_summary(
    summary: &DeleteSummary,
    dry_run: bool,
    canceled: bool,
) -> (Vec<String>, Vec<String>) {
    let dry_run_label = if dry_run { " (dry run)" } else { "" };

    let mut lines = Vec::new();
    let mut commands = Vec::new();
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
        lines.push("Reclaim space now:".to_string());
        lines.push("  tmutil thinlocalsnapshots / 999999999999 4".to_string());
        commands.push("tmutil thinlocalsnapshots / 999999999999 4".to_string());
    }

    if summary.deleted_node_modules_bytes >= 500 * 1024 * 1024 {
        lines.push(String::new());
        lines.push("Tip: if you use pnpm, reclaim unreferenced store packages:".to_string());
        lines.push("  pnpm store prune".to_string());
        commands.push("pnpm store prune".to_string());
    }

    if !summary.errors.is_empty() {
        lines.push(String::new());
        lines.push(format!("errors ({}):", summary.errors.len()));
        for (path, err) in &summary.errors {
            lines.push(format!("- {}: {err}", display_tilde_path(path)));
        }
    }

    (lines, commands)
}

fn reveal_in_file_manager(path: &Path) -> Result<()> {
    #[cfg(target_os = "macos")]
    let status = Command::new("open").arg(path).status()?;
    #[cfg(target_os = "linux")]
    let status = Command::new("xdg-open").arg(path).status()?;
    #[cfg(target_os = "windows")]
    let status = Command::new("explorer").arg(path).status()?;

    if status.success() {
        Ok(())
    } else {
        anyhow::bail!("file manager exited with {status}")
    }
}

/// Copies the explicit command list when present, otherwise the full cleanup
/// summary. Commands are stored alongside the rendered result instead of being
/// recovered from indented lines, so error text can never be mistaken for a
/// pasteable command.
fn result_copy_text(lines: &[String], commands: &[String]) -> String {
    if commands.is_empty() {
        lines.join("\n")
    } else {
        commands.join("\n")
    }
}

fn copy_to_clipboard(text: &str) -> Result<()> {
    #[cfg(target_os = "macos")]
    let mut child = Command::new("pbcopy").stdin(Stdio::piped()).spawn()?;
    #[cfg(target_os = "linux")]
    let mut child = Command::new("wl-copy")
        .stdin(Stdio::piped())
        .spawn()
        .or_else(|_| {
            Command::new("xclip")
                .args(["-selection", "clipboard"])
                .stdin(Stdio::piped())
                .spawn()
        })?;
    #[cfg(target_os = "windows")]
    let mut child = Command::new("clip").stdin(Stdio::piped()).spawn()?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(text.as_bytes())?;
    }
    let status = child.wait()?;
    if status.success() {
        Ok(())
    } else {
        anyhow::bail!("clipboard command exited with {status}")
    }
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

fn artifact_age_days(stats: &DirStats, now: SystemTime) -> Option<u64> {
    let newest = stats.newest_mtime?;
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
        if !is_size_visible(&item.report, options) || !item.is_any_selected() {
            continue;
        }
        selected_repos += 1;
        planned_dirs += item.selected_count();
        reclaim_bytes = reclaim_bytes.saturating_add(item.selected_bytes());
    }

    (planned_dirs, reclaim_bytes, selected_repos)
}

fn progress_line(app: &App) -> String {
    let elapsed = app
        .scan_elapsed_final
        .unwrap_or_else(|| app.scan_started_at.elapsed());
    let elapsed_ms = elapsed.as_millis();
    let elapsed_str = if elapsed_ms < 1000 {
        format!("{elapsed_ms}ms")
    } else {
        format!("{:.1}s", elapsed.as_secs_f64())
    };

    let state = if app.scan_done { "done" } else { "scanning" };
    format!(
        " {state} · {} repos checked · {} with artifacts ({} dirs) · {elapsed_str}",
        app.scan_checked,
        app.items.len(),
        app.artifacts_found
    )
}

fn help_line(active_preset: Option<SelectionPreset>) -> Line<'static> {
    let key_style = Style::default()
        .fg(Color::LightBlue)
        .add_modifier(Modifier::BOLD);
    let active_style = Style::default()
        .fg(Color::Black)
        .bg(Color::LightGreen)
        .add_modifier(Modifier::BOLD);

    let mut spans = vec![
        Span::raw(" "),
        Span::styled("Space", key_style),
        Span::raw(" select  "),
        Span::styled("i", key_style),
        Span::raw(" inspect  "),
    ];

    for preset in [
        SelectionPreset::OlderThan1d,
        SelectionPreset::OlderThan7d,
        SelectionPreset::OlderThan30d,
    ] {
        if active_preset == Some(preset) {
            spans.push(Span::styled(
                format!(" {} {} ", preset.key_label(), preset.label()),
                active_style,
            ));
            spans.push(Span::raw(" "));
        } else {
            spans.push(Span::styled(preset.key_label(), key_style));
            spans.push(Span::raw(format!(" {}  ", preset.label())));
        }
    }

    spans.extend([
        Span::styled("/", key_style),
        Span::raw(" search  "),
        Span::styled("Tab", key_style),
        Span::raw(" sort  "),
        Span::styled("⏎", key_style),
        Span::raw(" clean  "),
        Span::styled("?", key_style),
        Span::raw(" help  "),
        Span::styled("q", key_style),
        Span::raw(" quit"),
    ]);

    Line::from(spans)
}

fn spawn_clean_worker(
    targets: Vec<DeleteTarget>,
    dry_run: bool,
    worker_threads: Option<usize>,
    cancel: Arc<AtomicBool>,
    tx: mpsc::Sender<AppEvent>,
) {
    thread::spawn(move || {
        let mut last_processed = 0usize;
        let total = targets.len();

        let summary = execute_delete_with_progress(
            &targets,
            dry_run,
            worker_threads,
            || cancel.load(Ordering::Relaxed),
            |progress| {
                last_processed = progress.processed;
                let idx = progress.processed.saturating_sub(1);
                let current = targets.get(idx).cloned().unwrap_or_else(|| DeleteTarget {
                    source: SourceKind::Root,
                    repo_root: PathBuf::new(),
                    path: PathBuf::new(),
                    planned_bytes: 0,
                    planned_entries: 0,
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
        execute!(stdout, EnterAlternateScreen, EnableMouseCapture, Hide)
            .context("enter alternate screen failed")?;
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
        let _ = execute!(stdout, Show, DisableMouseCapture, LeaveAlternateScreen);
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
            artifacts: vec![
                ArtifactRecord {
                    path: PathBuf::from(format!("{repo}/target")),
                    stats: DirStats {
                        size_bytes: bytes,
                        newest_mtime: Some(mtime),
                        entries: 1,
                    },
                },
                ArtifactRecord {
                    path: PathBuf::from(format!("{repo}/node_modules")),
                    stats: DirStats {
                        size_bytes: bytes / 10,
                        newest_mtime: Some(mtime),
                        entries: 1,
                    },
                },
            ],
            total_size_bytes: bytes + bytes / 10,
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
        let mut app = App::new(now, 3, None);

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

        assert_eq!(app.items[0].report.repo_root, PathBuf::from("/tmp/live"));
        assert_eq!(app.items[1].report.repo_root, PathBuf::from("/gemini/wt1"));
        assert!(app.items.iter().all(|i| !i.is_any_selected()));

        // Preset 3 (>30d all)
        app.apply_preset(&options, SelectionPreset::OlderThan30d);
        let selected_30d: Vec<PathBuf> = app
            .items
            .iter()
            .filter(|i| i.is_fully_selected())
            .map(|i| i.report.repo_root.clone())
            .collect();
        assert_eq!(selected_30d, vec![PathBuf::from("/code/old")]);

        // Preset 1 (>1d across all sources)
        app.apply_preset(&options, SelectionPreset::OlderThan1d);
        let selected: Vec<PathBuf> = app
            .items
            .iter()
            .filter(|i| i.is_fully_selected())
            .map(|i| i.report.repo_root.clone())
            .collect();
        assert_eq!(
            selected,
            vec![
                PathBuf::from("/gemini/wt1"),
                PathBuf::from("/codex/wt2"),
                PathBuf::from("/code/old")
            ]
        );

        // Search filter narrows visible items and supports per-artifact partial toggle via Inspector modal.
        app.search_query = "wt1".to_string();
        app.ensure_selection_valid(&options);
        assert_eq!(app.visible_indices(&options).len(), 1);

        // Open Inspector modal and toggle only the second artifact off -> partial selection `[~]`.
        app.open_inspector(&options);
        assert!(matches!(app.screen, Screen::Inspect));
        app.move_artifact_cursor_by(&options, 1);
        app.toggle_current_artifact(&options);
        let item = app.highlighted_item(&options).unwrap();
        assert_eq!(item.checkbox_label().0, "[~]");
        assert_eq!(item.selected_count(), 1);
        assert_eq!(item.selected_bytes(), 20_000);
    }

    #[test]
    fn follow_up_commands_are_plain_pasteable_lines() {
        let summary = DeleteSummary {
            planned_paths: 1,
            planned_bytes: 1,
            deleted_paths: 1,
            deleted_bytes: 600 * 1024 * 1024,
            deleted_node_modules_bytes: 600 * 1024 * 1024,
            macos_local_snapshots: Some(2),
            ..DeleteSummary::default()
        };
        let (lines, commands) = format_delete_summary(&summary, false, false);
        let copied = result_copy_text(&lines, &commands);
        assert_eq!(
            copied,
            "tmutil thinlocalsnapshots / 999999999999 4\npnpm store prune"
        );
        assert!(
            !copied.contains('`'),
            "copied commands must not include markdown backticks"
        );
        assert!(!lines.iter().any(|line| line.starts_with("Press ")));
    }

    #[test]
    fn result_copy_text_uses_explicit_commands_then_falls_back_to_summary() {
        // An indented error line must not be mistaken for a command.
        let lines = vec![
            "errors (1):".to_string(),
            "  indented error text".to_string(),
        ];
        let commands = vec!["pnpm store prune".to_string()];
        assert_eq!(result_copy_text(&lines, &commands), "pnpm store prune");

        let summary_only = vec![
            "planned: 1 dirs, est. reclaim 1.0 GiB".to_string(),
            "deleted: 1 dirs, removed 1.0 GiB".to_string(),
        ];
        let copied = result_copy_text(&summary_only, &[]);
        assert!(copied.contains("planned:"));
        assert!(copied.contains("deleted:"));
    }

    #[test]
    fn esc_clearing_search_cancels_pending_streaming_preset() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(400 * 86_400);
        let options = TuiOptions {
            min_size_bytes: 1024,
            dry_run: true,
        };
        let mut app = App::new(now, 1, None);

        app.search_query = "old".to_string();
        app.apply_preset(&options, SelectionPreset::OlderThan1d);
        assert!(app.active_preset.is_some());

        handle_key_main(
            &options,
            &mut app,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        )
        .unwrap();
        assert!(app.search_query.is_empty());
        assert!(app.active_preset.is_none());
    }

    #[test]
    fn skipped_active_only_counts_repos_with_matching_artifacts() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(400 * 86_400);
        let options = TuiOptions {
            min_size_bytes: 1024,
            dry_run: true,
        };

        let mut app = App::new(now, 1, None);
        app.insert_repo(
            &options,
            make_report(
                SourceKind::Tmp,
                "/tmp/old-active",
                10_000,
                40,
                now,
                vec![ActiveReason::RunningProcess],
            ),
        );
        app.apply_preset(&options, SelectionPreset::OlderThan30d);
        assert!(
            app.status_notice
                .as_deref()
                .unwrap()
                .contains("skipped 1 active")
        );

        // A recently modified active repo has no artifact older than 30 days,
        // so it should not be reported as "skipped active" by preset 3.
        let mut app = App::new(now, 1, None);
        app.insert_repo(
            &options,
            make_report(
                SourceKind::Tmp,
                "/tmp/fresh-active",
                10_000,
                0,
                now,
                vec![ActiveReason::RunningProcess],
            ),
        );
        app.apply_preset(&options, SelectionPreset::OlderThan30d);
        assert!(!app.status_notice.as_deref().unwrap().contains("skipped"));
    }

    #[test]
    fn preset_selects_by_artifact_age_and_clears_hidden_selection() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(400 * 86_400);
        let options = TuiOptions {
            min_size_bytes: 1024,
            dry_run: true,
        };
        let mut app = App::new(now, 1, None);

        // Old `target` + freshly installed `node_modules` in the same repo.
        let mut mixed = make_report(SourceKind::Gemini, "/gemini/mixed", 10_000, 10, now, vec![]);
        mixed.artifacts[1].stats.newest_mtime = Some(now - Duration::from_secs(3600));
        app.insert_repo(&options, mixed);

        // Selected before the search filter hides it; the preset must clear it
        // globally rather than leave an invisible selection behind.
        app.insert_repo(
            &options,
            make_report(SourceKind::Codex, "/codex/hidden", 20_000, 20, now, vec![]),
        );
        app.select_visible(&options, true);
        assert!(app.items.iter().all(|item| item.is_fully_selected()));

        app.search_query = "mixed".to_string();
        app.ensure_selection_valid(&options);
        app.apply_preset(&options, SelectionPreset::OlderThan1d);

        let mixed = app
            .items
            .iter()
            .find(|item| item.report.repo_root.as_path() == Path::new("/gemini/mixed"))
            .unwrap();
        assert!(mixed.selected_artifacts[0], "old target should be selected");
        assert!(
            !mixed.selected_artifacts[1],
            "fresh node_modules must not be selected by a >1d preset"
        );
        assert_eq!(mixed.selected_count(), 1);

        let hidden = app
            .items
            .iter()
            .find(|item| item.report.repo_root.as_path() == Path::new("/codex/hidden"))
            .unwrap();
        assert!(
            !hidden.is_any_selected(),
            "hidden rows must be cleared by a preset"
        );
    }

    #[test]
    fn preset_applies_to_results_streamed_after_keypress() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(400 * 86_400);
        let options = TuiOptions {
            min_size_bytes: 1024,
            dry_run: true,
        };
        let mut app = App::new(now, 1, None);

        // User presses `1` before any row has arrived.
        app.apply_preset(&options, SelectionPreset::OlderThan1d);

        app.insert_repo(
            &options,
            make_report(SourceKind::Lody, "/lody/old", 10_000, 10, now, vec![]),
        );
        assert!(app.items[0].is_fully_selected());

        app.insert_repo(
            &options,
            make_report(SourceKind::Lody, "/lody/fresh", 10_000, 0, now, vec![]),
        );
        assert!(
            !app.items
                .iter()
                .find(|item| item.report.repo_root.as_path() == Path::new("/lody/fresh"))
                .unwrap()
                .is_any_selected()
        );

        app.apply_scan_event(&options, ScanEvent::Finished);
        assert!(
            app.status_notice
                .as_deref()
                .unwrap()
                .contains("selected 2 dir(s) in 1 repo(s)")
        );

        // A manual selection change cancels the pending preset for later rows.
        app.select_visible(&options, false);
        app.insert_repo(
            &options,
            make_report(SourceKind::Lody, "/lody/later", 10_000, 20, now, vec![]),
        );
        assert!(
            !app.items
                .iter()
                .find(|item| item.report.repo_root.as_path() == Path::new("/lody/later"))
                .unwrap()
                .is_any_selected()
        );
    }

    #[test]
    fn streaming_insert_keeps_active_sort_and_cursor_pinned() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(400 * 86_400);
        let options = TuiOptions {
            min_size_bytes: 1024,
            dry_run: true,
        };
        let mut app = App::new(now, 2, None);

        app.insert_repo(
            &options,
            make_report(SourceKind::Cwd, "/repo/mid", 10_000, 10, now, vec![]),
        );
        app.insert_repo(
            &options,
            make_report(SourceKind::Lody, "/repo/small", 2_000, 40, now, vec![]),
        );

        // User moves cursor to `/repo/small` and switches sort mode to Age (oldest first) while scan is still running.
        app.move_cursor_by(&options, 1);
        assert_eq!(
            app.selected_repo_root(&options),
            Some(PathBuf::from("/repo/small"))
        );
        app.toggle_sort_mode(&options);
        assert_eq!(app.sort_mode, SortMode::Age);
        assert_eq!(
            app.selected_repo_root(&options),
            Some(PathBuf::from("/repo/small"))
        );

        // New repo arrives during streaming scan: oldest (90d) should sort to index 0,
        // middle (20d) to index 2, and cursor must stay pinned to `/repo/small`!
        app.insert_repo(
            &options,
            make_report(SourceKind::Gemini, "/repo/oldest", 5_000, 90, now, vec![]),
        );
        app.insert_repo(
            &options,
            make_report(SourceKind::Codex, "/repo/mid-age", 50_000, 20, now, vec![]),
        );

        let order: Vec<PathBuf> = app
            .items
            .iter()
            .map(|i| i.report.repo_root.clone())
            .collect();
        assert_eq!(
            order,
            vec![
                PathBuf::from("/repo/oldest"),
                PathBuf::from("/repo/small"),
                PathBuf::from("/repo/mid-age"),
                PathBuf::from("/repo/mid"),
            ]
        );
        assert_eq!(
            app.selected_repo_root(&options),
            Some(PathBuf::from("/repo/small"))
        );
    }

    #[test]
    fn manual_single_toggle_keeps_streaming_preset_active_for_later_rows() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(400 * 86_400);
        let options = TuiOptions {
            min_size_bytes: 1024,
            dry_run: true,
        };
        let mut app = App::new(now, 2, None);

        app.apply_preset(&options, SelectionPreset::OlderThan1d);

        app.insert_repo(
            &options,
            make_report(SourceKind::Lody, "/lody/first", 20_000, 10, now, vec![]),
        );
        assert!(app.items[0].is_fully_selected());

        // Single-repo toggle unselects `/lody/first`, while keeping the streaming preset active.
        app.toggle_current(&options);
        assert!(!app.items[0].is_any_selected());
        assert_eq!(app.active_preset, Some(SelectionPreset::OlderThan1d));

        // A 93-day CWD project arriving later must still be selected automatically.
        app.insert_repo(
            &options,
            make_report(SourceKind::Cwd, "/code/93d-proj", 10_000, 93, now, vec![]),
        );
        let toggled = app
            .items
            .iter()
            .find(|i| i.report.repo_root.as_path() == Path::new("/lody/first"))
            .unwrap();
        let old_cwd = app
            .items
            .iter()
            .find(|i| i.report.repo_root.as_path() == Path::new("/code/93d-proj"))
            .unwrap();
        assert!(!toggled.is_any_selected());
        assert!(old_cwd.is_fully_selected());

        // An active 93-day repo arriving later is skipped and reflected immediately in notice.
        app.insert_repo(
            &options,
            make_report(
                SourceKind::Tmp,
                "/tmp/active-93d",
                5_000,
                93,
                now,
                vec![ActiveReason::RunningProcess],
            ),
        );
        let streaming_notice = app.status_notice.as_deref().unwrap();
        assert!(streaming_notice.contains("in 1 repo(s) so far"));
        assert!(streaming_notice.contains("skipped 1 active"));

        app.apply_scan_event(&options, ScanEvent::Finished);
        let final_notice = app.status_notice.as_deref().unwrap();
        assert!(final_notice.contains("selected 2 dir(s) in 1 repo(s)"));
        assert!(final_notice.contains("skipped 1 active"));

        // Once the scan has finished, a single toggle exits the preset indicator.
        app.toggle_current(&options);
        assert!(app.active_preset.is_none());
    }

    #[test]
    fn streaming_preset_finished_notice_preserves_in_view_and_skipped_active() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(400 * 86_400);
        let options = TuiOptions {
            min_size_bytes: 1024,
            dry_run: true,
        };
        let mut app = App::new(now, 2, None);
        app.scope_filter = Some(SourceKind::Cwd);

        app.apply_preset(&options, SelectionPreset::OlderThan1d);

        app.insert_repo(
            &options,
            make_report(SourceKind::Cwd, "/code/93d-idle", 10_000, 93, now, vec![]),
        );
        app.insert_repo(
            &options,
            make_report(
                SourceKind::Cwd,
                "/code/93d-active",
                10_000,
                93,
                now,
                vec![ActiveReason::RunningProcess],
            ),
        );
        app.insert_repo(
            &options,
            make_report(
                SourceKind::Lody,
                "/lody/93d-hidden",
                10_000,
                93,
                now,
                vec![],
            ),
        );

        let cwd_idle = app
            .items
            .iter()
            .find(|i| i.report.repo_root.as_path() == Path::new("/code/93d-idle"))
            .unwrap();
        let lody_hidden = app
            .items
            .iter()
            .find(|i| i.report.repo_root.as_path() == Path::new("/lody/93d-hidden"))
            .unwrap();
        assert!(cwd_idle.is_fully_selected());
        assert!(!lody_hidden.is_any_selected());

        app.apply_scan_event(&options, ScanEvent::Finished);
        let notice = app.status_notice.as_deref().unwrap();
        assert!(notice.contains("in view"));
        assert!(notice.contains("skipped 1 active"));
    }

    #[test]
    fn scope_change_during_streaming_preset_pauses_with_notice() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(400 * 86_400);
        let options = TuiOptions {
            min_size_bytes: 1024,
            dry_run: true,
        };
        let mut app = App::new(now, 2, None);

        app.insert_repo(
            &options,
            make_report(SourceKind::Cwd, "/code/a", 10_000, 10, now, vec![]),
        );
        app.insert_repo(
            &options,
            make_report(SourceKind::Lody, "/lody/b", 20_000, 10, now, vec![]),
        );

        app.apply_preset(&options, SelectionPreset::OlderThan1d);
        assert_eq!(app.active_preset, Some(SelectionPreset::OlderThan1d));

        app.cycle_scope(&options, 1);
        assert!(app.active_preset.is_none());
        let notice = app.status_notice.as_deref().unwrap();
        assert!(notice.contains("paused"));
        assert!(notice.contains("1"));
    }
}
