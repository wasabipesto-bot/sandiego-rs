//! Writing samples and spans. Every change marks its days for rebuilding in the same transaction.
use crate::{days::touched, rollup::Sample};
use anyhow::{Context, Result};
use chrono::{DateTime, Duration, NaiveDate, Utc};
use chrono_tz::Tz;
use sqlx::{PgConnection, PgPool, Row};
use std::collections::BTreeSet;

#[derive(Debug, Clone, PartialEq)]
pub struct NewSpan {
    pub kind: String,
    pub label: String,
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub external_id: String,
}

pub async fn source_id(pool: &PgPool, key: &str) -> Result<i16> {
    sqlx::query_scalar("SELECT id FROM source WHERE key = $1")
        .bind(key)
        .fetch_optional(pool)
        .await?
        .with_context(|| format!("unknown source {key:?}"))
}

/// Metric id and unit.
pub async fn metric(pool: &PgPool, key: &str) -> Result<(i32, String)> {
    sqlx::query_as("SELECT id, unit FROM metric WHERE key = $1")
        .bind(key)
        .fetch_optional(pool)
        .await?
        .with_context(|| format!("unknown metric {key:?}"))
}

/// DO UPDATE rather than DO NOTHING on purpose: it takes the row lock, so a rebuild that is about to clear
/// this day waits for the new data to be committed instead of missing it.
pub async fn mark_dirty(tx: &mut PgConnection, days: &BTreeSet<NaiveDate>) -> Result<()> {
    let days: Vec<NaiveDate> = days.iter().copied().collect();
    sqlx::query("INSERT INTO dirty_day SELECT unnest($1::date[]) ON CONFLICT (day) DO UPDATE SET day = excluded.day")
        .bind(&days)
        .execute(tx)
        .await?;
    Ok(())
}

fn sample_days(tz: Tz, ts: DateTime<Utc>, width: Option<i32>) -> Vec<NaiveDate> {
    touched(tz, ts, ts + Duration::seconds(width.unwrap_or(0).into()))
}

/// Insert or update; unchanged rows cost nothing. Returns how many rows changed.
pub async fn upsert_samples(tx: &mut PgConnection, tz: Tz, metric: i32, source: i16, rows: &[Sample]) -> Result<usize> {
    let changed: Vec<(DateTime<Utc>, Option<i32>)> = sqlx::query_as(
        "INSERT INTO sample (metric_id, source_id, ts, width_s, value)
         SELECT $1, $2, * FROM unnest($3::timestamptz[], $4::int[], $5::float8[])
         ON CONFLICT (metric_id, source_id, ts) DO UPDATE SET width_s = excluded.width_s, value = excluded.value
         WHERE (sample.width_s, sample.value) IS DISTINCT FROM (excluded.width_s, excluded.value)
         RETURNING ts, width_s",
    )
    .bind(metric)
    .bind(source)
    .bind(rows.iter().map(|r| r.ts).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| r.width_s).collect::<Vec<_>>())
    .bind(rows.iter().map(|r| r.value).collect::<Vec<_>>())
    .fetch_all(&mut *tx)
    .await?;
    mark_dirty(tx, &changed.iter().flat_map(|(ts, w)| sample_days(tz, *ts, *w)).collect()).await?;
    Ok(changed.len())
}

/// Make the samples from `from` onwards exactly `rows`, leaving identical rows alone.
pub async fn replace_samples(
    tx: &mut PgConnection,
    tz: Tz,
    metric: i32,
    source: i16,
    from: DateTime<Utc>,
    rows: &[Sample],
) -> Result<usize> {
    replace_samples_between(tx, tz, metric, source, (from, DateTime::<Utc>::MAX_UTC), rows).await
}

/// The same for samples that start within a range, such as the period one export file covers.
pub async fn replace_samples_between(
    tx: &mut PgConnection,
    tz: Tz,
    metric: i32,
    source: i16,
    (from, until): (DateTime<Utc>, DateTime<Utc>),
    rows: &[Sample],
) -> Result<usize> {
    let until = until.min(far_future());
    let gone: Vec<(DateTime<Utc>, Option<i32>)> = sqlx::query_as(
        "DELETE FROM sample WHERE metric_id = $1 AND source_id = $2 AND ts >= $3 AND ts < $5 AND ts <> ALL($4) RETURNING ts, width_s",
    )
    .bind(metric)
    .bind(source)
    .bind(from)
    .bind(rows.iter().map(|r| r.ts).collect::<Vec<_>>())
    .bind(until)
    .fetch_all(&mut *tx)
    .await?;
    mark_dirty(tx, &gone.iter().flat_map(|(ts, w)| sample_days(tz, *ts, *w)).collect()).await?;
    Ok(gone.len() + upsert_samples(tx, tz, metric, source, rows).await?)
}

pub async fn upsert_spans(tx: &mut PgConnection, tz: Tz, source: i16, rows: &[NewSpan]) -> Result<usize> {
    let mut days = BTreeSet::new();
    let mut changed = 0;
    for r in rows {
        // The old end matters too: a span that shrinks must also rebuild the day it no longer reaches.
        let old: Option<(DateTime<Utc>, DateTime<Utc>)> = sqlx::query_as(
            "SELECT start_ts, end_ts FROM span WHERE source_id = $1 AND kind = $2 AND external_id = $3 FOR UPDATE",
        )
        .bind(source)
        .bind(&r.kind)
        .bind(&r.external_id)
        .fetch_optional(&mut *tx)
        .await?;
        let done = sqlx::query(
            "INSERT INTO span (source_id, kind, label, start_ts, end_ts, external_id) VALUES ($1, $2, $3, $4, $5, $6)
             ON CONFLICT (source_id, kind, external_id)
             DO UPDATE SET label = excluded.label, start_ts = excluded.start_ts, end_ts = excluded.end_ts
             WHERE (span.label, span.start_ts, span.end_ts)
                 IS DISTINCT FROM (excluded.label, excluded.start_ts, excluded.end_ts)",
        )
        .bind(source)
        .bind(&r.kind)
        .bind(&r.label)
        .bind(r.start)
        .bind(r.end)
        .bind(&r.external_id)
        .execute(&mut *tx)
        .await?;
        if done.rows_affected() > 0 {
            changed += 1;
            days.extend(touched(tz, r.start, r.end));
            if let Some((a, b)) = old {
                days.extend(touched(tz, a, b));
            }
        }
    }
    mark_dirty(tx, &days).await?;
    Ok(changed)
}

/// Postgres cannot store chrono's largest time.
fn far_future() -> DateTime<Utc> {
    DateTime::from_timestamp(32_503_680_000, 0).expect("the year 3000 is a valid time")
}

/// Make the spans of one kind that start at or after `from` exactly `rows`.
pub async fn replace_spans(
    tx: &mut PgConnection,
    tz: Tz,
    source: i16,
    kind: &str,
    from: DateTime<Utc>,
    rows: &[NewSpan],
) -> Result<usize> {
    replace_spans_between(tx, tz, source, kind, (from, far_future()), rows).await
}

/// The same for spans that start within a range.
pub async fn replace_spans_between(
    tx: &mut PgConnection,
    tz: Tz,
    source: i16,
    kind: &str,
    (from, until): (DateTime<Utc>, DateTime<Utc>),
    rows: &[NewSpan],
) -> Result<usize> {
    let gone = sqlx::query(
        "DELETE FROM span WHERE source_id = $1 AND kind = $2 AND start_ts >= $3 AND start_ts < $5 AND external_id <> ALL($4)
         RETURNING start_ts, end_ts",
    )
    .bind(source)
    .bind(kind)
    .bind(from)
    .bind(rows.iter().map(|r| r.external_id.clone()).collect::<Vec<_>>())
    .bind(until)
    .fetch_all(&mut *tx)
    .await?;
    let days = gone.iter().flat_map(|r| touched(tz, r.get(0), r.get(1))).collect();
    mark_dirty(tx, &days).await?;
    Ok(gone.len() + upsert_spans(tx, tz, source, rows).await?)
}

/// Insert or update many spans of one kind at once, with extra fields. For sources with far too many to go one by one.
pub async fn upsert_spans_with(
    tx: &mut PgConnection,
    tz: Tz,
    source: i16,
    kind: &str,
    rows: &[(NewSpan, serde_json::Value)],
) -> Result<usize> {
    let mut changed = 0;
    for part in rows.chunks(5_000) {
        let touched_spans: Vec<(DateTime<Utc>, DateTime<Utc>)> = sqlx::query_as(
            "INSERT INTO span (source_id, kind, label, start_ts, end_ts, external_id, attrs)
             SELECT DISTINCT ON (id) $1, $2, label, a, b, id, attrs
             FROM unnest($3::text[], $4::timestamptz[], $5::timestamptz[], $6::text[], $7::jsonb[]) AS x(label, a, b, id, attrs)
             ON CONFLICT (source_id, kind, external_id)
             DO UPDATE SET label = excluded.label, start_ts = excluded.start_ts, end_ts = excluded.end_ts, attrs = excluded.attrs
             WHERE (span.label, span.start_ts, span.end_ts, span.attrs)
                 IS DISTINCT FROM (excluded.label, excluded.start_ts, excluded.end_ts, excluded.attrs)
             RETURNING start_ts, end_ts",
        )
        .bind(source)
        .bind(kind)
        .bind(part.iter().map(|r| r.0.label.clone()).collect::<Vec<_>>())
        .bind(part.iter().map(|r| r.0.start).collect::<Vec<_>>())
        .bind(part.iter().map(|r| r.0.end).collect::<Vec<_>>())
        .bind(part.iter().map(|r| r.0.external_id.clone()).collect::<Vec<_>>())
        .bind(part.iter().map(|r| r.1.clone()).collect::<Vec<_>>())
        .fetch_all(&mut *tx)
        .await?;
        changed += touched_spans.len();
        mark_dirty(tx, &touched_spans.iter().flat_map(|(a, b)| touched(tz, *a, *b)).collect()).await?;
    }
    Ok(changed)
}
