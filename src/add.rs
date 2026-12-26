use std::fs;
use std::path::Path;

use anyhow::{bail, Context, Result};
use clap::Args;

use crate::{config, cron, export, init, systemctl, unit};

#[derive(Args)]
pub struct AddOptions {
    /// Schedule: cron expression, @daily, @reboot, @service, etc.
    pub schedule: String,
    /// Command to execute
    pub command: String,
    /// Timer/service name (auto-generated from command if omitted)
    #[arg(long)]
    pub name: Option<String>,
    /// Working directory (defaults to current directory)
    #[arg(long)]
    pub workdir: Option<String>,
    /// Description
    #[arg(long)]
    pub description: Option<String>,
    /// Environment file path
    #[arg(long)]
    pub env_file: Option<String>,
    /// Restart policy: always, on-failure, no (@service only, default: always)
    #[arg(long)]
    pub restart: Option<String>,
    /// Memory limit (e.g., 512M, 1G)
    #[arg(long)]
    pub memory_max: Option<String>,
    /// CPU quota (e.g., 50%, 200%)
    #[arg(long)]
    pub cpu_quota: Option<String>,
    /// I/O weight: 1-10000 (default: 100, lower = less I/O)
    #[arg(long)]
    pub io_weight: Option<String>,
    /// systemd-oomd memory-pressure kill policy for this unit (auto|kill)
    #[arg(long)]
    pub managed_oom_memory_pressure: Option<String>,
    /// systemd-oomd swap-usage kill policy for this unit (auto|kill)
    #[arg(long)]
    pub managed_oom_swap: Option<String>,
    /// Timeout for stopping the process (e.g., 30s, 5m)
    #[arg(long)]
    pub timeout_stop: Option<String>,
    /// Command to run before ExecStart
    #[arg(long)]
    pub exec_start_pre: Option<String>,
    /// Command to run after process stops
    #[arg(long)]
    pub exec_stop_post: Option<String>,
    /// Max log level to store (emerg/alert/crit/err/warning/notice/info/debug)
    #[arg(long)]
    pub log_level_max: Option<String>,
    /// Randomized delay for timer trigger (e.g., 5m, 30s). Timer only
    #[arg(long)]
    pub random_delay: Option<String>,
    /// Environment variables (e.g., --env "PATH=/usr/bin" --env "FOO=bar"). Repeatable
    #[arg(long)]
    pub env: Vec<String>,
    /// Disable failure notification for this unit
    #[arg(long)]
    pub no_notify: bool,
    /// Wrap ExecStart with an env-injection tool (e.g. "ssmm")
    #[arg(long)]
    pub env_from: Option<String>,
    /// Preview generated unit files without creating them
    #[arg(long)]
    pub dry_run: bool,
}

/// Add a unit and sync it into Sdtabfile.toml if the declarative workflow is adopted.
pub fn run(opts: AddOptions) -> Result<()> {
    run_impl(opts, true)
}

/// Add a unit without touching Sdtabfile.toml (original imperative-only behavior).
/// Useful for throwaway/experimental units you don't want to promote to the source of truth yet.
pub fn run_no_sync(opts: AddOptions) -> Result<()> {
    run_impl(opts, false)
}

fn run_impl(opts: AddOptions, sync: bool) -> Result<()> {
    warn_cgroups_v2(&opts);
    validate_managed_oom(&opts)?;
    init::validate_env_from(opts.env_from.as_deref())?;
    let parsed = cron::parse(&opts.schedule)?;
    if parsed.is_service {
        run_service(opts, sync)
    } else {
        run_timer(opts, parsed, sync)
    }
}

fn warn_cgroups_v2(opts: &AddOptions) {
    let needs_v2 = opts.memory_max.is_some()
        || opts.cpu_quota.is_some()
        || opts.io_weight.is_some()
        || opts.managed_oom_memory_pressure.is_some()
        || opts.managed_oom_swap.is_some();
    if needs_v2 && !Path::new("/sys/fs/cgroup/cgroup.controllers").exists() {
        eprintln!("Warning: --memory-max, --cpu-quota, --io-weight require cgroups v2.");
        eprintln!("  cgroups v2 is not available on this system.");
        eprintln!("  Resource limits may be silently ignored.");
    }
}

/// systemd-oomd ManagedOOM* directives only accept "auto" or "kill".
fn validate_managed_oom(opts: &AddOptions) -> Result<()> {
    for (flag, val) in [
        (
            "--managed-oom-memory-pressure",
            &opts.managed_oom_memory_pressure,
        ),
        ("--managed-oom-swap", &opts.managed_oom_swap),
    ] {
        if let Some(v) = val {
            if v != "auto" && v != "kill" {
                bail!("Invalid {} '{}'. Must be 'auto' or 'kill'", flag, v);
            }
        }
    }
    Ok(())
}

fn run_timer(opts: AddOptions, parsed: cron::CronSchedule, sync: bool) -> Result<()> {
    let is_manual = parsed.display.as_deref() == Some("@manual");
    if let Some(ref path) = opts.env_file {
        if !Path::new(path).exists() {
            bail!("Environment file not found: {}", path);
        }
    }

    let dry_run = opts.dry_run;
    let no_notify = opts.no_notify;
    let name = opts
        .name
        .unwrap_or_else(|| unit::derive_name(&opts.command));

    let unit_dir = init::unit_dir()?;
    let service_path = Path::new(&unit_dir).join(unit::service_filename(&name));
    let timer_path = Path::new(&unit_dir).join(unit::timer_filename(&name));

    if service_path.exists() || timer_path.exists() {
        bail!(
            "Unit '{}' already exists. Remove it first with: sdtab remove {}",
            name,
            name
        );
    }

    let workdir = resolve_workdir(opts.workdir)?;
    let resolved_command = init::resolve_command(&opts.command)?;
    let description = opts.description.unwrap_or_else(|| opts.command.clone());
    let display_schedule = parsed
        .display
        .clone()
        .unwrap_or_else(|| opts.schedule.clone());
    let original_command = if resolved_command != opts.command || opts.env_from.is_some() {
        Some(opts.command)
    } else {
        None
    };

    let on_failure = resolve_on_failure(no_notify)?;
    let (exec_start_pre, original_exec_start_pre) =
        init::resolve_optional_exec(&opts.exec_start_pre)?;
    let (exec_stop_post, original_exec_stop_post) =
        init::resolve_optional_exec(&opts.exec_stop_post)?;

    let config = unit::UnitConfig {
        name: name.clone(),
        command: resolved_command.clone(),
        workdir,
        description,

        cron_expr: Some(display_schedule.clone()),
        schedule: Some(parsed),
        restart_policy: None,
        env_file: opts.env_file,
        memory_max: opts.memory_max,
        cpu_quota: opts.cpu_quota,
        io_weight: opts.io_weight,
        managed_oom_memory_pressure: opts.managed_oom_memory_pressure,
        managed_oom_swap: opts.managed_oom_swap,
        timeout_stop: opts.timeout_stop,
        exec_start_pre,
        exec_stop_post,
        log_level_max: opts.log_level_max,
        random_delay: opts.random_delay,
        env: opts.env,
        original_command,
        original_exec_start_pre,
        original_exec_stop_post,
        on_failure,
        no_notify,
        env_from: opts.env_from,
    };

    let service_content = unit::generate_service(&config);
    let timer_content = if is_manual {
        None
    } else {
        Some(unit::generate_timer(&config))
    };

    if dry_run {
        println!("--- {} ---", unit::service_filename(&name));
        print!("{}", service_content);
        if let Some(timer_content) = &timer_content {
            println!();
            println!("--- {} ---", unit::timer_filename(&name));
            print!("{}", timer_content);
        } else {
            println!();
            println!(
                "(@manual: no timer unit is created; trigger with: sdtab run {})",
                name
            );
        }
        return Ok(());
    }

    let service_path = Path::new(&unit_dir).join(unit::service_filename(&name));
    fs::write(&service_path, &service_content)
        .with_context(|| format!("Failed to write {}", service_path.display()))?;
    println!("Created: {}", service_path.display());

    systemctl::daemon_reload()?;
    if let Some(timer_content) = &timer_content {
        fs::write(&timer_path, timer_content)
            .with_context(|| format!("Failed to write {}", timer_path.display()))?;
        println!("Created: {}", timer_path.display());
        let timer_unit = unit::timer_filename(&name);
        if let Err(e) = systemctl::enable_and_start(&timer_unit) {
            return bail_start_failure("Timer", &name, &e);
        }
        println!("Timer '{}' is now active.", name);
    } else {
        println!(
            "Manual unit '{}' is ready (no timer; trigger with: sdtab run {})",
            name, name
        );
    }
    println!("  Schedule: {}", display_schedule);
    println!("  Command:  {}", resolved_command);

    // Show next 5 execution times
    if let Some(cal) = config
        .schedule
        .as_ref()
        .and_then(|s| s.on_calendar.as_ref())
    {
        if let Ok(times) = systemctl::next_runs(cal, 5) {
            if !times.is_empty() {
                println!("\n  Next {} runs:", times.len());
                for time in &times {
                    println!("    {}", time);
                }
            }
        }
    }

    if sync {
        export::sync_default_if_adopted()?;
    }

    Ok(())
}

fn run_service(opts: AddOptions, sync: bool) -> Result<()> {
    let dry_run = opts.dry_run;
    let no_notify = opts.no_notify;

    if let Some(ref r) = opts.restart {
        match r.as_str() {
            "always" | "on-failure" | "no" => {}
            _ => bail!(
                "Invalid restart policy '{}'. Must be one of: always, on-failure, no",
                r
            ),
        }
    }

    if let Some(ref path) = opts.env_file {
        if !Path::new(path).exists() {
            bail!("Environment file not found: {}", path);
        }
    }

    let name = opts
        .name
        .unwrap_or_else(|| unit::derive_name(&opts.command));

    let unit_dir = init::unit_dir()?;
    let service_path = Path::new(&unit_dir).join(unit::service_filename(&name));
    if service_path.exists() {
        bail!(
            "Service '{}' already exists. Remove it first with: sdtab remove {}",
            name,
            name
        );
    }

    let workdir = resolve_workdir(opts.workdir)?;
    let resolved_command = init::resolve_command(&opts.command)?;
    let description = opts.description.unwrap_or_else(|| opts.command.clone());
    let original_command = if resolved_command != opts.command || opts.env_from.is_some() {
        Some(opts.command)
    } else {
        None
    };

    let on_failure = resolve_on_failure(no_notify)?;
    let (exec_start_pre, original_exec_start_pre) =
        init::resolve_optional_exec(&opts.exec_start_pre)?;
    let (exec_stop_post, original_exec_stop_post) =
        init::resolve_optional_exec(&opts.exec_stop_post)?;

    let config = unit::UnitConfig {
        name: name.clone(),
        command: resolved_command.clone(),
        workdir,
        description,
        cron_expr: None,
        schedule: None,
        restart_policy: opts.restart.clone(),
        env_file: opts.env_file.clone(),
        memory_max: opts.memory_max,
        cpu_quota: opts.cpu_quota,
        io_weight: opts.io_weight,
        managed_oom_memory_pressure: opts.managed_oom_memory_pressure,
        managed_oom_swap: opts.managed_oom_swap,
        timeout_stop: opts.timeout_stop,
        exec_start_pre,
        exec_stop_post,
        log_level_max: opts.log_level_max,
        random_delay: None, // timer only
        env: opts.env,
        original_command,
        original_exec_start_pre,
        original_exec_stop_post,
        on_failure,
        no_notify,
        env_from: opts.env_from,
    };

    let service_content = unit::generate_daemon_service(&config);

    if dry_run {
        println!("--- {} ---", unit::service_filename(&name));
        print!("{}", service_content);
        return Ok(());
    }

    fs::write(&service_path, &service_content)
        .with_context(|| format!("Failed to write {}", service_path.display()))?;

    println!("Created: {}", service_path.display());

    systemctl::daemon_reload()?;
    let service_unit = unit::service_filename(&name);
    if let Err(e) = systemctl::enable_and_start(&service_unit) {
        return bail_start_failure("Service", &name, &e);
    }

    let restart_display = opts.restart.as_deref().unwrap_or("always");
    println!("Service '{}' is now active.", name);
    println!("  Command: {}", resolved_command);
    println!("  Restart: {}", restart_display);
    if let Some(ref ef) = opts.env_file {
        println!("  EnvFile: {}", ef);
    }

    if sync {
        export::sync_default_if_adopted()?;
    }

    Ok(())
}

fn bail_start_failure(kind: &str, name: &str, e: &anyhow::Error) -> Result<()> {
    eprintln!();
    eprintln!("  Unit file(s) created. To fix and retry:");
    eprintln!("    sdtab edit {}      # Fix the unit file", name);
    eprintln!("    sdtab enable {}    # Retry start", name);
    eprintln!("    sdtab logs {}      # View logs", name);
    eprintln!("    sdtab remove {}    # Remove and start over", name);
    bail!("{} '{}' failed to start: {}", kind, name, e);
}

fn resolve_on_failure(no_notify: bool) -> Result<Option<String>> {
    if no_notify {
        return Ok(None);
    }
    let cfg = config::load()?;
    if cfg.notify.slack_webhook.is_some() {
        Ok(Some("sdtab-notify@%n.service".to_string()))
    } else {
        Ok(None)
    }
}

fn resolve_workdir(workdir: Option<String>) -> Result<String> {
    match workdir {
        Some(w) => Ok(w),
        None => Ok(std::env::current_dir()
            .context("Failed to get current directory")?
            .to_string_lossy()
            .to_string()),
    }
}
