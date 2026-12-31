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
    pub oura: Option<Oura>,
    pub phone: Option<Phone>,
    pub prometheus: Option<Prometheus>,
    pub weather: Option<Weather>,
    pub spotify: Option<Spotify>,
    /// Names for places in Google Timeline, which knows them only by an id.
    #[serde(default, rename = "place")]
    pub places: Vec<Place>,
    #[serde(default, rename = "vehicle")]
    pub vehicles: Vec<Vehicle>,
    /// Where the web pages live, such as `https://sandiego.example.com`. Needed for signing in to Oura and for entry.
    pub public_url: Option<String>,
    #[serde(default = "glass")]
    pub water_glass_oz: f64,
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
pub struct Oura {
    #[serde(default = "half_hour")]
    pub poll_seconds: u64,
    #[serde(default = "day_and_a_half")]
    pub quiet_hours: f32,
}

/// Recently played songs, read from Spotify itself.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Spotify {
    /// Spotify only remembers the last 50 plays, so this must stay well under the time 50 songs take.
    #[serde(default = "quarter_hour")]
    pub poll_seconds: u64,
}

/// Open-Meteo. Coordinates are rounded to 0.1 degrees (about 7 miles) before they are sent.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Weather {
    /// Used for days whose location is unknown.
    pub latitude: f64,
    pub longitude: f64,
    pub since: chrono::NaiveDate,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Place {
    pub name: String,
    pub latitude: f64,
    pub longitude: f64,
    pub radius_m: f64,
    /// `Home` or `Work`: count time here as that, whatever Google thought.
    pub counts_as: Option<String>,
    /// The days it did, from the first up to but not including the last. Visits on other days do not count as it, even
    /// when Google thinks so: a parents' house stops being home.
    pub from: Option<chrono::NaiveDate>,
    pub until: Option<chrono::NaiveDate>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Vehicle {
    /// Used in metric names: `miles_<key>` and `odometer_<key>`.
    pub key: String,
    pub name: String,
    /// The one still in use: offered in the odometer form, and estimated after its latest reading.
    #[serde(default)]
    pub current: bool,
}

/// Notifications through Home Assistant's phone app.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Phone {
    /// The notify service, such as `mobile_app_pixel`.
    pub service: String,
    /// Local times to ask for a mood.
    #[serde(default)]
    pub mood_times: Vec<chrono::NaiveTime>,
}

/// Where `sandiego import prometheus` reads old Home Assistant values.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Prometheus {
    pub url: String,
    #[serde(default)]
    pub series: Vec<Series>,
    /// Nights inferred from phone charging.
    pub charging: Option<Charging>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Series {
    pub query: String,
    /// Unit of the exported value when it differs from the metric's.
    pub unit: Option<String>,
    #[serde(flatten)]
    pub mode: Mode,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Charging {
    /// Battery level in percent.
    pub level: String,
    /// When the battery state last changed, as a Unix time.
    pub changed: String,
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
    /// Alert when nothing new has arrived for this long.
    pub quiet_hours: Option<f32>,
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
    /// A text helper holding `<value> <time>`, written by an automation when a notification button is tapped.
    Tap { metric: String },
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
    /// Source keys, best first. A leading `-` means never use that source for this metric.
    pub sources: Vec<String>,
}

fn home_zone() -> Tz {
    chrono_tz::America::New_York
}
fn five_minutes() -> u64 {
    300
}
fn quarter_hour() -> u64 {
    900
}
fn half_hour() -> u64 {
    1800
}
fn day_and_a_half() -> f32 {
    36.0
}
fn glass() -> f64 {
    12.0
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
