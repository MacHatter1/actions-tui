<div align="center">

# `actions-tui`

**Stop alt-tabbing to GitHub and clicking through four pages just to see why CI failed.**

A native, pure-Rust terminal cockpit for GitHub Actions — failed jobs open straight to the error, jobs move live on a Gantt waterfall, panels drag and dock anywhere, and CPU drops to 0% when idle.

<p>
  <img alt="Rust 2024" src="https://img.shields.io/badge/rust-2024-orange?style=flat-square&logo=rust">
  <img alt="Pure Rust TLS" src="https://img.shields.io/badge/TLS-rustls%20(no%20OpenSSL)-7cc7ff?style=flat-square">
  <img alt="Page Render" src="https://img.shields.io/badge/96k%20log-0.18%20ms%2Fpage-6fd08c?style=flat-square">
  <img alt="Idle CPU" src="https://img.shields.io/badge/idle%20CPU-0%25-b79cff?style=flat-square">
</p>

</div>

```text
 harbor-labs/actions-tui › #1280 › integration-tests                                    ● LIVE
╭ 1 Workflow Runs ──────── 5 runs ╮╭ 3 Log Viewer ⠿  4 errors ──────────── Ln 64,210 / 96,000 ╮
│ ⠹ #1281 Stream job logs   2m 30s││▌ ✗ E0308 mismatched types · wrong_offset.rs:28  1/4 ‹N n›│
│▌✗ #1280 Index large logs 16m 07s││ ▾ 121  Run cargo test --workspace --all-features [ / ]   │
│ ✓ #1279 Cache workspace   2m 01s││ 64208   test layout::zoom_fills_area ... ok             ││
│ ⊘ #1278 Release v0.1.0    1m 04s││ 64209   Compiling actions-tui-fixtures v0.1.0           ││
╰─────────────────────────────────╯│ 64210 ▶ ##[error]error[E0308]: mismatched types         ▪│
╭ 2 Jobs & Steps ─────── 2/3 done ╮│ 64211     --> tests/fixtures/compile_fail/offset.rs:28  ││
│ ✓ lint & fmt                33s ││ 64213  28 |     viewer.jump_to(offset);                 ││
│▌✗ integration-tests      7m 22s ││ 64214     |            ------- ^^^^^^ expected `usize`  ││
│   ├─ ✓ Checkout              6s │╰─ wrap · timestamps ─────────────────────── 96,000 lines ─╯
│   ├─ ✓ Compile workspace 4m 12s │╭ 4 Run Details ────────────────────── 4 errors · 3 warns ╮
│   └─ ✗ Run integration   2m 49s ││▌ ✗ integration-tests › Run integration · Ln 64,210 e Jump│
│ ○ release-artifacts     skipped ││ Workflow CI / Build & Test  Branch feat/fast-log-viewer  │
╰─────────────────────────────────╯╰──────────────────────────────────────────────────────────╯
 / Search   n/N Errors   x Card   D Error list   z Zoom   ^K Switch             ? Help   q Quit
```

---

## Why `actions-tui`?

GitHub's Actions web UI works fine until you're in flow:

- **The click tax:** push from your terminal → switch to browser → Actions tab → workflow → failed job → wait for the right step to expand → scroll past setup noise to the actual error.
- **`Cmd+F` breaks on collapsed steps:** GitHub's virtualized DOM hides unexpanded groups, and opening raw logs dumps 96,000 unformatted lines into a browser tab.
- **No pipeline overview:** flat links hide which jobs ran in parallel, which one is on the critical path, and how much time is left.

`actions-tui` keeps the entire CI loop in one fast, keyboard-and-mouse-native terminal screen — **no account, no daemon, no browser, no OpenSSL**.

---

## Highlights

### 1. Failed Jobs Open Straight to the Error
- **Instant jump (`0.04 µs`):** Selecting a failed job jumps directly to the first detected error with context (even inside a 96,000-line log).
- **Zero-duplication triage:**
  - `Run Details` pins a 1-row failure locator at the top (`e` / `Enter` jumps straight to it).
  - `Log Viewer` pins a 1-row **Failure Banner** (`x` expands it to a 3-row diagnostic card with file path, source line, and carets; scrolling away auto-hides it while preserving your scroll anchor).
  - Press **`D`** for a responsive **Error Index Drawer** (right-docked on wide terminals `≥ 85` cols, in-place top list on narrow panes) to live-preview every error before committing.
- Press **`E`** to collapse the entire log down to error lines ± 3 lines of context, or **`y`** to copy the active error via OSC-52.

### 2. Live Pipeline Visibility (Compact Tree + Gantt Waterfall)
- **Compact Status Tree (default):** Completed and queued jobs collapse to one row; active jobs show smooth 80-step fractional progress bars (`▏▎▍▌▋▊▉█`), live braille spinners, and remaining-time ETAs computed from recent run history.
- **Live Gantt Waterfall (`v`):** Toggle a shared time-axis waterfall (`0s … 2m ▼ … 6m`) to see job parallelism, start offsets, live `▼` cursor, and amber over-estimate alerts at a glance.
- **Click any step** (or hit **`Ctrl+K`**) to jump straight to that step's log section.

### 3. Sub-Millisecond 96,000-Line Log Engine
- **SIMD indexing (`memchr`):** Indexes 96,000 lines, errors, warnings, and nested `##[group]` sections in a single pass.
- **Virtualized viewport + lazy ANSI:** Parses ANSI SGR colors and highlights exact search matches *only* for the ~40 visible rows — never allocates across the full log.
- **Error & search minimap:** A 1-column right-edge track projects error ticks (red) and search matches (cyan) across the whole file.
- **Sticky foldable `##[group]` headers:** Keeps the active command pinned at the top while you're 64,000 lines deep (`[` / `]` jump groups, `Enter` folds/unfolds, jumps auto-unfold ancestors).

### 4. Grab Any Panel and Drop It Anywhere
- **Mouse drag-and-drop:** Grab any panel's title bar and drop it on the Left, Right, Top, Bottom, or Center (swap) of any other panel — with a tinted `#17304A` drop preview that keeps underlying text readable.
- **Draggable split borders & zoom:** Drag the seam between any two panels to resize (or use `H`/`J`/`K`/`L`), double-click a title bar (or press `z`) to zoom fullscreen, and your custom layout is atomically saved to `~/.config/actions-tui/layout.json`.

### 5. Night Shift Palette, 0% Idle CPU & Zero Rate-Limit Waste
- **Night Shift truecolor theme:** Layered dark surfaces (`#0E1117` recessed canvas vs `#141922` lit focused panel), `#7CC7FF` focus accent decoupled from `#B79CFF` running state, automatic 256-color fallback, plus `--theme auto` and `--theme light`.
- **Genuine 0% idle CPU:** Once runs settle, all periodic tick timers disarm completely (`std::future::pending()`).
- **Rate-limit friendly:** Uses `ETag` / `If-None-Match` conditional polling (GitHub `304 Not Modified` responses cost 0 quota), honors `Retry-After` and `x-ratelimit-reset`, and paginates runs with >100 jobs.
- **Safe terminal cleanup:** Restores raw mode, mouse capture, alternate screen, and cursor cleanly on `q`, `Ctrl+C`, `SIGTERM`, `SIGHUP`, input PTY disconnect, or panic.

---

## Performance

Measured with the built-in headless benchmark (`./target/release/actions-tui --bench`) on Apple Silicon against a realistic **96,000-line** GitHub Actions log with ANSI colors, error minimap, Failure Banner, and sticky group headers enabled:

| Metric | Result |
| :--- | :--- |
| Index 96,000 lines + groups + errors | **8.3 – 12.3 ms** (single pass) |
| Jump to first error (line 64,210) | **0.04 µs** |
| Full 120×40 frame render (200-frame avg) | **0.18 ms / page** |
| Full 120×40 frame render (p99) | **0.25 ms / page** |
| Idle CPU (all runs completed) | **0%** (timers disarmed) |

Run it yourself on your own machine:
```bash
cargo run --release -- --bench
```

---

## Quick Start

### Build from source
Requires Rust (edition 2024). Zero C/OpenSSL system libraries needed (`reqwest` uses `rustls`).

```bash
cargo build --release
```

### Try the interactive demo (no GitHub token required)
Includes a live simulated workflow with moving jobs/ETAs and a failed job carrying a 96,000-line Rust compiler log:

```bash
./target/release/actions-tui --demo
```

### Monitor a real GitHub Actions repository
Run inside any Git repository with a GitHub `origin` remote, or pass `--repo` explicitly:

```bash
# Auto-detects current git repo + GITHUB_TOKEN / GH_TOKEN / `gh auth token`
./target/release/actions-tui

# Explicit repository
./target/release/actions-tui --repo owner/name

# Custom poll interval & theme
./target/release/actions-tui --repo owner/name --poll-secs 3 --theme dark
```

### CLI Options

| Flag | Default | Description |
| :--- | :--- | :--- |
| `--repo <OWNER/NAME>` | git `origin` | Target GitHub repository (falls back to `--demo` if not in a GitHub repo) |
| `--token <TOKEN>` | `GITHUB_TOKEN`, `GH_TOKEN`, or `gh auth token` | GitHub personal access token |
| `--demo` | off | Run with live simulated jobs and a 96,000-line failed job log |
| `--bench` | off | Run the 96,000-line headless indexing & rendering benchmark and exit |
| `--poll-secs <SECONDS>` | `5` | Polling interval while workflows/jobs are active |
| `--theme <auto\|dark\|light>` | `dark` | Terminal color palette (`dark` uses Night Shift truecolor when supported) |

---

## Controls

### Navigation & Focus
| Key / Mouse | Action |
| :--- | :--- |
| `1` `2` `3` `4` / `Tab` / `Shift+Tab` | Focus Runs, Jobs, Logs, or Details |
| `j` / `k` / `↑` / `↓` / Mouse wheel | Move selection or scroll logs |
| `PgUp` / `PgDn` / `Ctrl+U` / `Ctrl+D` | Page scroll logs |
| `h` / `l` / `←` / `→` | Horizontal scroll logs (display-cell aware) |
| `g` / `G` | Jump to top / bottom of logs |
| `Ctrl+K` | Fuzzy Quick Switcher across jobs & steps (failures ranked first) |
| `r` | Force refresh (bypasses cached log) |
| `?` / `q` / `Ctrl+C` | Toggle help / Quit |

### Failure Triage & Log Debugging
| Key / Mouse | Action |
| :--- | :--- |
| `e` / `Enter` *(in Details)* | Jump straight to the first error |
| `n` / `N` | Next / previous error (or next / previous search match) |
| `x` | Toggle 1-row Failure Banner ↔ 3-row diagnostic card |
| `D` | Toggle responsive Error Index Drawer (`j/k` preview, `Enter` jump, `Esc` restore) |
| `E` | Toggle errors-only view (±3 lines of context) |
| `/` | Case-insensitive log search (`Enter` apply, `Esc` clear) |
| `[` / `]` / `Enter` *(in Logs)* | Previous / next `##[group]` · Fold/unfold current group |
| `w` / `t` / `f` | Toggle soft wrap / GitHub timestamps / follow (tail) mode |
| `o` / `y` | Open run or job in browser / Copy active error or URL (OSC-52) |
| Click expanded step | Jump directly to that step's log section |

### Panels & Layout
| Key / Mouse | Action |
| :--- | :--- |
| `v` | Toggle Jobs panel between Compact Tree and Live Gantt Waterfall |
| Drag panel title bar | Dock Left / Right / Top / Bottom or Swap with any panel |
| Drag border seam / `H` `J` `K` `L` | Resize split ratios (persisted to `~/.config/actions-tui/layout.json`) |
| `z` / Double-click title bar | Zoom focused panel fullscreen (`z` or `Esc` to restore) |
| `p` / `s` / `R` | Cycle layout preset / Swap focused panel / Reset default layout |

---

## Architecture

Eight focused modules, zero external runtime dependencies:

```text
src/
├── main.rs        # CLI flags, async git/gh discovery, --bench runner
├── app.rs         # 0%-idle tokio event loop, mouse/key handlers, PTY/signal guards
├── ui.rs          # Night Shift palette, virtualized log renderer, waterfall, overlays
├── log_index.rs   # Single-pass SIMD memchr line/group/error index & linear search
├── layout.rs      # Binary split-tree docking, divider resize, atomic JSON persistence
├── github.rs      # Pure-Rust reqwest/rustls API client, ETag cache, backoff, pagination
├── demo.rs        # Live workflow simulator & deterministic 96,000-line log generator
└── types.rs       # Shared domain models and UI snapshot contract
```
