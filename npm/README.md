# offcut (npm)

This npm package is a thin wrapper around the Rust `offcut` CLI.

On install, it downloads a prebuilt binary for your OS/CPU and exposes the `offcut` command.

## Quick Start

```bash
npx offcut
# or
npm i -g offcut
offcut
```

## Requirements

- Node.js >= 14
- `git` available on `PATH` (uses `git check-ignore`, `git ls-files`, and `git log`)

## Usage

```bash
# Default (interactive TUI across cwd + AI agent worktrees + /tmp & /var/tmp)
offcut

# Only scan the current working directory
offcut --cwd-only

# Limit to specific sources (repeatable: cwd, agents, lody, gemini, codex, cursor, claude, tmp...)
offcut --source agents --source tmp

# Explicit scan root(s)
offcut --root /path/to/workspace

# Scan-only reports
offcut scan
offcut scan --summary
offcut scan --json

# Inspect discovered scan roots & disk diagnostics
offcut roots

# Self-update the offcut binary
offcut update --check
offcut update

# One-flag preset cleanup (non-active agent worktrees & /tmp >= 1d old)
offcut clean --preset ephemeral-1d --dry-run
offcut clean --preset ephemeral-1d --yes
```

Run `offcut --help` for the full CLI reference.

## Supported Platforms

Prebuilt binaries are provided for:

- macOS: `x64`, `arm64`
- Linux (gnu): `x64`, `arm64`
- Windows (MSVC): `x64`

For Linux `x64` prebuilt releases (`x86_64-unknown-linux-gnu`), CI enforces that required GLIBC symbols do not exceed `GLIBC_2.36`.

If your platform isn’t covered, build from source (Rust required):

```bash
cargo install --git https://github.com/zxch3n/offcut --bin offcut
```

## Install Details & Troubleshooting

- This package downloads a prebuilt binary during `npm install` into `vendor/` and runs it via a small JS shim at `bin/offcut.js`.
- To use a custom mirror, set `OFFCUT_DOWNLOAD_BASE` (or legacy `CLEAN_MY_CODE_DOWNLOAD_BASE` / `CLEAN_CODE_DOWNLOAD_BASE`) to a base URL that mirrors the GitHub Releases layout.
