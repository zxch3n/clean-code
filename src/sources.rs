use std::{
    collections::HashSet,
    env,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, anyhow};
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SourceKind {
    Cwd,
    Lody,
    Gemini,
    Codex,
    Cursor,
    Claude,
    Windsurf,
    Conductor,
    Superset,
    T3,
    Emdash,
    Opencode,
    Vibe,
    Worktree,
    Tmp,
    Root,
}

impl SourceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cwd => "cwd",
            Self::Lody => "lody",
            Self::Gemini => "gemini",
            Self::Codex => "codex",
            Self::Cursor => "cursor",
            Self::Claude => "claude",
            Self::Windsurf => "windsurf",
            Self::Conductor => "conductor",
            Self::Superset => "superset",
            Self::T3 => "t3",
            Self::Emdash => "emdash",
            Self::Opencode => "opencode",
            Self::Vibe => "vibe",
            Self::Worktree => "worktree",
            Self::Tmp => "tmp",
            Self::Root => "root",
        }
    }

    pub fn is_ephemeral(self) -> bool {
        !matches!(self, Self::Cwd | Self::Root)
    }

    pub fn parse_filter(input: &str) -> Result<Vec<Self>> {
        match input.trim().to_ascii_lowercase().as_str() {
            "cwd" => Ok(vec![Self::Cwd]),
            "lody" => Ok(vec![Self::Lody]),
            "gemini" | "antigravity" => Ok(vec![Self::Gemini]),
            "codex" => Ok(vec![Self::Codex]),
            "cursor" => Ok(vec![Self::Cursor]),
            "claude" => Ok(vec![Self::Claude]),
            "windsurf" => Ok(vec![Self::Windsurf]),
            "conductor" => Ok(vec![Self::Conductor]),
            "superset" | "paradev" => Ok(vec![Self::Superset]),
            "t3" => Ok(vec![Self::T3]),
            "emdash" => Ok(vec![Self::Emdash]),
            "opencode" => Ok(vec![Self::Opencode]),
            "vibe" | "vibe-kanban" => Ok(vec![Self::Vibe]),
            "worktree" | "worktrees" => Ok(vec![Self::Worktree]),
            "tmp" | "temp" => Ok(vec![Self::Tmp]),
            "root" => Ok(vec![Self::Root]),
            "agents" | "agent" => Ok(vec![
                Self::Lody,
                Self::Gemini,
                Self::Codex,
                Self::Cursor,
                Self::Claude,
                Self::Windsurf,
                Self::Conductor,
                Self::Superset,
                Self::T3,
                Self::Emdash,
                Self::Opencode,
                Self::Vibe,
                Self::Worktree,
            ]),
            other => Err(anyhow!(
                "unknown source filter {other:?}; expected one of: cwd, agents, lody, gemini, codex, cursor, claude, windsurf, conductor, superset, t3, emdash, opencode, vibe, worktree, tmp"
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanRoot {
    pub kind: SourceKind,
    pub path: PathBuf,
    pub require_owner_uid: bool,
    pub allow_parent_git: bool,
}

#[derive(Debug, Clone)]
pub struct ScanPlan {
    pub walk_roots: Vec<ScanRoot>,
    pub attribution_roots: Vec<ScanRoot>,
    pub reverse_discover_worktrees: bool,
    pub exclude_paths: Vec<PathBuf>,
}

impl ScanPlan {
    pub fn classify_repo(&self, repo_root: &Path) -> (SourceKind, PathBuf) {
        let mut best: Option<&ScanRoot> = None;

        for root in &self.attribution_roots {
            if repo_root.starts_with(&root.path) {
                match best {
                    None => best = Some(root),
                    Some(prev) => {
                        let prev_len = prev.path.as_os_str().len();
                        let curr_len = root.path.as_os_str().len();
                        if curr_len > prev_len
                            || (curr_len == prev_len && prev.kind == SourceKind::Cwd)
                        {
                            best = Some(root);
                        }
                    }
                }
            }
        }

        if let Some(root) = best {
            (root.kind, root.path.clone())
        } else {
            let parent = repo_root
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| repo_root.to_path_buf());
            (SourceKind::Worktree, parent)
        }
    }

    pub fn is_excluded(&self, path: &Path) -> bool {
        self.exclude_paths.iter().any(|ex| path.starts_with(ex))
    }
}

pub fn build_scan_plan(
    explicit_roots: &[PathBuf],
    cwd_only: bool,
    source_filters: &[String],
    excludes: &[PathBuf],
) -> Result<ScanPlan> {
    let exclude_paths = excludes
        .iter()
        .map(|p| std::fs::canonicalize(p).unwrap_or_else(|_| p.clone()))
        .collect::<Vec<_>>();

    if !explicit_roots.is_empty() {
        let mut roots = Vec::with_capacity(explicit_roots.len());
        for raw in explicit_roots {
            let path =
                std::fs::canonicalize(raw).with_context(|| format!("invalid root: {raw:?}"))?;
            roots.push(ScanRoot {
                kind: SourceKind::Root,
                path,
                require_owner_uid: false,
                allow_parent_git: true,
            });
        }
        let attribution_roots = dedup_roots(roots);
        let walk_roots = collapse_nested_roots(&attribution_roots);
        return Ok(ScanPlan {
            walk_roots,
            attribution_roots,
            reverse_discover_worktrees: false,
            exclude_paths,
        });
    }

    let cwd = env::current_dir().context("failed to determine current working directory")?;
    let cwd = std::fs::canonicalize(&cwd)
        .with_context(|| format!("failed to canonicalize current directory: {cwd:?}"))?;

    if cwd_only {
        let root = ScanRoot {
            kind: SourceKind::Cwd,
            path: cwd,
            require_owner_uid: false,
            allow_parent_git: true,
        };
        return Ok(ScanPlan {
            walk_roots: vec![root.clone()],
            attribution_roots: vec![root],
            reverse_discover_worktrees: false,
            exclude_paths,
        });
    }

    let mut allowed_sources: Option<HashSet<SourceKind>> = None;
    if !source_filters.is_empty() {
        let mut set = HashSet::new();
        for raw in source_filters {
            for kind in SourceKind::parse_filter(raw)? {
                set.insert(kind);
            }
        }
        allowed_sources = Some(set);
    }

    let mut discovered = discover_default_roots(&cwd);
    if let Some(ref allowed) = allowed_sources {
        discovered.retain(|root| allowed.contains(&root.kind));
    }

    let attribution_roots = dedup_roots(discovered);
    let walk_roots = collapse_nested_roots(&attribution_roots);

    let reverse_discover_worktrees = match &allowed_sources {
        None => true,
        Some(allowed) => {
            allowed.contains(&SourceKind::Worktree) || allowed.contains(&SourceKind::Cwd)
        }
    };

    Ok(ScanPlan {
        walk_roots,
        attribution_roots,
        reverse_discover_worktrees,
        exclude_paths,
    })
}

pub fn user_home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        env::var_os("USERPROFILE")
            .or_else(|| env::var_os("HOME"))
            .map(PathBuf::from)
    }
    #[cfg(not(windows))]
    {
        env::var_os("HOME").map(PathBuf::from)
    }
}

fn env_dir(name: &str) -> Option<PathBuf> {
    env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn discover_default_roots(cwd: &Path) -> Vec<ScanRoot> {
    let mut candidates: Vec<(SourceKind, PathBuf, bool, bool)> = Vec::new();

    // 1. Current working directory.
    candidates.push((SourceKind::Cwd, cwd.to_path_buf(), false, true));

    // 2. Curated AI coding agent worktree & clone subdirectories (never top-level dotdirs).
    if let Some(home) = user_home_dir() {
        // Lody
        let lody = home.join(".lody");
        candidates.push((SourceKind::Lody, lody.join("repos"), false, false));
        candidates.push((
            SourceKind::Lody,
            lody.join("security-worktrees"),
            false,
            false,
        ));

        // Gemini CLI & Antigravity
        let gemini = env_dir("GEMINI_CLI_HOME").unwrap_or_else(|| home.join(".gemini"));
        for sub in [
            "antigravity-cli/worktrees",
            "antigravity/worktrees",
            "antigravity-ide/worktrees",
            "sandbox",
            "tmp",
        ] {
            candidates.push((SourceKind::Gemini, gemini.join(sub), false, false));
        }

        // OpenAI Codex CLI & Desktop
        let codex = env_dir("CODEX_HOME").unwrap_or_else(|| home.join(".codex"));
        candidates.push((SourceKind::Codex, codex.join("worktrees"), false, false));
        candidates.push((SourceKind::Codex, codex.join(".tmp"), false, false));

        // Cursor
        candidates.push((
            SourceKind::Cursor,
            home.join(".cursor/worktrees"),
            false,
            false,
        ));

        // Claude Code / Claude Desktop / Claude Squad
        let claude = env_dir("CLAUDE_CONFIG_DIR").unwrap_or_else(|| home.join(".claude"));
        candidates.push((SourceKind::Claude, claude.join("worktrees"), false, false));
        candidates.push((
            SourceKind::Claude,
            home.join(".claude-worktrees"),
            false,
            false,
        ));
        candidates.push((
            SourceKind::Claude,
            home.join(".claude-squad/worktrees"),
            false,
            false,
        ));

        // Windsurf
        candidates.push((
            SourceKind::Windsurf,
            home.join(".windsurf/worktrees"),
            false,
            false,
        ));
        candidates.push((
            SourceKind::Windsurf,
            home.join("CascadeProjects"),
            false,
            false,
        ));

        // Conductor
        let conductor =
            env_dir("CONDUCTOR_ROOT_PATH").unwrap_or_else(|| home.join("conductor/workspaces"));
        candidates.push((SourceKind::Conductor, conductor, false, false));

        // Superset / Paradev
        candidates.push((
            SourceKind::Superset,
            home.join(".superset/worktrees"),
            false,
            false,
        ));
        candidates.push((
            SourceKind::Superset,
            home.join(".paradev/worktrees"),
            false,
            false,
        ));

        // T3 Code
        candidates.push((SourceKind::T3, home.join(".t3/worktrees"), false, false));

        // Emdash
        candidates.push((
            SourceKind::Emdash,
            home.join("emdash/worktrees"),
            false,
            false,
        ));

        // OpenCode
        let opencode_base = env_dir("XDG_DATA_HOME")
            .map(|d| d.join("opencode"))
            .or_else(|| {
                #[cfg(windows)]
                {
                    env_dir("LOCALAPPDATA").map(|d| d.join("opencode"))
                }
                #[cfg(not(windows))]
                {
                    Some(home.join(".local/share/opencode"))
                }
            });
        if let Some(opencode) = opencode_base {
            candidates.push((
                SourceKind::Opencode,
                opencode.join("worktree"),
                false,
                false,
            ));
            candidates.push((SourceKind::Opencode, opencode.join("repos"), false, false));
        }
    }

    // Vibe Kanban worktrees inside OS temp dir (narrow subpath only; never scan all of /var/folders).
    let os_tmp = env::temp_dir();
    candidates.push((
        SourceKind::Vibe,
        os_tmp.join("vibe-kanban/worktrees"),
        false,
        false,
    ));
    #[cfg(unix)]
    {
        candidates.push((
            SourceKind::Vibe,
            PathBuf::from("/var/tmp/vibe-kanban/worktrees"),
            true,
            false,
        ));
    }

    // 3. System temporary directories (strictly owner-UID filtered on Unix; never /var/folders root).
    #[cfg(unix)]
    {
        candidates.push((SourceKind::Tmp, PathBuf::from("/tmp"), true, false));
        candidates.push((SourceKind::Tmp, PathBuf::from("/var/tmp"), true, false));
    }
    #[cfg(windows)]
    {
        candidates.push((SourceKind::Tmp, os_tmp, false, false));
    }

    let mut roots = Vec::new();
    for (kind, path, require_owner_uid, allow_parent_git) in candidates {
        if !path.is_dir() {
            continue;
        }
        let Ok(canon) = std::fs::canonicalize(&path) else {
            continue;
        };
        roots.push(ScanRoot {
            kind,
            path: canon,
            require_owner_uid,
            allow_parent_git,
        });
    }

    roots
}

fn dedup_roots(roots: Vec<ScanRoot>) -> Vec<ScanRoot> {
    let mut seen_paths: HashSet<PathBuf> = HashSet::new();
    #[cfg(unix)]
    let mut seen_dev_ino: HashSet<(u64, u64)> = HashSet::new();

    let mut out = Vec::new();
    for root in roots {
        if !seen_paths.insert(root.path.clone()) {
            continue;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if let Ok(meta) = std::fs::metadata(&root.path)
                && !seen_dev_ino.insert((meta.dev(), meta.ino()))
            {
                continue;
            }
        }
        out.push(root);
    }
    out
}

fn collapse_nested_roots(roots: &[ScanRoot]) -> Vec<ScanRoot> {
    let home = user_home_dir().and_then(|h| std::fs::canonicalize(h).ok());
    let mut sorted = roots.to_vec();
    // Shorter paths first so ancestors come before descendants.
    sorted.sort_by(|a, b| {
        a.path
            .as_os_str()
            .len()
            .cmp(&b.path.as_os_str().len())
            .then_with(|| a.path.cmp(&b.path))
    });

    let mut collapsed: Vec<ScanRoot> = Vec::new();
    for root in sorted {
        let already_covered = collapsed.iter().any(|existing| {
            // Never collapse curated agent/worktree subpaths into `$HOME`, because
            // scanning `$HOME` itself prunes top-level dotdirs (`.gemini`, `.codex`, `.lody`, etc.).
            if home.as_deref() == Some(existing.path.as_path()) && root.kind != SourceKind::Cwd {
                return false;
            }
            root.path.starts_with(&existing.path)
                && (!existing.require_owner_uid || root.require_owner_uid)
        });
        if !already_covered {
            collapsed.push(root);
        }
    }
    collapsed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_repo_prefers_most_specific_root() {
        let plan = ScanPlan {
            walk_roots: vec![],
            attribution_roots: vec![
                ScanRoot {
                    kind: SourceKind::Cwd,
                    path: PathBuf::from("/Users/dev"),
                    require_owner_uid: false,
                    allow_parent_git: true,
                },
                ScanRoot {
                    kind: SourceKind::Lody,
                    path: PathBuf::from("/Users/dev/.lody/repos"),
                    require_owner_uid: false,
                    allow_parent_git: false,
                },
                ScanRoot {
                    kind: SourceKind::Gemini,
                    path: PathBuf::from("/Users/dev/.gemini/antigravity-cli/worktrees"),
                    require_owner_uid: false,
                    allow_parent_git: false,
                },
            ],
            reverse_discover_worktrees: true,
            exclude_paths: vec![],
        };

        let (kind, _) = plan.classify_repo(Path::new("/Users/dev/.lody/repos/foo/worktrees/1"));
        assert_eq!(kind, SourceKind::Lody);

        let (kind, _) = plan.classify_repo(Path::new(
            "/Users/dev/.gemini/antigravity-cli/worktrees/abc/sub",
        ));
        assert_eq!(kind, SourceKind::Gemini);

        let (kind, _) = plan.classify_repo(Path::new("/Users/dev/code/my-app"));
        assert_eq!(kind, SourceKind::Cwd);

        let (kind, _) = plan.classify_repo(Path::new("/other/custom/wt"));
        assert_eq!(kind, SourceKind::Worktree);
    }

    #[test]
    fn collapse_nested_roots_avoids_duplicate_walks() {
        let roots = vec![
            ScanRoot {
                kind: SourceKind::Lody,
                path: PathBuf::from("/Users/dev/.lody/repos"),
                require_owner_uid: false,
                allow_parent_git: false,
            },
            ScanRoot {
                kind: SourceKind::Cwd,
                path: PathBuf::from("/Users/dev/.lody/repos/a/worktrees/b"),
                require_owner_uid: false,
                allow_parent_git: true,
            },
            ScanRoot {
                kind: SourceKind::Tmp,
                path: PathBuf::from("/private/tmp"),
                require_owner_uid: true,
                allow_parent_git: false,
            },
        ];
        let collapsed = collapse_nested_roots(&roots);
        assert_eq!(collapsed.len(), 2);
        assert_eq!(collapsed[0].path, PathBuf::from("/private/tmp"));
        assert_eq!(collapsed[1].path, PathBuf::from("/Users/dev/.lody/repos"));
    }

    #[test]
    fn parse_source_filter_supports_groups_and_aliases() {
        let agents = SourceKind::parse_filter("agents").unwrap();
        assert!(agents.contains(&SourceKind::Gemini));
        assert!(agents.contains(&SourceKind::Codex));
        assert!(agents.contains(&SourceKind::Lody));
        assert!(!agents.contains(&SourceKind::Cwd));
        assert!(!agents.contains(&SourceKind::Tmp));

        assert_eq!(
            SourceKind::parse_filter("antigravity").unwrap(),
            vec![SourceKind::Gemini]
        );
        assert_eq!(
            SourceKind::parse_filter("paradev").unwrap(),
            vec![SourceKind::Superset]
        );
        assert!(SourceKind::parse_filter("nonexistent").is_err());
    }
}
