use std::{path::Path, time::SystemTime};

use crate::sources::user_home_dir;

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

pub fn middle_truncate(input: &str, max_chars: usize) -> String {
    let chars: Vec<char> = input.chars().collect();
    if chars.len() <= max_chars {
        return input.to_string();
    }
    if max_chars <= 3 {
        return chars.into_iter().take(max_chars).collect();
    }
    let keep = max_chars - 1; // 1 char for '…'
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
}
