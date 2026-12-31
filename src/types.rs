use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Identifiers for the dockable/draggable panels in the TUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PanelId {
    Runs,
    Jobs,
    Logs,
    Details,
}

impl PanelId {
    pub const ALL: [PanelId; 4] = [
        PanelId::Runs,
        PanelId::Jobs,
        PanelId::Logs,
        PanelId::Details,
    ];

    pub fn title(self) -> &'static str {
        match self {
            PanelId::Runs => "Workflow Runs",
            PanelId::Jobs => "Jobs & Steps",
            PanelId::Logs => "Log Viewer",
            PanelId::Details => "Run Details",
        }
    }

    pub fn short_key(self) -> char {
        match self {
            PanelId::Runs => '1',
            PanelId::Jobs => '2',
            PanelId::Logs => '3',
            PanelId::Details => '4',
        }
    }
}

/// Execution status of a workflow run, job, or step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Queued,
    InProgress,
    Completed,
    Waiting,
    Pending,
    Requested,
    #[serde(other)]
    Unknown,
}

impl RunStatus {
    pub fn is_active(self) -> bool {
        matches!(
            self,
            RunStatus::Queued
                | RunStatus::InProgress
                | RunStatus::Waiting
                | RunStatus::Pending
                | RunStatus::Requested
        )
    }
}

/// Final conclusion of a completed workflow run, job, or step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Conclusion {
    Success,
    Failure,
    Cancelled,
    Skipped,
    TimedOut,
    ActionRequired,
    Neutral,
    Stale,
    #[serde(other)]
    Unknown,
}

impl Conclusion {
    pub fn is_failure(self) -> bool {
        matches!(
            self,
            Conclusion::Failure | Conclusion::TimedOut | Conclusion::ActionRequired
        )
    }
}

/// A GitHub Actions workflow run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkflowRun {
    pub id: u64,
    pub workflow_id: u64,
    pub name: String,
    pub display_title: String,
    pub head_branch: String,
    pub head_sha: String,
    pub event: String,
    pub status: RunStatus,
    pub conclusion: Option<Conclusion>,
    pub run_number: u64,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub run_started_at: Option<DateTime<Utc>>,
    pub html_url: String,
    /// Estimated total duration in seconds, derived from recent completed runs of this workflow.
    pub estimated_duration_secs: Option<u64>,
}

impl WorkflowRun {
    pub fn is_failed(&self) -> bool {
        self.conclusion.is_some_and(Conclusion::is_failure)
    }

    pub fn is_active(&self) -> bool {
        self.status.is_active()
    }

    pub fn elapsed_secs(&self, now: DateTime<Utc>) -> u64 {
        let start = self.run_started_at.unwrap_or(self.created_at);
        let end = if self.status == RunStatus::Completed {
            self.updated_at
        } else {
            now
        };
        (end - start).num_seconds().max(0) as u64
    }

    pub fn remaining_secs(&self, now: DateTime<Utc>) -> Option<u64> {
        if !self.is_active() {
            return None;
        }
        let est = self.estimated_duration_secs?;
        let elapsed = self.elapsed_secs(now);
        Some(est.saturating_sub(elapsed))
    }
}

/// A single step inside a GitHub Actions job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobStep {
    pub number: u64,
    pub name: String,
    pub status: RunStatus,
    pub conclusion: Option<Conclusion>,
    pub started_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
}

impl JobStep {
    pub fn elapsed_secs(&self, now: DateTime<Utc>) -> Option<u64> {
        let start = self.started_at?;
        let end = self.completed_at.unwrap_or(now);
        Some((end - start).num_seconds().max(0) as u64)
    }
}

/// A GitHub Actions job belonging to a workflow run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    pub id: u64,
    pub run_id: u64,
    pub name: String,
    pub status: RunStatus,
    pub conclusion: Option<Conclusion>,
    pub started_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
    pub runner_name: Option<String>,
    pub html_url: String,
    pub steps: Vec<JobStep>,
    /// Estimated total duration in seconds, derived from historical job durations or step progress.
    pub estimated_duration_secs: Option<u64>,
}

impl Job {
    pub fn is_failed(&self) -> bool {
        self.conclusion.is_some_and(Conclusion::is_failure)
    }

    pub fn is_active(&self) -> bool {
        self.status.is_active()
    }

    pub fn elapsed_secs(&self, now: DateTime<Utc>) -> u64 {
        let Some(start) = self.started_at else {
            return 0;
        };
        let end = self.completed_at.unwrap_or(now);
        (end - start).num_seconds().max(0) as u64
    }

    /// Remaining seconds estimate if active and an estimate is available.
    pub fn remaining_secs(&self, now: DateTime<Utc>) -> Option<u64> {
        if !self.is_active() {
            return None;
        }
        let est = self.estimated_duration_secs?;
        let elapsed = self.elapsed_secs(now);
        Some(est.saturating_sub(elapsed))
    }

    /// Progress ratio in `0.0..=1.0`.
    pub fn progress_ratio(&self, now: DateTime<Utc>) -> f64 {
        if self.status == RunStatus::Completed {
            return 1.0;
        }
        if let Some(est) = self.estimated_duration_secs
            && est > 0
        {
            return (self.elapsed_secs(now) as f64 / est as f64).clamp(0.0, 0.99);
        }
        if !self.steps.is_empty() {
            let done = self
                .steps
                .iter()
                .filter(|s| s.status == RunStatus::Completed)
                .count();
            return (done as f64 / self.steps.len() as f64).clamp(0.0, 0.99);
        }
        0.0
    }
}

/// Format a duration in seconds compactly, e.g. `42s`, `3m 12s`, `1h 04m`.
pub fn format_duration(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m {:02}s", secs / 60, secs % 60)
    } else {
        let h = secs / 3600;
        let m = (secs % 3600) / 60;
        format!("{h}h {m:02}m")
    }
}

/// Computes the panel workspace area inside the terminal frame, reserving 1 row for the top
/// header bar and 1 row for the bottom status/keybindings bar. Safely handles tiny terminals.
pub fn workspace_area(terminal_area: ratatui::layout::Rect) -> ratatui::layout::Rect {
    if terminal_area.height <= 2 || terminal_area.width == 0 {
        return ratatui::layout::Rect::new(
            terminal_area.x,
            terminal_area.y,
            terminal_area.width,
            0,
        );
    }
    ratatui::layout::Rect::new(
        terminal_area.x,
        terminal_area.y + 1,
        terminal_area.width,
        terminal_area.height - 2,
    )
}

/// Color theme mode for the TUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum ThemeMode {
    /// Adapts to the host terminal background (`Color::Reset`).
    Auto,
    /// Explicit dark palette.
    #[default]
    Dark,
    /// Explicit light palette.
    Light,
}

/// Display mode for the Jobs & Steps panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum JobsViewMode {
    #[default]
    Tree,
    Waterfall,
}

/// A GitHub Actions `##[group]` / `##[endgroup]` section inside a log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogGroup {
    pub start_line: usize,
    pub end_line: usize,
    pub title: String,
    pub error_count: usize,
}

/// Structured failure summary extracted from a log error line and its immediate context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailureSummary {
    pub line: usize,
    pub code: Option<String>,
    pub headline: String,
    pub location: Option<String>,
    pub source_line: Option<String>,
    pub caret_line: Option<String>,
}

/// A single entry in the `Ctrl+K` quick switcher (jobs and steps only).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuickSwitchItem {
    pub job_index: usize,
    pub step_index: Option<usize>,
    pub label: String,
    pub detail: String,
    pub status: RunStatus,
    pub conclusion: Option<Conclusion>,
    pub is_failed: bool,
}

/// Result of hit-testing a mouse click inside the Runs or Jobs panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListHit {
    Run(usize),
    Job(usize),
    Step { job: usize, step: usize },
}

/// Immutable snapshot of application state passed to `ui::render`.
pub struct UiState<'a> {
    pub now: DateTime<Utc>,
    pub repo_label: &'a str,
    pub is_demo: bool,
    pub theme: ThemeMode,
    pub truecolor: bool,
    pub layout: &'a crate::layout::PanelLayout,
    pub zoomed: Option<PanelId>,
    pub focused: PanelId,
    pub drag: Option<crate::layout::DragState>,
    pub resize_active: bool,
    pub runs: &'a [WorkflowRun],
    pub selected_run: usize,
    pub jobs: &'a [Job],
    pub selected_job: usize,
    pub jobs_view: JobsViewMode,
    pub log: &'a crate::log_index::LogIndex,
    pub log_scroll: usize,
    pub log_hscroll: usize,
    pub log_loading: bool,
    pub errors_only: bool,
    pub visible_log_indices: Option<&'a [usize]>,
    pub folded_groups: &'a std::collections::HashSet<usize>,
    pub failure_banner_visible: bool,
    pub failure_card_expanded: bool,
    pub active_error_index: usize,
    pub error_drawer_open: bool,
    pub error_drawer_selected: usize,
    pub show_timestamps: bool,
    pub log_wrap: bool,
    pub follow_log: bool,
    pub spinner_frame: usize,
    pub search_query: &'a str,
    pub search_active: bool,
    pub search_matches: &'a [usize],
    pub current_search_match: Option<usize>,
    pub quick_switch_open: bool,
    pub quick_switch_query: &'a str,
    pub quick_switch_items: &'a [QuickSwitchItem],
    pub quick_switch_selected: usize,
    pub status_message: Option<&'a str>,
    pub error_banner: Option<&'a str>,
    pub rate_limit_remaining: Option<u32>,
    pub rate_limit_limit: Option<u32>,
    pub show_help: bool,
    pub last_frame_us: u64,
    pub idle_mode: bool,
}
