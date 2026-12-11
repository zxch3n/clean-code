# offcut

[![npm version](https://img.shields.io/npm/v/offcut)](https://www.npmjs.com/package/offcut)
[![CI](https://github.com/zxch3n/offcut/actions/workflows/ci.yml/badge.svg)](https://github.com/zxch3n/offcut/actions/workflows/ci.yml)
![Platforms](https://img.shields.io/badge/platform-macOS%20%7C%20Linux%20%7C%20Windows-blue)

**Free tens to hundreds of GB of disk space by cleaning old `node_modules/`, `target/`, `.next/`, and other Git-ignored build folders across your repos and AI coding agent workspaces.**

Only deletes well-known build and cache folders that are ignored by Git and contain zero tracked files — your source code, configs, and uncommitted work stay untouched.

```bash
npx offcut        # interactive TUI (starts with nothing selected)
npx offcut scan   # read-only report (deletes nothing)
```

![offcut interactive TUI showing 342.7 GiB of build artifacts across 164 repos](docs/tui-screenshot.png)

*Real scan on a developer Mac: 342.7 GiB of Git-ignored build folders across 164 repos and AI agent worktrees, with `[active]` workspaces automatically protected.*

## Why offcut?

If you use Rust, Node.js, Python, or AI coding agents (Claude Code, Codex, Cursor, Lody, Gemini CLI, Conductor, etc.), parallel worktrees each leave behind multi-GB `target/` and `node_modules/` folders outside your main repo.

- **Verified safe by Git**: never deletes blindly by folder name — every folder must pass `git check-ignore` **and** have zero tracked files (`git ls-files`), checked both when scanning and right before deleting.
- **Protects active workspaces**: automatically detects running processes, Cargo/Git locks, your current directory, and recent edits (`<1h`), marking them `[active]` and skipping them in presets.
- **Finds hidden AI agent folders automatically**: scans your current directory, linked Git worktrees, AI agent worktree folders, and `/tmp` & `/var/tmp` (owned by your user only).
- **Shows real disk space freed**: handles `pnpm`/`uv` hardlinks accurately, reports actual disk space freed after cleanup, and warns if macOS Time Machine local snapshots are still holding space.
- **Conservative & transparent**: never follows symlinks, never modifies Git state, and starts with nothing selected. Deletions are permanent (not sent to Trash) — preview anytime with `scan` or `--dry-run`.

| Feature | `offcut` | `npkill` | `kondo` |
| --- | :---: | :---: | :---: |
| Multi-language (`target/`, `node_modules/`, `.next/`, `.venv/`, …) | ✅ | JS/TS only | ✅ |
| Auto-discovers AI coding agent worktrees + `/tmp` | ✅ | ❌ | ❌ |
| Double Git check (`git check-ignore` + 0 tracked files) | ✅ | ❌ | ❌ |
| Active workspace protection (running processes & locks) | ✅ | ❌ | ❌ |
| APFS / hardlink-accurate disk sizing + Time Machine hint | ✅ | ❌ | ❌ |
| Agent-ready CLI (`scan`, `--preset`, `--json`) | ✅ | Limited | Limited |

## Install

Run without installing (prebuilt binaries are shipped via platform-specific npm `optionalDependencies` with zero `postinstall` scripts, built by [release.yml](.github/workflows/release.yml) and published with Sigstore provenance + SHA-256 `checksums.txt` on [GitHub Releases](https://github.com/zxch3n/offcut/releases)):

```bash
npx offcut
```

Or install globally via npm, Homebrew, or Cargo:

```bash
npm i -g offcut
# or Homebrew (macOS / Linux)
brew install zxch3n/tap/offcut
# or build from source (Rust required)
cargo install --git https://github.com/zxch3n/offcut
```

Check for updates or self-update later:

```bash
offcut update --check
offcut update
```

## Let your AI agent clean your disk

Install the built-in [Agent Skill](skills/offcut/SKILL.md) into Claude Code, Cursor, Codex, or Gemini CLI with one command:

```bash
npx skills add zxch3n/offcut
```

Or copy and paste this prompt directly to your AI coding agent:

```text
Use `offcut` to scan and safely clean old, Git-ignored build folders (like `target/`, `node_modules/`, `.next/`, `build/`, `.venv/`) across my code repositories, AI coding agent worktrees, and `/tmp`.

About `offcut`:
- It is a fast Rust CLI. Use `offcut` if already installed, otherwise run it via `npx --yes offcut`.
- It only targets well-known build/cache folders that are BOTH ignored by Git (`git check-ignore`) AND contain zero tracked files (`git ls-files`). It never touches tracked code, `.env`, or stateful config directories.
- It automatically detects `[active]` workspaces (running processes, Cargo/Git locks, recent writes) and skips them unless `--include-active` is explicitly passed.
- Deletions are permanent (not sent to Trash), so always preview before deleting.

Please follow these steps:
1. Run `offcut scan --summary` and `offcut scan --min-size 10MiB --top 25` (or prefix with `npx --yes` if not installed) to get a compact overview of reclaimable disk space by source and the largest repos.
2. Summarize the total space found, breakdown by source (`lody`, `gemini`, `codex`, `cursor`, `claude`, `cwd`, `tmp`, etc.), top repos, and any `[active]` workspaces that will be skipped.
3. Run a dry-run preview of a safe cleanup plan — for example, `offcut clean --preset ephemeral-1d --dry-run` (non-active AI agent worktrees & `/tmp` older than 1 day) or `offcut --source agents --source tmp clean --older-than 7 --dry-run` (note: `clean --older-than` without `--preset` or `--source` also includes the current workspace) — and show me the exact repo count and size before asking for my confirmation.
4. Only after I confirm, run the agreed `offcut clean ... --yes` command (do NOT pass `--include-active` unless I explicitly ask).
5. Report how much space was deleted, the actual volume free-space delta, and any follow-up hints (such as macOS Time Machine local snapshots or `pnpm store prune`).
```

## Usage

```bash
# Interactive TUI across cwd + AI agent worktrees + /tmp & /var/tmp (default)
offcut

# Only scan the current working directory
offcut --cwd-only

# Filter default discovery to specific sources (repeatable)
offcut --source agents --source tmp
offcut --source gemini --source codex --source tmp

# Scan explicit root(s) instead of default discovery
offcut --root ~/code --root /tmp/bench

# Exclude path prefix(es)
offcut --exclude ~/code/keep-warm

# Print a read-only scan report without launching the TUI
offcut scan
offcut scan --summary
offcut scan --sort age --top 20 --older-than 7
offcut scan --json

# Show discovered scan roots, volume free space, and Time Machine snapshot diagnostics
offcut roots
offcut roots --json
```

### Non-interactive CLI cleanup

```bash
# Preview non-active agent worktrees & /tmp older than 1 day
offcut clean --preset ephemeral-1d --dry-run

# Delete after reviewing (presets: ephemeral-1d, ephemeral-7d, old-30d)
offcut clean --preset ephemeral-1d --yes

# Structured JSON output for scripts
offcut --source agents --source tmp clean --older-than 1 --yes --json

# Explicit root cleanup with age and size thresholds
offcut --root ~/code clean --older-than 30 --min-size 100MiB --dry-run
```

> **Defaults for `clean`**: Filters apply to each repo as a whole (without `--preset`: combined artifact size `>= 1MiB`, newest artifact mtime `>= 180d` excluding `.DS_Store`). Active repos are skipped unless `--include-active` is passed. `--dry-run` never deletes, even with `--yes`.

## TUI keybindings

| Key | Action |
| --- | --- |
| `↑` / `↓`, `j` / `k`, `g` / `G`, `PgUp` / `PgDn` | Navigate workspaces (mouse wheel & click supported) |
| `←` / `→`, `h` / `l`, `f` | Switch source scope filter (`All`, `cwd`, `lody`, `gemini`, `tmp`, …) |
| `/` | Live search across repo name, path, branch, source, and artifacts |
| `Space` | Toggle selection on the highlighted repo |
| `i` | Open **Inspector** modal (full path, Git info, active status & per-artifact toggles) |
| `1` / `2` / `3` | Selection presets by artifact age: `>1d` · `>7d` · `>30d` (all sources, always skip `[active]`) |
| `a` / `n` | Select all non-active / clear all in current view |
| `Tab` | Cycle sort (`size` / `age` / `source`); streaming results stay sorted |
| `o` / `c` | Reveal repo in Finder/file manager · copy full path to clipboard |
| `c` (result screen) | Copy suggested follow-up commands, or the summary when there are none |
| `Enter` | Review per-source breakdown & confirm cleanup |
| `?` | Show keybinding help overlay |
| `q` / `Esc` | Quit (or close Inspector / clear active search) |

Presets are sticky while a scan is still streaming: rows that arrive later are matched automatically. Single-repo/artifact `Space` and Inspector toggles preserve the active streaming preset for newly arriving rows, while bulk `a`/`n` and scope/search changes cancel or pause it.

On the cleanup-complete screen, `c` copies any suggested follow-up commands as plain pasteable lines (falling back to the summary). After the TUI exits, the same summary is printed to the terminal so you can also select and copy it normally.

<details>
<summary><strong>Discovered AI agent worktree directories</strong></summary>

When `--root` is omitted, `offcut` scans `[cwd]` (plus linked Git worktrees via `.git/worktrees/*/gitdir`), `/tmp` & `/var/tmp` (owned by your user UID only, verified by Git), and only specific worktree subdirectories (never top-level dotdirs containing logs, sessions, or credentials):

- `[lody]`: `~/.lody/repos`, `~/.lody/security-worktrees`
- `[gemini]`: `~/.gemini/antigravity{,-cli,-ide}/worktrees`, `~/.gemini/{sandbox,tmp}` (respects `GEMINI_CLI_HOME`)
- `[codex]`: `~/.codex/worktrees`, `~/.codex/.tmp` (respects `CODEX_HOME`)
- `[cursor]`: `~/.cursor/worktrees`
- `[claude]`: `~/.claude/worktrees`, `~/.claude-worktrees`, `~/.claude-squad/worktrees`, plus repo-internal `.claude/worktrees`
- `[windsurf]`, `[conductor]`, `[superset]` (incl. Paradev), `[t3]`, `[emdash]`, `[opencode]`, `[vibe]`

</details>

<details>
<summary><strong>Default artifact patterns (conservative by design)</strong></summary>

Only counted or deleted if `git check-ignore` says they are ignored **and** `git ls-files` confirms zero tracked files inside:

- **General**: `target`, `target-*`, `dist`, `build`, `out`, `obj`, `Debug`, `Release`, `coverage`
- **Frontend / JS / Node**: `node_modules`, `bower_components`, `elm-stuff`, `.next`, `.nuxt`, `.svelte-kit`, `.astro`, `storybook-static`, `_site`, `.turbo`, `.parcel-cache`, `.vite`, `.vitest`, `.nx`, `.open-next`, `.nitro`, `.output`, `.vinxi`, `.react-router`, `.rsbuild`, `.metro-cache`, `.angular`, `playwright-report`, `test-results`
- **Python**: `__pycache__`, `.pytest_cache`, `.mypy_cache`, `.ruff_cache`, `.tox`, `.nox`, `.venv`, `venv`, `.pixi`, `*.egg-info`, `.ipynb_checkpoints`, `htmlcov`, `.pyre`, `.pytype`
- **JVM / Android / Haskell / Elixir / Zig**: `.gradle`, `.cxx`, `.kotlin`, `dist-newstyle`, `.stack-work`, `_build`, `.elixir_ls`, `.zig-cache`, `zig-cache`, `zig-out`
- **CMake / C++ / .NET**: `.vs`, `CMakeFiles`, `cmake-build-*`, `_deps`, `vcpkg_installed`
- **Apple / Flutter**: `Pods`, `Carthage`, `.swiftpm`, `.build`, `DerivedData`, `.dart_tool`

Add custom patterns with `--artifact <NAME>` (supports `prefix*` / `*suffix`), or disable built-ins with `--no-default-artifacts`.

The built-in list intentionally excludes stateful or user-managed directories that may contain secrets, local databases, deployment metadata, or agent state (e.g. `.wrangler`, `.terraform`, `.direnv`, `.vercel`, `.serverless`, `.claude`, `.codex`, `.cursor`, `.gemini`, `public`, `packages`, `bin`, `vendor`, `bazel-out`, `tmp`).

</details>

<details>
<summary><strong>Technical details & platform notes</strong></summary>

- **Disk accounting**: on Unix, sizes are computed from allocated physical disk blocks (`st_blocks * 512`) with `(dev, ino)` hardlink deduplication, ignoring macOS `SF_DATALESS` cloud placeholders and `.DS_Store` mtimes. On macOS, directory traversal uses `getattrlistbulk(2)` for faster scanning.
- **Parallel deletion**: large trees are removed by a recursive Rayon walker that parallelizes sibling directories and large file groups. The decision uses the scan's entry count as well as physical bytes, because hardlink-deduplicated `pnpm` trees can report almost zero bytes while containing hundreds of thousands of entries. Deleting is metadata-bound, so macOS defaults to a modest worker count; `--threads <N>` overrides both scan and deletion parallelism.
- **Active process detection**: inspects running processes' working directories via macOS `libproc` / Linux `/proc`, non-blocking `.cargo-lock` advisory locks, fresh `.git/index.lock` files, current working directory, and modifications `<1h`.
- **Read-only Git usage**: only invokes `git check-ignore`, `git ls-files`, and `git log`; requires `git` on `PATH` and respects `.gitignore`, `.git/info/exclude`, and global excludes.
- **Prebuilt binaries**: macOS (`arm64`, `x64`), Linux (`x64` CI-checked for `GLIBC <= 2.36`, `arm64`), and Windows (`x64`).
- **Extra CLI options**: `--threads <N>` controls Rayon parallelism for both scanning and deletion; `offcut tui --min-size 1MiB --dry-run` customizes the TUI. Run `offcut --help` for the full reference.

</details>
