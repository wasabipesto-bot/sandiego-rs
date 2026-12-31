//! Connecting, migrating, and the generated read-only views.
use crate::config::Config;
use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use sqlx::{
    AssertSqlSafe, ConnectOptions, PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use std::{str::FromStr, time::Duration};

pub const READER: &str = "sandiego_reader";
static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("../../migrations");

pub async fn connect(url: &str, connections: u32) -> Result<PgPool> {
    // The one-time migration is slow by nature; warning about it with full SQL only buries its report.
    let options = PgConnectOptions::from_str(url)?.log_slow_statements(log::LevelFilter::Off, Duration::ZERO);
    PgPoolOptions::new()
        .max_connections(connections)
        .acquire_timeout(Duration::from_secs(30))
        .connect_with(options)
        .await
        .context("connecting to the database")
}

/// Schema, catalog, reader account and views. Safe to run at every start.
pub async fn migrate(pool: &PgPool, config: &Config, reader_password: Option<&str>) -> Result<()> {
    MIGRATOR.run(pool).await.context("applying migrations")?;
    crate::catalog::sync(pool, config).await?;
    ensure_reader(pool, reader_password).await?;
    refresh_views(pool, config.timezone).await
}

/// The account Grafana and the query endpoint use. The database, not the app, enforces what it can do.
async fn ensure_reader(pool: &PgPool, password: Option<&str>) -> Result<()> {
    let exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT FROM pg_roles WHERE rolname = $1)")
        .bind(READER)
        .fetch_one(pool)
        .await?;
    if !exists {
        sqlx::query(AssertSqlSafe(format!("CREATE ROLE {READER} NOLOGIN CONNECTION LIMIT 20"))).execute(pool).await?;
    }
    for setting in ["default_transaction_read_only = on", "statement_timeout = '30s'", "search_path = api"] {
        sqlx::query(AssertSqlSafe(format!("ALTER ROLE {READER} SET {setting}"))).execute(pool).await?;
    }
    if let Some(password) = password {
        // Role passwords cannot be bound as parameters; quote_literal does the escaping in the database.
        let sql: String = sqlx::query_scalar("SELECT format('ALTER ROLE sandiego_reader LOGIN PASSWORD %L', $1::text)")
            .bind(password)
            .fetch_one(pool)
            .await?;
        sqlx::query(AssertSqlSafe(sql)).execute(pool).await?;
    }
    Ok(())
}

fn ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Rebuild the wide views when the catalog has changed: one column per metric (and extra statistic).
pub async fn refresh_views(pool: &PgPool, tz: chrono_tz::Tz) -> Result<()> {
    let metrics: Vec<(i32, String, Vec<String>, bool)> =
        sqlx::query_as("SELECT id, key, daily_stats, intraday FROM metric ORDER BY category, key")
            .fetch_all(pool)
            .await?;
    let mut daily = String::new();
    let mut five = String::new();
    let mut one = String::new();
    for (id, key, stats, intraday) in &metrics {
        for (n, stat) in stats.iter().enumerate() {
            let column = if n == 0 { key.clone() } else { format!("{key}_{stat}") };
            daily += &format!(
                ",\n max(value) FILTER (WHERE metric_id = {id} AND stat = '{}') AS {}",
                stat.replace('\'', "''"),
                ident(&column)
            );
        }
        if *intraday {
            let column = format!(",\n max(value) FILTER (WHERE metric_id = {id}) AS {}", ident(key));
            five += &column;
            one += &column;
        }
    }
    let views = [
        (
            "daily_wide", // Local midnight as a real point in time; a bare timestamp would be drawn as the evening before.
            format!("SELECT day, day::timestamp AT TIME ZONE '{}' AS time{daily}\nFROM daily GROUP BY day", tz.name()),
        ),
        ("intraday_5m", format!("SELECT ts AS time{five}\nFROM intraday_5m GROUP BY ts")),
        ("intraday_1m", format!("SELECT ts AS time{one}\nFROM sample WHERE width_s = 60 GROUP BY ts")),
        // Only plays from the source that counts for the day, so an export and recent plays are never both included.
        // span.attrs is otherwise private (it holds coordinates for places), so harmless fields are picked by name.
        (
            "listens",
            format!(
                "SELECT x.start_ts, x.end_ts, d.day, x.label AS artist, x.attrs->>'track' AS track, x.attrs->>'album' AS album,
 (extract(epoch FROM x.end_ts - x.start_ts) / 3600.0)::float8 AS hours, s.key AS source
FROM span x JOIN source s ON s.id = x.source_id
JOIN daily d ON d.metric_id = (SELECT id FROM metric WHERE key = 'listening_time') AND d.stat = 'hours'
 AND d.day = (x.start_ts AT TIME ZONE '{}')::date AND d.source_id = x.source_id
WHERE x.kind = 'listen'",
                tz.name()
            ),
        ),
        // Each play's time is shared among its artist's genres.
        (
            "listening_by_genre",
            "SELECT l.day, g.group_name AS genre, sum(l.hours * g.weight) AS hours
FROM api.listens l JOIN label_group g ON g.kind = 'listen' AND g.label = l.artist GROUP BY 1, 2"
                .into(),
        ),
    ];
    let mut tx = pool.begin().await?;
    for (name, body) in views {
        let hash = Sha256::digest(&body).iter().map(|b| format!("{b:02x}")).collect::<String>();
        let current: Option<String> = sqlx::query_scalar("SELECT obj_description(to_regclass($1), 'pg_class')")
            .bind(format!("api.{name}"))
            .fetch_one(&mut *tx)
            .await?;
        if current.as_deref() == Some(hash.as_str()) {
            continue;
        }
        for sql in [
            format!("DROP VIEW IF EXISTS api.{name} CASCADE"),
            format!("CREATE VIEW api.{name} AS {body}"),
            format!("COMMENT ON VIEW api.{name} IS '{hash}'"),
        ] {
            sqlx::query(AssertSqlSafe(sql)).execute(&mut *tx).await.with_context(|| format!("view {name}"))?;
        }
    }
    for sql in [
        format!("GRANT USAGE ON SCHEMA api TO {READER}"),
        format!("GRANT SELECT ON ALL TABLES IN SCHEMA api TO {READER}"),
    ] {
        sqlx::query(AssertSqlSafe(sql)).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(())
}
