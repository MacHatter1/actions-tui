<div align="center">

# `actions-tui`

**Stop alt-tabbing to GitHub and clicking through four pages just to see why CI failed.**

A native, pure-Rust terminal UI for GitHub Actions. Failed jobs open straight to the error, jobs move live on a Gantt waterfall, panels drag and dock anywhere, and timers disarm when idle. No third-party account or SaaS required.

<p>
  <img alt="Rust 1.91+" src="https://img.shields.io/badge/rust-1.91%2B-orange?style=flat-square&logo=rust">
  <img alt="Pure Rust TLS" src="https://img.shields.io/badge/TLS-rustls%20(no%20OpenSSL)-7cc7ff?style=flat-square">
  <img alt="Viewport Render" src="https://img.shields.io/badge/96k%20log%20render-0.18%20ms%2Fpage-6fd08c?style=flat-square">
  <img alt="License: MIT" src="https://img.shields.io/badge/license-MIT-b79cff?style=flat-square">
</p>

</div>

<p align="center">
  <img alt="actions-tui failed job triage on a 96,000-line log" src="assets/screenshot-triage.png" width="920">
</p>

---

## Install

### With Cargo
```bash
# Compile from crates.io (requires Rust 1.91+, zero OpenSSL/C system libraries)
cargo install actions-tui --locked

# Or download the prebuilt binary in ~2s with cargo-binstall
cargo binstall actions-tui
```

### Prebuilt binaries
Download an archive for macOS (Apple Silicon / Intel), Linux (`x86_64`), or Windows (`x86_64`) from [GitHub Releases](https://github.com/MacHatter1/actions-tui/releases) and place `actions-tui` on your `PATH`.

### From source
```bash
git clone https://github.com/MacHatter1/actions-tui.git
cd actions-tui
cargo install --path . --locked
```

---

## Quick Start

```bash
# Try the interactive demo immediately (no GitHub token needed)
actions-tui --demo

# Monitor any GitHub repo (auto-detects git `origin` + `GITHUB_TOKEN`, `GH_TOKEN`, or `gh auth token`)
actions-tui
actions-tui --repo owner/name
```

**30-second demo tour:** Press `j` to open the failed 96,000-line job (auto-jumps to the first error) → `x` to expand the 3-row diagnostic card → `D` for the error drawer → `k` then `2` then `v` for the live Gantt waterfall → `Ctrl+K` to jump to any job or step → `?` for help → `q` to quit.

> **Authentication:** Public repos work unauthenticated (subject to GitHub's 60 req/hr limit). For private repos or higher rate limits (5,000 req/hr), set `GITHUB_TOKEN` / `GH_TOKEN` (with `actions:read` / `repo` scope) or log in with `gh auth login`.

---

## Why not `gh run watch` or the Web UI?

| Workflow | GitHub Web UI | `gh run watch` / `--log-failed` | `actions-tui` |
| :--- | :--- | :--- | :--- |
| **Find the actual error** | 4 clicks + expand steps; `Cmd+F` skips collapsed groups | Dumps raw text into scrollback | **Auto-jumps straight to the first error** with banner, `x` card, `D` drawer, and error minimap |
| **Watch parallel jobs** | Flat list of links | Static text refresh | **Compact status tree + `v` live Gantt waterfall** with overlap & ETAs |
| **96,000-line logs** | Raw log tab lags; virtualized DOM breaks browser search | Slow terminal scrollback | **Virtualized viewport (`0.18 ms/page`)**, linear-time search, foldable `##[group]` headers |
| **Layout & ergonomics** | Fixed browser chrome | Single stream | **Drag-and-drop panels**, resizable splits, `z` zoom, `Ctrl+K` switcher |

---

## Highlights

### 1. Failure-First Triage
- **Lands on the error:** Opening a failed job jumps directly to the first detected error with surrounding context.
- **Layered without clutter:** `Run Details` pins a 1-row failure locator (`e`/`Enter` jumps), `Log Viewer` pins a 1-row **Failure Banner** (`x` toggles a 3-row diagnostic card with file path, source line, and carets), and **`D`** opens a responsive **Error Index Drawer** (right-docked when the Log Viewer pane is `≥ 85` columns wide, or in-place at the top on narrower panes).
- **Focused debugging:** Press **`E`** for an errors-only view (±3 lines of context), **`/`** for fast case-insensitive search with inline match highlighting, **`y`** to copy the active error (OSC-52), or **`o`** to open the job in your browser.

### 2. Live Pipeline Visibility
- **Compact Status Tree (default):** Completed and queued jobs collapse to one row; active jobs show smooth fractional progress bars, live spinners, and remaining-time ETAs estimated from recent run history.
- **Live Gantt Waterfall (`v`):** Switch to a shared time-axis waterfall to see job parallelism, start offsets, live now-cursor, and over-estimate warnings. Click any expanded step (or press **`Ctrl+K`**) to jump straight to that step's logs.

<p align="center">
  <img alt="actions-tui live Gantt waterfall view" src="assets/screenshot-waterfall.png" width="920">
</p>

### 3. Dockable Panels & Fast Log Engine
- **Grab any panel and drop it anywhere:** Drag any panel's title bar to dock Left, Right, Top, Bottom, or Swap (with a tinted preview that keeps underlying text readable). Drag split borders (or press `H`/`J`/`K`/`L`) to resize, double-click a title bar or press `z` to zoom, and layouts persist atomically to `~/.config/actions-tui/layout.json`.
- **Virtualized 96k-line logs:** Single-pass SIMD indexing (`memchr`), lazy ANSI color parsing on visible rows only, a right-edge error & search minimap, and sticky foldable `##[group]` headers (`[`/`]`/`Enter`).
- **Gentle on CPU and GitHub's API:** Periodic timers disarm completely once runs settle, `ETag` / `If-None-Match` conditional polling avoids burning quota on `304 Not Modified`, rate-limit backoff respects `Retry-After` / `x-ratelimit-reset`, and jobs paginate past 100.

---

## Benchmarks

Measured with the built-in headless benchmark (`cargo run --release --locked -- --bench`) on Apple Silicon against a 96,000-line GitHub Actions log with ANSI colors, error minimap, Failure Banner, and sticky group headers enabled:

| Stage | Measured (Apple Silicon, release) |
| :--- | :--- |
| Single-pass log + group + error indexing (96,000 lines) | **8 – 12 ms** |
| Full 120×40 viewport render (200-frame avg) | **0.18 ms / page** |
| Full 120×40 viewport render (p99) | **0.25 ms / page** |

*(Network fetch latency depends on GitHub's API; indexing and viewport rendering run locally in memory.)*

---

## Essential Controls

| Key / Mouse | Action |
| :--- | :--- |
| `1`–`4` / `Tab` | Switch focused panel (Runs, Jobs, Logs, Details) |
| `j` / `k` / Wheel | Navigate lists or scroll logs |
| `e` / `n` / `N` | Jump to first / next / previous error (or search match) |
| `x` / `D` / `E` | Toggle 3-row failure card / Error drawer / Errors-only filter |
| `v` | Toggle Jobs between Compact Tree and Live Gantt Waterfall |
| `Ctrl+K` / `/` | Quick-switch jobs & steps / Search logs |
| Drag title / border | Dock or swap panels / Resize split (`z` zooms, `R` resets) |
| `?` / `q` | Full help overlay / Quit |

<details>
<summary><strong>Full Keyboard, Mouse &amp; CLI Reference</strong></summary>

### Additional Controls
| Key / Mouse | Action |
| :--- | :--- |
| `PgUp` / `PgDn` / `Ctrl+U` / `Ctrl+D` | Page scroll logs |
| `h` / `l` / `←` / `→` | Horizontal scroll logs (display-cell aware) |
| `g` / `G` | Jump to top / bottom of logs |
| `[` / `]` / `Enter` *(in Logs)* | Previous / next `##[group]` · Fold/unfold current group |
| `w` / `t` / `f` | Toggle soft wrap / GitHub timestamps / follow (tail) mode |
| `o` / `y` | Open run or job in browser / Copy active error or URL (OSC-52) |
| Click expanded step | Jump directly to that step's log section |
| `H` / `J` / `K` / `L` | Keyboard resize focused split |
| Double-click title bar / `p` / `s` / `R` | Zoom panel / Cycle preset / Swap panel / Reset layout |
| `r` | Force refresh (bypasses cached log) |

### CLI Options
| Flag | Default | Description |
| :--- | :--- | :--- |
| `--repo <OWNER/NAME>` | git `origin` | Target GitHub repository (falls back to `--demo` if not in a GitHub repo) |
| `--token <TOKEN>` | `GITHUB_TOKEN`, `GH_TOKEN`, or `gh auth token` | GitHub personal access token |
| `--demo` | off | Run with live simulated jobs and a 96,000-line failed job log |
| `--bench` | off | Run the 96,000-line headless indexing & rendering benchmark and exit |
| `--poll-secs <SECONDS>` | `5` | Polling interval while workflows/jobs are active |
| `--theme <auto\|dark\|light>` | `dark` | Terminal color palette (`dark` uses Night Shift truecolor when `COLORTERM` supports it) |

</details>

---

## Architecture

```text
src/
├── main.rs        # CLI flags, async git/gh discovery, --bench runner
├── app.rs         # Event-driven tokio loop, mouse/key handlers, PTY/signal guards
├── ui.rs          # Night Shift palette, virtualized log renderer, waterfall, overlays
├── log_index.rs   # Single-pass SIMD memchr line/group/error index & linear search
├── layout.rs      # Binary split-tree docking, divider resize, atomic JSON persistence
├── github.rs      # Pure-Rust reqwest/rustls API client, ETag cache, backoff, pagination
├── demo.rs        # Live workflow simulator & deterministic 96,000-line log generator
└── types.rs       # Shared domain models and UI snapshot contract
```

## License

[MIT](LICENSE)
