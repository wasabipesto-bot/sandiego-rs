//! The first page: one-tap entry, then today's and yesterday's numbers.
use super::{App, Failure};
use anyhow::anyhow;
use askama::Template;
use axum::{
    Form,
    extract::State,
    http::StatusCode,
    response::{Html, Redirect},
};
use chrono::{DateTime, Days, Duration, NaiveDate, NaiveDateTime, TimeZone, Utc};
use sandiego_core::{days::touched, write};
use sandiego_sources::phone::MOODS;
use serde::Deserialize;

/// Metrics that may be entered and undone here.
const ENTERED: [&str; 2] = ["mood", "water"];
/// Shown on the page, in this order.
const SHOWN: [&str; 10] = [
    "sleep",
    "time_in_bed",
    "steps",
    "resting_heart_rate",
    "hrv",
    "readiness_score",
    "mood",
    "water",
    "outdoor_temperature",
    "indoor_temperature",
];

struct Entry {
    metric: String,
    text: String,
    note: String,
    when: String,
    /// Exact time, to find the entry again when undoing.
    ts: String,
}

struct Number {
    name: String,
    today: String,
    yesterday: String,
}

#[derive(Template)]
#[template(path = "today.html")]
struct Today {
    moods: [(u8, &'static str); 3],
    glass: String,
    entries: Vec<Entry>,
    numbers: Vec<Number>,
}

fn plain(v: f64) -> String {
    let s = format!("{v:.1}");
    s.strip_suffix(".0").map_or(s.clone(), str::to_string)
}

fn shown(value: Option<f64>, unit: &str) -> String {
    match (value, unit) {
        (None, _) => String::new(),
        (Some(v), "h") => {
            let minutes = (v * 60.0).round() as i64;
            format!("{} h {:02} min", minutes / 60, minutes % 60)
        }
        (Some(v), unit) => format!("{} {unit}", plain(v)),
    }
}

pub fn mood(value: f64) -> &'static str {
    MOODS.iter().find(|(n, _)| f64::from(*n) == value).map_or("Mood", |(_, name)| name)
}

pub async fn today(State(app): State<App>) -> Result<Html<String>, Failure> {
    let now = Utc::now();
    let today: NaiveDate = now.with_timezone(&app.tz).date_naive();
    let rows: Vec<(String, DateTime<Utc>, f64, Option<String>)> = sqlx::query_as(
        "SELECT m.key, s.ts, s.value, s.note FROM sample s JOIN metric m ON m.id = s.metric_id
         JOIN source x ON x.id = s.source_id
         WHERE x.key = 'manual' AND m.key = ANY($1) AND s.ts > $2 ORDER BY s.ts DESC LIMIT 12",
    )
    .bind(ENTERED)
    .bind(now - Duration::days(2))
    .fetch_all(&app.pool)
    .await?;
    let entries = rows
        .into_iter()
        .map(|(metric, ts, value, note)| Entry {
            text: if metric == "mood" { mood(value).into() } else { format!("Water, {} oz", plain(value)) },
            metric,
            note: note.unwrap_or_default(),
            when: ts.with_timezone(&app.tz).format("%a %-I:%M %p").to_string(),
            ts: ts.to_rfc3339(),
        })
        .collect();
    let values: Vec<(String, String, Option<f64>, Option<f64>)> = sqlx::query_as(
        "SELECT m.name, m.unit, max(d.value) FILTER (WHERE d.day = $2), max(d.value) FILTER (WHERE d.day = $3)
         FROM metric m LEFT JOIN daily d ON d.metric_id = m.id AND d.stat = m.daily_stats[1] AND d.day IN ($2, $3)
         WHERE m.key = ANY($1) GROUP BY m.id HAVING count(d.value) > 0 ORDER BY array_position($1, m.key)",
    )
    .bind(SHOWN.map(String::from).to_vec())
    .bind(today)
    .bind(today - Days::new(1))
    .fetch_all(&app.pool)
    .await?;
    let numbers = values
        .into_iter()
        .map(|(name, unit, a, b)| Number { name, today: shown(a, &unit), yesterday: shown(b, &unit) })
        .collect();
    let page = Today { moods: MOODS, glass: plain(app.glass), entries, numbers };
    Ok(Html(page.render()?))
}

#[derive(Deserialize)]
pub struct NewEntry {
    mood: Option<u8>,
    water: Option<String>,
    #[serde(default)]
    note: String,
    /// `2026-06-01T13:05`, home time; empty means now.
    #[serde(default)]
    at: String,
}

pub async fn add(State(app): State<App>, Form(f): Form<NewEntry>) -> Result<Redirect, Failure> {
    let bad = |m: &str| Failure::new(StatusCode::BAD_REQUEST, m);
    let (key, value) = match (f.mood, f.water) {
        (Some(n), None) if MOODS.iter().any(|m| m.0 == n) => ("mood", f64::from(n)),
        (None, Some(_)) => ("water", app.glass),
        _ => return Err(bad("choose a mood or water")),
    };
    let ts = if f.at.is_empty() {
        Utc::now()
    } else {
        let local =
            NaiveDateTime::parse_from_str(&f.at, "%Y-%m-%dT%H:%M").map_err(|_| bad("that time is not readable"))?;
        app.tz.from_local_datetime(&local).earliest().ok_or_else(|| bad("that time does not exist"))?.to_utc()
    };
    if ts > Utc::now() + Duration::minutes(1) {
        return Err(bad("that time is in the future"));
    }
    let note = f.note.trim();
    let (metric, _) = write::metric(&app.pool, key).await?;
    let source = write::source_id(&app.pool, "manual").await?;
    let mut tx = app.pool.begin().await?;
    // Two glasses given the same minute by hand are still two glasses, so step past an entry already there.
    let done = sqlx::query(
        "INSERT INTO sample (metric_id, source_id, ts, value, note)
         SELECT $1, $2, t, $4, nullif($5, '') FROM generate_series($3::timestamptz, $3 + interval '59 seconds', '1 second') t
         WHERE NOT EXISTS (SELECT FROM sample s WHERE s.metric_id = $1 AND s.source_id = $2 AND s.ts = t)
         ORDER BY t LIMIT 1",
    )
    .bind(metric)
    .bind(source)
    .bind(ts)
    .bind(value)
    .bind(note)
    .execute(&mut *tx)
    .await?;
    if done.rows_affected() == 0 {
        return Err(anyhow!("no free moment for the entry").into());
    }
    write::mark_dirty(&mut tx, &touched(app.tz, ts, ts).into_iter().collect()).await?;
    tx.commit().await?;
    Ok(Redirect::to("/"))
}

#[derive(Deserialize)]
pub struct Undo {
    metric: String,
    ts: DateTime<Utc>,
}

pub async fn undo(State(app): State<App>, Form(f): Form<Undo>) -> Result<Redirect, Failure> {
    if !ENTERED.contains(&f.metric.as_str()) {
        return Err(Failure::new(StatusCode::BAD_REQUEST, "only entries made here can be undone"));
    }
    let (metric, _) = write::metric(&app.pool, &f.metric).await?;
    let source = write::source_id(&app.pool, "manual").await?;
    let mut tx = app.pool.begin().await?;
    sqlx::query("DELETE FROM sample WHERE metric_id = $1 AND source_id = $2 AND ts = $3")
        .bind(metric)
        .bind(source)
        .bind(f.ts)
        .execute(&mut *tx)
        .await?;
    write::mark_dirty(&mut tx, &touched(app.tz, f.ts, f.ts).into_iter().collect()).await?;
    tx.commit().await?;
    Ok(Redirect::to("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_read_naturally() {
        assert_eq!(shown(Some(7.55), "h"), "7 h 33 min");
        assert_eq!(shown(Some(1.9999), "h"), "2 h 00 min");
        assert_eq!(shown(Some(12118.0), "steps"), "12118 steps");
        assert_eq!(shown(Some(68.74), "°F"), "68.7 °F");
        assert_eq!(shown(None, "°F"), "");
    }
}
