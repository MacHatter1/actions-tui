use actions_tui::{
    app,
    github::{self, GitHubClient, RepoSlug},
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
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Cli::parse();
    if args.bench {
        println!("{}", app::run_bench()?);
        return Ok(());
    }
    if args.demo {
        return app::run_demo(None).await;
    }
    let Some(repo) = args.repo.or_else(github::detect_repo_from_git) else {
        return app::run_demo(Some(
            "No GitHub repository detected. Running demo mode.".into(),
        ))
        .await;
    };
    let token = github::resolve_token(args.token);
    let client = GitHubClient::new(repo, token).context("initializing GitHub Actions client")?;
    app::run_github(client, args.poll_secs).await
}
