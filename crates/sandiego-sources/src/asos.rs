//! Past readings of airport weather stations, from Iowa State University's public archive. For outdoor temperature and
//! humidity from before they were collected here. Import only.
use crate::{
    finish,
    homeassistant::{Row, readings},
};
use anyhow::{Context, Result, ensure};
use chrono::{Datelike, Days, Duration, NaiveDate, NaiveDateTime, Utc};
use chrono_tz::Tz;
use sandiego_core::{days::start_of, write};
use sqlx::PgPool;
use std::fmt::Write;

const SOURCE: &str = "asos";
const ARCHIVE: &str = "https://mesonet.agron.iastate.edu/cgi-bin/request/asos.py";
/// Stations report hourly. A reading stands in for a couple of missed ones, no more.
const HOLD: Duration = Duration::hours(3);
/// Archive column and metric, in the metric's own unit.
const FIELDS: [(&str, &str); 2] = [("tmpf", "outdoor_temperature"), ("relh", "outdoor_humidity")];

/// `station,valid,tmpf,relh` with times in UTC and empty fields for missing values.
fn parse(text: &str) -> Result<[Vec<Row>; 2]> {
    let mut lines = text.lines();
    let header = lines.next().unwrap_or_default();
    ensure!(header == "station,valid,tmpf,relh", "unexpected answer from the archive: {header:.80}");
    let mut out = [Vec::new(), Vec::new()];
    for line in lines.filter(|l| !l.is_empty()) {
        let fields: Vec<&str> = line.split(',').collect();
        ensure!(fields.len() == 4, "unexpected line: {line:.80}");
        let at = NaiveDateTime::parse_from_str(fields[1], "%Y-%m-%d %H:%M")?.and_utc();
        for (rows, value) in out.iter_mut().zip(&fields[2..]) {
            if !value.is_empty() {
                let state = (*value).to_string();
                rows.push(Row { state, last_changed: at, attributes: serde_json::Value::Null });
            }
        }
    }
    Ok(out)
}

async fn fetch(http: &reqwest::Client, station: &str, from: NaiveDate, to: NaiveDate) -> Result<String> {
    let number = |n: u32| n.to_string();
    let mut query = vec![
        ("station", station.to_string()),
        ("year1", from.year().to_string()),
        ("month1", number(from.month())),
        ("day1", number(from.day())),
        // The end date is not included.
        ("year2", to.year().to_string()),
        ("month2", number(to.month())),
        ("day2", number(to.day())),
        ("tz", "Etc/UTC".into()),
        ("format", "onlycomma".into()),
        ("latlon", "no".into()),
        ("missing", "empty".into()),
        // Routine hourly reports and the special ones in between.
        ("report_type", "3".into()),
        ("report_type", "4".into()),
    ];
    query.extend(FIELDS.map(|f| ("data", f.0.to_string())));
    let response = http.get(ARCHIVE).query(&query).send().await?.error_for_status()?;
    response.text().await.context("reading the archive's answer")
}

/// Import local days `first..=last`. These readings rank last, so they only show where nothing else covers a day.
pub async fn import(
    pool: &PgPool,
    station: &str,
    tz: Tz,
    first: NaiveDate,
    last: NaiveDate,
    apply: bool,
) -> Result<String> {
    ensure!(first <= last, "--from is after --to");
    let window = (start_of(tz, first), start_of(tz, last + Days::new(1)).min(Utc::now()));
    let http = reqwest::Client::builder()
        .user_agent(concat!("sandiego/", env!("CARGO_PKG_VERSION")))
        .timeout(std::time::Duration::from_secs(300))
        .build()?;
    let mut found = [Vec::new(), Vec::new()];
    let end = last + Days::new(2);
    let mut from = first;
    while from < end {
        let to = end.min(from + Days::new(366));
        for (all, part) in found.iter_mut().zip(parse(&fetch(&http, station, from, to).await?)?) {
            all.extend(part);
        }
        from = to;
        // A free service; go easy on it.
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }
    let source = write::source_id(pool, SOURCE).await?;
    let mut report = String::new();
    let mut tx = pool.begin().await?;
    for ((_, key), rows) in FIELDS.iter().zip(&found) {
        ensure!(!rows.is_empty(), "the archive has no {key} for station {station}");
        let (metric, _) = write::metric(pool, key).await?;
        let mut samples = readings(rows, None, window.1, HOLD);
        samples.retain(|s| s.ts >= window.0 && s.ts < window.1);
        let changed = write::upsert_samples(&mut tx, tz, metric, source, &samples).await?;
        writeln!(report, "{key}: {} readings, {changed} new or changed", samples.len())?;
    }
    finish(tx, SOURCE, "", &mut report, apply).await?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::DateTime;

    #[test]
    fn reads_the_archive_format() {
        let text = "station,valid,tmpf,relh\nXYZ,2026-06-01 00:53,73.00,84.34\nXYZ,2026-06-01 01:53,,87.24\nXYZ,2026-06-01 09:53,70.00,\n";
        let [temperature, humidity] = parse(text).unwrap();
        assert_eq!((temperature.len(), humidity.len()), (2, 2));
        let now: DateTime<Utc> = "2026-06-01T10:53:00Z".parse().unwrap();
        let out = readings(&temperature, None, now, HOLD);
        // Nine silent hours are not all 73 degrees.
        assert_eq!(
            out.iter().map(|s| (s.value, s.width_s)).collect::<Vec<_>>(),
            [(73.0, Some(10_800)), (70.0, Some(3600))]
        );
        assert!(parse("ERROR: unknown station").is_err());
    }
}
