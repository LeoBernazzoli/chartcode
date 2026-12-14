//! Optional `chartcode.toml` settings, read by `chartcode bootstrap`:
//!
//! ```toml
//! [sources]
//! conversations = true          # read this project's Claude Code transcripts
//! documents = ["docs/spec.md"]  # split these documents into chunks
//! ```
//!
//! Code is always indexed from the project root, skipping ignored files
//! (see [`crate::bootstrap`]). Settings from older versions are ignored.

use serde::Deserialize;
use std::path::Path;

#[derive(Debug, Default, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub sources: SourcesConfig,
}

#[derive(Debug, Deserialize)]
pub struct SourcesConfig {
    /// Read the project's Claude Code conversations.
    #[serde(default = "default_true")]
    pub conversations: bool,
    /// Documents to split into chunks.
    #[serde(default)]
    pub documents: Vec<String>,
}

fn default_true() -> bool {
    true
}

impl Default for SourcesConfig {
    fn default() -> Self {
        Self {
            conversations: true,
            documents: vec![],
        }
    }
}

/// Load config from file, or return defaults if the file doesn't exist or
/// can't be parsed.
pub fn load_config(path: &Path) -> Config {
    if path.exists() {
        let content = std::fs::read_to_string(path).unwrap_or_default();
        toml::from_str(&content).unwrap_or_default()
    } else {
        Config::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_config() {
        let toml_str = r#"
[sources]
conversations = false
documents = ["docs/spec.md"]
"#;
        let config: Config = toml::from_str(toml_str).unwrap();
        assert!(!config.sources.conversations);
        assert_eq!(config.sources.documents, vec!["docs/spec.md"]);
    }

    #[test]
    fn test_default_config() {
        for config in [Config::default(), toml::from_str("").unwrap()] {
            assert!(config.sources.conversations);
            assert!(config.sources.documents.is_empty());
        }
    }

    #[test]
    fn test_settings_from_older_versions_are_ignored() {
        let toml_str = r#"
[sources]
code = ["src/**/*.rs"]
documents = ["docs/spec.md"]

[bootstrap]
on_first_session = true

[extraction]
model = "sonnet"

[impact]
depth = 3
"#;
        let config: Config = toml::from_str(toml_str).unwrap();
        assert!(config.sources.conversations);
        assert_eq!(config.sources.documents, vec!["docs/spec.md"]);
    }

    #[test]
    fn test_load_nonexistent_file() {
        let config = load_config(Path::new("/nonexistent/chartcode.toml"));
        assert!(config.sources.conversations);
    }
}
