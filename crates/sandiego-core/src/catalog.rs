//! The built-in metrics and sources. `config.toml` can add to them.
use crate::{
    config::{Config, MetricDef},
    rollup::known_stat,
};
use anyhow::{Result, ensure};
use sqlx::PgPool;
use std::collections::HashMap;

pub const SOURCES: &[(&str, &str)] = &[
    ("manual", "Entered by hand"),
    ("oura", "Oura"),
    ("homeassistant", "Home Assistant"),
    ("prometheus", "Home Assistant, via Prometheus"),
    ("ha_history", "Home Assistant, 15-minute history"),
    ("fitbit", "Fitbit"),
    ("google_fit", "Google Fit"),
    ("google_takeout", "Google Fit, from Takeout"),
    ("google_timeline", "Google Timeline"),
    ("openmeteo", "Open-Meteo"),
    ("asos", "Weather station archive"),
    ("spotify", "Spotify"),
    ("spotify_account", "Spotify, account data"),
    ("spotify_recent", "Spotify, recently played"),
    ("odometer", "Between odometer readings"),
    ("estimated", "Estimated since the last odometer reading"),
];

fn metric(key: &str, name: &str, unit: &str, category: &str, stats: &[&str], sources: &[&str]) -> MetricDef {
    MetricDef {
        key: key.into(),
        name: name.into(),
        unit: unit.into(),
        category: category.into(),
        stats: stats.iter().map(|s| (*s).into()).collect(),
        span_kind: None,
        span_label: None,
        whole_night: false,
        intraday: false,
        description: String::new(),
        sources: sources.iter().map(|s| (*s).into()).collect(),
    }
}

fn spans(mut m: MetricDef, kind: &str, label: &str) -> MetricDef {
    m.span_kind = Some(kind.into());
    // An empty label counts every span of the kind.
    m.span_label = (!label.is_empty()).then(|| label.into());
    m
}

fn night(mut m: MetricDef) -> MetricDef {
    m.whole_night = true;
    m
}

fn fast(mut m: MetricDef) -> MetricDef {
    m.intraday = true;
    m
}

fn about(mut m: MetricDef, text: &str) -> MetricDef {
    m.description = text.into();
    m
}

pub fn builtin() -> Vec<MetricDef> {
    let body =
        &["manual", "oura", "fitbit", "homeassistant", "prometheus", "ha_history", "google_takeout", "google_fit"];
    let home = &["manual", "homeassistant", "prometheus", "ha_history"];
    let place = &["manual", "google_timeline", "homeassistant", "prometheus", "ha_history"];
    let moving = &["manual", "homeassistant", "prometheus", "ha_history", "google_timeline", "google_takeout"];
    let driving = &["manual", "google_timeline", "homeassistant", "prometheus", "ha_history", "google_takeout"];
    let sky = &["openmeteo"];
    let ring = &["manual", "oura"];
    let hand = &["manual"];
    let outdoors = &["manual", "homeassistant", "prometheus", "ha_history", "asos"];
    let mut all = vec![
        fast(about(
            metric("steps", "Steps", "steps", "body", &["sum"], body),
            "Phone and wearable counts differ, so expect a jump where the source changes.",
        )),
        fast(metric(
            "heart_rate",
            "Heart rate",
            "bpm",
            "body",
            &["mean", "min", "p10", "p20", "p50", "p80", "p90", "max"],
            body,
        )),
        about(metric("hrv", "Heart rate variability", "ms", "body", &["mean"], body), "RMSSD during sleep."),
        about(
            night(spans(
                metric("time_in_bed", "Time in bed", "h", "sleep", &["hours", "start", "end"], body),
                "sleep",
                "main",
            )),
            "The longest sleep ending that day. start and end are hours from that day's midnight, so 11:30 PM is -0.5.",
        ),
        night(spans(metric("nap", "Naps", "h", "sleep", &["hours", "count"], body), "sleep", "nap")),
        metric("sleep", "Time asleep", "h", "sleep", &["hours"], body),
        fast(metric("indoor_temperature", "Indoor temperature", "°F", "climate", &["mean", "min", "max"], home)),
        fast(metric("indoor_humidity", "Indoor humidity", "%", "climate", &["mean", "min", "max"], home)),
        fast(metric("outdoor_temperature", "Outdoor temperature", "°F", "climate", &["mean", "min", "max"], outdoors)),
        fast(metric("outdoor_humidity", "Outdoor humidity", "%", "climate", &["mean", "min", "max"], outdoors)),
        fast(spans(metric("phone_time", "Phone in use", "h", "devices", &["hours"], home), "screen", "phone")),
        fast(metric("desktop_time", "Desktop in use", "h", "devices", &["hours"], home)),
        fast(metric("tv_time", "TV on", "h", "devices", &["hours"], home)),
    ];
    // Whole-night totals from the source, not sums of stage spans: a stage before midnight belongs to the next day.
    for (key, name) in [
        ("sleep_deep", "Deep sleep"),
        ("sleep_light", "Light sleep"),
        ("sleep_rem", "REM sleep"),
        ("sleep_awake", "Awake in bed"),
    ] {
        all.push(metric(key, name, "h", "sleep", &["hours"], body));
    }
    for (key, name, unit, category, text) in [
        ("sleep_score", "Sleep score", "points", "sleep", "Oura's score, 1 to 100."),
        ("sleep_efficiency", "Sleep efficiency", "%", "sleep", "Share of time in bed spent asleep."),
        ("sleep_latency", "Time to fall asleep", "min", "sleep", ""),
        ("breathing_rate", "Breathing rate in sleep", "breaths/min", "body", ""),
        ("resting_heart_rate", "Resting heart rate", "bpm", "body", "Lowest during the night."),
        ("readiness_score", "Readiness score", "points", "body", "Oura's score, 1 to 100."),
        ("skin_temperature_change", "Skin temperature change", "°C", "body", "Difference from your own baseline."),
        ("blood_oxygen", "Blood oxygen in sleep", "%", "body", ""),
        ("stress_high", "High stress", "h", "body", "Time in Oura's high stress zone."),
        ("recovery_high", "High recovery", "h", "body", "Time in Oura's high recovery zone."),
        ("activity_score", "Activity score", "points", "activity", "Oura's score, 1 to 100."),
        ("active_calories", "Active calories", "kcal", "activity", ""),
    ] {
        all.push(about(metric(key, name, unit, category, &["mean"], ring), text));
    }
    all.push(about(metric("mood", "Mood", "of 3", "wellbeing", &["mean", "count"], hand), "1 bad, 2 okay, 3 good."));
    all.push(metric("water", "Water", "fl oz", "wellbeing", &["sum"], hand));
    all.push(spans(metric("workout_time", "Workouts", "h", "activity", &["hours", "count"], ring), "workout", ""));
    for (key, name, label) in [("time_home", "Time at home", "Home"), ("time_work", "Time at work", "Work")] {
        all.push(spans(metric(key, name, "h", "places", &["hours"], place), "place", label));
    }
    for (key, name, label) in [
        ("activity_still", "Still", "still"),
        ("activity_walking", "Walking", "walking"),
        ("activity_running", "Running", "running"),
        ("activity_vehicle", "In a vehicle", "vehicle"),
    ] {
        // The phones of 2021 and 2022 rarely noted being still, so counting it would mean "almost never".
        let mut seldom = moving.to_vec();
        seldom.pop();
        seldom.push("-google_takeout");
        let sources: &[&str] = match label {
            "vehicle" => driving,
            "still" => &seldom,
            _ => moving,
        };
        all.push(spans(metric(key, name, "h", "activity", &["hours"], sources), "activity", label));
    }
    all.push(fast(about(
        spans(
            metric("listening_time", "Music", "h", "music", &["hours", "count"], &["manual", "spotify", "spotify_account", "spotify_recent"]),
            "listen",
            "",
        ),
        "Real play time from Spotify exports. The latest weeks are worked out from song lengths until an export covers them.",
    )));
    all.push(metric("weight", "Weight", "lb", "body", &["mean"], body));
    all.push(metric("drive_distance", "Driving distance", "mi", "travel", &["sum"], &["google_timeline"]));
    all.push(metric("walk_distance", "Walking distance", "mi", "travel", &["sum"], &["google_timeline"]));
    for (key, name, unit, stats) in [
        ("weather_temperature", "Temperature", "°F", &["mean", "min", "max"][..]),
        ("weather_humidity", "Humidity", "%", &["mean"]),
        ("weather_pressure", "Barometric pressure", "inHg", &["mean", "min", "max"]),
        ("weather_rain", "Rain and melted snow", "in", &["sum"]),
        ("weather_clouds", "Cloud cover", "%", &["mean"]),
        ("weather_sunshine", "Sunshine", "h", &["sum"]),
        ("weather_wind", "Wind speed", "mph", &["mean", "max"]),
        ("weather_uv", "UV index", "index", &["max"]),
        ("weather_pm25", "Fine particles (PM2.5)", "µg/m³", &["mean", "max"]),
        ("weather_air_quality", "US air quality index", "AQI", &["mean", "max"]),
    ] {
        all.push(about(
            metric(key, &format!("Weather: {}", name.to_lowercase()), unit, "weather", stats, sky),
            "Modelled for the area you were in, not measured at your house.",
        ));
    }
    all
}

fn vehicle(v: &crate::config::Vehicle) -> [MetricDef; 2] {
    let miles = format!("{} miles", v.name);
    [
        about(
            metric(
                &format!("odometer_{}", v.key),
                &format!("{} odometer", v.name),
                "mi",
                "travel",
                &["last"],
                &["manual"],
            ),
            "Readings only; not every day has one.",
        ),
        about(
            metric(&format!("miles_{}", v.key), &miles, "mi", "travel", &["sum"], &["odometer", "estimated"]),
            "Odometer readings spread over the days between them, in proportion to driving where that is known.",
        ),
    ]
}

/// Insert or update the catalog. Metrics no longer listed keep their data and definition.
pub async fn sync(pool: &PgPool, config: &Config) -> Result<()> {
    let vehicles: Vec<MetricDef> = config.vehicles.iter().flat_map(vehicle).collect();
    let mut tx = pool.begin().await?;
    for (key, name) in SOURCES {
        sqlx::query(
            "INSERT INTO source (key, name) VALUES ($1, $2) ON CONFLICT (key) DO UPDATE SET name = excluded.name",
        )
        .bind(key)
        .bind(name)
        .execute(&mut *tx)
        .await?;
    }
    let source_ids: HashMap<String, i16> =
        sqlx::query_as("SELECT key, id FROM source").fetch_all(&mut *tx).await?.into_iter().collect();
    for m in builtin().iter().chain(&vehicles).chain(&config.metrics) {
        for stat in &m.stats {
            ensure!(known_stat(stat), "metric {}: unknown statistic {stat:?}", m.key);
        }
        let rule = if m.whole_night { "end" } else { "split" };
        let id: i32 = sqlx::query_scalar(
            "INSERT INTO metric (key, name, unit, category, daily_stats, span_kind, span_label, day_rule, intraday, description)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
             ON CONFLICT (key) DO UPDATE SET name = excluded.name, unit = excluded.unit, category = excluded.category,
                 daily_stats = excluded.daily_stats, span_kind = excluded.span_kind, span_label = excluded.span_label,
                 day_rule = excluded.day_rule, intraday = excluded.intraday, description = excluded.description
             RETURNING id",
        )
        .bind(&m.key)
        .bind(&m.name)
        .bind(&m.unit)
        .bind(&m.category)
        .bind(&m.stats)
        .bind(&m.span_kind)
        .bind(&m.span_label)
        .bind(rule)
        .bind(m.intraday)
        .bind(&m.description)
        .fetch_one(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM metric_source WHERE metric_id = $1").bind(id).execute(&mut *tx).await?;
        for (n, key) in m.sources.iter().enumerate() {
            let (key, priority) = match key.strip_prefix('-') {
                Some(k) => (k, 0),
                None => (key.as_str(), n as i16 + 1),
            };
            let source = source_ids.get(key);
            ensure!(source.is_some(), "metric {}: unknown source {key:?}", m.key);
            sqlx::query("INSERT INTO metric_source (metric_id, source_id, priority) VALUES ($1, $2, $3)")
                .bind(id)
                .bind(source)
                .bind(priority)
                .execute(&mut *tx)
                .await?;
        }
    }
    tx.commit().await?;
    Ok(())
}
