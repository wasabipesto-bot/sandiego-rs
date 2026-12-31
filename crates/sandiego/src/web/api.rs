use super::{App, Failure};
use axum::{
    Json,
    extract::{Query, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, value::RawValue};
use sqlx::{AssertSqlSafe, PgPool, Postgres, Transaction};

const MAX_ROWS: usize = 10_000;
const MAX_SERIES_ROWS: i64 = 100_000;

fn bad(message: impl Into<String>) -> Failure {
    Failure::new(StatusCode::BAD_REQUEST, message)
}

fn reader(app: &App) -> Result<&PgPool, Failure> {
    app.reader.as_ref().ok_or_else(|| Failure::new(StatusCode::SERVICE_UNAVAILABLE, "the API is not set up"))
}

async fn begin(app: &App) -> Result<Transaction<'static, Postgres>, Failure> {
    let mut tx = reader(app)?.begin().await?;
    sqlx::query("SET LOCAL statement_timeout = '5s'").execute(&mut *tx).await?;
    Ok(tx)
}

#[derive(Serialize, sqlx::FromRow)]
pub struct Metric {
    key: String,
    name: String,
    unit: String,
    category: String,
    stats: Vec<String>,
    default_stat: String,
    intraday: bool,
    description: String,
    first_day: Option<NaiveDate>,
    last_day: Option<NaiveDate>,
}

pub async fn metrics(State(app): State<App>) -> Result<Json<Vec<Metric>>, Failure> {
    let mut tx = begin(&app).await?;
    Ok(Json(sqlx::query_as("SELECT * FROM api.metrics ORDER BY category, key").fetch_all(&mut *tx).await?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DailyParams {
    /// Comma-separated keys. A key alone means its default statistic; `heart_rate:p10` picks one, `heart_rate:*` all.
    metrics: String,
    from: Option<NaiveDate>,
    to: Option<NaiveDate>,
    format: Option<String>,
}

#[derive(Serialize, sqlx::FromRow)]
pub struct DailyRow {
    day: NaiveDate,
    metric: String,
    stat: String,
    value: f64,
    unit: String,
    source: Option<String>,
    hours_covered: Option<i16>,
}

pub async fn daily(State(app): State<App>, Query(p): Query<DailyParams>) -> Result<Response, Failure> {
    let (keys, stats): (Vec<String>, Vec<String>) = p
        .metrics
        .split(',')
        .map(|m| m.trim().split_once(':').unwrap_or((m.trim(), "")))
        .map(|(k, s)| (k.to_string(), s.to_string()))
        .unzip();
    let mut tx = begin(&app).await?;
    let unknown: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT k FROM unnest($1::text[]) k WHERE NOT EXISTS (SELECT FROM api.metrics m WHERE m.key = k)",
    )
    .bind(&keys)
    .fetch_all(&mut *tx)
    .await?;
    if !unknown.is_empty() {
        return Err(bad(format!("unknown metric: {}", unknown.join(", "))));
    }
    let rows: Vec<DailyRow> = sqlx::query_as(
        "SELECT d.* FROM unnest($1::text[], $2::text[]) AS want(key, stat)
         JOIN api.metrics m ON m.key = want.key
         JOIN api.daily d ON d.metric = m.key
             AND (want.stat = '*' OR d.stat = coalesce(nullif(want.stat, ''), m.default_stat))
         WHERE ($3::date IS NULL OR d.day >= $3) AND ($4::date IS NULL OR d.day <= $4)
         ORDER BY d.day, d.metric, d.stat LIMIT $5",
    )
    .bind(&keys)
    .bind(&stats)
    .bind(p.from)
    .bind(p.to)
    .bind(MAX_SERIES_ROWS)
    .fetch_all(&mut *tx)
    .await?;
    match p.format.as_deref() {
        None | Some("json") => Ok(Json(rows).into_response()),
        Some("csv") => {
            // Keys, statistics, units and sources never contain commas or quotes.
            let mut out = String::from("day,metric,stat,value,unit,source,hours_covered\n");
            for r in rows {
                let hours = r.hours_covered.map(|h| h.to_string()).unwrap_or_default();
                out += &format!(
                    "{},{},{},{},{},{},{hours}\n",
                    r.day,
                    r.metric,
                    r.stat,
                    r.value,
                    r.unit,
                    r.source.unwrap_or_default()
                );
            }
            Ok(([(header::CONTENT_TYPE, "text/csv; charset=utf-8")], out).into_response())
        }
        Some(other) => Err(bad(format!("unknown format {other:?}; use json or csv"))),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SampleParams {
    metric: String,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    /// `raw` (default) or `5m`.
    resolution: Option<String>,
}

#[derive(Serialize, sqlx::FromRow)]
pub struct SampleRow {
    ts: DateTime<Utc>,
    value: f64,
    width_s: Option<i32>,
    source: Option<String>,
}

pub async fn samples(State(app): State<App>, Query(p): Query<SampleParams>) -> Result<Json<Vec<SampleRow>>, Failure> {
    let sql = match p.resolution.as_deref() {
        None | Some("raw") => {
            "SELECT ts, value, width_s, source FROM api.samples WHERE metric = $1 AND ts >= $2 AND ts < $3
             ORDER BY ts LIMIT $4"
        }
        Some("5m") => {
            "SELECT ts, value, 300 AS width_s, source FROM api.five_minutes WHERE metric = $1 AND ts >= $2 AND ts < $3
             ORDER BY ts LIMIT $4"
        }
        Some(other) => return Err(bad(format!("unknown resolution {other:?}; use raw or 5m"))),
    };
    let mut tx = begin(&app).await?;
    let rows =
        sqlx::query_as(sql).bind(p.metric).bind(p.from).bind(p.to).bind(MAX_SERIES_ROWS).fetch_all(&mut *tx).await?;
    Ok(Json(rows))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpanParams {
    kind: String,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
}

#[derive(Serialize, sqlx::FromRow)]
pub struct SpanRow {
    start_ts: DateTime<Utc>,
    end_ts: DateTime<Utc>,
    kind: String,
    label: String,
    source: String,
}

pub async fn spans(State(app): State<App>, Query(p): Query<SpanParams>) -> Result<Json<Vec<SpanRow>>, Failure> {
    let mut tx = begin(&app).await?;
    let rows = sqlx::query_as(
        "SELECT * FROM api.spans WHERE kind = $1 AND end_ts >= $2 AND start_ts < $3 ORDER BY start_ts LIMIT $4",
    )
    .bind(p.kind)
    .bind(p.from)
    .bind(p.to)
    .bind(MAX_SERIES_ROWS)
    .fetch_all(&mut *tx)
    .await?;
    Ok(Json(rows))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SqlRequest {
    sql: String,
}

/// One SELECT, run as the read-only account and rolled back. Safety comes from that account's permissions, not
/// from inspecting the text; wrapping it in a subquery only limits rows and keeps it to a single statement.
pub async fn query(State(app): State<App>, Json(p): Json<SqlRequest>) -> Result<Response, Failure> {
    let inner = p.sql.trim().trim_end_matches(';');
    let sql = format!("SELECT to_json(q)::text FROM (\n{inner}\n) q LIMIT {}", MAX_ROWS + 1);
    let mut tx = begin(&app).await?;
    let result: Result<Vec<String>, sqlx::Error> =
        sqlx::query_scalar(AssertSqlSafe(sql)).persistent(false).fetch_all(&mut *tx).await;
    tx.rollback().await?;
    let mut rows = match result {
        Ok(rows) => rows,
        // The caller wrote the SQL, so the database's complaint is theirs to see.
        Err(sqlx::Error::Database(e)) => return Err(bad(e.message().to_string())),
        Err(e) => return Err(e.into()),
    };
    let truncated = rows.len() > MAX_ROWS;
    rows.truncate(MAX_ROWS);
    // Raw, so columns keep the order they were asked for in.
    let rows: Vec<Box<RawValue>> = rows.into_iter().map(RawValue::from_string).collect::<Result<_, _>>()?;
    #[derive(Serialize)]
    struct Answer {
        rows: Vec<Box<RawValue>>,
        truncated: bool,
    }
    Ok(Json(Answer { rows, truncated }).into_response())
}

pub async fn openapi() -> Json<serde_json::Value> {
    let param = |name: &str, required: bool, about: &str| json!({ "name": name, "in": "query", "required": required, "description": about, "schema": { "type": "string" } });
    let get = |summary: &str, params: serde_json::Value| json!({ "get": { "summary": summary, "parameters": params, "responses": { "200": { "description": "OK" } } } });
    Json(json!({
        "openapi": "3.1.0",
        "info": {
            "title": "Sandiego",
            "version": env!("CARGO_PKG_VERSION"),
            "description": "Read-only personal data. Days run midnight to midnight, home time. A missing day means no data, \
                never zero. Start with /metrics for what exists."
        },
        "servers": [{ "url": "/api/v1" }],
        "security": [{ "token": [] }],
        "components": { "securitySchemes": { "token": { "type": "http", "scheme": "bearer" } } },
        "paths": {
            "/metrics": get("The catalog: keys, units, statistics, descriptions and date coverage", json!([])),
            "/daily": get("Daily values", json!([
                param("metrics", true, "Comma-separated keys. heart_rate gives the default statistic, heart_rate:p10 one, heart_rate:* all."),
                param("from", false, "First day, YYYY-MM-DD"),
                param("to", false, "Last day, YYYY-MM-DD"),
                param("format", false, "json (default) or csv")
            ])),
            "/samples": get("Readings within a day", json!([
                param("metric", true, "Metric key"),
                param("from", true, "RFC 3339 time"),
                param("to", true, "RFC 3339 time, exclusive"),
                param("resolution", false, "raw (default) or 5m")
            ])),
            "/spans": get("Things with a start and an end", json!([
                param("kind", true, "sleep, sleep_stage, place, activity, screen, workout, listen"),
                param("from", true, "RFC 3339 time"),
                param("to", true, "RFC 3339 time, exclusive")
            ])),
            "/query": { "post": {
                "summary": "Run one read-only SELECT (PostgreSQL)",
                "description": "Views: daily_wide (day, one column per metric), daily, metrics, samples, five_minutes, intraday_5m, \
                    intraday_1m, spans, listens, listening_by_genre, label_groups, connectors. Limits: 5 seconds, 10,000 rows. Column names must be unique.",
                "requestBody": { "required": true, "content": { "application/json": { "schema": {
                    "type": "object", "required": ["sql"], "properties": { "sql": { "type": "string" } } } } } },
                "responses": { "200": { "description": "rows (array of objects) and truncated (boolean)" },
                    "400": { "description": "The database's error message" } }
            } }
        }
    }))
}
