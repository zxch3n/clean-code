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
        format_semantic_location, middle_truncate, render_proportional_bar,
    },
    report::{RepoReport, build_repo_report},
    scan::{ArtifactMatcher, ShardedInodeSet, stream_plan_repo_batches},
    sources::{ScanPlan, SourceKind},
};

const WIDE_SPLIT_THRESHOLD: u16 = 112;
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
                        Action::Quit => break,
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

    App::new(now, plan.attribution_roots.len())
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
enum FocusPane {
    Repos,
    Artifacts,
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
        for flag in &mut self.selected_artifacts {
            *flag = value;
        }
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
    sort_frozen: bool,
    unsorted_arrivals: usize,
    scope_filter: Option<SourceKind>,

    search_active: bool,
    search_query: String,

    focus: FocusPane,
    items: Vec<RepoItem>,
    table_state: TableState,
    artifact_table_state: TableState,
    last_table_rect: Rect,

    screen: Screen,
    result_lines: Vec<String>,
    status_notice: Option<String>,

    scan_started_at: Instant,
    scan_elapsed_final: Option<Duration>,
    scan_checked: usize,
    scan_done: bool,
    artifacts_found: usize,
}

impl App {
    fn new(now: SystemTime, roots_count: usize) -> Self {
        let mut table_state = TableState::default();
        table_state.select(None);
        let mut artifact_table_state = TableState::default();
        artifact_table_state.select(None);

        Self {
            now,
            roots_count,
            tick: 0,
            sort_mode: SortMode::Size,
            sort_frozen: false,
            unsorted_arrivals: 0,
            scope_filter: None,
            search_active: false,
            search_query: String::new(),
            focus: FocusPane::Repos,
            items: Vec::new(),
            table_state,
            artifact_table_state,
            last_table_rect: Rect::default(),
            screen: Screen::Main,
            result_lines: Vec::new(),
            status_notice: None,
            scan_started_at: Instant::now(),
            scan_elapsed_final: None,
            scan_checked: 0,
            scan_done: false,
            artifacts_found: 0,
        }
    }

    fn toggle_sort_mode(&mut self, options: &TuiOptions) {
        self.sort_mode = self.sort_mode.next();
        self.sort_frozen = false;
        self.unsorted_arrivals = 0;
        self.status_notice = Some(format!("Sorted by {}", self.sort_mode.label()));
        self.sort_keep_cursor(options);
    }

    fn resort_now(&mut self, options: &TuiOptions) {
        self.sort_frozen = false;
        self.unsorted_arrivals = 0;
        self.status_notice = Some(format!("Re-sorted by {}", self.sort_mode.label()));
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

        self.items.push(RepoItem::from_report(report));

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
        scopes.push(None);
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
        self.focus = FocusPane::Repos;
        self.status_notice = None;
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
            self.focus = FocusPane::Repos;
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
        self.mark_user_interacted();
        match self.focus {
            FocusPane::Repos => {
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
            FocusPane::Artifacts => {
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
        }
    }

    fn toggle_current(&mut self, options: &TuiOptions) {
        self.mark_user_interacted();
        let Some(idx) = self.highlighted_item_index(options) else {
            return;
        };
        match self.focus {
            FocusPane::Repos => {
                self.items[idx].toggle_all();
                self.status_notice = None;
            }
            FocusPane::Artifacts => {
                let art_idx = self.artifact_table_state.selected().unwrap_or(0);
                self.items[idx].toggle_artifact(art_idx);
                self.status_notice = None;
            }
        }
    }

    fn toggle_focus_artifacts(&mut self, options: &TuiOptions) {
        if self.highlighted_item(options).is_none() {
            self.focus = FocusPane::Repos;
            return;
        }
        self.focus = match self.focus {
            FocusPane::Repos => {
                self.sync_artifact_cursor(options);
                FocusPane::Artifacts
            }
            FocusPane::Artifacts => FocusPane::Repos,
        };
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
        self.mark_user_interacted();
        let visible = self.visible_indices(options);
        let mut matched = 0usize;
        let mut skipped_active = 0usize;

        for idx in &visible {
            self.items[*idx].set_all_selected(false);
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

            self.items[idx].set_all_selected(true);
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
        by_source.sort_by(|a, b| b.3.cmp(&a.3));

        top_preview.sort_by(|a, b| b.2.cmp(&a.2));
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
enum Screen {
    Main,
    Help,
    Confirm(ConfirmData),
    Cleaning(CleaningData),
    Result,
}

#[derive(Debug, Clone, Copy)]
enum ScreenKind {
    Main,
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
                    app.mark_user_interacted();
                    app.focus = FocusPane::Repos;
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
        ScreenKind::Help => {
            app.screen = Screen::Main;
            Ok(Action::Continue)
        }
        ScreenKind::Confirm => handle_key_confirm(options, scan_cancel, clean_cancel, tx, app, key),
        ScreenKind::Cleaning => handle_key_cleaning(clean_cancel, app, key),
        ScreenKind::Result => match key.code {
            KeyCode::Char('r') | KeyCode::Char('b') => Ok(Action::Rescan),
            _ => Ok(Action::Quit),
        },
    }
}

fn handle_key_main(options: &TuiOptions, app: &mut App, key: KeyEvent) -> Result<Action> {
    if app.search_active {
        match key.code {
            KeyCode::Esc => {
                app.search_active = false;
                app.search_query.clear();
                app.ensure_selection_valid(options);
            }
            KeyCode::Enter => {
                app.search_active = false;
                app.ensure_selection_valid(options);
            }
            KeyCode::Backspace => {
                app.search_query.pop();
                app.ensure_selection_valid(options);
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                app.search_query.clear();
                app.ensure_selection_valid(options);
            }
            KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                app.search_query.push(ch);
                app.ensure_selection_valid(options);
            }
            _ => {}
        }
        return Ok(Action::Continue);
    }

    match key.code {
        KeyCode::Char('q') => return Ok(Action::Quit),
        KeyCode::Esc => {
            if app.focus == FocusPane::Artifacts {
                app.focus = FocusPane::Repos;
            } else if !app.search_query.is_empty() {
                app.search_query.clear();
                app.ensure_selection_valid(options);
            } else {
                return Ok(Action::Quit);
            }
        }
        KeyCode::Char('/') => {
            app.mark_user_interacted();
            app.search_active = true;
            app.focus = FocusPane::Repos;
        }
        KeyCode::Char('?') => {
            app.screen = Screen::Help;
        }
        KeyCode::Char('i') => app.toggle_focus_artifacts(options),
        KeyCode::Up | KeyCode::Char('k') => app.move_cursor_by(options, -1),
        KeyCode::Down | KeyCode::Char('j') => app.move_cursor_by(options, 1),
        KeyCode::Char('g') => app.move_cursor_by(options, isize::MIN / 2),
        KeyCode::Char('G') => app.move_cursor_by(options, isize::MAX / 2),
        KeyCode::PageUp => app.move_cursor_by(options, -12),
        KeyCode::PageDown => app.move_cursor_by(options, 12),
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
                    "Nothing selected. Press Space, 1 (>1d), 2 (>7d), 3 (>180d), or a (all)."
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
        Screen::Help => render_help_modal(frame),
        Screen::Confirm(confirm) => render_confirm(frame, options, confirm),
        Screen::Cleaning(cleaning) => render_cleaning(frame, options, cleaning),
        Screen::Result => render_result(frame, app),
    }
}

fn render_main(frame: &mut Frame, options: &TuiOptions, app: &mut App) {
    let area = frame.area();
    let is_wide = area.width >= WIDE_SPLIT_THRESHOLD;

    let outer = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3), // Top bar + scopes + search/summary
            Constraint::Min(6),    // Body (Master table + Inspector)
            Constraint::Length(2), // Footer (keys + status)
        ])
        .split(area);

    render_top_bar(frame, outer[0], options, app);

    if is_wide {
        let panes = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(63), Constraint::Percentage(37)])
            .split(outer[1]);

        render_repo_table(frame, panes[0], options, app);
        render_side_inspector(frame, panes[1], options, app);
    } else {
        let inspector_height = if outer[1].height < 14 { 3 } else { 5 };
        let panes = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(5), Constraint::Length(inspector_height)])
            .split(outer[1]);

        render_repo_table(frame, panes[0], options, app);
        render_bottom_inspector(frame, panes[1], options, app);
    }

    render_footer(frame, outer[2], app);
}

fn render_top_bar(frame: &mut Frame, area: Rect, options: &TuiOptions, app: &App) {
    let (planned_dirs, reclaim_bytes, selected_repos) = summarize_selection(&app.items, options);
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
    let active_repos = app
        .items
        .iter()
        .filter(|i| is_size_visible(&i.report, options) && i.report.is_active())
        .count();

    let mut title_spans = vec![
        Span::styled(
            " clean-my-code ",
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
            "{} ({total_visible_repos} repos)",
            format_bytes(total_visible_bytes)
        ),
        Style::default().add_modifier(Modifier::BOLD),
    ));

    if selected_repos > 0 {
        title_spans.push(Span::raw("  │  "));
        title_spans.push(Span::styled(
            format!(
                "Selected: {} ({planned_dirs} dirs / {selected_repos} repos)",
                format_bytes(reclaim_bytes)
            ),
            Style::default()
                .fg(Color::LightGreen)
                .add_modifier(Modifier::BOLD),
        ));
    } else {
        title_spans.push(Span::styled(
            format!(
                "  │  sort:{}  show>={}",
                app.sort_mode.label(),
                format_bytes(options.min_size_bytes)
            ),
            Style::default().fg(Color::DarkGray),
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

    if app.sort_frozen && app.unsorted_arrivals > 0 {
        title_spans.push(Span::styled(
            format!("  (+{} new, 'r' re-sort)", app.unsorted_arrivals),
            Style::default().fg(Color::LightYellow),
        ));
    }

    let line3 = if app.search_active {
        Line::from(vec![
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
                "   (Enter lock filter · Esc clear)",
                Style::default().fg(Color::DarkGray),
            ),
        ])
    } else if !app.search_query.is_empty() {
        let shown = app.visible_indices(options).len();
        Line::from(vec![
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
        ])
    } else {
        let active_str = if active_repos > 0 {
            format!(" · {active_repos} active protected")
        } else {
            String::new()
        };
        Line::from(Span::styled(
            format!(
                " {} root(s) scanned{active_str} · press / to search · i to toggle individual artifacts · ? help",
                app.roots_count
            ),
            Style::default().fg(Color::DarkGray),
        ))
    };

    let header = Paragraph::new(Text::from(vec![
        Line::from(title_spans),
        render_scope_bar(app, options),
        line3,
    ]));
    frame.render_widget(header, area);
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
        " Scopes ",
        Style::default().fg(Color::DarkGray),
    )];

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
    let is_focused = app.focus == FocusPane::Repos;
    let border_color = if is_focused {
        Color::Cyan
    } else {
        Color::DarkGray
    };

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

    let max_bytes = visible_indices
        .iter()
        .map(|&idx| app.items[idx].report.total_size_bytes)
        .max()
        .unwrap_or(0);

    let show_bar = area.width >= 68;
    let fixed_width: u16 = if show_bar { 40 } else { 32 };
    let loc_width = area.width.saturating_sub(fixed_width).max(14) as usize;

    let rows: Vec<Row<'static>> = visible_indices
        .iter()
        .map(|&idx| render_repo_row(&app.items[idx], app.now, max_bytes, show_bar, loc_width))
        .collect();

    let (size_label, age_label, source_label) = match app.sort_mode {
        SortMode::Size => ("Size↓", "Age", "Source"),
        SortMode::Age => ("Size", "Age↑", "Source"),
        SortMode::Source => ("Size", "Age", "Source↑"),
    };

    let mut header_cells = vec![
        Cell::from("Sel"),
        Cell::from(Text::from(size_label).alignment(Alignment::Right)),
    ];
    let mut widths: Vec<Constraint> = vec![Constraint::Length(3), Constraint::Length(10)];

    if show_bar {
        header_cells.push(Cell::from("Share"));
        widths.push(Constraint::Length(6));
    }

    header_cells.push(Cell::from(
        Text::from(age_label).alignment(Alignment::Right),
    ));
    header_cells.push(Cell::from(source_label));
    header_cells.push(Cell::from("Workspace"));
    widths.push(Constraint::Length(5));
    widths.push(Constraint::Length(9));
    widths.push(Constraint::Min(14));

    let table_header = Row::new(header_cells).style(
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    );

    let highlight_bg = if is_focused {
        Color::Indexed(238)
    } else {
        Color::Indexed(235)
    };

    let table = Table::new(rows, widths)
        .block(block)
        .header(table_header)
        .column_spacing(1)
        .highlight_spacing(HighlightSpacing::Never)
        .row_highlight_style(
            Style::default()
                .bg(highlight_bg)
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

fn render_repo_row(
    item: &RepoItem,
    now: SystemTime,
    max_bytes: u64,
    show_bar: bool,
    max_loc_chars: usize,
) -> Row<'static> {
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

    let mut cells = vec![
        Cell::from(cb_text.to_string()).style(Style::default().fg(cb_color)),
        Cell::from(Text::from(size).alignment(Alignment::Right)).style(size_style(bytes)),
    ];

    if show_bar {
        let bar = render_proportional_bar(bytes, max_bytes, 6);
        cells.push(Cell::from(bar).style(size_style(bytes)));
    }

    cells.push(Cell::from(Text::from(age).alignment(Alignment::Right)));
    cells.push(
        Cell::from(source.as_str().to_string()).style(
            Style::default()
                .fg(source_color(source))
                .add_modifier(Modifier::BOLD),
        ),
    );
    cells.push(Cell::from(Line::from(loc_spans)));

    Row::new(cells)
}

fn render_side_inspector(frame: &mut Frame, area: Rect, options: &TuiOptions, app: &mut App) {
    let is_focused = app.focus == FocusPane::Artifacts;
    let border_color = if is_focused {
        Color::LightYellow
    } else {
        Color::DarkGray
    };
    let title = if is_focused {
        " Inspector · Artifacts [ACTIVE — Space toggle, Esc back] "
    } else {
        " Inspector (press 'i' to toggle artifacts) "
    };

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

    let inner = block.inner(area);
    frame.render_widget(block, area);

    let Some(idx) = app.highlighted_item_index(options) else {
        frame.render_widget(
            Paragraph::new("Select a workspace to inspect its full path and artifacts.")
                .style(Style::default().fg(Color::DarkGray))
                .wrap(Wrap { trim: true }),
            inner,
        );
        return;
    };

    let item = &app.items[idx];
    let sections = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(7), Constraint::Min(3)])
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
            Span::styled(
                format!("[{}] ", item.report.source.as_str()),
                Style::default()
                    .fg(source_color(item.report.source))
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                item.semantic_label.clone(),
                Style::default().add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from(vec![
            Span::styled("Path: ", Style::default().fg(Color::Cyan)),
            Span::raw(item.full_tilde_path.clone()),
        ]),
        Line::from(vec![
            Span::styled("Git:  ", Style::default().fg(Color::Cyan)),
            Span::raw(git_info),
        ]),
        Line::from(vec![
            Span::styled("Age:  ", Style::default().fg(Color::Cyan)),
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

    // Per-artifact table.
    let max_art_bytes = item
        .report
        .artifacts
        .iter()
        .map(|a| a.stats.size_bytes)
        .max()
        .unwrap_or(0);
    let path_budget = sections[1].width.saturating_sub(22).max(8) as usize;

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
            let bar = render_proportional_bar(art.stats.size_bytes, max_art_bytes, 5);
            Row::new(vec![
                Cell::from(cb.to_string()).style(Style::default().fg(cb_col)),
                Cell::from(
                    Text::from(format_bytes(art.stats.size_bytes)).alignment(Alignment::Right),
                )
                .style(size_style(art.stats.size_bytes)),
                Cell::from(bar).style(size_style(art.stats.size_bytes)),
                Cell::from(middle_truncate(&rel, path_budget)),
            ])
        })
        .collect();

    let art_header = Row::new(vec![
        Cell::from("Sel"),
        Cell::from(Text::from("Size").alignment(Alignment::Right)),
        Cell::from("Share"),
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
            Constraint::Length(5),
            Constraint::Min(8),
        ],
    )
    .header(art_header)
    .column_spacing(1)
    .highlight_spacing(HighlightSpacing::Never)
    .row_highlight_style(if is_focused {
        Style::default()
            .bg(Color::Indexed(238))
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default()
    });

    frame.render_stateful_widget(art_table, sections[1], &mut app.artifact_table_state);
}

fn render_bottom_inspector(frame: &mut Frame, area: Rect, options: &TuiOptions, app: &App) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::DarkGray))
        .title(Span::styled(
            " Inspector ",
            Style::default().fg(Color::Cyan),
        ));

    let Some(item) = app.highlighted_item(options) else {
        frame.render_widget(Paragraph::new("No workspace selected.").block(block), area);
        return;
    };

    let path_line = Line::from(vec![
        Span::styled("Path: ", Style::default().fg(Color::Cyan)),
        Span::raw(item.full_tilde_path.clone()),
    ]);

    if area.height <= 3 {
        frame.render_widget(
            Paragraph::new(Text::from(vec![path_line])).block(block),
            area,
        );
        return;
    }

    let max_shown = 5;
    let mut parts: Vec<String> = item
        .report
        .artifacts
        .iter()
        .zip(&item.selected_artifacts)
        .take(max_shown)
        .map(|(a, &sel)| {
            let mark = if sel { "✓" } else { "" };
            format!(
                "{mark}{} ({})",
                display_rel_path(&item.report.repo_root, &a.path),
                format_bytes(a.stats.size_bytes)
            )
        })
        .collect();
    if item.report.artifacts.len() > max_shown {
        parts.push(format!("+{} more", item.report.artifacts.len() - max_shown));
    }

    let artifacts_line = Line::from(vec![
        Span::styled(
            format!("Artifacts ({}): ", item.report.artifacts.len()),
            Style::default().fg(Color::Cyan),
        ),
        Span::raw(parts.join(", ")),
    ]);

    let mut meta_spans = vec![
        Span::styled("Git: ", Style::default().fg(Color::Cyan)),
        Span::raw(format_git_info(&item.report)),
        Span::raw("   "),
        Span::styled("Status: ", Style::default().fg(Color::Cyan)),
    ];
    if item.report.active_reasons.is_empty() {
        meta_spans.push(Span::styled("idle", Style::default().fg(Color::LightGreen)));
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

    frame.render_widget(
        Paragraph::new(Text::from(vec![
            path_line,
            artifacts_line,
            Line::from(meta_spans),
        ]))
        .block(block),
        area,
    );
}

fn render_footer(frame: &mut Frame, area: Rect, app: &App) {
    let status = app
        .status_notice
        .clone()
        .unwrap_or_else(|| progress_line(app));
    let footer = Paragraph::new(Text::from(vec![
        help_line(),
        Line::from(Span::styled(status, Style::default().fg(Color::DarkGray))),
    ]));
    frame.render_widget(footer, area);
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
            "Tab / r",
            "Cycle sort (size / age / source) · 'r' re-sorts frozen list",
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
            "Focus Inspector artifact list to toggle individual dirs",
        ),
        key("1", "Preset: non-active agent/tmp repos >= 1 day old"),
        key("2", "Preset: non-active agent/tmp repos >= 7 days old"),
        key("3", "Preset: non-active repos (any source) >= 180 days old"),
        key("a / n", "Select all non-active / clear all in current view"),
        Line::from(""),
        Line::from(Span::styled(
            "Actions",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )),
        key("o", "Reveal highlighted repo in Finder / file manager"),
        key("c", "Copy full repo path to clipboard"),
        key(
            "Enter",
            "Review per-source confirmation & clean selected artifacts",
        ),
        key(
            "q / Esc",
            "Quit (or exit artifact focus / clear active search)",
        ),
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

    let text: Vec<Line<'_>> = app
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
    lines.push("Press 'r' to rescan, or any other key to exit.".to_string());
    lines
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

fn help_line() -> Line<'static> {
    let key_style = Style::default()
        .fg(Color::LightBlue)
        .add_modifier(Modifier::BOLD);
    Line::from(vec![
        Span::raw(" "),
        Span::styled("↑↓", key_style),
        Span::raw(" move  "),
        Span::styled("←→", key_style),
        Span::raw(" scope  "),
        Span::styled("/", key_style),
        Span::raw(" search  "),
        Span::styled("Space", key_style),
        Span::raw(" toggle  "),
        Span::styled("i", key_style),
        Span::raw(" artifacts  "),
        Span::styled("1", key_style),
        Span::raw(" >1d  "),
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
        Span::styled("?", key_style),
        Span::raw(" help  "),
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
                    },
                },
                ArtifactRecord {
                    path: PathBuf::from(format!("{repo}/node_modules")),
                    stats: DirStats {
                        size_bytes: bytes / 10,
                        newest_mtime: Some(mtime),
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

        assert_eq!(app.items[0].report.repo_root, PathBuf::from("/tmp/live"));
        assert_eq!(app.items[1].report.repo_root, PathBuf::from("/gemini/wt1"));
        assert!(app.items.iter().all(|i| !i.is_any_selected()));

        // Preset 1 (>1d agent/tmp)
        app.apply_preset(&options, SelectionPreset::Ephemeral1d);
        let selected: Vec<PathBuf> = app
            .items
            .iter()
            .filter(|i| i.is_fully_selected())
            .map(|i| i.report.repo_root.clone())
            .collect();
        assert_eq!(
            selected,
            vec![PathBuf::from("/gemini/wt1"), PathBuf::from("/codex/wt2")]
        );

        // Search filter narrows visible items and supports per-artifact partial toggle.
        app.search_query = "wt1".to_string();
        app.ensure_selection_valid(&options);
        assert_eq!(app.visible_indices(&options).len(), 1);

        // Toggle only the second artifact off -> partial selection `[~]`.
        app.toggle_focus_artifacts(&options);
        assert_eq!(app.focus, FocusPane::Artifacts);
        app.move_cursor_by(&options, 1);
        app.toggle_current(&options);
        let item = app.highlighted_item(&options).unwrap();
        assert_eq!(item.checkbox_label().0, "[~]");
        assert_eq!(item.selected_count(), 1);
        assert_eq!(item.selected_bytes(), 20_000);
    }
}
