use std::{
    collections::{HashMap, VecDeque},
    fmt,
    hash::Hash,
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use reqwest::{
    Client, RequestBuilder, Response, StatusCode,
    header::{ACCEPT, AUTHORIZATION, ETAG, HeaderMap, HeaderValue, IF_NONE_MATCH},
};
use serde::Deserialize;

use crate::types::{Conclusion, Job, JobStep, RunStatus, WorkflowRun};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoSlug {
    pub owner: String,
    pub name: String,
}

impl RepoSlug {
    pub fn parse(s: &str) -> Result<Self> {
        let (owner, name) = s.trim().split_once('/').context("expected owner/repo")?;
        ensure!(
            !owner.is_empty()
                && owner
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
                && !matches!(name, "" | "." | "..")
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')),
            "invalid repository slug; expected owner/repo"
        );
        Ok(Self {
            owner: owner.to_owned(),
            name: name.to_owned(),
        })
    }
}

impl fmt::Display for RepoSlug {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.owner, self.name)
    }
}

pub fn detect_repo_from_git() -> Option<RepoSlug> {
    let output = Command::new("git")
        .args(["remote", "get-url", "origin"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_github_remote(std::str::from_utf8(&output.stdout).ok()?)
}

pub async fn detect_repo_from_git_async() -> Option<RepoSlug> {
    let origin = command_output("git", &["remote", "get-url", "origin"]).await?;
    parse_github_remote(&origin)
}

pub fn parse_github_remote(url: &str) -> Option<RepoSlug> {
    let url = url.trim();
    let path = if let Some((host, path)) = url.split_once(':')
        && host.eq_ignore_ascii_case("git@github.com")
    {
        path
    } else {
        let (scheme, rest) = url.split_once("://")?;
        let (host, path) = rest.split_once('/')?;
        match scheme {
            "https" if host.eq_ignore_ascii_case("github.com") => path,
            "ssh" if host.eq_ignore_ascii_case("git@github.com") => path,
            _ => return None,
        }
    };

    let path = path.trim_end_matches('/');
    RepoSlug::parse(path.strip_suffix(".git").unwrap_or(path)).ok()
}

pub fn resolve_token(cli_token: Option<String>) -> Option<String> {
    configured_token(cli_token).or_else(gh_auth_token)
}

pub async fn resolve_token_async(cli_token: Option<String>) -> Option<String> {
    if let Some(token) = configured_token(cli_token) {
        return Some(token);
    }
    nonempty_token(command_output("gh", &["auth", "token", "--hostname", "github.com"]).await?)
}

fn configured_token(cli_token: Option<String>) -> Option<String> {
    cli_token
        .and_then(nonempty_token)
        .or_else(|| std::env::var("GITHUB_TOKEN").ok().and_then(nonempty_token))
        .or_else(|| std::env::var("GH_TOKEN").ok().and_then(nonempty_token))
}

async fn command_output(program: &str, args: &[&str]) -> Option<String> {
    let output = tokio::time::timeout(
        Duration::from_secs(2),
        tokio::process::Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

fn nonempty_token(value: String) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

fn gh_auth_token() -> Option<String> {
    let mut child = Command::new("gh")
        .args(["auth", "token", "--hostname", "github.com"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => {
                let output = child.wait_with_output().ok()?;
                return nonempty_token(String::from_utf8(output.stdout).ok()?);
            }
            Ok(Some(_)) => return None,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RateLimit {
    pub remaining: Option<u32>,
    pub limit: Option<u32>,
    pub reset_epoch: Option<i64>,
}

impl RateLimit {
    fn update(&mut self, headers: &HeaderMap) {
        self.remaining = read_header(headers, "x-ratelimit-remaining").or(self.remaining);
        self.limit = read_header(headers, "x-ratelimit-limit").or(self.limit);
        self.reset_epoch = read_header(headers, "x-ratelimit-reset").or(self.reset_epoch);
    }
}

fn read_header<T: std::str::FromStr>(headers: &HeaderMap, name: &str) -> Option<T> {
    headers.get(name)?.to_str().ok()?.trim().parse().ok()
}

const API_ROOT: &str = "https://api.github.com";
const HISTORY_LIMIT: usize = 20;
const MAX_ETAGS: usize = 64;
const MAX_JOB_HISTORY: usize = 256;
const JOBS_PER_PAGE: usize = 100;
const MAX_JOB_PAGES: usize = 10;
const MAX_LOG_BYTES: usize = 32 * 1024 * 1024;
const LOG_TRUNCATION_NOTICE: &str = "[actions-tui] log truncated at 32 MiB limit\n";

struct BoundedCache<K, V, const LIMIT: usize> {
    entries: HashMap<K, V>,
    order: VecDeque<K>,
}

impl<K: Clone + Eq + Hash, V, const LIMIT: usize> BoundedCache<K, V, LIMIT> {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn insert(&mut self, key: K, value: V) -> &mut V {
        if !self.entries.contains_key(&key) {
            if self.order.len() == LIMIT
                && let Some(oldest) = self.order.pop_front()
            {
                self.entries.remove(&oldest);
            }
            self.order.push_back(key.clone());
        }
        self.entries.entry(key).insert_entry(value).into_mut()
    }

    fn remove(&mut self, key: &K) {
        if self.entries.remove(key).is_some() {
            self.order.retain(|entry| entry != key);
        }
    }
}

struct CachedEtag {
    value: HeaderValue,
    // Later pages need their payload when page one changes but this page returns 304.
    jobs: Option<Arc<[Job]>>,
}

type JobSamples = Vec<(DateTime<Utc>, u64, u64)>;

#[derive(Default)]
struct RequestState {
    rate_limit: RateLimit,
    backoff_until: Option<Instant>,
    consecutive_failures: u32,
}

impl RequestState {
    fn record_response(&mut self, status: StatusCode, headers: &HeaderMap) {
        self.rate_limit.update(headers);
        if status.is_success() || status == StatusCode::NOT_MODIFIED {
            self.consecutive_failures = 0;
        } else if status == StatusCode::TOO_MANY_REQUESTS
            || (status == StatusCode::FORBIDDEN
                && (headers.contains_key("retry-after")
                    || read_header::<u32>(headers, "x-ratelimit-remaining") == Some(0)))
        {
            let delay = read_header(headers, "retry-after")
                .map(Duration::from_secs)
                .or_else(|| {
                    let reset =
                        DateTime::from_timestamp(read_header(headers, "x-ratelimit-reset")?, 0)?;
                    (reset - Utc::now()).to_std().ok()
                });
            self.record_failure(delay);
        } else if status.is_server_error() {
            self.record_failure(None);
        }
    }

    fn record_failure(&mut self, delay: Option<Duration>) {
        let exponent = self.consecutive_failures.min(4);
        self.consecutive_failures = exponent + 1;
        let fallback = Duration::from_secs((5 << exponent).min(60));
        let now = Instant::now();
        let deadline = delay
            .and_then(|duration| now.checked_add(duration))
            .unwrap_or_else(|| now + fallback);
        self.backoff_until = self.backoff_until.max(Some(deadline));
    }
}

pub struct GitHubClient {
    repo: RepoSlug,
    client: Client,
    api_root: String,
    etags: BoundedCache<String, CachedEtag, MAX_ETAGS>,
    request_state: Mutex<RequestState>,
    job_samples: BoundedCache<String, JobSamples, MAX_JOB_HISTORY>,
}

impl GitHubClient {
    pub fn new(repo: RepoSlug, token: Option<String>) -> Result<Self> {
        // The fields are public, so also validate slugs constructed without parse().
        ensure!(
            RepoSlug::parse(&repo.to_string())? == repo,
            "invalid repository slug"
        );
        let mut headers = HeaderMap::new();
        headers.insert(
            ACCEPT,
            HeaderValue::from_static("application/vnd.github+json"),
        );
        headers.insert(
            "x-github-api-version",
            HeaderValue::from_static("2022-11-28"),
        );
        if let Some(token) = token.and_then(nonempty_token) {
            let mut value = HeaderValue::from_str(&format!("Bearer {token}"))
                .context("invalid GitHub token header")?;
            value.set_sensitive(true);
            headers.insert(AUTHORIZATION, value);
        }

        let client = Client::builder()
            .user_agent("actions-tui/0.1")
            .default_headers(headers)
            .use_rustls_tls()
            .gzip(true)
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(60))
            .build()?;

        Ok(Self {
            repo,
            client,
            api_root: API_ROOT.to_owned(),
            etags: BoundedCache::new(),
            request_state: Mutex::default(),
            job_samples: BoundedCache::new(),
        })
    }

    pub fn repo(&self) -> &RepoSlug {
        &self.repo
    }

    pub fn rate_limit(&self) -> RateLimit {
        self.request_state.lock().unwrap().rate_limit
    }

    pub fn backoff_remaining(&self) -> Option<Duration> {
        self.request_state
            .lock()
            .unwrap()
            .backoff_until?
            .checked_duration_since(Instant::now())
            .filter(|remaining| !remaining.is_zero())
    }

    pub async fn fetch_runs(&mut self, per_page: u8) -> Result<Option<Vec<WorkflowRun>>> {
        let endpoint = self.endpoint(&format!("runs?per_page={}", per_page.clamp(1, 100)));
        let Some((RunsResponse { workflow_runs }, etag)) =
            self.fetch_conditional(&endpoint).await?
        else {
            return Ok(None);
        };
        self.remember_etag(endpoint, etag, None);
        let mut runs = workflow_runs
            .into_iter()
            .map(WorkflowRun::from)
            .collect::<Vec<_>>();
        estimate_durations(&mut runs);
        Ok(Some(runs))
    }

    pub async fn fetch_jobs(&mut self, run_id: u64) -> Result<Option<Vec<Job>>> {
        let endpoint = self.jobs_endpoint(run_id);
        let Some((JobsResponse { total_count, jobs }, etag)) =
            self.fetch_conditional(&endpoint).await?
        else {
            return Ok(None);
        };
        let mut jobs = jobs
            .into_iter()
            .take(JOBS_PER_PAGE)
            .map(Job::from)
            .collect::<Vec<_>>();
        let mut page_len = jobs.len();
        for page_number in 2..=MAX_JOB_PAGES {
            if jobs.len() >= total_count || page_len < JOBS_PER_PAGE {
                break;
            }
            let page = self
                .fetch_job_page(format!("{endpoint}&page={page_number}"))
                .await?;
            page_len = page.len();
            jobs.extend(page.iter().cloned());
        }
        // Commit page one's ETag only after the full list is available to the caller.
        self.remember_etag(endpoint, etag, None);

        for job in &jobs {
            if job.status == RunStatus::Completed
                && job.conclusion == Some(Conclusion::Success)
                && let (Some(start), Some(end)) = (job.started_at, job.completed_at)
                && let Some(duration) = positive_duration(start, end)
            {
                let samples = match self.job_samples.entries.get_mut(&job.name) {
                    Some(samples) => samples,
                    None => self.job_samples.insert(job.name.clone(), Vec::new()),
                };
                samples.retain(|&(_, id, _)| id != job.id);
                samples.push((end, job.id, duration));
                samples.sort_unstable_by(|left, right| right.cmp(left));
                samples.truncate(HISTORY_LIMIT);
            }
        }
        let history = jobs
            .iter()
            .filter(|job| job.is_active())
            .filter_map(|job| {
                let samples = self.job_samples.entries.get(&job.name)?;
                let duration = median(samples.iter().map(|&(_, _, duration)| duration).collect())?;
                Some((job.name.clone(), duration))
            })
            .collect();
        estimate_job_durations(&mut jobs, &history);
        Ok(Some(jobs))
    }

    pub(crate) fn invalidate_jobs_etag(&mut self, run_id: u64) {
        self.etags.remove(&self.jobs_endpoint(run_id));
    }

    pub async fn fetch_job_log(&self, job_id: u64) -> Result<String> {
        // reqwest strips Authorization when GitHub redirects to the log storage host.
        let request = self
            .client
            .get(self.endpoint(&format!("jobs/{job_id}/logs")));
        let mut response = self
            .send(
                request,
                &format!("requesting GitHub Actions log for job {job_id}"),
            )
            .await?;
        checked(&response)?;
        let mut bytes = Vec::new();
        let mut truncated = false;
        while let Some(chunk) = self
            .track_transport(response.chunk().await)
            .context("reading GitHub Actions job log")?
        {
            let len = chunk.len().min(MAX_LOG_BYTES - bytes.len());
            // Keep Vec's amortized growth from reserving more than the download cap.
            if bytes.len() + len > bytes.capacity() && bytes.capacity() * 2 > MAX_LOG_BYTES {
                bytes.reserve_exact(MAX_LOG_BYTES - bytes.len());
            }
            bytes.extend_from_slice(&chunk[..len]);
            if len < chunk.len() {
                truncated = true;
                break;
            }
        }
        Ok(decode_log(bytes, truncated))
    }

    fn endpoint(&self, path: &str) -> String {
        format!("{}/repos/{}/actions/{path}", self.api_root, self.repo)
    }

    fn jobs_endpoint(&self, run_id: u64) -> String {
        self.endpoint(&format!("runs/{run_id}/jobs?per_page={JOBS_PER_PAGE}"))
    }

    async fn fetch_job_page(&mut self, endpoint: String) -> Result<Arc<[Job]>> {
        if let Some((JobsResponse { jobs, .. }, etag)) = self.fetch_conditional(&endpoint).await? {
            let jobs: Arc<[Job]> = jobs
                .into_iter()
                .take(JOBS_PER_PAGE)
                .map(Job::from)
                .collect();
            self.remember_etag(endpoint, etag, Some(Arc::clone(&jobs)));
            return Ok(jobs);
        }
        self.etags
            .entries
            .get(&endpoint)
            .and_then(|entry| entry.jobs.clone())
            .context("GitHub returned an unchanged jobs page without a cached response")
    }

    async fn fetch_conditional<T: serde::de::DeserializeOwned>(
        &mut self,
        endpoint: &str,
    ) -> Result<Option<(T, Option<HeaderValue>)>> {
        let mut request = self.client.get(endpoint);
        if let Some(etag) = self.etags.entries.get(endpoint) {
            request = request.header(IF_NONE_MATCH, etag.value.clone());
        }
        let response = self.send(request, "requesting GitHub Actions API").await?;
        let etag = response.headers().get(ETAG).cloned();
        if response.status() == StatusCode::NOT_MODIFIED {
            if let Some(etag) = etag
                && let Some(entry) = self.etags.entries.get_mut(endpoint)
            {
                entry.value = etag;
            }
            return Ok(None);
        }

        checked(&response)?;
        let body = self
            .track_transport(response.bytes().await)
            .context("reading GitHub Actions API response")?;
        let data = serde_json::from_slice(&body).context("decoding GitHub Actions API response")?;
        Ok(Some((data, etag)))
    }

    fn remember_etag(
        &mut self,
        endpoint: String,
        etag: Option<HeaderValue>,
        jobs: Option<Arc<[Job]>>,
    ) {
        if let Some(value) = etag {
            self.etags.insert(endpoint, CachedEtag { value, jobs });
        } else {
            self.etags.remove(&endpoint);
        }
    }

    async fn send(&self, request: RequestBuilder, context: &str) -> Result<Response> {
        if let Some(remaining) = self.backoff_remaining() {
            let seconds = remaining.as_secs() + u64::from(remaining.subsec_nanos() != 0);
            anyhow::bail!("GitHub Actions requests are paused for {seconds}s due to API backoff");
        }
        let response = self
            .track_transport(request.send().await)
            .with_context(|| context.to_owned())?;
        self.request_state
            .lock()
            .unwrap()
            .record_response(response.status(), response.headers());
        Ok(response)
    }

    fn track_transport<T>(&self, result: reqwest::Result<T>) -> reqwest::Result<T> {
        result.map_err(|error| {
            self.request_state.lock().unwrap().record_failure(None);
            // An error on the log storage host can include a signed URL.
            error.without_url()
        })
    }
}

fn decode_log(bytes: Vec<u8>, truncated: bool) -> String {
    let mut text = String::from_utf8(bytes).unwrap_or_else(|error| {
        let mut bytes = error.into_bytes();
        // A UTF-8 code point can leave at most three of its bytes before the cap.
        if truncated
            && let Some(tail) = bytes[bytes.len().saturating_sub(3)..].utf8_chunks().last()
            && std::str::from_utf8(tail.invalid()).is_err_and(|error| error.error_len().is_none())
        {
            bytes.truncate(bytes.len() - tail.invalid().len());
        }
        String::from_utf8_lossy(&bytes).into_owned()
    });
    if truncated {
        text.reserve_exact(LOG_TRUNCATION_NOTICE.len() + 1);
        if !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(LOG_TRUNCATION_NOTICE);
    }
    text
}

fn checked(response: &Response) -> Result<()> {
    ensure!(
        response.status().is_success(),
        "GitHub Actions request failed with HTTP {}",
        response.status()
    );
    Ok(())
}

pub fn estimate_durations(runs: &mut [WorkflowRun]) {
    let mut samples: HashMap<u64, Vec<(DateTime<Utc>, u64)>> = HashMap::new();
    for run in runs.iter() {
        if run.status == RunStatus::Completed
            && run.conclusion == Some(Conclusion::Success)
            && let Some(duration) =
                positive_duration(run.run_started_at.unwrap_or(run.created_at), run.updated_at)
        {
            samples
                .entry(run.workflow_id)
                .or_default()
                .push((run.updated_at, duration));
        }
    }
    let estimates: HashMap<_, _> = samples
        .into_iter()
        .filter_map(|(id, mut durations)| {
            durations.sort_unstable_by(|left, right| right.cmp(left));
            let recent = durations
                .into_iter()
                .take(HISTORY_LIMIT)
                .map(|(_, duration)| duration);
            Some((id, median(recent.collect())?))
        })
        .collect();

    for run in runs.iter_mut().filter(|run| run.is_active()) {
        run.estimated_duration_secs = estimates.get(&run.workflow_id).copied();
    }
}

pub fn estimate_job_durations(jobs: &mut [Job], history: &HashMap<String, u64>) {
    for job in jobs.iter_mut().filter(|job| job.is_active()) {
        job.estimated_duration_secs = history
            .get(&job.name)
            .copied()
            .filter(|&secs| secs > 0)
            .or_else(|| {
                let count = job.steps.len() as u64;
                if count == 0 {
                    return None;
                }

                let timings: Vec<_> = job
                    .steps
                    .iter()
                    .filter(|step| step.status == RunStatus::Completed)
                    .filter_map(|step| positive_duration(step.started_at?, step.completed_at?))
                    .collect();
                let observed = timings.iter().sum::<u64>();
                let remaining = count - timings.len() as u64;
                let typical = median(timings).unwrap_or(15);
                Some(observed + typical * remaining)
            });
    }
}

fn positive_duration(start: DateTime<Utc>, end: DateTime<Utc>) -> Option<u64> {
    let duration = (end - start).num_seconds();
    (duration > 0).then_some(duration as u64)
}

fn median(mut values: Vec<u64>) -> Option<u64> {
    values.sort_unstable();
    let mid = values.len() / 2;
    let upper = *values.get(mid)?;
    if values.len().is_multiple_of(2) {
        let lower = values[mid - 1];
        return Some(lower + (upper - lower) / 2);
    }
    Some(upper)
}

#[derive(Deserialize)]
struct RunsResponse {
    workflow_runs: Vec<ApiRun>,
}

#[derive(Deserialize)]
struct ApiRun {
    id: u64,
    workflow_id: u64,
    name: Option<String>,
    display_title: Option<String>,
    head_branch: Option<String>,
    head_sha: String,
    event: String,
    status: RunStatus,
    conclusion: Option<Conclusion>,
    run_number: u64,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    run_started_at: Option<DateTime<Utc>>,
    html_url: String,
}

impl From<ApiRun> for WorkflowRun {
    fn from(run: ApiRun) -> Self {
        let name = run
            .name
            .unwrap_or_else(|| format!("Workflow {}", run.workflow_id));
        Self {
            id: run.id,
            workflow_id: run.workflow_id,
            display_title: run.display_title.unwrap_or_else(|| name.clone()),
            name,
            head_branch: run.head_branch.unwrap_or_default(),
            head_sha: run.head_sha,
            event: run.event,
            status: run.status,
            conclusion: run.conclusion,
            run_number: run.run_number,
            created_at: run.created_at,
            updated_at: run.updated_at,
            run_started_at: run.run_started_at,
            html_url: run.html_url,
            estimated_duration_secs: None,
        }
    }
}

#[derive(Deserialize)]
struct JobsResponse {
    #[serde(default)]
    total_count: usize,
    jobs: Vec<ApiJob>,
}

#[derive(Deserialize)]
struct ApiJob {
    id: u64,
    run_id: u64,
    name: String,
    status: RunStatus,
    conclusion: Option<Conclusion>,
    started_at: Option<DateTime<Utc>>,
    completed_at: Option<DateTime<Utc>>,
    runner_name: Option<String>,
    html_url: String,
    steps: Option<Vec<ApiStep>>,
}

#[derive(Deserialize)]
struct ApiStep {
    number: u64,
    name: String,
    status: RunStatus,
    conclusion: Option<Conclusion>,
    started_at: Option<DateTime<Utc>>,
    completed_at: Option<DateTime<Utc>>,
}

impl From<ApiJob> for Job {
    fn from(job: ApiJob) -> Self {
        Self {
            id: job.id,
            run_id: job.run_id,
            name: job.name,
            status: job.status,
            conclusion: job.conclusion,
            started_at: job.started_at,
            completed_at: job.completed_at,
            runner_name: job.runner_name,
            html_url: job.html_url,
            steps: job
                .steps
                .unwrap_or_default()
                .into_iter()
                .map(|step| JobStep {
                    number: step.number,
                    name: step.name,
                    status: step.status,
                    conclusion: step.conclusion,
                    started_at: step.started_at,
                    completed_at: step.completed_at,
                })
                .collect(),
            estimated_duration_secs: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Write},
        net::{TcpListener, TcpStream},
    };

    const RUNS_JSON: &str = r#"{
        "total_count": 1,
        "workflow_runs": [{
            "id": 481, "workflow_id": 19, "name": "CI / Build & Test",
            "display_title": "Improve log indexing", "head_branch": "main",
            "head_sha": "abcd1234", "event": "push", "status": "in_progress",
            "conclusion": null, "run_number": 41,
            "created_at": "2026-12-31T10:00:00Z", "updated_at": "2026-12-31T10:00:05Z",
            "run_started_at": "2026-12-31T10:00:05Z",
            "html_url": "https://github.com/team/widget/actions/runs/481"
        }]
    }"#;

    const JOBS_JSON: &str = r#"{
        "total_count": 2,
        "jobs": [{
            "id": 77, "run_id": 481, "name": "linux", "status": "in_progress",
            "conclusion": null, "started_at": "2026-12-31T10:00:15Z", "completed_at": null,
            "runner_name": "GitHub Actions 2",
            "html_url": "https://github.com/team/widget/actions/runs/481/job/77",
            "steps": [{
                "number": 1, "name": "Checkout", "status": "completed", "conclusion": "success",
                "started_at": "2026-12-31T10:00:15Z", "completed_at": "2026-12-31T10:00:21Z"
            }, {
                "number": 2, "name": "Run tests", "status": "in_progress", "conclusion": null,
                "started_at": "2026-12-31T10:00:21Z", "completed_at": null
            }]
        }, {
            "id": 78, "run_id": 481, "name": "upload", "status": "queued",
            "conclusion": null, "started_at": null, "completed_at": null,
            "runner_name": null, "steps": null,
            "html_url": "https://github.com/team/widget/actions/runs/481/job/78"
        }]
    }"#;

    #[test]
    fn parses_github_remotes_and_rejects_other_hosts_and_invalid_slugs() {
        let expected = RepoSlug::parse("team/my.repo-name").unwrap();
        assert_eq!(expected.to_string(), "team/my.repo-name");
        for remote in [
            "git@github.com:team/my.repo-name.git\n",
            "https://github.com/team/my.repo-name",
            "https://GitHub.COM/team/my.repo-name.git/",
            "ssh://git@github.com/team/my.repo-name.git",
        ] {
            assert_eq!(
                parse_github_remote(remote),
                Some(expected.clone()),
                "{remote}"
            );
        }
        for remote in [
            "git@github.com.evil:team/repo.git",
            "https://github.com@elsewhere.com/team/repo.git",
            "https://gitlab.com/team/repo.git",
            "https://github.com/team/r%2Fe.git",
            "https://github.com/team/repo/issues",
            "git@github.com:/team/repo.git",
            "",
        ] {
            assert_eq!(parse_github_remote(remote), None, "{remote}");
        }
        for slug in [
            "",
            "team",
            "/repo",
            "team/",
            "team/..",
            "team/r?foo",
            "team/repo/a",
        ] {
            assert!(RepoSlug::parse(slug).is_err(), "{slug}");
        }
    }

    #[test]
    fn reuses_rate_limit_values_when_headers_are_missing_or_invalid() {
        let mut info = RateLimit::default();
        let mut headers = HeaderMap::new();
        headers.insert("x-ratelimit-remaining", HeaderValue::from_static("0"));
        headers.insert("x-ratelimit-limit", HeaderValue::from_static("5000"));
        headers.insert("x-ratelimit-reset", HeaderValue::from_static("1798711200"));
        info.update(&headers);
        assert_eq!(
            info,
            RateLimit {
                remaining: Some(0),
                limit: Some(5000),
                reset_epoch: Some(1798711200)
            }
        );
        let original = info;
        headers.clear();
        headers.insert("x-ratelimit-limit", HeaderValue::from_static("???"));
        info.update(&headers);
        assert_eq!(info, original);
    }

    #[test]
    fn deserializes_runs_jobs_and_nullable_fields() {
        let run: WorkflowRun = serde_json::from_str::<RunsResponse>(RUNS_JSON)
            .unwrap()
            .workflow_runs
            .remove(0)
            .into();
        assert_eq!(run.display_title, "Improve log indexing");
        assert_eq!(run.run_started_at.unwrap().timestamp(), 1_798_711_205);
        assert_eq!(run.status, RunStatus::InProgress);
        assert_eq!(run.conclusion, None);
        let payload = RUNS_JSON
            .replace("\"main\"", "null")
            .replace("\"in_progress\"", "\"future_status\"");
        let run: WorkflowRun = serde_json::from_str::<RunsResponse>(&payload)
            .unwrap()
            .workflow_runs
            .remove(0)
            .into();
        assert_eq!(run.head_branch, "");
        assert_eq!(run.status, RunStatus::Unknown);

        let jobs = serde_json::from_str::<JobsResponse>(JOBS_JSON)
            .unwrap()
            .jobs
            .into_iter()
            .map(Job::from)
            .collect::<Vec<_>>();
        assert_eq!(jobs[0].steps[0].conclusion, Some(Conclusion::Success));
        assert_eq!(jobs[0].steps[0].elapsed_secs(Utc::now()), Some(6));
        assert_eq!(jobs[0].steps[1].completed_at, None);
        assert_eq!(jobs[1].status, RunStatus::Queued);
        assert_eq!(jobs[1].runner_name, None);
        assert!(jobs[1].steps.is_empty());
    }

    #[test]
    fn estimates_runs_from_successful_nonzero_samples_of_the_same_workflow() {
        let active: WorkflowRun = serde_json::from_str::<RunsResponse>(RUNS_JSON)
            .unwrap()
            .workflow_runs
            .remove(0)
            .into();
        let start = active.run_started_at.unwrap();
        let completed = |seconds, conclusion| WorkflowRun {
            status: RunStatus::Completed,
            conclusion: Some(conclusion),
            updated_at: start + chrono::Duration::seconds(seconds),
            ..active.clone()
        };
        let mut runs = vec![
            active.clone(),
            completed(30, Conclusion::Success),
            completed(80, Conclusion::Success),
            completed(0, Conclusion::Success),
            completed(600, Conclusion::Failure),
            WorkflowRun {
                workflow_id: 29,
                ..active
            },
        ];

        estimate_durations(&mut runs);
        assert_eq!(runs[0].estimated_duration_secs, Some(55));
        assert_eq!(runs[1].estimated_duration_secs, None);
        assert_eq!(runs[5].estimated_duration_secs, None);
        assert_eq!(median(vec![u64::MAX - 2, u64::MAX]), Some(u64::MAX - 1));
        assert_eq!(median(Vec::new()), None);
    }

    #[test]
    fn estimates_jobs_from_history_or_steps() {
        let mut jobs = serde_json::from_str::<JobsResponse>(JOBS_JSON)
            .unwrap()
            .jobs
            .into_iter()
            .map(Job::from)
            .collect::<Vec<_>>();
        estimate_job_durations(&mut jobs, &HashMap::new());
        assert_eq!(jobs[0].estimated_duration_secs, Some(12));
        assert_eq!(jobs[1].estimated_duration_secs, None);

        jobs[1].steps = vec![jobs[0].steps[1].clone()];
        estimate_job_durations(&mut jobs, &HashMap::from([("linux".into(), 60)]));
        assert_eq!(jobs[0].estimated_duration_secs, Some(60));
        assert_eq!(jobs[1].estimated_duration_secs, Some(15));
    }

    fn mock_server() -> TcpListener {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        listener
    }

    fn mock_request(listener: &TcpListener) -> (TcpStream, String) {
        let deadline = Instant::now() + Duration::from_secs(3);
        let stream: TcpStream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        && Instant::now() < deadline =>
                {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("mock server could not accept request: {error}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut request = String::new();
        let mut reader = BufReader::new(&stream);
        loop {
            let mut line = String::new();
            let bytes = reader.read_line(&mut line).unwrap();
            assert_ne!(bytes, 0, "connection closed before end of request headers");
            if line == "\r\n" {
                break;
            }
            request.push_str(&line);
        }
        (stream, request.to_ascii_lowercase())
    }

    fn mock_reply(listener: &TcpListener, status: &str, headers: &str, body: &str) -> String {
        let (mut stream, request) = mock_request(listener);
        write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n{body}",
            body.len()
        )
        .unwrap();
        request
    }

    fn client_for(listener: &TcpListener) -> GitHubClient {
        let mut client = GitHubClient::new(RepoSlug::parse("team/widget").unwrap(), None).unwrap();
        client.api_root = format!("http://{}", listener.local_addr().unwrap());
        client
    }

    #[tokio::test]
    async fn rate_limit_responses_block_every_fetch_without_connecting() {
        for (status, headers, delay) in [
            ("429 Too Many Requests", "Retry-After: 30\r\n".into(), 30),
            (
                "403 Forbidden",
                format!(
                    "Retry-After: invalid\r\nX-RateLimit-Reset: {}\r\n",
                    Utc::now().timestamp() + 45
                ),
                45,
            ),
        ] {
            let listener = mock_server();
            let mut client = client_for(&listener);
            let server_listener = listener.try_clone().unwrap();
            let server = thread::spawn(move || mock_reply(&server_listener, status, &headers, ""));

            let job_id = 77;
            assert!(
                client
                    .fetch_job_log(job_id)
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains(status)
            );
            assert!(
                server
                    .join()
                    .unwrap()
                    .starts_with("get /repos/team/widget/actions/jobs/77/logs ")
            );
            let remaining = client.backoff_remaining().unwrap();
            assert!(remaining > Duration::from_secs(delay - 5));
            assert!(remaining <= Duration::from_secs(delay));
            tokio::time::timeout(Duration::from_secs(1), async {
                for error in [
                    client.fetch_runs(10).await.unwrap_err(),
                    client.fetch_jobs(481).await.unwrap_err(),
                    client.fetch_job_log(job_id).await.unwrap_err(),
                ] {
                    assert!(error.to_string().contains("paused"));
                }
            })
            .await
            .expect("backoff must return before performing any I/O");
            assert_eq!(
                listener.accept().unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
        }
    }

    #[tokio::test]
    async fn backs_off_after_transport_and_server_failures_and_resets_on_success() {
        let listener = mock_server();
        let mut client = client_for(&listener);
        let server = thread::spawn(move || {
            let (stream, _) = mock_request(&listener);
            drop(stream);
            for _ in 0..5 {
                mock_reply(&listener, "503 Service Unavailable", "", "");
            }
            mock_reply(&listener, "304 Not Modified", "", "");
            mock_reply(&listener, "503 Service Unavailable", "", "");
            mock_reply(&listener, "200 OK", "", "");
            mock_reply(&listener, "503 Service Unavailable", "", "");
        });

        for delay in [5, 10, 20, 40, 60, 60] {
            assert!(client.fetch_runs(10).await.is_err());
            let remaining = client.backoff_remaining().unwrap();
            assert!(remaining > Duration::from_secs(delay - 1));
            assert!(remaining <= Duration::from_secs(delay));
            client.request_state.get_mut().unwrap().backoff_until = Some(Instant::now());
            assert_eq!(client.backoff_remaining(), None);
        }
        assert!(client.fetch_runs(10).await.unwrap().is_none());
        assert!(client.fetch_runs(10).await.is_err());
        assert_eq!(
            client.request_state.get_mut().unwrap().consecutive_failures,
            1
        );
        client.request_state.get_mut().unwrap().backoff_until = None;
        assert_eq!(client.fetch_job_log(77).await.unwrap(), "");
        assert!(client.fetch_runs(10).await.is_err());
        assert_eq!(
            client.request_state.get_mut().unwrap().consecutive_failures,
            1
        );
        server.join().unwrap();
    }

    #[tokio::test]
    async fn evicts_old_etags_when_the_cache_reaches_capacity() {
        let listener = mock_server();
        let mut client = client_for(&listener);
        let server = thread::spawn(move || {
            for _ in 0..=MAX_ETAGS {
                let request = mock_reply(&listener, "200 OK", "ETag: \"runs\"\r\n", RUNS_JSON);
                assert!(!request.contains("if-none-match:"));
            }
            let newest = mock_reply(&listener, "304 Not Modified", "", "");
            assert!(newest.contains("if-none-match: \"runs\""));
            let oldest = mock_reply(&listener, "200 OK", "ETag: \"runs\"\r\n", RUNS_JSON);
            assert!(!oldest.contains("if-none-match:"));
        });
        for size in 1..=(MAX_ETAGS + 1) as u8 {
            assert!(client.fetch_runs(size).await.unwrap().is_some());
            assert_eq!(client.etags.entries.len(), usize::from(size).min(MAX_ETAGS));
        }
        assert!(
            client
                .fetch_runs((MAX_ETAGS + 1) as u8)
                .await
                .unwrap()
                .is_none()
        );
        assert!(client.fetch_runs(1).await.unwrap().is_some());
        server.join().unwrap();
    }

    fn jobs_payload(first_id: usize, len: usize, total: usize, complete: bool) -> String {
        let jobs = (first_id..first_id + len)
            .map(|id| {
                serde_json::json!({
                    "id": id, "run_id": 481, "name": format!("job-{id}"),
                    "status": if complete { "completed" } else { "in_progress" },
                    "conclusion": complete.then_some("success"),
                    "started_at": "2026-12-31T10:00:15Z",
                    "completed_at": complete.then_some("2026-12-31T10:01:15Z"),
                    "html_url": "https://github.com/team/widget/actions/runs/481"
                })
            })
            .collect::<Vec<_>>();
        serde_json::json!({ "total_count": total, "jobs": jobs }).to_string()
    }

    #[tokio::test]
    async fn paginates_jobs_and_reuses_unchanged_later_pages() {
        let listener = mock_server();
        let mut client = client_for(&listener);
        let server = thread::spawn(move || {
            let first = jobs_payload(1, 100, 101, false);
            let second = jobs_payload(101, 1, 101, false);
            for (first_etag, expected_first_etag) in
                [("one", None), ("new", Some("one")), ("last", None)]
            {
                let request = mock_reply(
                    &listener,
                    "200 OK",
                    &format!("ETag: \"{first_etag}\"\r\n"),
                    &first,
                );
                assert!(
                    request
                        .starts_with("get /repos/team/widget/actions/runs/481/jobs?per_page=100 ")
                );
                if let Some(expected) = expected_first_etag {
                    assert!(request.contains(&format!("if-none-match: \"{expected}\"")));
                } else {
                    assert!(!request.contains("if-none-match:"));
                }
                let request = if first_etag == "one" {
                    let request = mock_reply(&listener, "200 OK", "ETag: \"two\"\r\n", &second);
                    assert!(!request.contains("if-none-match:"));
                    request
                } else {
                    let request = mock_reply(&listener, "304 Not Modified", "", "");
                    assert!(request.contains("if-none-match: \"two\""));
                    request
                };
                assert!(request.starts_with(
                    "get /repos/team/widget/actions/runs/481/jobs?per_page=100&page=2 "
                ));
            }
            let request = mock_reply(&listener, "304 Not Modified", "", "");
            assert!(
                request.starts_with("get /repos/team/widget/actions/runs/481/jobs?per_page=100 ")
            );
            assert!(request.contains("if-none-match: \"last\""));
        });
        for _ in 0..2 {
            let jobs = client.fetch_jobs(481).await.unwrap().unwrap();
            assert!(jobs.iter().map(|job| job.id).eq(1..=101));
        }
        client.invalidate_jobs_etag(481);
        assert_eq!(client.fetch_jobs(481).await.unwrap().unwrap().len(), 101);
        assert!(client.fetch_jobs(481).await.unwrap().is_none());
        server.join().unwrap();
    }

    #[tokio::test]
    async fn retries_job_pagination_when_a_later_page_fails() {
        let listener = mock_server();
        let mut client = client_for(&listener);
        let server = thread::spawn(move || {
            let first = jobs_payload(1, 100, 101, false);
            let second = jobs_payload(101, 1, 101, false);
            for (status, body) in [
                ("500 Internal Server Error", ""),
                ("200 OK", second.as_str()),
            ] {
                let request = mock_reply(&listener, "200 OK", "ETag: \"one\"\r\n", &first);
                assert!(!request.contains("if-none-match:"));
                let request = mock_reply(&listener, status, "", body);
                assert!(request.contains("&page=2 "));
            }
        });
        assert!(client.fetch_jobs(481).await.is_err());
        client.request_state.get_mut().unwrap().backoff_until = None;
        assert_eq!(client.fetch_jobs(481).await.unwrap().unwrap().len(), 101);
        server.join().unwrap();
    }

    #[tokio::test]
    async fn caps_job_pages_and_evicts_old_job_duration_history() {
        let listener = mock_server();
        let mut client = client_for(&listener);
        let server = thread::spawn(move || {
            for page in 1..=MAX_JOB_PAGES {
                let jobs = jobs_payload(1 + (page - 1) * 100, 100, 1001, true);
                let request = mock_reply(&listener, "200 OK", "", &jobs);
                if page > 1 {
                    assert!(request.contains(&format!("&page={page} ")));
                }
            }
            for id in [1, 1000] {
                let jobs = jobs_payload(id, 1, 1, false);
                let request = mock_reply(&listener, "200 OK", "", &jobs);
                assert!(!request.contains("&page="));
            }
        });
        let jobs = client.fetch_jobs(481).await.unwrap().unwrap();
        assert_eq!(jobs.len(), 1000);
        assert_eq!(client.job_samples.entries.len(), MAX_JOB_HISTORY);
        for (run_id, estimate) in [(482, None), (483, Some(60))] {
            let jobs = client.fetch_jobs(run_id).await.unwrap().unwrap();
            assert_eq!(jobs[0].estimated_duration_secs, estimate);
        }
        server.join().unwrap();
    }

    #[tokio::test]
    async fn stops_job_pagination_at_an_empty_short_or_complete_page() {
        let listener = mock_server();
        let mut client = client_for(&listener);
        let server = thread::spawn(move || {
            for (length, total) in [(0, 0), (99, 101), (100, 100)] {
                let request = mock_reply(
                    &listener,
                    "200 OK",
                    "",
                    &jobs_payload(1, length, total, false),
                );
                assert!(!request.contains("&page="));
            }
        });
        for length in [0, 99, 100] {
            assert_eq!(client.fetch_jobs(481).await.unwrap().unwrap().len(), length);
        }
        server.join().unwrap();
    }

    #[tokio::test]
    async fn streams_logs_and_truncates_only_beyond_the_byte_limit() {
        let listener = mock_server();
        let client = client_for(&listener);
        let server = thread::spawn(move || {
            for truncate in [false, true] {
                let (mut stream, _) = mock_request(&listener);
                stream.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n").unwrap();
                let block = [b'a'; 64 * 1024];
                for _ in 1..MAX_LOG_BYTES / block.len() {
                    write!(stream, "{:x}\r\n", block.len()).unwrap();
                    stream.write_all(&block).unwrap();
                    stream.write_all(b"\r\n").unwrap();
                }
                let tail = if truncate { "€".as_bytes() } else { b"a" };
                write!(stream, "{:x}\r\n", block.len() - 1 + tail.len()).unwrap();
                stream.write_all(&block[..block.len() - 1]).unwrap();
                stream.write_all(tail).unwrap();
                stream.write_all(b"\r\n0\r\n\r\n").unwrap();
            }
        });
        let exact = client.fetch_job_log(77).await.unwrap();
        assert_eq!(exact.len(), MAX_LOG_BYTES);
        assert!(exact.bytes().all(|byte| byte == b'a'));
        drop(exact);

        let truncated = client.fetch_job_log(78).await.unwrap();
        assert_eq!(
            &truncated[MAX_LOG_BYTES - 1..],
            format!("\n{LOG_TRUNCATION_NOTICE}")
        );
        assert!(
            truncated.as_bytes()[..MAX_LOG_BYTES - 1]
                .iter()
                .all(|&byte| byte == b'a')
        );
        server.join().unwrap();
    }

    #[tokio::test]
    async fn uses_endpoint_etags_and_retains_rate_limits_for_304() {
        let listener = mock_server();
        let mut client = GitHubClient::new(
            RepoSlug::parse("team/widget").unwrap(),
            Some("test-token".into()),
        )
        .unwrap();
        client.api_root = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let first = mock_reply(
                &listener,
                "200 OK",
                "ETag: W/\"runs1\"\r\nX-RateLimit-Remaining: 23\r\n",
                RUNS_JSON,
            );
            assert!(first.starts_with("get /repos/team/widget/actions/runs?per_page=10 "));
            for header in [
                "user-agent: actions-tui/0.1",
                "accept: application/vnd.github+json",
                "x-github-api-version: 2022-11-28",
                "authorization: bearer test-token",
                "accept-encoding: gzip",
            ] {
                assert!(first.contains(header), "{header}");
            }
            assert!(!first.contains("if-none-match:"));
            let second = mock_reply(&listener, "304 Not Modified", "", "");
            assert!(second.contains("if-none-match: w/\"runs1\""));
            let third = mock_reply(
                &listener,
                "200 OK",
                "ETag: \"jobs1\"\r\nX-RateLimit-Remaining: 22\r\n",
                JOBS_JSON,
            );
            assert!(
                third.starts_with("get /repos/team/widget/actions/runs/481/jobs?per_page=100 ")
            );
            assert!(!third.contains("if-none-match:"));
            let fourth = mock_reply(&listener, "304 Not Modified", "", "");
            assert!(fourth.contains("if-none-match: \"jobs1\""));
            let fifth = mock_reply(&listener, "200 OK", "", r#"{"workflow_runs":[]}"#);
            assert!(fifth.starts_with("get /repos/team/widget/actions/runs?per_page=20 "));
            assert!(!fifth.contains("if-none-match:"));
        });

        assert_eq!(client.fetch_runs(10).await.unwrap().unwrap().len(), 1);
        assert_eq!(client.rate_limit().remaining, Some(23));
        assert!(client.fetch_runs(10).await.unwrap().is_none());
        assert_eq!(client.rate_limit().remaining, Some(23));
        assert_eq!(client.fetch_jobs(481).await.unwrap().unwrap().len(), 2);
        assert_eq!(client.rate_limit().remaining, Some(22));
        assert!(client.fetch_jobs(481).await.unwrap().is_none());
        assert_eq!(client.fetch_runs(20).await.unwrap(), Some(Vec::new()));
        server.join().unwrap();
    }

    #[tokio::test]
    async fn carries_job_history_across_runs_and_deduplicates_repeated_samples() {
        let listener = mock_server();
        let mut client = GitHubClient::new(RepoSlug::parse("team/widget").unwrap(), None).unwrap();
        client.api_root = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let mut payload: serde_json::Value = serde_json::from_str(JOBS_JSON).unwrap();
            payload["jobs"][0]["status"] = "completed".into();
            payload["jobs"][0]["conclusion"] = "success".into();
            payload["jobs"][0]["completed_at"] = "2026-12-31T10:01:15Z".into();
            for _ in 0..2 {
                mock_reply(&listener, "200 OK", "", &payload.to_string());
            }
            payload["jobs"][0]["id"] = 79.into();
            payload["jobs"][0]["run_id"] = 480.into();
            payload["jobs"][0]["completed_at"] = "2026-12-31T10:00:45Z".into();
            mock_reply(&listener, "200 OK", "", &payload.to_string());
            mock_reply(&listener, "200 OK", "", &JOBS_JSON.replace("481", "482"));
        });

        assert!(!client.fetch_jobs(481).await.unwrap().unwrap()[0].is_active());
        client.fetch_jobs(481).await.unwrap();
        client.fetch_jobs(480).await.unwrap();
        assert_eq!(
            client.fetch_jobs(482).await.unwrap().unwrap()[0].estimated_duration_secs,
            Some(45)
        );
        server.join().unwrap();
    }

    #[tokio::test]
    async fn downloads_log_across_origins_without_forwarding_credentials() {
        let api = mock_server();
        let storage = mock_server();
        let mut client = GitHubClient::new(
            RepoSlug::parse("team/widget").unwrap(),
            Some("test-token".into()),
        )
        .unwrap();
        client.api_root = format!("http://{}", api.local_addr().unwrap());
        let location = format!(
            "Location: http://{}/job.txt\r\n",
            storage.local_addr().unwrap()
        );
        let server = thread::spawn(move || {
            let request = mock_reply(&api, "302 Found", &location, "");
            assert!(request.starts_with("get /repos/team/widget/actions/jobs/77/logs "));
            assert!(request.contains("authorization: bearer test-token"));
            let redirected = mock_reply(&storage, "200 OK", "", "log content\n");
            assert!(redirected.starts_with("get /job.txt "));
            assert!(!redirected.contains("authorization:"));
        });

        assert_eq!(client.fetch_job_log(77).await.unwrap(), "log content\n");
        server.join().unwrap();
    }
}
