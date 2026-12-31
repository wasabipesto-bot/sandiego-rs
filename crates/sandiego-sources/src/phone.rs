//! Notifications through Home Assistant: mood prompts, and one alert when a feed goes quiet.
use crate::homeassistant::Client;
use anyhow::Result;
use chrono::{DateTime, Duration, NaiveTime, TimeZone, Utc};
use chrono_tz::Tz;
use sandiego_core::config::Phone;
use serde_json::json;
use sqlx::PgPool;
use tokio::sync::watch;

/// A prompt missed by more than this (the app was down) is skipped.
const LATE: Duration = Duration::minutes(30);
/// No prompt if a mood was logged this recently.
const RECENT: Duration = Duration::hours(2);

pub const MOODS: [(u8, &str); 3] = [(1, "Bad"), (2, "Okay"), (3, "Good")];

/// The prompt due now, if any, as a key that is unique per day and time.
fn due(now: DateTime<Utc>, tz: Tz, times: &[NaiveTime]) -> Option<String> {
    let today = now.with_timezone(&tz).date_naive();
    times.iter().find_map(|time| {
        let at = tz.from_local_datetime(&today.and_time(*time)).earliest()?.to_utc();
        (at <= now && now - at < LATE).then(|| format!("mood {today} {time}"))
    })
}

/// `helper` is the entity that button taps end up in. Until it exists no prompt is sent, since its buttons would do
/// nothing.
pub async fn run(
    config: Phone,
    helper: Option<String>,
    public_url: Option<String>,
    client: Client,
    tz: Tz,
    pool: PgPool,
    mut stop: watch::Receiver<bool>,
) {
    loop {
        if let Err(e) = prompt(&config, public_url.as_deref(), helper.as_deref(), &client, tz, &pool).await {
            tracing::warn!("mood prompt: {e:#}");
        }
        if let Err(e) = alert(&config, &client, tz, &pool).await {
            tracing::warn!("quiet-source alert: {e:#}");
        }
        tokio::select! {
            () = tokio::time::sleep(std::time::Duration::from_secs(60)) => {}
            _ = stop.changed() => return,
        }
    }
}

async fn prompt(
    config: &Phone,
    public_url: Option<&str>,
    helper: Option<&str>,
    client: &Client,
    tz: Tz,
    pool: &PgPool,
) -> Result<()> {
    let now = Utc::now();
    let Some(key) = due(now, tz, &config.mood_times) else { return Ok(()) };
    let Some(helper) = helper else { return Ok(()) };
    if !client.exists(helper).await? {
        return Ok(());
    }
    let mut tx = pool.begin().await?;
    let first = sqlx::query("INSERT INTO prompt_sent (key) VALUES ($1) ON CONFLICT DO NOTHING")
        .bind(&key)
        .execute(&mut *tx)
        .await?
        .rows_affected()
        == 1;
    if !first {
        return Ok(());
    }
    let recent: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM sample s JOIN metric m ON m.id = s.metric_id WHERE m.key = 'mood' AND s.ts > $1)",
    )
    .bind(now - RECENT)
    .fetch_one(&mut *tx)
    .await?;
    if !recent {
        client.notify(&config.service, &message(public_url)).await?;
        tracing::info!(key, "mood prompt sent");
    }
    // Committed only after sending, so a failed send is tried again until it is too late.
    tx.commit().await?;
    Ok(())
}

fn message(public_url: Option<&str>) -> serde_json::Value {
    let actions: Vec<_> =
        MOODS.iter().map(|(n, title)| json!({ "action": format!("SANDIEGO_MOOD_{n}"), "title": title })).collect();
    let mut data = json!({ "tag": "sandiego_mood", "channel": "Mood", "timeout": 4 * 3600, "actions": actions });
    if let Some(url) = public_url {
        data["clickAction"] = url.into();
    }
    json!({ "title": "How are you feeling?", "message": "One tap logs it.", "data": data })
}

async fn alert(config: &Phone, client: &Client, tz: Tz, pool: &PgPool) -> Result<()> {
    sqlx::query(
        "UPDATE feed SET alerted_at = NULL WHERE alerted_at IS NOT NULL
         AND last_data > now() - quiet_hours * interval '1 hour'",
    )
    .execute(pool)
    .await?;
    let quiet: Vec<(String, String, DateTime<Utc>)> = sqlx::query_as(
        "SELECT key, name, last_data FROM feed
         WHERE alerted_at IS NULL AND last_data < now() - quiet_hours * interval '1 hour'",
    )
    .fetch_all(pool)
    .await?;
    for (key, name, last) in quiet {
        let since = last.with_timezone(&tz).format("%A, %B %-d at %-I:%M %p");
        let text = json!({
            "title": format!("{name} has gone quiet"),
            "message": format!("Sandiego last heard from it on {since}."),
            "data": { "tag": format!("sandiego_quiet_{key}"), "channel": "Data problems" }
        });
        client.notify(&config.service, &text).await?;
        sqlx::query("UPDATE feed SET alerted_at = now() WHERE key = $1").bind(&key).execute(pool).await?;
        tracing::info!(key, "quiet-source alert sent");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompts_are_due_once_and_not_late() {
        let tz = chrono_tz::America::New_York;
        let times = [NaiveTime::from_hms_opt(13, 0, 0).unwrap(), NaiveTime::from_hms_opt(20, 30, 0).unwrap()];
        let at = |s: &str| due(DateTime::parse_from_rfc3339(s).unwrap().to_utc(), tz, &times);
        assert_eq!(at("2026-06-01T12:59:59-04:00"), None);
        assert_eq!(at("2026-06-01T13:00:10-04:00").as_deref(), Some("mood 2026-06-01 13:00:00"));
        assert_eq!(at("2026-06-01T13:29:00-04:00"), at("2026-06-01T13:00:10-04:00"));
        assert_eq!(at("2026-06-01T13:31:00-04:00"), None);
        assert_eq!(at("2026-12-01T20:30:00-05:00").as_deref(), Some("mood 2026-12-01 20:30:00"));
    }
}
