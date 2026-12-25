use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

fn config_path() -> PathBuf {
    let config_dir = dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("yay-sys-tray");
    config_dir.join("config.json")
}

/// Settings missing from the file take their value from [`Default`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub check_interval_enabled: bool,
    pub check_interval_minutes: u32,
    pub notify: String,
    pub terminal: String,
    pub noconfirm: bool,
    pub hold_terminal: bool,
    pub autostart: bool,
    pub close_after_update: bool,
    pub animations: bool,
    pub passwordless_updates: bool,
    pub restart_delay_seconds: u32,
    pub tailscale_enabled: bool,
    pub tailscale_tags: String,
    pub tailscale_timeout: u32,
    pub tailscale_ssh_user: String,
    pub scheduled_check_enabled: bool,
    pub scheduled_check_day: u32,
    pub scheduled_check_time: String,
    /// Warn before updating only part of what's available: a partial upgrade
    /// is the classic way to break an Arch install. Cleared by the dialog's
    /// "don't show this again".
    pub warn_partial_updates: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            check_interval_enabled: true,
            check_interval_minutes: 60,
            notify: "new_only".into(),
            // Filled in by `load`, which looks for an installed one.
            terminal: String::new(),
            noconfirm: false,
            hold_terminal: true,
            autostart: false,
            close_after_update: false,
            animations: true,
            passwordless_updates: false,
            restart_delay_seconds: 0,
            tailscale_enabled: false,
            tailscale_tags: "server,arch".into(),
            tailscale_timeout: 10,
            tailscale_ssh_user: String::new(),
            scheduled_check_enabled: false,
            scheduled_check_day: 5,
            scheduled_check_time: "02:00".into(),
            warn_partial_updates: true,
        }
    }
}

impl AppConfig {
    pub fn load() -> Self {
        let contents = fs::read_to_string(config_path()).unwrap_or_default();
        let mut config = Self::parse(&contents);
        if config.terminal.is_empty() {
            config.terminal = detect_terminal();
        }
        config
    }

    fn parse(contents: &str) -> Self {
        let mut config: AppConfig = serde_json::from_str(contents).unwrap_or_default();
        // Migrate old "tag:server,tag:arch" format to "server,arch"
        if config.tailscale_tags.contains("tag:") {
            config.tailscale_tags = config
                .tailscale_tags
                .split(',')
                .map(|t| t.trim().strip_prefix("tag:").unwrap_or(t.trim()))
                .collect::<Vec<_>>()
                .join(",");
        }
        config
    }

    pub fn save(&self) -> Result<(), String> {
        let path = config_path();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let json = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        fs::write(&path, json).map_err(|e| e.to_string())
    }
}

fn detect_terminal() -> String {
    for name in &["kitty", "ghostty", "alacritty", "konsole", "foot", "xterm"] {
        if which::which(name).is_ok() {
            return name.to_string();
        }
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_settings_take_their_defaults_and_unknown_ones_are_ignored() {
        let config = AppConfig::parse(r#"{ "noconfirm": true, "theme": "dark" }"#);
        assert!(config.noconfirm);
        assert!(config.hold_terminal && config.warn_partial_updates);
        assert_eq!(config.check_interval_minutes, 60);
        assert_eq!(config.tailscale_tags, "server,arch");
    }

    #[test]
    fn old_tag_prefixes_are_dropped() {
        let config = AppConfig::parse(r#"{ "tailscale_tags": "tag:server, tag:arch" }"#);
        assert_eq!(config.tailscale_tags, "server,arch");
    }
}
