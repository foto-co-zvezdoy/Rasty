use anyhow::{Context, Result};
use serde::Deserialize;
use std::path::PathBuf;

#[derive(Debug, Deserialize)]
pub struct Config {
    pub api_id: i32,
    pub api_hash: String,
    #[serde(default = "default_session")]
    pub session_path: PathBuf,
    #[serde(default = "default_prefix")]
    pub prefix: String,
    #[serde(default = "default_modules")]
    pub modules_dir: PathBuf,

    #[serde(default)]
    pub bot_token: Option<String>,
    #[serde(default)]
    pub forum_channel_id: Option<i64>,
    #[serde(default)]
    pub backup_topic_id: Option<i64>,
    #[serde(default)]
    pub owner_id: Option<i64>,
}

fn default_session() -> PathBuf {
    PathBuf::from("elys-rust.session")
}
fn default_prefix() -> String {
    ".".to_string()
}
fn default_modules() -> PathBuf {
    PathBuf::from("modules")
}

impl Config {
    pub fn load(path: &PathBuf) -> Result<Self> {
        let text = std::fs::read_to_string(path).with_context(|| {
            format!(
                "config not found: {} (copy config.example.toml to config.toml and fill api_id/api_hash)",
                path.display()
            )
        })?;
        let cfg: Config =
            toml::from_str(&text).with_context(|| format!("invalid config {}", path.display()))?;
        if cfg.api_id == 0 || cfg.api_hash.trim().is_empty() {
            anyhow::bail!("config: api_id/api_hash are empty");
        }
        if cfg.prefix.is_empty() {
            anyhow::bail!("config: prefix must not be empty");
        }
        Ok(cfg)
    }
}
