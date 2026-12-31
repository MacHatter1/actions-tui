use std::{
    borrow::Cow,
    collections::{BTreeMap, HashSet, VecDeque},
    fmt,
    future::pending,
    io::{self, IsTerminal, Stdout, Write},
    panic::{self, PanicHookInfo},
    path::PathBuf,
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use crossterm::{
    cursor::Show,
    event::{
        DisableMouseCapture, EnableMouseCapture, Event, EventStream, KeyCode, KeyEvent,
        KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    },
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use futures::StreamExt;
use ratatui::{
    Terminal,
    backend::{CrosstermBackend, TestBackend},
    layout::{Position, Rect},
    style::Style,
    text::Span,
};
use tokio::{
    sync::mpsc,
    task::JoinHandle,
    time::{self, Instant as TokioInstant, Interval, MissedTickBehavior},
};
use unicode_width::UnicodeWidthStr;

use crate::{
    demo::{DemoCluster, generate_96k_log},
    github::{GitHubClient, RateLimit},
    layout::{DividerHandle, DragState, PanelLayout, SplitAxis},
    log_index::LogIndex,
    types::{
        Conclusion, Job, JobsViewMode, ListHit, PanelId, QuickSwitchItem, ThemeMode, UiState,
        WorkflowRun, workspace_area,
    },
    ui,
};

const DEMO_REPO: &str = "harbor-labs/actions-tui";
const JOBS_CACHE_SIZE: usize = 16;
const LOG_CACHE_SIZE: usize = 8;
const LOG_CACHE_BYTES: usize = 64 * 1024 * 1024;
const BLOCKING_SEARCH_THRESHOLD: usize = 5_000;
const ERROR_CONTEXT: usize = 3;
const WATERFALL_MIN_WIDTH: u16 = 32;
const MAX_OSC52_BYTES: usize = 64 * 1024;
const TITLE_DOUBLE_CLICK: Duration = Duration::from_millis(400);
const REFRESHING: &str = "Refreshing GitHub Actions";
const BENCH_FRAMES: usize = 200;
const BENCH_AREA: Rect = Rect::new(0, 0, 120, 40);

type PanicHook = Arc<dyn Fn(&PanicHookInfo<'_>) + Send + Sync>;

struct TerminalGuard {
    active: Arc<AtomicBool>,
    previous_hook: PanicHook,
}

impl TerminalGuard {
    fn enter() -> Result<Self> {
        enable_raw_mode().context("enabling terminal raw mode")?;
        let active = Arc::new(AtomicBool::new(true));
        let previous_hook: PanicHook = panic::take_hook().into();
        let owner_thread = std::thread::current().id();
        let (restore_on_panic, report_panic) = (active.clone(), previous_hook.clone());
        panic::set_hook(Box::new(move |info| {
            if std::thread::current().id() == owner_thread {
                restore_terminal(&restore_on_panic);
            }
            report_panic(info);
        }));
        let guard = Self {
            active,
            previous_hook,
        };
        execute!(io::stdout(), EnterAlternateScreen, EnableMouseCapture)
            .context("opening the terminal workspace")?;
        Ok(guard)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal(&self.active);
        if !std::thread::panicking() {
            let previous = self.previous_hook.clone();
            panic::set_hook(Box::new(move |info| previous(info)));
        }
    }
}

fn restore_terminal(active: &AtomicBool) {
    if active.swap(false, Ordering::AcqRel) {
        let mut stdout = io::stdout();
        let _ = execute!(stdout, DisableMouseCapture);
        let _ = execute!(stdout, LeaveAlternateScreen);
        let _ = disable_raw_mode();
        let _ = execute!(stdout, Show);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RunSelection {
    id: u64,
    generation: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct JobSelection {
    id: u64,
    run: RunSelection,
    generation: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LogRequest {
    job: JobSelection,
    background: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fetch {
    Runs,
    Jobs(RunSelection),
    Log(LogRequest),
}

enum FetchResult {
    Runs(Result<Option<Vec<WorkflowRun>>>),
    Jobs(RunSelection, Result<Arc<[Job]>>),
    Log(LogRequest, Result<IndexedLog>),
}

struct AppEvent {
    result: FetchResult,
    rate_limit: RateLimit,
    retry_at: Option<TokioInstant>,
}

fn retry_deadline(rate_limit: RateLimit, backoff: Option<Duration>) -> Option<TokioInstant> {
    let rate_limit_reset = if rate_limit.remaining == Some(0) {
        rate_limit
            .reset_epoch
            .and_then(|epoch| DateTime::from_timestamp(epoch, 0))
            .and_then(|reset| (reset - Utc::now()).to_std().ok())
    } else {
        None
    };
    backoff
        .max(rate_limit_reset)
        .filter(|delay| !delay.is_zero())
        .and_then(|delay| TokioInstant::now().checked_add(delay))
}

#[derive(Clone)]
struct IndexedLog {
    index: Arc<LogIndex>,
    cache_bytes: usize,
}

impl IndexedLog {
    fn from_text(text: String) -> Self {
        let index = Arc::new(LogIndex::from_text(text));
        let cache_bytes = size_of::<LogIndex>() + index.estimated_bytes();
        Self { index, cache_bytes }
    }
}

fn cache_jobs(
    jobs_by_run: &mut BTreeMap<u64, Arc<[Job]>>,
    id: u64,
    jobs: Arc<[Job]>,
) -> Option<u64> {
    jobs_by_run.insert(id, jobs);
    (jobs_by_run.len() > JOBS_CACHE_SIZE).then(|| jobs_by_run.pop_first().unwrap().0)
}

async fn github_worker(
    mut client: GitHubClient,
    mut commands: mpsc::UnboundedReceiver<Fetch>,
    events: mpsc::UnboundedSender<AppEvent>,
) {
    // GitHubClient retains ETags even when the user switches to another run.
    let mut jobs_by_run = BTreeMap::new();
    while let Some(command) = commands.recv().await {
        let result = match command {
            Fetch::Runs => FetchResult::Runs(client.fetch_runs(50).await),
            Fetch::Jobs(run) => {
                let result = match client.fetch_jobs(run.id).await {
                    Ok(Some(jobs)) => {
                        let jobs: Arc<[Job]> = jobs.into();
                        if let Some(evicted) = cache_jobs(&mut jobs_by_run, run.id, jobs.clone()) {
                            client.invalidate_jobs_etag(evicted);
                        }
                        Ok(jobs)
                    }
                    Ok(None) => Ok(jobs_by_run.get(&run.id).cloned().unwrap_or_default()),
                    Err(error) => Err(error),
                };
                FetchResult::Jobs(run, result)
            }
            Fetch::Log(request) => {
                let result = match client.fetch_job_log(request.job.id).await {
                    Ok(text) => tokio::task::spawn_blocking(move || IndexedLog::from_text(text))
                        .await
                        .context("indexing job log"),
                    Err(error) => Err(error),
                };
                FetchResult::Log(request, result)
            }
        };
        let rate_limit = client.rate_limit();
        let retry_at = retry_deadline(rate_limit, client.backoff_remaining());
        if events
            .send(AppEvent {
                result,
                rate_limit,
                retry_at,
            })
            .is_err()
        {
            break;
        }
    }
}

struct GitHubRequests {
    commands: mpsc::UnboundedSender<Fetch>,
    in_flight: Option<Fetch>,
    runs: bool,
    jobs: Option<RunSelection>,
    log: Option<LogRequest>,
    backoff: Option<Backoff>,
}

struct Backoff {
    until: TokioInstant,
    message: String,
}

impl GitHubRequests {
    fn new(commands: mpsc::UnboundedSender<Fetch>) -> Self {
        Self {
            commands,
            in_flight: None,
            runs: true,
            jobs: None,
            log: None,
            backoff: None,
        }
    }

    fn has_work(&self) -> bool {
        self.in_flight.is_some() || self.runs || self.jobs.is_some() || self.log.is_some()
    }

    fn expire_backoff(&mut self, now: TokioInstant) -> bool {
        if self.backoff.as_ref().is_some_and(|b| b.until <= now) {
            self.backoff = None;
            true
        } else {
            false
        }
    }

    fn dispatch(&mut self) -> Result<()> {
        // One request in flight keeps fast selection changes from creating a request backlog.
        if self.in_flight.is_none() && self.backoff.is_none() {
            let next = if self.runs {
                self.runs = false;
                Some(Fetch::Runs)
            } else if let Some(run) = self.jobs.take() {
                Some(Fetch::Jobs(run))
            } else {
                self.log.take().map(Fetch::Log)
            };
            if let Some(command) = next {
                self.commands
                    .send(command)
                    .context("GitHub worker stopped")?;
                self.in_flight = Some(command);
            }
        }
        Ok(())
    }
}

struct SearchResult {
    generation: u64,
    matches: Vec<usize>,
    jump: bool,
}

enum Source {
    Demo(Box<DemoCluster>),
    GitHub(GitHubRequests),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ErrorScope {
    Runs,
    Jobs,
    Log,
}

struct ErrorDrawerSnapshot {
    focused: PanelId,
    log_scroll_source_line: Option<usize>,
    folded_groups: HashSet<usize>,
    follow_log: bool,
    failure_banner_visible: bool,
    failure_card_expanded: bool,
    active_error_index: usize,
}

struct StepJump {
    name: String,
    index: usize,
    failed: bool,
}

pub struct App {
    source: Source,
    repo_label: String,
    theme: ThemeMode,
    truecolor: bool,
    now: DateTime<Utc>,
    runs: Vec<WorkflowRun>,
    selected_run: usize,
    run_generation: u64,
    jobs: Arc<[Job]>,
    selected_job: usize,
    jobs_view: JobsViewMode,
    job_generation: u64,
    log: Arc<LogIndex>,
    log_cache: VecDeque<(u64, IndexedLog)>,
    log_scroll: usize,
    log_hscroll: usize,
    log_loading: bool,
    errors_only: bool,
    error_context_indices: Vec<usize>,
    folded_groups: HashSet<usize>,
    folded_visible_indices: Option<Vec<usize>>,
    log_wrap: bool,
    show_timestamps: bool,
    follow_log: bool,
    current_error: Option<usize>,
    failure_banner_visible: bool,
    failure_card_expanded: bool,
    active_error_index: usize,
    error_drawer_open: bool,
    error_drawer_selected: usize,
    error_drawer_saved: Option<ErrorDrawerSnapshot>,
    search_query: String,
    search_editing: bool,
    search_matches: Vec<usize>,
    current_search_match: Option<usize>,
    search_match_to_restore: Option<usize>,
    search_gen: u64,
    pending_search: Option<bool>,
    search_task: Option<JoinHandle<SearchResult>>,
    quick_switch_open: bool,
    quick_switch_query: String,
    quick_switch_items: Vec<QuickSwitchItem>,
    quick_switch_selected: usize,
    quick_switch_saved: Option<(PanelId, usize, usize)>,
    pending_step_jump: Option<StepJump>,
    layout: PanelLayout,
    layout_path: Option<PathBuf>,
    focused: PanelId,
    zoomed: Option<PanelId>,
    drag: Option<DragState>,
    active_divider: Option<DividerHandle>,
    last_title_click: Option<(PanelId, Instant)>,
    terminal_area: Rect,
    status_message: Option<String>,
    error_banner: Option<(ErrorScope, String)>,
    rate_limit: RateLimit,
    show_help: bool,
    spinner_frame: usize,
    last_frame_us: u64,
    idle_mode: bool,
    dirty: bool,
}

impl App {
    fn new(source: Source, repo_label: String, now: DateTime<Utc>) -> Self {
        Self {
            source,
            repo_label,
            theme: ThemeMode::Dark,
            truecolor: std::env::var("COLORTERM").is_ok_and(|value| {
                value.eq_ignore_ascii_case("truecolor") || value.eq_ignore_ascii_case("24bit")
            }),
            now,
            runs: Vec::new(),
            selected_run: 0,
            run_generation: 0,
            jobs: Arc::default(),
            selected_job: 0,
            jobs_view: JobsViewMode::Tree,
            job_generation: 0,
            log: Arc::default(),
            log_cache: VecDeque::new(),
            log_scroll: 0,
            log_hscroll: 0,
            log_loading: false,
            errors_only: false,
            error_context_indices: Vec::new(),
            folded_groups: HashSet::new(),
            folded_visible_indices: None,
            log_wrap: false,
            show_timestamps: false,
            follow_log: false,
            current_error: None,
            failure_banner_visible: false,
            failure_card_expanded: false,
            active_error_index: 0,
            error_drawer_open: false,
            error_drawer_selected: 0,
            error_drawer_saved: None,
            search_query: String::new(),
            search_editing: false,
            search_matches: Vec::new(),
            current_search_match: None,
            search_match_to_restore: None,
            search_gen: 0,
            pending_search: None,
            search_task: None,
            quick_switch_open: false,
            quick_switch_query: String::new(),
            quick_switch_items: Vec::new(),
            quick_switch_selected: 0,
            quick_switch_saved: None,
            pending_step_jump: None,
            layout: PanelLayout::default_layout(),
            layout_path: None,
            focused: PanelId::Runs,
            zoomed: None,
            drag: None,
            active_divider: None,
            last_title_click: None,
            terminal_area: Rect::default(),
            status_message: None,
            error_banner: None,
            rate_limit: RateLimit::default(),
            show_help: false,
            spinner_frame: 0,
            last_frame_us: 0,
            idle_mode: false,
            dirty: true,
        }
    }

    pub fn demo(now: DateTime<Utc>) -> Self {
        let demo = Box::new(DemoCluster::new(now));
        let runs = demo.runs().to_vec();
        let mut app = Self::new(Source::Demo(demo), DEMO_REPO.into(), now);
        app.apply_runs(runs);
        app.update_idle_mode();
        app
    }

    fn ui_state(&self) -> UiState<'_> {
        UiState {
            now: self.now,
            repo_label: &self.repo_label,
            is_demo: matches!(self.source, Source::Demo(_)),
            theme: self.theme,
            truecolor: self.truecolor,
            layout: &self.layout,
            zoomed: self.zoomed,
            focused: self.focused,
            drag: self.drag,
            resize_active: self.active_divider.is_some(),
            runs: &self.runs,
            selected_run: self.selected_run,
            jobs: &self.jobs,
            selected_job: self.selected_job,
            jobs_view: self.jobs_view,
            log: &self.log,
            log_scroll: self.log_scroll,
            log_hscroll: self.log_hscroll,
            log_loading: self.log_loading,
            errors_only: self.errors_only,
            visible_log_indices: self.visible_log_indices(),
            folded_groups: &self.folded_groups,
            failure_banner_visible: self.failure_banner_visible,
            failure_card_expanded: self.failure_card_expanded,
            active_error_index: self.active_error_index,
            error_drawer_open: self.error_drawer_open,
            error_drawer_selected: self.error_drawer_selected,
            log_wrap: self.log_wrap,
            show_timestamps: self.show_timestamps,
            follow_log: self.follow_log,
            spinner_frame: self.spinner_frame,
            search_query: &self.search_query,
            search_active: self.search_editing,
            search_matches: &self.search_matches,
            current_search_match: self.current_search_match,
            quick_switch_open: self.quick_switch_open,
            quick_switch_query: &self.quick_switch_query,
            quick_switch_items: &self.quick_switch_items,
            quick_switch_selected: self.quick_switch_selected,
            status_message: self.status_message.as_deref(),
            error_banner: match &self.source {
                Source::GitHub(requests) => requests.backoff.as_ref().map(|b| b.message.as_str()),
                Source::Demo(_) => None,
            }
            .or_else(|| {
                self.error_banner
                    .as_ref()
                    .map(|(_, message)| message.as_str())
            }),
            rate_limit_remaining: self.rate_limit.remaining,
            rate_limit_limit: self.rate_limit.limit,
            show_help: self.show_help,
            last_frame_us: self.last_frame_us,
            idle_mode: self.idle_mode,
        }
    }

    fn active_runs_or_jobs(&self) -> bool {
        self.runs.iter().any(WorkflowRun::is_active) || self.jobs.iter().any(Job::is_active)
    }

    fn has_live_activity(&self) -> bool {
        self.log_loading || self.active_runs_or_jobs()
    }

    pub fn has_active_work(&self) -> bool {
        self.active_runs_or_jobs()
            || matches!(&self.source, Source::GitHub(requests) if requests.has_work())
    }

    fn update_idle_mode(&mut self) {
        let idle = !self.has_active_work();
        self.dirty |= self.idle_mode != idle;
        self.idle_mode = idle;
    }

    fn tick(&mut self, now: DateTime<Utc>) {
        if self.has_live_activity() {
            self.spinner_frame = self.spinner_frame.wrapping_add(1);
            self.dirty = true;
        }
        self.now = now;
        if let Source::Demo(demo) = &mut self.source
            && demo.tick(now)
        {
            let runs = demo.runs().to_vec();
            self.apply_runs(runs);
            self.request_jobs();
        }
        self.update_idle_mode();
    }

    fn run_selection(&self) -> Option<RunSelection> {
        Some(RunSelection {
            id: self.runs.get(self.selected_run)?.id,
            generation: self.run_generation,
        })
    }

    fn job_selection(&self) -> Option<JobSelection> {
        Some(JobSelection {
            id: self.jobs.get(self.selected_job)?.id,
            run: self.run_selection()?,
            generation: self.job_generation,
        })
    }

    fn apply_runs(&mut self, runs: Vec<WorkflowRun>) {
        if self.runs == runs {
            return;
        }
        let previous = self.run_selection();
        self.selected_run = previous
            .and_then(|run| runs.iter().position(|item| item.id == run.id))
            .unwrap_or_default();
        self.runs = runs;
        if previous != self.run_selection() {
            self.change_run();
        }
        self.dirty = true;
    }

    fn select_run(&mut self, index: usize) {
        if index < self.runs.len() && index != self.selected_run {
            self.selected_run = index;
            self.change_run();
        }
    }

    fn change_run(&mut self) {
        self.run_generation += 1;
        self.jobs = Arc::default();
        self.selected_job = 0;
        self.change_job();
        self.rebuild_quick_switch();
        self.set_error(ErrorScope::Jobs, None);
        self.request_jobs();
    }

    fn request_jobs(&mut self) {
        let selection = self.run_selection();
        match &mut self.source {
            Source::Demo(demo) => {
                if let Some(run) = selection {
                    let jobs = demo.jobs_for_run(run.id);
                    self.apply_jobs(jobs.into());
                }
            }
            Source::GitHub(requests) => {
                requests.jobs =
                    selection.filter(|run| requests.in_flight != Some(Fetch::Jobs(*run)));
            }
        }
    }

    fn apply_jobs(&mut self, jobs: Arc<[Job]>) {
        if self.jobs == jobs {
            return;
        }
        let previous = self.job_selection();
        let old_index = self.selected_job;
        self.selected_job = previous
            .and_then(|job| jobs.iter().position(|item| item.id == job.id))
            .unwrap_or_default();
        let old_jobs = std::mem::replace(&mut self.jobs, jobs);
        if previous != self.job_selection() {
            self.change_job();
        } else if let (Some(old_job), Some(job)) =
            (old_jobs.get(old_index), self.jobs.get(self.selected_job))
            && old_job != job
        {
            let finished = old_job.is_active() && !job.is_active();
            match &self.source {
                Source::Demo(demo) => {
                    let jump = finished && job.is_failed();
                    let log = IndexedLog::from_text(demo.log_for_job(job.id));
                    if finished {
                        self.cache_log(job.id, log.clone());
                    }
                    self.set_log(log.index, jump);
                }
                Source::GitHub(_) if finished => self.reload_log(),
                Source::GitHub(_) => {}
            }
        }
        if let Some((_, saved_job, _)) = &mut self.quick_switch_saved {
            *saved_job = self.selected_job;
        }
        self.rebuild_quick_switch();
        self.dirty = true;
    }

    fn select_job(&mut self, index: usize) {
        if index < self.jobs.len() && index != self.selected_job {
            self.selected_job = index;
            self.change_job();
        }
    }

    fn change_job(&mut self) {
        self.job_generation += 1;
        if let Source::GitHub(requests) = &mut self.source {
            requests.log = None;
        }
        self.set_error(ErrorScope::Log, None);
        self.set_status(None);
        self.log = Arc::default();
        self.error_context_indices.clear();
        self.folded_groups.clear();
        self.folded_visible_indices = None;
        self.log_scroll = 0;
        self.log_hscroll = 0;
        self.current_error = None;
        self.hide_failure_banner();
        self.active_error_index = 0;
        self.close_error_drawer(false);
        self.error_drawer_selected = 0;
        if let Some((_, saved_job, saved_scroll)) = &mut self.quick_switch_saved {
            *saved_job = self.selected_job;
            *saved_scroll = 0;
        }
        self.pending_step_jump = None;
        self.reset_search_results();
        self.log_loading = false;
        self.request_log();
        self.dirty = true;
    }

    fn request_log(&mut self) {
        let Some(selection) = self.job_selection() else {
            return;
        };
        let active = self.jobs[self.selected_job].is_active();
        if let Some(index) = self
            .log_cache
            .iter()
            .position(|(id, _)| *id == selection.id)
            && let Some(entry) = self.log_cache.remove(index)
        {
            let log = entry.1.index.clone();
            self.log_cache.push_back(entry);
            self.set_log(log, true);
            return;
        }
        match &mut self.source {
            Source::Demo(demo) => {
                let log = IndexedLog::from_text(demo.log_for_job(selection.id));
                if !active {
                    self.cache_log(selection.id, log.clone());
                }
                self.set_log(log.index, true);
            }
            Source::GitHub(requests) => {
                let request = LogRequest {
                    job: selection,
                    background: false,
                };
                if requests.in_flight != Some(Fetch::Log(request)) {
                    requests.log = Some(request);
                }
                self.dirty |= !self.log_loading;
                self.log_loading = true;
            }
        }
    }

    fn poll_github(&mut self) {
        let active_job = self
            .jobs
            .get(self.selected_job)
            .filter(|job| job.is_active())
            .and_then(|_| self.job_selection());
        if let Source::GitHub(requests) = &mut self.source {
            if requests.in_flight != Some(Fetch::Runs) {
                requests.runs = true;
            }
            if requests.log.is_none()
                && !matches!(requests.in_flight, Some(Fetch::Log(_)))
                && let Some(job) = active_job
            {
                requests.log = Some(LogRequest {
                    job,
                    background: true,
                });
            }
        }
    }

    fn reload_log(&mut self) {
        if let Some(selection) = self.job_selection() {
            self.log_cache.retain(|(id, _)| *id != selection.id);
            self.job_generation += 1;
            self.request_log();
        }
    }

    fn cache_log(&mut self, id: u64, log: IndexedLog) {
        self.log_cache.retain(|(job_id, _)| *job_id != id);
        if log.cache_bytes <= LOG_CACHE_BYTES {
            let mut bytes = log.cache_bytes;
            bytes += self
                .log_cache
                .iter()
                .map(|(_, entry)| entry.cache_bytes)
                .sum::<usize>();
            while self.log_cache.len() >= LOG_CACHE_SIZE || bytes > LOG_CACHE_BYTES {
                let Some((_, entry)) = self.log_cache.pop_front() else {
                    break;
                };
                bytes -= entry.cache_bytes;
            }
            self.log_cache.push_back((id, log));
        }
    }

    fn set_log(&mut self, log: Arc<LogIndex>, jump_on_load: bool) {
        let previous_line = self.log_line_at_offset();
        let active_error = self.log.error_lines().get(self.active_error_index).copied();
        let selected_match_line = if jump_on_load {
            None
        } else {
            self.current_search_match
                .and_then(|index| self.search_matches.get(index).copied())
                .or(self.search_match_to_restore)
        };
        self.log = log;
        if self.errors_only {
            self.error_context_indices = self.log.error_context_lines(ERROR_CONTEXT);
        }
        self.folded_groups
            .retain(|&start| self.log.group_at_start(start).is_some());
        self.rebuild_folded_indices();
        self.log_loading = false;
        self.index_search(false, selected_match_line);
        let error_count = self.log.error_lines().len();
        self.active_error_index = active_error
            .and_then(|line| self.log.error_lines().binary_search(&line).ok())
            .unwrap_or_else(|| self.active_error_index.min(error_count.saturating_sub(1)));
        self.current_error = self
            .current_error
            .filter(|&line| self.log.is_error_line(line));
        if error_count == 0 {
            self.hide_failure_banner();
            self.close_error_drawer(false);
        } else if self.error_drawer_open {
            self.error_drawer_selected = self.error_drawer_selected.min(error_count - 1);
        }
        if jump_on_load {
            self.log_scroll = 0;
            self.current_error = None;
            self.hide_failure_banner();
            self.active_error_index = 0;
            if !self.follow_log
                && self.jobs.get(self.selected_job).is_some_and(Job::is_failed)
                && error_count != 0
            {
                self.jump_to_first_error();
            }
        } else if let Some(line) = previous_line {
            self.log_scroll = self.log_offset_for_line(line);
        }
        self.clamp_log_scroll();
        if let Some(step) = self.pending_step_jump.take() {
            self.close_error_drawer(false);
            self.jump_to_step_line(&step);
        } else if self.error_drawer_open {
            self.preview_drawer_error();
        }
        self.dirty = true;
    }

    fn handle_app_event(&mut self, event: AppEvent) {
        let cooling_down = event.retry_at.is_some();
        if let Source::GitHub(requests) = &mut self.source {
            requests.in_flight = None;
            if let Some(until) = event.retry_at {
                let remaining = until.saturating_duration_since(TokioInstant::now());
                let seconds = remaining.as_secs() + u64::from(remaining.subsec_nanos() > 0);
                let reason = if event.rate_limit.remaining == Some(0) {
                    "GitHub rate limit exhausted"
                } else {
                    "GitHub API cooldown"
                };
                requests.backoff = Some(Backoff {
                    until,
                    message: format!("{reason}. Requests paused for up to {seconds} s."),
                });
                self.dirty = true;
            }
        }
        self.dirty |= self.rate_limit.remaining != event.rate_limit.remaining
            || self.rate_limit.limit != event.rate_limit.limit;
        self.rate_limit = event.rate_limit;

        match event.result {
            FetchResult::Runs(result) => {
                if self.status_message.as_deref() == Some(REFRESHING) {
                    self.set_status(None);
                }
                match result {
                    Ok(runs) => {
                        self.set_error(ErrorScope::Runs, None);
                        if let Some(runs) = runs {
                            self.apply_runs(runs);
                        }
                    }
                    Err(error) => {
                        if cooling_down && let Source::GitHub(requests) = &mut self.source {
                            requests.runs = true;
                        }
                        self.set_error(
                            ErrorScope::Runs,
                            Some(format!("Could not load runs: {error:#}")),
                        );
                    }
                }
                self.request_jobs();
            }
            FetchResult::Jobs(run, result) if self.run_selection() == Some(run) => match result {
                Ok(jobs) => {
                    self.set_error(ErrorScope::Jobs, None);
                    self.apply_jobs(jobs);
                }
                Err(error) => {
                    if cooling_down && let Source::GitHub(requests) = &mut self.source {
                        requests.jobs = Some(run);
                    }
                    self.set_error(
                        ErrorScope::Jobs,
                        Some(format!("Could not load jobs: {error:#}")),
                    );
                }
            },
            FetchResult::Log(request, result) if self.job_selection() == Some(request.job) => {
                self.log_loading = false;
                self.dirty = true;
                match result {
                    Ok(log) => {
                        self.set_error(ErrorScope::Log, None);
                        if !self.jobs[self.selected_job].is_active() {
                            self.cache_log(request.job.id, log.clone());
                        }
                        self.set_log(log.index, !request.background);
                    }
                    Err(error) => {
                        if cooling_down && let Source::GitHub(requests) = &mut self.source {
                            requests.log = Some(request);
                            self.log_loading = !request.background;
                        } else {
                            self.pending_step_jump = None;
                        }
                        self.set_error(
                            ErrorScope::Log,
                            Some(format!("Could not load log: {error:#}")),
                        );
                    }
                }
            }
            FetchResult::Jobs(..) | FetchResult::Log(..) => {}
        }
        self.update_idle_mode();
    }

    fn refresh(&mut self) {
        match &mut self.source {
            Source::Demo(_) => {
                self.tick(Utc::now());
                self.reload_log();
                self.set_status(Some("Demo refreshed".into()));
            }
            Source::GitHub(requests) => {
                requests.runs = requests.in_flight != Some(Fetch::Runs);
                self.reload_log();
                self.set_status(Some(REFRESHING.into()));
            }
        }
    }

    fn set_error(&mut self, scope: ErrorScope, message: Option<String>) {
        let error = message.map(|message| (scope, message));
        if (error.is_some()
            || self
                .error_banner
                .as_ref()
                .is_some_and(|(kind, _)| *kind == scope))
            && self.error_banner != error
        {
            self.error_banner = error;
            self.dirty = true;
        }
    }

    fn set_status(&mut self, message: Option<String>) {
        if self.status_message != message {
            self.status_message = message;
            self.dirty = true;
        }
    }

    fn set_terminal_area(&mut self, area: Rect) {
        if self.terminal_area != area {
            self.cancel_pointer_action();
            self.terminal_area = area;
            self.clamp_log_scroll();
            self.dirty = true;
        }
    }

    fn resize(&mut self, width: u16, height: u16) {
        self.cancel_pointer_action();
        self.set_terminal_area(Rect::new(0, 0, width, height));
    }

    fn panel_rect(&self, panel: PanelId) -> Rect {
        self.layout
            .compute_rects_with_zoom(workspace_area(self.terminal_area), self.zoomed)
            .into_iter()
            .find_map(|(id, rect)| (id == panel).then_some(rect))
            .unwrap_or_default()
    }

    fn log_viewport_height(&self) -> usize {
        self.log_viewport_height_at(self.log_scroll)
    }

    fn log_viewport_height_at(&self, offset: usize) -> usize {
        let state = UiState {
            log_scroll: offset,
            ..self.ui_state()
        };
        ui::log_stream_height(self.panel_rect(PanelId::Logs), &state)
    }

    fn visible_log_indices(&self) -> Option<&[usize]> {
        if self.errors_only {
            Some(&self.error_context_indices)
        } else {
            self.folded_visible_indices.as_deref()
        }
    }

    fn log_line_at_offset(&self) -> Option<usize> {
        self.log_line_at(self.log_scroll)
    }

    fn log_line_at(&self, offset: usize) -> Option<usize> {
        match self.visible_log_indices() {
            Some(indices) => indices.get(offset).copied(),
            None => (offset < self.log.line_count()).then_some(offset),
        }
    }

    fn log_offset_for_line(&self, line: usize) -> usize {
        self.visible_log_indices()
            .map_or(line, |indices| indices.partition_point(|&item| item < line))
    }

    fn toggle_errors_only(&mut self) {
        let line = self.log_line_at_offset().unwrap_or(0);
        self.set_errors_only(!self.errors_only);
        let anchor = self.folded_group_start(line).unwrap_or(line);
        self.log_scroll = self.log_offset_for_line(anchor);
        self.clamp_log_scroll();
        self.hide_failure_banner_if_offscreen();
        self.dirty = true;
    }

    fn set_errors_only(&mut self, enabled: bool) {
        self.errors_only = enabled;
        if enabled {
            self.error_context_indices = self.log.error_context_lines(ERROR_CONTEXT);
        } else {
            self.error_context_indices.clear();
        }
        self.rebuild_folded_indices();
    }

    fn rebuild_folded_indices(&mut self) {
        self.folded_visible_indices = (!self.errors_only && !self.folded_groups.is_empty())
            .then(|| self.log.visible_lines_with_folds(&self.folded_groups));
    }

    fn folded_group_start(&self, line: usize) -> Option<usize> {
        self.log
            .group_containing(line)
            .map(|group| group.start_line)
            .filter(|start| self.folded_groups.contains(start))
    }

    fn unfold_for_log_jump(&mut self, line: usize) {
        let anchor = self.log_line_at_offset();
        let folded_count = self.folded_groups.len();
        self.folded_groups.retain(|&start| {
            start > line
                || self
                    .log
                    .group_at_start(start)
                    .is_none_or(|group| line > group.end_line)
        });
        if self.folded_groups.len() == folded_count {
            return;
        }
        self.rebuild_folded_indices();
        if let Some(line) = anchor {
            self.log_scroll = self.log_offset_for_line(line);
        }
        self.dirty = true;
    }

    fn navigate_group(&mut self, forward: bool) {
        let current = self.log_line_at_offset().unwrap_or(0);
        let target = if forward {
            self.log.next_group_after(current)
        } else {
            self.log.prev_group_before(current)
        };
        if let Some(start) = target {
            if self.errors_only {
                self.set_errors_only(false);
            }
            self.set_follow_log(false);
            self.set_log_scroll(self.log_offset_for_line(start));
            self.hide_failure_banner_if_offscreen();
        }
    }

    fn toggle_group_fold(&mut self) {
        let Some(start) = self
            .log_line_at_offset()
            .and_then(|line| self.log.group_containing(line))
            .map(|group| group.start_line)
        else {
            return;
        };
        if !self.folded_groups.remove(&start) {
            self.folded_groups.insert(start);
        }
        if self.errors_only {
            self.set_errors_only(false);
        } else {
            self.rebuild_folded_indices();
        }
        self.set_follow_log(false);
        self.set_log_scroll(self.log_offset_for_line(start));
        self.hide_failure_banner_if_offscreen();
        self.dirty = true;
    }

    fn last_log_page(&self) -> usize {
        ui::last_log_page(self.panel_rect(PanelId::Logs), &self.ui_state())
    }

    fn clamp_log_scroll(&mut self) {
        let last_page = self.last_log_page();
        self.log_scroll = if self.follow_log {
            last_page
        } else {
            self.log_scroll.min(last_page)
        };
    }

    fn scroll_log_to(&mut self, offset: usize) {
        let last_page = self.last_log_page();
        // An anchored view can start below the last full page after pinned rows disappear.
        let offset = if offset == usize::MAX {
            last_page
        } else {
            offset.min(last_page.max(self.log_scroll))
        };
        if self.set_log_scroll(offset) {
            self.hide_failure_banner_if_offscreen();
        }
    }

    fn set_log_scroll(&mut self, offset: usize) -> bool {
        if self.log_scroll == offset {
            return false;
        }
        self.log_scroll = offset;
        self.current_error = None;
        self.current_search_match = None;
        self.search_match_to_restore = None;
        self.dirty = true;
        true
    }

    fn scroll_log(&mut self, delta: isize) {
        if delta < 0 {
            self.set_follow_log(false);
        }
        self.scroll_log_to(self.log_scroll.saturating_add_signed(delta));
    }

    fn set_follow_log(&mut self, follow: bool) {
        self.dirty |= self.follow_log != follow;
        self.follow_log = follow;
        if follow {
            self.scroll_log_to(usize::MAX);
            self.clamp_log_scroll();
        }
    }

    fn scroll_log_horizontally(&mut self, delta: isize) {
        if self.log_wrap {
            return;
        }
        let offset = self.log_hscroll.saturating_add_signed(delta);
        self.dirty |= self.log_hscroll != offset;
        self.log_hscroll = offset;
    }

    fn jump_to_first_error(&mut self) {
        if let Some(line) = self.log.first_error() {
            self.jump_to_error(line);
            let count = self.log.error_lines().len();
            let unit = if count == 1 { "error" } else { "errors" };
            self.set_status(Some(format!(
                "Jumped to first error at line {} ({count} {unit})",
                count_with_commas(line + 1)
            )));
        } else {
            self.set_status(Some("No errors in this log".into()));
        }
    }

    fn toggle_failure_card(&mut self) {
        if self.jobs.get(self.selected_job).is_some_and(Job::is_failed)
            && !self.log.error_lines().is_empty()
        {
            self.failure_card_expanded = !self.failure_card_expanded;
            self.failure_banner_visible = true;
            self.dirty = true;
        }
    }

    fn hide_failure_banner(&mut self) {
        self.dirty |= self.failure_banner_visible || self.failure_card_expanded;
        self.failure_banner_visible = false;
        self.failure_card_expanded = false;
    }

    fn hide_failure_banner_if_offscreen(&mut self) {
        if self.failure_banner_visible
            && !self
                .log
                .error_lines()
                .get(self.active_error_index)
                .is_some_and(|&line| self.log_line_is_visible(line))
        {
            self.hide_failure_banner();
        }
    }

    fn log_line_rows(&self, line: usize, width: usize, budget: usize) -> usize {
        if self.log_wrap && width > 0 && (self.errors_only || !self.folded_groups.contains(&line)) {
            self.log
                .clean_line_with_timestamp(line, self.show_timestamps)
                .map_or(1, |text| wrapped_context_rows(&text, width, budget))
        } else {
            1
        }
    }

    fn log_gap_rows(&self, before: usize, after: usize) -> usize {
        usize::from(self.errors_only && after > before + 1)
    }

    fn log_line_is_visible(&self, line: usize) -> bool {
        let position = self.log_offset_for_line(line);
        let Some(distance) = position.checked_sub(self.log_scroll) else {
            return false;
        };
        let mut remaining = self.log_viewport_height();
        if distance >= remaining || self.log_line_at(position) != Some(line) {
            return false;
        }
        let width = ui::log_stream_text_width(self.panel_rect(PanelId::Logs), &self.ui_state());
        for offset in self.log_scroll..position {
            let index = self.log_line_at(offset).unwrap();
            let next = self.log_line_at(offset + 1).unwrap();
            let rows = self.log_line_rows(index, width, remaining) + self.log_gap_rows(index, next);
            if rows >= remaining {
                return false;
            }
            remaining -= rows;
        }
        true
    }

    fn error_context_start(&self, line: usize) -> usize {
        let rect = self.panel_rect(PanelId::Logs);
        let state = self.ui_state();
        let height = ui::log_stream_height(
            rect,
            &UiState {
                log_scroll: usize::MAX,
                ..state
            },
        );
        let width = ui::log_stream_text_width(rect, &self.ui_state());
        let mut start = self.log_offset_for_line(line);
        let mut next = line;
        let mut used = 1;
        for position in (start.saturating_sub(ERROR_CONTEXT)..start).rev() {
            if used >= height {
                break;
            }
            let index = self.log_line_at(position).unwrap();
            used +=
                self.log_line_rows(index, width, height - used) + self.log_gap_rows(index, next);
            if used <= self.log_viewport_height_at(position) {
                start = position;
            }
            next = index;
        }
        start.min(self.last_log_page())
    }

    fn jump_to_error(&mut self, line: usize) {
        let Ok(index) = self.log.error_lines().binary_search(&line) else {
            return;
        };
        self.select_error(index, false);
    }

    fn select_error(&mut self, index: usize, preserve_view: bool) {
        let line = self.log.error_lines()[index];
        self.set_follow_log(false);
        self.unfold_for_log_jump(line);
        self.active_error_index = index;
        self.failure_banner_visible = true;
        if !preserve_view || !self.log_line_is_visible(line) {
            self.set_log_scroll(self.error_context_start(line));
        }
        self.current_error = Some(line);
        self.dirty = true;
    }

    fn open_error_drawer(&mut self) {
        if self.log.error_lines().is_empty() {
            self.set_status(Some("No errors in this log".into()));
            return;
        }
        self.cancel_pointer_action();
        let scroll = self.log_scroll;
        self.error_drawer_saved = Some(ErrorDrawerSnapshot {
            focused: self.focused,
            log_scroll_source_line: self.log_line_at_offset(),
            folded_groups: self.folded_groups.clone(),
            follow_log: self.follow_log,
            failure_banner_visible: self.failure_banner_visible,
            failure_card_expanded: self.failure_card_expanded,
            active_error_index: self.active_error_index,
        });
        self.set_follow_log(false);
        self.error_drawer_selected = self.active_error_index;
        self.error_drawer_open = true;
        self.focus(PanelId::Logs);
        self.log_scroll = scroll;
        self.preview_drawer_error();
    }

    fn preview_drawer_error(&mut self) {
        let line = self.log.error_lines()[self.error_drawer_selected];
        self.unfold_for_log_jump(line);
        if !self.log_line_is_visible(line) {
            self.log_scroll = self.error_context_start(line);
        }
        self.dirty = true;
    }

    fn close_error_drawer(&mut self, restore: bool) {
        if self.error_drawer_open {
            self.error_drawer_open = false;
            if let Some(saved) = self.error_drawer_saved.take()
                && restore
            {
                self.folded_groups = saved.folded_groups;
                self.folded_groups
                    .retain(|&start| self.log.group_at_start(start).is_some());
                self.rebuild_folded_indices();
                self.failure_banner_visible = saved.failure_banner_visible;
                self.failure_card_expanded = saved.failure_card_expanded;
                self.active_error_index = saved
                    .active_error_index
                    .min(self.log.error_lines().len().saturating_sub(1));
                self.focus(saved.focused);
                self.follow_log = saved.follow_log;
                self.log_scroll = saved
                    .log_scroll_source_line
                    .map(|line| (line, self.log_offset_for_line(line)))
                    .filter(|&(line, offset)| self.log_line_at(offset) == Some(line))
                    .map_or_else(|| self.last_log_page(), |(_, offset)| offset);
            }
            self.dirty = true;
        }
    }

    fn handle_drawer_key(&mut self, key: KeyCode) {
        let delta = match key {
            KeyCode::Char('j') | KeyCode::Down => 1,
            KeyCode::Char('k') | KeyCode::Up => -1,
            KeyCode::Enter => {
                self.close_error_drawer(false);
                self.select_error(self.error_drawer_selected, true);
                return;
            }
            KeyCode::Esc => {
                self.close_error_drawer(true);
                return;
            }
            KeyCode::Char('D') => {
                self.close_error_drawer(false);
                self.hide_failure_banner_if_offscreen();
                return;
            }
            KeyCode::Char('x') => {
                self.toggle_failure_card();
                return;
            }
            KeyCode::Char('y') => {
                self.copy_to_clipboard();
                return;
            }
            _ => return,
        };
        self.error_drawer_selected = self
            .error_drawer_selected
            .saturating_add_signed(delta)
            .min(self.log.error_lines().len() - 1);
        self.preview_drawer_error();
    }

    fn navigate_log_match(&mut self, forward: bool) {
        let current_line = self.log_line_at_offset().unwrap_or(self.log.line_count());
        if !self.search_query.is_empty() {
            let len = self.search_matches.len();
            if len > 0 {
                let index = match (self.current_search_match, forward) {
                    (Some(index), true) => (index + 1) % len,
                    (Some(index), false) => index.checked_sub(1).unwrap_or(len - 1),
                    (None, true) => {
                        self.search_matches
                            .partition_point(|&line| line < current_line)
                            % len
                    }
                    (None, false) => self
                        .search_matches
                        .partition_point(|&line| line < current_line)
                        .checked_sub(1)
                        .unwrap_or(len - 1),
                };
                self.select_search_match(index);
            }
        } else {
            let banner_error = self
                .failure_banner_visible
                .then(|| self.log.error_lines().get(self.active_error_index).copied())
                .flatten();
            let current = self.current_error.or(banner_error).unwrap_or(current_line);
            let line = if forward {
                self.log.next_error_after(current)
            } else {
                self.log.prev_error_before(current)
            };
            if let Some(line) = line {
                if self.zoomed.is_some() {
                    self.focus(PanelId::Logs);
                }
                self.jump_to_error(line);
                self.set_status(Some(format!(
                    "Error at line {}",
                    count_with_commas(line + 1)
                )));
            }
        }
    }

    fn reset_search_results(&mut self) {
        self.search_gen += 1;
        self.pending_search = None;
        self.search_matches.clear();
        self.current_search_match = None;
        self.search_match_to_restore = None;
    }

    fn index_search(&mut self, jump: bool, selected_match_line: Option<usize>) {
        self.reset_search_results();
        if self.search_editing || self.search_query.is_empty() {
            return;
        }
        self.search_match_to_restore = selected_match_line;
        const BLOCKING_SEARCH_BYTES: usize = 256 * 1024;
        if (self.log.line_count() > BLOCKING_SEARCH_THRESHOLD
            || self.log.raw_bytes_len() > BLOCKING_SEARCH_BYTES)
            && tokio::runtime::Handle::try_current().is_ok()
        {
            self.pending_search = Some(jump);
            self.start_pending_search();
        } else {
            self.apply_search_result(SearchResult {
                generation: self.search_gen,
                matches: self.log.search(&self.search_query),
                jump,
            });
        }
    }

    fn start_pending_search(&mut self) {
        // A running blocking task cannot be cancelled. Keep only the latest request queued.
        if self.search_task.is_none()
            && let Some(jump) = self.pending_search.take()
        {
            let log = self.log.clone();
            let query = self.search_query.clone();
            let generation = self.search_gen;
            self.search_task = Some(tokio::task::spawn_blocking(move || SearchResult {
                generation,
                matches: log.search(&query),
                jump,
            }));
        }
    }

    fn apply_search_result(&mut self, result: SearchResult) {
        if result.generation == self.search_gen {
            self.search_matches = result.matches;
            if let Some(line) = self.search_match_to_restore.take() {
                let index = self.search_matches.partition_point(|&item| item < line);
                self.current_search_match = (index < self.search_matches.len()).then_some(index);
            }
            if result.jump && !self.error_drawer_open && !self.quick_switch_open {
                self.navigate_log_match(true);
            }
            self.dirty = true;
        }
    }

    fn select_search_match(&mut self, index: usize) {
        self.jump_to_log_line(self.search_matches[index]);
        self.dirty |= self.current_search_match != Some(index);
        self.current_search_match = Some(index);
    }

    fn jump_to_log_line(&mut self, line: usize) {
        self.set_follow_log(false);
        self.unfold_for_log_jump(line);
        if self.errors_only && self.error_context_indices.binary_search(&line).is_err() {
            self.toggle_errors_only();
        }
        self.scroll_log_to(self.log_offset_for_line(line));
        self.hide_failure_banner_if_offscreen();
    }

    fn clear_search(&mut self) {
        self.dirty |= self.search_editing || !self.search_query.is_empty();
        self.search_editing = false;
        self.search_query.clear();
        self.reset_search_results();
    }

    fn handle_search_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => self.clear_search(),
            KeyCode::Enter => {
                self.search_editing = false;
                self.index_search(true, None);
                self.dirty = true;
            }
            KeyCode::Backspace => self.dirty |= self.search_query.pop().is_some(),
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                self.search_query.push(c);
                self.dirty = true;
            }
            _ => {}
        }
    }

    fn toggle_jobs_view(&mut self) {
        self.jobs_view = match self.jobs_view {
            JobsViewMode::Waterfall => JobsViewMode::Tree,
            JobsViewMode::Tree => {
                let width = self.panel_rect(PanelId::Jobs).width.saturating_sub(2);
                if width < WATERFALL_MIN_WIDTH {
                    self.set_status(Some(
                        "Jobs panel too narrow for waterfall (need 32 cols)".into(),
                    ));
                    return;
                }
                JobsViewMode::Waterfall
            }
        };
        self.set_status(None);
        self.dirty = true;
    }

    fn open_quick_switch(&mut self) {
        self.cancel_pointer_action();
        self.quick_switch_saved = Some((self.focused, self.selected_job, self.log_scroll));
        self.quick_switch_open = true;
        self.quick_switch_query.clear();
        self.quick_switch_selected = 0;
        self.rebuild_quick_switch();
    }

    fn rebuild_quick_switch(&mut self) {
        if !self.quick_switch_open {
            return;
        }
        let query = self.quick_switch_query.to_lowercase();
        let matches = |job: &str, step: &str| {
            query
                .split_whitespace()
                .all(|term| job.contains(term) || step.contains(term))
        };
        self.quick_switch_items.clear();
        for (job_index, job) in self.jobs.iter().enumerate() {
            let job_name = job.name.to_lowercase();
            if matches(&job_name, "") {
                self.quick_switch_items.push(QuickSwitchItem {
                    job_index,
                    step_index: None,
                    label: job.name.clone(),
                    detail: String::new(),
                    status: job.status,
                    conclusion: job.conclusion,
                    is_failed: job.is_failed(),
                });
            }
            for (step_index, step) in job.steps.iter().enumerate() {
                if matches(&job_name, &step.name.to_lowercase()) {
                    self.quick_switch_items.push(QuickSwitchItem {
                        job_index,
                        step_index: Some(step_index),
                        label: step.name.clone(),
                        detail: job.name.clone(),
                        status: step.status,
                        conclusion: step.conclusion,
                        is_failed: step.conclusion.is_some_and(Conclusion::is_failure),
                    });
                }
            }
        }
        self.quick_switch_items.sort_by_key(|item| {
            if item.is_failed {
                0
            } else if item.status.is_active() {
                1
            } else {
                2
            }
        });
        self.quick_switch_selected = self
            .quick_switch_selected
            .min(self.quick_switch_items.len().saturating_sub(1));
        self.dirty = true;
    }

    fn close_quick_switch(&mut self) -> Option<(PanelId, usize, usize)> {
        self.quick_switch_open = false;
        self.quick_switch_items.clear();
        self.dirty = true;
        self.quick_switch_saved.take()
    }

    fn handle_quick_switch_key(&mut self, key: KeyEvent) {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let delta = match key.code {
            KeyCode::Down => 1,
            KeyCode::Up => -1,
            KeyCode::Char('n') if control => 1,
            KeyCode::Char('p') if control => -1,
            KeyCode::Esc => {
                if let Some((panel, job, scroll)) = self.close_quick_switch() {
                    self.focus(panel);
                    self.select_job(job);
                    self.log_scroll = scroll;
                }
                return;
            }
            KeyCode::Enter => {
                if let Some(item) = self.quick_switch_items.get(self.quick_switch_selected) {
                    let (job, step) = (item.job_index, item.step_index);
                    self.close_quick_switch();
                    self.close_error_drawer(false);
                    if self.search_editing {
                        self.clear_search();
                    }
                    self.focus(PanelId::Jobs);
                    if let Some(step) = step {
                        self.jump_to_step(job, step);
                    } else {
                        self.select_job(job);
                    }
                }
                return;
            }
            KeyCode::Backspace => {
                if self.quick_switch_query.pop().is_some() {
                    self.rebuild_quick_switch();
                }
                return;
            }
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                self.quick_switch_query.push(c);
                self.rebuild_quick_switch();
                return;
            }
            _ => return,
        };
        let selected = self
            .quick_switch_selected
            .saturating_add_signed(delta)
            .min(self.quick_switch_items.len().saturating_sub(1));
        self.dirty |= self.quick_switch_selected != selected;
        self.quick_switch_selected = selected;
    }

    fn focus(&mut self, panel: PanelId) {
        if self.focused != panel {
            self.focused = panel;
            if self.zoomed.is_some() {
                self.set_zoom(Some(panel));
            }
            self.dirty = true;
        }
    }

    fn set_zoom(&mut self, panel: Option<PanelId>) {
        if self.zoomed != panel {
            self.cancel_pointer_action();
            self.zoomed = panel;
            self.clamp_log_scroll();
            self.dirty = true;
        }
    }

    fn toggle_zoom(&mut self) {
        self.set_zoom(self.zoomed.is_none().then_some(self.focused));
    }

    fn resize_focused_panel(&mut self, axis: SplitAxis, delta: f32) {
        self.set_zoom(None);
        self.cancel_pointer_action();
        if self.layout.resize_panel(self.focused, axis, delta) {
            self.layout_changed(format!("Resized {}", self.focused.title()));
        }
    }

    fn adjacent_panel(&self, forward: bool) -> PanelId {
        let panels = self.layout.panels();
        let index = panels
            .iter()
            .position(|&panel| panel == self.focused)
            .unwrap_or(0);
        let delta = if forward { 1 } else { panels.len() - 1 };
        panels[(index + delta) % panels.len()]
    }

    fn navigate_panel(&mut self, panel: PanelId, delta: isize) {
        match panel {
            PanelId::Runs => {
                if !self.runs.is_empty() {
                    self.select_run(
                        self.selected_run
                            .saturating_add_signed(delta)
                            .min(self.runs.len() - 1),
                    );
                }
            }
            PanelId::Jobs => {
                if !self.jobs.is_empty() {
                    self.select_job(
                        self.selected_job
                            .saturating_add_signed(delta)
                            .min(self.jobs.len() - 1),
                    );
                }
            }
            PanelId::Logs => self.scroll_log(delta),
            PanelId::Details => {}
        }
    }

    fn handle_key(&mut self, key: KeyEvent) -> bool {
        if key.kind == KeyEventKind::Release {
            return false;
        }
        if key.code == KeyCode::Esc {
            self.cancel_pointer_action();
        }
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        if control && key.code == KeyCode::Char('c') {
            return true;
        }
        if self.quick_switch_open {
            self.handle_quick_switch_key(key);
            return false;
        }
        if control && key.code == KeyCode::Char('k') && !self.show_help {
            self.open_quick_switch();
            return false;
        }
        if self.search_editing {
            self.handle_search_key(key);
            return false;
        }
        if self.error_drawer_open {
            if !control {
                self.handle_drawer_key(key.code);
            }
            return false;
        }
        if key.code == KeyCode::Char('q') {
            return true;
        }
        if self.show_help {
            if matches!(key.code, KeyCode::Esc | KeyCode::Char('?')) {
                self.toggle_help();
            }
            return false;
        }
        let page = self.log_viewport_height().max(1) as isize;
        match key.code {
            KeyCode::Char('d') if control => self.scroll_log(page),
            KeyCode::Char('u') if control => self.scroll_log(-page),
            KeyCode::Char(_) if control => {}
            KeyCode::Char(c @ '1'..='4') => {
                self.focus(PanelId::ALL[(c as u8 - b'1') as usize]);
            }
            KeyCode::Tab => {
                self.focus(self.adjacent_panel(!key.modifiers.contains(KeyModifiers::SHIFT)))
            }
            KeyCode::BackTab => self.focus(self.adjacent_panel(false)),
            KeyCode::Char('j') | KeyCode::Down => self.navigate_panel(self.focused, 1),
            KeyCode::Char('k') | KeyCode::Up => self.navigate_panel(self.focused, -1),
            KeyCode::PageDown => self.scroll_log(page),
            KeyCode::PageUp => self.scroll_log(-page),
            KeyCode::Char('h') | KeyCode::Left => self.scroll_log_horizontally(-4),
            KeyCode::Char('l') | KeyCode::Right => self.scroll_log_horizontally(4),
            KeyCode::Char('g') => {
                self.set_follow_log(false);
                self.scroll_log_to(0);
            }
            KeyCode::Char('G') => self.scroll_log_to(usize::MAX),
            KeyCode::Enter if self.focused == PanelId::Logs => self.toggle_group_fold(),
            KeyCode::Enter | KeyCode::Char('e')
                if key.code == KeyCode::Char('e') || self.focused == PanelId::Details =>
            {
                if self.zoomed.is_some() {
                    self.focus(PanelId::Logs);
                }
                self.jump_to_first_error();
            }
            KeyCode::Char('E') => self.toggle_errors_only(),
            KeyCode::Char('D') => self.open_error_drawer(),
            KeyCode::Char('x') => self.toggle_failure_card(),
            KeyCode::Char('v') => self.toggle_jobs_view(),
            KeyCode::Char(']') if self.focused == PanelId::Logs => self.navigate_group(true),
            KeyCode::Char('[') if self.focused == PanelId::Logs => self.navigate_group(false),
            KeyCode::Char('w') => {
                self.log_wrap = !self.log_wrap;
                if self.log_wrap {
                    self.log_hscroll = 0;
                }
                self.clamp_log_scroll();
                self.dirty = true;
            }
            KeyCode::Char('t') => {
                self.show_timestamps = !self.show_timestamps;
                self.clamp_log_scroll();
                self.dirty = true;
            }
            KeyCode::Char('f') => self.set_follow_log(!self.follow_log),
            KeyCode::Char('o') => self.open_selected_url(),
            KeyCode::Char('y') => self.copy_to_clipboard(),
            KeyCode::Char('n') => self.navigate_log_match(true),
            KeyCode::Char('N') => self.navigate_log_match(false),
            KeyCode::Char('/') => {
                self.focus(PanelId::Logs);
                self.search_editing = true;
                self.reset_search_results();
                self.dirty = true;
            }
            KeyCode::Esc if self.zoomed.is_some() => self.set_zoom(None),
            KeyCode::Esc => self.clear_search(),
            KeyCode::Char('r') => self.refresh(),
            KeyCode::Char('z') => self.toggle_zoom(),
            KeyCode::Char('H') => self.resize_focused_panel(SplitAxis::Horizontal, -0.05),
            KeyCode::Char('L') => self.resize_focused_panel(SplitAxis::Horizontal, 0.05),
            KeyCode::Char('K') => self.resize_focused_panel(SplitAxis::Vertical, -0.05),
            KeyCode::Char('J') => self.resize_focused_panel(SplitAxis::Vertical, 0.05),
            KeyCode::Char('p') => {
                self.cancel_pointer_action();
                self.layout.cycle_preset();
                self.layout_changed("Changed layout preset".into());
            }
            KeyCode::Char('R') => {
                self.cancel_pointer_action();
                self.layout.reset();
                self.layout_changed("Reset layout".into());
            }
            KeyCode::Char('s') => {
                self.cancel_pointer_action();
                self.layout
                    .swap_panels(self.focused, self.adjacent_panel(true));
                self.layout_changed(format!("Moved {}", self.focused.title()));
            }
            KeyCode::Char('?') => self.toggle_help(),
            _ => {}
        }
        false
    }

    fn layout_changed(&mut self, message: String) {
        self.clamp_log_scroll();
        self.set_status(Some(message));
        self.persist_layout();
        self.dirty = true;
    }

    fn save_layout(&self) -> Result<()> {
        if let Some(path) = &self.layout_path {
            self.layout
                .save_to_path(path)
                .context("Could not save layout")?;
        }
        Ok(())
    }

    fn persist_layout(&mut self) {
        if let Err(error) = self.save_layout() {
            self.set_status(Some(format!("{error}: {}", error.root_cause())));
        }
    }

    fn finish_divider_resize(&mut self) {
        if self.active_divider.take().is_some() {
            self.persist_layout();
            self.dirty = true;
        }
    }

    fn cancel_pointer_action(&mut self) {
        self.dirty |= self.drag.take().is_some();
        self.finish_divider_resize();
        self.last_title_click = None;
    }

    fn toggle_help(&mut self) {
        self.cancel_pointer_action();
        self.show_help = !self.show_help;
        self.dirty = true;
    }

    fn click_title(&mut self, panel: PanelId, cursor: (u16, u16), now: Instant) {
        let previous = self.last_title_click.take();
        self.focus(panel);
        if previous.is_some_and(|(id, at)| id == panel && now - at <= TITLE_DOUBLE_CLICK) {
            self.toggle_zoom();
        } else {
            self.last_title_click = Some((panel, now));
            if self.zoomed.is_none() {
                self.drag = Some(DragState {
                    source: panel,
                    cursor,
                    hover_target: None,
                });
                self.dirty = true;
            }
        }
    }

    fn handle_mouse(&mut self, mouse: MouseEvent) {
        if self.quick_switch_open || self.error_drawer_open {
            return;
        }
        if matches!(
            mouse.kind,
            MouseEventKind::Down(button) | MouseEventKind::Drag(button) | MouseEventKind::Up(button)
                if button != MouseButton::Left
        ) {
            self.cancel_pointer_action();
        }
        let (col, row) = (mouse.column, mouse.row);
        let workspace = workspace_area(self.terminal_area);
        if self.show_help {
            if mouse.kind == MouseEventKind::Down(MouseButton::Left) {
                self.toggle_help();
            }
            return;
        }
        let position = Position::new(col, row);
        let panel = self
            .layout
            .compute_rects_with_zoom(workspace, self.zoomed)
            .into_iter()
            .find(|(_, rect)| rect.contains(position));
        let drop_target = |layout: &PanelLayout, source| {
            panel
                .filter(|&(target, _)| target != source)
                .map(|(target, rect)| (target, layout.drop_zone_for(rect, col, row)))
        };

        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.dirty |= self.drag.take().is_some();
                self.finish_divider_resize();
                let title = if self.zoomed.is_none() {
                    self.layout.title_bar_panel_at(workspace, col, row)
                } else {
                    panel.filter(|&(_, rect)| row == rect.y).map(|(id, _)| id)
                };
                if let Some(title) = title {
                    self.click_title(title, (col, row), Instant::now());
                } else {
                    self.last_title_click = None;
                    if self.zoomed.is_none()
                        && let Some(handle) = self.layout.divider_at(workspace, col, row)
                    {
                        self.active_divider = Some(handle);
                        self.dirty = true;
                    } else if let Some((panel, rect)) = panel {
                        self.focus(panel);
                        self.select_at(panel, rect, col, row);
                    }
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if let Some(handle) = &self.active_divider {
                    if self.layout.resize_divider(handle, col, row) {
                        self.clamp_log_scroll();
                        self.dirty = true;
                    }
                } else if let Some(drag) = self.drag {
                    let updated = DragState {
                        cursor: (col, row),
                        hover_target: drop_target(&self.layout, drag.source),
                        ..drag
                    };
                    self.dirty |= drag != updated;
                    if drag.cursor != updated.cursor {
                        self.last_title_click = None;
                    }
                    self.drag = Some(updated);
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                self.finish_divider_resize();
                if let Some(drag) = self.drag.take() {
                    self.dirty = true;
                    if let Some((target, zone)) = drop_target(&self.layout, drag.source)
                        && self.layout.move_panel(drag.source, target, zone)
                    {
                        self.last_title_click = None;
                        self.layout_changed(format!("Moved {}", drag.source.title()));
                    }
                }
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                if let Some((panel, _)) = panel {
                    let step = if panel == PanelId::Logs { 3 } else { 1 };
                    let delta = if mouse.kind == MouseEventKind::ScrollUp {
                        -step
                    } else {
                        step
                    };
                    self.navigate_panel(panel, delta);
                }
            }
            _ => {}
        }
    }

    fn select_at(&mut self, panel: PanelId, rect: Rect, col: u16, row: u16) {
        match ui::list_hit_at(panel, rect, col, row, &self.ui_state()) {
            Some(ListHit::Run(index)) => self.select_run(index),
            Some(ListHit::Job(index)) => self.select_job(index),
            Some(ListHit::Step { job, step }) => self.jump_to_step(job, step),
            None => {}
        }
    }

    fn jump_to_step(&mut self, job: usize, step: usize) {
        let Some(job_step) = self.jobs.get(job).and_then(|job| job.steps.get(step)) else {
            return;
        };
        let jump = StepJump {
            name: job_step.name.clone(),
            index: step,
            failed: job_step.conclusion.is_some_and(Conclusion::is_failure),
        };
        self.select_job(job);
        if self.log_loading {
            self.pending_step_jump = Some(jump);
            self.focus(PanelId::Logs);
        } else {
            self.jump_to_step_line(&jump);
        }
    }

    fn jump_to_step_line(&mut self, step: &StepJump) {
        let name = &step.name;
        let matched_line = self.log.find_step_line(name);
        if matched_line.is_none()
            && step.failed
            && let Some(line) = self.log.first_error()
        {
            self.focus(PanelId::Logs);
            self.jump_to_error(line);
            self.set_status(Some(format!(
                "Jumped to failed step '{name}' (line {})",
                line + 1
            )));
        } else if let Some(line) = matched_line.or_else(|| {
            self.log
                .groups()
                .get(step.index)
                .map(|group| group.start_line)
        }) {
            self.focus(PanelId::Logs);
            self.jump_to_log_line(line);
            self.set_status(Some(format!("Jumped to step '{name}' (line {})", line + 1)));
        } else {
            self.set_status(Some(format!("No log output found for step '{name}'")));
        }
    }

    fn selected_url(&self) -> Option<&str> {
        self.jobs
            .get(self.selected_job)
            .map(|job| job.html_url.as_str())
            .filter(|url| !url.is_empty())
            .or_else(|| {
                self.runs
                    .get(self.selected_run)
                    .map(|run| run.html_url.as_str())
                    .filter(|url| !url.is_empty())
            })
    }

    fn open_selected_url(&mut self) {
        let Some(url) = self.selected_url() else {
            self.set_status(Some("No GitHub URL is available".into()));
            return;
        };
        let Some(target) = browser_url(url) else {
            self.set_status(Some("Only HTTP and HTTPS URLs can be opened".into()));
            return;
        };
        let message = match open_browser(target.as_str()) {
            Ok(()) => format!("Opened {url}"),
            Err(error) => format!("Could not open browser: {error}"),
        };
        self.set_status(Some(message));
    }

    fn clipboard_text(&self) -> Option<Cow<'_, str>> {
        if self.log.is_empty() {
            return self.selected_url().map(Into::into);
        }
        let line = self
            .log
            .error_lines()
            .get(self.active_error_index)
            .copied()
            .or_else(|| {
                self.current_search_match
                    .and_then(|index| self.search_matches.get(index).copied())
            })
            .or_else(|| self.log_line_at_offset())
            .unwrap_or(self.log.line_count() - 1);
        self.log.clean_line(line)
    }

    fn copy_to_clipboard(&mut self) {
        let Some(text) = self.clipboard_text() else {
            self.set_status(Some("No log line or GitHub URL to copy".into()));
            return;
        };
        let mut stdout = io::stdout().lock();
        if !stdout.is_terminal() {
            self.set_status(Some("Clipboard copy needs a terminal".into()));
            return;
        }
        let (sequence, truncated) = encode_osc52(&text);
        let result = stdout
            .write_all(sequence.as_bytes())
            .and_then(|()| stdout.flush());
        let message = match result {
            Ok(()) if truncated => "Sent to terminal clipboard (OSC-52), text truncated".into(),
            Ok(()) => "Sent to terminal clipboard (OSC-52)".into(),
            Err(error) => format!("Could not copy to clipboard: {error}"),
        };
        self.set_status(Some(message));
    }
}

fn wrapped_context_rows(text: &str, width: usize, budget: usize) -> usize {
    let text = Span::raw(text);
    let (mut rows, mut column) = (1, 0);
    for grapheme in text.styled_graphemes(Style::default()) {
        let symbol = grapheme.symbol;
        if symbol.chars().any(char::is_control) {
            continue;
        }
        let cells = symbol.width();
        if cells > width {
            continue;
        }
        if column + cells > width {
            rows += 1;
            if rows > budget {
                break;
            }
            column = 0;
        }
        column += cells;
    }
    rows
}

fn browser_url(text: &str) -> Option<reqwest::Url> {
    if !(text.starts_with("https://") || text.starts_with("http://")) {
        return None;
    }
    let url = reqwest::Url::parse(text).ok()?;
    // Keep the URL safe inside the quoted argument used by Windows start.
    (url.has_host() && !url.as_str().contains(['"', '\r', '\n'])).then_some(url)
}

fn open_browser(url: &str) -> io::Result<()> {
    #[cfg(not(windows))]
    let mut command = {
        let opener = if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        };
        let mut command = Command::new(opener);
        command.arg(url);
        command
    };
    #[cfg(windows)]
    let mut command = {
        use std::os::windows::process::CommandExt;

        let mut command = Command::new("cmd.exe");
        // Expand the parsed URL inside quotes with delayed expansion disabled.
        command
            .args(["/D", "/V:OFF", "/C"])
            .raw_arg(r#"start "" "%ACTIONS_TUI_OPEN_URL%""#)
            .env("ACTIONS_TUI_OPEN_URL", url);
        command
    };
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    std::thread::Builder::new()
        .name("browser-opener".into())
        .spawn(move || {
            let _ = child.wait();
        })?;
    Ok(())
}

fn encode_osc52(text: &str) -> (String, bool) {
    const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let end = text.floor_char_boundary(MAX_OSC52_BYTES);
    let truncated = end < text.len();
    let text = &text[..end];
    let mut sequence = String::with_capacity(8 + text.len().div_ceil(3) * 4);
    sequence.push_str("\x1b]52;c;");
    for chunk in text.as_bytes().chunks(3) {
        let first = chunk[0];
        let second = chunk.get(1).copied().unwrap_or_default();
        let third = chunk.get(2).copied().unwrap_or_default();
        sequence.push(char::from(BASE64[usize::from(first >> 2)]));
        sequence.push(char::from(
            BASE64[usize::from((first & 3) << 4 | second >> 4)],
        ));
        if chunk.len() > 1 {
            sequence.push(char::from(
                BASE64[usize::from((second & 15) << 2 | third >> 6)],
            ));
        } else {
            sequence.push('=');
        }
        if chunk.len() > 2 {
            sequence.push(char::from(BASE64[usize::from(third & 63)]));
        } else {
            sequence.push('=');
        }
    }
    sequence.push('\x07');
    (sequence, truncated)
}

fn count_with_commas(count: usize) -> String {
    let mut text = count.to_string();
    for offset in (1..text.len()).rev().skip(2).step_by(3) {
        text.insert(offset, ',');
    }
    text
}

pub async fn run_demo(status: Option<String>, theme: ThemeMode) -> Result<()> {
    let mut app = App::demo(Utc::now());
    if status.is_some() {
        app.set_status(status);
    }
    run_terminal(app, None, Duration::ZERO, theme).await
}

pub async fn run_github(client: GitHubClient, poll_secs: u64, theme: ThemeMode) -> Result<()> {
    let label = client.repo().to_string();
    let (commands, command_rx) = mpsc::unbounded_channel();
    let (events, event_rx) = mpsc::unbounded_channel();
    let app = App::new(
        Source::GitHub(GitHubRequests::new(commands)),
        label,
        Utc::now(),
    );
    let worker = tokio::spawn(github_worker(client, command_rx, events));
    let result = run_terminal(
        app,
        Some(event_rx),
        Duration::from_secs(poll_secs.max(1)),
        theme,
    )
    .await;
    worker.abort();
    result
}

fn terminal_input() -> io::Result<mpsc::Receiver<io::Result<Event>>> {
    let (send, receive) = mpsc::channel(32);
    // Crossterm 0.28 can spin inside poll_next itself on EOF/EIO. Keep that poll
    // off the terminal owner and off Tokio's workers so either can still shut down.
    std::thread::Builder::new()
        .name("terminal-input".into())
        .spawn(move || {
            futures::executor::block_on(async {
                let mut events = EventStream::new();
                loop {
                    let event = tokio::select! {
                        biased;
                        () = send.closed() => break,
                        event = events.next() => event,
                    };
                    let Some(event) = event else { break };
                    let failed = event.is_err();
                    if send.send(event).await.is_err() || failed {
                        break;
                    }
                }
            });
        })?;
    Ok(receive)
}

#[cfg(unix)]
struct TerminalShutdown {
    input: tokio::io::unix::AsyncFd<std::os::fd::OwnedFd>,
    terminate: tokio::signal::unix::Signal,
    hangup: tokio::signal::unix::Signal,
    interrupt: tokio::signal::unix::Signal,
}

#[cfg(unix)]
impl TerminalShutdown {
    fn new() -> io::Result<Self> {
        use std::{io::IsTerminal, os::fd::AsFd};
        use tokio::{
            io::{Interest, unix::AsyncFd},
            signal::unix::{SignalKind, signal},
        };

        let terminate = signal(SignalKind::terminate())?;
        let hangup = signal(SignalKind::hangup())?;
        let interrupt = signal(SignalKind::interrupt())?;
        let stdin = io::stdin();
        // Match Crossterm's tty selection, including when stdin is redirected.
        let fd = if stdin.is_terminal() {
            stdin.as_fd().try_clone_to_owned()?
        } else {
            std::fs::File::open("/dev/tty")?.into()
        };
        // SAFETY: AsyncFd owns the OwnedFd, so its descriptor stays open and
        // unchanged throughout the registration.
        let input = unsafe { AsyncFd::register_with_interest(fd, Interest::READABLE) }
            .map_err(|error| error.into_parts().1)?;
        Ok(Self {
            input,
            terminate,
            hangup,
            interrupt,
        })
    }

    async fn wait(&mut self) -> io::Result<()> {
        let input = &self.input;
        tokio::select! {
            _ = self.terminate.recv() => Ok(()),
            _ = self.hangup.recv() => Ok(()),
            _ = self.interrupt.recv() => Ok(()),
            result = async {
                loop {
                    use tokio::io::Interest;
                    let mut ready = input.ready(Interest::READABLE | Interest::ERROR).await?;
                    if ready.ready().is_read_closed() || ready.ready().is_error() {
                        return Ok(());
                    }
                    // Crossterm owns the reads. Ignore ordinary keystroke readiness.
                    ready.clear_ready();
                }
            } => result,
        }
    }
}

#[cfg(not(unix))]
struct TerminalShutdown;

#[cfg(not(unix))]
impl TerminalShutdown {
    fn new() -> io::Result<Self> {
        Ok(Self)
    }

    async fn wait(&mut self) -> io::Result<()> {
        pending().await
    }
}

async fn run_terminal(
    mut app: App,
    mut replies: Option<mpsc::UnboundedReceiver<AppEvent>>,
    poll_interval: Duration,
    theme: ThemeMode,
) -> Result<()> {
    let mut shutdown = TerminalShutdown::new().context("watching for terminal shutdown")?;
    let _guard = TerminalGuard::enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    app.theme = theme;
    if !cfg!(test) {
        app.layout_path = PanelLayout::default_config_path();
        if let Some(layout) = app
            .layout_path
            .as_deref()
            .and_then(|path| PanelLayout::load_from_path(path).ok())
        {
            app.layout = layout;
        }
    }
    let mut events = terminal_input().context("starting terminal input reader")?;
    let mut tick = None;
    let mut poll_at = None;

    loop {
        let mut retry_at = None;
        if let Source::GitHub(requests) = &mut app.source {
            app.dirty |= requests.expire_backoff(TokioInstant::now());
            retry_at = requests.backoff.as_ref().map(|b| b.until);
            requests.dispatch()?;
        }
        app.update_idle_mode();

        update_timers(&app, &mut tick, &mut poll_at, poll_interval);

        if app.dirty {
            draw_terminal(&mut terminal, &mut app)?;
        }

        tokio::select! {
            result = shutdown.wait() => {
                result.context("watching terminal input")?;
                break;
            }
            input = events.recv() => match input {
                Some(Ok(Event::Key(key))) => {
                    if app.handle_key(key) {
                        break;
                    }
                }
                Some(Ok(Event::Mouse(mouse))) => app.handle_mouse(mouse),
                Some(Ok(Event::Resize(width, height))) => app.resize(width, height),
                Some(Ok(_)) => {}
                Some(Err(error)) => return Err(error).context("reading terminal input"),
                None => break,
            },
            () = wait_for_tick(&mut tick) => app.tick(Utc::now()),
            () = wait_for_poll(poll_deadline(poll_at, retry_at)) => {
                poll_at = None;
                app.poll_github();
            }
            () = wait_for_poll(retry_at) => {}
            reply = receive_reply(&mut replies) => {
                app.handle_app_event(reply.context("GitHub worker stopped")?);
            }
            result = wait_for_search(&mut app.search_task) => {
                app.search_task = None;
                if let Ok(result) = result {
                    app.apply_search_result(result);
                }
                app.start_pending_search();
            }
        }
    }
    if app.active_divider.is_some() {
        app.save_layout()?;
    }
    Ok(())
}

fn update_timers(
    app: &App,
    tick: &mut Option<Interval>,
    poll_at: &mut Option<TokioInstant>,
    poll_interval: Duration,
) {
    if !app.has_live_activity() {
        *tick = None;
    } else if tick.is_none() {
        let period = Duration::from_secs(1);
        let mut interval = time::interval_at(TokioInstant::now() + period, period);
        interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
        *tick = Some(interval);
    }

    if !matches!(app.source, Source::GitHub(_)) || !app.active_runs_or_jobs() {
        *poll_at = None;
    } else if poll_at.is_none() {
        *poll_at = TokioInstant::now().checked_add(poll_interval);
    }
}

fn poll_deadline(
    poll_at: Option<TokioInstant>,
    retry_at: Option<TokioInstant>,
) -> Option<TokioInstant> {
    poll_at.map(|at| retry_at.map_or(at, |retry| at.max(retry)))
}

async fn wait_for_search(
    task: &mut Option<JoinHandle<SearchResult>>,
) -> std::result::Result<SearchResult, tokio::task::JoinError> {
    match task {
        Some(task) => task.await,
        None => pending().await,
    }
}

async fn wait_for_tick(tick: &mut Option<Interval>) {
    if let Some(interval) = tick {
        interval.tick().await;
    } else {
        pending::<()>().await;
    }
}

async fn wait_for_poll(at: Option<TokioInstant>) {
    if let Some(at) = at {
        time::sleep_until(at).await;
    } else {
        pending::<()>().await;
    }
}

async fn receive_reply(
    replies: &mut Option<mpsc::UnboundedReceiver<AppEvent>>,
) -> Option<AppEvent> {
    match replies {
        Some(replies) => replies.recv().await,
        None => pending().await,
    }
}

fn draw_terminal(terminal: &mut Terminal<CrosstermBackend<Stdout>>, app: &mut App) -> Result<()> {
    let start = Instant::now();
    terminal.draw(|frame| {
        app.set_terminal_area(frame.area());
        ui::render(frame, &app.ui_state());
    })?;
    app.last_frame_us = start.elapsed().as_micros().min(u64::MAX.into()) as u64;
    app.dirty = false;
    Ok(())
}

pub struct BenchMetrics {
    pub line_count: usize,
    pub first_error_line: usize,
    pub index_time: Duration,
    pub jump_time: Duration,
    pub frame_count: usize,
    pub average_frame_time: Duration,
    pub p99_frame_time: Duration,
}

impl fmt::Display for BenchMetrics {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "Actions TUI benchmark · {} log lines",
            count_with_commas(self.line_count)
        )?;
        writeln!(
            f,
            "  Index            {:>8.3} ms",
            self.index_time.as_secs_f64() * 1_000.0
        )?;
        writeln!(
            f,
            "  First error      {:>8.3} µs  (line {})",
            self.jump_time.as_secs_f64() * 1_000_000.0,
            count_with_commas(self.first_error_line)
        )?;
        writeln!(
            f,
            "  Render           {} frames at {}×{}",
            self.frame_count, BENCH_AREA.width, BENCH_AREA.height
        )?;
        writeln!(
            f,
            "  Average          {:>8.3} ms/page",
            self.average_frame_time.as_secs_f64() * 1_000.0
        )?;
        write!(
            f,
            "  p99              {:>8.3} ms/page",
            self.p99_frame_time.as_secs_f64() * 1_000.0
        )
    }
}

pub fn run_bench() -> Result<BenchMetrics> {
    let raw = generate_96k_log();
    let start = Instant::now();
    let log = LogIndex::from_text(raw);
    let index_time = start.elapsed();
    let start = Instant::now();
    let first_error_line = std::hint::black_box(&log)
        .first_error()
        .context("benchmark log has no error")?
        + 1;
    let jump_time = start.elapsed();

    let mut app = App::demo(Utc::now());
    app.set_terminal_area(BENCH_AREA);
    app.focus(PanelId::Logs);
    // Use the failed job's metadata with the log already built above.
    let Source::Demo(demo) = &app.source else {
        unreachable!()
    };
    app.selected_run = 1;
    app.jobs = demo.jobs_for_run(app.runs[app.selected_run].id).into();
    app.set_log(Arc::new(log), true);
    let last_page = app.log.clamp_scroll(usize::MAX, app.log_viewport_height());

    let mut terminal = Terminal::new(TestBackend::new(BENCH_AREA.width, BENCH_AREA.height))?;
    let mut samples = [Duration::ZERO; BENCH_FRAMES];
    for (index, elapsed) in samples.iter_mut().enumerate() {
        app.scroll_log_to(index * last_page / (BENCH_FRAMES - 1));
        let start = Instant::now();
        terminal.draw(|frame| ui::render(frame, &app.ui_state()))?;
        *elapsed = start.elapsed();
        app.last_frame_us = elapsed.as_micros().min(u64::MAX.into()) as u64;
    }
    samples.sort_unstable();
    Ok(BenchMetrics {
        line_count: app.log.line_count(),
        first_error_line,
        index_time,
        jump_time,
        frame_count: samples.len(),
        average_frame_time: samples.iter().sum::<Duration>() / samples.len() as u32,
        p99_frame_time: samples[(samples.len() * 99).div_ceil(100) - 1],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::DropZone;
    use futures::FutureExt;

    fn fixed_time() -> DateTime<Utc> {
        "2026-12-31T11:00:00Z".parse().unwrap()
    }

    fn demo() -> App {
        let mut app = App::demo(fixed_time());
        app.set_terminal_area(BENCH_AREA);
        app
    }

    fn press(app: &mut App, code: KeyCode) {
        press_with(app, code, KeyModifiers::NONE);
    }

    fn press_with(app: &mut App, code: KeyCode, modifiers: KeyModifiers) {
        assert!(!app.handle_key(KeyEvent::new(code, modifiers)));
    }

    fn mouse(app: &mut App, kind: MouseEventKind, column: u16, row: u16) {
        app.handle_mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        });
    }

    fn left_click(app: &mut App, column: u16, row: u16) {
        mouse(app, MouseEventKind::Down(MouseButton::Left), column, row);
    }

    fn foreground_log(job: JobSelection) -> LogRequest {
        LogRequest {
            job,
            background: false,
        }
    }

    #[test]
    fn loads_failed_demo_log_jumps_with_context_and_reuses_cache() {
        let mut app = demo();
        assert_eq!(app.runs.len(), 5);
        assert_eq!(app.jobs.len(), 4);
        assert!(app.has_active_work());

        press(&mut app, KeyCode::Down);
        assert!(app.runs[1].is_failed());
        assert_eq!(app.jobs[app.selected_job].name, "integration-tests");
        assert_eq!(app.log.line_count(), 96_000);
        assert_eq!(app.log.first_error(), Some(64_209));
        assert_eq!(app.log_scroll, 64_206);
        assert!(app.ui_state().failure_banner_visible);
        assert!(!app.ui_state().failure_card_expanded);
        assert_eq!(app.ui_state().active_error_index, 0);
        assert!(
            app.status_message
                .as_deref()
                .unwrap()
                .contains("line 64,210")
        );
        assert!(!app.log_loading);

        let failed_log = app.log.clone();
        press(&mut app, KeyCode::Up);
        assert_eq!(app.log_scroll, 0);
        press(&mut app, KeyCode::Down);
        assert!(Arc::ptr_eq(&failed_log, &app.log));
        assert_eq!(app.log_scroll, 64_206);

        for job_id in 0..LOG_CACHE_SIZE as u64 {
            app.cache_log(job_id, IndexedLog::from_text(String::new()));
        }
        assert_eq!(app.log_cache.len(), LOG_CACHE_SIZE);
        assert_eq!(app.log_cache.front().unwrap().0, 0);
        assert_eq!(app.log_cache.back().unwrap().0, LOG_CACHE_SIZE as u64 - 1);
    }

    #[test]
    fn first_error_is_visible_at_120_by_8_and_with_one_log_row() {
        let mut app = demo();
        app.resize(120, 8);
        app.select_run(1);
        let error = app.log.first_error().unwrap();
        assert!((1..=3).contains(&app.log_viewport_height()));

        for height in [8, 6, 0] {
            app.resize(120, height);
            app.scroll_log_to(0);
            press(&mut app, KeyCode::Char('e'));
            let rows = app.log_viewport_height();
            assert_eq!(
                app.log_scroll,
                error - ERROR_CONTEXT.min(rows.saturating_sub(1))
            );
            if rows > 0 {
                assert!(app.log.visible_slice(app.log_scroll, rows).contains(&error));
            }
        }
        app.resize(120, 6);
        assert_eq!(app.log_viewport_height(), 1);
    }

    #[test]
    fn jobs_view_toggles_at_the_minimum_inner_width_and_preserves_selection() {
        let mut app = demo();
        app.select_job(1);
        let jobs = app.jobs.clone();
        let log = app.log.clone();
        assert_eq!(app.ui_state().jobs_view, JobsViewMode::Tree);
        press(&mut app, KeyCode::Char('v'));
        assert_eq!(app.ui_state().jobs_view, JobsViewMode::Waterfall);
        press(&mut app, KeyCode::Char('v'));
        assert_eq!(app.ui_state().jobs_view, JobsViewMode::Tree);

        app.focus(PanelId::Jobs);
        app.set_zoom(Some(PanelId::Jobs));
        for width in [0, WATERFALL_MIN_WIDTH + 1] {
            app.resize(width, 20);
            press(&mut app, KeyCode::Char('v'));
            assert_eq!(app.jobs_view, JobsViewMode::Tree);
            assert_eq!(
                app.status_message.as_deref(),
                Some("Jobs panel too narrow for waterfall (need 32 cols)")
            );
        }
        app.resize(WATERFALL_MIN_WIDTH + 2, 20);
        press(&mut app, KeyCode::Char('v'));
        assert_eq!(app.jobs_view, JobsViewMode::Waterfall);
        assert!(app.status_message.is_none());
        app.resize(WATERFALL_MIN_WIDTH + 1, 20);
        press(&mut app, KeyCode::Char('v'));
        assert_eq!(app.jobs_view, JobsViewMode::Tree);
        assert_eq!(app.selected_job, 1);
        assert!(Arc::ptr_eq(&jobs, &app.jobs));
        assert!(Arc::ptr_eq(&log, &app.log));
    }

    #[test]
    fn failure_card_toggles_and_preserves_the_top_line_even_at_the_tail() {
        let mut app = demo();
        app.select_run(1);
        app.set_log(
            Arc::new(LogIndex::from_text(format!(
                "{}error: tail",
                "line\n".repeat(100)
            ))),
            true,
        );
        let error = app.log.first_error().unwrap();
        let banner_scroll = app.log_scroll;
        let banner_height = app.log_viewport_height();
        assert!(app.log_line_is_visible(error));
        press(&mut app, KeyCode::Char('x'));
        assert!(app.ui_state().failure_card_expanded);
        assert_eq!(app.log_scroll, banner_scroll);
        assert_eq!(app.log_viewport_height(), banner_height - 2);

        press(&mut app, KeyCode::Char('G'));
        let tail_scroll = app.log_scroll;
        assert!(app.log_line_is_visible(error));
        press(&mut app, KeyCode::Char('x'));
        assert!(app.ui_state().failure_banner_visible);
        assert!(!app.ui_state().failure_card_expanded);
        assert_eq!(app.log_scroll, tail_scroll);
        assert!(app.log_scroll > app.last_log_page());

        press(&mut app, KeyCode::Char('g'));
        assert!(!app.ui_state().failure_banner_visible);
        assert!(!app.ui_state().failure_card_expanded);
        press(&mut app, KeyCode::Char('x'));
        assert!(app.ui_state().failure_banner_visible);
        assert!(app.ui_state().failure_card_expanded);
        assert_eq!(app.log_scroll, 0);
        app.focus(PanelId::Logs);
        press(&mut app, KeyCode::Down);
        assert_eq!(app.log_scroll, 1);
        assert!(!app.ui_state().failure_banner_visible);
        assert!(!app.ui_state().failure_card_expanded);
        app.focus(PanelId::Details);
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.current_error, Some(error));
        assert_eq!(app.active_error_index, 0);
        assert!(app.ui_state().failure_banner_visible);
        assert!(!app.ui_state().failure_card_expanded);
    }

    #[test]
    fn failure_banner_auto_hide_counts_wrapped_rows_and_the_exact_bottom_row() {
        let mut app = demo();
        app.select_run(1);
        app.resize(24, 20);
        app.focus(PanelId::Logs);
        app.set_zoom(Some(PanelId::Logs));
        app.log_wrap = true;
        let height = usize::from(app.panel_rect(PanelId::Logs).height - 3);
        for (extra_row, visible) in [(0, true), (1, false)] {
            let width = 15;
            let text = format!(
                "start\n{}\nerror: wrapped\n{}",
                "x".repeat(width * (height - 1 + extra_row)),
                "tail\n".repeat(40),
            );
            app.set_log(Arc::new(LogIndex::from_text(text)), true);
            // Establish the pre-scroll position without changing the active error.
            app.log_scroll = 0;
            press(&mut app, KeyCode::Down);
            assert_eq!(app.log_scroll, 1);
            assert_eq!(app.ui_state().failure_banner_visible, visible);
        }
    }

    #[test]
    fn error_drawer_previews_clamps_confirms_and_cancels_at_both_widths() {
        let mut app = demo();
        app.select_run(1);
        let text = format!(
            "{}error: first\n{}error: second\n{}error: third\n{}",
            "line\n".repeat(10),
            "line\n".repeat(40),
            "line\n".repeat(40),
            "line\n".repeat(40),
        );
        let log = Arc::new(LogIndex::from_text(text));
        for width in [120, 180] {
            app.resize(width, 40);
            app.set_log(log.clone(), true);
            app.focus(PanelId::Details);
            let saved = app.log_scroll;
            press(&mut app, KeyCode::Char('D'));
            assert!(app.ui_state().error_drawer_open);
            assert_eq!(app.focused, PanelId::Logs);
            assert_eq!(
                app.error_drawer_saved
                    .as_ref()
                    .unwrap()
                    .log_scroll_source_line,
                Some(saved)
            );
            assert_eq!(app.log_scroll, saved);
            press(&mut app, KeyCode::Up);
            assert_eq!(app.error_drawer_selected, 0);
            press(&mut app, KeyCode::Char('j'));
            assert_eq!(app.ui_state().error_drawer_selected, 1);
            assert!(app.log_line_is_visible(log.error_lines()[1]));
            assert_eq!(app.active_error_index, 0);
            let preview = app.log_scroll;
            app.search_query = "first".into();
            app.apply_search_result(SearchResult {
                generation: app.search_gen,
                matches: vec![log.error_lines()[0]],
                jump: true,
            });
            assert_eq!(app.search_matches, [log.error_lines()[0]]);
            assert_eq!(app.log_scroll, preview);
            app.clear_search();
            press(&mut app, KeyCode::Char('k'));
            assert_eq!(app.error_drawer_selected, 0);
            assert!(app.log_line_is_visible(log.error_lines()[0]));
            for _ in 0..3 {
                press(&mut app, KeyCode::Down);
            }
            assert_eq!(app.error_drawer_selected, 2);
            assert!(app.log_line_is_visible(log.error_lines()[2]));
            press(&mut app, KeyCode::Esc);
            assert!(!app.error_drawer_open);
            assert!(app.error_drawer_saved.is_none());
            assert_eq!(app.log_scroll, saved);
            assert_eq!(app.focused, PanelId::Details);

            press(&mut app, KeyCode::Char('D'));
            press(&mut app, KeyCode::Down);
            let preview = app.log_scroll;
            press(&mut app, KeyCode::Enter);
            assert!(!app.error_drawer_open);
            assert_eq!(app.focused, PanelId::Logs);
            assert_eq!(app.active_error_index, 1);
            assert_eq!(app.current_error, Some(log.error_lines()[1]));
            assert_eq!(app.log_scroll, preview);
            press(&mut app, KeyCode::Char('D'));
            assert_eq!(app.error_drawer_selected, 1);
            press(&mut app, KeyCode::Down);
            let preview = app.log_scroll;
            press(&mut app, KeyCode::Char('D'));
            assert!(!app.error_drawer_open);
            assert_eq!(app.log_scroll, preview);
            assert_eq!(app.active_error_index, 1);
        }
        app.set_log(Arc::default(), false);
        press(&mut app, KeyCode::Char('D'));
        assert!(!app.error_drawer_open);
        assert_eq!(app.status_message.as_deref(), Some("No errors in this log"));
    }

    #[test]
    fn group_navigation_anchors_headers_and_error_and_search_jumps_unfold() {
        let mut app = demo();
        app.focus(PanelId::Logs);
        let text = format!(
            "intro\n##[group]Build\nsetup\nerror: build\n##[endgroup]\n{}\
             ##[group]Test\nsetup\nsearch needle\n##[endgroup]\n{}##[group]Empty",
            "line\n".repeat(35),
            "line\n".repeat(35),
        );
        let log = Arc::new(LogIndex::from_text(text));
        app.set_log(log.clone(), false);
        let [build, test, empty] = log.groups() else {
            panic!("expected three groups");
        };
        press(&mut app, KeyCode::Char(']'));
        assert_eq!(app.log_line_at_offset(), Some(build.start_line));
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Enter);
        assert!(app.ui_state().folded_groups.contains(&build.start_line));
        assert_eq!(app.log_line_at_offset(), Some(build.start_line));
        assert!(
            !app.visible_log_indices()
                .unwrap()
                .contains(&log.first_error().unwrap())
        );
        press(&mut app, KeyCode::Enter);
        assert!(app.visible_log_indices().is_none());
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char(']'));
        assert_eq!(app.log_line_at_offset(), Some(test.start_line));
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char(']'));
        assert_eq!(app.log_line_at_offset(), Some(empty.start_line));
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.log_line_at_offset(), Some(empty.start_line));
        press(&mut app, KeyCode::Char('['));
        assert_eq!(app.log_line_at_offset(), Some(test.start_line));

        press(&mut app, KeyCode::Char('E'));
        assert_eq!(
            app.visible_log_indices(),
            Some(app.error_context_indices.as_slice())
        );
        press(&mut app, KeyCode::Char('e'));
        assert!(!app.folded_groups.contains(&build.start_line));
        assert!(app.log_line_is_visible(log.first_error().unwrap()));
        press(&mut app, KeyCode::Char('/'));
        for ch in "needle".chars() {
            press(&mut app, KeyCode::Char(ch));
        }
        press(&mut app, KeyCode::Enter);
        assert!(!app.errors_only);
        assert!(!app.folded_groups.contains(&test.start_line));
        assert!(app.log_line_is_visible(test.start_line + 2));
        assert!(app.folded_groups.contains(&empty.start_line));
        app.set_log(log.clone(), false);
        assert!(app.folded_groups.contains(&empty.start_line));
        app.select_job(1);
        assert!(app.folded_groups.is_empty());
        assert!(app.visible_log_indices().is_none());
    }

    #[test]
    fn drawer_preview_unfolds_and_escape_restores_the_original_source_line() {
        let mut app = demo();
        app.select_run(1);
        app.focus(PanelId::Logs);
        let text = format!(
            "error: first\n##[group]Test\n##[group]Suite\nerror: folded\n##[endgroup]\n##[endgroup]\n{}",
            "line\n".repeat(60)
        );
        app.set_log(Arc::new(LogIndex::from_text(text.clone())), false);
        app.jump_to_error(3);
        press(&mut app, KeyCode::Char('g'));
        press(&mut app, KeyCode::Char(']'));
        press(&mut app, KeyCode::Char(']'));
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('['));
        press(&mut app, KeyCode::Enter);
        let folds = HashSet::from([1, 2]);
        assert_eq!(app.folded_groups, folds);
        press(&mut app, KeyCode::Char('f'));
        app.focus(PanelId::Details);
        let anchor = app.log_line_at_offset();
        press(&mut app, KeyCode::Char('D'));
        assert!(!app.follow_log);
        assert!(app.folded_groups.is_empty());
        assert!(app.log_line_is_visible(3));
        press(&mut app, KeyCode::Char('x'));
        assert!(app.failure_banner_visible);
        assert!(app.failure_card_expanded);
        app.set_log(
            Arc::new(LogIndex::from_text(text + "background update\n")),
            false,
        );
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.log_line_at_offset(), anchor);
        assert_eq!(app.folded_groups, folds);
        assert!(!app.visible_log_indices().unwrap().contains(&3));
        assert!(app.follow_log);
        assert_eq!(app.focused, PanelId::Details);
        assert!(!app.failure_banner_visible);
        assert!(!app.failure_card_expanded);
        assert_eq!(app.active_error_index, 1);
    }

    #[test]
    fn drawer_card_toggle_preserves_the_preview_anchor() {
        let mut app = demo();
        app.select_run(1);
        press(&mut app, KeyCode::Char('D'));
        press(&mut app, KeyCode::Down);
        let anchor = app.log_line_at_offset();
        for expanded in [true, false] {
            press(&mut app, KeyCode::Char('x'));
            assert!(app.error_drawer_open);
            assert_eq!(app.failure_card_expanded, expanded);
            assert_eq!(app.log_line_at_offset(), anchor);
        }
    }

    #[test]
    fn demo_quick_switch_and_step_click_reveal_the_failed_integration_step() {
        let mut app = demo();
        app.select_run(1);
        let name = "Run integration tests";
        let job = app.selected_job;
        let step = app.jobs[job]
            .steps
            .iter()
            .position(|step| step.name == name)
            .unwrap();
        let error = app.log.first_error().unwrap();
        let group = app.log.group_containing(error).unwrap().start_line;
        assert_eq!(app.log.find_step_line(name), None);

        for click in [false, true] {
            app.focus(PanelId::Logs);
            press(&mut app, KeyCode::Char('g'));
            app.scroll_log_to(app.log_offset_for_line(group));
            press(&mut app, KeyCode::Enter);
            assert!(app.folded_groups.contains(&group));
            assert!(!app.failure_banner_visible);

            if click {
                let rect = app.panel_rect(PanelId::Jobs);
                let col = rect.x + 2;
                let row = (rect.y..rect.bottom())
                    .find(|&row| {
                        matches!(
                            ui::list_hit_at(PanelId::Jobs, rect, col, row, &app.ui_state()),
                            Some(ListHit::Step { job: hit_job, step: hit_step })
                                if (hit_job, hit_step) == (job, step)
                        )
                    })
                    .expect("failed step is visible in Jobs");
                left_click(&mut app, col, row);
            } else {
                press_with(&mut app, KeyCode::Char('k'), KeyModifiers::CONTROL);
                for ch in name.chars() {
                    press(&mut app, KeyCode::Char(ch));
                }
                press(&mut app, KeyCode::Enter);
                assert!(!app.quick_switch_open);
            }
            assert_eq!(app.focused, PanelId::Logs);
            assert_eq!(app.current_error, Some(error));
            assert_eq!(app.active_error_index, 0);
            assert!(app.failure_banner_visible);
            assert!(!app.folded_groups.contains(&group));
            assert!(app.log_line_is_visible(error));
            assert_eq!(
                app.status_message.as_deref(),
                Some("Jumped to failed step 'Run integration tests' (line 64210)")
            );
        }
    }

    #[test]
    fn unmatched_steps_use_the_group_at_their_index_when_present() {
        let mut app = demo();
        let job = app.selected_job;
        app.set_log(
            Arc::new(LogIndex::from_text(format!(
                "intro\n##[group]Prepare runner\n##[endgroup]\n{}",
                "line\n".repeat(40)
            ))),
            false,
        );
        app.jump_to_step(job, 0);
        assert_eq!(app.log_line_at_offset(), Some(1));
        assert_eq!(
            app.status_message.as_deref(),
            Some("Jumped to step 'Set up job' (line 2)")
        );
        app.jump_to_step(job, 1);
        assert_eq!(
            app.status_message.as_deref(),
            Some("No log output found for step 'Checkout repository'")
        );
        app.set_log(Arc::default(), false);
        app.jump_to_step(job, 0);
        assert_eq!(
            app.status_message.as_deref(),
            Some("No log output found for step 'Set up job'")
        );
    }

    #[test]
    fn quick_switch_filters_ranks_and_selects_only_jobs_and_steps() {
        use crate::types::RunStatus;

        let mut app = demo();
        let jobs = Arc::make_mut(&mut app.jobs);
        let step_shape = jobs[0].steps[0].clone();
        let fixtures = [
            (
                "Release",
                RunStatus::Completed,
                Some(Conclusion::Success),
                "Publish",
            ),
            ("Build macOS", RunStatus::InProgress, None, "Compile"),
            (
                "Build Linux",
                RunStatus::Completed,
                Some(Conclusion::Failure),
                "Unit Tests",
            ),
            (
                "Package",
                RunStatus::Completed,
                Some(Conclusion::Success),
                "Archive",
            ),
        ];
        for (job, (name, status, conclusion, step)) in jobs.iter_mut().zip(fixtures) {
            job.name = name.into();
            job.status = status;
            job.conclusion = conclusion;
            job.steps = vec![crate::types::JobStep {
                name: step.into(),
                status,
                conclusion,
                ..step_shape.clone()
            }];
        }
        let linux_id = jobs[2].id;
        app.cache_log(
            linux_id,
            IndexedLog::from_text(format!(
                "{}##[group]Unit Tests\nerror: failed\n##[endgroup]\n{}",
                "line\n".repeat(40),
                "line\n".repeat(40),
            )),
        );
        app.set_log(Arc::new(LogIndex::from_text("line\n".repeat(100))), false);
        let open = |app: &mut App| press_with(app, KeyCode::Char('k'), KeyModifiers::CONTROL);
        let type_query = |app: &mut App, query: &str| {
            for ch in query.chars() {
                press(app, KeyCode::Char(ch));
            }
        };

        for panel in PanelId::ALL {
            app.focus(panel);
            app.scroll_log_to(15);
            open(&mut app);
            assert!(app.ui_state().quick_switch_open);
            let ranked: Vec<_> = app
                .ui_state()
                .quick_switch_items
                .iter()
                .map(|item| (item.job_index, item.step_index))
                .collect();
            assert_eq!(
                ranked,
                [
                    (2, None),
                    (2, Some(0)),
                    (1, None),
                    (1, Some(0)),
                    (0, None),
                    (0, Some(0)),
                    (3, None),
                    (3, Some(0)),
                ]
            );
            press_with(&mut app, KeyCode::Char('n'), KeyModifiers::CONTROL);
            press(&mut app, KeyCode::Down);
            assert_eq!(app.ui_state().quick_switch_selected, 2);
            press_with(&mut app, KeyCode::Char('p'), KeyModifiers::CONTROL);
            press(&mut app, KeyCode::Up);
            assert_eq!(app.quick_switch_selected, 0);
            type_query(&mut app, "qquit");
            assert!(app.quick_switch_items.is_empty());
            press(&mut app, KeyCode::Enter);
            assert!(app.quick_switch_open);
            press(&mut app, KeyCode::Esc);
            assert!(!app.quick_switch_open);
            assert_eq!(app.focused, panel);
            assert_eq!(app.selected_job, 0);
            assert_eq!(app.log_scroll, 15);
        }

        open(&mut app);
        type_query(&mut app, "mAc");
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.selected_job, 1);
        assert_eq!(app.focused, PanelId::Jobs);
        open(&mut app);
        for _ in 0..9 {
            press(&mut app, KeyCode::Down);
        }
        assert_eq!(app.quick_switch_selected, 7);
        type_query(&mut app, "LiN uNiTx");
        assert!(app.quick_switch_items.is_empty());
        press(&mut app, KeyCode::Backspace);
        assert_eq!(app.quick_switch_selected, 0);
        assert_eq!(app.quick_switch_items.len(), 1);
        assert_eq!(app.quick_switch_items[0].step_index, Some(0));
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.selected_job, 2);
        assert_eq!(app.focused, PanelId::Logs);
        assert_eq!(app.log_line_at_offset(), Some(40));
        assert!(app.pending_step_jump.is_none());
    }

    #[test]
    fn quick_switch_waits_for_the_selected_github_log_and_ignores_stale_replies() {
        let now = fixed_time();
        let demo = DemoCluster::new(now);
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut app = App::new(
            Source::GitHub(GitHubRequests::new(tx)),
            DEMO_REPO.into(),
            now,
        );
        app.set_terminal_area(BENCH_AREA);
        app.apply_runs(demo.runs().to_vec());
        app.apply_jobs(demo.jobs_for_run(app.run_selection().unwrap().id).into());
        let initial = foreground_log(app.job_selection().unwrap());
        Arc::make_mut(&mut app.jobs)[1].steps[0].conclusion = Some(Conclusion::Failure);
        let name = app.jobs[1].steps[0].name.clone();
        press_with(&mut app, KeyCode::Char('k'), KeyModifiers::CONTROL);
        app.quick_switch_selected = app
            .quick_switch_items
            .iter()
            .position(|item| item.job_index == 1 && item.step_index == Some(0))
            .unwrap();
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.selected_job, 1);
        assert_eq!(app.focused, PanelId::Logs);
        assert!(app.log_loading);
        assert_eq!(
            app.pending_step_jump.as_ref().map(|step| (
                step.name.as_str(),
                step.index,
                step.failed
            )),
            Some((name.as_str(), 0, true))
        );

        for request in [initial, foreground_log(app.job_selection().unwrap())] {
            app.handle_app_event(AppEvent {
                result: FetchResult::Log(
                    request,
                    Ok(IndexedLog::from_text(format!(
                        "{}##[group]Prepare runner\nerror: failed\n##[endgroup]\n{}",
                        "before\n".repeat(31),
                        "after\n".repeat(40),
                    ))),
                ),
                rate_limit: RateLimit::default(),
                retry_at: None,
            });
            if request == initial {
                assert!(app.log_loading);
                assert_eq!(
                    app.pending_step_jump
                        .as_ref()
                        .map(|step| step.name.as_str()),
                    Some(name.as_str())
                );
            }
        }
        assert!(!app.log_loading);
        assert!(app.pending_step_jump.is_none());
        assert_eq!(app.current_error, Some(32));
        assert!(app.log_line_is_visible(32));
        assert_eq!(
            app.status_message,
            Some(format!("Jumped to failed step '{name}' (line 33)"))
        );
    }

    #[test]
    fn cached_jobs_evict_the_oldest_run_id() {
        let mut cache = BTreeMap::new();
        for id in (10..10 + JOBS_CACHE_SIZE as u64).rev() {
            assert_eq!(cache_jobs(&mut cache, id, Arc::default()), None);
        }
        assert_eq!(cache_jobs(&mut cache, 20, Arc::default()), None);
        assert_eq!(cache_jobs(&mut cache, 100, Arc::default()), Some(10));
        assert_eq!(cache_jobs(&mut cache, 9, Arc::default()), Some(9));
        assert_eq!(cache.len(), JOBS_CACHE_SIZE);
        assert_eq!(cache.first_key_value().unwrap().0, &11);
    }

    #[test]
    fn log_cache_accepts_exact_byte_budget_and_evicts_least_recently_used() {
        let mut app = demo();
        let id = app.job_selection().unwrap().id;
        let entry = |cache_bytes| IndexedLog {
            index: Arc::default(),
            cache_bytes,
        };
        app.cache_log(id, entry(LOG_CACHE_BYTES / 2));
        app.cache_log(1, entry(LOG_CACHE_BYTES / 2));
        assert_eq!(app.log_cache.len(), 2);
        app.request_log();
        app.cache_log(2, entry(1));
        assert_eq!(
            app.log_cache.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            [id, 2]
        );
        app.cache_log(id, entry(LOG_CACHE_BYTES + 1));
        assert_eq!(app.log_cache.len(), 1);
        assert_eq!(app.log_cache[0].0, 2);
        app.cache_log(3, entry(LOG_CACHE_BYTES));
        assert_eq!(app.log_cache.len(), 1);
        assert_eq!(app.log_cache[0].0, 3);
    }

    #[test]
    fn log_cache_budget_counts_group_entries_and_titles() {
        let text = "##[group]A log group with a longer title\n##[endgroup]\n".repeat(32);
        let plain = IndexedLog::from_text(
            text.replace("##[group]", "xx[group]")
                .into_boxed_str()
                .into_string(),
        );
        let grouped = IndexedLog::from_text(text.into_boxed_str().into_string());
        let groups = grouped.index.groups();
        assert_eq!(groups.len(), 32);
        assert!(plain.index.groups().is_empty());
        let group_bytes =
            size_of_val(groups) + groups.iter().map(|group| group.title.len()).sum::<usize>();
        assert!(grouped.cache_bytes >= plain.cache_bytes + group_bytes);

        let mut app = demo();
        app.cache_log(
            1,
            IndexedLog {
                index: Arc::default(),
                cache_bytes: LOG_CACHE_BYTES - plain.cache_bytes,
            },
        );
        app.cache_log(2, plain);
        assert_eq!(app.log_cache.len(), 2);
        app.cache_log(2, grouped);
        assert_eq!(app.log_cache.len(), 1);
        assert_eq!(app.log_cache[0].0, 2);
    }

    #[test]
    fn manual_refresh_replaces_cached_demo_log() {
        let mut app = demo();
        app.select_run(1);
        let previous = app.log.clone();
        let id = app.job_selection().unwrap().id;
        press(&mut app, KeyCode::Char('r'));
        assert!(!Arc::ptr_eq(&previous, &app.log));
        assert!(Arc::ptr_eq(
            &app.log,
            &app.log_cache
                .iter()
                .find(|(job_id, _)| *job_id == id)
                .unwrap()
                .1
                .index
        ));
    }

    #[test]
    fn jumps_across_errors_and_applied_search_matches() {
        let mut app = demo();
        app.select_run(1);
        press(&mut app, KeyCode::Char('g'));
        press(&mut app, KeyCode::Char('e'));
        let first_error = app.log.first_error().unwrap();
        assert_eq!(app.current_error, Some(first_error));
        app.focus(PanelId::Logs);
        press(&mut app, KeyCode::Down);
        assert!(app.ui_state().failure_banner_visible);

        press(&mut app, KeyCode::Char('n'));
        assert_eq!(app.current_error, Some(app.log.error_lines()[1]));
        assert_eq!(app.ui_state().active_error_index, 1);
        assert!(app.ui_state().failure_banner_visible);
        press(&mut app, KeyCode::Char('N'));
        assert_eq!(app.current_error, Some(first_error));
        assert_eq!(app.ui_state().active_error_index, 0);
        press(&mut app, KeyCode::Char('N'));
        assert_eq!(app.current_error, app.log.error_lines().last().copied());

        press(&mut app, KeyCode::Char('g'));
        press(&mut app, KeyCode::Char('/'));
        for ch in "case_642".chars() {
            press(&mut app, KeyCode::Char(ch));
        }
        assert!(app.ui_state().search_active);
        assert!(app.search_matches.is_empty());
        press(&mut app, KeyCode::Enter);
        assert!(!app.ui_state().search_active);
        assert!(app.search_matches.len() > 1);
        assert_eq!(app.current_search_match, Some(0));
        press(&mut app, KeyCode::Char('n'));
        assert_eq!(app.current_search_match, Some(1));
        press(&mut app, KeyCode::Char('N'));
        assert_eq!(app.current_search_match, Some(0));
        press(&mut app, KeyCode::Char('N'));
        assert_eq!(app.current_search_match, Some(app.search_matches.len() - 1));
        press(&mut app, KeyCode::Esc);
        assert!(app.search_query.is_empty());
        assert!(app.search_matches.is_empty());
        assert_eq!(app.current_search_match, None);

        press(&mut app, KeyCode::Char('/'));
        press(&mut app, KeyCode::Char('q'));
        press(&mut app, KeyCode::Esc);
        assert!(!app.search_editing);
        assert!(app.search_query.is_empty());
    }

    #[test]
    fn keyboard_focus_and_log_scrolling_respect_both_boundaries() {
        let mut app = demo();
        app.select_run(1);
        press(&mut app, KeyCode::Char('3'));
        assert_eq!(app.focused, PanelId::Logs);
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.focused, PanelId::Details);
        press(&mut app, KeyCode::BackTab);
        assert_eq!(app.focused, PanelId::Logs);

        press(&mut app, KeyCode::Char('g'));
        press(&mut app, KeyCode::PageUp);
        assert_eq!(app.log_scroll, 0);
        let page = app.log_viewport_height();
        press(&mut app, KeyCode::PageDown);
        assert_eq!(app.log_scroll, page);
        let page_up = app.log_viewport_height();
        assert!(!app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL)));
        assert_eq!(app.log_scroll, page.saturating_sub(page_up));
        press(&mut app, KeyCode::Char('g'));
        assert!(!app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL)));
        press(&mut app, KeyCode::Up);
        assert_eq!(app.log_scroll, page - 1);
        press(&mut app, KeyCode::Char('G'));
        assert_eq!(app.log_scroll, app.last_log_page());
        assert!(app.log_line_is_visible(app.log.line_count() - 1));

        press(&mut app, KeyCode::Right);
        assert_eq!(app.log_hscroll, 4);
        press(&mut app, KeyCode::Char('h'));
        press(&mut app, KeyCode::Left);
        assert_eq!(app.log_hscroll, 0);
        assert!(app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)));
        assert!(app.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE)));
    }

    #[test]
    fn zoom_toggles_by_key_and_title_click_with_modal_escape_priority() {
        let mut app = demo();
        let workspace = workspace_area(app.terminal_area);
        press(&mut app, KeyCode::Char('z'));
        assert_eq!(app.ui_state().zoomed, Some(PanelId::Runs));
        assert_eq!(app.panel_rect(PanelId::Runs), workspace);
        assert_eq!(app.panel_rect(PanelId::Logs), Rect::ZERO);
        press(&mut app, KeyCode::Char('z'));
        assert_eq!(app.zoomed, None);

        let click_title = |app: &mut App, rect: Rect| {
            left_click(app, rect.x + 2, rect.y);
            mouse(
                app,
                MouseEventKind::Up(MouseButton::Left),
                rect.x + 2,
                rect.y,
            );
        };
        let jobs = app.panel_rect(PanelId::Jobs);
        click_title(&mut app, jobs);
        app.last_title_click = Some((
            PanelId::Jobs,
            Instant::now() - TITLE_DOUBLE_CLICK - Duration::from_millis(1),
        ));
        click_title(&mut app, jobs);
        assert_eq!(app.zoomed, None);
        left_click(&mut app, jobs.x + 2, jobs.y);
        assert_eq!(app.zoomed, Some(PanelId::Jobs));
        assert!(app.drag.is_none());
        mouse(
            &mut app,
            MouseEventKind::Up(MouseButton::Left),
            jobs.x + 2,
            jobs.y,
        );
        click_title(&mut app, workspace);
        click_title(&mut app, workspace);
        assert_eq!(app.zoomed, None);

        press(&mut app, KeyCode::Char('z'));
        press(&mut app, KeyCode::Char('?'));
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.zoomed, Some(PanelId::Jobs));
        press(&mut app, KeyCode::Char('/'));
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.zoomed, Some(PanelId::Logs));
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.zoomed, None);

        let now = Instant::now();
        app.click_title(PanelId::Jobs, (jobs.x + 2, jobs.y), now);
        app.click_title(
            PanelId::Jobs,
            (jobs.x + 2, jobs.y),
            now + TITLE_DOUBLE_CLICK,
        );
        assert_eq!(app.zoomed, Some(PanelId::Jobs));
    }

    #[test]
    fn divider_drag_resizes_and_keyboard_resizes_both_axes() {
        let mut app = demo();
        let runs = app.panel_rect(PanelId::Runs);
        let jobs = app.panel_rect(PanelId::Jobs);
        let (col, row) = (runs.right(), runs.y + 2);
        left_click(&mut app, runs.x + 5, jobs.y);
        assert!(app.active_divider.is_none());
        assert_eq!(app.drag.unwrap().source, PanelId::Jobs);
        mouse(
            &mut app,
            MouseEventKind::Up(MouseButton::Left),
            runs.x + 5,
            jobs.y,
        );
        left_click(&mut app, col, row);
        assert!(app.ui_state().resize_active);
        assert!(app.drag.is_none());
        mouse(
            &mut app,
            MouseEventKind::Drag(MouseButton::Left),
            col + 12,
            row,
        );
        assert_eq!(app.panel_rect(PanelId::Runs).right(), col + 12);
        mouse(
            &mut app,
            MouseEventKind::Up(MouseButton::Left),
            col + 12,
            row,
        );
        assert!(!app.ui_state().resize_active);

        app.focus(PanelId::Runs);
        let resized = app.panel_rect(PanelId::Runs);
        press(&mut app, KeyCode::Char('z'));
        press(&mut app, KeyCode::Char('H'));
        assert_eq!(app.zoomed, None);
        assert!(app.panel_rect(PanelId::Runs).width < resized.width);
        press(&mut app, KeyCode::Char('L'));
        assert_eq!(app.panel_rect(PanelId::Runs).width, resized.width);
        press(&mut app, KeyCode::Char('J'));
        assert!(app.panel_rect(PanelId::Runs).height > resized.height);
        press(&mut app, KeyCode::Char('K'));
        assert_eq!(app.panel_rect(PanelId::Runs), resized);

        for cancel in [
            |app: &mut App| press(app, KeyCode::Esc),
            |app: &mut App| {
                press(app, KeyCode::Char('?'));
                press(app, KeyCode::Esc);
            },
            |app: &mut App| app.resize(BENCH_AREA.width, BENCH_AREA.height),
            |app: &mut App| mouse(app, MouseEventKind::Down(MouseButton::Right), 0, 0),
        ] {
            left_click(&mut app, resized.right(), row);
            assert!(app.active_divider.is_some());
            cancel(&mut app);
            assert!(app.active_divider.is_none());
            mouse(&mut app, MouseEventKind::Drag(MouseButton::Left), col, row);
            mouse(&mut app, MouseEventKind::Up(MouseButton::Left), col, row);
            assert_eq!(app.panel_rect(PanelId::Runs), resized);
        }
    }

    #[test]
    fn filters_error_context_and_recalculates_scroll_on_new_logs() {
        let mut app = demo();
        app.resize(120, 8);
        app.set_log(
            Arc::new(LogIndex::from_text(format!(
                "{}error: mid-log\n{}",
                "line\n".repeat(10),
                "line\n".repeat(20),
            ))),
            false,
        );
        press(&mut app, KeyCode::Char('G'));
        press(&mut app, KeyCode::Char('E'));
        assert!(app.ui_state().errors_only);
        assert_eq!(
            app.ui_state().visible_log_indices,
            Some(&[7, 8, 9, 10, 11, 12, 13][..])
        );
        assert_eq!(app.log_scroll, 7 - app.log_viewport_height());

        app.set_log(
            Arc::new(LogIndex::from_text("error: at start\nline".into())),
            false,
        );
        assert_eq!(app.ui_state().visible_log_indices, Some(&[0, 1][..]));
        assert_eq!(app.log_scroll, 0);
        app.set_log(Arc::new(LogIndex::from_text("no errors".into())), false);
        assert_eq!(app.ui_state().visible_log_indices, Some(&[][..]));
        app.resize(0, 0);
        press(&mut app, KeyCode::Char('G'));
        assert_eq!(app.log_scroll, 0);
        press(&mut app, KeyCode::Char('E'));
        assert_eq!(app.ui_state().visible_log_indices, None);
    }

    #[test]
    fn error_jump_keeps_the_error_visible_after_wrapped_context() {
        let mut app = demo();
        app.resize(20, 12);
        app.set_zoom(Some(PanelId::Logs));
        let logs = app.panel_rect(PanelId::Logs);
        let height = app.log_viewport_height();
        // A 20-column panel leaves 11 text columns for a log with 22 source lines.
        let text_width = 11;
        let mut terminal = Terminal::new(TestBackend::new(20, 12)).unwrap();

        for (wrap, filtered, context_rows, start) in [
            (false, false, height, 0),
            (true, false, height, 1),
            (true, true, height, 1),
            (true, false, height - 1, 0),
            (true, true, height - 1, 0),
            (true, true, 0, 0),
        ] {
            app.log_wrap = wrap;
            app.errors_only = filtered;
            app.set_log(
                Arc::new(LogIndex::from_text(format!(
                    "{}\nerror: hit\n{}",
                    "x".repeat(text_width * context_rows),
                    "tail\n".repeat(20),
                ))),
                false,
            );
            press(&mut app, KeyCode::Char('e'));
            assert_eq!(app.log_line_at_offset(), Some(start));
            terminal
                .draw(|frame| ui::render(frame, &app.ui_state()))
                .unwrap();
            let buffer = terminal.backend().buffer();
            assert!((logs.y + 1..logs.bottom() - 1).any(|y| {
                (logs.x + 1..logs.right() - 1)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
                    .contains("error: hit")
            }));
        }

        app.resize(0, 0);
        press(&mut app, KeyCode::Char('e'));
        assert_eq!(app.current_error, Some(1));
        assert_eq!(app.log_line_at_offset(), Some(1));
    }

    #[test]
    fn log_wrap_timestamps_and_follow_track_the_viewport() {
        let mut app = demo();
        app.focus(PanelId::Logs);
        app.set_log(Arc::new(LogIndex::from_text("line\n".repeat(100))), false);
        press(&mut app, KeyCode::Char('l'));
        assert!(app.log_hscroll > 0);
        press(&mut app, KeyCode::Char('w'));
        assert!(app.ui_state().log_wrap);
        press(&mut app, KeyCode::Right);
        assert_eq!(app.log_hscroll, 0);
        press(&mut app, KeyCode::Char('w'));
        assert!(!app.ui_state().log_wrap);
        press(&mut app, KeyCode::Char('t'));
        assert!(app.ui_state().show_timestamps);
        press(&mut app, KeyCode::Char('t'));
        assert!(!app.ui_state().show_timestamps);

        let end = app.last_log_page();
        for key in [
            KeyCode::Char('k'),
            KeyCode::Up,
            KeyCode::PageUp,
            KeyCode::Char('g'),
        ] {
            press(&mut app, KeyCode::Char('f'));
            assert!(app.ui_state().follow_log);
            assert_eq!(app.log_scroll, end);
            press(&mut app, key);
            assert!(!app.follow_log);
            assert!(app.log_scroll < end);
        }
        press(&mut app, KeyCode::Char('f'));
        assert!(!app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL)));
        assert!(!app.follow_log);
        press(&mut app, KeyCode::Char('f'));
        let logs = app.panel_rect(PanelId::Logs);
        mouse(&mut app, MouseEventKind::ScrollUp, logs.x + 2, logs.y + 1);
        assert!(!app.follow_log);
        assert_eq!(app.log_scroll, end - 3);

        press(&mut app, KeyCode::Char('f'));
        app.set_log(Arc::new(LogIndex::from_text("line\n".repeat(200))), true);
        assert_eq!(app.log_scroll, 200 - app.log_viewport_height());
        app.set_log(
            Arc::new(LogIndex::from_text(
                "line\n".repeat(app.log_viewport_height()),
            )),
            false,
        );
        assert_eq!(app.log_scroll, 0);
        press(&mut app, KeyCode::Up);
        assert!(!app.follow_log);
    }

    #[test]
    fn clicking_an_expanded_step_jumps_to_its_log_and_exits_follow() {
        let mut app = demo();
        let name = app.jobs[0].steps[0].name.clone();
        let line = 33;
        let target = format!(
            "{}##[group]{name}\n{}",
            "line\n".repeat(line),
            "tail\n".repeat(50)
        );
        app.set_log(Arc::new(LogIndex::from_text(target)), false);
        press(&mut app, KeyCode::Char('f'));
        press(&mut app, KeyCode::Char('E'));
        let jobs = app.panel_rect(PanelId::Jobs);
        let x = jobs.x + 2;
        let step_row = (jobs.y..jobs.bottom())
            .find(|&y| {
                ui::list_hit_at(PanelId::Jobs, jobs, x, y, &app.ui_state())
                    == Some(ListHit::Step { job: 0, step: 0 })
            })
            .unwrap();
        left_click(&mut app, x, step_row);
        assert_eq!(app.focused, PanelId::Logs);
        assert!(!app.follow_log);
        assert!(!app.errors_only);
        assert_eq!(app.log_scroll, line);
        assert_eq!(
            app.status_message,
            Some(format!("Jumped to step '{name}' (line {})", line + 1))
        );

        press(&mut app, KeyCode::Enter);
        assert!(app.folded_groups.contains(&line));
        left_click(&mut app, x, step_row);
        assert!(!app.folded_groups.contains(&line));
        assert_eq!(app.log_line_at_offset(), Some(line));

        app.set_log(Arc::default(), false);
        left_click(&mut app, x, step_row);
        assert_eq!(app.focused, PanelId::Jobs);
        assert_eq!(
            app.status_message,
            Some(format!("No log output found for step '{name}'"))
        );
    }

    #[test]
    fn follow_displays_the_tail_with_wrapped_lines_and_filter_gaps() {
        let mut app = demo();
        app.resize(80, 15);
        app.focus(PanelId::Logs);
        let text = format!(
            "error: early\n{}{}error: tail\nTAIL-LAST",
            "long wrapped line ".repeat(12) + "\n",
            "hidden\n".repeat(20),
        );
        app.set_log(Arc::new(LogIndex::from_text(text)), false);
        press(&mut app, KeyCode::Char('E'));
        press(&mut app, KeyCode::Char('w'));
        press(&mut app, KeyCode::Char('f'));
        assert!(app.log_scroll > 0);

        let mut terminal = Terminal::new(TestBackend::new(80, 15)).unwrap();
        let logs = app.panel_rect(PanelId::Logs);
        let mut tail_is_visible = |app: &App| {
            terminal
                .draw(|frame| ui::render(frame, &app.ui_state()))
                .unwrap();
            let buffer = terminal.backend().buffer();
            (logs.y..logs.bottom()).any(|y| {
                (logs.x..logs.right())
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
                    .contains("TAIL-LAST")
            })
        };
        assert!(tail_is_visible(&app));

        press(&mut app, KeyCode::Char('E'));
        app.set_log(
            Arc::new(LogIndex::from_text(format!(
                "{} TAIL-LAST",
                "long wrapped line ".repeat(40)
            ))),
            false,
        );
        assert_eq!(app.log_scroll, 0);
        assert!(tail_is_visible(&app));
        press(&mut app, KeyCode::Up);
        assert!(!app.follow_log);
        assert!(!tail_is_visible(&app));
    }

    #[test]
    fn clipboard_prefers_error_then_match_then_current_line_or_url() {
        let mut app = demo();
        app.set_log(
            Arc::new(LogIndex::from_text("setup\nerror: first\nprocess".into())),
            false,
        );
        assert_eq!(app.clipboard_text().as_deref(), Some("error: first"));
        app.set_log(
            Arc::new(LogIndex::from_text("setup\nprocess".into())),
            false,
        );
        assert_eq!(app.clipboard_text().as_deref(), Some("setup"));
        app.search_query = "process".into();
        app.index_search(true, None);
        assert_eq!(app.clipboard_text().as_deref(), Some("process"));
        app.set_log(Arc::default(), false);
        assert_eq!(app.clipboard_text().as_deref(), app.selected_url());
        assert_eq!(
            app.selected_url(),
            Some(app.jobs[app.selected_job].html_url.as_str())
        );
        app.jobs = Arc::default();
        assert_eq!(
            app.clipboard_text().as_deref(),
            Some(app.runs[app.selected_run].html_url.as_str())
        );
    }

    #[test]
    fn encodes_osc52_and_validates_browser_url_schemes() {
        for (plain, encoded) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("🦀", "8J+mgA=="),
        ] {
            assert_eq!(
                encode_osc52(plain),
                (format!("\x1b]52;c;{encoded}\x07"), false)
            );
        }
        for url in [
            "https://github.com/o/r?a=1&b=2",
            "http://example.test/#fragment",
        ] {
            assert_eq!(
                browser_url(url).as_ref().map(reqwest::Url::as_str),
                Some(url)
            );
        }
        for url in [
            "https://",
            "https:/// ",
            "file:///tmp/foo",
            "javascript:alert(1)",
            "//example.test",
            " http://example.test",
        ] {
            assert!(browser_url(url).is_none(), "{url}");
        }
    }

    #[test]
    fn caps_osc52_payload_at_a_utf8_boundary() {
        let prefix = "a".repeat(MAX_OSC52_BYTES - 1);
        let (sequence, truncated) = encode_osc52(&format!("{prefix}🦀"));
        assert!(truncated);
        assert_eq!((sequence, false), encode_osc52(&prefix));

        let exact = "🦀".repeat(MAX_OSC52_BYTES / '🦀'.len_utf8());
        let (sequence, truncated) = encode_osc52(&exact);
        assert!(!truncated);
        assert_eq!(sequence.len(), 8 + MAX_OSC52_BYTES.div_ceil(3) * 4);
        assert_eq!(encode_osc52(&format!("{exact}x")), (sequence, true));
    }

    #[test]
    fn shows_layout_save_failures_after_keyboard_and_divider_changes() {
        let mut app = demo();
        app.layout_path = Some(std::env::current_exe().unwrap().join("layout.json"));
        press(&mut app, KeyCode::Char('R'));
        assert!(
            app.status_message
                .as_deref()
                .unwrap()
                .starts_with("Could not save layout")
        );

        app.set_status(None);
        let runs = app.panel_rect(PanelId::Runs);
        let (column, row) = (runs.right(), runs.y + runs.height / 2);
        left_click(&mut app, column, row);
        assert!(app.active_divider.is_some());
        mouse(&mut app, MouseEventKind::Up(MouseButton::Left), column, row);
        assert!(
            app.status_message
                .as_deref()
                .unwrap()
                .starts_with("Could not save layout")
        );
    }

    #[test]
    fn docks_runs_on_right_edge_of_logs_with_all_panels_preserved() {
        let mut app = demo();
        let ws = workspace_area(app.terminal_area);
        let before = app.layout.compute_rects(ws);
        let runs = app.panel_rect(PanelId::Runs);
        let logs = app.panel_rect(PanelId::Logs);

        left_click(&mut app, runs.x + 3, runs.y);
        assert_eq!(app.drag.unwrap().source, PanelId::Runs);
        let (x, y) = (logs.right() - 1, logs.y + logs.height / 2);
        mouse(&mut app, MouseEventKind::Drag(MouseButton::Left), logs.x, y);
        assert_eq!(
            app.drag.unwrap().hover_target,
            Some((PanelId::Logs, DropZone::Left))
        );
        mouse(&mut app, MouseEventKind::Up(MouseButton::Left), x, y);
        assert!(app.drag.is_none());
        assert_ne!(app.layout.compute_rects(ws), before);

        let panels = app.layout.panels();
        assert_eq!(panels.len(), 4);
        assert!(PanelId::ALL.iter().all(|panel| panels.contains(panel)));
        assert_eq!(
            app.panel_rect(PanelId::Logs).right(),
            app.panel_rect(PanelId::Runs).x
        );
        assert_eq!(app.status_message.as_deref(), Some("Moved Workflow Runs"));
    }

    #[test]
    fn interrupted_drag_never_docks_on_a_later_mouse_up() {
        let mut app = demo();
        let runs = app.panel_rect(PanelId::Runs);
        let logs = app.panel_rect(PanelId::Logs);
        let (x, y) = (logs.right() - 1, logs.y + logs.height / 2);
        let before = app.layout.compute_rects(workspace_area(app.terminal_area));
        let start_drag = |app: &mut App| {
            left_click(app, runs.x + 3, runs.y);
            mouse(app, MouseEventKind::Drag(MouseButton::Left), x, y);
            assert!(app.drag.unwrap().hover_target.is_some());
        };
        let assert_cancelled = |app: &mut App| {
            assert!(app.drag.is_none());
            mouse(app, MouseEventKind::Up(MouseButton::Left), x, y);
            assert_eq!(
                app.layout.compute_rects(workspace_area(app.terminal_area)),
                before
            );
        };

        start_drag(&mut app);
        press(&mut app, KeyCode::Char('?'));
        press(&mut app, KeyCode::Char('?'));
        assert_cancelled(&mut app);

        start_drag(&mut app);
        app.resize(BENCH_AREA.width, BENCH_AREA.height);
        assert_cancelled(&mut app);

        start_drag(&mut app);
        press(&mut app, KeyCode::Char('/'));
        press(&mut app, KeyCode::Esc);
        assert_cancelled(&mut app);

        for event in [
            MouseEventKind::Down(MouseButton::Right),
            MouseEventKind::Drag(MouseButton::Middle),
            MouseEventKind::Up(MouseButton::Right),
        ] {
            start_drag(&mut app);
            mouse(&mut app, event, x, y);
            assert_cancelled(&mut app);
        }

        // A release outside the workspace must ignore any earlier valid target.
        start_drag(&mut app);
        mouse(&mut app, MouseEventKind::Up(MouseButton::Left), 0, 0);
        assert_cancelled(&mut app);
    }

    #[test]
    fn mouse_selects_rendered_rows_without_selecting_expanded_steps() {
        let mut app = demo();
        let runs = app.panel_rect(PanelId::Runs);
        left_click(&mut app, runs.x + 2, runs.y + 4);
        assert_eq!(app.selected_run, 1);
        assert_eq!(app.jobs[0].name, "integration-tests");
        left_click(&mut app, runs.x + 2, runs.y + 1);
        assert_eq!(app.selected_run, 0);

        let jobs = app.panel_rect(PanelId::Jobs);
        let column = jobs.x + 2;
        let row_of = |app: &App, hit| {
            (jobs.y..jobs.bottom())
                .find(|&row| {
                    ui::list_hit_at(PanelId::Jobs, jobs, column, row, &app.ui_state()) == Some(hit)
                })
                .unwrap()
        };
        let step_row = row_of(&app, ListHit::Step { job: 0, step: 0 });
        left_click(&mut app, column, step_row);
        assert_eq!(app.selected_job, 0);
        let job_row = row_of(&app, ListHit::Job(1));
        left_click(&mut app, column, job_row);
        assert_eq!(app.selected_job, 1);
        assert_eq!(app.focused, PanelId::Jobs);
        assert!(app.jobs[1].is_active());

        press(&mut app, KeyCode::Char('?'));
        left_click(&mut app, runs.x + 2, runs.y);
        assert!(!app.show_help);
        assert!(app.drag.is_none());
    }

    #[test]
    fn mouse_wheel_clamps_with_full_exact_fit_and_empty_log_pages() {
        let mut app = demo();
        app.select_run(1);
        let logs = app.panel_rect(PanelId::Logs);
        let (x, y) = (logs.x + 2, logs.y + 1);

        app.scroll_log_to(1);
        mouse(&mut app, MouseEventKind::ScrollUp, x, y);
        assert_eq!(app.log_scroll, 0);
        app.dirty = false;
        mouse(&mut app, MouseEventKind::ScrollUp, x, y);
        assert!(!app.dirty);
        mouse(&mut app, MouseEventKind::ScrollDown, x, y);
        assert_eq!(app.log_scroll, 3);
        assert_eq!(app.focused, PanelId::Runs);

        let last_page = app.log.line_count() - app.log_viewport_height();
        app.scroll_log_to(last_page - 1);
        mouse(&mut app, MouseEventKind::ScrollDown, x, y);
        assert_eq!(app.log_scroll, last_page);

        app.set_log(
            Arc::new(LogIndex::from_text(
                "content\n".repeat(app.log_viewport_height()),
            )),
            false,
        );
        mouse(&mut app, MouseEventKind::ScrollDown, x, y);
        assert_eq!(app.log_scroll, 0);
        app.set_log(Arc::default(), false);
        mouse(&mut app, MouseEventKind::ScrollDown, x, y);
        assert_eq!(app.log_scroll, 0);

        app.set_terminal_area(Rect::ZERO);
        assert_eq!(app.log_viewport_height(), 0);
        mouse(&mut app, MouseEventKind::ScrollDown, 0, 0);
        assert_eq!(app.log_scroll, 0);
    }

    #[tokio::test]
    async fn demo_becomes_idle_at_completion_and_disarms_timers() {
        let mut app = demo();
        let mut tick = None;
        let mut poll_at = None;
        let poll_interval = Duration::from_secs(5);
        let end = app.runs[0].run_started_at.unwrap() + chrono::Duration::seconds(360);
        app.select_run(1);
        app.spinner_frame = usize::MAX;
        app.tick(end - chrono::Duration::seconds(1));
        assert!(app.has_active_work());
        assert!(!app.idle_mode);
        assert_eq!(app.ui_state().spinner_frame, 0);
        update_timers(&app, &mut tick, &mut poll_at, poll_interval);
        assert!(tick.is_some());
        assert!(poll_at.is_none());
        app.tick(end);
        assert!(!app.has_active_work());
        assert!(app.idle_mode);
        let frame = app.spinner_frame;
        app.tick(end + chrono::Duration::seconds(1));
        assert_eq!(app.spinner_frame, frame);
        update_timers(&app, &mut tick, &mut poll_at, poll_interval);
        assert!(tick.is_none());
        assert!(poll_at.is_none());
        assert!(wait_for_tick(&mut tick).now_or_never().is_none());
        assert!(wait_for_poll(poll_at).now_or_never().is_none());
        assert!(receive_reply(&mut None).now_or_never().is_none());
    }

    #[test]
    fn github_keeps_current_generation_and_counts_queued_or_in_flight_work() {
        fn send_result(app: &mut App, result: FetchResult) {
            app.handle_app_event(AppEvent {
                result,
                rate_limit: RateLimit::default(),
                retry_at: None,
            });
        }
        fn dispatch(app: &mut App, rx: &mut mpsc::UnboundedReceiver<Fetch>) -> Fetch {
            let Source::GitHub(requests) = &mut app.source else {
                unreachable!()
            };
            requests.dispatch().unwrap();
            rx.try_recv().unwrap()
        }

        let now = fixed_time();
        let demo = DemoCluster::new(now);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut app = App::new(
            Source::GitHub(GitHubRequests::new(tx)),
            DEMO_REPO.into(),
            now,
        );
        app.set_terminal_area(BENCH_AREA);
        assert!(app.has_active_work());
        assert_eq!(dispatch(&mut app, &mut rx), Fetch::Runs);
        let runs = vec![demo.runs()[1].clone(), demo.runs()[2].clone()];
        send_result(&mut app, FetchResult::Runs(Ok(Some(runs))));
        let stale_run = app.run_selection().unwrap();
        assert_eq!(dispatch(&mut app, &mut rx), Fetch::Jobs(stale_run));

        app.select_run(1);
        app.select_run(0);
        let selected_run = app.run_selection().unwrap();
        assert_eq!(stale_run.id, selected_run.id);
        assert_ne!(stale_run.generation, selected_run.generation);
        let failed_jobs: Arc<[Job]> = demo.jobs_for_run(stale_run.id).into();
        send_result(
            &mut app,
            FetchResult::Jobs(stale_run, Ok(failed_jobs.clone())),
        );
        assert!(app.jobs.is_empty());
        assert!(app.has_active_work());
        assert_eq!(dispatch(&mut app, &mut rx), Fetch::Jobs(selected_run));

        let mut sibling = failed_jobs[0].clone();
        sibling.id += 1;
        send_result(
            &mut app,
            FetchResult::Jobs(
                selected_run,
                Ok(vec![failed_jobs[0].clone(), sibling].into()),
            ),
        );
        let stale_job = foreground_log(app.job_selection().unwrap());
        assert_eq!(dispatch(&mut app, &mut rx), Fetch::Log(stale_job));
        app.select_job(1);
        app.select_job(0);
        let selected_job = foreground_log(app.job_selection().unwrap());
        assert_eq!(stale_job.job.id, selected_job.job.id);
        assert_ne!(stale_job.job.generation, selected_job.job.generation);
        send_result(
            &mut app,
            FetchResult::Log(stale_job, Err(anyhow::anyhow!("stale error"))),
        );
        assert!(app.log.is_empty());
        assert!(app.log_loading);
        assert!(app.error_banner.is_none());
        assert_eq!(dispatch(&mut app, &mut rx), Fetch::Log(selected_job));
        assert!(app.has_active_work());

        // The first error is within the three-line context and the whole log fits on one page.
        let log = IndexedLog::from_text("setup\nerror: failure\n".into());
        send_result(&mut app, FetchResult::Log(selected_job, Ok(log.clone())));
        assert!(!app.log_loading);
        assert!(Arc::ptr_eq(&app.log, &log.index));
        assert_eq!(app.log_scroll, 0);
        assert_eq!(app.current_error, Some(1));
        assert!(app.idle_mode);
        assert!(!app.has_active_work());
    }

    #[test]
    fn manual_refresh_downloads_active_and_failed_final_logs_and_discards_older_reply() {
        let now = fixed_time();
        let demo = DemoCluster::new(now);
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut app = App::new(
            Source::GitHub(GitHubRequests::new(tx)),
            DEMO_REPO.into(),
            now,
        );
        app.apply_runs(demo.runs().to_vec());
        app.apply_jobs(demo.jobs_for_run(app.run_selection().unwrap().id).into());
        app.select_job(app.jobs.iter().position(Job::is_active).unwrap());
        let active = foreground_log(app.job_selection().unwrap());
        let partial = IndexedLog::from_text("partially downloaded log".into());
        app.set_log(partial.index.clone(), false);
        let Source::GitHub(requests) = &mut app.source else {
            unreachable!()
        };
        requests.in_flight = Some(Fetch::Log(active));

        press(&mut app, KeyCode::Char('r'));
        let refreshed = foreground_log(app.job_selection().unwrap());
        assert_ne!(refreshed, active);
        assert!(app.log_loading);
        assert!(Arc::ptr_eq(&app.log, &partial.index));
        app.handle_app_event(AppEvent {
            result: FetchResult::Log(active, Ok(IndexedLog::from_text("obsolete".into()))),
            rate_limit: RateLimit::default(),
            retry_at: None,
        });
        assert!(Arc::ptr_eq(&app.log, &partial.index));
        assert!(matches!(&app.source, Source::GitHub(requests) if requests.log == Some(refreshed)));

        app.select_run(1);
        app.apply_jobs(demo.jobs_for_run(app.run_selection().unwrap().id).into());
        let failed = app.job_selection().unwrap();
        assert!(app.jobs[app.selected_job].is_failed());
        app.set_log(partial.index.clone(), false);
        app.handle_app_event(AppEvent {
            result: FetchResult::Log(
                foreground_log(failed),
                Err(anyhow::anyhow!("final log unavailable")),
            ),
            rate_limit: RateLimit::default(),
            retry_at: None,
        });
        app.cache_log(failed.id, partial);
        press(&mut app, KeyCode::Char('r'));
        assert!(app.log_loading);
        assert!(!app.log_cache.iter().any(|(id, _)| *id == failed.id));
        assert!(
            matches!(&app.source, Source::GitHub(requests) if requests.log == app.job_selection().map(foreground_log))
        );
    }

    #[tokio::test]
    async fn periodic_log_refresh_preserves_scroll_and_deduplicates_requests() {
        let now = fixed_time();
        let demo = DemoCluster::new(now);
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut app = App::new(
            Source::GitHub(GitHubRequests::new(tx)),
            DEMO_REPO.into(),
            now,
        );
        app.set_terminal_area(BENCH_AREA);
        app.apply_runs(demo.runs().to_vec());
        app.apply_jobs(demo.jobs_for_run(app.run_selection().unwrap().id).into());
        app.select_job(app.jobs.iter().position(Job::is_active).unwrap());
        let job = app.job_selection().unwrap();
        let mut tick = None;
        let mut poll_at = None;
        let poll_interval = Duration::from_secs(5);
        update_timers(&app, &mut tick, &mut poll_at, poll_interval);
        assert!(tick.is_some() && poll_at.is_some());

        app.poll_github();
        assert!(
            matches!(&app.source, Source::GitHub(requests) if requests.log == Some(foreground_log(job)))
        );
        let Source::GitHub(requests) = &mut app.source else {
            unreachable!()
        };
        requests.log = None;
        requests.in_flight = Some(Fetch::Log(foreground_log(job)));
        app.poll_github();
        assert!(matches!(&app.source, Source::GitHub(requests) if requests.log.is_none()));
        app.handle_app_event(AppEvent {
            result: FetchResult::Log(
                foreground_log(job),
                Ok(IndexedLog::from_text("line\n".repeat(90))),
            ),
            rate_limit: RateLimit::default(),
            retry_at: None,
        });
        app.scroll_log_to(20);

        let background = LogRequest {
            job,
            background: true,
        };
        for (follow, line_count) in [(false, 100), (true, 110)] {
            app.set_follow_log(follow);
            app.poll_github();
            let Source::GitHub(requests) = &mut app.source else {
                unreachable!()
            };
            assert!(requests.runs);
            assert_eq!(requests.log.take(), Some(background));
            requests.in_flight = Some(Fetch::Log(background));
            assert!(!app.log_loading);
            app.handle_app_event(AppEvent {
                result: FetchResult::Log(
                    background,
                    Ok(IndexedLog::from_text("line\n".repeat(line_count))),
                ),
                rate_limit: RateLimit::default(),
                retry_at: None,
            });
            assert_eq!(app.log.line_count(), line_count);
            assert_eq!(
                app.log_scroll,
                if follow {
                    line_count - app.log_viewport_height()
                } else {
                    20
                }
            );
        }

        let Source::GitHub(requests) = &mut app.source else {
            unreachable!()
        };
        requests.runs = false;
        requests.jobs = None;
        app.runs.clear();
        app.jobs = Arc::default();
        app.update_idle_mode();
        update_timers(&app, &mut tick, &mut poll_at, poll_interval);
        assert!(app.idle_mode);
        assert!(tick.is_none() && poll_at.is_none());
    }

    #[test]
    fn cooldown_defers_queued_requests_and_periodic_polling_until_the_deadline() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut app = App::new(
            Source::GitHub(GitHubRequests::new(tx)),
            DEMO_REPO.into(),
            fixed_time(),
        );
        let start = TokioInstant::now();
        let due = start + Duration::from_secs(5);
        let until = start + Duration::from_secs(30);
        app.handle_app_event(AppEvent {
            result: FetchResult::Runs(Err(anyhow::anyhow!("HTTP 429"))),
            rate_limit: RateLimit::default(),
            retry_at: Some(until),
        });
        assert!(
            app.ui_state()
                .error_banner
                .unwrap()
                .contains("GitHub API cooldown")
        );
        assert_eq!(poll_deadline(Some(due), Some(until)), Some(until));
        assert_eq!(poll_deadline(Some(until), Some(due)), Some(until));
        assert_eq!(poll_deadline(None, Some(until)), None);
        let Source::GitHub(requests) = &mut app.source else {
            unreachable!()
        };
        assert!(!requests.expire_backoff(until - Duration::from_nanos(1)));
        requests.dispatch().unwrap();
        assert!(rx.try_recv().is_err());
        assert!(requests.expire_backoff(until));
        requests.dispatch().unwrap();
        assert_eq!(rx.try_recv().unwrap(), Fetch::Runs);
        assert!(!app.ui_state().error_banner.unwrap().contains("cooldown"));
    }

    #[tokio::test]
    async fn cooldown_without_live_activity_does_not_redraw_on_tick() {
        let (tx, _rx) = mpsc::unbounded_channel();
        let now = fixed_time();
        let mut app = App::new(
            Source::GitHub(GitHubRequests::new(tx)),
            DEMO_REPO.into(),
            now,
        );
        let poll_interval = Duration::from_secs(5);
        app.handle_app_event(AppEvent {
            result: FetchResult::Runs(Err(anyhow::anyhow!("HTTP 429"))),
            rate_limit: RateLimit::default(),
            retry_at: Some(TokioInstant::now() + Duration::from_secs(30)),
        });
        assert!(app.has_active_work());
        assert!(!app.has_live_activity());
        app.spinner_frame = 7;
        app.dirty = false;
        app.tick(now + chrono::Duration::seconds(1));
        assert_eq!(app.spinner_frame, 7);
        assert!(!app.dirty);

        let mut tick = Some(time::interval(Duration::from_secs(1)));
        let mut poll_at = None;
        update_timers(&app, &mut tick, &mut poll_at, poll_interval);
        assert!(tick.is_none() && poll_at.is_none());

        app.log_loading = true;
        update_timers(&app, &mut tick, &mut poll_at, poll_interval);
        assert!(tick.is_some() && poll_at.is_none());
        app.tick(now + chrono::Duration::seconds(2));
        assert_eq!(app.spinner_frame, 8);
        assert!(app.dirty);
    }

    #[test]
    fn log_refresh_preserves_search_selection_by_source_line() {
        let mut app = demo();
        app.search_query = "hit".into();
        let log = |text: &str| Arc::new(LogIndex::from_text(text.into()));
        app.set_log(log("hit\nsetup\nhit\nhit"), false);
        press(&mut app, KeyCode::Char('n'));
        press(&mut app, KeyCode::Char('n'));
        assert_eq!(app.current_search_match, Some(1));

        app.set_log(log("setup\nsetup\nhit\nhit"), false);
        assert_eq!(app.search_matches, [2, 3]);
        assert_eq!(app.current_search_match, Some(0));

        app.set_log(log("hit\nsetup\nsetup\nhit\nhit"), false);
        assert_eq!(app.search_matches, [0, 3, 4]);
        assert_eq!(app.current_search_match, Some(1));

        app.set_log(log("hit\nsetup"), false);
        assert_eq!(app.search_matches, [0]);
        assert_eq!(app.current_search_match, None);
        app.set_log(Arc::default(), false);
        assert!(app.search_matches.is_empty());
        assert_eq!(app.current_search_match, None);
    }

    #[tokio::test]
    async fn overlapping_log_refreshes_keep_the_search_selection_until_the_latest_result() {
        let mut app = demo();
        app.search_query = "hit".into();
        app.set_log(
            Arc::new(LogIndex::from_text("hit\nsetup\nhit".into())),
            false,
        );
        press(&mut app, KeyCode::Char('n'));
        press(&mut app, KeyCode::Char('n'));
        assert_eq!(app.current_search_match, Some(1));

        let tail = "tail\n".repeat(BLOCKING_SEARCH_THRESHOLD);
        app.set_log(
            Arc::new(LogIndex::from_text(format!("setup\nhit\n{tail}"))),
            false,
        );
        app.set_log(
            Arc::new(LogIndex::from_text(format!("setup\nsetup\nhit\n{tail}"))),
            false,
        );
        let stale = app.search_task.take().unwrap().await.unwrap();
        app.apply_search_result(stale);
        assert_eq!(app.current_search_match, None);
        app.start_pending_search();
        let latest = app.search_task.take().unwrap().await.unwrap();
        app.apply_search_result(latest);
        assert_eq!(app.search_matches, [2]);
        assert_eq!(app.current_search_match, Some(0));
    }

    #[tokio::test]
    async fn large_search_ignores_stale_results_and_keeps_the_latest_query() {
        let mut app = demo();
        app.search_query = "exact".into();
        app.set_log(
            Arc::new(LogIndex::from_text(
                "exact\n".repeat(BLOCKING_SEARCH_THRESHOLD),
            )),
            false,
        );
        assert!(app.search_task.is_none());
        assert_eq!(app.search_matches.len(), BLOCKING_SEARCH_THRESHOLD);

        app.search_query = "old".into();
        app.set_log(
            Arc::new(LogIndex::from_text(
                "old\n".repeat(BLOCKING_SEARCH_THRESHOLD + 1),
            )),
            false,
        );
        assert!(app.search_matches.is_empty());
        assert!(app.search_task.is_some());
        press(&mut app, KeyCode::Esc);
        app.search_query = "latest".into();
        app.set_log(
            Arc::new(LogIndex::from_text(
                "latest\n".repeat(BLOCKING_SEARCH_THRESHOLD + 1),
            )),
            false,
        );
        app.index_search(true, None);
        let old_result = app.search_task.take().unwrap().await.unwrap();
        app.apply_search_result(old_result);
        assert!(app.search_matches.is_empty());
        app.start_pending_search();
        let new_result = app.search_task.take().unwrap().await.unwrap();
        app.apply_search_result(new_result);
        assert_eq!(app.search_matches.len(), BLOCKING_SEARCH_THRESHOLD + 1);
        assert_eq!(app.current_search_match, Some(0));
    }

    #[cfg(unix)]
    const PTY_CASE: &str = "ACTIONS_TUI_TEST_PTY_CASE";

    #[cfg(unix)]
    #[tokio::test]
    async fn terminal_pty_child() {
        let Ok(case) = std::env::var(PTY_CASE) else {
            return;
        };
        if case == "panic" {
            let guard = TerminalGuard::enter().unwrap();
            let panic = tokio::task::spawn_blocking(|| panic!("worker panic"))
                .await
                .unwrap_err();
            assert!(panic.is_panic());
            assert!(guard.active.load(Ordering::Acquire));
            assert!(crossterm::terminal::is_raw_mode_enabled().unwrap());
            println!("worker left terminal active");
            assert!(panic::catch_unwind(|| panic!("owner panic")).is_err());
            assert!(!guard.active.load(Ordering::Acquire));
            assert!(!crossterm::terminal::is_raw_mode_enabled().unwrap());
        } else if case == "clipboard" {
            let _guard = TerminalGuard::enter().unwrap();
            let mut app = demo();
            app.select_run(1);
            app.set_log(
                Arc::new(LogIndex::from_text(
                    "error: first\nerror: second\nerror: third\nerror: fourth".into(),
                )),
                true,
            );
            press(&mut app, KeyCode::Char('D'));
            press(&mut app, KeyCode::Down);
            press(&mut app, KeyCode::Enter);
            assert_eq!(app.active_error_index, 1);
            assert_eq!(app.clipboard_text().as_deref(), Some("error: second"));
            press(&mut app, KeyCode::Char('y'));
            press(&mut app, KeyCode::Char('D'));
            press(&mut app, KeyCode::Char('y'));
        } else {
            run_demo(None, ThemeMode::Auto).await.unwrap();
        }
    }

    #[cfg(unix)]
    fn check_terminal_pty(case: &str) {
        let output = std::process::Command::new("python3")
            .args([
                "-c",
                r#"
import base64
import fcntl
import os
import pty
import select
import signal
import struct
import subprocess
import sys
import termios
import time

command, case, env_key = sys.argv[1:]
input_master, input_slave = pty.openpty()
output_master, output_slave = pty.openpty()
fcntl.ioctl(output_slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 100, 0, 0))
original = termios.tcgetattr(input_slave)
recorded = bytearray()
proc = subprocess.Popen(
    [command, "--exact", "app::tests::terminal_pty_child", "--nocapture"],
    stdin=input_slave, stdout=output_slave, stderr=output_slave,
    start_new_session=True, env={**os.environ, env_key: case},
)

def read_output(timeout):
    if select.select([output_master], [], [], timeout)[0]:
        recorded.extend(os.read(output_master, 65536))
        return True
    return False

def wait_for_output(text):
    deadline = time.monotonic() + 3
    while text not in recorded:
        remaining = deadline - time.monotonic()
        assert remaining > 0, (case, text, recorded[-4000:])
        read_output(min(remaining, 0.05))

try:
    if case == "clipboard":
        copied = b"\x1b]52;c;" + base64.b64encode(b"error: second") + b"\x07"
        wait_for_output(copied)
    elif case != "panic":
        wait_for_output(b"Workflow Runs")
        assert termios.tcgetattr(input_slave) != original
        # Confirm the reader receives keystrokes and is running before shutdown.
        os.write(input_master, b"?")
        wait_for_output(b"Keyboard & Mouse")

    started = time.monotonic()
    if case == "disconnect":
        # Disconnect stdin alone. The output PTY stays connected and the child
        # has no controlling TTY that could deliver SIGHUP as a side effect.
        os.close(input_master)
        input_master = None
    elif case not in ("panic", "clipboard"):
        proc.send_signal(getattr(signal, case))

    deadline = started + 3
    while proc.poll() is None:
        remaining = deadline - time.monotonic()
        assert remaining > 0, (case, "terminal failed to exit", recorded[-4000:])
        read_output(min(remaining, 0.025))
    while read_output(0):
        pass

    assert proc.returncode == 0, (case, proc.returncode, recorded[-4000:])
    if case == "clipboard":
        assert recorded.count(copied) == 2, recorded[-4000:]
    if case == "disconnect":
        assert time.monotonic() - started < 1, (case, "slow disconnect")
    else:
        actual = termios.tcgetattr(input_slave)
        # Darwin can set PENDIN when switching back to canonical mode without
        # a keystroke. This bit tracks driver state, independent of settings.
        for attrs in (actual, original):
            attrs[3] &= ~getattr(termios, "PENDIN", 0)
        assert actual == original, (case, "termios not restored", original, actual, recorded[-600:])
    for code in (b"\x1b[?1000l", b"\x1b[?1049l"):
        assert recorded.count(code) == 1, (case, code, recorded[-600:])
    assert b"\x1b[?25h" in recorded[recorded.index(b"\x1b[?1049l"):], recorded[-600:]
    if case == "panic":
        assert recorded.index(b"worker left terminal active") < recorded.index(b"\x1b[?1000l")
finally:
    if proc.poll() is None:
        proc.kill()
        proc.wait(timeout=3)
    if input_master is not None:
        os.close(input_master)
    for fd in (input_slave, output_slave, output_master):
        os.close(fd)
"#,
            ])
            .arg(std::env::current_exe().unwrap())
            .args([case, PTY_CASE])
            .output()
            .expect("running isolated PTY test with python3");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[cfg(unix)]
    #[test]
    fn exits_promptly_when_only_input_pty_disconnects() {
        check_terminal_pty("disconnect");
    }

    #[cfg(unix)]
    #[test]
    fn termination_signals_restore_the_pty() {
        for signal in ["SIGTERM", "SIGHUP", "SIGINT"] {
            check_terminal_pty(signal);
        }
    }

    #[cfg(unix)]
    #[test]
    fn caught_worker_panic_leaves_terminal_active_and_owner_panic_restores_it() {
        check_terminal_pty("panic");
    }

    #[cfg(unix)]
    #[test]
    fn pressing_y_copies_the_second_of_four_errors() {
        check_terminal_pty("clipboard");
    }

    #[test]
    fn bench_indexes_and_pages_through_the_full_log() {
        let result = run_bench().unwrap();
        assert_eq!(result.line_count, 96_000);
        assert_eq!(result.first_error_line, 64_210);
        assert_eq!(result.frame_count, 200);
        assert!(result.index_time > Duration::ZERO);
        assert!(result.average_frame_time > Duration::ZERO);
        assert!(result.p99_frame_time > Duration::ZERO);
        assert!(result.to_string().contains("96,000 log lines"));
        assert_eq!(count_with_commas(1_234_567), "1,234,567");
    }
}
