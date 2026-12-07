use std::{path::Path, time::SystemTime};

use crate::sources::{SourceKind, user_home_dir};

pub fn display_rel_path(base: &Path, path: &Path) -> String {
    match path.strip_prefix(base) {
        Ok(rel) if rel.as_os_str().is_empty() => ".".to_string(),
        Ok(rel) => rel.display().to_string(),
        Err(_) => display_tilde_path(path),
    }
}

pub fn display_tilde_path(path: &Path) -> String {
    if let Some(home) = user_home_dir()
        && let Ok(rel) = path.strip_prefix(&home)
    {
        if rel.as_os_str().is_empty() {
            return "~".to_string();
        }
        return format!("~/{}", rel.display());
    }
    path.display().to_string()
}

/// Produces a crisp, human-readable semantic label for known agent worktree layouts
/// while falling back to a clean relative / tilde path for ordinary directories.
///
/// Examples:
/// - `[lody]` `~/.lody/repos/github---loro-dev---loro/worktrees/ecf1022a-8a8c-...`
///   -> `loro-dev/loro · ecf1022a`
/// - `[gemini]` `~/.gemini/antigravity-cli/worktrees/49325cac-.../subagent-Full-E2E-self-00f10383`
///   -> `subagent-Full-E2E · 49325cac`
/// - `[codex]` `~/.codex/worktrees/a448/lody`
///   -> `lody · a448`
/// - `[cursor]` `~/.cursor/worktrees/tandb/hun`
///   -> `tandb · hun`
pub fn format_semantic_location(
    source: SourceKind,
    source_root: &Path,
    repo_root: &Path,
) -> String {
    let rel = display_rel_path(source_root, repo_root);
    let parts: Vec<&str> = rel
        .split(['/', '\\'])
        .filter(|s| !s.is_empty() && *s != ".")
        .collect();

    match source {
        SourceKind::Lody => {
            // Pattern: `<slug>/worktrees/<uuid>[/<subdir>...]`
            if parts.len() >= 3 && parts[1] == "worktrees" {
                let repo_slug = pretty_lody_slug(parts[0]);
                let short_id = short_id(parts[2]);
                if parts.len() > 3 {
                    return format!("{repo_slug}/{} · {short_id}", parts[3..].join("/"));
                }
                return format!("{repo_slug} · {short_id}");
            }
            if !parts.is_empty() {
                let first = pretty_lody_slug(parts[0]);
                if parts.len() > 1 {
                    return format!("{first}/{}", parts[1..].join("/"));
                }
                return first;
            }
        }
        SourceKind::Gemini => {
            // Pattern: `<conv-uuid>/subagent-<name>-self-<hash>[/<subdir>...]`
            if parts.len() >= 2 {
                let conv = short_id(parts[0]);
                let agent = parts[1].strip_prefix("subagent-").unwrap_or(parts[1]);
                let agent_clean = agent
                    .rsplit_once("-self-")
                    .map(|(head, _)| head)
                    .unwrap_or(agent);
                if parts.len() > 2 {
                    return format!("{agent_clean}/{} · {conv}", parts[2..].join("/"));
                }
                return format!("{agent_clean} · {conv}");
            }
        }
        SourceKind::Codex => {
            // Pattern: `<4-hex>/<repo-name>[/<subdir>...]`
            if parts.len() >= 2 {
                let id = short_id(parts[0]);
                let repo = parts[1..].join("/");
                return format!("{repo} · {id}");
            }
        }
        SourceKind::Cursor
        | SourceKind::Windsurf
        | SourceKind::Conductor
        | SourceKind::Superset
        | SourceKind::T3 => {
            // Pattern: `<repo>/<workspace-id>[/<subdir>...]`
            if parts.len() >= 2 {
                let repo = parts[0];
                let ws = short_id(parts[1]);
                if parts.len() > 2 {
                    return format!("{repo}/{} · {ws}", parts[2..].join("/"));
                }
                return format!("{repo} · {ws}");
            }
        }
        SourceKind::Worktree => {
            return display_tilde_path(repo_root);
        }
        _ => {}
    }

    if rel == "." {
        repo_root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| display_tilde_path(repo_root))
    } else {
        rel
    }
}

fn pretty_lody_slug(slug: &str) -> String {
    let segs: Vec<&str> = slug.split("---").collect();
    if segs.len() >= 3 && matches!(segs[0], "github" | "gitlab" | "bitbucket") {
        format!("{}/{}", segs[1], segs[2..].join("-"))
    } else if segs.len() == 2 && segs[0] == "local" {
        format!("local:{}", short_id(segs[1]))
    } else {
        slug.to_string()
    }
}

fn short_id(raw: &str) -> &str {
    // Trim UUIDs or long hex hashes to 8 chars, keep short human names intact.
    let is_uuid_or_hex = raw.len() >= 12 && raw.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-');
    if is_uuid_or_hex { &raw[..8] } else { raw }
}

pub fn render_proportional_bar(value: u64, max: u64, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if max == 0 || value == 0 {
        return "░".repeat(width);
    }
    let ratio = (value as f64 / max as f64).clamp(0.0, 1.0);
    let filled = ((ratio * width as f64).round() as usize).clamp(1, width);
    let empty = width - filled;
    format!("{}{}", "█".repeat(filled), "░".repeat(empty))
}

pub fn middle_truncate(input: &str, max_chars: usize) -> String {
    let chars: Vec<char> = input.chars().collect();
    if chars.len() <= max_chars {
        return input.to_string();
    }
    if max_chars <= 3 {
        return chars.into_iter().take(max_chars).collect();
    }
    let keep = max_chars - 1;
    let head = keep / 2;
    let tail = keep - head;
    let mut out = String::with_capacity(max_chars + 3);
    for ch in &chars[..head] {
        out.push(*ch);
    }
    out.push('…');
    for ch in &chars[chars.len() - tail..] {
        out.push(*ch);
    }
    out
}

pub fn format_age_compact(mtime: Option<SystemTime>, now: SystemTime) -> String {
    let Some(mtime) = mtime else {
        return "-".to_string();
    };
    let Ok(duration) = now.duration_since(mtime) else {
        return "0m".to_string();
    };
    let secs = duration.as_secs();
    if secs < 3600 {
        format!("{}m", (secs / 60).max(1))
    } else if secs < 86_400 {
        format!("{}h", secs / 3600)
    } else {
        format!("{}d", secs / 86_400)
    }
}

pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 7] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];

    if bytes < 1024 {
        return format!("{bytes} B");
    }

    let mut size = bytes as f64;
    let mut unit_index = 0usize;
    while size >= 1024.0 && unit_index < UNITS.len() - 1 {
        size /= 1024.0;
        unit_index += 1;
    }

    format!("{size:.1} {}", UNITS[unit_index])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn middle_truncate_preserves_head_and_tail() {
        assert_eq!(middle_truncate("short", 10), "short");
        assert_eq!(
            middle_truncate("antigravity-cli/worktrees/49325cac/subagent-verifier", 20),
            "antigravi…t-verifier"
        );
    }

    #[test]
    fn format_age_compact_handles_minutes_hours_days() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(10 * 86_400);
        assert_eq!(
            format_age_compact(Some(now - Duration::from_secs(600)), now),
            "10m"
        );
        assert_eq!(
            format_age_compact(Some(now - Duration::from_secs(5 * 3600)), now),
            "5h"
        );
        assert_eq!(
            format_age_compact(Some(now - Duration::from_secs(3 * 86_400)), now),
            "3d"
        );
    }

    #[test]
    fn semantic_location_formats_agent_worktrees_cleanly() {
        assert_eq!(
            format_semantic_location(
                SourceKind::Lody,
                Path::new("/u/.lody/repos"),
                Path::new(
                    "/u/.lody/repos/github---loro-dev---loro/worktrees/ecf1022a-8a8c-488c-be27-c5559d3cf42a"
                )
            ),
            "loro-dev/loro · ecf1022a"
        );
        assert_eq!(
            format_semantic_location(
                SourceKind::Codex,
                Path::new("/u/.codex/worktrees"),
                Path::new("/u/.codex/worktrees/a448/lody")
            ),
            "lody · a448"
        );
        assert_eq!(
            format_semantic_location(
                SourceKind::Gemini,
                Path::new("/u/.gemini/antigravity-cli/worktrees"),
                Path::new(
                    "/u/.gemini/antigravity-cli/worktrees/49325cac-8056-4046-8589-03b0c5e253bc/subagent-Full-E2E-self-00f10383"
                )
            ),
            "Full-E2E · 49325cac"
        );
    }

    #[test]
    fn proportional_bar_renders_expected_width() {
        assert_eq!(render_proportional_bar(0, 100, 5), "░░░░░");
        assert_eq!(render_proportional_bar(100, 100, 5), "█████");
        assert_eq!(render_proportional_bar(50, 100, 6), "███░░░");
    }
}
