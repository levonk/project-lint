use clap::{Parser, Subcommand};
use tracing::{info, Level};
use tracing_subscriber::FmtSubscriber;

mod commands;
mod pnpm_lockfile;

use project_lint_core::utils::Result;

#[derive(Parser)]
#[command(
    name = "project-lint",
    about = "A CLI tool for project linting and file organization",
    version,
    long_about = "Project-lint helps you maintain clean project structure by warning about file placement, git branch issues, and automatically organizing files based on type."
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,

    /// Enable verbose logging
    #[arg(short, long)]
    verbose: bool,
}

#[derive(Subcommand)]
enum Commands {
    /// Initialize project-lint configuration
    Init {
        /// Force overwrite existing configuration
        #[arg(short, long)]
        force: bool,
    },
    /// Run linting checks on the current project
    Lint {
        /// Path to the project root (defaults to current directory)
        #[arg(short, long)]
        path: Option<String>,
        /// Apply automatic fixes to detected issues
        #[arg(long)]
        fix: bool,
        /// Show what would be fixed without making changes
        #[arg(long)]
        dry_run: bool,
        /// Disable a check for this run; may be repeated
        #[arg(long = "disable", value_name = "CHECK")]
        disable: Vec<String>,
    },
    /// Watch for file changes and run linting automatically
    Watch {
        /// Path to the project root (defaults to current directory)
        #[arg(short, long)]
        path: Option<String>,
    },
    /// Configure project-lint settings with a TUI interface
    Configure,
    /// Install hooks for AI coding agents
    InstallHook(commands::install_hook::InstallHookArgs),
    /// View hook call logs
    Logs(commands::logs::LogsArgs),
    /// Run as a hook handler for IDE events
    Hook(commands::hook::HookArgs),
    /// Manage and export policy bundles
    Policy(commands::policy::PolicyArgs),
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    // Setup logging
    let level = if cli.verbose {
        Level::DEBUG
    } else {
        Level::INFO
    };

    let _subscriber = FmtSubscriber::builder()
        .with_max_level(level)
        .with_target(false)
        .with_thread_ids(false)
        .with_thread_names(false)
        .init();

    info!("Starting project-lint");

    match cli.command {
        Commands::Init { force } => {
            commands::init::run(force).await?;
        }
        Commands::Lint {
            path,
            fix,
            dry_run,
            disable,
        } => {
            let project_path = path.unwrap_or_else(|| ".".to_string());
            commands::lint::run(&project_path, fix, dry_run, &disable).await?;
        }
        Commands::Watch { path } => {
            let project_path = path.unwrap_or_else(|| ".".to_string());
            commands::watch::run(&project_path).await?;
        }
        Commands::Configure => {
            commands::configure_cmd::run().await?;
        }
        Commands::InstallHook(args) => {
            commands::install_hook::run(args).await?;
        }
        Commands::Logs(args) => {
            commands::logs::run(args).await?;
        }
        Commands::Hook(args) => {
            commands::hook::run(args).await?;
        }
        Commands::Policy(args) => {
            commands::policy::run(args).await?;
        }
    }

    Ok(())
}
