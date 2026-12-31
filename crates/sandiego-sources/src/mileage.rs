//! Odometer readings, and miles per day worked out from them.
use crate::{finish, sha256};
use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, NaiveDate, Utc};
use chrono_tz::Tz;
use sandiego_core::{
    config::Vehicle,
    days::{Day, date_of, start_of, touched},
    rollup::{Sample, WHOLE_DAY},
    write,
};
use sqlx::{PgConnection, PgPool};
use std::{collections::BTreeMap, fmt::Write, path::Path, time::Duration};
use tokio::sync::watch;

/// Turns hours in a vehicle into rough miles, only to compare days with each other.
const MILES_PER_HOUR: f64 = 30.0;

pub type Reading = (DateTime<Utc>, f64);
type Miles = BTreeMap<NaiveDate, f64>;

/// `Date,Mileage` with dates like 6/23/2019 and numbers like "132,829". A reading counts from the start of its day.
fn parse(text: &str, tz: Tz) -> Result<Vec<Reading>> {
    let mut out: Vec<Reading> = Vec::new();
    for (n, line) in text.lines().enumerate().skip(1).filter(|(_, l)| !l.trim().trim_matches(',').is_empty()) {
        let (date, miles) = line.split_once(',').with_context(|| format!("line {}: no comma", n + 1))?;
        let date = NaiveDate::parse_from_str(date.trim(), "%m/%d/%Y")
            .or_else(|_| date.trim().parse())
            .with_context(|| format!("line {}: unreadable date", n + 1))?;
        let digits: String = miles.chars().filter(|c| c.is_ascii_digit() || *c == '.').collect();
        out.push((start_of(tz, date), digits.parse().with_context(|| format!("line {}: unreadable miles", n + 1))?));
    }
    out.sort_by_key(|r| r.0);
    for w in out.windows(2) {
        ensure!(w[0].0 != w[1].0, "two readings on {}", date_of(tz, w[0].0));
        ensure!(w[1].1 >= w[0].1, "the odometer goes backwards on {}", date_of(tz, w[1].0));
    }
    Ok(out)
}

pub async fn import(
    pool: &PgPool,
    file: &Path,
    vehicle: &str,
    vehicles: &[Vehicle],
    tz: Tz,
    apply: bool,
) -> Result<String> {
    if !vehicles.iter().any(|v| v.key == vehicle) {
        bail!("no [[vehicle]] with the key {vehicle:?} in the config");
    }
    let bytes = std::fs::read(file).with_context(|| format!("reading {}", file.display()))?;
    let readings = parse(std::str::from_utf8(&bytes)?, tz)?;
    let (Some(first), Some(last)) = (readings.first(), readings.last()) else { bail!("no readings in the file") };
    let mut report = String::new();
    writeln!(
        report,
        "{vehicle}: {} readings, {} to {}, {:.0} miles",
        readings.len(),
        date_of(tz, first.0),
        date_of(tz, last.0),
        last.1 - first.1
    )?;
    let (metric, _) = write::metric(pool, &format!("odometer_{vehicle}")).await?;
    let source = write::source_id(pool, "manual").await?;
    let rows: Vec<Sample> =
        readings.iter().map(|(ts, value)| Sample { ts: *ts, width_s: None, value: *value }).collect();
    let mut tx = pool.begin().await?;
    let changed = write::upsert_samples(&mut tx, tz, metric, source, &rows).await?;
    writeln!(report, "{changed} new or changed")?;
    finish(tx, "odometer", &sha256(&bytes), &mut report, apply).await?;
    Ok(report)
}

/// How much each day should count towards an interval, before scaling to its true total.
struct Driving {
    /// Miles by location, where Timeline knows them.
    miles: Miles,
    /// Hours in a vehicle, from phones.
    hours: Miles,
    /// Miles of other vehicles known day by day; that driving was not in this one.
    elsewhere: Miles,
}

impl Driving {
    /// One weight per day from the best evidence covering at least half of the days, or `None`.
    /// Days without evidence get the average of the rest.
    fn weights(&self, days: &[NaiveDate]) -> Option<Vec<f64>> {
        [(&self.miles, 1.0), (&self.hours, MILES_PER_HOUR)].into_iter().find_map(|(known, factor)| {
            let found: Vec<Option<f64>> = days
                .iter()
                .map(|d| Some((known.get(d)? * factor - self.elsewhere.get(d).unwrap_or(&0.0)).max(0.0)))
                .collect();
            let have: Vec<f64> = found.iter().flatten().copied().collect();
            if have.len() * 2 < days.len() || have.iter().sum::<f64>() <= 0.0 {
                return None;
            }
            let mean = have.iter().sum::<f64>() / have.len() as f64;
            Some(found.into_iter().map(|w| w.unwrap_or(mean)).collect())
        })
    }
}

/// Miles per day between readings. Every interval adds up exactly to the difference of its readings.
fn spread(readings: &[Reading], driving: &Driving, tz: Tz) -> Miles {
    let mut out = Miles::new();
    for w in readings.windows(2) {
        let ((from, a), (to, b)) = (w[0], w[1]);
        let days = touched(tz, from, to);
        // Part of a first or last day counts only for its hours inside the interval.
        let share: Vec<f64> = days
            .iter()
            .map(|d| {
                let day = Day::new(tz, *d);
                (to.min(day.end) - from.max(day.start)).as_seconds_f64() / (day.end - day.start).as_seconds_f64()
            })
            .collect();
        let weights = driving.weights(&days).unwrap_or_else(|| vec![1.0; days.len()]);
        let mut parts: Vec<f64> = weights.iter().zip(&share).map(|(w, s)| w * s).collect();
        if parts.iter().sum::<f64>() <= 0.0 {
            parts = share;
        }
        let total: f64 = parts.iter().sum();
        for (d, p) in days.iter().zip(parts) {
            *out.entry(*d).or_default() += (b - a) * p / total;
        }
    }
    out
}

/// Days after the last reading, from driving evidence scaled by how it compared with the odometer lately.
fn estimate(readings: &[Reading], driving: &Driving, tz: Tz, today: NaiveDate) -> Miles {
    let Some((last, _)) = readings.last() else { return Miles::new() };
    let days: Vec<NaiveDate> = date_of(tz, *last).iter_days().take_while(|d| *d < today).collect();
    let scale = readings.windows(2).next_back().and_then(|w| {
        let days = touched(tz, w[0].0, w[1].0);
        let sum: f64 = driving.weights(&days)?.iter().sum();
        (sum > 0.0).then(|| ((w[1].1 - w[0].1) / sum).clamp(0.3, 3.0))
    });
    let Some(scale) = scale else { return Miles::new() };
    let evidence = if days.iter().any(|d| driving.miles.contains_key(d)) {
        (&driving.miles, 1.0)
    } else {
        (&driving.hours, MILES_PER_HOUR)
    };
    days.into_iter().filter_map(|d| Some((d, evidence.0.get(&d)? * evidence.1 * scale))).collect()
}

async fn daily(tx: &mut PgConnection, key: &str) -> Result<Miles> {
    Ok(sqlx::query_as(
        "SELECT day, value FROM daily d JOIN metric m ON m.id = d.metric_id WHERE m.key = $1 AND stat = m.daily_stats[1]",
    )
    .bind(key)
    .fetch_all(tx)
    .await?
    .into_iter()
    .collect())
}

/// Recompute `miles_*` for every vehicle. Unchanged days cost nothing.
pub async fn recompute(pool: &PgPool, vehicles: &[Vehicle], tz: Tz) -> Result<usize> {
    let (between, after) = (write::source_id(pool, "odometer").await?, write::source_id(pool, "estimated").await?);
    let mut tx = pool.begin().await?;
    let mut readings: Vec<(&Vehicle, Vec<Reading>)> = Vec::new();
    for v in vehicles {
        let rows = sqlx::query_as(
            "SELECT ts, value FROM sample s JOIN metric m ON m.id = s.metric_id WHERE m.key = $1 ORDER BY ts",
        )
        .bind(format!("odometer_{}", v.key))
        .fetch_all(&mut *tx)
        .await?;
        readings.push((v, rows));
    }
    let (miles, hours) = (daily(&mut tx, "drive_distance").await?, daily(&mut tx, "activity_vehicle").await?);
    // A vehicle read every day needs no guessing, and tells the others what was not theirs.
    let mut by_day: Vec<(&str, Miles)> = Vec::new();
    for (v, r) in &readings {
        let daily: Vec<&[Reading]> = r.windows(2).filter(|w| (w[1].0 - w[0].0).num_hours() <= 25).collect();
        by_day.push((&v.key, daily.iter().map(|w| (date_of(tz, w[0].0), w[1].1 - w[0].1)).collect()));
    }
    let mut changed = 0;
    for (v, r) in &readings {
        let mut elsewhere = Miles::new();
        for (d, m) in by_day.iter().filter(|(k, _)| *k != v.key).flat_map(|(_, m)| m) {
            *elsewhere.entry(*d).or_default() += m;
        }
        let driving = Driving { miles: miles.clone(), hours: hours.clone(), elsewhere };
        let known = spread(r, &driving, tz);
        let guessed = if v.current { estimate(r, &driving, tz, date_of(tz, Utc::now())) } else { Miles::new() };
        let (metric, _) = write::metric(pool, &format!("miles_{}", v.key)).await?;
        for (source, days) in [(between, known), (after, guessed)] {
            let rows: Vec<Sample> = days
                .into_iter()
                // Rounding far below a foot keeps repeated runs identical.
                .map(|(d, m)| Sample { ts: start_of(tz, d), width_s: Some(WHOLE_DAY), value: (m * 1e6).round() / 1e6 })
                .collect();
            changed += write::replace_samples(&mut tx, tz, metric, source, DateTime::UNIX_EPOCH, &rows).await?;
        }
    }
    tx.commit().await?;
    Ok(changed)
}

/// New readings or driving data show up in the miles within a quarter of an hour.
pub async fn run(pool: PgPool, vehicles: Vec<Vehicle>, tz: Tz, mut stop: watch::Receiver<bool>) {
    loop {
        match recompute(&pool, &vehicles, tz).await {
            Ok(0) => {}
            Ok(changed) => tracing::info!(changed, "daily miles updated"),
            Err(e) => tracing::warn!("daily miles: {e:#}"),
        }
        tokio::select! {
            () = tokio::time::sleep(Duration::from_secs(900)) => {}
            _ = stop.changed() => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono_tz::America::New_York as TZ;

    fn d(s: &str) -> NaiveDate {
        s.parse().unwrap()
    }
    fn at(s: &str) -> DateTime<Utc> {
        start_of(TZ, d(s))
    }
    fn nothing() -> Driving {
        Driving { miles: Miles::new(), hours: Miles::new(), elsewhere: Miles::new() }
    }

    #[test]
    fn reads_the_spreadsheet() {
        let r = parse("Date,Mileage\r\n1/3/2019,\"130,129\"\r\n2/4/2019,\"130,500\"\r\n", TZ).unwrap();
        assert_eq!(r, [(at("2019-01-03"), 130_129.0), (at("2019-02-04"), 130_500.0)]);
        assert!(parse("Date,Mileage\n1/3/2019,200\n1/4/2019,100\n", TZ).is_err());
    }

    #[test]
    fn miles_follow_the_driving_and_add_up() {
        let readings = [(at("2026-06-01"), 1000.0), (at("2026-06-05"), 1100.0)];
        let even = spread(&readings, &nothing(), TZ);
        assert_eq!(even.values().copied().collect::<Vec<_>>(), [25.0; 4]);

        let mut driving = nothing();
        driving.miles = [("2026-06-01", 30.0), ("2026-06-02", 0.0), ("2026-06-03", 50.0), ("2026-06-04", 0.0)]
            .map(|(k, v)| (d(k), v))
            .into();
        // 40 of the 50 miles on the 3rd were in the work truck.
        driving.elsewhere.insert(d("2026-06-03"), 40.0);
        let out = spread(&readings, &driving, TZ);
        assert_eq!(out.values().map(|v| v.round()).collect::<Vec<_>>(), [75.0, 0.0, 25.0, 0.0]);
        assert!((out.values().sum::<f64>() - 100.0).abs() < 1e-9);
    }

    #[test]
    fn a_reading_at_noon_splits_the_day() {
        let noon = at("2026-06-02") + chrono::Duration::hours(12);
        let out = spread(&[(at("2026-06-01"), 0.0), (noon, 30.0), (at("2026-06-03"), 40.0)], &nothing(), TZ);
        assert_eq!(out.values().map(|v| v.round()).collect::<Vec<_>>(), [20.0, 20.0]);
    }

    #[test]
    fn estimates_use_the_latest_scale() {
        let mut driving = nothing();
        driving.miles =
            [("2026-06-01", 10.0), ("2026-06-02", 10.0), ("2026-06-03", 5.0)].map(|(k, v)| (d(k), v)).into();
        let readings = [(at("2026-06-01"), 0.0), (at("2026-06-03"), 22.0)];
        let out = estimate(&readings, &driving, TZ, d("2026-06-05"));
        assert_eq!(out, Miles::from([(d("2026-06-03"), 5.5)]));
    }
}
