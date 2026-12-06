use std::{
    collections::HashSet,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use anyhow::{Context, Result, anyhow};
use serde::Serialize;

use crate::sources::user_home_dir;

#[derive(Debug, Clone, Serialize)]
pub struct GitHead {
    pub hash: String,
    pub unix_seconds: i64,
    pub iso8601: String,
    pub branch: Option<String>,
}

/// Finds the nearest Git repo root (`.git` dir OR file) at or above `start`.
///
/// Safety boundaries:
/// - Never crosses `boundary` upward when `boundary` is `Some` (prevents escaping a system/agent/tmp root).
/// - Never falls back to `$HOME/.git` (dotfiles repo with `*` gitignore) unless `start == $HOME` or `boundary == Some($HOME)`.
/// - Stops immediately at any `.git` file (even a broken worktree), preventing parent `.gitignore` misattribution.
pub fn find_git_root(start: &Path, boundary: Option<&Path>) -> Option<PathBuf> {
    let home = user_home_dir().and_then(|h| std::fs::canonicalize(h).ok());
    let mut current = Some(start);
    while let Some(dir) = current {
        if has_dot_git(dir) {
            if let Some(ref home_dir) = home
                && dir == home_dir
                && start != home_dir
                && boundary != Some(home_dir.as_path())
            {
                return None;
            }
            return Some(dir.to_path_buf());
        }
        if let Some(limit) = boundary
            && dir == limit
        {
            return None;
        }
        current = dir.parent();
    }
    None
}

/// Batch-filters `candidates` belonging to `repo_root`, returning ONLY those that are:
/// 1. Ignored by Git (`git check-ignore --stdin -z`), AND
/// 2. Contain ZERO tracked files (`git ls-files -z -- <paths...>`).
///
/// Broken worktrees / dubious ownership (`exit 128`) silently yield an empty list.
pub fn filter_cleanable_artifacts(repo_root: &Path, candidates: &[PathBuf]) -> Vec<PathBuf> {
    if candidates.is_empty() {
        return Vec::new();
    }

    let mut rel_to_abs: Vec<(PathBuf, PathBuf)> = Vec::with_capacity(candidates.len());
    for abs in candidates {
        if let Ok(rel) = abs.strip_prefix(repo_root)
            && !rel.as_os_str().is_empty()
        {
            rel_to_abs.push((rel.to_path_buf(), abs.clone()));
        }
    }
    if rel_to_abs.is_empty() {
        return Vec::new();
    }

    let ignored_rels = match batch_git_check_ignore(repo_root, &rel_to_abs) {
        Ok(set) => set,
        Err(_) => return Vec::new(),
    };
    if ignored_rels.is_empty() {
        return Vec::new();
    }

    let ignored_pairs: Vec<(PathBuf, PathBuf)> = rel_to_abs
        .into_iter()
        .filter(|(rel, _)| ignored_rels.contains(rel))
        .collect();

    let tracked_prefixes = match batch_find_tracked_dirs(repo_root, &ignored_pairs) {
        Ok(set) => set,
        Err(_) => return Vec::new(),
    };

    ignored_pairs
        .into_iter()
        .filter(|(rel, _)| !tracked_prefixes.contains(rel))
        .map(|(_, abs)| abs)
        .collect()
}

fn batch_git_check_ignore(
    repo_root: &Path,
    rel_to_abs: &[(PathBuf, PathBuf)],
) -> Result<HashSet<PathBuf>> {
    let mut child = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["check-ignore", "--stdin", "-z"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("failed to spawn git check-ignore in {repo_root:?}"))?;

    if let Some(mut stdin) = child.stdin.take() {
        for (rel, _) in rel_to_abs {
            write_path_nul(&mut stdin, rel)?;
        }
    }

    let output = child
        .wait_with_output()
        .with_context(|| format!("failed to wait on git check-ignore in {repo_root:?}"))?;

    match output.status.code() {
        Some(0) => Ok(parse_nul_paths(&output.stdout)),
        Some(1) => Ok(HashSet::new()),
        Some(code) => Err(anyhow!("git check-ignore failed with exit code {code}")),
        None => Err(anyhow!("git check-ignore terminated by signal")),
    }
}

fn batch_find_tracked_dirs(
    repo_root: &Path,
    ignored_pairs: &[(PathBuf, PathBuf)],
) -> Result<HashSet<PathBuf>> {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(repo_root).args(["ls-files", "-z", "--"]);
    for (rel, _) in ignored_pairs {
        cmd.arg(rel);
    }

    let output = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .with_context(|| format!("failed to run git ls-files in {repo_root:?}"))?;

    if !output.status.success() {
        return Err(anyhow!(
            "git ls-files failed with exit code {:?}",
            output.status.code()
        ));
    }

    let tracked_files = parse_nul_paths(&output.stdout);
    if tracked_files.is_empty() {
        return Ok(HashSet::new());
    }

    let mut dirty_dirs = HashSet::new();
    for tracked in &tracked_files {
        for (rel, _) in ignored_pairs {
            if tracked.starts_with(rel) {
                dirty_dirs.insert(rel.clone());
            }
        }
    }
    Ok(dirty_dirs)
}

pub fn is_git_ignored(repo_root: &Path, path: &Path) -> Result<bool> {
    let rel = path.strip_prefix(repo_root).with_context(|| {
        format!("path is not under repo root: repo={repo_root:?}, path={path:?}")
    })?;

    let output = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["check-ignore", "--quiet", "--"])
        .arg(rel)
        .stderr(Stdio::null())
        .output()
        .with_context(|| format!("failed to run git check-ignore in {repo_root:?}"))?;

    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        Some(code) => Err(anyhow!("git check-ignore failed with exit code {code}")),
        None => Err(anyhow!("git check-ignore terminated by signal")),
    }
}

pub fn has_tracked_files(repo_root: &Path, path: &Path) -> Result<bool> {
    let rel = path.strip_prefix(repo_root).with_context(|| {
        format!("path is not under repo root: repo={repo_root:?}, path={path:?}")
    })?;

    let output = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["ls-files", "-z", "--"])
        .arg(rel)
        .stderr(Stdio::null())
        .output()
        .with_context(|| format!("failed to run git ls-files in {repo_root:?}"))?;

    if !output.status.success() {
        return Err(anyhow!(
            "git ls-files failed with exit code {:?}",
            output.status.code()
        ));
    }

    Ok(!output.stdout.is_empty())
}

pub fn git_head(repo_root: &Path) -> Result<Option<GitHead>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["log", "-1", "--format=%H%n%ct%n%cI"])
        .stderr(Stdio::null())
        .output()
        .with_context(|| format!("failed to run git log in {repo_root:?}"))?;

    if !output.status.success() {
        return Ok(None);
    }

    let stdout = String::from_utf8(output.stdout).context("git log output is not valid UTF-8")?;
    let mut lines = stdout.lines();

    let hash = lines.next().unwrap_or_default().trim().to_string();
    let unix_seconds: i64 = lines
        .next()
        .unwrap_or_default()
        .trim()
        .parse()
        .context("failed to parse git unix timestamp")?;
    let iso8601 = lines.next().unwrap_or_default().trim().to_string();

    if hash.is_empty() || iso8601.is_empty() {
        return Ok(None);
    }

    let branch = read_branch_name(repo_root);

    Ok(Some(GitHead {
        hash,
        unix_seconds,
        iso8601,
        branch,
    }))
}

fn read_branch_name(repo_root: &Path) -> Option<String> {
    let dot_git = repo_root.join(".git");
    let git_dir = if dot_git.is_dir() {
        dot_git
    } else if dot_git.is_file() {
        let text = std::fs::read_to_string(&dot_git).ok()?;
        let raw = text.lines().next()?.trim().strip_prefix("gitdir:")?.trim();
        let path = PathBuf::from(raw);
        if path.is_absolute() {
            path
        } else {
            repo_root.join(path)
        }
    } else {
        return None;
    };

    let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let line = head.lines().next()?.trim();
    if let Some(ref_name) = line.strip_prefix("ref: refs/heads/") {
        Some(ref_name.to_string())
    } else {
        line.strip_prefix("ref: ")
            .map(|ref_name| ref_name.to_string())
    }
}

/// Discovers all linked git worktrees registered in `<git_dir>/worktrees/*/gitdir`.
/// Handles both absolute paths and Git 2.48+ relative `gitdir` paths.
pub fn discover_linked_worktrees(repo_root: &Path) -> Vec<PathBuf> {
    let git_dir = if repo_root.join(".git").is_dir() {
        repo_root.join(".git")
    } else if repo_root.join("HEAD").is_file() && repo_root.join("worktrees").is_dir() {
        repo_root.to_path_buf()
    } else {
        return Vec::new();
    };

    let worktrees_dir = git_dir.join("worktrees");
    let Ok(entries) = std::fs::read_dir(&worktrees_dir) else {
        return Vec::new();
    };

    let mut discovered = Vec::new();
    for entry in entries.flatten() {
        let entry_path = entry.path();
        let gitdir_file = entry_path.join("gitdir");
        let Ok(raw) = std::fs::read_to_string(&gitdir_file) else {
            continue;
        };
        let raw = raw.trim();
        if raw.is_empty() {
            continue;
        }
        let target_dot_git = {
            let p = PathBuf::from(raw);
            if p.is_absolute() {
                p
            } else {
                entry_path.join(p)
            }
        };
        let Some(wt_root) = target_dot_git.parent() else {
            continue;
        };
        if let Ok(canon) = std::fs::canonicalize(wt_root)
            && canon.is_dir()
        {
            discovered.push(canon);
        }
    }

    discovered.sort();
    discovered.dedup();
    discovered
}

fn has_dot_git(dir: &Path) -> bool {
    std::fs::symlink_metadata(dir.join(".git")).is_ok()
}

fn write_path_nul(stdin: &mut impl Write, path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        stdin.write_all(path.as_os_str().as_bytes())?;
    }
    #[cfg(not(unix))]
    {
        let s = path.to_string_lossy().replace('\\', "/");
        stdin.write_all(s.as_bytes())?;
    }
    stdin.write_all(&[0])?;
    Ok(())
}

fn parse_nul_paths(bytes: &[u8]) -> HashSet<PathBuf> {
    let mut set = HashSet::new();
    for chunk in bytes.split(|&b| b == 0) {
        if chunk.is_empty() {
            continue;
        }
        #[cfg(unix)]
        {
            use std::ffi::OsStr;
            use std::os::unix::ffi::OsStrExt;
            let p = PathBuf::from(OsStr::from_bytes(chunk));
            set.insert(normalize_rel_path(p));
        }
        #[cfg(not(unix))]
        {
            if let Ok(s) = std::str::from_utf8(chunk) {
                let p = PathBuf::from(s);
                set.insert(normalize_rel_path(p));
            }
        }
    }
    set
}

fn normalize_rel_path(path: PathBuf) -> PathBuf {
    // Strip trailing slashes if git ever emits them.
    path.components().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static NEXT_TEST_DIR: AtomicU64 = AtomicU64::new(0);

    fn make_temp_dir(prefix: &str) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "{prefix}-{}-{stamp}-{}",
            std::process::id(),
            NEXT_TEST_DIR.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        std::fs::canonicalize(path).unwrap()
    }

    #[test]
    fn ignored_dir_with_force_tracked_file_is_rejected() {
        let root = make_temp_dir("clean-my-code-tracked");
        assert!(
            Command::new("git")
                .arg("init")
                .arg(&root)
                .output()
                .unwrap()
                .status
                .success()
        );
        fs::write(root.join(".gitignore"), "build/\ndist/\n").unwrap();
        fs::create_dir_all(root.join("build")).unwrap();
        fs::write(root.join("build/deploy.sh"), "#!/bin/sh\n").unwrap();
        fs::create_dir_all(root.join("dist")).unwrap();
        fs::write(root.join("dist/bundle.js"), "console.log(1)\n").unwrap();

        assert!(
            Command::new("git")
                .arg("-C")
                .arg(&root)
                .args(["add", "-f", "build/deploy.sh"])
                .output()
                .unwrap()
                .status
                .success()
        );

        let cleanable = filter_cleanable_artifacts(&root, &[root.join("build"), root.join("dist")]);
        assert_eq!(cleanable, vec![root.join("dist")]);
        assert!(has_tracked_files(&root, &root.join("build")).unwrap());
        assert!(!has_tracked_files(&root, &root.join("dist")).unwrap());

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn find_git_root_respects_boundary_and_orphan_dot_git_file() {
        let outer = make_temp_dir("clean-my-code-boundary");
        fs::create_dir_all(outer.join(".git")).unwrap();
        let inner = outer.join("subroot");
        let candidate = inner.join("project/target");
        fs::create_dir_all(&candidate).unwrap();

        // With boundary at `inner`, MUST NOT escape to `outer/.git`.
        assert_eq!(find_git_root(&candidate, Some(&inner)), None);
        // Without boundary, finds `outer`.
        assert_eq!(find_git_root(&candidate, None), Some(outer.clone()));

        // Broken `.git` file inside `.claude/worktrees/orphan` MUST act as hard boundary.
        let orphan = outer.join(".claude/worktrees/orphan");
        fs::create_dir_all(orphan.join("build")).unwrap();
        fs::write(orphan.join(".git"), "gitdir: /nonexistent/worktree\n").unwrap();
        assert_eq!(find_git_root(&orphan.join("build"), None), Some(orphan));

        let _ = fs::remove_dir_all(outer);
    }

    #[test]
    fn discover_linked_worktrees_supports_relative_and_absolute_gitdir() {
        let root = make_temp_dir("clean-my-code-wt-discover");
        let main_repo = root.join("main-repo");
        let wt_abs = root.join("wt-abs");
        let wt_rel = root.join("wt-rel");
        fs::create_dir_all(main_repo.join(".git/worktrees/w1")).unwrap();
        fs::create_dir_all(main_repo.join(".git/worktrees/w2")).unwrap();
        fs::create_dir_all(&wt_abs).unwrap();
        fs::create_dir_all(&wt_rel).unwrap();

        fs::write(
            main_repo.join(".git/worktrees/w1/gitdir"),
            format!("{}\n", wt_abs.join(".git").display()),
        )
        .unwrap();
        fs::write(
            main_repo.join(".git/worktrees/w2/gitdir"),
            "../../../../wt-rel/.git\n",
        )
        .unwrap();

        let found = discover_linked_worktrees(&main_repo);
        assert_eq!(found, vec![wt_abs, wt_rel]);

        let _ = fs::remove_dir_all(root);
    }
}
