//! Oura, API v2. Documents are kept in `raw_event`; samples and spans are derived from them.
use crate::{Connector, Feed, Polled};
use anyhow::{Context, Result, bail};
use chrono::{DateTime, Days, Duration, NaiveDate, TimeZone, Utc};
use chrono_tz::Tz;
use sandiego_core::{
    config::Oura,
    days::{date_of, start_of},
    rollup::{Sample, WHOLE_DAY},
    write::{self, NewSpan},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use std::collections::BTreeMap;

pub const NAME: &str = "oura";
const API: &str = "https://api.ouraring.com";
const AUTHORIZE: &str = "https://cloud.ouraring.com/oauth/authorize";
const SCOPES: &str = "personal daily heartrate workout tag session spo2";
const AGENT: &str = concat!("sandiego/", env!("CARGO_PKG_VERSION"));
/// Oura revises recent days, so each poll re-reads this much.
const OVERLAP: Days = Days::new(7);
/// Before the first generation of rings that this API covers.
const BEGINNING: &str = "2015-01-01";
/// Oura limits heart rate requests to about a month.
const HEART_CHUNK: Duration = Duration::days(28);
const DOCUMENTS: &[&str] = &[
    "sleep",
    "daily_sleep",
    "daily_readiness",
    "daily_activity",
    "daily_stress",
    "daily_spo2",
    "workout",
    "enhanced_tag",
];

/// The registered Oura application, and how to sign in to it.
#[derive(Clone)]
pub struct OuraApp {
    pub client_id: String,
    pub client_secret: String,
    pub redirect: String,
    http: reqwest::Client,
}

#[derive(Deserialize)]
struct Tokens {
    access_token: String,
    refresh_token: String,
    expires_in: i64,
}

impl OuraApp {
    pub fn new(client_id: String, client_secret: String, public_url: &str) -> Result<Self> {
        let http = reqwest::Client::builder().user_agent(AGENT).timeout(std::time::Duration::from_secs(60)).build()?;
        let redirect = format!("{}/connect/oura/callback", public_url.trim_end_matches('/'));
        Ok(Self { client_id, client_secret, redirect, http })
    }

    pub fn authorize_url(&self, state: &str) -> Result<String> {
        let query = [
            ("response_type", "code"),
            ("client_id", &self.client_id),
            ("redirect_uri", &self.redirect),
            ("scope", SCOPES),
            ("state", state),
        ];
        Ok(self.http.get(AUTHORIZE).query(&query).build()?.url().to_string())
    }

    async fn token(&self, form: &[(&str, &str)]) -> Result<Value> {
        let mut form = form.to_vec();
        form.push(("client_id", &self.client_id));
        form.push(("client_secret", &self.client_secret));
        let response = self.http.post(format!("{API}/oauth/token")).form(&form).send().await?;
        let status = response.status();
        if !status.is_success() {
            // Oura's error body names the reason and holds no secrets.
            bail!("Oura sign-in failed ({status}): {}", response.text().await.unwrap_or_default());
        }
        let t: Tokens = response.json().await?;
        let expires = Utc::now() + Duration::seconds(t.expires_in);
        Ok(json!({ "access_token": t.access_token, "refresh_token": t.refresh_token, "expires": expires }))
    }

    /// Finish signing in with the code Oura sent back.
    pub async fn connect(&self, pool: &PgPool, code: &str) -> Result<()> {
        let credentials = self
            .token(&[("grant_type", "authorization_code"), ("code", code), ("redirect_uri", &self.redirect)])
            .await?;
        sqlx::query(
            "INSERT INTO connector_secret (connector, credentials) VALUES ($1, $2)
             ON CONFLICT (connector) DO UPDATE SET credentials = excluded.credentials",
        )
        .bind(NAME)
        .bind(credentials)
        .execute(pool)
        .await?;
        Ok(())
    }

    /// A valid access token. Refresh tokens work once, so the new pair is saved before it is used, and the row stays
    /// locked meanwhile.
    async fn access(&self, pool: &PgPool, force: bool) -> Result<String> {
        let mut tx = pool.begin().await?;
        let held: Option<Value> =
            sqlx::query_scalar("SELECT credentials FROM connector_secret WHERE connector = $1 FOR UPDATE")
                .bind(NAME)
                .fetch_optional(&mut *tx)
                .await?;
        let mut held = held.context("not connected yet: press Connect on the status page")?;
        let expires: DateTime<Utc> = serde_json::from_value(held["expires"].clone())?;
        if force || expires - Utc::now() < Duration::days(1) {
            let refresh = held["refresh_token"].as_str().context("no refresh token")?;
            held = self
                .token(&[("grant_type", "refresh_token"), ("refresh_token", refresh)])
                .await
                .context("press Connect on the status page to sign in again")?;
            sqlx::query("UPDATE connector_secret SET credentials = $2 WHERE connector = $1")
                .bind(NAME)
                .bind(&held)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
        }
        Ok(held["access_token"].as_str().context("no access token")?.to_string())
    }
}

pub struct OuraConnector {
    config: Oura,
    app: OuraApp,
    tz: Tz,
    pool: PgPool,
}

#[derive(Deserialize)]
struct Page {
    data: Vec<Value>,
    next_token: Option<String>,
}

impl OuraConnector {
    pub fn new(config: Oura, app: OuraApp, tz: Tz, pool: PgPool) -> Self {
        Self { config, app, tz, pool }
    }

    async fn all(&self, token: &str, kind: &str, range: &[(&str, String)]) -> Result<Vec<Value>> {
        let mut out = Vec::new();
        let mut next: Option<String> = None;
        loop {
            let mut request =
                self.app.http.get(format!("{API}/v2/usercollection/{kind}")).bearer_auth(token).query(range);
            if let Some(n) = &next {
                request = request.query(&[("next_token", n)]);
            }
            let response = request.send().await?;
            match response.status().as_u16() {
                200..=299 => {}
                401 => bail!("Oura rejected the access token"),
                403 => bail!("Oura refused {kind}: the membership may have lapsed, or the permission was not granted"),
                429 => bail!("Oura's rate limit was reached"),
                other => bail!("Oura answered {other} for {kind}"),
            }
            let page: Page = response.json().await.with_context(|| format!("reading {kind}"))?;
            out.extend(page.data);
            next = page.next_token;
            if next.is_none() {
                return Ok(out);
            }
        }
    }

    async fn heart(
        &self,
        token: &str,
        mut from: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<Vec<(DateTime<Utc>, f64)>> {
        let mut out = Vec::new();
        while from < now {
            let to = (from + HEART_CHUNK).min(now);
            let range = [("start_datetime", from.to_rfc3339()), ("end_datetime", to.to_rfc3339())];
            for row in self.all(token, "heartrate", &range).await? {
                if let (Some(t), Some(v)) = (time(&row["timestamp"]), row["bpm"].as_f64()) {
                    out.push((t, v));
                }
            }
            from = to;
        }
        Ok(out)
    }
}

impl Connector for OuraConnector {
    fn name(&self) -> &'static str {
        NAME
    }
    fn interval(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.config.poll_seconds)
    }

    async fn poll(&mut self) -> Result<Polled> {
        let mut token = self.app.access(&self.pool, false).await?;
        let now = Utc::now();
        let today = date_of(self.tz, now);
        let source = write::source_id(&self.pool, NAME).await?;

        let mut out = Polled { changed: 0, newest: None, warnings: Vec::new(), feeds: Vec::new() };
        let mut documents: BTreeMap<&str, Vec<Value>> = BTreeMap::new();
        let mut windows: BTreeMap<&str, NaiveDate> = BTreeMap::new();
        for kind in DOCUMENTS {
            // Each kind reaches back to the last time it brought anything, so one that failed keeps its history.
            let known: Option<DateTime<Utc>> =
                sqlx::query_scalar("SELECT max(fetched_at) FROM raw_event WHERE source_id = $1 AND kind = $2")
                    .bind(source)
                    .bind(kind)
                    .fetch_one(&self.pool)
                    .await?;
            let from = match known {
                Some(t) => date_of(self.tz, t) - OVERLAP,
                None => BEGINNING.parse()?,
            };
            windows.insert(kind, from);
            let range = [("start_date", from.to_string()), ("end_date", (today + Days::new(1)).to_string())];
            let mut found = self.all(&token, kind, &range).await;
            if found.as_ref().is_err_and(|e| e.to_string().contains("rejected")) {
                token = self.app.access(&self.pool, true).await?;
                found = self.all(&token, kind, &range).await;
            }
            match found {
                Ok(list) => _ = documents.insert(kind, list),
                Err(e) => out.warnings.push(format!("{e:#}")),
            }
        }
        if documents.is_empty() {
            bail!("{}", out.warnings.join("; "));
        }
        let (heart_metric, _) = write::metric(&self.pool, "heart_rate").await?;
        let last_heart: Option<DateTime<Utc>> =
            sqlx::query_scalar("SELECT max(ts) FROM sample WHERE metric_id = $1 AND source_id = $2")
                .bind(heart_metric)
                .bind(source)
                .fetch_one(&self.pool)
                .await?;
        let fetched = documents.values().flatten().filter_map(day).min();
        let stored: Option<NaiveDate> =
            sqlx::query_scalar("SELECT min((payload->>'day')::date) FROM raw_event WHERE source_id = $1")
                .bind(source)
                .fetch_one(&self.pool)
                .await?;
        let first_day = [fetched, stored].into_iter().flatten().min();
        // The ring uploads in batches that can arrive out of order, so re-read a few days.
        let heart_from = match (last_heart, first_day) {
            (Some(t), _) => t - Duration::days(3),
            (None, Some(d)) => start_of(self.tz, d),
            (None, None) => now - Duration::days(1),
        };
        let heart = match self.heart(&token, heart_from, now).await {
            Ok(list) => thin(&list),
            Err(e) => {
                out.warnings.push(format!("{e:#}"));
                Vec::new()
            }
        };

        let mut tx = self.pool.begin().await?;
        for (kind, list) in &documents {
            // Nothing at all for a window that had data before is more likely their fault than a week without a ring.
            if list.is_empty() {
                continue;
            }
            out.changed += store(&mut tx, source, kind, list).await?;
            let from = start_of(self.tz, windows[kind]);
            let derived = derive(kind, list, self.tz);
            for (metric, days) in derived.days {
                let (metric, _) = write::metric(&self.pool, metric).await?;
                let rows: Vec<Sample> = days
                    .into_iter()
                    .map(|(d, value)| Sample { ts: start_of(self.tz, d), width_s: Some(WHOLE_DAY), value })
                    .collect();
                write::replace_samples(&mut tx, self.tz, metric, source, from, &rows).await?;
            }
            for (span_kind, spans) in derived.spans {
                write::replace_spans(&mut tx, self.tz, source, span_kind, from, &spans).await?;
            }
        }
        out.changed += write::upsert_samples(&mut tx, self.tz, heart_metric, source, &heart).await?;
        tx.commit().await?;

        let night = documents.get("sleep").into_iter().flatten().filter_map(|s| time(&s["bedtime_end"])).max();
        out.newest = heart.last().map(|s| s.ts).max(night).max(last_heart);
        out.feeds.push(Feed {
            key: NAME.into(),
            name: "Oura".into(),
            last_data: out.newest,
            quiet_hours: self.config.quiet_hours,
        });
        Ok(out)
    }
}

async fn store(tx: &mut PgConnection, source: i16, kind: &str, list: &[Value]) -> Result<usize> {
    let (ids, bodies): (Vec<String>, Vec<Value>) =
        list.iter().filter_map(|d| Some((d["id"].as_str()?.to_string(), d.clone()))).unzip();
    let done = sqlx::query(
        "INSERT INTO raw_event (source_id, kind, external_id, payload)
         SELECT DISTINCT ON (id) $1, $2, id, body FROM unnest($3::text[], $4::jsonb[]) AS x(id, body)
         ON CONFLICT (source_id, kind, external_id) DO UPDATE SET payload = excluded.payload, fetched_at = now()
         WHERE raw_event.payload IS DISTINCT FROM excluded.payload",
    )
    .bind(source)
    .bind(kind)
    .bind(ids)
    .bind(bodies)
    .execute(tx)
    .await?;
    Ok(done.rows_affected() as usize)
}

fn time(v: &Value) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(v.as_str()?).ok().map(|t| t.to_utc())
}

/// Tags carry local times without an offset.
fn time_or_local(v: &Value, tz: Tz) -> Option<DateTime<Utc>> {
    time(v).or_else(|| {
        let naive: chrono::NaiveDateTime = v.as_str()?.parse().ok()?;
        Some(tz.from_local_datetime(&naive).earliest()?.to_utc())
    })
}

fn day(v: &Value) -> Option<NaiveDate> {
    v["day"].as_str().or(v["start_day"].as_str())?.parse().ok()
}

/// One reading per minute, each holding until the next but at most five minutes, the ring's resting pace.
/// During workouts it reports every few seconds, which would otherwise outweigh the rest of the day.
pub(crate) fn thin(list: &[(DateTime<Utc>, f64)]) -> Vec<Sample> {
    let mut minutes: BTreeMap<i64, (f64, f64)> = BTreeMap::new();
    for (t, v) in list {
        let m = minutes.entry(t.timestamp().div_euclid(60)).or_default();
        *m = (m.0 + v, m.1 + 1.0);
    }
    let starts: Vec<i64> = minutes.keys().copied().collect();
    minutes
        .into_iter()
        .enumerate()
        .filter_map(|(i, (m, (sum, n)))| {
            let width = starts.get(i + 1).map_or(5, |next| (next - m).min(5)) * 60;
            Some(Sample { ts: DateTime::from_timestamp(m * 60, 0)?, width_s: Some(width as i32), value: sum / n })
        })
        .collect()
}

#[derive(Default)]
struct Derived {
    days: Vec<(&'static str, BTreeMap<NaiveDate, f64>)>,
    spans: Vec<(&'static str, Vec<NewSpan>)>,
}

/// Whole-day values: metric, path into the document, factor.
const SLEEP: &[(&str, &str, f64)] = &[
    ("sleep", "/total_sleep_duration", 1.0 / 3600.0),
    ("sleep_deep", "/deep_sleep_duration", 1.0 / 3600.0),
    ("sleep_light", "/light_sleep_duration", 1.0 / 3600.0),
    ("sleep_rem", "/rem_sleep_duration", 1.0 / 3600.0),
    ("sleep_awake", "/awake_time", 1.0 / 3600.0),
    ("sleep_latency", "/latency", 1.0 / 60.0),
    ("sleep_efficiency", "/efficiency", 1.0),
    ("hrv", "/average_hrv", 1.0),
    ("breathing_rate", "/average_breath", 1.0),
    ("resting_heart_rate", "/lowest_heart_rate", 1.0),
];
const ACTIVITY: &[(&str, &str, f64)] =
    &[("steps", "/steps", 1.0), ("activity_score", "/score", 1.0), ("active_calories", "/active_calories", 1.0)];
const READINESS: &[(&str, &str, f64)] =
    &[("readiness_score", "/score", 1.0), ("skin_temperature_change", "/temperature_deviation", 1.0)];
const STRESS: &[(&str, &str, f64)] =
    &[("stress_high", "/stress_high", 1.0 / 3600.0), ("recovery_high", "/recovery_high", 1.0 / 3600.0)];
/// A day with the ring off for longer than this says little about steps; the phone knows better.
const MAX_OFF_SECONDS: f64 = 8.0 * 3600.0;

fn pick<'a>(
    fields: &'static [(&'static str, &'static str, f64)],
    documents: impl Iterator<Item = &'a Value> + Clone,
) -> Vec<(&'static str, BTreeMap<NaiveDate, f64>)> {
    fields
        .iter()
        .map(|(metric, path, factor)| {
            let values = documents.clone().filter_map(|d| Some((day(d)?, d.pointer(path)?.as_f64()? * factor)));
            (*metric, values.collect())
        })
        .collect()
}

fn derive(kind: &str, list: &[Value], tz: Tz) -> Derived {
    match kind {
        "sleep" => sleep(list),
        "daily_sleep" => Derived { days: pick(&[("sleep_score", "/score", 1.0)], list.iter()), ..Derived::default() },
        "daily_readiness" => Derived { days: pick(READINESS, list.iter()), ..Derived::default() },
        "daily_stress" => Derived { days: pick(STRESS, list.iter()), ..Derived::default() },
        "daily_spo2" => Derived {
            days: pick(&[("blood_oxygen", "/spo2_percentage/average", 1.0)], list.iter()),
            ..Derived::default()
        },
        "daily_activity" => {
            let worn = list.iter().filter(|d| d["non_wear_time"].as_f64().unwrap_or(0.0) <= MAX_OFF_SECONDS);
            Derived { days: pick(ACTIVITY, worn), ..Derived::default() }
        }
        "workout" => Derived {
            spans: vec![("workout", spans(list, "workout", "start_datetime", "end_datetime", tz))],
            ..Derived::default()
        },
        "enhanced_tag" => {
            Derived { spans: vec![("tag", spans(list, "tag", "start_time", "end_time", tz))], ..Derived::default() }
        }
        _ => Derived::default(),
    }
}

fn spans(list: &[Value], kind: &str, start: &str, end: &str, tz: Tz) -> Vec<NewSpan> {
    list.iter()
        .filter_map(|d| {
            let from = time_or_local(&d[start], tz)?;
            let label = d["activity"].as_str().or(d["custom_name"].as_str()).or(d["tag_type_code"].as_str());
            Some(NewSpan {
                kind: kind.into(),
                label: label.unwrap_or("note").to_string(),
                start: from,
                end: time_or_local(&d[end], tz).unwrap_or(from).max(from),
                external_id: d["id"].as_str()?.to_string(),
            })
        })
        .collect()
}

fn sleep(list: &[Value]) -> Derived {
    let real: Vec<&Value> = list.iter().filter(|d| !matches!(d["type"].as_str(), Some("deleted" | "rest"))).collect();
    let length = |d: &Value| d["time_in_bed"].as_f64().unwrap_or(0.0);
    let mut night: BTreeMap<NaiveDate, &Value> = BTreeMap::new();
    for d in real.iter().filter(|d| d["type"] == "long_sleep") {
        if let Some(date) = day(d)
            && night.get(&date).is_none_or(|best| length(d) > length(best))
        {
            night.insert(date, d);
        }
    }
    let is_night = |d: &Value| day(d).and_then(|x| night.get(&x)).is_some_and(|n| n["id"] == d["id"]);
    let mut sleeps = Vec::new();
    let mut stages = Vec::new();
    for d in &real {
        let (Some(start), Some(end), Some(id)) = (time(&d["bedtime_start"]), time(&d["bedtime_end"]), d["id"].as_str())
        else {
            continue;
        };
        sleeps.push(NewSpan {
            kind: "sleep".into(),
            label: if is_night(d) { "main" } else { "nap" }.into(),
            start,
            end: end.max(start),
            external_id: id.to_string(),
        });
        if let Some(phases) = d["sleep_phase_5_min"].as_str() {
            stages.extend(phases_to_spans(phases, start, end, id));
        }
    }
    Derived { days: pick(SLEEP, night.values().copied()), spans: vec![("sleep", sleeps), ("sleep_stage", stages)] }
}

fn phases_to_spans(phases: &str, start: DateTime<Utc>, end: DateTime<Utc>, id: &str) -> Vec<NewSpan> {
    let mut out: Vec<NewSpan> = Vec::new();
    for (n, c) in phases.chars().enumerate() {
        let label = match c {
            '1' => "deep",
            '2' => "light",
            '3' => "rem",
            '4' => "awake",
            _ => continue,
        };
        let from = start + Duration::minutes(5 * n as i64);
        let to = (from + Duration::minutes(5)).min(end);
        if to <= from {
            break;
        }
        match out.last_mut() {
            Some(last) if last.label == label && last.end == from => last.end = to,
            _ => out.push(NewSpan {
                kind: "sleep_stage".into(),
                label: label.into(),
                start: from,
                end: to,
                external_id: format!("{id}/{n}"),
            }),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: &str) -> NaiveDate {
        s.parse().unwrap()
    }

    #[test]
    fn a_day_of_sleep() {
        let doc = |id: &str, kind: &str, start: &str, end: &str, bed: i64| {
            json!({ "id": id, "type": kind, "day": "2026-06-02", "bedtime_start": start, "bedtime_end": end,
                    "time_in_bed": bed, "total_sleep_duration": bed - 1800, "average_hrv": 44, "sleep_phase_5_min": "4221",
                    "deep_sleep_duration": null })
        };
        let list = [
            doc("a", "long_sleep", "2026-06-01T23:30:00-04:00", "2026-06-02T07:00:00-04:00", 27000),
            doc("b", "late_nap", "2026-06-02T15:00:00-04:00", "2026-06-02T15:20:00-04:00", 1200),
            doc("c", "rest", "2026-06-02T12:00:00-04:00", "2026-06-02T12:30:00-04:00", 1800),
        ];
        let out = derive("sleep", &list, chrono_tz::America::New_York);
        let get = |m: &str| out.days.iter().find(|x| x.0 == m).unwrap().1.get(&d("2026-06-02")).copied();
        assert_eq!(get("sleep"), Some(7.0));
        assert_eq!(get("hrv"), Some(44.0));
        assert_eq!(get("sleep_deep"), None);
        let labels: Vec<&str> = out.spans[0].1.iter().map(|s| s.label.as_str()).collect();
        assert_eq!(labels, ["main", "nap"]);
        let stages: Vec<(&str, i64)> =
            out.spans[1].1.iter().take(3).map(|s| (s.label.as_str(), (s.end - s.start).num_minutes())).collect();
        assert_eq!(stages, [("awake", 5), ("light", 10), ("deep", 5)]);
    }

    #[test]
    fn steps_are_dropped_when_the_ring_was_off() {
        let list = [
            json!({ "id": "1", "day": "2026-06-01", "steps": 9000, "non_wear_time": 600 }),
            json!({ "id": "2", "day": "2026-06-02", "steps": 300, "non_wear_time": 50000 }),
        ];
        let out = derive("daily_activity", &list, chrono_tz::America::New_York);
        assert_eq!(out.days[0], ("steps", BTreeMap::from([(d("2026-06-01"), 9000.0)])));
    }

    #[test]
    fn dense_heart_rate_is_thinned() {
        let t = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let s = Duration::seconds;
        let list = [(t, 60.0), (t + s(5), 70.0), (t + s(60), 80.0), (t + s(3600), 65.0)];
        let out = thin(&list);
        assert_eq!(
            out.iter().map(|x| (x.value, x.width_s)).collect::<Vec<_>>(),
            [(65.0, Some(60)), (80.0, Some(300)), (65.0, Some(300))]
        );
    }

    #[test]
    fn sign_in_address_is_complete() {
        let app = OuraApp::new("id".into(), "secret".into(), "https://x.example/").unwrap();
        let url = app.authorize_url("abc").unwrap();
        assert!(url.contains("redirect_uri=https%3A%2F%2Fx.example%2Fconnect%2Foura%2Fcallback"), "{url}");
        assert!(url.contains("state=abc") && !url.contains("secret"));
    }

    /// Oura's sandbox serves made-up documents in the real format to anyone:
    /// `cargo test -p sandiego-sources sandbox -- --ignored --nocapture`
    #[tokio::test]
    #[ignore = "needs the network"]
    async fn sandbox_documents_are_understood() {
        let http = reqwest::Client::builder().user_agent(AGENT).build().unwrap();
        for kind in DOCUMENTS {
            let url = format!("{API}/v2/sandbox/usercollection/{kind}");
            let range = [("start_date", "2026-06-01"), ("end_date", "2026-06-10")];
            let page: Page = http.get(url).bearer_auth("x").query(&range).send().await.unwrap().json().await.unwrap();
            let out = derive(kind, &page.data, chrono_tz::America::New_York);
            let days: Vec<_> = out.days.iter().map(|(m, v)| (*m, v.len(), v.values().next().copied())).collect();
            let spans: Vec<_> =
                out.spans.iter().map(|(k, v)| (*k, v.len(), v.first().map(|s| s.label.clone()))).collect();
            println!("{kind}: {} documents, {days:?} {spans:?}", page.data.len());
            assert!(!page.data.is_empty() && (days.iter().any(|d| d.1 > 0) || spans.iter().any(|s| s.1 > 0)), "{kind}");
        }
    }
}
