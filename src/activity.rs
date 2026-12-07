use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use serde::Serialize;

pub const RECENT_WRITE_WINDOW: Duration = Duration::from_secs(60 * 60); // 1 hour
const GIT_LOCK_FRESH_WINDOW: Duration = Duration::from_secs(10 * 60); // 10 minutes

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ActiveReason {
    CurrentDir,
    RunningProcess,
    CargoLock,
    GitLock,
    RecentWrite,
}

impl ActiveReason {
    pub fn label(self) -> &'static str {
        match self {
            Self::CurrentDir => "current dir",
            Self::RunningProcess => "running process",
            Self::CargoLock => "cargo lock",
            Self::GitLock => "git lock",
            Self::RecentWrite => "modified <1h",
        }
    }

    /// True if backed by a live runtime signal (process, lock, or our own CWD),
    /// as opposed to the heuristic mtime window.
    pub fn is_live_signal(self) -> bool {
        !matches!(self, Self::RecentWrite)
    }
}

#[derive(Debug, Clone, Default)]
pub struct ActiveContext {
    current_dir: Option<PathBuf>,
    process_cwds: Vec<PathBuf>,
}

impl ActiveContext {
    pub fn capture() -> Self {
        let current_dir = std::env::current_dir()
            .ok()
            .and_then(|p| std::fs::canonicalize(p).ok());
        let process_cwds = collect_other_process_cwds();
        Self {
            current_dir,
            process_cwds,
        }
    }

    pub fn detect_reasons(
        &self,
        repo_root: &Path,
        artifact_paths: &[PathBuf],
        newest_mtime: Option<SystemTime>,
        now: SystemTime,
    ) -> Vec<ActiveReason> {
        let mut reasons = Vec::new();

        if let Some(ref cwd) = self.current_dir
            && cwd.starts_with(repo_root)
        {
            reasons.push(ActiveReason::CurrentDir);
        }

        if self.process_cwds.iter().any(|p| p.starts_with(repo_root)) {
            reasons.push(ActiveReason::RunningProcess);
        }

        if artifact_paths.iter().any(|p| is_cargo_lock_held(p)) {
            reasons.push(ActiveReason::CargoLock);
        }

        if has_fresh_git_index_lock(repo_root, now) {
            reasons.push(ActiveReason::GitLock);
        }

        if let Some(mtime) = newest_mtime
            && now
                .duration_since(mtime)
                .map(|age| age < RECENT_WRITE_WINDOW)
                .unwrap_or(true)
        {
            reasons.push(ActiveReason::RecentWrite);
        }

        reasons
    }
}

/// Non-blocking advisory flock probe on `<artifact>/.cargo-lock`.
/// Cargo never deletes `.cargo-lock`, so we MUST test the OS lock rather than `Path::exists()`.
#[cfg(unix)]
fn is_cargo_lock_held(artifact_dir: &Path) -> bool {
    use std::fs::OpenOptions;
    use std::os::unix::io::AsRawFd;

    let lock_path = artifact_dir.join(".cargo-lock");
    let Ok(file) = OpenOptions::new().read(true).open(&lock_path) else {
        return false;
    };
    let fd = file.as_raw_fd();
    // SAFETY: `fd` is a valid open file descriptor for the duration of this call.
    let rc = unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        // We acquired the lock -> no active Cargo process holds it; release immediately.
        unsafe {
            libc::flock(fd, libc::LOCK_UN);
        }
        false
    } else {
        let err = std::io::Error::last_os_error();
        matches!(
            err.raw_os_error(),
            Some(code) if code == libc::EWOULDBLOCK || code == libc::EAGAIN
        )
    }
}

#[cfg(not(unix))]
fn is_cargo_lock_held(_artifact_dir: &Path) -> bool {
    false
}

fn has_fresh_git_index_lock(repo_root: &Path, now: SystemTime) -> bool {
    let Some(git_dir) = resolve_git_dir(repo_root) else {
        return false;
    };
    let lock_path = git_dir.join("index.lock");
    let Ok(meta) = std::fs::symlink_metadata(&lock_path) else {
        return false;
    };
    let Ok(mtime) = meta.modified() else {
        return false;
    };
    now.duration_since(mtime)
        .map(|age| age < GIT_LOCK_FRESH_WINDOW)
        .unwrap_or(true)
}

fn resolve_git_dir(repo_root: &Path) -> Option<PathBuf> {
    let dot_git = repo_root.join(".git");
    let meta = std::fs::symlink_metadata(&dot_git).ok()?;
    if meta.is_dir() {
        return Some(dot_git);
    }
    if meta.is_file() {
        let content = std::fs::read_to_string(&dot_git).ok()?;
        let line = content.lines().next()?.trim();
        let raw = line.strip_prefix("gitdir:")?.trim();
        let target = PathBuf::from(raw);
        let resolved = if target.is_absolute() {
            target
        } else {
            repo_root.join(target)
        };
        return std::fs::canonicalize(resolved).ok();
    }
    None
}

#[cfg(target_os = "macos")]
fn collect_other_process_cwds() -> Vec<PathBuf> {
    use std::ffi::CStr;
    use std::mem::{size_of, zeroed};

    const PROC_ALL_PIDS: u32 = 1;
    let self_pid = std::process::id() as libc::c_int;
    // Query buffer size needed for all PIDs.
    let bytes_needed = unsafe { libc::proc_listpids(PROC_ALL_PIDS, 0, std::ptr::null_mut(), 0) };
    if bytes_needed <= 0 {
        return Vec::new();
    }

    let count = (bytes_needed as usize / size_of::<libc::pid_t>()).saturating_add(64);
    let mut pids: Vec<libc::pid_t> = vec![0; count];
    let filled_bytes = unsafe {
        libc::proc_listpids(
            PROC_ALL_PIDS,
            0,
            pids.as_mut_ptr().cast(),
            (pids.len() * size_of::<libc::pid_t>()) as libc::c_int,
        )
    };
    if filled_bytes <= 0 {
        return Vec::new();
    }

    let num_pids = (filled_bytes as usize) / size_of::<libc::pid_t>();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let info_size = size_of::<libc::proc_vnodepathinfo>() as libc::c_int;

    for &pid in &pids[..num_pids] {
        if pid <= 0 || pid == self_pid {
            continue;
        }
        let mut vpi: libc::proc_vnodepathinfo = unsafe { zeroed() };
        let ret = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDVNODEPATHINFO,
                0,
                (&mut vpi as *mut libc::proc_vnodepathinfo).cast(),
                info_size,
            )
        };
        if ret != info_size {
            continue;
        }
        let path_ptr = vpi.pvi_cdir.vip_path.as_ptr().cast::<libc::c_char>();
        if unsafe { *path_ptr } == 0 {
            continue;
        }
        let cstr = unsafe { CStr::from_ptr(path_ptr) };
        if let Ok(s) = cstr.to_str()
            && !s.is_empty()
            && s != "/"
        {
            seen.insert(PathBuf::from(s));
        }
    }

    seen.into_iter().collect()
}

#[cfg(target_os = "linux")]
fn collect_other_process_cwds() -> Vec<PathBuf> {
    let self_pid = std::process::id();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut seen: HashSet<PathBuf> = HashSet::new();
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let Ok(pid) = name.parse::<u32>() else {
            continue;
        };
        if pid == self_pid {
            continue;
        }
        if let Ok(cwd) = std::fs::read_link(entry.path().join("cwd")) {
            if cwd != Path::new("/") {
                seen.insert(cwd);
            }
        }
    }
    seen.into_iter().collect()
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn collect_other_process_cwds() -> Vec<PathBuf> {
    let _ = HashSet::<PathBuf>::new();
    Vec::new()
}

/// Returns available disk bytes for unprivileged users on the volume hosting `path`.
#[cfg(unix)]
pub fn available_disk_bytes(path: &Path) -> Option<u64> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let mut probe = path;
    while !probe.exists() {
        probe = probe.parent()?;
    }
    let c_path = CString::new(probe.as_os_str().as_bytes()).ok()?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
    if rc != 0 {
        return None;
    }
    let block_size = if stat.f_frsize > 0 {
        stat.f_frsize as u64
    } else {
        stat.f_bsize as u64
    };
    Some((stat.f_bavail as u64).saturating_mul(block_size))
}

#[cfg(not(unix))]
pub fn available_disk_bytes(_path: &Path) -> Option<u64> {
    None
}

/// Read-only check for macOS APFS Time Machine local snapshots (never deletes anything).
#[cfg(target_os = "macos")]
pub fn macos_local_snapshots_count() -> Option<usize> {
    let output = std::process::Command::new("tmutil")
        .args(["listlocalsnapshots", "/"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let count = stdout
        .lines()
        .filter(|line| line.trim_start().starts_with("com.apple.TimeMachine."))
        .count();
    Some(count)
}

#[cfg(not(target_os = "macos"))]
pub fn macos_local_snapshots_count() -> Option<usize> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_context_captures_current_dir_and_detects_recent_write() {
        let now = SystemTime::now();
        let cwd = std::fs::canonicalize(std::env::current_dir().unwrap()).unwrap();
        let ctx = ActiveContext {
            current_dir: Some(cwd.clone()),
            process_cwds: vec![],
        };
        let reasons = ctx.detect_reasons(&cwd, &[], Some(now - Duration::from_secs(60)), now);
        assert!(reasons.contains(&ActiveReason::CurrentDir));
        assert!(reasons.contains(&ActiveReason::RecentWrite));

        let old_reasons = ctx.detect_reasons(
            Path::new("/nonexistent-repo-for-test"),
            &[],
            Some(now - Duration::from_secs(7200)),
            now,
        );
        assert!(old_reasons.is_empty());
    }

    #[test]
    fn available_disk_bytes_returns_some_on_unix() {
        let cwd = std::env::current_dir().unwrap();
        #[cfg(unix)]
        assert!(available_disk_bytes(&cwd).is_some());
        #[cfg(not(unix))]
        let _ = available_disk_bytes(&cwd);
    }
}
