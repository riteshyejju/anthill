use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use crate::error::{AnthillError, Result};

/// Top-level `anthill.toml` configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnthillConfig {
    pub queen: QueenConfig,
    #[serde(default)]
    pub chambers: BTreeMap<String, ChamberConfig>,
}

impl AnthillConfig {
    pub fn from_toml_str(raw: &str) -> Result<Self> {
        let cfg: Self = toml::from_str(raw).map_err(|e| AnthillError::Config(e.to_string()))?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let raw = fs::read_to_string(path)?;
        Self::from_toml_str(&raw)
    }

    pub fn validate(&self) -> Result<()> {
        if self.queen.max_concurrent_chambers == 0 {
            return Err(AnthillError::Config(
                "queen.max_concurrent_chambers must be at least 1".into(),
            ));
        }
        if self.queen.model.trim().is_empty() {
            return Err(AnthillError::Config("queen.model cannot be empty".into()));
        }
        for (name, chamber) in &self.chambers {
            if name.trim().is_empty() {
                return Err(AnthillError::Config("chamber name cannot be empty".into()));
            }
            if chamber.model.trim().is_empty() {
                return Err(AnthillError::Config(format!(
                    "chambers.{name}.model cannot be empty"
                )));
            }
            if chamber.max_turns == 0 {
                return Err(AnthillError::Config(format!(
                    "chambers.{name}.max_turns must be at least 1"
                )));
            }
            if chamber.sandbox == SandboxKind::Docker && chamber.docker_image.is_none() {
                return Err(AnthillError::Config(format!(
                    "chambers.{name}.docker_image is required when sandbox = \"docker\""
                )));
            }
            for host in &chamber.network_allowlist {
                let trimmed = host.trim();
                if trimmed.is_empty()
                    || trimmed.contains("://")
                    || trimmed.contains('/')
                    || trimmed.chars().any(char::is_whitespace)
                {
                    return Err(AnthillError::Config(format!(
                        "chambers.{name}.network_allowlist entry '{host}' must be a bare hostname or *.domain pattern"
                    )));
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueenConfig {
    pub runner: RunnerKind,
    #[serde(default)]
    pub provider: Option<ProviderKind>,
    #[serde(default)]
    pub base_url: Option<String>,
    pub model: String,
    #[serde(default = "default_max_concurrent")]
    pub max_concurrent_chambers: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChamberConfig {
    pub runner: RunnerKind,
    #[serde(default)]
    pub provider: Option<ProviderKind>,
    #[serde(default)]
    pub base_url: Option<String>,
    pub model: String,
    #[serde(default)]
    pub sandbox: SandboxKind,
    #[serde(default)]
    pub docker_image: Option<String>,
    #[serde(default)]
    pub network: NetworkMode,
    #[serde(default)]
    pub network_allowlist: Vec<String>,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default = "default_max_turns")]
    pub max_turns: usize,
}

fn default_max_concurrent() -> usize {
    4
}

fn default_max_turns() -> usize {
    30
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunnerKind {
    #[serde(rename = "native")]
    Native,
    #[serde(rename = "cli:claude")]
    CliClaude,
    #[serde(rename = "cli:codex")]
    CliCodex,
    #[serde(rename = "cli:gemini")]
    CliGemini,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    OpenaiCompat,
    Anthropic,
    Gemini,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxKind {
    #[default]
    Worktree,
    Docker,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkMode {
    None,
    #[default]
    Allowlist,
    Open,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_example_config() {
        let raw = include_str!("../../../anthill.toml.example");
        let cfg = AnthillConfig::from_toml_str(raw).expect("example config should be valid");
        assert_eq!(cfg.queen.max_concurrent_chambers, 4);
        assert!(cfg.chambers.contains_key("scout"));
        assert!(cfg.chambers.contains_key("builder"));
        assert!(cfg.chambers.contains_key("critic"));
        assert_eq!(cfg.chambers["builder"].sandbox, SandboxKind::Docker);
        assert_eq!(cfg.chambers["critic"].provider, Some(ProviderKind::Gemini));
    }

    #[test]
    fn rejects_docker_chamber_without_image() {
        let raw = r#"
[queen]
runner = "native"
provider = "anthropic"
model = "claude-sonnet-4-5"

[chambers.builder]
runner = "native"
provider = "openai_compat"
model = "gpt-5"
sandbox = "docker"
"#;
        let err = AnthillConfig::from_toml_str(raw).unwrap_err();
        assert!(err.to_string().contains("docker_image"));
    }
}
