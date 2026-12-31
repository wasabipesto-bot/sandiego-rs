//! Google Fit from Takeout: the merged streams in `Takeout/Fit/All Data`, which reach back further than any other
//! source. Only data before `until` is used, since later data is a copy of what a wearable reported directly.
use crate::finish;
use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use sandiego_core::{
    rollup::Sample,
    write::{self, NewSpan},
};
use serde::Deserialize;
use sqlx::PgPool;
use std::{collections::BTreeMap, fmt::Write, fs::File, io::BufReader, path::Path};

const SOURCE: &str = "google_takeout";
const POUNDS_PER_KG: f64 = 2.204_622_621_8;

#[derive(Deserialize)]
struct Stream {
    #[serde(rename = "Data Points")]
    points: Vec<Point>,
}

/// Only what is needed: the files run to 200 MB, and everything else is skipped while reading.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Point {
    start_time_nanos: i64,
    end_time_nanos: i64,
    fit_value: Vec<FitValue>,
}

#[derive(Deserialize)]
struct FitValue {
    value: Number,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Number {
    int_val: Option<i64>,
    fp_val: Option<f64>,
}

struct Reading {
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    value: f64,
}

fn read(folder: &Path, name: &str, until: DateTime<Utc>) -> Result<Vec<Reading>> {
    let mut paths = std::fs::read_dir(folder).with_context(|| format!("reading {}", folder.display()))?;
    let path = paths.find_map(|p| {
        let p = p.ok()?.path();
        p.file_name()?.to_str()?.ends_with(name).then_some(p)
    });
    let Some(path) = path else { bail!("no file ending in {name} in {}", folder.display()) };
    let stream: Stream = serde_json::from_reader(BufReader::with_capacity(1 << 20, File::open(&path)?))
        .with_context(|| format!("reading {}", path.display()))?;
    let mut out: Vec<Reading> = stream
        .points
        .into_iter()
        .filter_map(|p| {
            let v = &p.fit_value.first()?.value;
            Some(Reading {
                start: DateTime::from_timestamp_nanos(p.start_time_nanos),
                end: DateTime::from_timestamp_nanos(p.end_time_nanos),
                value: v.fp_val.or(v.int_val.map(|n| n as f64))?,
            })
        })
        .filter(|r| r.end <= until && r.end >= r.start)
        .collect();
    out.sort_by_key(|r| (r.start, r.end));
    Ok(out)
}

/// Google's numbers for activities worth keeping; the rest are "unknown", "tilting" and one-off sports.
fn activity(code: f64) -> Option<&'static str> {
    Some(match code as i64 {
        0 => "vehicle",
        1 => "cycling",
        2 | 7 | 93..=95 => "walking",
        3 => "still",
        8 | 56..=58 => "running",
        _ => return None,
    })
}

pub async fn import(pool: &PgPool, folder: &Path, tz: Tz, until: DateTime<Utc>, apply: bool) -> Result<String> {
    let source = write::source_id(pool, SOURCE).await?;
    let mut report = String::new();
    let mut tx = pool.begin().await?;

    let steps: BTreeMap<DateTime<Utc>, Sample> = read(folder, "gms_estimated_steps.json", until)?
        .iter()
        .map(|r| {
            let width = (r.end - r.start).num_seconds().clamp(1, 86_399) as i32;
            (r.start, Sample { ts: r.start, width_s: Some(width), value: r.value })
        })
        .collect();
    let (metric, _) = write::metric(pool, "steps").await?;
    let rows: Vec<Sample> = steps.into_values().collect();
    let changed = write::upsert_samples(&mut tx, tz, metric, source, &rows).await?;
    writeln!(report, "steps: {} readings, {changed} new or changed", rows.len())?;
    drop(rows);

    let beats: Vec<(DateTime<Utc>, f64)> =
        read(folder, "gms_merge_heart_rate_bpm.json", until)?.iter().map(|r| (r.start, r.value)).collect();
    let rows = crate::oura::thin(&beats);
    let (metric, _) = write::metric(pool, "heart_rate").await?;
    let changed = write::upsert_samples(&mut tx, tz, metric, source, &rows).await?;
    writeln!(report, "heart_rate: {} minutes, {changed} new or changed", rows.len())?;

    let weights: BTreeMap<DateTime<Utc>, Sample> = read(folder, "gms_merge_weight.json", DateTime::<Utc>::MAX_UTC)?
        .iter()
        .map(|r| (r.start, Sample { ts: r.start, width_s: None, value: r.value * POUNDS_PER_KG }))
        .collect();
    let (metric, _) = write::metric(pool, "weight").await?;
    let rows: Vec<Sample> = weights.into_values().collect();
    let changed = write::upsert_samples(&mut tx, tz, metric, source, &rows).await?;
    writeln!(report, "weight: {} readings, {changed} new or changed", rows.len())?;

    let spans: Vec<NewSpan> = read(folder, "gms_merge_activity_segments.json", until)?
        .iter()
        .filter_map(|r| {
            Some(NewSpan {
                kind: "activity".into(),
                label: activity(r.value)?.into(),
                start: r.start,
                end: r.end,
                external_id: r.start.timestamp_millis().to_string(),
            })
        })
        .collect();
    let changed = write::upsert_spans(&mut tx, tz, source, &spans).await?;
    writeln!(report, "activity: {} stretches, {changed} new or changed", spans.len())?;
    finish(tx, "google-fit", "", &mut report, apply).await?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_merged_format() {
        let folder = std::env::temp_dir().join(format!("sandiego-fit-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let body = r#"{"Data Source": "x", "Data Points": [
            {"fitValue": [{"value": {"intVal": 12}}], "originDataSourceId": "", "endTimeNanos": 1600000060000000000,
             "dataTypeName": "x", "startTimeNanos": 1600000000000000000, "modifiedTimeMillis": 1, "rawTimestampNanos": 0},
            {"fitValue": [{"value": {"fpVal": 54.5}}], "endTimeNanos": 1700000000000000000,
             "startTimeNanos": 1700000000000000000}]}"#;
        std::fs::write(folder.join("derived_gms_estimated_steps.json"), body).unwrap();
        let until = DateTime::from_timestamp(1_650_000_000, 0).unwrap();
        let rows = read(&folder, "gms_estimated_steps.json", until).unwrap();
        std::fs::remove_dir_all(&folder).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].value, (rows[0].end - rows[0].start).num_seconds()), (12.0, 60));
    }
}
