//! `config.toml`: everything personal that must not live in the repository. Secrets come from the environment.
use anyhow::{Context, Result};
use chrono_tz::Tz;
use serde::Deserialize;
use std::{collections::BTreeMap, path::Path};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default = "home_zone")]
    pub timezone: Tz,
    pub access: Option<Access>,
    pub homeassistant: Option<HomeAssistant>,
    /// Metrics added to (or changed from) the built-in catalog.
    #[serde(default, rename = "metric")]
    pub metrics: Vec<MetricDef>,
}

/// Cloudflare Access application in front of the web pages.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Access {
    /// Such as `example.cloudflareaccess.com`.
    pub team_domain: String,
    pub audience: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HomeAssistant {
    pub url: String,
    #[serde(default = "five_minutes")]
    pub poll_seconds: u64,
    #[serde(default, rename = "entity")]
    pub entities: Vec<Entity>,
}

// serde cannot combine deny_unknown_fields with flatten.
#[derive(Debug, Clone, Deserialize)]
pub struct Entity {
    pub id: String,
    #[serde(flatten)]
    pub mode: Mode,
}

/// How an entity's history becomes data.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum Mode {
    /// A reading that holds until the next one, but never longer than `max_hold_hours`.
    Reading {
        metric: String,
        #[serde(default = "one_day")]
        max_hold_hours: f64,
    },
    /// A counter that restarts every day, such as the phone's step count.
    DailyCounter {
        metric: String,
        /// Largest believable increase per minute; a bigger jump is spread further back.
        max_per_minute: f64,
    },
    /// The Companion App's sleep segment sensor.
    SleepSegment,
    /// Each stretch in one state is a span. With `labels`, states not listed are ignored.
    State {
        kind: String,
        #[serde(default)]
        labels: BTreeMap<String, String>,
    },
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetricDef {
    pub key: String,
    pub name: String,
    pub unit: String,
    pub category: String,
    pub stats: Vec<String>,
    pub span_kind: Option<String>,
    pub span_label: Option<String>,
    #[serde(default)]
    pub whole_night: bool,
    #[serde(default)]
    pub intraday: bool,
    #[serde(default)]
    pub description: String,
    /// Source keys, best first.
    pub sources: Vec<String>,
}

fn home_zone() -> Tz {
    chrono_tz::America::New_York
}
fn five_minutes() -> u64 {
    300
}
fn one_day() -> f64 {
    24.0
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        text.parse().with_context(|| format!("parsing {}", path.display()))
    }
}

impl std::str::FromStr for Config {
    type Err = toml::de::Error;
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        toml::from_str(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn example_config_parses() {
        let config: Config = include_str!("../../../config.example.toml").parse().unwrap();
        assert!(config.homeassistant.unwrap().entities.len() >= 4);
        assert!(!config.metrics.is_empty());
    }
}
