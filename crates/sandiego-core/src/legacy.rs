//! One-time move from the Python version's tables, restored into a `legacy` schema.
//!
//! Rerunnable: it owns the sources `fitbit`, `google_fit` and `ha_history` and replaces everything in them.
use crate::rebuild::{Rebuilder, mark_all};
use anyhow::{Context, Result, ensure};
use chrono::NaiveDate;
use chrono_tz::Tz;
use sqlx::{AssertSqlSafe, PgConnection, PgPool};
use std::fmt::Write;

/// Old daily column, metric, statistic.
const DAILY: &[(&str, &str, &str)] = &[
    ("steps_count_sum", "steps", "sum"),
    ("heart_rate_mean", "heart_rate", "mean"),
    ("heart_rate_pct_10", "heart_rate", "p10"),
    ("heart_rate_pct_20", "heart_rate", "p20"),
    ("heart_rate_pct_50", "heart_rate", "p50"),
    ("heart_rate_pct_80", "heart_rate", "p80"),
    ("heart_rate_pct_90", "heart_rate", "p90"),
    ("heart_rate_rmssd", "hrv", "mean"),
    ("sleep_hours_inbed", "time_in_bed", "hours"),
    ("sleep_hours_asleep", "sleep", "hours"),
    ("sleep_hours_deep", "sleep_deep", "hours"),
    ("sleep_hours_light", "sleep_light", "hours"),
    ("sleep_hours_rem", "sleep_rem", "hours"),
    ("sleep_hours_wake", "sleep_awake", "hours"),
    ("zone_hours_home", "time_home", "hours"),
    ("zone_hours_work", "time_work", "hours"),
    ("activity_hours_still", "activity_still", "hours"),
    ("activity_hours_walking", "activity_walking", "hours"),
    ("activity_hours_running", "activity_running", "hours"),
    ("activity_hours_vehicle", "activity_vehicle", "hours"),
    ("device_hours_phone", "phone_time", "hours"),
    ("device_hours_desktop", "desktop_time", "hours"),
    ("device_hours_tv", "tv_time", "hours"),
    ("climate_indoor_temperature_mean", "indoor_temperature", "mean"),
    ("climate_indoor_temperature_high", "indoor_temperature", "max"),
    ("climate_indoor_temperature_low", "indoor_temperature", "min"),
    ("climate_indoor_humidity_mean", "indoor_humidity", "mean"),
    ("climate_outdoor_temperature_mean", "outdoor_temperature", "mean"),
    ("climate_outdoor_temperature_high", "outdoor_temperature", "max"),
    ("climate_outdoor_temperature_low", "outdoor_temperature", "min"),
    ("climate_outdoor_humidity_mean", "outdoor_humidity", "mean"),
];

/// Nightly values that only exist as one number per night.
const NIGHTLY: &[(&str, &str)] = &[
    ("heart_rate_rmssd", "hrv"),
    ("sleep_hours_asleep", "sleep"),
    ("sleep_hours_deep", "sleep_deep"),
    ("sleep_hours_light", "sleep_light"),
    ("sleep_hours_rem", "sleep_rem"),
    ("sleep_hours_wake", "sleep_awake"),
];

const QUARTER_HOURS: &[(&str, &str)] = &[
    ("device_hours_phone", "phone_time"),
    ("device_hours_desktop", "desktop_time"),
    ("device_hours_tv", "tv_time"),
    ("climate_indoor_temperature_mean", "indoor_temperature"),
    ("climate_indoor_humidity_mean", "indoor_humidity"),
    ("climate_outdoor_temperature_mean", "outdoor_temperature"),
    ("climate_outdoor_humidity_mean", "outdoor_humidity"),
];

/// The source a night or day-level body value came from, by date.
const BODY_SOURCE: &str = "CASE WHEN day < '2023-07-04' THEN 'google_fit' WHEN day <= '2026-03-24' THEN 'fitbit' \
                           ELSE 'ha_history' END";

async fn run(tx: &mut PgConnection, report: &mut String, what: &str, sql: String) -> Result<()> {
    let done = sqlx::query(AssertSqlSafe(sql)).execute(tx).await.with_context(|| what.to_string())?;
    writeln!(report, "{:>9}  {what}", done.rows_affected())?;
    Ok(())
}

fn metric(key: &str) -> String {
    format!("(SELECT id FROM metric WHERE key = '{key}')")
}
fn source(key: &str) -> String {
    format!("(SELECT id FROM source WHERE key = '{key}')")
}

async fn copy(tx: &mut PgConnection, report: &mut String) -> Result<()> {
    let old = "SELECT id FROM source WHERE key IN ('fitbit', 'google_fit', 'ha_history')";
    run(tx, report, "samples removed from an earlier run", format!("DELETE FROM sample WHERE source_id IN ({old})"))
        .await?;
    run(tx, report, "spans removed from an earlier run", format!("DELETE FROM span WHERE source_id IN ({old})"))
        .await?;

    // One-minute steps and heart rate. In July 2023 every minute was stored twice, the copy a few seconds off.
    for (column, key) in [("steps_count_sum", "steps"), ("heart_rate_mean", "heart_rate")] {
        run(
            tx,
            report,
            &format!("{key}, one minute"),
            format!(
                "INSERT INTO sample (metric_id, source_id, ts, width_s, value)
             SELECT {}, {}, start_time, 60, {column} FROM legacy.intraday_1m
             WHERE {column} IS NOT NULL AND start_time = date_trunc('minute', start_time)",
                metric(key),
                source("fitbit")
            ),
        )
        .await?;
        // Quarter hours with no one-minute detail: Fitbit gaps, then the phone after the watch died.
        run(
            tx,
            report,
            &format!("{key}, 15 minutes where no finer data exists"),
            format!(
                "INSERT INTO sample (metric_id, source_id, ts, width_s, value)
             SELECT {}, CASE WHEN start_time < '2026-03-24' THEN {} ELSE {} END, start_time, 900, {column}
             FROM legacy.intraday_15m q
             WHERE {column} IS NOT NULL AND end_time - start_time = interval '15 minutes' AND NOT EXISTS (
                 SELECT FROM legacy.intraday_1m m WHERE m.start_time >= q.start_time AND m.start_time < q.end_time
                 AND m.{column} IS NOT NULL)",
                metric(key),
                source("fitbit"),
                source("ha_history")
            ),
        )
        .await?;
    }
    // Google Fit rows carry the END of their interval, and the day's last one (00:00) was filed under its own
    // date instead of the next. Both are put right here.
    run(
        tx,
        report,
        "steps, Google Fit, 15 minutes",
        format!(
            "INSERT INTO sample (metric_id, source_id, ts, width_s, value)
         SELECT {}, {}, ts - interval '15 minutes', 900, max(steps_count) FROM (
             SELECT CASE WHEN t::time = '00:00' THEN t + interval '1 day' ELSE t END AS ts, steps_count
             FROM (SELECT to_timestamp(timestamp) AS t, steps_count FROM legacy.steps) a
         ) b GROUP BY ts",
            metric("steps"),
            source("google_fit")
        ),
    )
    .await?;

    for (column, key) in QUARTER_HOURS {
        run(
            tx,
            report,
            &format!("{key}, 15 minutes"),
            format!(
                "INSERT INTO sample (metric_id, source_id, ts, width_s, value)
             SELECT {}, {}, start_time, 900, {column} FROM legacy.intraday_15m
             WHERE {column} IS NOT NULL AND end_time - start_time = interval '15 minutes'",
                metric(key),
                source("ha_history")
            ),
        )
        .await?;
    }

    for (column, kind, label) in [
        (
            "zone_select",
            "place",
            "CASE zone_select WHEN 'home' THEN 'Home' WHEN 'not_home' THEN 'Away' ELSE zone_select END",
        ),
        (
            "activity_select",
            "activity",
            "CASE activity_select WHEN 'in_vehicle' THEN 'vehicle' WHEN 'on_foot' THEN 'walking' \
            WHEN 'on_bicycle' THEN 'cycling' ELSE activity_select END",
        ),
    ] {
        run(tx, report, &format!("{kind} spans joined from 15-minute rows"), format!(
            "INSERT INTO span (source_id, kind, label, start_ts, end_ts, external_id)
             SELECT {}, '{kind}', label, min(start_time), max(end_time), extract(epoch FROM min(start_time))::bigint::text
             FROM (SELECT label, start_time, end_time,
                       start_time - interval '15 minutes' * row_number() OVER (PARTITION BY label ORDER BY start_time) AS run
                   FROM (SELECT start_time, end_time, {label} AS label FROM legacy.intraday_15m
                         WHERE {column} IS NOT NULL AND {column} NOT IN ('unknown', 'unavailable', 'tilting')) a) b
             GROUP BY label, run", source("ha_history"))).await?;
    }

    // Nights. If two end on one date the longer is the night and the other a nap.
    run(
        tx,
        report,
        "nights",
        format!(
            "INSERT INTO span (source_id, kind, label, start_ts, end_ts, external_id)
         SELECT (SELECT id FROM source WHERE key = {BODY_SOURCE}), 'sleep',
                CASE WHEN row_number() OVER (PARTITION BY day ORDER BY b - a DESC) = 1 THEN 'main' ELSE 'nap' END,
                a, b, extract(epoch FROM a)::bigint::text
         FROM (SELECT DISTINCT ON (a) a, b, b::date AS day FROM (
                   SELECT sleep_time_start AS a, sleep_time_end AS b FROM legacy.daily_summary
                   UNION ALL
                   SELECT sleep_time_start, sleep_time_end FROM legacy.sleep s WHERE NOT EXISTS (
                       SELECT FROM legacy.daily_summary d
                       WHERE d.sleep_time_start < s.sleep_time_end AND d.sleep_time_end > s.sleep_time_start)
               ) u WHERE a IS NOT NULL AND b > a ORDER BY a, b DESC) n"
        ),
    )
    .await?;
    run(
        tx,
        report,
        "nights known only by length",
        format!(
            "INSERT INTO sample (metric_id, source_id, ts, width_s, value)
         SELECT {}, (SELECT id FROM source WHERE key = {BODY_SOURCE}), day::timestamptz, 86400, v
         FROM (SELECT start_time::date AS day, sleep_hours_inbed AS v FROM legacy.daily_summary
               WHERE sleep_hours_inbed IS NOT NULL AND sleep_time_start IS NULL) q",
            metric("time_in_bed")
        ),
    )
    .await?;
    for (column, key) in NIGHTLY {
        run(tx, report, &format!("{key}, nightly values"), format!(
            "INSERT INTO sample (metric_id, source_id, ts, width_s, value)
             SELECT {}, (SELECT id FROM source WHERE key = {BODY_SOURCE}), day::timestamptz, 86400, v
             FROM (SELECT start_time::date AS day, {column} AS v FROM legacy.daily_summary WHERE {column} IS NOT NULL) q",
            metric(key))).await?;
    }
    Ok(())
}

/// Days the old daily table had and the finer tables do not: keep the old daily number. Places and activities also
/// keep it when the finer rows miss a quarter of the day or more, since hours lost to an outage would look like
/// hours not spent there.
async fn fill_gaps(tx: &mut PgConnection, report: &mut String) -> Result<()> {
    for (column, key, stat) in DAILY {
        let first: String = sqlx::query_scalar("SELECT daily_stats[1] FROM metric WHERE key = $1")
            .bind(key)
            .fetch_one(&mut *tx)
            .await?;
        if first != *stat {
            continue;
        }
        run(tx, report, &format!("{key}, old daily value where finer data is missing"), format!(
            "WITH added AS (INSERT INTO sample (metric_id, source_id, ts, width_s, value)
                 SELECT {id}, {src}, day::timestamptz, 86400, v
                 FROM (SELECT start_time::date AS day, {column} AS v FROM legacy.daily_summary WHERE {column} IS NOT NULL) q
                 WHERE NOT EXISTS (SELECT FROM daily d WHERE d.metric_id = {id} AND d.day = q.day AND d.stat = '{stat}'
                     AND NOT ({patchy} AND d.hours_covered < 18 AND q.v > d.value))
                 ON CONFLICT DO NOTHING RETURNING ts)
             INSERT INTO dirty_day SELECT DISTINCT ts::date FROM added ON CONFLICT (day) DO UPDATE SET day = excluded.day",
            patchy = key.starts_with("time_home") || key.starts_with("time_work") || key.starts_with("activity_"),
            id = metric(key), src = source("ha_history"))).await?;
    }
    Ok(())
}

async fn local_time(tx: &mut PgConnection, tz: Tz) -> Result<()> {
    sqlx::query("SELECT set_config('TimeZone', $1, true)").bind(tz.name()).execute(tx).await?;
    Ok(())
}

async fn compare(tx: &mut PgConnection, report: &mut String) -> Result<()> {
    writeln!(report, "\nOld and new daily values (old days began at 3 or 4 AM, new ones at midnight)\n")?;
    writeln!(
        report,
        "{:<28}{:>7}{:>7}{:>9}{:>11}{:>11}  largest differences (day: old, new)",
        "metric", "old", "both", "only old", "median", "90th pct"
    )?;
    for (column, key, stat) in DAILY {
        let from = format!(
            "(SELECT o.day, o.v AS old, d.value AS new FROM (SELECT start_time::date AS day, {column}::float8 AS v
              FROM legacy.daily_summary WHERE {column} IS NOT NULL) o LEFT JOIN daily d ON d.day = o.day AND d.stat = '{stat}'
              AND d.metric_id = {}) x", metric(key));
        let (old, both, median, p90): (i64, i64, Option<f64>, Option<f64>) = sqlx::query_as(AssertSqlSafe(format!(
            "SELECT count(*), count(new), percentile_cont(0.5) WITHIN GROUP (ORDER BY abs(old - new)),
             percentile_cont(0.9) WITHIN GROUP (ORDER BY abs(old - new)) FROM {from}"
        )))
        .fetch_one(&mut *tx)
        .await?;
        let worst: Vec<(NaiveDate, f64, f64)> = sqlx::query_as(AssertSqlSafe(format!(
            "SELECT day, old, new FROM {from} WHERE new IS NOT NULL ORDER BY abs(old - new) DESC LIMIT 3"
        )))
        .fetch_all(&mut *tx)
        .await?;
        let worst: Vec<String> = worst.iter().map(|(d, a, b)| format!("{d}: {a:.1}, {b:.1}")).collect();
        writeln!(
            report,
            "{:<28}{old:>7}{both:>7}{:>9}{:>11.3}{:>11.3}  {}",
            format!("{key} {stat}"),
            old - both,
            median.unwrap_or(f64::NAN),
            p90.unwrap_or(f64::NAN),
            worst.join("; ")
        )?;
    }
    writeln!(report, "\nLifetime step totals")?;
    let totals: Vec<(String, i64, f64, f64)> = sqlx::query_as(
        "SELECT 'fitbit, one minute', (SELECT count(steps_count_sum) FROM legacy.intraday_1m WHERE start_time = date_trunc('minute', start_time)),
                (SELECT sum(steps_count_sum)::float8 FROM legacy.intraday_1m WHERE start_time = date_trunc('minute', start_time)),
                (SELECT sum(value) FROM sample x JOIN metric m ON m.id = metric_id JOIN source s ON s.id = source_id
                 WHERE m.key = 'steps' AND s.key = 'fitbit' AND width_s = 60)
         UNION ALL
         SELECT 'google_fit, 15 minutes', count(*), sum(n)::float8,
                (SELECT sum(value) FROM sample x JOIN metric m ON m.id = metric_id JOIN source s ON s.id = source_id
                 WHERE m.key = 'steps' AND s.key = 'google_fit')
         FROM (SELECT max(steps_count) AS n FROM legacy.steps GROUP BY timestamp) q",
    )
    .fetch_all(&mut *tx)
    .await?;
    for (name, rows, old, new) in totals {
        writeln!(
            report,
            "  {name}: {rows} rows, old {old:.0}, new {new:.0}{}",
            if old == new { "" } else { "  <-- differs" }
        )?;
    }
    for (title, sql) in [
        ("Nights whose old length disagrees with their times (the times are used)",
         "SELECT start_time::date, sleep_hours_inbed::float8, (extract(epoch FROM sleep_time_end - sleep_time_start) / 3600)::float8
          FROM legacy.daily_summary WHERE sleep_time_start IS NOT NULL
          AND abs(extract(epoch FROM sleep_time_end - sleep_time_start) / 3600 - sleep_hours_inbed) > 0.25 ORDER BY 1"),
        ("Nights that end on another date than the row they were stored in (old hours, new hours that day)",
         "SELECT start_time::date, sleep_hours_inbed::float8, coalesce((SELECT value FROM daily d JOIN metric m ON m.id = metric_id
              WHERE m.key = 'time_in_bed' AND stat = 'hours' AND day = start_time::date), 0)
          FROM legacy.daily_summary WHERE sleep_time_end::date <> start_time::date ORDER BY 1"),
        ("Nights under 2 or over 16 hours (start and end, hours from midnight)",
         "SELECT h.day, coalesce(a.value, 0), coalesce(b.value, 0) FROM daily h JOIN metric m ON m.id = h.metric_id
          LEFT JOIN daily a ON a.metric_id = m.id AND a.day = h.day AND a.stat = 'start'
          LEFT JOIN daily b ON b.metric_id = m.id AND b.day = h.day AND b.stat = 'end'
          WHERE m.key = 'time_in_bed' AND h.stat = 'hours' AND NOT h.value BETWEEN 2 AND 16 ORDER BY 1"),
    ] {
        let rows: Vec<(NaiveDate, f64, f64)> = sqlx::query_as(sql).fetch_all(&mut *tx).await?;
        writeln!(report, "\n{title}: {}", rows.len())?;
        for (day, a, b) in rows {
            writeln!(report, "  {day}  {a:6.2}  {b:6.2}")?;
        }
    }
    Ok(())
}

pub async fn migrate(pool: &PgPool, tz: Tz) -> Result<String> {
    let present: bool =
        sqlx::query_scalar("SELECT to_regclass('legacy.daily_summary') IS NOT NULL").fetch_one(pool).await?;
    ensure!(present, "no legacy.daily_summary table; load the old dump first (just load-legacy <file>)");
    let mut report = String::new();
    let mut tx = pool.begin().await?;
    local_time(&mut tx, tz).await?;
    copy(&mut tx, &mut report).await?;
    tx.commit().await?;
    sqlx::query("ANALYZE sample, span").execute(pool).await?;

    mark_all(pool, tz).await?;
    let rebuilder = Rebuilder::load(pool, tz).await?;
    let days = rebuilder.run_dirty(pool, usize::MAX).await?;
    writeln!(report, "{days:>9}  days rebuilt")?;

    let mut tx = pool.begin().await?;
    local_time(&mut tx, tz).await?;
    fill_gaps(&mut tx, &mut report).await?;
    tx.commit().await?;
    rebuilder.run_dirty(pool, usize::MAX).await?;

    let mut tx = pool.begin().await?;
    local_time(&mut tx, tz).await?;
    compare(&mut tx, &mut report).await?;
    tx.commit().await?;
    Ok(report)
}
