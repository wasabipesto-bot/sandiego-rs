//! Home Assistant's recorder history. It keeps about ten days, which is how long an outage can last without loss.
use crate::{Connector, Feed, Polled};
use anyhow::{Context, Result, bail};
use chrono::{DateTime, Duration, NaiveDate, SecondsFormat, TimeZone, Utc};
use chrono_tz::Tz;
use sandiego_core::{
    config::{Entity, HomeAssistant, Mode},
    days::{date_of, start_of},
    rollup::Sample,
    write::{self, NewSpan},
};
use serde::Deserialize;
use sqlx::PgPool;
use std::collections::{BTreeMap, HashMap};

const SOURCE: &str = "homeassistant";
const FIRST_LOOKBACK: Duration = Duration::days(10);
/// Sleep segments closer than this are one sleep.
const SLEEP_MERGE: Duration = Duration::minutes(60);
const NIGHT_MIN: Duration = Duration::hours(3);

/// Talks to one Home Assistant server.
#[derive(Clone)]
pub struct Client {
    url: String,
    token: String,
    http: reqwest::Client,
}

pub struct HomeAssistantConnector {
    config: HomeAssistant,
    client: Client,
    tz: Tz,
    pool: PgPool,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Row {
    pub state: String,
    pub last_changed: DateTime<Utc>,
    #[serde(default)]
    pub attributes: serde_json::Value,
}

#[derive(Debug, Deserialize)]
struct Current {
    entity_id: String,
    #[serde(default)]
    attributes: serde_json::Value,
}

impl Client {
    pub fn new(url: &str, token: String) -> Result<Self> {
        let http = reqwest::Client::builder().timeout(std::time::Duration::from_secs(60)).build()?;
        Ok(Self { url: url.trim_end_matches('/').to_string(), token, http })
    }

    async fn get<T: serde::de::DeserializeOwned>(&self, path: &str, query: &[(&str, String)]) -> Result<T> {
        let url = format!("{}{path}", self.url);
        let response = self.http.get(url).bearer_auth(&self.token).query(query).send().await?;
        if response.status() == reqwest::StatusCode::UNAUTHORIZED {
            bail!("Home Assistant rejected the access token");
        }
        Ok(response.error_for_status()?.json().await?)
    }

    async fn history(
        &self,
        entity: &str,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
        attributes: bool,
    ) -> Result<Vec<Row>> {
        let stamp = |t: DateTime<Utc>| t.to_rfc3339_opts(SecondsFormat::Micros, true);
        let mut query = vec![
            ("filter_entity_id", entity.to_string()),
            ("end_time", stamp(to)),
            ("significant_changes_only", "0".into()),
        ];
        if !attributes {
            query.push(("no_attributes", "1".into()));
        }
        let mut lists: Vec<Vec<Row>> = self.get(&format!("/api/history/period/{}", stamp(from)), &query).await?;
        Ok(lists.pop().unwrap_or_default())
    }

    pub async fn exists(&self, entity: &str) -> Result<bool> {
        let states: Vec<Current> = self.get("/api/states", &[]).await?;
        Ok(states.iter().any(|s| s.entity_id == entity))
    }

    /// Call a notify service, such as `mobile_app_pixel`.
    pub async fn notify(&self, service: &str, message: &serde_json::Value) -> Result<()> {
        let url = format!("{}/api/services/notify/{service}", self.url);
        self.http.post(url).bearer_auth(&self.token).json(message).send().await?.error_for_status()?;
        Ok(())
    }
}

impl HomeAssistantConnector {
    pub fn new(config: HomeAssistant, client: Client, tz: Tz, pool: PgPool) -> Self {
        Self { config, client, tz, pool }
    }

    /// Newest stored sample of a metric from this source.
    async fn last_sample(&self, metric: i32, source: i16) -> Result<Option<DateTime<Utc>>> {
        Ok(sqlx::query_scalar("SELECT max(ts) FROM sample WHERE metric_id = $1 AND source_id = $2")
            .bind(metric)
            .bind(source)
            .fetch_one(&self.pool)
            .await?)
    }

    async fn entity(
        &self,
        e: &Entity,
        units: &HashMap<String, String>,
        now: DateTime<Utc>,
    ) -> Result<(usize, Option<DateTime<Utc>>)> {
        let source = write::source_id(&self.pool, SOURCE).await?;
        let mut tx;
        let rows;
        let changed = match &e.mode {
            Mode::Reading { metric, max_hold_hours } => {
                let (metric, unit) = write::metric(&self.pool, metric).await?;
                let last = self.last_sample(metric, source).await?;
                let from = last.map_or(now - FIRST_LOOKBACK, |t| t - Duration::seconds(1));
                rows = self.client.history(&e.id, from, now, false).await?;
                let hold = Duration::seconds((max_hold_hours * 3600.0).clamp(1.0, 86_399.0) as i64);
                let mut samples = readings(&rows, last, now, hold);
                let given = units.get(&e.id).map_or(unit.as_str(), String::as_str);
                for s in &mut samples {
                    s.value = convert(s.value, given, &unit)?;
                }
                tx = self.pool.begin().await?;
                write::upsert_samples(&mut tx, self.tz, metric, source, &samples).await?
            }
            Mode::DailyCounter { metric, max_per_minute } => {
                let (metric, _) = write::metric(&self.pool, metric).await?;
                // Whole days are recomputed so the result never depends on when polls happened.
                let from = match self.last_sample(metric, source).await? {
                    Some(t) => start_of(self.tz, date_of(self.tz, t) - chrono::Days::new(1)),
                    None => now - FIRST_LOOKBACK,
                };
                rows = self.client.history(&e.id, from, now, false).await?;
                let Some(first) = rows.first().map(|r| r.last_changed.max(from)) else { return Ok((0, None)) };
                let samples = increments(&rows, self.tz, *max_per_minute);
                tx = self.pool.begin().await?;
                write::replace_samples(&mut tx, self.tz, metric, source, first, &samples).await?
            }
            Mode::Tap { metric } => {
                let (metric, _) = write::metric(&self.pool, metric).await?;
                let manual = write::source_id(&self.pool, "manual").await?;
                rows = self.client.history(&e.id, now - Duration::days(2), now, false).await?;
                tx = self.pool.begin().await?;
                // Inserted once and never revived: a tap undone in the web app must not come back from history.
                let seen = sqlx::query_scalar::<_, Option<String>>(
                    "SELECT cursor->>$1 FROM connector_state WHERE connector = $2",
                )
                .bind(&e.id)
                .bind(SOURCE)
                .fetch_optional(&mut *tx)
                .await?
                .flatten()
                .and_then(|t| DateTime::parse_from_rfc3339(&t).ok())
                .map(|t| t.to_utc());
                let fresh: Vec<Sample> = taps(&rows).into_iter().filter(|s| seen.is_none_or(|t| s.ts > t)).collect();
                if let Some(newest) = fresh.iter().map(|s| s.ts).max() {
                    sqlx::query(
                        "INSERT INTO connector_state (connector, cursor) VALUES ($1, jsonb_build_object($2::text, $3::text))
                         ON CONFLICT (connector) DO UPDATE SET cursor = connector_state.cursor || excluded.cursor",
                    )
                    .bind(SOURCE)
                    .bind(&e.id)
                    .bind(newest.to_rfc3339())
                    .execute(&mut *tx)
                    .await?;
                }
                write::upsert_samples(&mut tx, self.tz, metric, manual, &fresh).await?
            }
            Mode::SleepSegment => {
                let last: Option<DateTime<Utc>> =
                    sqlx::query_scalar("SELECT max(end_ts) FROM span WHERE source_id = $1 AND kind = 'sleep'")
                        .bind(source)
                        .fetch_one(&self.pool)
                        .await?;
                let from = last.map_or(now - FIRST_LOOKBACK, |t| t - Duration::days(2)).max(now - FIRST_LOOKBACK);
                rows = self.client.history(&e.id, from, now, true).await?;
                let spans = nights(&rows, self.tz);
                tx = self.pool.begin().await?;
                match spans.first().map(|s| s.start) {
                    Some(first) => write::replace_spans(&mut tx, self.tz, source, "sleep", first, &spans).await?,
                    None => 0,
                }
            }
            Mode::State { kind, labels } => {
                let last: Option<DateTime<Utc>> =
                    sqlx::query_scalar(
                    "SELECT max(start_ts) FROM span WHERE source_id = $1 AND kind = $2 AND ($3 = '{}' OR label = ANY($3))",
                )
                .bind(source)
                .bind(kind)
                // Two entities may share a kind (heating and cooling), each with its own labels.
                .bind(labels.values().cloned().collect::<Vec<_>>())
                .fetch_one(&self.pool)
                        .await?;
                let from = last.map_or(now - FIRST_LOOKBACK, |t| t - Duration::seconds(1));
                rows = self.client.history(&e.id, from, now, false).await?;
                tx = self.pool.begin().await?;
                write::upsert_spans(&mut tx, self.tz, source, &stretches(&rows, last, now, kind, labels)).await?
            }
        };
        tx.commit().await?;
        Ok((changed, rows.iter().map(|r| r.last_changed).max()))
    }
}

impl Connector for HomeAssistantConnector {
    fn name(&self) -> &'static str {
        SOURCE
    }
    fn interval(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.config.poll_seconds)
    }

    async fn poll(&mut self) -> Result<Polled> {
        let now = Utc::now();
        let states: Vec<Current> = self.client.get("/api/states", &[]).await.context("reading current states")?;
        let units: HashMap<String, String> = states
            .iter()
            .filter_map(|s| Some((s.entity_id.clone(), s.attributes.get("unit_of_measurement")?.as_str()?.to_string())))
            .collect();
        let mut out = Polled { changed: 0, newest: None, warnings: Vec::new(), feeds: Vec::new() };
        for e in &self.config.entities {
            if !states.iter().any(|s| s.entity_id == e.id) {
                out.warnings.push(format!("{} does not exist in Home Assistant", e.id));
                continue;
            }
            match self.entity(e, &units, now).await {
                Ok((changed, newest)) => {
                    out.changed += changed;
                    out.newest = out.newest.max(newest);
                    if let Some(quiet_hours) = e.quiet_hours {
                        let named = states.iter().find(|s| s.entity_id == e.id);
                        let name = named.and_then(|s| s.attributes.get("friendly_name")?.as_str());
                        out.feeds.push(Feed {
                            key: e.id.clone(),
                            name: name.unwrap_or(&e.id).to_string(),
                            last_data: newest,
                            quiet_hours,
                        });
                    }
                }
                Err(err) => out.warnings.push(format!("{}: {err:#}", e.id)),
            }
        }
        if !self.config.entities.is_empty() && out.warnings.len() == self.config.entities.len() {
            bail!("every entity failed: {}", out.warnings.join("; "));
        }
        Ok(out)
    }
}

pub(crate) fn convert(value: f64, from: &str, to: &str) -> Result<f64> {
    Ok(match (from, to) {
        (a, b) if a == b => value,
        ("°C", "°F") => value * 9.0 / 5.0 + 32.0,
        ("°F", "°C") => (value - 32.0) * 5.0 / 9.0,
        ("km", "mi") => value / 1.609_344,
        ("mi", "km") => value * 1.609_344,
        _ => bail!("cannot convert {from:?} to {to:?}"),
    })
}

/// Rows in time order without the opening "state at the start of the window" row when we already hold that value.
/// Home Assistant stamps that row with the window's start, which is not when the value really changed.
fn since(rows: &[Row], last: Option<DateTime<Utc>>) -> Vec<&Row> {
    let mut rows: Vec<&Row> = rows.iter().filter(|r| last.is_none_or(|l| r.last_changed >= l)).collect();
    rows.sort_by_key(|r| r.last_changed);
    rows.dedup_by_key(|r| r.last_changed);
    rows
}

/// Each reading holds until the next row (whatever it says) or `now`, at most `hold`.
pub(crate) fn readings(rows: &[Row], last: Option<DateTime<Utc>>, now: DateTime<Utc>, hold: Duration) -> Vec<Sample> {
    let rows = since(rows, last);
    let mut out = Vec::new();
    for (i, r) in rows.iter().enumerate() {
        let Some(value) = r.state.parse::<f64>().ok().filter(|v| v.is_finite()) else { continue };
        let end = rows.get(i + 1).map_or(now, |n| n.last_changed);
        let width = (end - r.last_changed).min(hold).num_seconds().max(1);
        out.push(Sample { ts: r.last_changed, width_s: Some(width as i32), value });
    }
    out
}

/// Turn a counter that restarts daily into increases. A drop is the restart if it is the first since midnight or
/// halves the count, at most once a day; any other drop is a sync correction and is ignored.
pub(crate) fn increments(rows: &[Row], tz: Tz, max_per_minute: f64) -> Vec<Sample> {
    let mut out = Vec::new();
    let mut previous: Option<(DateTime<Utc>, f64)> = None;
    let mut restarted: Option<NaiveDate> = None;
    for r in since(rows, None) {
        let Some(value) = r.state.parse::<f64>().ok().filter(|v| v.is_finite()) else { continue };
        let Some((at, total)) = previous else {
            previous = Some((r.last_changed, value));
            continue;
        };
        let today = date_of(tz, r.last_changed);
        let mut increase = value - total;
        let mut from = at;
        if increase < 0.0 {
            let new_day = date_of(tz, at) < today;
            if restarted == Some(today) || !(new_day || value < total / 2.0) {
                continue;
            }
            restarted = Some(today);
            increase = value;
            // Steps counted since the restart cannot be older than midnight.
            from = at.max(start_of(tz, today));
        }
        if increase > 0.0 {
            let gap = (r.last_changed - from).num_seconds().max(1);
            let needed = (increase / max_per_minute * 60.0).ceil() as i64;
            let width = gap.min(needed.max(3600)).min(86_399);
            out.push(Sample {
                ts: r.last_changed - Duration::seconds(width),
                width_s: Some(width as i32),
                value: increase,
            });
        }
        previous = Some((r.last_changed, value));
    }
    out
}

/// Rows of a tap helper: `<value> <time>`. The time makes every tap a change, even with the same value twice.
fn taps(rows: &[Row]) -> Vec<Sample> {
    let mut out: Vec<Sample> = rows
        .iter()
        .filter_map(|r| {
            let (value, at) = r.state.split_once(' ')?;
            let ts = DateTime::parse_from_rfc3339(at.trim()).ok()?.to_utc();
            Some(Sample { ts, width_s: None, value: value.parse().ok()? })
        })
        .collect();
    out.sort_by_key(|s| s.ts);
    out.dedup_by_key(|s| s.ts);
    out
}

/// Sleep segments, joined across short wake-ups. The longest of at least three hours ending on a date is its night.
fn nights(rows: &[Row], tz: Tz) -> Vec<NewSpan> {
    let mut found: BTreeMap<i64, i64> = BTreeMap::new();
    for r in rows {
        let get = |k: &str| r.attributes.get(k).and_then(serde_json::Value::as_i64);
        if r.attributes.get("status").and_then(|s| s.as_str()) != Some("successful") {
            continue;
        }
        if let (Some(start), Some(end)) = (get("start"), get("end"))
            && end > start
        {
            let known = found.entry(start).or_insert(end);
            *known = end.max(*known);
        }
    }
    let mut merged: Vec<(DateTime<Utc>, DateTime<Utc>)> = Vec::new();
    for (start, end) in found {
        let (Some(start), Some(end)) =
            (Utc.timestamp_millis_opt(start).single(), Utc.timestamp_millis_opt(end).single())
        else {
            continue;
        };
        match merged.last_mut() {
            Some(last) if start - last.1 < SLEEP_MERGE => last.1 = last.1.max(end),
            _ => merged.push((start, end)),
        }
    }
    let mut longest: BTreeMap<NaiveDate, (Duration, DateTime<Utc>)> = BTreeMap::new();
    for (start, end) in merged.iter().filter(|(a, b)| *b - *a >= NIGHT_MIN) {
        let best = longest.entry(date_of(tz, *end)).or_insert((*end - *start, *start));
        if *end - *start > best.0 {
            *best = (*end - *start, *start);
        }
    }
    merged
        .iter()
        .map(|(start, end)| NewSpan {
            kind: "sleep".into(),
            label: if longest.get(&date_of(tz, *end)).is_some_and(|b| b.1 == *start) { "main" } else { "nap" }.into(),
            start: *start,
            end: *end,
            external_id: start.timestamp_millis().to_string(),
        })
        .collect()
}

pub(crate) fn stretches(
    rows: &[Row],
    last: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
    kind: &str,
    labels: &BTreeMap<String, String>,
) -> Vec<NewSpan> {
    let rows = since(rows, last);
    let mut out = Vec::new();
    for (i, r) in rows.iter().enumerate() {
        let label = match labels.get(&r.state) {
            Some(l) => l.clone(),
            None if labels.is_empty() && !matches!(r.state.as_str(), "unknown" | "unavailable" | "") => r.state.clone(),
            None => continue,
        };
        out.push(NewSpan {
            kind: kind.into(),
            label,
            start: r.last_changed,
            end: rows.get(i + 1).map_or(now, |n| n.last_changed).max(r.last_changed),
            external_id: r.last_changed.timestamp_micros().to_string(),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono_tz::America::New_York;
    use serde_json::json;

    fn t(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().to_utc()
    }
    fn row(at: &str, state: &str) -> Row {
        Row { state: state.into(), last_changed: t(at), attributes: json!({}) }
    }

    #[test]
    fn readings_hold_until_the_next_change() {
        let rows = [
            row("2026-06-01T10:00:00-04:00", "70"),
            row("2026-06-01T11:00:00-04:00", "unavailable"),
            row("2026-06-01T12:00:00-04:00", "72.5"),
        ];
        let out = readings(&rows, None, t("2026-06-01T12:10:00-04:00"), Duration::hours(24));
        assert_eq!(
            out.iter().map(|s| (s.value, s.width_s)).collect::<Vec<_>>(),
            [(70.0, Some(3600)), (72.5, Some(600))]
        );
    }

    #[test]
    fn a_silent_sensor_stops_counting() {
        let rows = [row("2026-06-01T10:00:00-04:00", "70")];
        let out = readings(&rows, None, t("2026-06-04T10:00:00-04:00"), Duration::hours(24));
        assert_eq!(out[0].width_s, Some(86_400)); // callers cap `hold` just below a whole day
    }

    #[test]
    fn opening_row_is_dropped_once_known() {
        let rows = [row("2026-06-01T09:59:59-04:00", "68"), row("2026-06-01T10:00:00-04:00", "70")];
        let last = Some(t("2026-06-01T10:00:00-04:00"));
        let out = readings(&rows, last, t("2026-06-01T10:05:00-04:00"), Duration::hours(24));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].value, 70.0);
    }

    #[test]
    fn counter_restarts_once_a_day() {
        let rows = [
            row("2026-06-01T22:00:00-04:00", "8000"),
            row("2026-06-01T23:00:00-04:00", "8100"),
            row("2026-06-02T00:30:00-04:00", "20"),
            row("2026-06-02T09:00:00-04:00", "520"),
            row("2026-06-02T09:15:00-04:00", "500"),
            row("2026-06-02T09:30:00-04:00", "700"),
        ];
        let out = increments(&rows, New_York, 130.0);
        assert_eq!(out.iter().map(|s| s.value).collect::<Vec<_>>(), [100.0, 20.0, 500.0, 180.0]);
        // The restart's steps stay inside the new day.
        assert_eq!(out[1].ts, t("2026-06-02T00:00:00-04:00"));
        // A long quiet stretch puts the increase in the last hour.
        assert_eq!(out[2].width_s, Some(3600));
    }

    #[test]
    fn a_midday_correction_is_not_a_restart() {
        let rows = [
            row("2026-06-01T12:00:00-04:00", "7000"),
            row("2026-06-01T12:10:00-04:00", "6900"),
            row("2026-06-01T12:20:00-04:00", "7100"),
        ];
        assert_eq!(increments(&rows, New_York, 130.0).iter().map(|s| s.value).sum::<f64>(), 100.0);
    }

    #[test]
    fn big_syncs_spread_at_a_believable_rate() {
        let rows = [row("2026-06-01T08:00:00-04:00", "0"), row("2026-06-01T12:00:00-04:00", "13000")];
        assert_eq!(increments(&rows, New_York, 130.0)[0].width_s, Some(6000));
    }

    #[test]
    fn split_nights_join_and_naps_stay_naps() {
        let seg = |a: &str, b: &str, status: &str| Row {
            state: "x".into(),
            last_changed: t(b),
            attributes: json!({"status": status, "start": t(a).timestamp_millis(), "end": t(b).timestamp_millis()}),
        };
        let rows = [
            seg("2026-06-01T23:30:00-04:00", "2026-06-02T02:00:00-04:00", "successful"),
            seg("2026-06-02T02:40:00-04:00", "2026-06-02T07:30:00-04:00", "successful"),
            seg("2026-06-02T14:00:00-04:00", "2026-06-02T15:00:00-04:00", "successful"),
            seg("2026-06-02T16:00:00-04:00", "2026-06-02T22:00:00-04:00", "missing_data"),
        ];
        let out = nights(&rows, New_York);
        assert_eq!(out.iter().map(|s| s.label.as_str()).collect::<Vec<_>>(), ["main", "nap"]);
        assert_eq!((out[0].end - out[0].start).num_hours(), 8);
    }

    #[test]
    fn states_become_spans() {
        let rows = [
            row("2026-06-01T10:00:00-04:00", "on"),
            row("2026-06-01T10:05:00-04:00", "off"),
            row("2026-06-01T11:00:00-04:00", "on"),
        ];
        let labels = BTreeMap::from([("on".to_string(), "phone".to_string())]);
        let out = stretches(&rows, None, t("2026-06-01T11:01:00-04:00"), "screen", &labels);
        assert_eq!(out.iter().map(|s| (s.end - s.start).num_minutes()).collect::<Vec<_>>(), [5, 1]);
    }

    #[test]
    fn taps_carry_their_own_time() {
        let rows = [
            row("2026-06-01T10:00:01-04:00", "unknown"),
            row("2026-06-01T10:00:01-04:00", "3 2026-06-01T10:00:00.5-04:00"),
            row("2026-06-02T08:00:00-04:00", "3 2026-06-01T10:00:00.5-04:00"), // restored after a restart
        ];
        let out = taps(&rows);
        assert_eq!(out.len(), 1);
        assert_eq!((out[0].value, out[0].ts), (3.0, t("2026-06-01T10:00:00.5-04:00")));
    }

    #[test]
    fn units_convert_or_fail() {
        assert_eq!(convert(20.0, "°C", "°F").unwrap(), 68.0);
        assert!(convert(1.0, "%", "°F").is_err());
    }
}
