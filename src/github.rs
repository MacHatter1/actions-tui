use std::{
    collections::HashMap,
    fmt,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use reqwest::{
    Client, Response, StatusCode,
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
    cli_token
        .and_then(nonempty_token)
        .or_else(|| std::env::var("GITHUB_TOKEN").ok().and_then(nonempty_token))
        .or_else(|| std::env::var("GH_TOKEN").ok().and_then(nonempty_token))
        .or_else(gh_auth_token)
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
        fn read<T: std::str::FromStr>(headers: &HeaderMap, name: &str) -> Option<T> {
            headers.get(name)?.to_str().ok()?.parse().ok()
        }

        self.remaining = read(headers, "x-ratelimit-remaining").or(self.remaining);
        self.limit = read(headers, "x-ratelimit-limit").or(self.limit);
        self.reset_epoch = read(headers, "x-ratelimit-reset").or(self.reset_epoch);
    }
}

const API_ROOT: &str = "https://api.github.com";
const HISTORY_LIMIT: usize = 20;

pub struct GitHubClient {
    repo: RepoSlug,
    client: Client,
    api_root: String,
    etags: HashMap<String, String>,
    rate_limit: RateLimit,
    job_samples: HashMap<String, Vec<(DateTime<Utc>, u64, u64)>>,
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
            etags: HashMap::new(),
            rate_limit: RateLimit::default(),
            job_samples: HashMap::new(),
        })
    }

    pub fn repo(&self) -> &RepoSlug {
        &self.repo
    }

    pub fn rate_limit(&self) -> RateLimit {
        self.rate_limit
    }

    pub async fn fetch_runs(&mut self, per_page: u8) -> Result<Option<Vec<WorkflowRun>>> {
        let endpoint = self.endpoint(&format!("runs?per_page={}", per_page.clamp(1, 100)));
        let Some(RunsResponse { workflow_runs }) = self.fetch_conditional(endpoint).await? else {
            return Ok(None);
        };
        let mut runs = workflow_runs
            .into_iter()
            .map(WorkflowRun::from)
            .collect::<Vec<_>>();
        estimate_durations(&mut runs);
        Ok(Some(runs))
    }

    pub async fn fetch_jobs(&mut self, run_id: u64) -> Result<Option<Vec<Job>>> {
        let endpoint = self.endpoint(&format!("runs/{run_id}/jobs?per_page=100"));
        let Some(JobsResponse { jobs }) = self.fetch_conditional(endpoint).await? else {
            return Ok(None);
        };
        let mut jobs = jobs.into_iter().map(Job::from).collect::<Vec<_>>();
        for job in &jobs {
            if job.status == RunStatus::Completed
                && job.conclusion == Some(Conclusion::Success)
                && let (Some(start), Some(end)) = (job.started_at, job.completed_at)
                && let Some(duration) = positive_duration(start, end)
            {
                let samples = self.job_samples.entry(job.name.clone()).or_default();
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
                let samples = self.job_samples.get(&job.name)?;
                let duration = median(samples.iter().map(|&(_, _, duration)| duration).collect())?;
                Some((job.name.clone(), duration))
            })
            .collect();
        estimate_job_durations(&mut jobs, &history);
        Ok(Some(jobs))
    }

    pub async fn fetch_job_log(&self, job_id: u64) -> Result<String> {
        // reqwest strips Authorization when GitHub redirects to the log storage host.
        let response = self
            .client
            .get(self.endpoint(&format!("jobs/{job_id}/logs")))
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .with_context(|| format!("requesting GitHub Actions log for job {job_id}"))?;
        // An error on the storage host may include a signed URL in reqwest's error.
        checked(response)?
            .text()
            .await
            .map_err(reqwest::Error::without_url)
            .context("reading GitHub Actions job log")
    }

    fn endpoint(&self, path: &str) -> String {
        format!("{}/repos/{}/actions/{path}", self.api_root, self.repo)
    }

    async fn fetch_conditional<T: serde::de::DeserializeOwned>(
        &mut self,
        endpoint: String,
    ) -> Result<Option<T>> {
        let mut request = self.client.get(&endpoint);
        if let Some(etag) = self.etags.get(&endpoint) {
            request = request.header(IF_NONE_MATCH, etag);
        }
        let response = request
            .send()
            .await
            .context("requesting GitHub Actions API")?;
        self.rate_limit.update(response.headers());
        let etag = response
            .headers()
            .get(ETAG)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        if response.status() == StatusCode::NOT_MODIFIED {
            if let Some(etag) = etag {
                self.etags.insert(endpoint, etag);
            }
            return Ok(None);
        }

        let data = checked(response)?
            .json()
            .await
            .context("decoding GitHub Actions API response")?;
        match etag {
            Some(etag) => self.etags.insert(endpoint, etag),
            None => self.etags.remove(&endpoint),
        };
        Ok(Some(data))
    }
}

fn checked(response: Response) -> Result<Response> {
    ensure!(
        response.status().is_success(),
        "GitHub Actions request failed with HTTP {}",
        response.status()
    );
    Ok(response)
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

    fn mock_reply(listener: &TcpListener, status: &str, headers: &str, body: &str) -> String {
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut stream: TcpStream = loop {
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
        write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n{body}",
            body.len()
        )
        .unwrap();
        request.to_ascii_lowercase()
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
