//! Configuration loading and defaults.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Daemon configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub daemon: DaemonConfig,
    #[serde(default)]
    pub clipboard: ClipboardConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            daemon: DaemonConfig::default(),
            clipboard: ClipboardConfig::default(),
        }
    }
}

/// Daemon-specific configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonConfig {
    /// Maximum number of entries to keep.
    #[serde(default = "default_max_entries")]
    pub max_entries: u32,
    /// Maximum size of a single entry in bytes.
    #[serde(default = "default_max_entry_size")]
    pub max_entry_size: u64,
    /// Minimum size of an entry in bytes.
    #[serde(default = "default_min_entry_size")]
    pub min_entry_size: u64,
    /// Maximum age of entries in days (0 = no limit).
    #[serde(default)]
    pub max_age_days: u32,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            max_entries: default_max_entries(),
            max_entry_size: default_max_entry_size(),
            min_entry_size: default_min_entry_size(),
            max_age_days: 0,
        }
    }
}

/// Clipboard-specific configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClipboardConfig {
    /// MIME type patterns to ignore. A pattern matches an offered MIME
    /// type when it appears as a substring of it (case-insensitive),
    /// so the default `x-kde-passwordManagerHint` excludes any offer
    /// carrying that hint. The check runs against the entire offer
    /// before any content is read.
    #[serde(default = "default_ignore_mime_patterns")]
    pub ignore_mime_patterns: Vec<String>,
    /// Application patterns to ignore. Note: the ext-data-control
    /// protocol does not tell the daemon which application owns a
    /// selection, so these patterns currently have no source-app
    /// value to match against and are accepted for compatibility.
    #[serde(default)]
    pub ignore_app_patterns: Vec<String>,
}

impl Default for ClipboardConfig {
    fn default() -> Self {
        Self {
            ignore_mime_patterns: default_ignore_mime_patterns(),
            ignore_app_patterns: vec![],
        }
    }
}

fn default_ignore_mime_patterns() -> Vec<String> {
    vec![
        // Common password manager hints
        "x-kde-passwordManagerHint".to_string(),
    ]
}

fn default_max_entries() -> u32 {
    1000
}

fn default_max_entry_size() -> u64 {
    10 * 1024 * 1024 // 10 MB
}

fn default_min_entry_size() -> u64 {
    1
}

impl Config {
    /// Load configuration from file, or return defaults if file doesn't exist.
    pub fn load() -> Result<Self> {
        let path = wayclip_common::config_path();

        if path.exists() {
            Self::load_from(&path)
        } else {
            Ok(Self::default())
        }
    }

    /// Load configuration from a specific path.
    pub fn load_from(path: &PathBuf) -> Result<Self> {
        let content = std::fs::read_to_string(path)?;
        Self::parse(&content)
    }

    /// Parse configuration from a TOML string (real `toml` crate).
    pub fn parse(content: &str) -> Result<Self> {
        let config: Config = toml::from_str(content)
            .map_err(|e| anyhow::anyhow!("Failed to parse config: {}", e))?;
        Ok(config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toml_non_default_values_take_effect() {
        let cfg = Config::parse(
            r#"
[daemon]
max_entries = 42
max_entry_size = 12345
min_entry_size = 3
max_age_days = 7

[clipboard]
ignore_mime_patterns = ["x-custom-secret-hint"]
ignore_app_patterns = ["some-app"]
"#,
        )
        .unwrap();

        assert_eq!(cfg.daemon.max_entries, 42);
        assert_eq!(cfg.daemon.max_entry_size, 12345);
        assert_eq!(cfg.daemon.min_entry_size, 3);
        assert_eq!(cfg.daemon.max_age_days, 7);
        assert_eq!(
            cfg.clipboard.ignore_mime_patterns,
            vec!["x-custom-secret-hint".to_string()]
        );
        assert_eq!(
            cfg.clipboard.ignore_app_patterns,
            vec!["some-app".to_string()]
        );
    }

    #[test]
    fn toml_defaults_still_apply_when_keys_missing() {
        let cfg = Config::parse("[daemon]\nmax_entries = 5\n").unwrap();
        assert_eq!(cfg.daemon.max_entries, 5);
        assert_eq!(cfg.daemon.max_entry_size, default_max_entry_size());
        // The password-manager hint exclusion must survive a config
        // file that only sets other values.
        assert!(cfg
            .clipboard
            .ignore_mime_patterns
            .iter()
            .any(|p| p == "x-kde-passwordManagerHint"));

        let empty = Config::parse("").unwrap();
        assert_eq!(empty.daemon.max_entries, default_max_entries());
    }

    #[test]
    fn invalid_toml_is_rejected() {
        assert!(Config::parse("this is = = not toml [[[").is_err());
    }
}
