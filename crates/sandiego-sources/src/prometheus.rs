//! Old Home Assistant values from Prometheus, for stretches the recorder no longer has. Import only, never polled.
//!
//! Scrapes are collapsed to changes and then handled exactly like Home Assistant history.
use crate::homeassistant::{Row, convert, increments, readings, stretches};
use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Duration, NaiveDate, TimeZone, Timelike, Utc};
use chrono_tz::Tz;
use sandiego_core::{
    config::{Charging, Mode, Prometheus},
    days::{date_of, start_of},
    write::{self, NewSpan},
};
use sqlx::PgPool;
use std::{collections::BTreeMap, fmt::Write};

const SOURCE: &str = "prometheus";
const CHUNK: Duration = Duration::days(7);
/// A longer stretch without scrapes is missing data.
const GAP: Duration = Duration::minutes(10);

type Scrape = (DateTime<Utc>, f64);

struct Reader {
    http: reqwest::Client,
    url: String,
}

impl Reader {
    async fn series(&self, query: &str, from: DateTime<Utc>, to: DateTime<Utc>) -> Result<Vec<Scrape>> {
        let mut out: BTreeMap<i64, f64> = BTreeMap::new();
        let mut end = to;
        while end > from {
            let span = CHUNK.min(end - from);
            let answer: serde_json::Value = self
                .http
                .get(format!("{}/api/v1/query", self.url.trim_end_matches('/')))
                .query(&[("query", format!("{query}[{}s]", span.num_seconds())), ("time", end.timestamp().to_string())])
                .send()
                .await?
                .error_for_status()
                .with_context(|| format!("querying {query}"))?
                .json()
                .await?;
            for series in answer["data"]["result"].as_array().into_iter().flatten() {
                for pair in series["values"].as_array().into_iter().flatten() {
                    if let (Some(t), Some(v)) = (pair[0].as_f64(), pair[1].as_str().and_then(|v| v.parse().ok())) {
                        out.insert((t * 1000.0) as i64, v);
                    }
                }
            }
            end -= span;
            // The server also runs live monitoring; do not hog it.
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
        Ok(out.into_iter().filter_map(|(ms, v)| Some((Utc.timestamp_millis_opt(ms).single()?, v))).collect())
    }
}

/// Keep only changes, and mark gaps so that no value is stretched across them.
fn collapse(scrapes: &[Scrape]) -> Vec<Row> {
    let row = |t: DateTime<Utc>, state: String| Row { state, last_changed: t, attributes: serde_json::Value::Null };
    let mut out: Vec<Row> = Vec::new();
    let mut last: Option<Scrape> = None;
    for &(t, v) in scrapes {
        match last {
            Some((at, _)) if t - at > GAP => {
                out.push(row(at + Duration::seconds(30), "unavailable".into()));
                out.push(row(t, v.to_string()));
            }
            Some((_, before)) if before == v => {}
            _ => out.push(row(t, v.to_string())),
        }
        last = Some((t, v));
    }
    out
}

/// The longest plugged-in stretch of at least three hours that starts between 19:00 and 06:00, per waking date.
/// Against a wearable over 160 nights this was within an hour about 80% of the time.
fn charging_nights(level: &[Scrape], changed: &[Scrape], tz: Tz) -> Vec<NewSpan> {
    let (Some(first), Some(last)) = (level.first(), level.last()) else { return Vec::new() };
    let at = |t: DateTime<Utc>| level[level.partition_point(|s| s.0 <= t).max(1) - 1].1;
    let gap = |a: DateTime<Utc>, b: DateTime<Utc>| {
        a < first.0 || b > last.0 || level.windows(2).any(|w| w[1].0 - w[0].0 > GAP && w[0].0 < b && w[1].0 > a)
    };
    // Prometheus has no text states, only when the battery state last changed. Between two changes the phone was
    // plugged in if the level rose, or stayed full.
    let mut turns: Vec<DateTime<Utc>> = changed
        .iter()
        .filter_map(|(_, v)| Utc.timestamp_micros((v * 1e6) as i64).single())
        .filter(|t| *t >= first.0 && *t <= last.0)
        .collect();
    turns.sort();
    turns.dedup();
    let mut sessions: Vec<(DateTime<Utc>, DateTime<Utc>)> = Vec::new();
    for w in turns.windows(2) {
        let (a, b) = (w[0], w[1]);
        let (from, to) = (at(a + Duration::seconds(90)), at(b - Duration::seconds(30)));
        let inside = &level[level.partition_point(|s| s.0 < a)..level.partition_point(|s| s.0 <= b)];
        let top = inside.iter().map(|s| s.1).fold(from, f64::max);
        if !(to > from || (top >= 99.0 && to >= from)) {
            continue;
        }
        match sessions.last_mut() {
            Some(s) if a - s.1 < Duration::minutes(10) => s.1 = b,
            _ => sessions.push((a, b)),
        }
    }
    let mut nights: BTreeMap<NaiveDate, (DateTime<Utc>, DateTime<Utc>)> = BTreeMap::new();
    for (a, b) in sessions {
        let hour = a.with_timezone(&tz).hour();
        let margin = Duration::hours(1);
        if (6..19).contains(&hour) || b - a < Duration::hours(3) || gap(a - margin, b + margin) {
            continue;
        }
        let night = nights.entry(date_of(tz, b)).or_insert((a, b));
        if b - a > night.1 - night.0 {
            *night = (a, b);
        }
    }
    nights
        .into_values()
        .map(|(start, end)| NewSpan {
            kind: "sleep".into(),
            label: "main".into(),
            start,
            end,
            external_id: start.timestamp().to_string(),
        })
        .collect()
}

async fn charging(
    reader: &Reader,
    c: &Charging,
    tz: Tz,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> Result<Vec<NewSpan>> {
    let level = reader.series(&c.level, from, to).await?;
    let changed = reader.series(&c.changed, from, to).await?;
    Ok(charging_nights(&level, &changed, tz))
}

/// Import local days `first..=last`. Without `apply` everything is rolled back after counting. `only` limits the
/// import to some metrics or span kinds (`sleep` for nights).
pub async fn import(
    pool: &PgPool,
    config: &Prometheus,
    tz: Tz,
    first: NaiveDate,
    last: NaiveDate,
    only: &[String],
    apply: bool,
) -> Result<String> {
    ensure!(first <= last, "--from is after --to");
    let (from, to) = (start_of(tz, first), start_of(tz, last + chrono::Days::new(1)).min(Utc::now()));
    let reader = Reader {
        http: reqwest::Client::builder().timeout(std::time::Duration::from_secs(300)).build()?,
        url: config.url.clone(),
    };
    let source = write::source_id(pool, SOURCE).await?;
    let wanted = |name: &str| only.is_empty() || only.iter().any(|o| o == name);
    let mut report = String::new();
    let mut tx = pool.begin().await?;
    for s in &config.series {
        match &s.mode {
            Mode::Reading { metric: key, .. } | Mode::DailyCounter { metric: key, .. } => {
                if !wanted(key) {
                    continue;
                }
                let (metric, unit) = write::metric(pool, key).await?;
                let rows = collapse(&reader.series(&s.query, from, to).await?);
                let mut samples = match &s.mode {
                    Mode::Reading { max_hold_hours, .. } => {
                        let hold = Duration::seconds((max_hold_hours * 3600.0).clamp(1.0, 86_399.0) as i64);
                        readings(&rows, None, to, hold)
                    }
                    Mode::DailyCounter { max_per_minute, .. } => increments(&rows, tz, *max_per_minute),
                    _ => unreachable!("matched above"),
                };
                for x in &mut samples {
                    x.value = convert(x.value, s.unit.as_deref().unwrap_or(&unit), &unit)?;
                }
                let changed = write::upsert_samples(&mut tx, tz, metric, source, &samples).await?;
                writeln!(report, "{key}: {} readings, {changed} new or changed", samples.len())?;
            }
            Mode::State { kind, labels } => {
                if !wanted(kind) {
                    continue;
                }
                let rows = collapse(&reader.series(&s.query, from, to).await?);
                let spans = stretches(&rows, None, to, kind, labels);
                let changed = write::upsert_spans(&mut tx, tz, source, &spans).await?;
                writeln!(report, "{kind}: {} stretches, {changed} new or changed", spans.len())?;
            }
            Mode::SleepSegment | Mode::Tap { .. } => bail!("{}: this mode has no Prometheus form", s.query),
        }
    }
    if let Some(c) = config.charging.as_ref().filter(|_| wanted("sleep")) {
        // Whole nights need the evening before the first day.
        let spans = charging(&reader, c, tz, from - Duration::hours(12), to).await?;
        let changed = write::upsert_spans(&mut tx, tz, source, &spans).await?;
        writeln!(report, "sleep: {} nights from charging, {changed} new or changed", spans.len())?;
    }
    if apply {
        sqlx::query("INSERT INTO import_run (importer, file_sha256, summary) VALUES ($1, '', $2)")
            .bind(SOURCE)
            .bind(serde_json::json!({ "from": first, "to": last, "report": report }))
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        report += "Saved. The affected days are being rebuilt.\n";
    } else {
        tx.rollback().await?;
        report += "Dry run: nothing was saved. Add --apply to keep it.\n";
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().to_utc()
    }

    #[test]
    fn gaps_end_a_value() {
        let a = t("2026-06-01T10:00:00-04:00");
        let m = |n| a + Duration::minutes(n);
        let rows = collapse(&[(m(0), 1.0), (m(1), 1.0), (m(2), 2.0), (m(60), 2.0)]);
        let states: Vec<&str> = rows.iter().map(|r| r.state.as_str()).collect();
        assert_eq!(states, ["1", "2", "unavailable", "2"]);
    }

    #[test]
    fn a_night_on_the_charger() {
        // Unplugged by day, plugged in 23:00 to 07:00 (short unplug at 02:00), scraped every 5 minutes.
        let start = t("2026-06-01T12:00:00-04:00");
        let (on, off) = (t("2026-06-01T23:00:00-04:00"), t("2026-06-02T07:00:00-04:00"));
        let (pause, resume) = (t("2026-06-02T02:00:00-04:00"), t("2026-06-02T02:04:00-04:00"));
        let mut level = Vec::new();
        let mut changed = Vec::new();
        let mut charge = 60.0;
        for n in 0..(24 * 12) {
            let now = start + Duration::minutes(5 * n);
            let plugged = now >= on && now < off;
            charge = if plugged { (charge + 1.0_f64).min(100.0) } else { charge - 0.2 };
            level.push((now, charge.round()));
            let turn = [start + Duration::hours(1), on, pause, resume, off].into_iter().rfind(|x| *x <= now);
            changed.push((now, turn.unwrap_or(start).timestamp() as f64));
        }
        changed.push((start + Duration::hours(24), (off + Duration::hours(3)).timestamp() as f64));
        let nights = charging_nights(&level, &changed, chrono_tz::America::New_York);
        assert_eq!(nights.len(), 1);
        assert_eq!((nights[0].start, nights[0].end), (on, off));
    }
}
