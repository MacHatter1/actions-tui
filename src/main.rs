use actions_tui::{
    app,
    github::{self, GitHubClient, RepoSlug},
    types::ThemeMode,
};
use anyhow::{Context, Result};
use clap::Parser;

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// GitHub repository, defaulting to the current Git origin.
    #[arg(long, value_name = "OWNER/NAME", value_parser = RepoSlug::parse)]
    repo: Option<RepoSlug>,

    /// GitHub token. Defaults to GITHUB_TOKEN, GH_TOKEN, or gh authentication.
    #[arg(
        long,
        env = "GITHUB_TOKEN",
        value_name = "TOKEN",
        hide_env_values = true
    )]
    token: Option<String>,

    /// Show a simulated repository with live jobs and a large failure log.
    #[arg(long)]
    demo: bool,

    /// Benchmark log indexing and headless rendering, then exit.
    #[arg(long)]
    bench: bool,

    /// Polling interval in seconds while GitHub Actions are active.
    #[arg(long, default_value_t = 5, value_name = "SECONDS")]
    poll_secs: u64,

    /// Color palette for the terminal interface.
    #[arg(long, value_enum, default_value_t = ThemeMode::Dark)]
    theme: ThemeMode,
}

#[tokio::main]
async fn main() -> Result<()> {
    run(Cli::parse()).await
}

async fn run(args: Cli) -> Result<()> {
    if args.bench {
        println!("{}", app::run_bench()?);
        return Ok(());
    }
    if args.demo {
        return app::run_demo(None, args.theme).await;
    }
    let repo = match args.repo {
        Some(repo) => Some(repo),
        None => github::detect_repo_from_git_async().await,
    };
    let Some(repo) = repo else {
        return app::run_demo(
            Some("No GitHub repository detected. Running demo mode.".into()),
            args.theme,
        )
        .await;
    };
    let token = github::resolve_token_async(args.token).await;
    let client = GitHubClient::new(repo, token).context("initializing GitHub Actions client")?;
    app::run_github(client, args.poll_secs, args.theme).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_supported_theme_modes() {
        let default = Cli::try_parse_from(["actions-tui"]).unwrap();
        assert_eq!(default.theme, ThemeMode::Dark);
        for (value, mode) in [
            ("auto", ThemeMode::Auto),
            ("dark", ThemeMode::Dark),
            ("light", ThemeMode::Light),
        ] {
            let args = Cli::try_parse_from(["actions-tui", "--theme", value]).unwrap();
            assert_eq!(args.theme, mode);
        }
        assert!(Cli::try_parse_from(["actions-tui", "--theme", "invalid"]).is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn startup_discovery_child() {
        let Ok(expected) = std::env::var("ACTIONS_TUI_TEST_STARTUP_ERROR") else {
            return;
        };
        let args = Cli::try_parse_from(["actions-tui"]).unwrap();
        let error = run(args).await.unwrap_err();
        assert!(format!("{error:#}").contains(&expected));
    }

    #[cfg(unix)]
    #[test]
    fn startup_discovers_git_and_gh_and_bounds_a_hanging_git() {
        let output = std::process::Command::new("python3")
            .args(["-c", r##"
import os
import pathlib
import subprocess
import sys
import tempfile

with tempfile.TemporaryDirectory() as directory:
    root = pathlib.Path(directory)
    env = {k: v for k, v in os.environ.items() if k not in ("GITHUB_TOKEN", "GH_TOKEN")}
    env["PATH"] = directory
    git, gh = root / "git", root / "gh"
    git.write_text("#!/bin/sh\nprintf 'https://github.com/acme/project.git\\n'\n")
    # A multiline token exercises discovery and fails validation before any network I/O.
    gh.write_text("#!/bin/sh\nprintf 'line one\\nline two\\n'\n")
    for stub in (git, gh):
        stub.chmod(0o700)

    command = [sys.argv[1], "--exact", "tests::startup_discovery_child", "--nocapture"]

    def run(expected):
        env["ACTIONS_TUI_TEST_STARTUP_ERROR"] = expected
        return subprocess.run(
            command, env=env, start_new_session=True, stdin=subprocess.DEVNULL, timeout=4, check=True
        )

    run("invalid GitHub token header")
    git.write_text("#!/bin/sh\nexec /bin/sleep 10\n")
    run("watching for terminal shutdown")
"##])
            .arg(std::env::current_exe().unwrap())
            .output()
            .expect("running startup discovery test with python3");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
