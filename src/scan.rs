use std::{
    collections::HashSet,
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};

use crate::{
    git::discover_linked_worktrees,
    sources::{ScanPlan, ScanRoot, user_home_dir},
};

#[derive(Debug, Default, Clone, Copy)]
pub struct DirStats {
    pub size_bytes: u64,
    pub newest_mtime: Option<SystemTime>,
    /// Number of directory entries (files, dirs, symlinks) under the root,
    /// including the root itself. Used to choose how aggressively to parallelize
    /// deletion: entry count, not physical bytes, drives unlink cost.
    pub entries: u64,
}

#[derive(Debug, Clone)]
pub struct ArtifactMatcher {
    exact: HashSet<OsString>,
    prefixes: Vec<String>,
    suffixes: Vec<String>,
}

impl ArtifactMatcher {
    pub fn new(exact: HashSet<OsString>, prefixes: Vec<String>, suffixes: Vec<String>) -> Self {
        Self {
            exact,
            prefixes,
            suffixes,
        }
    }

    #[cfg(test)]
    pub fn from_names<I: IntoIterator<Item = OsString>>(names: I) -> Self {
        Self {
            exact: names.into_iter().collect(),
            prefixes: Vec::new(),
            suffixes: Vec::new(),
        }
    }

    pub fn add_pattern(&mut self, raw: &str) {
        if let Some(prefix) = raw.strip_suffix('*')
            && !prefix.is_empty()
            && !prefix.contains('*')
        {
            self.prefixes.push(prefix.to_string());
            return;
        }
        if let Some(suffix) = raw.strip_prefix('*')
            && !suffix.is_empty()
            && !suffix.contains('*')
        {
            self.suffixes.push(suffix.to_string());
            return;
        }
        self.exact.insert(OsString::from(raw));
    }

    pub fn is_empty(&self) -> bool {
        self.exact.is_empty() && self.prefixes.is_empty() && self.suffixes.is_empty()
    }

    pub fn matches(&self, file_name: &OsStr) -> bool {
        if self.exact.contains(file_name) {
            return true;
        }
        if self.prefixes.is_empty() && self.suffixes.is_empty() {
            return false;
        }
        let Some(name) = file_name.to_str() else {
            return false;
        };
        if self
            .prefixes
            .iter()
            .any(|p| name.len() > p.len() && name.starts_with(p.as_str()))
        {
            return true;
        }
        if self
            .suffixes
            .iter()
            .any(|s| name.len() > s.len() && name.ends_with(s.as_str()))
        {
            return true;
        }
        false
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct DiscoveredCandidate {
    pub repo_root: PathBuf,
    pub path: PathBuf,
    pub require_owner_uid: bool,
}

#[derive(Debug, Default)]
struct DiscoveryState {
    candidates: Vec<DiscoveredCandidate>,
    visited_repos: HashSet<PathBuf>,
    reverse_worktrees: Vec<PathBuf>,
}

/// Scans all roots in `plan` (plus reverse-discovered linked worktrees when enabled)
/// and returns deduplicated candidate artifact directories paired with their owning repo root.
pub fn scan_plan_candidates(
    plan: &ScanPlan,
    matcher: &ArtifactMatcher,
) -> Vec<DiscoveredCandidate> {
    let state = Arc::new(Mutex::new(DiscoveryState::default()));
    let home = user_home_dir().and_then(|h| std::fs::canonicalize(h).ok());
    let current_uid = current_euid();

    let home_ref = home.as_deref();
    let excludes = plan.exclude_paths.as_slice();
    let reverse = plan.reverse_discover_worktrees;

    rayon::scope(|scope| {
        for root in &plan.walk_roots {
            let root = root.clone();
            let state = Arc::clone(&state);
            scope.spawn(move |scope| {
                scan_single_root(
                    scope,
                    &root,
                    matcher,
                    excludes,
                    home_ref,
                    current_uid,
                    reverse,
                    state,
                );
            });
        }
    });

    // Pass 2: scan any reverse-discovered linked worktrees not already visited.
    if plan.reverse_discover_worktrees {
        let extra_worktrees: Vec<PathBuf> = {
            let mut guard = state.lock().unwrap_or_else(|p| p.into_inner());
            let mut extras = std::mem::take(&mut guard.reverse_worktrees);
            extras.sort();
            extras.dedup();
            extras
                .into_iter()
                .filter(|wt| !plan.is_excluded(wt) && !guard.visited_repos.contains(wt))
                .collect()
        };

        if !extra_worktrees.is_empty() {
            rayon::scope(|scope| {
                for wt in extra_worktrees {
                    let wt_root = ScanRoot {
                        kind: crate::sources::SourceKind::Worktree,
                        path: wt,
                        require_owner_uid: false,
                        allow_parent_git: false,
                    };
                    let state = Arc::clone(&state);
                    scope.spawn(move |scope| {
                        scan_single_root(
                            scope,
                            &wt_root,
                            matcher,
                            excludes,
                            home_ref,
                            current_uid,
                            false,
                            state,
                        );
                    });
                }
            });
        }
    }

    let mut candidates = match Arc::try_unwrap(state) {
        Ok(mutex) => mutex.into_inner().unwrap_or_default().candidates,
        Err(arc) => arc
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .candidates
            .clone(),
    };
    candidates.sort();
    candidates.dedup_by(|a, b| a.path == b.path);
    candidates
}

/// Streams discovered repo batches as soon as each scan root finishes walking,
/// enabling near-instant time-to-first-row in interactive TUI mode.
pub fn stream_plan_repo_batches<F>(plan: &ScanPlan, matcher: &ArtifactMatcher, on_repo: F)
where
    F: Fn(PathBuf, Vec<DiscoveredCandidate>) + Send + Sync,
{
    let home = user_home_dir().and_then(|h| std::fs::canonicalize(h).ok());
    let home_ref = home.as_deref();
    let excludes = plan.exclude_paths.as_slice();
    let current_uid = current_euid();
    let reverse = plan.reverse_discover_worktrees;

    let emitted_repos = Arc::new(Mutex::new(HashSet::<PathBuf>::new()));
    let visited_repos = Arc::new(Mutex::new(HashSet::<PathBuf>::new()));
    let reverse_worktrees = Arc::new(Mutex::new(Vec::<PathBuf>::new()));
    let on_repo = &on_repo;

    // Walk each root in parallel; as soon as a root finishes, immediately emit its repos!
    rayon::scope(|outer| {
        for root in &plan.walk_roots {
            let root = root.clone();
            let emitted_repos = Arc::clone(&emitted_repos);
            let visited_repos = Arc::clone(&visited_repos);
            let reverse_worktrees = Arc::clone(&reverse_worktrees);
            outer.spawn(move |_| {
                let local_state = Arc::new(Mutex::new(DiscoveryState::default()));
                rayon::scope(|inner| {
                    scan_single_root(
                        inner,
                        &root,
                        matcher,
                        excludes,
                        home_ref,
                        current_uid,
                        reverse,
                        Arc::clone(&local_state),
                    );
                });

                let finished = match Arc::try_unwrap(local_state) {
                    Ok(m) => m.into_inner().unwrap_or_default(),
                    Err(arc) => {
                        let g = arc.lock().unwrap_or_else(|p| p.into_inner());
                        DiscoveryState {
                            candidates: g.candidates.clone(),
                            visited_repos: g.visited_repos.clone(),
                            reverse_worktrees: g.reverse_worktrees.clone(),
                        }
                    }
                };

                {
                    let mut v = visited_repos.lock().unwrap_or_else(|p| p.into_inner());
                    v.extend(finished.visited_repos);
                }
                if !finished.reverse_worktrees.is_empty() {
                    let mut r = reverse_worktrees.lock().unwrap_or_else(|p| p.into_inner());
                    r.extend(finished.reverse_worktrees);
                }

                emit_grouped_candidates(finished.candidates, &emitted_repos, on_repo);
            });
        }
    });

    // Pass 2: reverse-discovered linked worktrees.
    if reverse {
        let extra_worktrees: Vec<PathBuf> = {
            let visited = visited_repos.lock().unwrap_or_else(|p| p.into_inner());
            let mut extras =
                std::mem::take(&mut *reverse_worktrees.lock().unwrap_or_else(|p| p.into_inner()));
            extras.sort();
            extras.dedup();
            extras
                .into_iter()
                .filter(|wt| !plan.is_excluded(wt) && !visited.contains(wt))
                .collect()
        };

        if !extra_worktrees.is_empty() {
            rayon::scope(|outer| {
                for wt in extra_worktrees {
                    let emitted_repos = Arc::clone(&emitted_repos);
                    outer.spawn(move |_| {
                        let wt_root = ScanRoot {
                            kind: crate::sources::SourceKind::Worktree,
                            path: wt,
                            require_owner_uid: false,
                            allow_parent_git: false,
                        };
                        let local_state = Arc::new(Mutex::new(DiscoveryState::default()));
                        rayon::scope(|inner| {
                            scan_single_root(
                                inner,
                                &wt_root,
                                matcher,
                                excludes,
                                home_ref,
                                current_uid,
                                false,
                                Arc::clone(&local_state),
                            );
                        });
                        let candidates = match Arc::try_unwrap(local_state) {
                            Ok(m) => m.into_inner().unwrap_or_default().candidates,
                            Err(arc) => arc
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .candidates
                                .clone(),
                        };
                        emit_grouped_candidates(candidates, &emitted_repos, on_repo);
                    });
                }
            });
        }
    }
}

fn emit_grouped_candidates<F>(
    candidates: Vec<DiscoveredCandidate>,
    emitted_repos: &Arc<Mutex<HashSet<PathBuf>>>,
    on_repo: &F,
) where
    F: Fn(PathBuf, Vec<DiscoveredCandidate>) + Send + Sync,
{
    use rayon::prelude::*;
    use std::collections::HashMap;

    let mut by_repo: HashMap<PathBuf, Vec<DiscoveredCandidate>> = HashMap::new();
    for c in candidates {
        by_repo.entry(c.repo_root.clone()).or_default().push(c);
    }

    let batches: Vec<(PathBuf, Vec<DiscoveredCandidate>)> = by_repo
        .into_iter()
        .filter(|(repo_root, _)| {
            let mut guard = emitted_repos.lock().unwrap_or_else(|p| p.into_inner());
            guard.insert(repo_root.clone())
        })
        .collect();

    batches.into_par_iter().for_each(|(repo_root, mut items)| {
        items.sort();
        items.dedup_by(|a, b| a.path == b.path);
        on_repo(repo_root, items);
    });
}

/// Re-scans inside a directory that matched an artifact name (e.g. a tracked `build/` folder)
/// after Git validation rejected it, so nested artifacts like `build/tools/node_modules` are not missed.
pub fn rescan_inside_rejected_dir(
    repo_root: &Path,
    rejected_dir: &Path,
    require_owner_uid: bool,
    matcher: &ArtifactMatcher,
    excludes: &[PathBuf],
) -> Vec<DiscoveredCandidate> {
    let state = Arc::new(Mutex::new(DiscoveryState::default()));
    let root_dev = dir_device_id(rejected_dir);
    let current_uid = current_euid();

    rayon::scope(|scope| {
        scan_dir(
            scope,
            rejected_dir.to_path_buf(),
            matcher,
            excludes,
            None,
            root_dev,
            require_owner_uid,
            current_uid,
            false,
            Some(repo_root.to_path_buf()),
            Arc::clone(&state),
        );
    });

    let mut candidates = match Arc::try_unwrap(state) {
        Ok(mutex) => mutex.into_inner().unwrap_or_default().candidates,
        Err(arc) => arc
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .candidates
            .clone(),
    };
    candidates.sort();
    candidates.dedup_by(|a, b| a.path == b.path);
    candidates
}

#[cfg(test)]
pub fn scan_artifact_dirs(root: &Path, matcher: &ArtifactMatcher) -> Vec<PathBuf> {
    let plan = ScanPlan {
        walk_roots: vec![ScanRoot {
            kind: crate::sources::SourceKind::Root,
            path: root.to_path_buf(),
            require_owner_uid: false,
            allow_parent_git: true,
        }],
        attribution_roots: vec![],
        reverse_discover_worktrees: false,
        exclude_paths: vec![],
    };
    scan_plan_candidates(&plan, matcher)
        .into_iter()
        .map(|c| c.path)
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn scan_single_root<'scope>(
    scope: &rayon::Scope<'scope>,
    root: &ScanRoot,
    matcher: &'scope ArtifactMatcher,
    excludes: &'scope [PathBuf],
    home: Option<&'scope Path>,
    current_uid: Option<u32>,
    reverse_discover: bool,
    state: Arc<Mutex<DiscoveryState>>,
) {
    if excludes.iter().any(|ex| root.path.starts_with(ex)) {
        return;
    }

    let root_dev = dir_device_id(&root.path);
    let initial_repo = if has_dot_git(&root.path) {
        Some(root.path.clone())
    } else if root.allow_parent_git {
        crate::git::find_git_root(&root.path, None)
    } else {
        None
    };

    if let Some(ref repo) = initial_repo {
        record_repo_and_worktrees(repo, reverse_discover, &state);
    }

    let tcc_guard_home = if home.is_some_and(|h| root.path == h) {
        home
    } else {
        None
    };

    scan_dir(
        scope,
        root.path.clone(),
        matcher,
        excludes,
        tcc_guard_home,
        root_dev,
        root.require_owner_uid,
        current_uid,
        reverse_discover,
        initial_repo,
        state,
    );
}

fn record_repo_and_worktrees(
    repo_root: &Path,
    reverse_discover: bool,
    state: &Arc<Mutex<DiscoveryState>>,
) {
    let newly_seen = {
        let mut guard = state.lock().unwrap_or_else(|p| p.into_inner());
        guard.visited_repos.insert(repo_root.to_path_buf())
    };
    if newly_seen && reverse_discover {
        let linked = discover_linked_worktrees(repo_root);
        if !linked.is_empty() {
            let mut guard = state.lock().unwrap_or_else(|p| p.into_inner());
            guard.reverse_worktrees.extend(linked);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn scan_dir<'scope>(
    scope: &rayon::Scope<'scope>,
    dir: PathBuf,
    matcher: &'scope ArtifactMatcher,
    excludes: &'scope [PathBuf],
    tcc_guard_home: Option<&'scope Path>,
    root_dev: Option<u64>,
    require_owner_uid: bool,
    current_uid: Option<u32>,
    reverse_discover: bool,
    current_repo: Option<PathBuf>,
    state: Arc<Mutex<DiscoveryState>>,
) {
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(_) => return,
    };

    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => continue,
        };
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(_) => continue,
        };

        // Never follow symlinks.
        if file_type.is_symlink() || !file_type.is_dir() {
            continue;
        }

        let file_name = entry.file_name();
        if file_name == ".git" {
            continue;
        }

        let path = entry.path();
        if !excludes.is_empty() && excludes.iter().any(|ex| path.starts_with(ex)) {
            continue;
        }

        if should_prune_dir(&path, &file_name, tcc_guard_home, require_owner_uid) {
            continue;
        }

        // Only run `lstat` FS/UID guards outside git repos or inside shared temp dirs;
        // inside a git repo on the same volume, `d_type` already guarantees non-symlink dirs.
        if (current_repo.is_none() || require_owner_uid)
            && !passes_fs_and_uid_guards(&path, root_dev, require_owner_uid, current_uid)
        {
            continue;
        }

        // Fast-path: if already inside a git repo and name matches an artifact pattern,
        // skip `has_dot_git` / `is_bare_git_dir` checks (artifacts like `node_modules` / `target`
        // are leaf targets, not nested repos).
        if let Some(ref repo_root) = current_repo
            && matcher.matches(&file_name)
        {
            let mut guard = state.lock().unwrap_or_else(|p| p.into_inner());
            guard.candidates.push(DiscoveredCandidate {
                repo_root: repo_root.clone(),
                path,
                require_owner_uid,
            });
            continue;
        }

        // Check if this directory itself is a nested git repo / worktree / submodule.
        if has_dot_git(&path) {
            record_repo_and_worktrees(&path, reverse_discover, &state);
            let state = Arc::clone(&state);
            let next_repo = Some(path.clone());
            scope.spawn(move |scope| {
                scan_dir(
                    scope,
                    path,
                    matcher,
                    excludes,
                    tcc_guard_home,
                    root_dev,
                    require_owner_uid,
                    current_uid,
                    reverse_discover,
                    next_repo,
                    state,
                );
            });
            continue;
        }

        // Skip bare git repositories (e.g. `bare.git` with HEAD + objects + refs)
        // after collecting any linked worktrees they might register.
        if is_bare_git_dir(&path, &file_name) {
            if reverse_discover {
                let linked = discover_linked_worktrees(&path);
                if !linked.is_empty() {
                    let mut guard = state.lock().unwrap_or_else(|p| p.into_inner());
                    guard.reverse_worktrees.extend(linked);
                }
            }
            continue;
        }

        let state = Arc::clone(&state);
        let next_repo = current_repo.clone();
        scope.spawn(move |scope| {
            scan_dir(
                scope,
                path,
                matcher,
                excludes,
                tcc_guard_home,
                root_dev,
                require_owner_uid,
                current_uid,
                reverse_discover,
                next_repo,
                state,
            );
        });
    }
}

fn should_prune_dir(
    path: &Path,
    file_name: &OsStr,
    tcc_guard_home: Option<&Path>,
    in_shared_tmp: bool,
) -> bool {
    let name = file_name.to_string_lossy();

    if matches!(
        name.as_ref(),
        ".Trash"
            | ".Spotlight-V100"
            | ".fseventsd"
            | ".MobileBackups"
            | ".DocumentRevisions-V100"
            | ".TemporaryItems"
    ) {
        return true;
    }

    if matches!(
        name.as_ref(),
        "CloudStorage"
            | "Mobile Documents"
            | ".nvm"
            | ".fnm"
            | ".volta"
            | ".rustup"
            | ".pyenv"
            | ".rbenv"
    ) {
        return true;
    }

    if let Some(home) = tcc_guard_home
        && path.parent() == Some(home)
        && matches!(
            name.as_ref(),
            "Desktop"
                | "Documents"
                | "Downloads"
                | "Pictures"
                | "Movies"
                | "Music"
                | "Library"
                | "Applications"
                | "Dropbox"
                | "OneDrive"
                | "Google Drive"
                | ".Trash"
                | ".vscode"
                | ".cursor"
                | ".gemini"
                | ".codex"
                | ".claude"
                | ".lody"
                | ".cache"
        )
    {
        return true;
    }

    in_shared_tmp
        && (name.starts_with(".X11-unix")
            || name.starts_with(".ICE-unix")
            || name.starts_with(".font-unix")
            || name.starts_with(".XIM-unix")
            || name.starts_with("tmux-")
            || name.starts_with("ssh-")
            || name.starts_with("vscode-")
            || name.starts_with("systemd-private-")
            || name.starts_with("hsperfdata_")
            || name.starts_with("tomcat."))
}

fn is_bare_git_dir(path: &Path, file_name: &OsStr) -> bool {
    let ends_git = file_name
        .to_str()
        .is_some_and(|s| s.ends_with(".git") && s != ".git");
    if !ends_git {
        return false;
    }
    path.join("HEAD").is_file() && path.join("objects").is_dir() && path.join("refs").is_dir()
}

#[cfg(unix)]
fn current_euid() -> Option<u32> {
    Some(unsafe { libc::geteuid() as u32 })
}

#[cfg(not(unix))]
fn current_euid() -> Option<u32> {
    None
}

#[cfg(unix)]
fn dir_device_id(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(path).ok().map(|m| m.dev())
}

#[cfg(not(unix))]
fn dir_device_id(_path: &Path) -> Option<u64> {
    None
}

#[cfg(unix)]
fn passes_fs_and_uid_guards(
    path: &Path,
    root_dev: Option<u64>,
    require_owner_uid: bool,
    current_uid: Option<u32>,
) -> bool {
    use std::os::unix::fs::MetadataExt;
    if root_dev.is_none() && !require_owner_uid {
        return true;
    }
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if let Some(expected_dev) = root_dev
        && meta.dev() != expected_dev
    {
        return false;
    }
    if require_owner_uid
        && let Some(uid) = current_uid
        && meta.uid() != uid
    {
        return false;
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::macos::fs::MetadataExt as MacMetadataExt;
        const SF_DATALESS: u32 = 0x4000_0000;
        if (meta.st_flags() & SF_DATALESS) != 0 {
            return false;
        }
    }
    true
}

#[cfg(not(unix))]
fn passes_fs_and_uid_guards(
    _path: &Path,
    _root_dev: Option<u64>,
    _require_owner_uid: bool,
    _current_uid: Option<u32>,
) -> bool {
    true
}

const INODE_SHARDS: usize = 64;

/// Sharded `(dev, ino)` deduplication set to avoid cross-thread mutex contention
/// when walking millions of hardlinked `pnpm`/`uv` files across parallel workers.
pub struct ShardedInodeSet {
    shards: Vec<Mutex<HashSet<(u64, u64)>>>,
}

impl Default for ShardedInodeSet {
    fn default() -> Self {
        Self::new()
    }
}

impl ShardedInodeSet {
    pub fn new() -> Self {
        let mut shards = Vec::with_capacity(INODE_SHARDS);
        for _ in 0..INODE_SHARDS {
            shards.push(Mutex::new(HashSet::new()));
        }
        Self { shards }
    }

    #[cfg(unix)]
    fn insert(&self, dev: u64, ino: u64) -> bool {
        let idx = ((ino ^ dev.rotate_left(17)) as usize) & (INODE_SHARDS - 1);
        let mut guard = self.shards[idx].lock().unwrap_or_else(|p| p.into_inner());
        guard.insert((dev, ino))
    }
}

struct AtomicDirStats {
    size_bytes: AtomicU64,
    newest_mtime_secs: AtomicU64,
    entries: AtomicU64,
}

impl AtomicDirStats {
    fn new(initial_mtime: Option<SystemTime>) -> Self {
        Self {
            size_bytes: AtomicU64::new(0),
            newest_mtime_secs: AtomicU64::new(system_time_to_secs(initial_mtime)),
            // Count the root directory itself.
            entries: AtomicU64::new(1),
        }
    }

    fn add_bytes(&self, bytes: u64) {
        if bytes > 0 {
            self.size_bytes.fetch_add(bytes, Ordering::Relaxed);
        }
    }

    fn merge_mtime_secs(&self, secs: u64) {
        if secs > 0 {
            self.newest_mtime_secs.fetch_max(secs, Ordering::Relaxed);
        }
    }

    fn add_entries(&self, entries: u64) {
        if entries > 0 {
            self.entries.fetch_add(entries, Ordering::Relaxed);
        }
    }

    fn into_stats(self) -> DirStats {
        let secs = self.newest_mtime_secs.load(Ordering::Relaxed);
        DirStats {
            size_bytes: self.size_bytes.load(Ordering::Relaxed),
            newest_mtime: (secs > 0).then(|| UNIX_EPOCH + Duration::from_secs(secs)),
            entries: self.entries.load(Ordering::Relaxed),
        }
    }
}

fn system_time_to_secs(time: Option<SystemTime>) -> u64 {
    time.and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Computes physical disk usage (via `getattrlistbulk` on macOS, `st_blocks * 512` on Unix,
/// with `(dev, ino)` hardlink deduplication and `SF_DATALESS` protection) and newest modification
/// time (ignoring `.DS_Store` noise).
#[cfg(test)]
pub fn dir_stats(root: &Path) -> Result<DirStats> {
    let seen_inodes = Arc::new(ShardedInodeSet::new());
    dir_stats_with_dedup(root, &seen_inodes)
}

pub fn dir_stats_with_dedup(root: &Path, seen_inodes: &Arc<ShardedInodeSet>) -> Result<DirStats> {
    let meta = std::fs::symlink_metadata(root)
        .with_context(|| format!("failed to read metadata: {root:?}"))?;

    if meta.file_type().is_symlink() {
        return Ok(DirStats::default());
    }

    if meta.is_file() {
        let size_bytes = file_physical_bytes(&meta, seen_inodes);
        return Ok(DirStats {
            size_bytes,
            newest_mtime: meta.modified().ok(),
            entries: 1,
        });
    }

    if !meta.is_dir() {
        return Ok(DirStats::default());
    }

    let global = Arc::new(AtomicDirStats::new(meta.modified().ok()));

    rayon::scope(|scope| {
        walk_dir_stats(
            scope,
            root.to_path_buf(),
            0,
            Arc::clone(&global),
            Arc::clone(seen_inodes),
        );
    });

    match Arc::try_unwrap(global) {
        Ok(stats) => Ok(stats.into_stats()),
        Err(arc) => {
            let secs = arc.newest_mtime_secs.load(Ordering::Relaxed);
            Ok(DirStats {
                size_bytes: arc.size_bytes.load(Ordering::Relaxed),
                newest_mtime: (secs > 0).then(|| UNIX_EPOCH + Duration::from_secs(secs)),
                entries: arc.entries.load(Ordering::Relaxed),
            })
        }
    }
}

/// Only spawn child Rayon tasks for the top 2 levels of an artifact tree; deeper subtrees
/// run on a tight iterative stack with a single reusable buffer (eliminating millions of tiny tasks).
const MAX_PARALLEL_STATS_DEPTH: usize = 2;

fn walk_dir_stats<'scope>(
    scope: &rayon::Scope<'scope>,
    start_dir: PathBuf,
    start_depth: usize,
    global: Arc<AtomicDirStats>,
    seen_inodes: Arc<ShardedInodeSet>,
) {
    let mut stack = vec![(start_dir, start_depth)];
    let mut local_bytes = 0u64;
    let mut local_mtime_secs = 0u64;
    let mut local_entries = 0u64;

    #[cfg(target_os = "macos")]
    let mut bulk_buf = vec![0u8; 64 * 1024];

    while let Some((dir, depth)) = stack.pop() {
        #[cfg(target_os = "macos")]
        {
            if walk_dir_macos_bulk(
                &dir,
                &mut bulk_buf,
                &seen_inodes,
                &mut local_bytes,
                &mut local_mtime_secs,
                &mut local_entries,
                |sub_dir| {
                    if depth < MAX_PARALLEL_STATS_DEPTH {
                        let global = Arc::clone(&global);
                        let seen_inodes = Arc::clone(&seen_inodes);
                        scope.spawn(move |scope| {
                            walk_dir_stats(scope, sub_dir, depth + 1, global, seen_inodes);
                        });
                    } else {
                        stack.push((sub_dir, depth + 1));
                    }
                },
            ) {
                continue;
            }
        }

        // Standard portable fallback (Linux, Windows, or if getattrlistbulk fails).
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(_) => continue,
        };

        if let Ok(meta) = std::fs::symlink_metadata(&dir)
            && !meta.file_type().is_symlink()
        {
            local_mtime_secs = local_mtime_secs.max(system_time_to_secs(meta.modified().ok()));
        }

        for entry in entries {
            local_entries = local_entries.saturating_add(1);
            let entry = match entry {
                Ok(entry) => entry,
                Err(_) => continue,
            };
            let file_type = match entry.file_type() {
                Ok(file_type) => file_type,
                Err(_) => continue,
            };

            if file_type.is_symlink() {
                continue;
            }

            let path = entry.path();
            if file_type.is_dir() {
                if depth < MAX_PARALLEL_STATS_DEPTH {
                    let global = Arc::clone(&global);
                    let seen_inodes = Arc::clone(&seen_inodes);
                    scope.spawn(move |scope| {
                        walk_dir_stats(scope, path, depth + 1, global, seen_inodes);
                    });
                } else {
                    stack.push((path, depth + 1));
                }
                continue;
            }

            if file_type.is_file() {
                let meta = match entry.metadata() {
                    Ok(meta) => meta,
                    Err(_) => continue,
                };
                local_bytes = local_bytes.saturating_add(file_physical_bytes(&meta, &seen_inodes));
                if entry.file_name() != ".DS_Store" {
                    local_mtime_secs =
                        local_mtime_secs.max(system_time_to_secs(meta.modified().ok()));
                }
            }
        }
    }

    global.add_bytes(local_bytes);
    global.merge_mtime_secs(local_mtime_secs);
    global.add_entries(local_entries);
}

/// Fast macOS directory metadata reader using `getattrlistbulk(2)`.
/// Reads name, dev, vnode type, mtime, flags (`SF_DATALESS`), file ID, link count,
/// and physical allocated size for ~200 entries per syscall (5-10x faster on APFS).
#[cfg(target_os = "macos")]
fn walk_dir_macos_bulk<F>(
    dir: &Path,
    buf: &mut [u8],
    seen_inodes: &ShardedInodeSet,
    total_bytes: &mut u64,
    newest_mtime_secs: &mut u64,
    total_entries: &mut u64,
    mut on_subdir: F,
) -> bool
where
    F: FnMut(PathBuf),
{
    use std::ffi::{CString, OsStr};
    use std::os::unix::ffi::OsStrExt;

    #[repr(C)]
    struct AttrList {
        bitmapcount: u16,
        reserved: u16,
        commonattr: u32,
        volattr: u32,
        dirattr: u32,
        fileattr: u32,
        forkattr: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct AttributeSet {
        commonattr: u32,
        volattr: u32,
        dirattr: u32,
        fileattr: u32,
        forkattr: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct AttrReference {
        attr_dataoffset: i32,
        attr_length: u32,
    }

    const ATTR_BIT_MAP_COUNT: u16 = 5;
    const ATTR_CMN_NAME: u32 = 0x0000_0001;
    const ATTR_CMN_DEVID: u32 = 0x0000_0002;
    const ATTR_CMN_OBJTYPE: u32 = 0x0000_0008;
    const ATTR_CMN_MODTIME: u32 = 0x0000_0400;
    const ATTR_CMN_FLAGS: u32 = 0x0004_0000;
    const ATTR_CMN_FILEID: u32 = 0x0200_0000;
    const ATTR_CMN_RETURNED_ATTRS: u32 = 0x8000_0000;
    const ATTR_FILE_LINKCOUNT: u32 = 0x0000_0001;
    const ATTR_FILE_ALLOCSIZE: u32 = 0x0000_0004;
    const FSOPT_NOFOLLOW: u64 = 0x0000_0001;
    const VREG: u32 = 1;
    const VDIR: u32 = 2;
    const SF_DATALESS: u32 = 0x4000_0000;

    unsafe extern "C" {
        fn getattrlistbulk(
            dirfd: libc::c_int,
            alist: *mut AttrList,
            attribute_buffer: *mut libc::c_void,
            buffer_size: libc::size_t,
            options: u64,
        ) -> libc::c_int;
    }

    let Ok(c_path) = CString::new(dir.as_os_str().as_bytes()) else {
        return false;
    };
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return false;
    }

    struct FdGuard(libc::c_int);
    impl Drop for FdGuard {
        fn drop(&mut self) {
            unsafe {
                libc::close(self.0);
            }
        }
    }
    let _fd_guard = FdGuard(fd);

    let mut alist = AttrList {
        bitmapcount: ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: ATTR_CMN_RETURNED_ATTRS
            | ATTR_CMN_NAME
            | ATTR_CMN_DEVID
            | ATTR_CMN_OBJTYPE
            | ATTR_CMN_MODTIME
            | ATTR_CMN_FLAGS
            | ATTR_CMN_FILEID,
        volattr: 0,
        dirattr: 0,
        fileattr: ATTR_FILE_LINKCOUNT | ATTR_FILE_ALLOCSIZE,
        forkattr: 0,
    };

    loop {
        let count = unsafe {
            getattrlistbulk(
                fd,
                &mut alist,
                buf.as_mut_ptr().cast(),
                buf.len(),
                FSOPT_NOFOLLOW,
            )
        };
        if count < 0 {
            return false;
        }
        if count == 0 {
            return true;
        }

        let mut offset = 0usize;
        for _ in 0..count {
            if offset + 4 > buf.len() {
                return false;
            }
            let entry_len = u32::from_ne_bytes([
                buf[offset],
                buf[offset + 1],
                buf[offset + 2],
                buf[offset + 3],
            ]) as usize;
            if entry_len < 4 || offset + entry_len > buf.len() {
                return false;
            }
            *total_entries = total_entries.saturating_add(1);

            let entry_end = offset + entry_len;
            let mut cur = offset + 4;

            if cur + std::mem::size_of::<AttributeSet>() > entry_end {
                return false;
            }
            let returned =
                unsafe { std::ptr::read_unaligned(buf.as_ptr().add(cur).cast::<AttributeSet>()) };
            cur += std::mem::size_of::<AttributeSet>();

            let mut name_bytes: &[u8] = &[];
            if (returned.commonattr & ATTR_CMN_NAME) != 0 {
                if cur + std::mem::size_of::<AttrReference>() > entry_end {
                    return false;
                }
                let attr_ref = unsafe {
                    std::ptr::read_unaligned(buf.as_ptr().add(cur).cast::<AttrReference>())
                };
                if attr_ref.attr_dataoffset >= 0 {
                    let start = cur + attr_ref.attr_dataoffset as usize;
                    let end = start.saturating_add(attr_ref.attr_length as usize);
                    if end <= entry_end {
                        let raw = &buf[start..end];
                        // Trim trailing NUL byte(s).
                        let trimmed_len = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
                        name_bytes = &raw[..trimmed_len];
                    }
                }
                cur += std::mem::size_of::<AttrReference>();
            }

            let mut dev_id: u64 = 0;
            if (returned.commonattr & ATTR_CMN_DEVID) != 0 {
                if cur + 4 > entry_end {
                    return false;
                }
                let dev = unsafe { std::ptr::read_unaligned(buf.as_ptr().add(cur).cast::<i32>()) };
                dev_id = dev as u64;
                cur += 4;
            }

            let mut obj_type: u32 = 0;
            if (returned.commonattr & ATTR_CMN_OBJTYPE) != 0 {
                if cur + 4 > entry_end {
                    return false;
                }
                obj_type = unsafe { std::ptr::read_unaligned(buf.as_ptr().add(cur).cast::<u32>()) };
                cur += 4;
            }

            let mut mtime_secs: u64 = 0;
            if (returned.commonattr & ATTR_CMN_MODTIME) != 0 {
                if cur + std::mem::size_of::<libc::timespec>() > entry_end {
                    return false;
                }
                let ts = unsafe {
                    std::ptr::read_unaligned(buf.as_ptr().add(cur).cast::<libc::timespec>())
                };
                if ts.tv_sec > 0 {
                    mtime_secs = ts.tv_sec as u64;
                }
                cur += std::mem::size_of::<libc::timespec>();
            }

            let mut flags: u32 = 0;
            if (returned.commonattr & ATTR_CMN_FLAGS) != 0 {
                if cur + 4 > entry_end {
                    return false;
                }
                flags = unsafe { std::ptr::read_unaligned(buf.as_ptr().add(cur).cast::<u32>()) };
                cur += 4;
            }

            let mut file_id: u64 = 0;
            if (returned.commonattr & ATTR_CMN_FILEID) != 0 {
                if cur + 8 > entry_end {
                    return false;
                }
                file_id = unsafe { std::ptr::read_unaligned(buf.as_ptr().add(cur).cast::<u64>()) };
                cur += 8;
            }

            let mut link_count: u32 = 1;
            if (returned.fileattr & ATTR_FILE_LINKCOUNT) != 0 {
                if cur + 4 > entry_end {
                    return false;
                }
                link_count =
                    unsafe { std::ptr::read_unaligned(buf.as_ptr().add(cur).cast::<u32>()) };
                cur += 4;
            }

            let mut alloc_size: u64 = 0;
            if (returned.fileattr & ATTR_FILE_ALLOCSIZE) != 0 {
                if cur + 8 > entry_end {
                    return false;
                }
                let sz = unsafe { std::ptr::read_unaligned(buf.as_ptr().add(cur).cast::<i64>()) };
                if sz > 0 {
                    alloc_size = sz as u64;
                }
            }

            if obj_type == VDIR {
                if !name_bytes.is_empty() && name_bytes != b"." && name_bytes != b".." {
                    if mtime_secs > *newest_mtime_secs {
                        *newest_mtime_secs = mtime_secs;
                    }
                    on_subdir(dir.join(OsStr::from_bytes(name_bytes)));
                }
            } else if obj_type == VREG {
                if name_bytes != b".DS_Store" && mtime_secs > *newest_mtime_secs {
                    *newest_mtime_secs = mtime_secs;
                }
                if (flags & SF_DATALESS) == 0 {
                    let should_count = if link_count > 1 && file_id != 0 {
                        seen_inodes.insert(dev_id, file_id)
                    } else {
                        true
                    };
                    if should_count {
                        *total_bytes = total_bytes.saturating_add(alloc_size);
                    }
                }
            }

            offset = entry_end;
        }
    }
}

#[cfg(unix)]
fn file_physical_bytes(meta: &std::fs::Metadata, seen_inodes: &ShardedInodeSet) -> u64 {
    use std::os::unix::fs::MetadataExt;

    #[cfg(target_os = "macos")]
    {
        use std::os::macos::fs::MetadataExt as MacMetadataExt;
        const SF_DATALESS: u32 = 0x4000_0000;
        if (meta.st_flags() & SF_DATALESS) != 0 {
            return 0;
        }
    }

    if meta.nlink() > 1 && !seen_inodes.insert(meta.dev(), meta.ino()) {
        return 0;
    }

    meta.blocks().saturating_mul(512)
}

#[cfg(not(unix))]
fn file_physical_bytes(meta: &std::fs::Metadata, _seen_inodes: &ShardedInodeSet) -> u64 {
    meta.len()
}

fn has_dot_git(path: &Path) -> bool {
    std::fs::symlink_metadata(path.join(".git")).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
        time::{SystemTime, UNIX_EPOCH},
    };

    static NEXT_TEMP_DIR: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn scan_skips_bare_git_and_finds_worktrees() {
        let root = make_temp_dir("offcut-scan");
        let repo = root.join("repo");

        fs::create_dir_all(repo.join("bare.git/objects/target")).unwrap();
        fs::create_dir_all(repo.join("bare.git/refs")).unwrap();
        fs::write(repo.join("bare.git/HEAD"), "ref: refs/heads/main\n").unwrap();

        let worktree_target = repo.join("worktrees/w1/target");
        fs::create_dir_all(&worktree_target).unwrap();
        fs::write(
            repo.join("worktrees/w1/.git"),
            "gitdir: ../../bare.git/worktrees/w1\n",
        )
        .unwrap();

        let matcher = ArtifactMatcher::from_names([OsString::from("target")]);
        let found = scan_artifact_dirs(&root, &matcher);
        assert_eq!(found, vec![worktree_target]);

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn scan_does_not_truncate_non_git_container_matching_artifact_name() {
        let root = make_temp_dir("offcut-nongit-build");
        let nested_repo = root.join("build/nested-repo");
        let target = nested_repo.join("target");
        fs::create_dir_all(&target).unwrap();
        fs::create_dir_all(nested_repo.join(".git")).unwrap();

        let matcher =
            ArtifactMatcher::from_names([OsString::from("build"), OsString::from("target")]);
        let found = scan_artifact_dirs(&root, &matcher);
        assert_eq!(found, vec![target]);

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn scan_finds_deep_sibling_repos_and_repo_internal_claude_worktrees() {
        let root = make_temp_dir("offcut-deep-siblings");
        let shallow_repo = root.join("container/shallow");
        fs::create_dir_all(shallow_repo.join(".git")).unwrap();
        let deep_repo = root.join("container/a/b/c/deep");
        let deep_target = deep_repo.join("target");
        fs::create_dir_all(&deep_target).unwrap();
        fs::create_dir_all(deep_repo.join(".git")).unwrap();

        let claude_wt = shallow_repo.join(".claude/worktrees/feat-x");
        let claude_wt_nm = claude_wt.join("node_modules");
        fs::create_dir_all(&claude_wt_nm).unwrap();
        fs::write(claude_wt.join(".git"), "gitdir: /tmp/fake\n").unwrap();

        let matcher =
            ArtifactMatcher::from_names([OsString::from("target"), OsString::from("node_modules")]);
        let found = scan_artifact_dirs(&root, &matcher);
        assert_eq!(found, vec![deep_target, claude_wt_nm]);

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn artifact_matcher_supports_prefix_and_suffix_globs() {
        let mut matcher = ArtifactMatcher::from_names([OsString::from("target")]);
        matcher.add_pattern("target-*");
        matcher.add_pattern("*.egg-info");

        assert!(matcher.matches(OsStr::new("target")));
        assert!(matcher.matches(OsStr::new("target-ra")));
        assert!(matcher.matches(OsStr::new("target-e2e")));
        assert!(!matcher.matches(OsStr::new("target-")));
        assert!(matcher.matches(OsStr::new("foo.egg-info")));
        assert!(!matcher.matches(OsStr::new(".egg-info")));
    }

    #[cfg(unix)]
    #[test]
    fn hardlinked_files_and_nested_dirs_are_measured_accurately() {
        let root = make_temp_dir("offcut-hardlink");
        fs::create_dir_all(root.join("sub/deep")).unwrap();
        let a = root.join("a.bin");
        let b = root.join("sub/deep/b.bin");
        let c = root.join("sub/c.bin");
        fs::write(&a, vec![42u8; 32 * 1024]).unwrap();
        fs::hard_link(&a, &b).unwrap();
        fs::write(&c, vec![7u8; 16 * 1024]).unwrap();

        let a_stats = dir_stats(&a).unwrap();
        let c_stats = dir_stats(&c).unwrap();
        let combined_stats = dir_stats(&root).unwrap();
        assert!(a_stats.size_bytes >= 32 * 1024);
        assert_eq!(
            combined_stats.size_bytes,
            a_stats.size_bytes + c_stats.size_bytes
        );
        // root, a.bin, sub/, sub/deep/, sub/deep/b.bin, sub/c.bin
        assert_eq!(combined_stats.entries, 6);
        assert_eq!(a_stats.entries, 1);

        let _ = fs::remove_dir_all(root);
    }

    fn make_temp_dir(prefix: &str) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "{prefix}-{}-{stamp}-{}",
            std::process::id(),
            NEXT_TEMP_DIR.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }
}
