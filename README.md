# clean-my-code

A small, super fast tool to scan and remove **gitignored build artifacts** (e.g. `target/`, `target-*`, `node_modules/`, `dist/`, `.zig-cache/`) across your current workspace, AI coding agent worktrees, and temp directories — **grouped by Git repo root and tagged by source**.

<img width="1294" height="1166" alt="CleanShot 2026-01-06 at 16 16 54@2x" src="https://github.com/user-attachments/assets/2428085f-8627-41f7-9f96-59abadafd567" />

Instead of blindly deleting by directory name, it verifies every candidate with `git check-ignore` **and** confirms the directory contains **zero tracked files** (`git ls-files`) before counting or deleting anything.

## What it does

- **Default multi-root discovery** (when `--root` is omitted):
  - Scans the current working directory (`[cwd]`) and automatically discovers linked Git worktrees registered in `.git/worktrees/*/gitdir`.
  - Scans existing curated AI coding agent worktree subdirectories (never top-level dotdirs containing logs/sessions/recordings):
    - `[lody]`: `~/.lody/repos`, `~/.lody/security-worktrees`
    - `[gemini]`: `~/.gemini/antigravity{,-cli,-ide}/worktrees`, `~/.gemini/{sandbox,tmp}` (respects `GEMINI_CLI_HOME`)
    - `[codex]`: `~/.codex/worktrees`, `~/.codex/.tmp` (respects `CODEX_HOME`)
    - `[cursor]`: `~/.cursor/worktrees`
    - `[claude]`: `~/.claude/worktrees`, `~/.claude-worktrees`, `~/.claude-squad/worktrees`, plus repo-internal `.claude/worktrees`
    - `[windsurf]`, `[conductor]`, `[superset]` (incl. Paradev), `[t3]`, `[emdash]`, `[opencode]`, `[vibe]`
  - Scans `/tmp` and `/var/tmp` on Unix (strictly limited to directories owned by your user UID and verified by Git; never scans macOS `/var/folders` root).
- **Explicit `--root`** (repeatable) overrides default discovery and scans only the specified root(s). Use `--cwd-only` to scan only `.`, or `--source <name>` to filter sources (e.g. `--source agents --source tmp`).
- **Active workspace protection**:
  - Detects running processes' working directories (via macOS `libproc` / Linux `/proc`), held Cargo `.cargo-lock` advisory locks, fresh `.git/index.lock`, current working directory, and modifications `<1h`.
  - Marks active repos with `[active]`, skips them in TUI presets (`1`/`2`/`3`/`a`), and highlights them in confirmation prompts.
- **Physical disk usage & APFS awareness**:
  - Computes real allocated disk blocks (`st_blocks * 512` on Unix) with `(dev, ino)` hardlink deduplication (accurate for `pnpm`/`uv` hardlinks and sparse files) and ignores macOS `SF_DATALESS` cloud placeholders and `.DS_Store` mtimes.
  - Reports actual volume free-space delta after cleanup and hints if macOS Time Machine local snapshots are holding reclaimed blocks (read-only check; never deletes snapshots).
- **Interactive TUI (default)**:
  - Sorted by **Size descending** by default (`Tab` cycles Size / Age / Source), with **0 repos auto-selected** on launch.
  - Top **Scope filter bar** (`←`/`→` to filter by `All`, `cwd`, `gemini`, `lody`, `codex`, `tmp`, etc.), color-coded `Source` column, and a bottom **Inspector** showing full untruncated path, artifact breakdown, Git branch/HEAD, and active status.
  - One-key selection presets: `1` (`>1d` non-active agent/tmp), `2` (`>7d` non-active agent/tmp), `3` (`>180d` non-active all).
- **Agent-friendly CLI (`scan` & `clean`)**:
  - Pass `--json` to `scan` or `clean` (`--dry-run` or `--yes`) for pure structured JSON on `stdout`.

## Install

Option 1: via npm (prebuilt binary)

```bash
npx clean-my-code
# or
npm i -g clean-my-code
```

Option 2: build from source (Rust required)

```bash
# From the project root
cargo install --path .

# Or run directly
cargo run --release -- --help
```

## Usage

Default (TUI across cwd + agent worktrees + `/tmp`):

```bash
clean-my-code
```

Only scan the current directory:

```bash
clean-my-code --cwd-only
```

Filter default discovery to specific sources (repeatable):

```bash
clean-my-code --source gemini --source codex --source tmp
clean-my-code --source agents --source tmp scan --json
```

Choose explicit scan root(s) (disables default multi-root discovery):

```bash
clean-my-code --root /path/to/workspace
clean-my-code --root ~/code --root /tmp/bench
```

Exclude path prefix(es):

```bash
clean-my-code --exclude ~/code/keep-warm
```

Control parallelism (Rayon):

```bash
clean-my-code --threads 8
```

TUI options:

```bash
clean-my-code tui --min-size 1MiB
clean-my-code tui --dry-run
```

Scan-only report (no TUI):

```bash
clean-my-code scan
clean-my-code scan --summary
clean-my-code scan --sort age --top 20 --older-than 7
clean-my-code scan --json
```

Inspect discovered scan roots & environment diagnostics:

```bash
clean-my-code roots
clean-my-code roots --json
```

Add artifact dir names or simple `prefix*` / `*suffix` patterns (repeatable):

```bash
clean-my-code --artifact .gradle --artifact "build-*"
```

Only use your custom list (disable built-ins):

```bash
clean-my-code --no-default-artifacts --artifact target --artifact node_modules
```

Run `clean-my-code --help` for the full CLI reference.

### CLI cleanup (no TUI)

```bash
# One-flag preset cleanup for non-active agent worktrees & /tmp older than 1 day
clean-my-code clean --preset ephemeral-1d --dry-run
clean-my-code clean --preset ephemeral-1d --yes

# Preview agent/tmp artifacts older than 1 day without deleting
clean-my-code --source agents --source tmp clean --older-than 1 --dry-run

# Delete without prompting (for scripts and AI agents)
clean-my-code --source gemini --source tmp clean --older-than 1 --yes --json

# Explicit root cleanup
clean-my-code --root /path/to/workspace clean --older-than 30 --min-size 100MiB --dry-run

# Disable age and size filtering explicitly
clean-my-code --root /path/to/workspace clean --older-than 0 --min-size 0 --yes
```

Filters apply to each repo as a whole: by default, its combined artifact size must
be at least `1MiB`, and its newest artifact modification must be at least 180 days
old (excluding `.DS_Store`, not the Git commit date). Repos with live active signals
(running process, Cargo/Git lock, current dir) are skipped by `clean` unless
`--include-active` is passed. `--older-than 0` disables age filtering.

`--dry-run` never deletes, even with `--yes`. Without `--yes`, deletion requires
confirmation in a terminal; scripts must pass `--yes`. Only configured artifact
directories ignored by Git and containing zero tracked files are eligible, and both
checks are repeated right before deletion. Cleanup errors produce a nonzero exit
code; earlier successful deletions are not rolled back.

## TUI keybindings

- `↑` / `↓` (`j` / `k`, `g` / `G`, `PgUp` / `PgDn`, mouse wheel & click): navigate workspaces or artifacts
- `←` / `→` (`h` / `l` / `f`): switch source scope filter (`All`, `cwd`, `lody`, `gemini`, `tmp`, ...)
- `/`: live multi-term search across repo name, path, branch, source, and artifact dirs
- `Space`: toggle selection on highlighted repo (or individual artifact when Inspector is focused)
- `i`: focus the right-hand Inspector artifact list to toggle individual dirs inside a repo
- `1`: select non-active agent/tmp repos `>= 1d` old (in current view)
- `2`: select non-active agent/tmp repos `>= 7d` old (in current view)
- `3`: select non-active repos `>= 180d` old (in current view)
- `a` / `n`: select all non-active / clear all in current view
- `Tab` / `r`: cycle sort (`size` / `age` / `source`) · `r` re-sorts frozen live scan
- `o` / `c`: reveal highlighted repo in Finder/file manager · copy full path to clipboard
- `Enter`: review per-source breakdown & largest targets, then confirm deletion
- `?`: toggle full keybinding help overlay
- `q` / `Esc`: quit (or exit artifact focus / clear active search)

## Default artifact patterns

These directory names and patterns are treated as candidates (only counted/deleted if `git check-ignore` says they are ignored **and** `git ls-files` confirms zero tracked files inside):

- General: `target`, `target-*`, `dist`, `build`, `out`, `obj`, `Debug`, `Release`, `coverage`
- Frontend / JS / Node: `node_modules`, `bower_components`, `elm-stuff`, `.next`, `.nuxt`, `.svelte-kit`, `.astro`, `storybook-static`, `_site`, `.turbo`, `.parcel-cache`, `.vite`, `.vitest`, `.nx`, `.open-next`, `.nitro`, `.output`, `.vinxi`, `.react-router`, `.rsbuild`, `.metro-cache`, `.angular`, `playwright-report`, `test-results`
- Python: `__pycache__`, `.pytest_cache`, `.mypy_cache`, `.ruff_cache`, `.tox`, `.nox`, `.venv`, `venv`, `.pixi`, `*.egg-info`, `.ipynb_checkpoints`, `htmlcov`, `.pyre`, `.pytype`
- JVM / Android / Haskell / Elixir / Zig: `.gradle`, `.cxx`, `.kotlin`, `dist-newstyle`, `.stack-work`, `_build`, `.elixir_ls`, `.zig-cache`, `zig-cache`, `zig-out`
- CMake / C++ / .NET: `.vs`, `CMakeFiles`, `cmake-build-*`, `_deps`, `vcpkg_installed`
- Apple / Flutter: `Pods`, `Carthage`, `.swiftpm`, `.build`, `DerivedData`, `.dart_tool`

## Notes

- Requires `git` on `PATH` and follows Git ignore rules (`.gitignore`, `.git/info/exclude`, global excludes).
- On Unix, size is computed from allocated physical disk blocks (`st_blocks * 512`) with `(dev, ino)` hardlink deduplication; on Windows, file lengths are summed.
- Linux prebuilt releases (`x86_64-unknown-linux-gnu`) are CI-checked to require at most `GLIBC_2.36`.
- The built-in list is intentionally conservative. It excludes stateful or user-managed directories that may contain secrets, local databases, deployment metadata, or agent state (e.g. `.wrangler`, `.terraform`, `.direnv`, `.vercel`, `.serverless`, `.claude`, `.codex`, `.cursor`, `.gemini`, `public`, `packages`, `bin`, `vendor`, `bazel-out`, `tmp`). Add them explicitly via `--artifact` only if you are sure they are safe to remove.
- The TUI is built with `ratatui` + `crossterm`. If keybindings/rendering are odd, check your terminal settings and input method conflicts.
