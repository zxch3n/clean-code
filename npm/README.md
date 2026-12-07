# offcut

**Free tens to hundreds of GB of disk space by cleaning old `node_modules/`, `target/`, `.next/`, and other Git-ignored build folders across your repos and AI coding agent workspaces.**

Only deletes well-known build and cache folders that are ignored by Git (`git check-ignore`) and contain zero tracked files (`git ls-files`).

```bash
npx offcut        # interactive TUI (starts with nothing selected)
npx offcut scan   # read-only report (deletes nothing)
```

![offcut interactive TUI](https://raw.githubusercontent.com/zxch3n/offcut/main/docs/tui-screenshot.png)

## Highlights

- **Verified safe by Git**: checks `git check-ignore` + zero tracked files before scanning and again right before deleting.
- **Protects active workspaces**: automatically skips repos with running processes, Cargo/Git locks, or recent edits (`<1h`).
- **Finds AI agent worktrees automatically**: discovers `lody`, `gemini`, `codex`, `cursor`, `claude`, `windsurf`, `conductor`, `superset`, `t3`, `emdash`, `opencode`, `vibe`, linked Git worktrees, and `/tmp`.
- **Real disk space reporting**: APFS/hardlink-accurate sizing (`pnpm`/`uv`) + macOS Time Machine local snapshot hints.

## Usage

```bash
# Interactive TUI (default)
npx offcut

# Read-only scan summary
npx offcut scan --summary

# Preview non-active AI agent worktrees & /tmp older than 1 day
npx offcut clean --preset ephemeral-1d --dry-run

# Clean after previewing
npx offcut clean --preset ephemeral-1d --yes

# Inspect discovered roots & disk diagnostics
npx offcut roots

# Self-update the binary
offcut update
```

## Supported Platforms

Prebuilt Rust binaries are installed automatically via platform-specific `optionalDependencies` (no `postinstall` scripts — works out of the box with `npm`, `pnpm v10+`, `Bun`, and `--ignore-scripts`):

- macOS: `arm64`, `x64`
- Linux (glibc <= 2.36): `x64`, `arm64`
- Windows: `x64`

Requires Node.js >= 14 and `git` on `PATH`. Set `OFFCUT_BINARY` to override the binary path.

Full documentation, Homebrew tap (`brew install zxch3n/tap/offcut`), TUI keybindings, and the built-in AI agent skill (`npx skills add zxch3n/offcut`) are on GitHub: https://github.com/zxch3n/offcut
