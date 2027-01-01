//! Connectors: each one polls its source on its own schedule and cannot stop the others.
pub mod asos;
pub mod google_fit;
pub mod homeassistant;
pub mod labels;
pub mod mileage;
pub mod oauth;
pub mod oura;
pub mod phone;
pub mod prometheus;
pub mod spotify;
pub mod timeline;
pub mod weather;

use anyhow::Result;
use chrono::{DateTime, Utc};
use sqlx::PgPool;
use std::{future::Future, sync::Arc, time::Duration};
use tokio::sync::{Notify, watch};

pub struct Polled {
    /// Rows added, changed or removed.
    pub changed: usize,
    /// Time of the newest data seen, whether or not it was new.
    pub newest: Option<DateTime<Utc>>,
    /// Problems that did not stop the poll, such as one missing entity.
    pub warnings: Vec<String>,
    pub feeds: Vec<Feed>,
}

/// Something expected to keep delivering; see the `feed` table.
pub struct Feed {
    pub key: String,
    pub name: String,
    pub last_data: Option<DateTime<Utc>>,
    pub quiet_hours: f32,
}

pub trait Connector: Send + 'static {
    fn name(&self) -> &'static str;
    fn interval(&self) -> Duration;
    fn poll(&mut self) -> impl Future<Output = Result<Polled>> + Send;
}

/// Poll forever, recording the outcome. Errors back off up to an hour; `kick` polls at once.
/// Returns when `stop` changes.
pub async fn run<C: Connector>(mut connector: C, pool: PgPool, kick: Arc<Notify>, mut stop: watch::Receiver<bool>) {
    let name = connector.name();
    let mut failures = 0u32;
    loop {
        let result = connector.poll().await;
        let wait = match &result {
            Ok(p) => {
                failures = 0;
                tracing::info!(connector = name, changed = p.changed, warnings = ?p.warnings, "polled");
                connector.interval()
            }
            Err(e) => {
                failures += 1;
                tracing::warn!(connector = name, failures, "poll failed: {e:#}");
                (connector.interval() * 2u32.pow(failures.min(6) - 1)).min(Duration::from_secs(3600))
            }
        };
        if let Err(e) = record(&pool, name, &result).await {
            tracing::error!(connector = name, "could not record state: {e:#}");
        }
        tokio::select! {
            () = tokio::time::sleep(wait) => {}
            () = kick.notified() => failures = 0,
            _ = stop.changed() => return,
        }
    }
}

async fn record(pool: &PgPool, name: &str, result: &Result<Polled>) -> Result<()> {
    let (ok, newest, error) = match result {
        Ok(p) => (true, p.newest, (!p.warnings.is_empty()).then(|| p.warnings.join("; "))),
        Err(e) => (false, None, Some(format!("{e:#}"))),
    };
    sqlx::query(
        "INSERT INTO connector_state (connector, last_attempt, last_success, last_data, last_error)
         VALUES ($1, now(), CASE WHEN $2 THEN now() END, $3, $4)
         ON CONFLICT (connector) DO UPDATE SET last_attempt = excluded.last_attempt,
             last_success = coalesce(excluded.last_success, connector_state.last_success),
             last_data = greatest(excluded.last_data, connector_state.last_data), last_error = excluded.last_error",
    )
    .bind(name)
    .bind(ok)
    .bind(newest)
    .bind(error)
    .execute(pool)
    .await?;
    for f in result.iter().flat_map(|p| &p.feeds) {
        sqlx::query(
            "INSERT INTO feed (key, name, last_data, quiet_hours) VALUES ($1, $2, $3, $4)
             ON CONFLICT (key) DO UPDATE SET name = excluded.name, quiet_hours = excluded.quiet_hours,
                 last_data = greatest(excluded.last_data, feed.last_data)",
        )
        .bind(&f.key)
        .bind(&f.name)
        .bind(f.last_data)
        .bind(f.quiet_hours)
        .execute(pool)
        .await?;
    }
    Ok(())
}

/// Note a finished file import, or undo everything when it was only a dry run.
async fn finish(
    mut tx: sqlx::Transaction<'static, sqlx::Postgres>,
    importer: &str,
    sha256: &str,
    report: &mut String,
    apply: bool,
) -> Result<()> {
    if apply {
        sqlx::query("INSERT INTO import_run (importer, file_sha256, summary) VALUES ($1, $2, $3)")
            .bind(importer)
            .bind(sha256)
            .bind(serde_json::json!({ "report": *report }))
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        report.push_str("Saved. The affected days are being rebuilt.\n");
    } else {
        tx.rollback().await?;
        report.push_str("Dry run: nothing was saved. Add --apply to keep it.\n");
    }
    Ok(())
}

fn sha256(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}
