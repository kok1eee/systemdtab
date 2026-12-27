use std::fs;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::init;

#[derive(Serialize, Deserialize, Default)]
pub struct Config {
    #[serde(default)]
    pub notify: NotifyConfig,
}

#[derive(Serialize, Deserialize, Default)]
pub struct NotifyConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slack_webhook: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slack_mention: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_failure_command: Option<String>,
}

impl NotifyConfig {
    /// Unit name to attach as `OnFailure=`. Enabled by either a Slack webhook
    /// or a custom `on_failure_command`.
    pub fn on_failure_target(&self) -> Option<&'static str> {
        if self.slack_webhook.is_some() || self.on_failure_command.is_some() {
            Some("sdtab-notify@%n.service")
        } else {
            None
        }
    }
}

/// `--on-failure-command` must be a single absolute path without whitespace,
/// newlines, systemd specifiers (`%`), or shell variables (`$`).
pub fn validate_on_failure_command(cmd: &str) -> Result<()> {
    if !cmd.starts_with('/') {
        anyhow::bail!(
            "Invalid on-failure command '{}': must be an absolute path starting with '/'",
            cmd
        );
    }
    if cmd.chars().any(|c| c.is_whitespace()) || cmd.contains('%') || cmd.contains('$') {
        anyhow::bail!(
            "Invalid on-failure command '{}': must not contain whitespace, newline, '%', or '$'",
            cmd
        );
    }
    Ok(())
}

pub fn config_path() -> Result<String> {
    let config_dir = init::config_dir()?;
    Ok(format!("{}/config.toml", config_dir))
}

pub fn load() -> Result<Config> {
    let path = config_path()?;
    match fs::read_to_string(&path) {
        Ok(content) => {
            let config: Config =
                toml::from_str(&content).with_context(|| format!("Failed to parse {}", path))?;
            Ok(config)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
        Err(e) => Err(e).with_context(|| format!("Failed to read {}", path)),
    }
}

pub fn save(config: &Config) -> Result<()> {
    let path = config_path()?;
    let config_dir = init::config_dir()?;
    fs::create_dir_all(&config_dir).with_context(|| format!("Failed to create {}", config_dir))?;
    let content = toml::to_string_pretty(config).context("Failed to serialize config")?;
    init::write_private_file(&path, &content)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_config() {
        let config = Config::default();
        assert!(config.notify.slack_webhook.is_none());
    }

    #[test]
    fn test_serialize_empty_config() {
        let config = Config::default();
        let toml_str = toml::to_string_pretty(&config).unwrap();
        assert!(toml_str.contains("[notify]"));
        assert!(!toml_str.contains("slack_webhook"));
    }

    #[test]
    fn test_serialize_with_webhook() {
        let config = Config {
            notify: NotifyConfig {
                slack_webhook: Some("https://hooks.slack.com/services/T/B/X".to_string()),
                slack_mention: None,
                on_failure_command: None,
            },
        };
        let toml_str = toml::to_string_pretty(&config).unwrap();
        assert!(toml_str.contains("slack_webhook = \"https://hooks.slack.com/services/T/B/X\""));
    }

    #[test]
    fn test_deserialize_config() {
        let toml_str = r#"
[notify]
slack_webhook = "https://hooks.slack.com/services/T/B/X"
"#;
        let config: Config = toml::from_str(toml_str).unwrap();
        assert_eq!(
            config.notify.slack_webhook,
            Some("https://hooks.slack.com/services/T/B/X".to_string())
        );
    }

    #[test]
    fn test_deserialize_empty() {
        let config: Config = toml::from_str("").unwrap();
        assert!(config.notify.slack_webhook.is_none());
        assert!(config.notify.on_failure_command.is_none());
    }

    #[test]
    fn test_on_failure_command_roundtrip() {
        let config = Config {
            notify: NotifyConfig {
                slack_webhook: None,
                slack_mention: None,
                on_failure_command: Some("/usr/local/bin/notify.sh".to_string()),
            },
        };
        let toml_str = toml::to_string_pretty(&config).unwrap();
        assert!(toml_str.contains("on_failure_command = \"/usr/local/bin/notify.sh\""));
        let parsed: Config = toml::from_str(&toml_str).unwrap();
        assert_eq!(
            parsed.notify.on_failure_command.as_deref(),
            Some("/usr/local/bin/notify.sh")
        );
    }

    #[test]
    fn test_on_failure_target() {
        let none = NotifyConfig::default();
        assert!(none.on_failure_target().is_none());

        let webhook_only = NotifyConfig {
            slack_webhook: Some("https://example.invalid".to_string()),
            ..Default::default()
        };
        assert_eq!(
            webhook_only.on_failure_target(),
            Some("sdtab-notify@%n.service")
        );

        let command_only = NotifyConfig {
            on_failure_command: Some("/usr/local/bin/notify.sh".to_string()),
            ..Default::default()
        };
        assert_eq!(
            command_only.on_failure_target(),
            Some("sdtab-notify@%n.service")
        );
    }

    #[test]
    fn test_validate_on_failure_command() {
        assert!(validate_on_failure_command("/usr/local/bin/notify.sh").is_ok());
        assert!(validate_on_failure_command("/opt/notify").is_ok());
        assert!(validate_on_failure_command("relative/notify.sh").is_err());
        assert!(validate_on_failure_command("").is_err());
        assert!(validate_on_failure_command("/usr/local/bin/notify --flag").is_err());
        assert!(validate_on_failure_command("/usr/local/bin/notify\n").is_err());
        assert!(validate_on_failure_command("/usr/local/bin/%i").is_err());
        assert!(validate_on_failure_command("/usr/local/bin/$HOME").is_err());
    }
}
