use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::Path;

use anyhow::{Context, Result};

use crate::sdtabfile::{self, Sdtabfile, ServiceEntry, TimerEntry};
use crate::{config, cron, init, parse_unit, remove, systemctl, unit};

enum DiffStatus {
    Added,
    Changed,
    Unchanged,
    Removed,
}

struct DiffEntry {
    name: String,
    unit_type: parse_unit::UnitType,
    status: DiffStatus,
}

pub fn run(file: &str, prune: bool, dry_run: bool, drop_notify: bool) -> Result<()> {
    let toml_content =
        fs::read_to_string(file).with_context(|| format!("Failed to read {}", file))?;
    let sdtabfile: Sdtabfile =
        toml::from_str(&toml_content).with_context(|| format!("Failed to parse {}", file))?;

    // Validate rerun values up front so invalid config fails even with --dry-run
    // and before any unit file is written.
    for (name, entry) in &sdtabfile.timers {
        if let Some(val) = entry.rerun.as_deref() {
            validate_rerun(val).with_context(|| format!("Invalid rerun for timer '{}'", name))?;
        }
    }
    for (name, entry) in &sdtabfile.services {
        if let Some(val) = entry.rerun.as_deref() {
            validate_rerun(val).with_context(|| format!("Invalid rerun for service '{}'", name))?;
        }
    }

    let current_units = parse_unit::scan_all_units()?;
    let unit_dir = init::unit_dir()?;
    let dir_path = Path::new(&unit_dir);
    let mut current_map: BTreeMap<String, &parse_unit::ParsedUnit> = BTreeMap::new();
    for unit in &current_units {
        current_map.insert(unit.name.clone(), unit);
    }

    let pending_path = Path::new(&init::config_dir()?).join("pending_apply");
    let mut pending: HashSet<String> = fs::read_to_string(&pending_path)
        .unwrap_or_default()
        .lines()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();

    let mut diff_entries: Vec<DiffEntry> = Vec::new();
    let mut desired_names: HashSet<String> = HashSet::new();
    let cfg = config::load()?;
    let notify_configured = cfg.notify.on_failure_target().is_some();

    // Process timers
    for (name, entry) in &sdtabfile.timers {
        desired_names.insert(name.clone());

        let manual = cron::is_manual_schedule(&entry.schedule);
        let timer_file = dir_path.join(unit::timer_filename(name));
        let timer_file_ok = if manual {
            !timer_file.exists()
        } else {
            timer_file.exists()
        };
        let status = match current_map.get(name) {
            None => DiffStatus::Added,
            Some(current) => {
                if timer_matches(current, entry)
                    && on_failure_matches(
                        current.has_on_failure,
                        on_failure_expected(&cfg, entry.no_notify),
                    )
                    && timer_file_ok
                    && !pending.contains(name)
                {
                    DiffStatus::Unchanged
                } else {
                    DiffStatus::Changed
                }
            }
        };

        diff_entries.push(DiffEntry {
            name: name.clone(),
            unit_type: parse_unit::UnitType::Timer,
            status,
        });
    }

    // Process services
    for (name, entry) in &sdtabfile.services {
        desired_names.insert(name.clone());

        let status = match current_map.get(name) {
            None => DiffStatus::Added,
            Some(current) => {
                if service_matches(current, entry)
                    && on_failure_matches(
                        current.has_on_failure,
                        on_failure_expected(&cfg, entry.no_notify),
                    )
                    && !pending.contains(name)
                {
                    DiffStatus::Unchanged
                } else {
                    DiffStatus::Changed
                }
            }
        };

        diff_entries.push(DiffEntry {
            name: name.clone(),
            unit_type: parse_unit::UnitType::Service,
            status,
        });
    }

    // Units whose existing OnFailure= would be silently dropped because no
    // notification is configured and the entry does not set no_notify.
    let notify_candidates: Vec<NotifyCandidate<'_>> = sdtabfile
        .timers
        .iter()
        .filter_map(|(name, entry)| {
            current_map.get(name).map(|current| NotifyCandidate {
                name: name.as_str(),
                has_on_failure: current.has_on_failure,
                no_notify: entry.no_notify,
            })
        })
        .chain(sdtabfile.services.iter().filter_map(|(name, entry)| {
            current_map.get(name).map(|current| NotifyCandidate {
                name: name.as_str(),
                has_on_failure: current.has_on_failure,
                no_notify: entry.no_notify,
            })
        }))
        .collect();
    let losing_notify = units_losing_notification(&notify_candidates, notify_configured);

    // Find units to prune
    for unit in &current_units {
        if !desired_names.contains(&unit.name) {
            diff_entries.push(DiffEntry {
                name: unit.name.clone(),
                unit_type: unit.unit_type.clone(),
                status: DiffStatus::Removed,
            });
        }
    }

    // Display summary
    let mut added = 0;
    let mut changed = 0;
    let mut unchanged = 0;
    let mut removed = 0;

    for entry in &diff_entries {
        let type_label = entry.unit_type.label();
        match entry.status {
            DiffStatus::Added => {
                println!("  + {} ({})", entry.name, type_label);
                added += 1;
            }
            DiffStatus::Changed => {
                println!("  ~ {} ({})", entry.name, type_label);
                changed += 1;
            }
            DiffStatus::Unchanged => {
                println!("  = {} ({})", entry.name, type_label);
                unchanged += 1;
            }
            DiffStatus::Removed => {
                if prune {
                    println!("  - {} ({})", entry.name, type_label);
                    removed += 1;
                }
            }
        }
    }

    // Show warning for unmanaged units when not pruning
    if !prune {
        let orphans: Vec<&DiffEntry> = diff_entries
            .iter()
            .filter(|e| matches!(e.status, DiffStatus::Removed))
            .collect();
        if !orphans.is_empty() {
            println!();
            println!("Warning: the following units are not in the file:");
            for entry in &orphans {
                println!("  {} ({})", entry.name, entry.unit_type.label());
            }
            println!("Use --prune to remove them.");
        }
    }

    println!();

    if dry_run {
        println!(
            "Dry run: {} to add, {} to update, {} unchanged, {} to remove",
            added, changed, unchanged, removed
        );
        if !losing_notify.is_empty() {
            eprintln!("Warning: {}", notify_drop_message(&losing_notify));
        }
        return Ok(());
    }

    if !losing_notify.is_empty() && !drop_notify {
        anyhow::bail!("refusing to apply: {}", notify_drop_message(&losing_notify));
    }

    if added == 0 && changed == 0 && removed == 0 {
        if pending_path.exists() {
            let _ = fs::remove_file(&pending_path);
        }
        println!("Nothing to do. All {} unit(s) are up to date.", unchanged);
        return Ok(());
    }

    // Apply changes: write all files first, then single daemon-reload.
    // Errors are collected so one broken unit does not leave later units unprocessed.
    // Units that failed are recorded in pending_apply and retried on the next apply.
    let mut errors: Vec<String> = Vec::new();
    let mut needs_reload = false;
    for entry in &diff_entries {
        match entry.status {
            DiffStatus::Unchanged => {}
            DiffStatus::Changed | DiffStatus::Added => {
                match write_entry(&sdtabfile, &entry.name, &entry.unit_type) {
                    Ok(()) => needs_reload = true,
                    Err(e) => {
                        errors.push(format!("write {}: {}", entry.name, e));
                        pending.insert(entry.name.clone());
                    }
                }
            }
            DiffStatus::Removed => {
                if prune {
                    if let Err(e) = remove::run(&entry.name) {
                        errors.push(format!("remove {}: {}", entry.name, e));
                        pending.insert(entry.name.clone());
                    }
                }
            }
        }
    }

    // Single daemon-reload, then enable new units and restart changed units
    if needs_reload {
        if let Err(e) = systemctl::daemon_reload() {
            errors.push(format!("daemon-reload: {}", e));
            for entry in &diff_entries {
                if !matches!(entry.status, DiffStatus::Unchanged) {
                    pending.insert(entry.name.clone());
                }
            }
        }
        for entry in &diff_entries {
            let result: Result<()> = match entry.status {
                DiffStatus::Added => {
                    // @manual は timer を作らないので enable/start しない
                    if matches!(entry.unit_type, parse_unit::UnitType::Timer)
                        && cron::is_manual_schedule(&sdtabfile.timers[&entry.name].schedule)
                    {
                        continue;
                    }
                    let unit_name = match entry.unit_type {
                        parse_unit::UnitType::Timer => unit::timer_filename(&entry.name),
                        parse_unit::UnitType::Service => unit::service_filename(&entry.name),
                    };
                    systemctl::enable_and_start(&unit_name)
                }
                DiffStatus::Changed => {
                    if matches!(entry.unit_type, parse_unit::UnitType::Timer)
                        && cron::is_manual_schedule(&sdtabfile.timers[&entry.name].schedule)
                    {
                        // timer file was removed by write_entry; nothing to restart
                        continue;
                    }
                    let restart_needed = match entry.unit_type {
                        parse_unit::UnitType::Timer => {
                            current_map.get(&entry.name).is_none_or(|current| {
                                timer_needs_restart(current, &sdtabfile.timers[&entry.name])
                            })
                        }
                        parse_unit::UnitType::Service => {
                            current_map.get(&entry.name).is_none_or(|current| {
                                service_needs_restart(current, &sdtabfile.services[&entry.name])
                            })
                        }
                    };
                    if restart_needed {
                        let unit_name = match entry.unit_type {
                            parse_unit::UnitType::Timer => unit::timer_filename(&entry.name),
                            parse_unit::UnitType::Service => unit::service_filename(&entry.name),
                        };
                        systemctl::restart(&unit_name)
                    } else {
                        Ok(())
                    }
                }
                _ => Ok(()),
            };
            if let Err(e) = result {
                errors.push(format!("apply {}: {}", entry.name, e));
                pending.insert(entry.name.clone());
            }
        }
    }

    if !errors.is_empty() {
        let content = pending.iter().cloned().collect::<Vec<_>>().join("\n") + "\n";
        fs::write(&pending_path, content)
            .with_context(|| format!("Failed to write {}", pending_path.display()))?;
        for e in &errors {
            eprintln!("error: {}", e);
        }
        anyhow::bail!(
            "apply finished with {} error(s); failed units will be retried on the next apply",
            errors.len()
        );
    }
    if pending_path.exists() {
        let _ = fs::remove_file(&pending_path);
    }

    println!();
    println!(
        "Applied: {} added, {} updated, {} unchanged, {} removed",
        added, changed, unchanged, removed
    );
    if drop_notify && !losing_notify.is_empty() {
        println!("Dropped OnFailure from {} unit(s).", losing_notify.len());
    }

    Ok(())
}

/// Write unit files for an entry (both add and update use this).
/// Does NOT daemon-reload or enable/start — the caller handles that.
fn write_entry(sdtabfile: &Sdtabfile, name: &str, unit_type: &parse_unit::UnitType) -> Result<()> {
    let unit_dir = init::unit_dir()?;
    let dir_path = Path::new(&unit_dir);

    match unit_type {
        parse_unit::UnitType::Timer => {
            let entry = &sdtabfile.timers[name];
            let unit_config = build_timer_config(name, entry)?;

            let service_path = dir_path.join(unit::service_filename(name));
            fs::write(&service_path, unit::generate_service(&unit_config))
                .with_context(|| format!("Failed to write {}", service_path.display()))?;

            let timer_path = dir_path.join(unit::timer_filename(name));
            if cron::is_manual_schedule(&entry.schedule) {
                // 旧 @manual（年1発火）timer が残っていれば止めて削除する
                if timer_path.exists() {
                    let _ = systemctl::stop_and_disable(&unit::timer_filename(name));
                    fs::remove_file(&timer_path)
                        .with_context(|| format!("Failed to remove {}", timer_path.display()))?;
                }
            } else {
                fs::write(&timer_path, unit::generate_timer(&unit_config))
                    .with_context(|| format!("Failed to write {}", timer_path.display()))?;
            }
        }
        parse_unit::UnitType::Service => {
            let entry = &sdtabfile.services[name];
            let unit_config = build_service_config(name, entry)?;

            let service_path = dir_path.join(unit::service_filename(name));
            fs::write(&service_path, unit::generate_daemon_service(&unit_config))
                .with_context(|| format!("Failed to write {}", service_path.display()))?;
        }
    }
    Ok(())
}

fn resolve_on_failure(no_notify: bool) -> Result<Option<String>> {
    if no_notify {
        return Ok(None);
    }
    let cfg = config::load()?;
    Ok(cfg.notify.on_failure_target().map(str::to_string))
}

/// Whether apply expects an `OnFailure=` line for this unit.
fn on_failure_expected(cfg: &config::Config, no_notify: bool) -> bool {
    !no_notify && cfg.notify.on_failure_target().is_some()
}

struct NotifyCandidate<'a> {
    name: &'a str,
    has_on_failure: bool,
    no_notify: bool,
}

/// Units whose existing `OnFailure=` would be removed by apply because no
/// notification is configured and the entry does not opt out with
/// `no_notify = true`.
fn units_losing_notification(
    candidates: &[NotifyCandidate<'_>],
    notify_configured: bool,
) -> Vec<String> {
    if notify_configured {
        return Vec::new();
    }
    candidates
        .iter()
        .filter(|c| c.has_on_failure && !c.no_notify)
        .map(|c| c.name.to_string())
        .collect()
}

fn notify_drop_message(units: &[String]) -> String {
    const MAX_LISTED: usize = 10;
    let mut msg = format!(
        "{} unit(s) would lose failure notification (OnFailure=) because no notification is configured:",
        units.len()
    );
    for name in units.iter().take(MAX_LISTED) {
        msg.push_str(&format!("\n  {}", name));
    }
    if units.len() > MAX_LISTED {
        msg.push_str(&format!("\n  ... and {} more", units.len() - MAX_LISTED));
    }
    msg.push_str(
        "\nConfigure notifications with `sdtab init --on-failure-command <path>` (or `sdtab init --slack-webhook <url>`), or pass --drop-notify to remove OnFailure= from these units.",
    );
    msg
}

fn on_failure_matches(current_has: bool, expected: bool) -> bool {
    current_has == expected
}

fn validate_rerun(value: &str) -> Result<()> {
    if value != "safe" && value != "never" {
        anyhow::bail!("invalid rerun '{}': expected 'safe' or 'never'", value);
    }
    Ok(())
}

fn build_timer_config(name: &str, entry: &TimerEntry) -> Result<unit::UnitConfig> {
    init::validate_env_from(entry.env_from.as_deref())?;
    if let Some(val) = entry.rerun.as_deref() {
        validate_rerun(val)?;
    }
    let parsed = cron::parse(&entry.schedule)?;
    let resolved_command = init::resolve_command(&entry.command)?;
    let description = entry
        .description
        .clone()
        .unwrap_or_else(|| entry.command.clone());
    let display_schedule = parsed
        .display
        .clone()
        .unwrap_or_else(|| entry.schedule.clone());
    let original_command = if resolved_command != entry.command || entry.env_from.is_some() {
        Some(entry.command.clone())
    } else {
        None
    };
    let on_failure = resolve_on_failure(entry.no_notify)?;
    let (exec_start_pre, original_exec_start_pre) =
        init::resolve_optional_exec(&entry.exec_start_pre)?;
    let (exec_stop_post, original_exec_stop_post) =
        init::resolve_optional_exec(&entry.exec_stop_post)?;

    Ok(unit::UnitConfig {
        name: name.to_string(),
        command: resolved_command,
        workdir: entry.workdir.clone(),
        description,
        cron_expr: Some(display_schedule),
        schedule: Some(parsed),
        restart_policy: None,
        env_file: entry.env_file.clone(),
        memory_max: entry.memory_max.clone(),
        cpu_quota: entry.cpu_quota.clone(),
        io_weight: entry.io_weight.clone(),
        managed_oom_memory_pressure: entry.managed_oom_memory_pressure.clone(),
        managed_oom_swap: entry.managed_oom_swap.clone(),
        timeout_stop: entry.timeout_stop.clone(),
        exec_start_pre,
        exec_stop_post,
        log_level_max: entry.log_level_max.clone(),
        random_delay: entry.random_delay.clone(),
        env: entry.env.clone(),
        original_command,
        original_exec_start_pre,
        original_exec_stop_post,
        on_failure,
        no_notify: entry.no_notify,
        rerun: entry.rerun.clone(),
        env_from: entry.env_from.clone(),
    })
}

fn build_service_config(name: &str, entry: &ServiceEntry) -> Result<unit::UnitConfig> {
    init::validate_env_from(entry.env_from.as_deref())?;
    if let Some(val) = entry.rerun.as_deref() {
        validate_rerun(val)?;
    }
    let resolved_command = init::resolve_command(&entry.command)?;
    let description = entry
        .description
        .clone()
        .unwrap_or_else(|| entry.command.clone());
    let original_command = if resolved_command != entry.command || entry.env_from.is_some() {
        Some(entry.command.clone())
    } else {
        None
    };
    let on_failure = resolve_on_failure(entry.no_notify)?;
    let (exec_start_pre, original_exec_start_pre) =
        init::resolve_optional_exec(&entry.exec_start_pre)?;
    let (exec_stop_post, original_exec_stop_post) =
        init::resolve_optional_exec(&entry.exec_stop_post)?;

    Ok(unit::UnitConfig {
        name: name.to_string(),
        command: resolved_command,
        workdir: entry.workdir.clone(),
        description,
        cron_expr: None,
        schedule: None,
        restart_policy: entry.restart.clone(),
        env_file: entry.env_file.clone(),
        memory_max: entry.memory_max.clone(),
        cpu_quota: entry.cpu_quota.clone(),
        io_weight: entry.io_weight.clone(),
        managed_oom_memory_pressure: entry.managed_oom_memory_pressure.clone(),
        managed_oom_swap: entry.managed_oom_swap.clone(),
        timeout_stop: entry.timeout_stop.clone(),
        exec_start_pre,
        exec_stop_post,
        log_level_max: entry.log_level_max.clone(),
        random_delay: None,
        env: entry.env.clone(),
        original_command,
        original_exec_start_pre,
        original_exec_stop_post,
        on_failure,
        no_notify: entry.no_notify,
        rerun: entry.rerun.clone(),
        env_from: entry.env_from.clone(),
    })
}

/// Timer schedule or random_delay changed → need to restart the .timer unit.
/// Service-only changes (command, env, etc.) are picked up on next trigger via daemon-reload.
fn timer_needs_restart(current: &parse_unit::ParsedUnit, desired: &TimerEntry) -> bool {
    let cron = current.cron_expr.as_deref().unwrap_or("");
    cron != desired.schedule || current.random_delay != desired.random_delay
}

/// Anything other than description changed → need to restart the service.
fn service_needs_restart(current: &parse_unit::ParsedUnit, desired: &ServiceEntry) -> bool {
    let current_restart = current.restart_policy.as_deref().unwrap_or("always");
    let desired_restart = desired.restart.as_deref().unwrap_or("always");
    current.command != desired.command
        || current.workdir != desired.workdir
        || current.env_from != desired.env_from
        || current_restart != desired_restart
        || current.env_file != desired.env_file
        || current.memory_max != desired.memory_max
        || current.cpu_quota != desired.cpu_quota
        || current.io_weight != desired.io_weight
        || current.managed_oom_memory_pressure != desired.managed_oom_memory_pressure
        || current.managed_oom_swap != desired.managed_oom_swap
        || current.timeout_stop != desired.timeout_stop
        || current.exec_start_pre != desired.exec_start_pre
        || current.exec_stop_post != desired.exec_stop_post
        || current.log_level_max != desired.log_level_max
        || current.env != desired.env
}

fn timer_matches(current: &parse_unit::ParsedUnit, desired: &TimerEntry) -> bool {
    let cron = current.cron_expr.as_deref().unwrap_or("");
    cron == desired.schedule
        && current.command == desired.command
        && current.workdir == desired.workdir
        && sdtabfile::desc_matches(&current.description, &current.command, &desired.description)
        && current.env_file == desired.env_file
        && current.env_from == desired.env_from
        && current.memory_max == desired.memory_max
        && current.cpu_quota == desired.cpu_quota
        && current.io_weight == desired.io_weight
        && current.managed_oom_memory_pressure == desired.managed_oom_memory_pressure
        && current.managed_oom_swap == desired.managed_oom_swap
        && current.timeout_stop == desired.timeout_stop
        && current.exec_start_pre == desired.exec_start_pre
        && current.exec_stop_post == desired.exec_stop_post
        && current.log_level_max == desired.log_level_max
        && current.random_delay == desired.random_delay
        && current.env == desired.env
        && current.no_notify == desired.no_notify
        && current.rerun == desired.rerun
}

fn service_matches(current: &parse_unit::ParsedUnit, desired: &ServiceEntry) -> bool {
    let current_restart = current.restart_policy.as_deref().unwrap_or("always");
    let desired_restart = desired.restart.as_deref().unwrap_or("always");
    current.command == desired.command
        && current.workdir == desired.workdir
        && sdtabfile::desc_matches(&current.description, &current.command, &desired.description)
        && current_restart == desired_restart
        && current.env_file == desired.env_file
        && current.env_from == desired.env_from
        && current.memory_max == desired.memory_max
        && current.cpu_quota == desired.cpu_quota
        && current.io_weight == desired.io_weight
        && current.managed_oom_memory_pressure == desired.managed_oom_memory_pressure
        && current.managed_oom_swap == desired.managed_oom_swap
        && current.timeout_stop == desired.timeout_stop
        && current.exec_start_pre == desired.exec_start_pre
        && current.exec_stop_post == desired.exec_stop_post
        && current.log_level_max == desired.log_level_max
        && current.env == desired.env
        && current.no_notify == desired.no_notify
        && current.rerun == desired.rerun
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_toml_timers() {
        let toml = r#"
[timers.report]
schedule = "0 9 * * *"
command = "uv run ./report.py"
workdir = "/home/user/project"
description = "daily report"
memory_max = "512M"

[timers.backup]
schedule = "@daily/3"
command = "./backup.sh"
workdir = "/home/user"
"#;
        let sdtabfile: Sdtabfile = toml::from_str(toml).unwrap();
        assert_eq!(sdtabfile.timers.len(), 2);

        let report = &sdtabfile.timers["report"];
        assert_eq!(report.schedule, "0 9 * * *");
        assert_eq!(report.command, "uv run ./report.py");
        assert_eq!(report.description, Some("daily report".to_string()));
        assert_eq!(report.memory_max, Some("512M".to_string()));

        let backup = &sdtabfile.timers["backup"];
        assert_eq!(backup.schedule, "@daily/3");
        assert!(backup.description.is_none());
        assert!(backup.memory_max.is_none());
    }

    #[test]
    fn test_parse_toml_services() {
        let toml = r#"
[services.web]
command = "node dist/index.js"
workdir = "/home/user/project"
description = "Web Server"
restart = "on-failure"
env_file = "/home/user/.env"
memory_max = "256M"
env = ["NODE_ENV=production"]

[services.bot]
command = "python bot.py"
workdir = "/home/user"
"#;
        let sdtabfile: Sdtabfile = toml::from_str(toml).unwrap();
        assert_eq!(sdtabfile.services.len(), 2);

        let web = &sdtabfile.services["web"];
        assert_eq!(web.restart, Some("on-failure".to_string()));
        assert_eq!(web.env_file, Some("/home/user/.env".to_string()));
        assert_eq!(web.env, vec!["NODE_ENV=production"]);

        let bot = &sdtabfile.services["bot"];
        assert!(bot.restart.is_none());
        assert!(bot.env.is_empty());
    }

    #[test]
    fn test_parse_toml_mixed() {
        let toml = r#"
[timers.report]
schedule = "0 9 * * *"
command = "./report.sh"
workdir = "/home/user"

[services.web]
command = "node index.js"
workdir = "/home/user/app"
"#;
        let sdtabfile: Sdtabfile = toml::from_str(toml).unwrap();
        assert_eq!(sdtabfile.timers.len(), 1);
        assert_eq!(sdtabfile.services.len(), 1);
    }

    #[test]
    fn test_parse_toml_empty() {
        let toml = "";
        let sdtabfile: Sdtabfile = toml::from_str(toml).unwrap();
        assert!(sdtabfile.timers.is_empty());
        assert!(sdtabfile.services.is_empty());
    }

    #[test]
    fn test_desc_matches() {
        assert!(sdtabfile::desc_matches("echo hello", "echo hello", &None));
        assert!(sdtabfile::desc_matches(
            "daily report",
            "echo hello",
            &Some("daily report".to_string())
        ));
        assert!(!sdtabfile::desc_matches(
            "wrong",
            "echo hello",
            &Some("daily report".to_string())
        ));
        assert!(!sdtabfile::desc_matches("different", "echo hello", &None));
    }

    fn make_parsed_unit(name: &str, unit_type: parse_unit::UnitType) -> parse_unit::ParsedUnit {
        parse_unit::ParsedUnit {
            name: name.to_string(),
            unit_type,
            command: "./run.sh".to_string(),
            workdir: "/home/user".to_string(),
            description: "./run.sh".to_string(),
            cron_expr: Some("0 9 * * *".to_string()),
            restart_policy: None,
            env_file: None,
            memory_max: None,
            cpu_quota: None,
            io_weight: None,
            managed_oom_memory_pressure: None,
            managed_oom_swap: None,
            timeout_stop: None,
            exec_start_pre: None,
            exec_stop_post: None,
            log_level_max: None,
            random_delay: None,
            env: vec![],
            no_notify: false,
            has_on_failure: false,
            rerun: None,
            env_from: None,
            template_version: unit::TEMPLATE_VERSION,
        }
    }

    fn make_timer_entry() -> TimerEntry {
        TimerEntry {
            schedule: "0 9 * * *".to_string(),
            command: "./run.sh".to_string(),
            workdir: "/home/user".to_string(),
            description: None,
            env_file: None,
            env_from: None,
            memory_max: None,
            cpu_quota: None,
            io_weight: None,
            managed_oom_memory_pressure: None,
            managed_oom_swap: None,
            timeout_stop: None,
            exec_start_pre: None,
            exec_stop_post: None,
            log_level_max: None,
            random_delay: None,
            env: vec![],
            no_notify: false,
            rerun: None,
        }
    }

    fn make_service_entry() -> ServiceEntry {
        ServiceEntry {
            command: "./run.sh".to_string(),
            workdir: "/home/user".to_string(),
            description: None,
            restart: None,
            env_file: None,
            env_from: None,
            memory_max: None,
            cpu_quota: None,
            io_weight: None,
            managed_oom_memory_pressure: None,
            managed_oom_swap: None,
            timeout_stop: None,
            exec_start_pre: None,
            exec_stop_post: None,
            log_level_max: None,
            env: vec![],
            no_notify: false,
            rerun: None,
        }
    }

    #[test]
    fn test_timer_needs_restart_schedule_changed() {
        let current = make_parsed_unit("report", parse_unit::UnitType::Timer);
        let mut desired = make_timer_entry();
        desired.schedule = "0 10 * * *".to_string();
        assert!(timer_needs_restart(&current, &desired));
    }

    #[test]
    fn test_timer_needs_restart_random_delay_changed() {
        let current = make_parsed_unit("report", parse_unit::UnitType::Timer);
        let mut desired = make_timer_entry();
        desired.random_delay = Some("5m".to_string());
        assert!(timer_needs_restart(&current, &desired));
    }

    #[test]
    fn test_timer_no_restart_command_changed() {
        // Command change in a timer only affects the .service file,
        // which is picked up on next trigger — no timer restart needed
        let current = make_parsed_unit("report", parse_unit::UnitType::Timer);
        let mut desired = make_timer_entry();
        desired.command = "./new-run.sh".to_string();
        assert!(!timer_needs_restart(&current, &desired));
    }

    #[test]
    fn test_timer_no_restart_description_changed() {
        let current = make_parsed_unit("report", parse_unit::UnitType::Timer);
        let desired = TimerEntry {
            description: Some("new description".to_string()),
            ..make_timer_entry()
        };
        assert!(!timer_needs_restart(&current, &desired));
    }

    #[test]
    fn test_service_needs_restart_command_changed() {
        let current = make_parsed_unit("web", parse_unit::UnitType::Service);
        let mut desired = make_service_entry();
        desired.command = "node new-server.js".to_string();
        assert!(service_needs_restart(&current, &desired));
    }

    #[test]
    fn test_service_needs_restart_env_changed() {
        let current = make_parsed_unit("web", parse_unit::UnitType::Service);
        let mut desired = make_service_entry();
        desired.env = vec!["FOO=bar".to_string()];
        assert!(service_needs_restart(&current, &desired));
    }

    #[test]
    fn test_service_no_restart_description_only() {
        let current = make_parsed_unit("web", parse_unit::UnitType::Service);
        let desired = ServiceEntry {
            description: Some("new description".to_string()),
            ..make_service_entry()
        };
        assert!(!service_needs_restart(&current, &desired));
    }

    // --- Field parity tests ---
    // These conversion functions use struct literals to map ParsedUnit → Entry.
    // If a field is added to TimerEntry/ServiceEntry but NOT to ParsedUnit,
    // this code won't compile. This catches the "forgot to add field to ParsedUnit"
    // scenario that exhaustive mutation tests cannot detect.

    fn timer_entry_from_parsed(p: &parse_unit::ParsedUnit) -> TimerEntry {
        TimerEntry {
            schedule: p.cron_expr.clone().unwrap_or_default(),
            command: p.command.clone(),
            workdir: p.workdir.clone(),
            description: sdtabfile::description_if_different(&p.description, &p.command),
            env_file: p.env_file.clone(),
            env_from: p.env_from.clone(),
            memory_max: p.memory_max.clone(),
            cpu_quota: p.cpu_quota.clone(),
            io_weight: p.io_weight.clone(),
            managed_oom_memory_pressure: p.managed_oom_memory_pressure.clone(),
            managed_oom_swap: p.managed_oom_swap.clone(),
            timeout_stop: p.timeout_stop.clone(),
            exec_start_pre: p.exec_start_pre.clone(),
            exec_stop_post: p.exec_stop_post.clone(),
            log_level_max: p.log_level_max.clone(),
            random_delay: p.random_delay.clone(),
            env: p.env.clone(),
            no_notify: p.no_notify,
            rerun: p.rerun.clone(),
        }
    }

    fn service_entry_from_parsed(p: &parse_unit::ParsedUnit) -> ServiceEntry {
        ServiceEntry {
            command: p.command.clone(),
            workdir: p.workdir.clone(),
            description: sdtabfile::description_if_different(&p.description, &p.command),
            restart: p.restart_policy.clone(),
            env_file: p.env_file.clone(),
            env_from: p.env_from.clone(),
            memory_max: p.memory_max.clone(),
            cpu_quota: p.cpu_quota.clone(),
            io_weight: p.io_weight.clone(),
            managed_oom_memory_pressure: p.managed_oom_memory_pressure.clone(),
            managed_oom_swap: p.managed_oom_swap.clone(),
            timeout_stop: p.timeout_stop.clone(),
            exec_start_pre: p.exec_start_pre.clone(),
            exec_stop_post: p.exec_stop_post.clone(),
            log_level_max: p.log_level_max.clone(),
            env: p.env.clone(),
            no_notify: p.no_notify,
            rerun: p.rerun.clone(),
        }
    }

    // --- Exhaustive field coverage tests ---
    // timer_entry_from_parsed / service_entry_from_parsed catch missing fields at compile time.
    // The mutation tests below catch missing comparisons in timer_matches/service_matches at runtime.

    fn make_full_parsed_timer() -> parse_unit::ParsedUnit {
        parse_unit::ParsedUnit {
            name: "full".to_string(),
            unit_type: parse_unit::UnitType::Timer,
            command: "./run.sh".to_string(),
            workdir: "/home/user".to_string(),
            description: "my desc".to_string(),
            cron_expr: Some("0 9 * * *".to_string()),
            restart_policy: None,
            env_file: Some("/env".to_string()),
            memory_max: Some("512M".to_string()),
            cpu_quota: Some("50%".to_string()),
            io_weight: Some("10".to_string()),
            managed_oom_memory_pressure: Some("kill".to_string()),
            managed_oom_swap: Some("kill".to_string()),
            timeout_stop: Some("30s".to_string()),
            exec_start_pre: Some("/bin/true".to_string()),
            exec_stop_post: Some("/bin/false".to_string()),
            log_level_max: Some("warning".to_string()),
            random_delay: Some("5m".to_string()),
            env: vec!["FOO=bar".to_string()],
            no_notify: true,
            has_on_failure: false,
            rerun: Some("safe".to_string()),
            env_from: None,
            template_version: unit::TEMPLATE_VERSION,
        }
    }

    fn make_full_parsed_service() -> parse_unit::ParsedUnit {
        parse_unit::ParsedUnit {
            name: "full".to_string(),
            unit_type: parse_unit::UnitType::Service,
            command: "./run.sh".to_string(),
            workdir: "/home/user".to_string(),
            description: "my desc".to_string(),
            cron_expr: None,
            restart_policy: Some("on-failure".to_string()),
            env_file: Some("/env".to_string()),
            memory_max: Some("512M".to_string()),
            cpu_quota: Some("50%".to_string()),
            io_weight: Some("10".to_string()),
            managed_oom_memory_pressure: Some("kill".to_string()),
            managed_oom_swap: Some("kill".to_string()),
            timeout_stop: Some("30s".to_string()),
            exec_start_pre: Some("/bin/true".to_string()),
            exec_stop_post: Some("/bin/false".to_string()),
            log_level_max: Some("warning".to_string()),
            random_delay: None,
            env: vec!["FOO=bar".to_string()],
            no_notify: true,
            has_on_failure: false,
            rerun: Some("safe".to_string()),
            env_from: None,
            template_version: unit::TEMPLATE_VERSION,
        }
    }

    #[test]
    fn test_timer_field_parity() {
        // Compile-time guarantee: if TimerEntry gets a new field,
        // timer_entry_from_parsed won't compile until ParsedUnit has it too.
        let parsed = make_full_parsed_timer();
        let entry = timer_entry_from_parsed(&parsed);
        assert!(
            timer_matches(&parsed, &entry),
            "ParsedUnit → TimerEntry conversion should produce a matching entry"
        );
    }

    #[test]
    fn test_service_field_parity() {
        let parsed = make_full_parsed_service();
        let entry = service_entry_from_parsed(&parsed);
        assert!(
            service_matches(&parsed, &entry),
            "ParsedUnit → ServiceEntry conversion should produce a matching entry"
        );
    }

    #[test]
    fn test_timer_matches_detects_each_field_change() {
        let current = make_full_parsed_timer();
        let base = timer_entry_from_parsed(&current);

        let mutations: Vec<(&str, TimerEntry)> = vec![
            (
                "schedule",
                TimerEntry {
                    schedule: "0 10 * * *".into(),
                    ..base.clone()
                },
            ),
            (
                "command",
                TimerEntry {
                    command: "./other.sh".into(),
                    ..base.clone()
                },
            ),
            (
                "workdir",
                TimerEntry {
                    workdir: "/other".into(),
                    ..base.clone()
                },
            ),
            (
                "description",
                TimerEntry {
                    description: Some("changed".into()),
                    ..base.clone()
                },
            ),
            (
                "env_file",
                TimerEntry {
                    env_file: Some("/other.env".into()),
                    ..base.clone()
                },
            ),
            (
                "memory_max",
                TimerEntry {
                    memory_max: Some("1G".into()),
                    ..base.clone()
                },
            ),
            (
                "cpu_quota",
                TimerEntry {
                    cpu_quota: Some("100%".into()),
                    ..base.clone()
                },
            ),
            (
                "io_weight",
                TimerEntry {
                    io_weight: Some("50".into()),
                    ..base.clone()
                },
            ),
            (
                "timeout_stop",
                TimerEntry {
                    timeout_stop: Some("60s".into()),
                    ..base.clone()
                },
            ),
            (
                "exec_start_pre",
                TimerEntry {
                    exec_start_pre: Some("/bin/echo".into()),
                    ..base.clone()
                },
            ),
            (
                "exec_stop_post",
                TimerEntry {
                    exec_stop_post: Some("/bin/echo".into()),
                    ..base.clone()
                },
            ),
            (
                "log_level_max",
                TimerEntry {
                    log_level_max: Some("err".into()),
                    ..base.clone()
                },
            ),
            (
                "random_delay",
                TimerEntry {
                    random_delay: Some("10m".into()),
                    ..base.clone()
                },
            ),
            (
                "env",
                TimerEntry {
                    env: vec!["BAR=baz".into()],
                    ..base.clone()
                },
            ),
            (
                "no_notify",
                TimerEntry {
                    no_notify: false,
                    ..base.clone()
                },
            ),
            (
                "rerun",
                TimerEntry {
                    rerun: Some("never".into()),
                    ..base.clone()
                },
            ),
        ];

        for (field, mutated) in &mutations {
            assert!(
                !timer_matches(&current, mutated),
                "timer_matches should detect change in '{}'",
                field
            );
        }
    }

    #[test]
    fn test_service_matches_detects_each_field_change() {
        let current = make_full_parsed_service();
        let base = service_entry_from_parsed(&current);

        let mutations: Vec<(&str, ServiceEntry)> = vec![
            (
                "command",
                ServiceEntry {
                    command: "./other.sh".into(),
                    ..base.clone()
                },
            ),
            (
                "workdir",
                ServiceEntry {
                    workdir: "/other".into(),
                    ..base.clone()
                },
            ),
            (
                "description",
                ServiceEntry {
                    description: Some("changed".into()),
                    ..base.clone()
                },
            ),
            (
                "restart",
                ServiceEntry {
                    restart: Some("always".into()),
                    ..base.clone()
                },
            ),
            (
                "env_file",
                ServiceEntry {
                    env_file: Some("/other.env".into()),
                    ..base.clone()
                },
            ),
            (
                "memory_max",
                ServiceEntry {
                    memory_max: Some("1G".into()),
                    ..base.clone()
                },
            ),
            (
                "cpu_quota",
                ServiceEntry {
                    cpu_quota: Some("100%".into()),
                    ..base.clone()
                },
            ),
            (
                "io_weight",
                ServiceEntry {
                    io_weight: Some("50".into()),
                    ..base.clone()
                },
            ),
            (
                "timeout_stop",
                ServiceEntry {
                    timeout_stop: Some("60s".into()),
                    ..base.clone()
                },
            ),
            (
                "exec_start_pre",
                ServiceEntry {
                    exec_start_pre: Some("/bin/echo".into()),
                    ..base.clone()
                },
            ),
            (
                "exec_stop_post",
                ServiceEntry {
                    exec_stop_post: Some("/bin/echo".into()),
                    ..base.clone()
                },
            ),
            (
                "log_level_max",
                ServiceEntry {
                    log_level_max: Some("err".into()),
                    ..base.clone()
                },
            ),
            (
                "env",
                ServiceEntry {
                    env: vec!["BAR=baz".into()],
                    ..base.clone()
                },
            ),
            (
                "no_notify",
                ServiceEntry {
                    no_notify: false,
                    ..base.clone()
                },
            ),
            (
                "rerun",
                ServiceEntry {
                    rerun: Some("never".into()),
                    ..base.clone()
                },
            ),
        ];

        for (field, mutated) in &mutations {
            assert!(
                !service_matches(&current, mutated),
                "service_matches should detect change in '{}'",
                field
            );
        }
    }

    // --- Roundtrip tests ---
    // generate → parse → compare: catches parse_service_file reading omissions.
    // If generate_service emits a directive but parse_service_file doesn't read it,
    // the parsed value will be None and the roundtrip assertion will fail.

    fn make_full_timer_config() -> unit::UnitConfig {
        unit::UnitConfig {
            name: "roundtrip".to_string(),
            command: "/usr/bin/echo hello".to_string(),
            workdir: "/home/user/project".to_string(),
            description: "roundtrip test".to_string(),
            cron_expr: Some("0 9 * * *".to_string()),
            schedule: Some(cron::parse("0 9 * * *").unwrap()),
            restart_policy: None,
            env_file: Some("/home/user/.env".to_string()),
            memory_max: Some("512M".to_string()),
            cpu_quota: Some("50%".to_string()),
            io_weight: Some("10".to_string()),
            managed_oom_memory_pressure: Some("kill".to_string()),
            managed_oom_swap: Some("kill".to_string()),
            timeout_stop: Some("30s".to_string()),
            exec_start_pre: Some("/bin/true".to_string()),
            exec_stop_post: Some("/bin/false".to_string()),
            log_level_max: Some("warning".to_string()),
            random_delay: Some("5m".to_string()),
            env: vec!["FOO=bar".to_string(), "BAZ=qux".to_string()],
            original_command: Some("echo hello".to_string()),
            original_exec_start_pre: None,
            original_exec_stop_post: None,
            on_failure: Some("sdtab-notify@%n.service".to_string()),
            no_notify: false,
            rerun: Some("safe".to_string()),
            env_from: None,
        }
    }

    fn make_full_service_config() -> unit::UnitConfig {
        unit::UnitConfig {
            name: "roundtrip".to_string(),
            command: "/usr/bin/node index.js".to_string(),
            workdir: "/home/user/app".to_string(),
            description: "roundtrip svc".to_string(),
            cron_expr: None,
            schedule: None,
            restart_policy: Some("on-failure".to_string()),
            env_file: Some("/home/user/.env".to_string()),
            memory_max: Some("1G".to_string()),
            cpu_quota: Some("100%".to_string()),
            io_weight: Some("50".to_string()),
            managed_oom_memory_pressure: Some("kill".to_string()),
            managed_oom_swap: Some("kill".to_string()),
            timeout_stop: Some("60s".to_string()),
            exec_start_pre: Some("/bin/true".to_string()),
            exec_stop_post: Some("/bin/false".to_string()),
            log_level_max: Some("err".to_string()),
            random_delay: None,
            env: vec!["NODE_ENV=production".to_string()],
            original_command: Some("node index.js".to_string()),
            original_exec_start_pre: None,
            original_exec_stop_post: None,
            on_failure: Some("sdtab-notify@%n.service".to_string()),
            no_notify: false,
            rerun: Some("never".to_string()),
            env_from: None,
        }
    }

    #[test]
    fn test_roundtrip_timer_generate_parse() {
        let config = make_full_timer_config();
        let service_str = unit::generate_service(&config);
        let timer_str = unit::generate_timer(&config);
        let global_env = init::global_env_path().unwrap_or_default();

        let parsed = parse_unit::parse_service_file(
            "roundtrip",
            &service_str,
            Some(&timer_str),
            &global_env,
            &[],
        );

        // original_command is set, so parsed.command should be the original
        assert_eq!(parsed.command, "echo hello", "command (via sdtab:command)");
        assert_eq!(parsed.workdir, config.workdir, "workdir");
        assert_eq!(parsed.description, config.description, "description");
        assert_eq!(parsed.cron_expr, config.cron_expr, "cron_expr");
        assert_eq!(parsed.env_file, config.env_file, "env_file");
        assert_eq!(parsed.memory_max, config.memory_max, "memory_max");
        assert_eq!(parsed.cpu_quota, config.cpu_quota, "cpu_quota");
        assert_eq!(parsed.io_weight, config.io_weight, "io_weight");
        assert_eq!(parsed.timeout_stop, config.timeout_stop, "timeout_stop");
        assert_eq!(
            parsed.exec_start_pre, config.exec_start_pre,
            "exec_start_pre"
        );
        assert_eq!(
            parsed.exec_stop_post, config.exec_stop_post,
            "exec_stop_post"
        );
        assert_eq!(parsed.log_level_max, config.log_level_max, "log_level_max");
        assert_eq!(parsed.random_delay, config.random_delay, "random_delay");
        assert_eq!(parsed.env, config.env, "env");
        assert_eq!(parsed.no_notify, config.no_notify, "no_notify");
        assert_eq!(parsed.rerun, config.rerun, "rerun");
    }

    #[test]
    fn test_roundtrip_timer_exec_start_pre_survives_resolve() {
        // Regression test for the bug where resolve_command()'ing
        // exec_start_pre without an original_exec_start_pre metadata
        // mechanism made timer_matches() always report "changed" (current
        // = resolved full path, desired = raw Sdtabfile.toml value).
        let mut config = make_full_timer_config();
        config.exec_start_pre = Some("/home/user/.local/bin/ssmm exec -- true".to_string());
        config.original_exec_start_pre = Some("ssmm exec -- true".to_string());

        let service_str = unit::generate_service(&config);
        let timer_str = unit::generate_timer(&config);
        let global_env = init::global_env_path().unwrap_or_default();
        let parsed = parse_unit::parse_service_file(
            "roundtrip",
            &service_str,
            Some(&timer_str),
            &global_env,
            &[],
        );

        // parsed.exec_start_pre must recover the raw value ("ssmm exec --
        // true"), matching what a TimerEntry.exec_start_pre in
        // Sdtabfile.toml would hold — not the resolved full path.
        assert_eq!(parsed.exec_start_pre, Some("ssmm exec -- true".to_string()));
    }

    #[test]
    fn test_roundtrip_service_generate_parse() {
        let config = make_full_service_config();
        let service_str = unit::generate_daemon_service(&config);
        let global_env = init::global_env_path().unwrap_or_default();

        let parsed =
            parse_unit::parse_service_file("roundtrip", &service_str, None, &global_env, &[]);

        assert_eq!(
            parsed.command, "node index.js",
            "command (via sdtab:command)"
        );
        assert_eq!(parsed.workdir, config.workdir, "workdir");
        assert_eq!(parsed.description, config.description, "description");
        assert_eq!(
            parsed.restart_policy, config.restart_policy,
            "restart_policy"
        );
        assert_eq!(parsed.env_file, config.env_file, "env_file");
        assert_eq!(parsed.memory_max, config.memory_max, "memory_max");
        assert_eq!(parsed.cpu_quota, config.cpu_quota, "cpu_quota");
        assert_eq!(parsed.io_weight, config.io_weight, "io_weight");
        assert_eq!(parsed.timeout_stop, config.timeout_stop, "timeout_stop");
        assert_eq!(
            parsed.exec_start_pre, config.exec_start_pre,
            "exec_start_pre"
        );
        assert_eq!(
            parsed.exec_stop_post, config.exec_stop_post,
            "exec_stop_post"
        );
        assert_eq!(parsed.log_level_max, config.log_level_max, "log_level_max");
        assert_eq!(parsed.env, config.env, "env");
        assert_eq!(parsed.no_notify, config.no_notify, "no_notify");
        assert_eq!(parsed.rerun, config.rerun, "rerun");
    }

    #[test]
    fn test_validate_rerun_rejects_unknown_values() {
        assert!(validate_rerun("safe").is_ok());
        assert!(validate_rerun("never").is_ok());
        assert!(validate_rerun("always").is_err());
        assert!(validate_rerun("").is_err());
    }

    #[test]
    fn test_rerun_change_detected_but_does_not_restart_service() {
        let current = make_full_parsed_service();
        let base = service_entry_from_parsed(&current);
        let desired = ServiceEntry {
            rerun: Some("never".into()),
            ..base
        };
        assert!(!service_matches(&current, &desired));
        assert!(!service_needs_restart(&current, &desired));

        let timer_current = make_full_parsed_timer();
        let timer_base = timer_entry_from_parsed(&timer_current);
        let timer_desired = TimerEntry {
            rerun: Some("never".into()),
            ..timer_base
        };
        assert!(!timer_matches(&timer_current, &timer_desired));
    }

    fn make_notify_config(enabled: bool) -> config::Config {
        config::Config {
            notify: config::NotifyConfig {
                slack_webhook: enabled
                    .then(|| "https://hooks.slack.com/services/T/B/X".to_string()),
                slack_mention: None,
                on_failure_command: None,
            },
        }
    }

    #[test]
    fn test_on_failure_missing_when_notify_enabled_is_changed() {
        let cfg = make_notify_config(true);
        assert!(!on_failure_matches(false, on_failure_expected(&cfg, false)));
    }

    #[test]
    fn test_on_failure_missing_when_notify_disabled_matches() {
        let cfg = make_notify_config(false);
        assert!(on_failure_matches(false, on_failure_expected(&cfg, false)));
    }

    #[test]
    fn test_on_failure_missing_with_no_notify_matches() {
        let cfg = make_notify_config(true);
        assert!(on_failure_matches(false, on_failure_expected(&cfg, true)));
    }

    #[test]
    fn test_on_failure_present_when_notify_enabled_matches() {
        let cfg = make_notify_config(true);
        assert!(on_failure_matches(true, on_failure_expected(&cfg, false)));
    }

    #[test]
    fn test_units_losing_notification_only_for_missing_config_with_existing_onfailure() {
        let mut dropping_cases = 0;
        for &has_on_failure in &[false, true] {
            for &no_notify in &[false, true] {
                for &notify_configured in &[false, true] {
                    let candidates = [NotifyCandidate {
                        name: "u",
                        has_on_failure,
                        no_notify,
                    }];
                    let result = units_losing_notification(&candidates, notify_configured);
                    let should_drop = has_on_failure && !no_notify && !notify_configured;
                    assert_eq!(
                        result,
                        if should_drop {
                            vec!["u".to_string()]
                        } else {
                            vec![]
                        },
                        "has_on_failure={} no_notify={} notify_configured={}",
                        has_on_failure,
                        no_notify,
                        notify_configured
                    );
                    if should_drop {
                        dropping_cases += 1;
                    }
                }
            }
        }
        assert_eq!(dropping_cases, 1);
    }

    #[test]
    fn test_units_losing_notification_returns_all_matching_names() {
        let candidates = [
            NotifyCandidate {
                name: "drop-timer",
                has_on_failure: true,
                no_notify: false,
            },
            NotifyCandidate {
                name: "keep-no-notify",
                has_on_failure: true,
                no_notify: true,
            },
            NotifyCandidate {
                name: "keep-no-onfailure",
                has_on_failure: false,
                no_notify: false,
            },
            NotifyCandidate {
                name: "drop-service",
                has_on_failure: true,
                no_notify: false,
            },
        ];
        assert_eq!(
            units_losing_notification(&candidates, false),
            vec!["drop-timer".to_string(), "drop-service".to_string()]
        );
        assert!(units_losing_notification(&candidates, true).is_empty());
    }

    #[test]
    fn test_notify_drop_message_limits_listed_units() {
        let units: Vec<String> = (1..=12).map(|i| format!("unit-{}", i)).collect();
        let msg = notify_drop_message(&units);
        assert!(msg.contains("12 unit(s)"));
        assert!(msg.contains("unit-10"));
        assert!(!msg.contains("unit-11"));
        assert!(msg.contains("... and 2 more"));
        assert!(msg.contains("no notification is configured"));
        assert!(msg.contains("sdtab init --on-failure-command <path>"));
        assert!(msg.contains("--drop-notify"));
    }
}
