use super::{App, Failure};
use askama::Template;
use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{Html, IntoResponse, Redirect},
};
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
    /// Services that can be connected here: name, title, and whether they are.
    services: Vec<(&'static str, &'static str, bool)>,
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
         GROUP BY m.id HAVING count(d.day) > 0 ORDER BY m.category, m.name",
    )
    .fetch_all(&app.pool)
    .await?;
    let waiting = sqlx::query_scalar("SELECT count(*) FROM dirty_day").fetch_one(&app.pool).await?;
    let connected: Vec<String> =
        sqlx::query_scalar("SELECT connector FROM connector_secret").fetch_all(&app.pool).await?;
    let services = app
        .services
        .iter()
        .map(|(name, s)| (*name, s.app.service.title, connected.iter().any(|c| c == name)))
        .collect();
    let page = Status { connectors, metrics, waiting, services, version: env!("CARGO_PKG_VERSION") };
    Ok(Html(page.render()?))
}

const STATE_COOKIE: &str = "sandiego_connect_state";

/// Send the browser to the service, remembering a random value that must come back with it.
pub async fn connect(State(app): State<App>, Path(name): Path<String>) -> Result<impl IntoResponse, Failure> {
    let service = app.services.get(name.as_str()).ok_or_else(|| Failure::new(StatusCode::NOT_FOUND, "not set up"))?;
    let state: String = std::iter::repeat_with(rand::random::<u8>).take(16).map(|b| format!("{b:02x}")).collect();
    let cookie = format!("{STATE_COOKIE}={state}; Path=/connect; Max-Age=600; HttpOnly; Secure; SameSite=Lax");
    Ok(([(header::SET_COOKIE, cookie)], Redirect::to(&service.app.authorize_url(&state)?)))
}

#[derive(serde::Deserialize)]
pub struct Returned {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

pub async fn connected(
    State(app): State<App>,
    Path(name): Path<String>,
    headers: HeaderMap,
    Query(q): Query<Returned>,
) -> Result<Redirect, Failure> {
    let service = app.services.get(name.as_str()).ok_or_else(|| Failure::new(StatusCode::NOT_FOUND, "not set up"))?;
    let refuse = |why: &str| Failure::new(StatusCode::BAD_REQUEST, why);
    let cookies = headers.get(header::COOKIE).and_then(|v| v.to_str().ok()).unwrap_or_default();
    let sent = cookies.split("; ").find_map(|c| c.strip_prefix(STATE_COOKIE)?.strip_prefix('='));
    if q.state.is_none() || q.state.as_deref() != sent {
        return Err(refuse("this sign-in did not start here, or took too long; press Connect again"));
    }
    if let Some(e) = q.error {
        return Err(refuse(&format!("{} said: {e}", service.app.service.title)));
    }
    let code = q.code.ok_or_else(|| refuse("no code was sent"))?;
    service.app.connect(&app.pool, &code).await.map_err(|e| {
        tracing::error!("connecting {name}: {e:#}");
        Failure::new(StatusCode::BAD_GATEWAY, format!("{e:#}"))
    })?;
    service.kick.notify_one();
    Ok(Redirect::to("/status"))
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
