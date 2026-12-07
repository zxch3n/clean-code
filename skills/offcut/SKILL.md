---
name: offcut
description: Safely scan and clean old, Git-ignored build folders (node_modules, target, .next, build, .venv, etc.) across code repos, AI coding agent worktrees, and /tmp using the offcut CLI. Use when the user asks to free disk space, clean build artifacts, prune stale agent worktrees, or audit disk usage across dev workspaces.
---

# offcut — Safe Disk Cleanup for Repos & AI Agent Worktrees

`offcut` is a fast Rust CLI that finds and deletes **only** well-known build and cache directories (`target/`, `node_modules/`, `.next/`, `build/`, `.venv/`, etc.) that are **both** ignored by Git (`git check-ignore`) **and** contain **zero tracked files** (`git ls-files`).

It automatically discovers the current workspace, linked Git worktrees, AI coding agent worktree directories (`lody`, `gemini`, `codex`, `cursor`, `claude`, `windsurf`, `conductor`, `superset`, `t3`, `emdash`, `opencode`, `vibe`), and `/tmp` & `/var/tmp` (owned by the current user only), and protects `[active]` workspaces (running processes, Cargo/Git locks, current directory, recent edits `<1h`).

## How to invoke

Prefer `offcut` if it is already installed on `PATH`; otherwise run it via `npx --yes offcut`:

```bash
CMD=$(command -v offcut >/dev/null 2>&1 && echo "offcut" || echo "npx --yes offcut")
```

## Standard Workflow (Always Preview Before Deleting)

Deletions are **permanent** (not sent to OS Trash). Always follow this 5-step flow:

### 1. Scan & summarize compactly
Avoid dumping unbounded JSON on machines with 100+ worktrees. Run the compact summary and top-25 table first:

```bash
$CMD scan --summary
$CMD scan --min-size 10MiB --top 25
```

To focus only on AI agent worktrees and temp directories:

```bash
$CMD --source agents --source tmp scan --summary
$CMD --source agents --source tmp scan --min-size 10MiB --top 25
```

### 2. Report findings to the user
Summarize:
- Total reclaimable space and breakdown by source (`lody`, `gemini`, `codex`, `cursor`, `claude`, `cwd`, `tmp`, etc.).
- Top space-hogging repos and their age.
- Any `[active]` repos that will be automatically protected and skipped.

### 3. Dry-run the recommended cleanup plan
Run `--dry-run` **before** asking for confirmation so the user sees the exact repo count and byte total:

```bash
# Recommended default: non-active AI agent worktrees & /tmp older than 1 day
$CMD clean --preset ephemeral-1d --dry-run

# Other presets:
#   --preset ephemeral-7d   (non-active agent/tmp >= 7 days old)
#   --preset old-30d        (non-active repos across all sources >= 30 days old)
```

> **Note:** Running `clean --older-than N` without `--preset` or `--source` also includes the current workspace (`cwd`), not just agent/tmp directories.

Ask the user for explicit confirmation before executing deletion.

### 4. Execute cleanup (only after confirmation)
Run the confirmed command with `--yes` (prefer human-readable output over `--json` so follow-up hints like `tmutil` and `pnpm store prune` are included):

```bash
$CMD clean --preset ephemeral-1d --yes
```

**Never** pass `--include-active` unless the user explicitly asks to clean an active workspace.

### 5. Report results & follow-up hints
Report:
- Number of directories deleted and bytes removed.
- Actual volume free-space delta.
- Any follow-up hints emitted by `offcut`:
  - **macOS Time Machine local snapshots**: if freed space is still held by local snapshots, surface the read-only `tmutil thinlocalsnapshots / 999999999999 4` command (do not run `tmutil` without user approval).
  - **pnpm store**: if large `node_modules` were removed, mention `pnpm store prune`.

## Useful Diagnostics

```bash
$CMD roots          # Show discovered roots, free disk space, and Time Machine snapshot count
$CMD update --check # Check if a newer offcut release is available
```
