use std::{fmt::Write, sync::OnceLock};

use chrono::{DateTime, Duration, Utc};

use crate::types::{Conclusion, Job, JobStep, RunStatus, WorkflowRun};

const ACTIVE_RUN_ID: u64 = 182_604_391;
const INTEGRATION_JOB_ID: u64 = 503_801_180;
const LOG_LINES: usize = 96_000;
const FIRST_ERROR_LINE: usize = 64_210;
const REPO_URL: &str = "https://github.com/harbor-labs/actions-tui";

struct JobPlan {
    id: u64,
    name: &'static str,
    runner: &'static str,
    offset: i64,
    steps: &'static [(&'static str, i64)],
}

const LINT: JobPlan = JobPlan {
    id: 503_804_601,
    name: "lint & fmt",
    runner: "GitHub Actions 2 · ubuntu-24.04",
    offset: 0,
    steps: &[
        ("Set up job", 3),
        ("Checkout repository", 4),
        ("Restore cargo cache", 4),
        ("cargo fmt --all -- --check", 2),
        ("cargo clippy --all-targets", 20),
    ],
};

const LINUX: JobPlan = JobPlan {
    id: 503_804_602,
    name: "cargo test (linux)",
    runner: "GitHub Actions 4 · ubuntu-24.04",
    offset: 4,
    steps: &[
        ("Set up job", 4),
        ("Checkout repository", 4),
        ("Restore cargo cache", 9),
        ("Compile workspace", 57),
        ("Run unit tests", 48),
        ("Run integration tests", 62),
        ("Save cargo cache", 6),
    ],
};

const MACOS: JobPlan = JobPlan {
    id: 503_804_603,
    name: "cargo test (macos)",
    runner: "GitHub Actions 7 · macos-14",
    offset: 19,
    steps: &[
        ("Set up job", 5),
        ("Checkout repository", 5),
        ("Restore cargo cache", 14),
        ("Compile workspace", 96),
        ("Run unit tests", 66),
        ("Run integration tests", 77),
        ("Save cargo cache", 8),
    ],
};

const RELEASE: JobPlan = JobPlan {
    id: 503_804_604,
    name: "release-artifacts",
    runner: "GitHub Actions 12 · ubuntu-24.04",
    offset: 290,
    steps: &[
        ("Set up job", 3),
        ("Download build artifacts", 9),
        ("Assemble release archives", 45),
        ("Upload release artifacts", 13),
    ],
};

const INTEGRATION: JobPlan = JobPlan {
    id: INTEGRATION_JOB_ID,
    name: "integration-tests",
    runner: "GitHub Actions 6 · ubuntu-24.04",
    offset: 7,
    steps: &[
        ("Set up job", 5),
        ("Checkout repository", 6),
        ("Install Rust stable", 12),
        ("Restore cargo cache", 15),
        ("Compile workspace", 480),
        ("Run integration tests", 442),
    ],
};

const LIVE_JOBS: [&JobPlan; 4] = [&LINT, &LINUX, &MACOS, &RELEASE];

pub struct DemoCluster {
    runs: [WorkflowRun; 5],
    jobs: [Vec<Job>; 5],
    integration_log: OnceLock<String>,
}

impl DemoCluster {
    pub fn new(now: DateTime<Utc>) -> Self {
        let active_start = now - Duration::seconds(36);
        let failed_start = now - Duration::minutes(42);
        let success_start = now - Duration::hours(2);
        let cancelled_start = now - Duration::hours(5);
        let older_start = now - Duration::hours(8);

        let mut active = workflow_run(
            0,
            "main",
            "Stream GitHub Actions job logs",
            active_start,
            360,
            None,
        );
        active.updated_at = now;
        let runs = [
            active,
            workflow_run(
                1,
                "feat/fast-log-viewer",
                "Index large logs in a single pass",
                failed_start,
                967,
                Some(Conclusion::Failure),
            ),
            workflow_run(
                2,
                "main",
                "Cache workspace dependencies",
                success_start,
                352,
                Some(Conclusion::Success),
            ),
            workflow_run(
                3,
                "feat/runner-matrix",
                "Expand the cross-platform test matrix",
                cancelled_start,
                83,
                Some(Conclusion::Cancelled),
            ),
            workflow_run(
                4,
                "main",
                "Add job duration estimates",
                older_start,
                366,
                Some(Conclusion::Success),
            ),
        ];

        let mut integration = planned_job(&INTEGRATION, &runs[1], now);
        finish_with(&mut integration, Conclusion::Failure);

        let mut cancelled = planned_job(&LINUX, &runs[3], runs[3].updated_at);
        cancelled.id = 503_796_050;
        cancelled.html_url = job_url(cancelled.run_id, cancelled.id);
        cancelled.status = RunStatus::Completed;
        cancelled.completed_at = Some(runs[3].updated_at);
        cancelled.estimated_duration_secs = None;
        finish_with(&mut cancelled, Conclusion::Cancelled);

        let jobs = [
            live_jobs(&runs[0], now),
            vec![integration],
            vec![historical_job(&LINUX, &runs[2], 503_798_311)],
            vec![cancelled],
            vec![historical_job(&MACOS, &runs[4], 503_790_642)],
        ];
        Self {
            runs,
            jobs,
            integration_log: OnceLock::new(),
        }
    }

    pub fn tick(&mut self, now: DateTime<Utc>) -> bool {
        let active = &mut self.runs[0];
        if active.status == RunStatus::Completed || now <= active.updated_at {
            return false;
        }

        let jobs = live_jobs(active, now);
        if jobs == self.jobs[0] {
            return false;
        }

        if jobs.iter().all(|job| job.status == RunStatus::Completed) {
            active.status = RunStatus::Completed;
            active.conclusion = Some(Conclusion::Success);
            active.updated_at = jobs
                .iter()
                .filter_map(|job| job.completed_at)
                .max()
                .unwrap_or(now);
            active.estimated_duration_secs = None;
        } else {
            active.updated_at = now;
        }
        self.jobs[0] = jobs;
        true
    }

    pub fn runs(&self) -> &[WorkflowRun] {
        &self.runs
    }

    pub fn jobs_for_run(&self, run_id: u64) -> Vec<Job> {
        self.runs
            .iter()
            .position(|run| run.id == run_id)
            .map_or_else(Vec::new, |index| self.jobs[index].clone())
    }

    pub fn log_for_job(&self, job_id: u64) -> String {
        if job_id == INTEGRATION_JOB_ID {
            return self.integration_log.get_or_init(generate_96k_log).clone();
        }
        let Some(job) = self.jobs.iter().flatten().find(|job| job.id == job_id) else {
            return String::new();
        };

        let mut log = String::new();
        for step in &job.steps {
            let Some(started_at) = step.started_at else {
                break;
            };
            writeln!(log, "{} ##[group]{}", started_at.to_rfc3339(), step.name)
                .expect("writing to String");
            if let Some(completed_at) = step.completed_at {
                let timestamp = completed_at.to_rfc3339();
                let outcome = match step.conclusion {
                    Some(Conclusion::Cancelled) => "The operation was canceled.",
                    _ => "Step completed successfully.",
                };
                writeln!(log, "{timestamp} {outcome}\n{timestamp} ##[endgroup]")
                    .expect("writing to String");
            } else {
                writeln!(log, "{} Running {}", started_at.to_rfc3339(), step.name)
                    .expect("writing to String");
            }
        }
        log
    }
}

fn workflow_run(
    index: u64,
    branch: &str,
    title: &str,
    start: DateTime<Utc>,
    duration: i64,
    conclusion: Option<Conclusion>,
) -> WorkflowRun {
    let id = ACTIVE_RUN_ID - index;
    WorkflowRun {
        id,
        workflow_id: 724_192,
        name: "CI / Build & Test".to_owned(),
        display_title: title.to_owned(),
        head_branch: branch.to_owned(),
        head_sha: format!(
            "{}{:04x}",
            "9d827fa5016f346b069a0eebbc7290d9eb57",
            0x3c29 + index
        ),
        event: if branch == "main" {
            "push"
        } else {
            "pull_request"
        }
        .to_owned(),
        status: if conclusion.is_some() {
            RunStatus::Completed
        } else {
            RunStatus::InProgress
        },
        conclusion,
        run_number: 1_281 - index,
        created_at: start - Duration::seconds(5),
        updated_at: start + Duration::seconds(duration),
        run_started_at: Some(start),
        html_url: format!("{REPO_URL}/actions/runs/{id}"),
        estimated_duration_secs: conclusion.is_none().then_some(duration as u64),
    }
}

fn job_url(run_id: u64, job_id: u64) -> String {
    format!("{REPO_URL}/actions/runs/{run_id}/job/{job_id}")
}

fn live_jobs(run: &WorkflowRun, now: DateTime<Utc>) -> Vec<Job> {
    LIVE_JOBS
        .iter()
        .map(|plan| planned_job(plan, run, now))
        .collect()
}

fn historical_job(plan: &JobPlan, run: &WorkflowRun, id: u64) -> Job {
    let mut job = planned_job(plan, run, run.updated_at);
    job.id = id;
    job.html_url = job_url(run.id, id);
    job
}

fn finish_with(job: &mut Job, conclusion: Conclusion) {
    job.conclusion = Some(conclusion);
    if let Some(step) = job
        .steps
        .iter_mut()
        .rev()
        .find(|step| step.started_at.is_some())
    {
        step.status = RunStatus::Completed;
        step.conclusion = Some(conclusion);
        step.completed_at = job.completed_at;
    }
}

fn planned_job(plan: &JobPlan, run: &WorkflowRun, now: DateTime<Utc>) -> Job {
    let start = run.run_started_at.unwrap_or(run.created_at) + Duration::seconds(plan.offset);
    let mut end = start;
    let steps = plan
        .steps
        .iter()
        .enumerate()
        .map(|(index, &(name, duration))| {
            let step_start = end;
            end += Duration::seconds(duration);
            let status = status_at(now, step_start, end);
            JobStep {
                number: index as u64 + 1,
                name: name.to_owned(),
                status,
                conclusion: (status == RunStatus::Completed).then_some(Conclusion::Success),
                started_at: (now >= step_start).then_some(step_start),
                completed_at: (now >= end).then_some(end),
            }
        })
        .collect();
    let status = status_at(now, start, end);
    Job {
        id: plan.id,
        run_id: run.id,
        name: plan.name.to_owned(),
        status,
        conclusion: (status == RunStatus::Completed).then_some(Conclusion::Success),
        started_at: (now >= start).then_some(start),
        completed_at: (now >= end).then_some(end),
        runner_name: (now >= start).then(|| plan.runner.to_owned()),
        html_url: job_url(run.id, plan.id),
        steps,
        estimated_duration_secs: status
            .is_active()
            .then_some((end - start).num_seconds() as u64),
    }
}

fn status_at(now: DateTime<Utc>, start: DateTime<Utc>, end: DateTime<Utc>) -> RunStatus {
    if now < start {
        RunStatus::Queued
    } else if now < end {
        RunStatus::InProgress
    } else {
        RunStatus::Completed
    }
}

pub fn generate_96k_log() -> String {
    const CRATES: [&str; 10] = [
        "serde",
        "tokio",
        "tracing",
        "rustls",
        "reqwest",
        "ratatui",
        "crossterm",
        "actions_tui",
        "log_index",
        "integration_tests",
    ];
    const TESTS: [&str; 8] = [
        "fixture::parses_runner_output",
        "github::handles_retries",
        "logs::indexes_groups",
        "logs::handles_utf8_boundaries",
        "render::wraps_terminal_rows",
        "layout::restores_panel_order",
        "search::highlights_matches",
        "workflow::updates_job_status",
    ];
    let mut log = String::with_capacity(LOG_LINES * 98);
    for line in 1..=LOG_LINES {
        let millis = (line - 1) * 10;
        let minutes = millis / 60_000;
        let seconds = (millis / 1000) % 60;
        let fraction = millis % 1000;
        write!(
            log,
            "2026-12-31T10:{minutes:02}:{seconds:02}.{fraction:03}0000Z "
        )
        .expect("writing to String");
        match line {
            1 => log.push_str("Current runner version: '2.329.0'"),
            2 => log.push_str("##[group]Runner Image"),
            3 => log.push_str("Image: ubuntu-24.04"),
            4 => log.push_str("##[endgroup]"),
            5 => log.push_str("##[group]Run actions/checkout@v4"),
            120 => log.push_str("##[endgroup]"),
            121 => log.push_str("##[group]Run cargo test --workspace --all-features --no-fail-fast"),
            270 => log.push_str("\x1b[1;33mwarning\x1b[0m: unused import: `std::path::PathBuf`"),
            271 => log.push_str("  --> crates/log-index/src/reader.rs:12:5"),
            272 => log.push_str("12 | use std::path::PathBuf;"),
            273 => log.push_str("   |     ^^^^^^^^^^^^^^^^^^"),
            51_800 => log.push_str("\x1b[1;32m    Finished\x1b[0m `test` profile [unoptimized + debuginfo]"),
            51_801 => log.push_str("     Running tests/workflow_log.rs (target/debug/deps/workflow_log-7ac18a1d48f55c90)"),
            FIRST_ERROR_LINE => log.push_str("##[error]\x1b[1;31merror[E0308]\x1b[0m: mismatched types"),
            64_211 => log.push_str("  --> tests/fixtures/compile_fail/wrong_offset.rs:28:23"),
            64_212 => log.push_str("   |"),
            64_213 => log.push_str("28 |     viewer.jump_to(offset);"),
            64_214 => log.push_str("   |            ------- ^^^^^^ expected `usize`, found `Option<usize>`"),
            64_215 => log.push_str("   |            |"),
            64_216 => log.push_str("   |            arguments to this method are incorrect"),
            64_217 => log.push_str("test logs::fixture_compiles ... \x1b[31mFAILED\x1b[0m"),
            64_218 => log.push_str("     Running remaining workspace suites (--no-fail-fast)"),
            95_997 => log.push_str("test result: FAILED. 359 passed; 1 failed; 0 ignored"),
            95_998 => log.push_str("##[endgroup]"),
            95_999 => log.push_str("##[error]Process completed with exit code 101."),
            LOG_LINES => log.push_str("Cleaning up orphan processes"),
            n if n < 120 => write!(log, "Receiving objects: {n}/120").expect("writing to String"),
            n if n < 51_800 => {
                let name = CRATES[n % CRATES.len()];
                match n % 9 {
                    0 => write!(log, "\x1b[1;32m   Compiling\x1b[0m {name} v0.1.0"),
                    1 => write!(log, "       Fresh {name} (dependency artifacts restored)"),
                    2 => write!(log, "       Dirty {name}: build inputs changed"),
                    _ => write!(log, "      rustc: {name} compiled codegen unit {} ({:x})", n % 64, n * 337),
                }.expect("writing to String");
            }
            n => {
                let name = TESTS[n % TESTS.len()];
                match n % 6 {
                    0 => write!(log, "test {name}::case_{n:05} ... \x1b[32mok\x1b[0m"),
                    1 => write!(log, "DEBUG actions_tui::test: {name} fixture={n:05} ready"),
                    2 => write!(log, "TRACE log_index: scanned chunk {} (4096 bytes)", n % 8192),
                    _ => write!(log, "DEBUG actions_tui::test: {name} event={n:05} assertions passed"),
                }.expect("writing to String");
            }
        }
        log.push('\n');
    }
    log
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log_index::LogIndex;

    fn fixed_time() -> DateTime<Utc> {
        "2026-12-31T11:00:00Z".parse().unwrap()
    }

    #[test]
    fn benchmark_log_has_exactly_96000_lines_and_error_after_warning() {
        let log = generate_96k_log();
        assert_eq!(log.lines().count(), LOG_LINES);
        assert!(log.contains("\x1b[1;33mwarning"));
        assert_eq!(generate_96k_log(), log);
        let index = LogIndex::from_text(log);
        assert_eq!(index.warning_lines().first(), Some(&269));
        assert_eq!(index.first_error(), Some(FIRST_ERROR_LINE - 1));
        let error = index.display_line(FIRST_ERROR_LINE - 1).unwrap();
        assert!(error.contains("##[error]error[E0308]: mismatched types"));
        assert!(
            index
                .display_line(FIRST_ERROR_LINE + 6)
                .unwrap()
                .contains("FAILED")
        );
    }

    #[test]
    fn exposes_five_runs_and_the_failed_job_log() {
        let demo = DemoCluster::new(fixed_time());
        let runs = demo.runs();
        assert_eq!(runs.len(), 5);
        assert_eq!(runs[0].status, RunStatus::InProgress);
        assert_eq!(runs[0].head_branch, "main");
        assert_eq!(runs[1].head_branch, "feat/fast-log-viewer");
        assert_eq!(
            runs.iter().map(|run| run.conclusion).collect::<Vec<_>>(),
            vec![
                None,
                Some(Conclusion::Failure),
                Some(Conclusion::Success),
                Some(Conclusion::Cancelled),
                Some(Conclusion::Success)
            ]
        );
        let failed = demo.jobs_for_run(runs[1].id);
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].name, "integration-tests");
        assert!(failed[0].is_failed());
        assert_eq!(
            failed[0].steps.last().unwrap().conclusion,
            Some(Conclusion::Failure)
        );
        let index = LogIndex::from_text(demo.log_for_job(failed[0].id));
        assert_eq!(index.line_count(), LOG_LINES);
        assert_eq!(index.first_error(), Some(FIRST_ERROR_LINE - 1));
        assert!(demo.jobs_for_run(0).is_empty());
        assert!(demo.log_for_job(0).is_empty());
    }

    #[test]
    fn tick_advances_steps_and_completes_at_exact_boundaries() {
        let now = fixed_time();
        let mut demo = DemoCluster::new(now);
        let jobs = demo.jobs_for_run(ACTIVE_RUN_ID);
        assert_eq!(
            jobs.iter().map(|job| job.status).collect::<Vec<_>>(),
            [
                RunStatus::Completed,
                RunStatus::InProgress,
                RunStatus::InProgress,
                RunStatus::Queued,
            ]
        );
        assert_eq!(jobs[1].steps[3].status, RunStatus::InProgress);
        assert_eq!(jobs[1].steps[4].status, RunStatus::Queued);
        assert_eq!(jobs[3].started_at, None);
        assert!(demo.log_for_job(jobs[3].id).is_empty());
        assert!(!demo.tick(now));
        assert!(!demo.tick(now - Duration::seconds(1)));

        let start = demo.runs()[0].run_started_at.unwrap();
        assert!(demo.tick(start + Duration::seconds(77)));
        assert_eq!(
            demo.jobs_for_run(ACTIVE_RUN_ID)[1].steps[3].status,
            RunStatus::InProgress
        );
        assert!(demo.tick(start + Duration::seconds(78)));
        let linux = &demo.jobs_for_run(ACTIVE_RUN_ID)[1];
        assert_eq!(linux.steps[3].status, RunStatus::Completed);
        assert_eq!(linux.steps[4].status, RunStatus::InProgress);
        assert!(
            demo.log_for_job(linux.id)
                .contains("Running Run unit tests")
        );

        assert!(demo.tick(start + Duration::seconds(289)));
        assert_eq!(
            demo.jobs_for_run(ACTIVE_RUN_ID)[3].status,
            RunStatus::Queued
        );
        assert!(demo.tick(start + Duration::seconds(290)));
        assert_eq!(
            demo.jobs_for_run(ACTIVE_RUN_ID)[3].status,
            RunStatus::InProgress
        );
        assert!(demo.tick(start + Duration::seconds(359)));
        assert_eq!(demo.runs()[0].status, RunStatus::InProgress);
        assert!(demo.tick(start + Duration::seconds(360)));
        assert_eq!(demo.runs()[0].conclusion, Some(Conclusion::Success));
        assert_eq!(demo.runs()[0].elapsed_secs(now), 360);
        assert!(
            demo.jobs_for_run(ACTIVE_RUN_ID)
                .iter()
                .all(|job| job.status == RunStatus::Completed)
        );
        assert!(!demo.tick(start + Duration::seconds(361)));
    }
}
