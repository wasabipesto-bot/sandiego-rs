use super::{App, Failure};
use askama::Template;
use axum::{extract::State, http::header, response::Html, response::IntoResponse};
use chrono::{DateTime, NaiveDate, Utc};
use std::fmt::Write;

#[derive(sqlx::FromRow)]
struct Connector {
    connector: String,
    last_attempt: Option<DateTime<Utc>>,
    last_success: Option<DateTime<Utc>>,
    last_data: Option<DateTime<Utc>>,
    last_error: Option<String>,
}

#[derive(sqlx::FromRow)]
struct Coverage {
    name: String,
    category: String,
    unit: String,
    first_day: Option<NaiveDate>,
    last_day: Option<NaiveDate>,
    days: i64,
    latest: Option<f64>,
    source: Option<String>,
}

#[derive(Template)]
#[template(path = "status.html")]
struct Status {
    connectors: Vec<Connector>,
    metrics: Vec<Coverage>,
    waiting: i64,
    version: &'static str,
}

impl Status {
    fn ago(&self, t: &Option<DateTime<Utc>>) -> String {
        t.map_or_else(|| "never".into(), |t| ago(Utc::now() - t))
    }
    fn number(&self, v: &Option<f64>) -> String {
        v.map_or_else(String::new, |v| if v.abs() >= 1000.0 { format!("{v:.0}") } else { format!("{v:.1}") })
    }
}

fn ago(d: chrono::Duration) -> String {
    let m = d.num_minutes();
    match m {
        ..1 => "just now".into(),
        1..120 => format!("{m} min ago"),
        120..2880 => format!("{} h ago", m / 60),
        _ => format!("{} days ago", m / 1440),
    }
}

pub async fn status(State(app): State<App>) -> Result<Html<String>, Failure> {
    let connectors = sqlx::query_as(
        "SELECT connector, last_attempt, last_success, last_data, last_error FROM connector_state ORDER BY 1",
    )
    .fetch_all(&app.pool)
    .await?;
    let metrics = sqlx::query_as(
        "SELECT m.name, m.category, m.unit, min(d.day) AS first_day, max(d.day) AS last_day, count(d.day) AS days,
                (array_agg(d.value ORDER BY d.day DESC))[1] AS latest,
                (SELECT s.name FROM source s WHERE s.id = (array_agg(d.source_id ORDER BY d.day DESC))[1]) AS source
         FROM metric m LEFT JOIN daily d ON d.metric_id = m.id AND d.stat = m.daily_stats[1]
         GROUP BY m.id ORDER BY m.category, m.name",
    )
    .fetch_all(&app.pool)
    .await?;
    let waiting = sqlx::query_scalar("SELECT count(*) FROM dirty_day").fetch_one(&app.pool).await?;
    let page = Status { connectors, metrics, waiting, version: env!("CARGO_PKG_VERSION") };
    Ok(Html(page.render()?))
}

pub async fn healthz(State(app): State<App>) -> Result<&'static str, Failure> {
    sqlx::query("SELECT 1").execute(&app.pool).await?;
    Ok("ok\n")
}

/// Prometheus metrics: whether data is flowing, never what it says.
pub async fn prometheus(State(app): State<App>) -> Result<impl IntoResponse, Failure> {
    let rows: Vec<(String, Option<f64>, Option<f64>, bool)> = sqlx::query_as(
        "SELECT connector, extract(epoch FROM last_success)::float8, extract(epoch FROM last_data)::float8,
                last_error IS NULL FROM connector_state ORDER BY 1",
    )
    .fetch_all(&app.pool)
    .await?;
    let waiting: i64 = sqlx::query_scalar("SELECT count(*) FROM dirty_day").fetch_one(&app.pool).await?;
    let mut out = String::new();
    writeln!(
        out,
        "# TYPE sandiego_build_info gauge\nsandiego_build_info{{version=\"{}\"}} 1",
        env!("CARGO_PKG_VERSION")
    )?;
    writeln!(out, "# TYPE sandiego_dirty_days gauge\nsandiego_dirty_days {waiting}")?;
    writeln!(out, "# TYPE sandiego_connector_ok gauge")?;
    for (name, _, _, ok) in &rows {
        writeln!(out, "sandiego_connector_ok{{connector=\"{name}\"}} {}", u8::from(*ok))?;
    }
    writeln!(out, "# TYPE sandiego_connector_last_success_timestamp_seconds gauge")?;
    for (name, t) in rows.iter().filter_map(|r| Some((&r.0, r.1?))) {
        writeln!(out, "sandiego_connector_last_success_timestamp_seconds{{connector=\"{name}\"}} {t}")?;
    }
    writeln!(out, "# TYPE sandiego_connector_last_data_timestamp_seconds gauge")?;
    for (name, t) in rows.iter().filter_map(|r| Some((&r.0, r.2?))) {
        writeln!(out, "sandiego_connector_last_data_timestamp_seconds{{connector=\"{name}\"}} {t}")?;
    }
    Ok(([(header::CONTENT_TYPE, "text/plain; version=0.0.4")], out))
}
