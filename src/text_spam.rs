//! Independent exact-text spam policy. Matching is trim-only equality.
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::Value;

pub const MODE: &str = "exact_text";
pub const DEFAULT_MIN_LENGTH: usize = 20;

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub mode: String,
    pub window_secs: u64,
    pub min_channels: usize,
    pub min_length: usize,
    #[serde(default, skip_deserializing)]
    pub enforce: bool,
}

impl Policy {
    pub fn parse(rule: &crate::types::RuleDef) -> Result<Self> {
        let [mode, window_secs, min_channels, min_length] = match &rule.params {
            Value::Object(params) => {
                ensure!(
                    params.len() == 4,
                    "repeat-text parameters must contain exactly mode, window_secs, min_channels, and min_length"
                );
                let field = |key: &str| {
                    params
                        .get(key)
                        .with_context(|| format!("missing repeat-text parameter `{key}`"))
                };
                [
                    field("mode")?,
                    field("window_secs")?,
                    field("min_channels")?,
                    field("min_length")?,
                ]
            }
            // The previous struct decoder also accepted fields in declaration order.
            Value::Array(params) => {
                let [mode, window_secs, min_channels, min_length] = params.as_slice() else {
                    bail!("repeat-text parameter arrays must contain four elements");
                };
                [mode, window_secs, min_channels, min_length]
            }
            _ => bail!("repeat-text parameters must be an object or a four-element array"),
        };
        ensure!(
            mode.as_str() == Some(MODE),
            "repeat-text detection requires exact_text"
        );
        let window_secs = window_secs
            .as_u64()
            .filter(|secs| (1..=600).contains(secs))
            .context("text window must be 1–600 seconds")?;
        let min_channels = min_channels
            .as_u64()
            .filter(|channels| (2..=10).contains(channels))
            .context("text channel threshold must be 2–10")?;
        let min_length = min_length
            .as_u64()
            .filter(|length| (1..=2000).contains(length))
            .context("text minimum length must be 1–2000 Unicode scalars")?;
        if rule.dry_run {
            ensure!(
                rule.actions.iter().all(|a| a.action == "log"),
                "repeat-text test mode cannot configure punitive actions"
            );
        } else {
            crate::custom_rules::validate_spam_enforcement(rule, "text")?;
        }
        Ok(Self {
            mode: MODE.into(),
            window_secs,
            min_channels: min_channels as usize,
            min_length: min_length as usize,
            enforce: !rule.dry_run,
        })
    }
}

pub fn normalize(text: &str) -> String {
    text.trim().to_string()
}

pub fn long_enough(text: &str, minimum: usize) -> bool {
    if text.is_empty() || text.len() < minimum {
        return false;
    }
    // A UTF-8 scalar occupies at most four bytes.
    text.len().div_ceil(4) >= minimum || text.chars().count() >= minimum
}
