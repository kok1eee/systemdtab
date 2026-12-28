mod add;
mod apply;
mod completions;
mod config;
mod cron;
mod disable;
mod doctor;
mod edit;
mod enable;
mod export;
mod init;
mod list;
mod logs;
mod oomd;
mod parse_unit;
mod remove;
mod restart;
mod run;
mod sdtabfile;
mod status;
mod systemctl;
mod unit;
mod upgrade;

use anyhow::Result;
use clap::{Parser, Subcommand, ValueEnum};

#[derive(Parser)]
#[command(
    name = "sdtab",
    version,
    about = "systemd timer management made simple"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Clone, ValueEnum)]
pub enum SortOrder {
    Time,
    Name,
}

#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)]
enum Commands {
    /// Initialize sdtab (enable linger, create directories)
    Init {
        /// Slack webhook URL for failure notifications
        #[arg(long)]
        slack_webhook: Option<String>,
        /// Slack user/group ID to mention in notifications (e.g., U0123456789)
        #[arg(long)]
        slack_mention: Option<String>,
        /// Absolute path to a command to run on failure (replaces the Slack curl template)
        #[arg(long)]
        on_failure_command: Option<String>,
        /// Install the optional Claude Code command file (~/.claude/commands/sdtab.md)
        #[arg(long)]
        install_skill: bool,
    },
    /// Add a new timer or service, syncing it into Sdtabfile.toml if that workflow is adopted
    ///
    /// sdtab add "<schedule>" "<command>"
    /// Use @service for persistent daemons: sdtab add "@service" "<command>"
    Add(add::AddOptions),
    /// Add a new timer or service without touching Sdtabfile.toml (throwaway/experimental units)
    ///
    /// Same arguments as `add`. Use this when you don't want the unit promoted to the
    /// declarative source of truth yet.
    Draft(add::AddOptions),
    /// List all managed timers and services
    List {
        /// Output as JSON
        #[arg(long)]
        json: bool,
        /// Sort order: time (default, next run) or name
        #[arg(long, value_enum, default_value_t = SortOrder::Time)]
        sort: SortOrder,
    },
    /// Remove a timer or service
    Remove {
        /// Timer/service name to remove
        name: String,
    },
    /// Edit unit files with $EDITOR
    Edit {
        /// Timer/service name to edit
        name: String,
    },
    /// Show logs for a timer or service
    ///
    /// Pass a unit name for single-unit logs, or --all / --failed to aggregate
    /// across all sdtab-managed units.
    Logs {
        /// Timer/service name (omit together with --all or --failed)
        name: Option<String>,
        /// Follow log output (tail -f)
        #[arg(short, long)]
        follow: bool,
        /// Number of log lines to show
        #[arg(short = 'n', long, default_value = "50")]
        lines: u32,
        /// Filter by priority (emerg/alert/crit/err/warning/notice/info/debug)
        #[arg(short, long)]
        priority: Option<String>,
        /// Aggregate logs across all sdtab-managed units
        #[arg(long)]
        all: bool,
        /// Aggregate logs only for units currently in 'failed' state (implies --all)
        #[arg(long)]
        failed: bool,
        /// Show entries newer than the given time spec (e.g. "1 hour ago", "2026-04-20")
        #[arg(long)]
        since: Option<String>,
    },
    /// Restart one or more services
    ///
    /// Supports multiple names and glob patterns (e.g. `myapp-*`).
    /// Timers cannot be restarted; only daemon services are eligible.
    Restart {
        /// Service names or glob patterns. Omit when using --all.
        #[arg(required_unless_present = "all")]
        names: Vec<String>,
        /// Restart all sdtab-managed services (timers excluded)
        #[arg(long)]
        all: bool,
    },
    /// Trigger a unit once manually (ignores timer schedule)
    Run {
        /// Timer/service name to run
        name: String,
    },
    /// Show detailed status of a timer or service
    Status {
        /// Timer/service name
        name: String,
    },
    /// Enable (start) a timer or service
    Enable {
        /// Timer/service name to enable
        name: String,
    },
    /// Disable (stop) a timer or service without removing
    Disable {
        /// Timer/service name to disable
        name: String,
    },
    /// Export current configuration to TOML
    Export {
        /// Output file path (stdout if omitted)
        #[arg(short, long)]
        output: Option<String>,
    },
    /// Apply configuration from a TOML file
    Apply {
        /// Path to Sdtabfile.toml
        file: String,
        /// Remove units not in the file
        #[arg(long)]
        prune: bool,
        /// Show changes without applying
        #[arg(long)]
        dry_run: bool,
        /// Remove OnFailure= from units even when no notification is configured
        #[arg(long)]
        drop_notify: bool,
    },
    /// Upgrade legacy units to the current template version via drop-in overrides.
    ///
    /// Legacy units (generated by an older sdtab) still work but miss newer
    /// template directives. `sdtab upgrade` injects the missing directives as
    /// systemd drop-ins and bumps the `# sdtab:template_version=N` comment,
    /// without restarting the units.
    Upgrade {
        /// Upgrade a specific unit only (default: upgrade all legacy units)
        name: Option<String>,
        /// Show what would be upgraded without making any changes
        #[arg(long)]
        dry_run: bool,
    },
    /// Run health checks (linger, unit dir, systemctl, config, failed units)
    Doctor,
    /// Manage global systemd-oomd policy (drop-ins + enable + runtime apply)
    Oomd {
        #[command(subcommand)]
        cmd: oomd::OomdCommand,
    },
    /// Generate shell completion script (bash/zsh/fish)
    ///
    /// Example: sdtab completions zsh > ~/.zsh/completions/_sdtab
    Completions {
        /// Target shell
        #[arg(value_enum)]
        shell: completions::Shell,
    },
    /// Print managed unit names (one per line), used by shell completion
    #[command(name = "__names", hide = true)]
    Names,
}

fn main() {
    if let Err(e) = run() {
        eprintln!("Error: {}", e);
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Commands::Init {
            slack_webhook,
            slack_mention,
            on_failure_command,
            install_skill,
        } => init::run(
            slack_webhook.as_deref(),
            slack_mention.as_deref(),
            on_failure_command.as_deref(),
            install_skill,
        )?,
        Commands::Add(opts) => add::run(opts)?,
        Commands::Draft(opts) => add::run_no_sync(opts)?,
        Commands::List { json, sort } => list::run(json, sort)?,
        Commands::Remove { name } => remove::run(&name)?,
        Commands::Edit { name } => edit::run(&name)?,
        Commands::Logs {
            name,
            follow,
            lines,
            priority,
            all,
            failed,
            since,
        } => logs::run(
            name.as_deref(),
            follow,
            lines,
            priority,
            all,
            failed,
            since.as_deref(),
        )?,
        Commands::Restart { names, all } => restart::run(&names, all)?,
        Commands::Run { name } => run::run(&name)?,
        Commands::Status { name } => status::run(&name)?,
        Commands::Enable { name } => enable::run(&name)?,
        Commands::Disable { name } => disable::run(&name)?,
        Commands::Export { output } => export::run(output.as_deref())?,
        Commands::Apply {
            file,
            prune,
            dry_run,
            drop_notify,
        } => apply::run(&file, prune, dry_run, drop_notify)?,
        Commands::Upgrade { name, dry_run } => upgrade::run(name.as_deref(), dry_run)?,
        Commands::Doctor => doctor::run()?,
        Commands::Oomd { cmd } => oomd::run(cmd)?,
        Commands::Completions { shell } => completions::run(shell)?,
        Commands::Names => completions::print_names()?,
    }

    Ok(())
}
