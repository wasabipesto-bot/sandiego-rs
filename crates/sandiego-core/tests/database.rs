//! Runs against a real Postgres named by TEST_DATABASE_URL, whose contents it destroys. Skipped without one.
use chrono::{DateTime, Duration, NaiveDate, Utc};
use chrono_tz::America::New_York;
use sandiego_core::{config::Config, db, rebuild::Rebuilder, rollup::Sample, tokens, write};
use sqlx::{AssertSqlSafe, PgPool};

fn t(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s).unwrap().to_utc()
}
fn day(s: &str) -> NaiveDate {
    s.parse().unwrap()
}

async fn daily(pool: &PgPool, date: &str, metric: &str, stat: &str) -> Option<(f64, Option<String>)> {
    sqlx::query_as("SELECT value, source FROM api.daily WHERE day = $1 AND metric = $2 AND stat = $3")
        .bind(day(date))
        .bind(metric)
        .bind(stat)
        .fetch_optional(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn storage_rebuild_and_permissions() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        eprintln!("skipped: TEST_DATABASE_URL is not set");
        return;
    };
    let pool = db::connect(&url, 5).await.unwrap();
    for sql in ["DROP SCHEMA IF EXISTS api CASCADE", "DROP SCHEMA public CASCADE", "CREATE SCHEMA public"] {
        sqlx::query(sql).execute(&pool).await.unwrap();
    }
    let config: Config = include_str!("../../../config.example.toml").parse().unwrap();
    db::migrate(&pool, &config, Some("it's a secret")).await.unwrap();
    db::migrate(&pool, &config, Some("it's a secret")).await.unwrap();

    let (steps, unit) = write::metric(&pool, "steps").await.unwrap();
    assert_eq!(unit, "steps");
    let oura = write::source_id(&pool, "oura").await.unwrap();
    let phone = write::source_id(&pool, "homeassistant").await.unwrap();
    let hourly = |from: &str, n: i64, value: f64| -> Vec<Sample> {
        (0..n).map(|h| Sample { ts: t(from) + Duration::hours(h), width_s: Some(3600), value }).collect()
    };

    // The phone counts all day; the ring for one hour. The phone should win until the ring has a fair share.
    let mut tx = pool.begin().await.unwrap();
    write::upsert_samples(&mut tx, New_York, steps, phone, &hourly("2026-06-01T08:00:00-04:00", 10, 100.0))
        .await
        .unwrap();
    write::upsert_samples(&mut tx, New_York, steps, oura, &hourly("2026-06-01T08:00:00-04:00", 1, 90.0)).await.unwrap();
    tx.commit().await.unwrap();
    let rebuilder = Rebuilder::load(&pool, New_York).await.unwrap();
    assert_eq!(rebuilder.run_dirty(&pool, 100).await.unwrap(), 1);
    assert_eq!(daily(&pool, "2026-06-01", "steps", "sum").await, Some((1000.0, Some("homeassistant".into()))));
    let five: (i64, f64) =
        sqlx::query_as("SELECT count(steps), sum(steps) FROM api.intraday_5m").fetch_one(&pool).await.unwrap();
    assert_eq!((five.0, five.1.round()), (120, 1000.0));

    let mut tx = pool.begin().await.unwrap();
    write::upsert_samples(&mut tx, New_York, steps, oura, &hourly("2026-06-01T08:00:00-04:00", 10, 90.0))
        .await
        .unwrap();
    tx.commit().await.unwrap();
    rebuilder.run_dirty(&pool, 100).await.unwrap();
    assert_eq!(daily(&pool, "2026-06-01", "steps", "sum").await, Some((900.0, Some("oura".into()))));

    // Writing the same rows again changes nothing and leaves nothing to rebuild.
    let mut tx = pool.begin().await.unwrap();
    let same = hourly("2026-06-01T08:00:00-04:00", 10, 90.0);
    assert_eq!(write::upsert_samples(&mut tx, New_York, steps, oura, &same).await.unwrap(), 0);
    tx.commit().await.unwrap();
    assert_eq!(rebuilder.run_dirty(&pool, 100).await.unwrap(), 0);

    // Replacing removes what is no longer there.
    let mut tx = pool.begin().await.unwrap();
    let rows = hourly("2026-06-01T08:00:00-04:00", 8, 90.0);
    write::replace_samples(&mut tx, New_York, steps, oura, t("2026-06-01T00:00:00-04:00"), &rows).await.unwrap();
    tx.commit().await.unwrap();
    rebuilder.run_dirty(&pool, 100).await.unwrap();
    assert_eq!(daily(&pool, "2026-06-01", "steps", "sum").await.unwrap().0, 720.0);

    // The ring's daily total wins, and the phone's detail is scaled to it.
    let mut tx = pool.begin().await.unwrap();
    write::upsert_samples(&mut tx, New_York, steps, phone, &hourly("2026-06-12T08:00:00-04:00", 10, 100.0))
        .await
        .unwrap();
    let whole = Sample { ts: t("2026-06-12T00:00:00-04:00"), width_s: Some(86_400), value: 600.0 };
    write::upsert_samples(&mut tx, New_York, steps, oura, &[whole]).await.unwrap();
    tx.commit().await.unwrap();
    rebuilder.run_dirty(&pool, 100).await.unwrap();
    assert_eq!(daily(&pool, "2026-06-12", "steps", "sum").await, Some((600.0, Some("oura".into()))));
    let detail: f64 = sqlx::query_scalar("SELECT sum(steps) FROM api.intraday_5m WHERE time >= $1 AND time < $2")
        .bind(t("2026-06-12T00:00:00-04:00"))
        .bind(t("2026-06-13T00:00:00-04:00"))
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!((detail - 600.0).abs() < 1e-6);

    // A source ruled out for a metric is ignored even when it is the only one.
    let takeout = write::source_id(&pool, "google_takeout").await.unwrap();
    let mut tx = pool.begin().await.unwrap();
    let walk = write::NewSpan {
        kind: "activity".into(),
        label: "walking".into(),
        start: t("2026-06-10T10:00:00-04:00"),
        end: t("2026-06-10T11:00:00-04:00"),
        external_id: "walk".into(),
    };
    write::upsert_spans(&mut tx, New_York, takeout, &[walk]).await.unwrap();
    tx.commit().await.unwrap();
    rebuilder.run_dirty(&pool, 100).await.unwrap();
    assert_eq!(daily(&pool, "2026-06-10", "activity_walking", "hours").await.unwrap().0, 1.0);
    assert_eq!(daily(&pool, "2026-06-10", "activity_still", "hours").await, None);

    // A hand correction wins, and blanking works.
    for (value, expected) in [(Some(5.0), Some((5.0, None))), (None, None)] {
        sqlx::query(
            "INSERT INTO daily_override VALUES ('2026-06-01', $1, 'sum', $2, 'test')
             ON CONFLICT (metric_id, stat, day) DO UPDATE SET value = excluded.value",
        )
        .bind(steps)
        .bind(value)
        .execute(&pool)
        .await
        .unwrap();
        let mut tx = pool.begin().await.unwrap();
        write::mark_dirty(&mut tx, &[day("2026-06-01")].into()).await.unwrap();
        tx.commit().await.unwrap();
        rebuilder.run_dirty(&pool, 100).await.unwrap();
        assert_eq!(daily(&pool, "2026-06-01", "steps", "sum").await, expected);
    }

    // Sleep counts whole on the waking day; time elsewhere is a real zero, but only on days with place data.
    let span = |kind: &str, label: &str, a: &str, b: &str| write::NewSpan {
        kind: kind.into(),
        label: label.into(),
        start: t(a),
        end: t(b),
        external_id: a.into(),
    };
    let mut tx = pool.begin().await.unwrap();
    let spans = [
        span("sleep", "main", "2026-06-02T23:00:00-04:00", "2026-06-03T07:00:00-04:00"),
        span("place", "Home", "2026-06-02T20:00:00-04:00", "2026-06-03T06:00:00-04:00"),
    ];
    write::upsert_spans(&mut tx, New_York, phone, &spans).await.unwrap();
    tx.commit().await.unwrap();
    rebuilder.run_dirty(&pool, 100).await.unwrap();
    assert_eq!(daily(&pool, "2026-06-02", "time_in_bed", "hours").await, None);
    assert_eq!(daily(&pool, "2026-06-03", "time_in_bed", "hours").await.unwrap().0, 8.0);
    assert_eq!(daily(&pool, "2026-06-03", "time_in_bed", "start").await.unwrap().0, -1.0);
    assert_eq!(daily(&pool, "2026-06-02", "time_home", "hours").await.unwrap().0, 4.0);
    assert_eq!(daily(&pool, "2026-06-03", "time_work", "hours").await.unwrap().0, 0.0);
    assert_eq!(daily(&pool, "2026-06-04", "time_work", "hours").await, None);

    // A visit under its own name still counts as what it was.
    let mut tx = pool.begin().await.unwrap();
    let flat = span("place", "Old Flat", "2026-06-15T01:00:00-04:00", "2026-06-15T06:00:00-04:00");
    write::upsert_spans_with(&mut tx, New_York, phone, "place", &[(flat, serde_json::json!({ "type": "Home" }))])
        .await
        .unwrap();
    tx.commit().await.unwrap();
    rebuilder.run_dirty(&pool, 100).await.unwrap();
    assert_eq!(daily(&pool, "2026-06-15", "time_home", "hours").await.unwrap().0, 5.0);

    // The reader sees the views and nothing else, and cannot write.
    let mut reader = pool.acquire().await.unwrap();
    sqlx::query(AssertSqlSafe(format!("SET ROLE {}", db::READER))).execute(&mut *reader).await.unwrap();
    for view in ["daily_wide", "intraday_5m", "intraday_1m", "daily", "samples", "spans", "metrics", "connectors"] {
        sqlx::query(AssertSqlSafe(format!("SELECT * FROM api.{view}"))).fetch_all(&mut *reader).await.unwrap();
    }
    for sql in [
        "SELECT * FROM public.sample",
        "SELECT * FROM public.connector_secret",
        "SELECT * FROM public.api_token",
        "INSERT INTO public.dirty_day VALUES ('2026-01-01')",
        "CREATE TABLE public.x (a int)",
        "SELECT pg_read_file('/etc/passwd')",
        "COPY (SELECT 1) TO PROGRAM 'true'",
    ] {
        assert!(sqlx::query(sql).execute(&mut *reader).await.is_err(), "reader could run: {sql}");
    }
    sqlx::query("RESET ROLE").execute(&mut *reader).await.unwrap();

    let token = tokens::create(&pool, "hub", "read").await.unwrap();
    assert_eq!(tokens::check(&pool, &token, "read").await.unwrap().as_deref(), Some("hub"));
    assert_eq!(tokens::check(&pool, &token, "ingest").await.unwrap(), None);
    assert!(tokens::create(&pool, "hub", "read").await.is_err());
    tokens::revoke(&pool, "hub").await.unwrap();
    assert_eq!(tokens::check(&pool, &token, "read").await.unwrap(), None);
}
