use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Context, Result};

use crate::{config, systemctl};

/// Write a file privately (0600), creating it with 0600 before writing any content.
pub fn write_private_file(path: &str, content: &str) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    if let Some(parent) = Path::new(path).parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create {}", parent.display()))?;
    }
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("Failed to open {}", path))?;
    file.write_all(content.as_bytes())
        .with_context(|| format!("Failed to write {}", path))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .with_context(|| format!("Failed to chmod {}", path))?;
    Ok(())
}

pub fn run(
    slack_webhook: Option<&str>,
    slack_mention: Option<&str>,
    on_failure_command: Option<&str>,
    install_skill: bool,
) -> Result<()> {
    if let Some(cmd) = on_failure_command {
        config::validate_on_failure_command(cmd)?;
    }

    // 1. Enable linger for the current user
    let user = std::env::var("USER").context("Could not determine current user")?;
    println!("Enabling linger for user '{}'...", user);

    let status = Command::new("loginctl")
        .args(["enable-linger", &user])
        .status()
        .context("Failed to execute loginctl")?;

    if !status.success() {
        anyhow::bail!("loginctl enable-linger failed");
    }

    // 2. Create systemd user directory
    let user_dir = unit_dir()?;
    println!("Creating directory: {}", user_dir);
    fs::create_dir_all(&user_dir).context("Failed to create systemd user directory")?;

    // 3. Create config directory and env file
    let config_dir = config_dir()?;
    fs::create_dir_all(&config_dir).context("Failed to create sdtab config directory")?;

    let env_path = global_env_path()?;
    if !Path::new(&env_path).exists() {
        let template = "# sdtab global environment variables\n\
                        # All services and timers inherit these settings.\n\
                        # Format: KEY=VALUE (one per line)\n\
                        #\n\
                        # PATH=/home/ec2-user/.local/share/mise/installs/node/24.4.1/bin:/usr/local/bin:/usr/bin:/bin\n\
                        # PYTHONUNBUFFERED=1\n";
        write_private_file(&env_path, template)?;
        println!("Created: {} (edit to set PATH etc.)", env_path);
    } else {
        println!("Exists: {}", env_path);
    }

    // 4. Set up failure notification if webhook, mention, or command provided
    if slack_webhook.is_some() || slack_mention.is_some() || on_failure_command.is_some() {
        setup_notify(slack_webhook, slack_mention, on_failure_command)?;
    }

    // 5. Optionally install Claude Code skill file
    if install_skill {
        install_claude_skill()?;
    }

    // 6. Reload systemd user daemon
    println!("Reloading systemd user daemon...");
    systemctl::daemon_reload()?;

    println!("sdtab initialized successfully.");
    Ok(())
}

fn setup_notify(
    webhook: Option<&str>,
    mention: Option<&str>,
    on_failure_command: Option<&str>,
) -> Result<()> {
    if let Some(cmd) = on_failure_command {
        config::validate_on_failure_command(cmd)?;
    }

    // Load existing config and update
    let mut cfg = config::load()?;
    if let Some(webhook) = webhook {
        cfg.notify.slack_webhook = Some(webhook.to_string());
    }
    if let Some(mention) = mention {
        // Accept: user ID (U0123456789), !here, !channel, !subteam^ID
        let valid = mention == "!here"
            || mention == "!channel"
            || mention.starts_with("!subteam^")
            || mention.chars().all(|c| c.is_ascii_alphanumeric());
        if !valid {
            bail!(
                "Invalid slack-mention '{}': expected user ID (U0123456789), !here, or !channel",
                mention
            );
        }
        cfg.notify.slack_mention = Some(mention.to_string());
    }
    if let Some(cmd) = on_failure_command {
        cfg.notify.on_failure_command = Some(cmd.to_string());
    }

    // Slack webhook path builds JSON with jq and requires a webhook URL.
    if cfg.notify.on_failure_command.is_none() {
        if Command::new("which")
            .arg("jq")
            .output()
            .map_or(true, |o| !o.status.success())
        {
            bail!("jq is required for Slack notifications. Install it with your package manager (e.g., sudo apt install jq / sudo yum install jq)");
        }
        if cfg.notify.slack_webhook.is_none() {
            bail!("Slack webhook URL is required. Use --slack-webhook to set it.");
        }
    }

    config::save(&cfg)?;
    println!("Saved: {}", config::config_path()?);

    // Write notify.env when a webhook is configured
    if let Some(webhook) = cfg.notify.slack_webhook.as_deref() {
        let notify_env_path = notify_env_path()?;
        let content = format!("SDTAB_SLACK_WEBHOOK={}\n", webhook);
        write_private_file(&notify_env_path, &content)?;
        println!("Created: {}", notify_env_path);
    }

    // Build notification message
    let mention_prefix = match &cfg.notify.slack_mention {
        Some(id) if id.starts_with('!') => format!("<!{}> ", id.trim_start_matches('!')),
        Some(id) => format!("<@{}> ", id),
        None => String::new(),
    };

    // Generate template unit sdtab-notify@.service
    let unit_dir = unit_dir()?;
    let template_path = format!("{}/sdtab-notify@.service", unit_dir);
    let notify_env_path = notify_env_path()?;
    let template = render_notify_template(
        &mention_prefix,
        cfg.notify.on_failure_command.as_deref(),
        &notify_env_path,
    );
    fs::write(&template_path, &template)
        .with_context(|| format!("Failed to write {}", template_path))?;
    println!("Created: {}", template_path);

    Ok(())
}

/// Render the `sdtab-notify@.service` template.
/// With `on_failure_command`, ExecStart runs that command directly and
/// EnvironmentFile is optional (`-` prefix). Without it, the legacy Slack
/// webhook pipeline via jq + curl is emitted.
pub fn render_notify_template(
    mention_prefix: &str,
    on_failure_command: Option<&str>,
    notify_env_path: &str,
) -> String {
    if let Some(command) = on_failure_command {
        format!(
            "[Unit]\n\
             Description=[sdtab] Failure notification for %i\n\
             \n\
             [Service]\n\
             Type=oneshot\n\
             Environment=\"SDTAB_UNIT=%i\" \"SDTAB_HOST=%H\" \"SDTAB_MENTION={mention_prefix}\"\n\
             ExecStart={command}\n\
             EnvironmentFile=-{env_path}\n",
            mention_prefix = mention_prefix,
            command = command,
            env_path = notify_env_path
        )
    } else {
        format!(
            "[Unit]\n\
             Description=[sdtab] Failure notification for %i\n\
             \n\
             [Service]\n\
             Type=oneshot\n\
             Environment=\"SDTAB_UNIT=%i\" \"SDTAB_HOST=%H\" \"SDTAB_MENTION={mention_prefix}\"\n\
             ExecStart=/bin/sh -c 'printf \"%%s\" \
             \"$SDTAB_MENTION[sdtab] $SDTAB_UNIT failed on $SDTAB_HOST\" \
             | jq -Rs \"{{text:.}}\" \
             | curl -sS --fail -X POST -H \"Content-Type: application/json\" -d @- \
             \"$SDTAB_SLACK_WEBHOOK\"'\n\
             EnvironmentFile={env_path}\n",
            mention_prefix = mention_prefix,
            env_path = notify_env_path
        )
    }
}

pub fn notify_env_path() -> Result<String> {
    let config = config_dir()?;
    Ok(format!("{}/notify.env", config))
}

const SKILL_CONTENT: &str = include_str!("../skill/sdtab.md");

const MANAGED_MARKER: &str = "managed by sdtab";

fn install_claude_skill() -> Result<()> {
    let home = std::env::var("HOME").context("Could not determine HOME directory")?;
    let skill_dir = format!("{}/.claude/commands", home);
    let skill_path = format!("{}/sdtab.md", skill_dir);

    // If file exists and lacks the managed marker, user has customized it — skip
    if Path::new(&skill_path).exists() {
        if let Ok(existing) = fs::read_to_string(&skill_path) {
            if !existing.contains(MANAGED_MARKER) {
                println!("Skipped: {} (customized by user)", skill_path);
                return Ok(());
            }
        }
    }

    fs::create_dir_all(&skill_dir).with_context(|| format!("Failed to create {}", skill_dir))?;

    fs::write(&skill_path, SKILL_CONTENT)
        .with_context(|| format!("Failed to write {}", skill_path))?;

    println!("Installed: {} (Claude Code skill)", skill_path);
    Ok(())
}

/// env_from accepts "ssmm" or "ssmm <args>" (e.g. "ssmm exec --prefix /amu-revo --no-shared --strict").
pub fn validate_env_from(env_from: Option<&str>) -> Result<()> {
    if let Some(v) = env_from {
        if v != "ssmm" && !v.starts_with("ssmm ") {
            bail!("invalid env_from '{}': expected 'ssmm' or 'ssmm <args>'", v);
        }
    }
    Ok(())
}

pub fn unit_dir() -> Result<String> {
    let home = std::env::var("HOME").context("Could not determine HOME directory")?;
    Ok(format!("{}/.config/systemd/user", home))
}

pub fn config_dir() -> Result<String> {
    let home = std::env::var("HOME").context("Could not determine HOME directory")?;
    Ok(format!("{}/.config/sdtab", home))
}

/// Default location of the declarative Sdtabfile.toml, if the user has adopted that workflow.
pub fn default_sdtabfile_path() -> Result<String> {
    let config = config_dir()?;
    Ok(format!("{}/Sdtabfile.toml", config))
}

pub fn global_env_path() -> Result<String> {
    let config = config_dir()?;
    Ok(format!("{}/env", config))
}

/// Read PATH from the global env file and return the directories
pub fn read_env_path() -> Result<Vec<PathBuf>> {
    let env_path = global_env_path()?;
    let content = match fs::read_to_string(&env_path) {
        Ok(c) => c,
        Err(_) => return Ok(vec![]),
    };

    for line in content.lines() {
        let line = line.trim();
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        if let Some(val) = line.strip_prefix("PATH=") {
            return Ok(val.split(':').map(PathBuf::from).collect());
        }
    }

    Ok(vec![])
}

/// Resolve a command name to an absolute path using the global env PATH.
/// If the command already starts with '/', return as-is.
/// Only resolves the first token (the binary name).
pub fn resolve_command(command: &str) -> Result<String> {
    let parts: Vec<&str> = command.splitn(2, char::is_whitespace).collect();
    let binary = parts[0];
    let args = if parts.len() > 1 { parts[1] } else { "" };

    // Already absolute path
    if binary.starts_with('/') {
        return Ok(command.to_string());
    }

    // Relative path like ./start.sh
    if binary.starts_with("./") || binary.starts_with("../") {
        return Ok(command.to_string());
    }

    // Try to resolve from global env PATH
    let path_dirs = read_env_path()?;
    for dir in &path_dirs {
        let candidate = dir.join(binary);
        if candidate.exists() {
            let resolved = candidate.to_string_lossy();
            if args.is_empty() {
                return Ok(resolved.to_string());
            } else {
                return Ok(format!("{} {}", resolved, args));
            }
        }
    }

    // Fallback: try system which
    if let Ok(output) = Command::new("which").arg(binary).output() {
        if output.status.success() {
            let full_path = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if args.is_empty() {
                return Ok(full_path);
            } else {
                return Ok(format!("{} {}", full_path, args));
            }
        }
    }

    anyhow::bail!(
        "Command '{}' not found. Add its directory to PATH in {}",
        binary,
        global_env_path().unwrap_or_default()
    )
}

/// Resolve an optional exec_start_pre/exec_stop_post command to its full-path
/// form, returning both the resolved value and (if it changed from the raw
/// input) the raw original for round-tripping through
/// `# sdtab:exec-start-pre=`/`# sdtab:exec-stop-post=` metadata comments
/// (mirrors the `command`/`original_command` pair).
pub fn resolve_optional_exec(raw: &Option<String>) -> Result<(Option<String>, Option<String>)> {
    let Some(raw) = raw else {
        return Ok((None, None));
    };
    let resolved = resolve_command(raw)?;
    let original = if resolved != *raw {
        Some(raw.clone())
    } else {
        None
    };
    Ok((Some(resolved), original))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notify_template_uses_custom_command() {
        let template = render_notify_template(
            "<@U0123456789> ",
            Some("/usr/local/bin/notify.sh"),
            "/home/user/.config/sdtab/notify.env",
        );
        assert!(template.contains("ExecStart=/usr/local/bin/notify.sh"));
        assert!(!template.contains("curl"));
        assert!(!template.contains("jq"));
        assert!(template.contains(
            "Environment=\"SDTAB_UNIT=%i\" \"SDTAB_HOST=%H\" \"SDTAB_MENTION=<@U0123456789> \""
        ));
        assert!(template.contains("EnvironmentFile=-/home/user/.config/sdtab/notify.env"));
    }

    #[test]
    fn notify_template_keeps_curl_when_command_unset() {
        let template = render_notify_template("", None, "/home/user/.config/sdtab/notify.env");
        assert!(template.contains("ExecStart=/bin/sh -c"));
        assert!(template.contains("curl -sS --fail"));
        assert!(template.contains("jq -Rs"));
        assert!(template.contains("EnvironmentFile=/home/user/.config/sdtab/notify.env\n"));
        assert!(!template.contains("EnvironmentFile=-/home/user/.config/sdtab/notify.env"));
    }
}
