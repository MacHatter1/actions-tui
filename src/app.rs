use std::{
    collections::{BTreeMap, VecDeque},
    fmt,
    future::pending,
    io::{self, Stdout},
    panic::{self, PanicHookInfo},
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
    layout::Rect,
};
use tokio::{
    sync::mpsc,
    task::JoinHandle,
    time::{self, Instant as TokioInstant, Interval, MissedTickBehavior},
};

use crate::{
    demo::{DemoCluster, generate_96k_log},
    github::{GitHubClient, RateLimit},
    layout::{DragState, PanelLayout},
    log_index::LogIndex,
    types::{Job, PanelId, UiState, WorkflowRun, workspace_area},
    ui,
};

const DEMO_REPO: &str = "harbor-labs/actions-tui";
const JOBS_CACHE_SIZE: usize = 16;
const LOG_CACHE_SIZE: usize = 8;
const LOG_CACHE_BYTES: usize = 64 * 1024 * 1024;
const BLOCKING_SEARCH_THRESHOLD: usize = 5_000;
const ERROR_CONTEXT: usize = 3;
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
enum Fetch {
    Runs,
    Jobs(RunSelection),
    Log(JobSelection),
}

enum FetchResult {
    Runs(Result<Option<Vec<WorkflowRun>>>),
    Jobs(RunSelection, Result<Arc<[Job]>>),
    Log(JobSelection, Result<IndexedLog>),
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
        let text_bytes = text.capacity();
        let index = Arc::new(LogIndex::from_text(text));
        // Allow for the spare capacity of the three growing index vectors.
        let vector_bytes = [
            index.line_count(),
            index.error_lines().len(),
            index.warning_lines().len(),
        ]
        .into_iter()
        .filter(|&len| len != 0)
        .map(|len| len.next_power_of_two().max(4) * size_of::<usize>())
        .sum::<usize>();
        Self {
            index,
            cache_bytes: text_bytes + vector_bytes + size_of::<LogIndex>(),
        }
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
            Fetch::Log(job) => {
                let result = match client.fetch_job_log(job.id).await {
                    Ok(text) => tokio::task::spawn_blocking(move || IndexedLog::from_text(text))
                        .await
                        .context("indexing job log"),
                    Err(error) => Err(error),
                };
                FetchResult::Log(job, result)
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
    log: Option<JobSelection>,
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

pub struct App {
    source: Source,
    repo_label: String,
    now: DateTime<Utc>,
    runs: Vec<WorkflowRun>,
    selected_run: usize,
    run_generation: u64,
    jobs: Arc<[Job]>,
    selected_job: usize,
    job_generation: u64,
    log: Arc<LogIndex>,
    log_cache: VecDeque<(u64, IndexedLog)>,
    log_scroll: usize,
    log_hscroll: usize,
    log_loading: bool,
    current_error: Option<usize>,
    search_query: String,
    search_editing: bool,
    search_matches: Vec<usize>,
    current_search_match: Option<usize>,
    search_gen: u64,
    pending_search: Option<bool>,
    search_task: Option<JoinHandle<SearchResult>>,
    layout: PanelLayout,
    focused: PanelId,
    drag: Option<DragState>,
    terminal_area: Rect,
    status_message: Option<String>,
    error_banner: Option<(ErrorScope, String)>,
    rate_limit: RateLimit,
    show_help: bool,
    last_frame_us: u64,
    idle_mode: bool,
    dirty: bool,
}

impl App {
    fn new(source: Source, repo_label: String, now: DateTime<Utc>) -> Self {
        Self {
            source,
            repo_label,
            now,
            runs: Vec::new(),
            selected_run: 0,
            run_generation: 0,
            jobs: Arc::default(),
            selected_job: 0,
            job_generation: 0,
            log: Arc::default(),
            log_cache: VecDeque::new(),
            log_scroll: 0,
            log_hscroll: 0,
            log_loading: false,
            current_error: None,
            search_query: String::new(),
            search_editing: false,
            search_matches: Vec::new(),
            current_search_match: None,
            search_gen: 0,
            pending_search: None,
            search_task: None,
            layout: PanelLayout::default_layout(),
            focused: PanelId::Runs,
            drag: None,
            terminal_area: Rect::default(),
            status_message: None,
            error_banner: None,
            rate_limit: RateLimit::default(),
            show_help: false,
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
            layout: &self.layout,
            focused: self.focused,
            drag: self.drag,
            runs: &self.runs,
            selected_run: self.selected_run,
            jobs: &self.jobs,
            selected_job: self.selected_job,
            log: &self.log,
            log_scroll: self.log_scroll,
            log_hscroll: self.log_hscroll,
            log_loading: self.log_loading,
            search_query: &self.search_query,
            search_active: self.search_editing,
            search_matches: &self.search_matches,
            current_search_match: self.current_search_match,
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
        self.dirty |= self.now != now && self.active_runs_or_jobs();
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
        self.log_scroll = 0;
        self.log_hscroll = 0;
        self.current_error = None;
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
                if requests.in_flight != Some(Fetch::Log(selection)) {
                    requests.log = Some(selection);
                }
                self.dirty |= !self.log_loading;
                self.log_loading = true;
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
        self.log = log;
        self.log_loading = false;
        self.index_search(false);
        if jump_on_load {
            self.log_scroll = 0;
            self.current_error = None;
            if self.jobs.get(self.selected_job).is_some_and(Job::is_failed)
                && self.log.first_error().is_some()
            {
                self.jump_to_first_error();
            }
        } else {
            self.clamp_log_scroll();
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
            FetchResult::Log(job, result) if self.job_selection() == Some(job) => {
                self.log_loading = false;
                self.dirty = true;
                match result {
                    Ok(log) => {
                        self.set_error(ErrorScope::Log, None);
                        if !self.jobs[self.selected_job].is_active() {
                            self.cache_log(job.id, log.clone());
                        }
                        self.set_log(log.index, true);
                    }
                    Err(error) => {
                        if cooling_down && let Source::GitHub(requests) = &mut self.source {
                            requests.log = Some(job);
                            self.log_loading = true;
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
            self.cancel_drag();
            self.terminal_area = area;
            self.clamp_log_scroll();
            self.dirty = true;
        }
    }

    fn resize(&mut self, width: u16, height: u16) {
        self.cancel_drag();
        self.set_terminal_area(Rect::new(0, 0, width, height));
    }

    fn panel_rect(&self, panel: PanelId) -> Rect {
        self.layout
            .compute_rects(workspace_area(self.terminal_area))
            .into_iter()
            .find_map(|(id, rect)| (id == panel).then_some(rect))
            .unwrap_or_default()
    }

    fn log_viewport_height(&self) -> usize {
        usize::from(self.panel_rect(PanelId::Logs).height.saturating_sub(2))
    }

    fn clamp_log_scroll(&mut self) {
        self.log_scroll = self
            .log
            .clamp_scroll(self.log_scroll, self.log_viewport_height());
    }

    fn scroll_log_to(&mut self, offset: usize) {
        let offset = self.log.clamp_scroll(offset, self.log_viewport_height());
        if self.log_scroll != offset {
            self.log_scroll = offset;
            self.current_error = None;
            self.current_search_match = None;
            self.dirty = true;
        }
    }

    fn scroll_log(&mut self, delta: isize) {
        self.scroll_log_to(self.log_scroll.saturating_add_signed(delta));
    }

    fn scroll_log_horizontally(&mut self, delta: isize) {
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

    fn jump_to_error(&mut self, line: usize) {
        let context = ERROR_CONTEXT.min(self.log_viewport_height().saturating_sub(1));
        self.scroll_log_to(line.saturating_sub(context));
        self.current_error = Some(line);
    }

    fn navigate_log_match(&mut self, forward: bool) {
        if !self.search_query.is_empty() {
            let len = self.search_matches.len();
            if len > 0 {
                let index = match (self.current_search_match, forward) {
                    (Some(index), true) => (index + 1) % len,
                    (Some(index), false) => index.checked_sub(1).unwrap_or(len - 1),
                    (None, true) => {
                        self.search_matches
                            .partition_point(|&line| line < self.log_scroll)
                            % len
                    }
                    (None, false) => self
                        .search_matches
                        .partition_point(|&line| line < self.log_scroll)
                        .checked_sub(1)
                        .unwrap_or(len - 1),
                };
                self.select_search_match(index);
            }
        } else {
            let current = self.current_error.unwrap_or(self.log_scroll);
            let line = if forward {
                self.log.next_error_after(current)
            } else {
                self.log.prev_error_before(current)
            };
            if let Some(line) = line {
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
    }

    fn index_search(&mut self, jump: bool) {
        self.reset_search_results();
        if self.search_editing || self.search_query.is_empty() {
            return;
        }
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
            if result.jump {
                self.navigate_log_match(true);
            }
            self.dirty = true;
        }
    }

    fn select_search_match(&mut self, index: usize) {
        self.scroll_log_to(self.search_matches[index]);
        self.dirty |= self.current_search_match != Some(index);
        self.current_search_match = Some(index);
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
                self.index_search(true);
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

    fn focus(&mut self, panel: PanelId) {
        self.dirty |= self.focused != panel;
        self.focused = panel;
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
            self.cancel_drag();
        }
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        if control && key.code == KeyCode::Char('c') {
            return true;
        }
        if self.search_editing {
            self.handle_search_key(key);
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
            KeyCode::Char('g') => self.scroll_log_to(0),
            KeyCode::Char('G') => self.scroll_log_to(usize::MAX),
            KeyCode::Char('e') => self.jump_to_first_error(),
            KeyCode::Char('n') => self.navigate_log_match(true),
            KeyCode::Char('N') => self.navigate_log_match(false),
            KeyCode::Char('/') => {
                self.focus(PanelId::Logs);
                self.search_editing = true;
                self.reset_search_results();
                self.dirty = true;
            }
            KeyCode::Esc => self.clear_search(),
            KeyCode::Char('r') => self.refresh(),
            KeyCode::Char('p') => {
                self.layout.cycle_preset();
                self.layout_changed("Changed layout preset".into());
            }
            KeyCode::Char('R') => {
                self.layout.reset();
                self.layout_changed("Reset layout".into());
            }
            KeyCode::Char('s') => {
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
        self.cancel_drag();
        self.clamp_log_scroll();
        self.set_status(Some(message));
        self.dirty = true;
    }

    fn cancel_drag(&mut self) {
        self.dirty |= self.drag.take().is_some();
    }

    fn toggle_help(&mut self) {
        self.cancel_drag();
        self.show_help = !self.show_help;
        self.dirty = true;
    }

    fn handle_mouse(&mut self, mouse: MouseEvent) {
        if matches!(
            mouse.kind,
            MouseEventKind::Down(button) | MouseEventKind::Drag(button) | MouseEventKind::Up(button)
                if button != MouseButton::Left
        ) {
            self.cancel_drag();
        }
        let (col, row) = (mouse.column, mouse.row);
        let workspace = workspace_area(self.terminal_area);
        let panel = self.layout.panel_at(workspace, col, row);
        if self.show_help {
            if mouse.kind == MouseEventKind::Down(MouseButton::Left) {
                self.toggle_help();
            }
            return;
        }
        let drop_target = |app: &Self, source| {
            panel.filter(|&target| target != source).map(|target| {
                (
                    target,
                    app.layout.drop_zone_for(app.panel_rect(target), col, row),
                )
            })
        };

        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some(title) = self.layout.title_bar_panel_at(workspace, col, row) {
                    self.focus(title);
                    self.drag = Some(DragState {
                        source: title,
                        cursor: (col, row),
                        hover_target: None,
                    });
                    self.dirty = true;
                } else if let Some(panel) = panel {
                    self.focus(panel);
                    self.select_at(panel, col, row);
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if let Some(drag) = self.drag {
                    let updated = DragState {
                        cursor: (col, row),
                        hover_target: drop_target(self, drag.source),
                        ..drag
                    };
                    self.dirty |= drag != updated;
                    self.drag = Some(updated);
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                if let Some(drag) = self.drag.take() {
                    self.dirty = true;
                    if let Some((target, zone)) = drop_target(self, drag.source)
                        && self.layout.move_panel(drag.source, target, zone)
                    {
                        self.layout_changed(format!("Moved {}", drag.source.title()));
                    }
                }
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                if let Some(panel) = panel {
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

    fn select_at(&mut self, panel: PanelId, col: u16, row: u16) {
        let Some(index) =
            ui::item_index_at(panel, self.panel_rect(panel), col, row, &self.ui_state())
        else {
            return;
        };
        match panel {
            PanelId::Runs => self.select_run(index),
            PanelId::Jobs => self.select_job(index),
            PanelId::Logs | PanelId::Details => {}
        }
    }
}

fn count_with_commas(count: usize) -> String {
    let mut text = count.to_string();
    for offset in (1..text.len()).rev().skip(2).step_by(3) {
        text.insert(offset, ',');
    }
    text
}

pub async fn run_demo(status: Option<String>) -> Result<()> {
    let mut app = App::demo(Utc::now());
    if status.is_some() {
        app.set_status(status);
    }
    run_terminal(app, None, Duration::ZERO).await
}

pub async fn run_github(client: GitHubClient, poll_secs: u64) -> Result<()> {
    let label = client.repo().to_string();
    let (commands, command_rx) = mpsc::unbounded_channel();
    let (events, event_rx) = mpsc::unbounded_channel();
    let app = App::new(
        Source::GitHub(GitHubRequests::new(commands)),
        label,
        Utc::now(),
    );
    let worker = tokio::spawn(github_worker(client, command_rx, events));
    let result = run_terminal(app, Some(event_rx), Duration::from_secs(poll_secs.max(1))).await;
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
) -> Result<()> {
    let mut shutdown = TerminalShutdown::new().context("watching for terminal shutdown")?;
    let _guard = TerminalGuard::enter()?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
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

        if app.idle_mode {
            tick = None;
        } else if tick.is_none() {
            let period = Duration::from_secs(1);
            let mut interval = time::interval_at(TokioInstant::now() + period, period);
            interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
            tick = Some(interval);
        }

        if replies.is_none() || !app.active_runs_or_jobs() {
            poll_at = None;
        } else if poll_at.is_none() {
            poll_at = TokioInstant::now().checked_add(poll_interval);
        }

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
                if let Source::GitHub(requests) = &mut app.source
                    && requests.in_flight != Some(Fetch::Runs)
                {
                    requests.runs = true;
                }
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
    Ok(())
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
        assert!(!app.handle_key(KeyEvent::new(code, KeyModifiers::NONE)));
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

        press(&mut app, KeyCode::Char('n'));
        assert_eq!(app.current_error, Some(app.log.error_lines()[1]));
        press(&mut app, KeyCode::Char('N'));
        assert_eq!(app.current_error, Some(first_error));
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
        press(&mut app, KeyCode::PageDown);
        assert_eq!(app.log_scroll, app.log_viewport_height());
        assert!(!app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL)));
        assert_eq!(app.log_scroll, 0);
        assert!(!app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL)));
        press(&mut app, KeyCode::Up);
        assert_eq!(app.log_scroll, app.log_viewport_height() - 1);
        press(&mut app, KeyCode::Char('G'));
        assert_eq!(
            app.log_scroll,
            app.log.line_count() - app.log_viewport_height()
        );

        press(&mut app, KeyCode::Right);
        assert_eq!(app.log_hscroll, 4);
        press(&mut app, KeyCode::Char('h'));
        press(&mut app, KeyCode::Left);
        assert_eq!(app.log_hscroll, 0);
        assert!(app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)));
        assert!(app.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE)));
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
        left_click(&mut app, jobs.x + 2, jobs.y + 4);
        assert_eq!(app.selected_job, 0);
        left_click(&mut app, jobs.x + 2, jobs.y + 8);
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

    #[test]
    fn demo_becomes_idle_at_completion_and_disarms_timers() {
        let mut app = demo();
        let end = app.runs[0].run_started_at.unwrap() + chrono::Duration::seconds(360);
        app.select_run(1);
        app.tick(end - chrono::Duration::seconds(1));
        assert!(app.has_active_work());
        assert!(!app.idle_mode);
        app.tick(end);
        assert!(!app.has_active_work());
        assert!(app.idle_mode);
        assert!(wait_for_tick(&mut None).now_or_never().is_none());
        assert!(wait_for_poll(None).now_or_never().is_none());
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
        let stale_job = app.job_selection().unwrap();
        assert_eq!(dispatch(&mut app, &mut rx), Fetch::Log(stale_job));
        app.select_job(1);
        app.select_job(0);
        let selected_job = app.job_selection().unwrap();
        assert_eq!(stale_job.id, selected_job.id);
        assert_ne!(stale_job.generation, selected_job.generation);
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
        let active = app.job_selection().unwrap();
        let partial = IndexedLog::from_text("partially downloaded log".into());
        app.set_log(partial.index.clone(), false);
        let Source::GitHub(requests) = &mut app.source else {
            unreachable!()
        };
        requests.in_flight = Some(Fetch::Log(active));

        press(&mut app, KeyCode::Char('r'));
        let refreshed = app.job_selection().unwrap();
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
            result: FetchResult::Log(failed, Err(anyhow::anyhow!("final log unavailable"))),
            rate_limit: RateLimit::default(),
            retry_at: None,
        });
        app.cache_log(failed.id, partial);
        press(&mut app, KeyCode::Char('r'));
        assert!(app.log_loading);
        assert!(!app.log_cache.iter().any(|(id, _)| *id == failed.id));
        assert!(
            matches!(&app.source, Source::GitHub(requests) if requests.log == app.job_selection())
        );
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
        app.index_search(true);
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
        } else {
            run_demo(None).await.unwrap();
        }
    }

    #[cfg(unix)]
    fn check_terminal_pty(case: &str) {
        let output = std::process::Command::new("python3")
            .args([
                "-c",
                r#"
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
    if case != "panic":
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
    elif case != "panic":
        proc.send_signal(getattr(signal, case))

    deadline = started + 3
    while proc.poll() is None:
        remaining = deadline - time.monotonic()
        assert remaining > 0, (case, "terminal failed to exit", recorded[-4000:])
        read_output(min(remaining, 0.025))
    while read_output(0):
        pass

    assert proc.returncode == 0, (case, proc.returncode, recorded[-4000:])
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
