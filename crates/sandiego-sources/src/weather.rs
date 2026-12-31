//! Weather and air quality from Open-Meteo for wherever each day was mostly spent.
use crate::{Connector, Polled};
use anyhow::{Context, Result, bail};
use chrono::{DateTime, Days, Duration, NaiveDate, Utc};
use chrono_tz::Tz;
use sandiego_core::{
    config::Weather,
    days::{Day, date_of, touched},
    rollup::Sample,
    write,
};
use sqlx::PgPool;
use std::collections::{BTreeMap, HashMap};

const SOURCE: &str = "openmeteo";
/// The archive settles about five days back; until then the forecast service's past hours stand in.
const SETTLED: Days = Days::new(7);
/// Longest stretch asked for at once.
const LONGEST: usize = 366;
/// The air quality archive for the whole world starts here.
const AIR_SINCE: &str = "2022-08-01";

/// Service variable, metric, factor, and whether the value describes the hour before its time.
type Field = (&'static str, &'static str, f64, bool);
const WEATHER: &[Field] = &[
    ("temperature_2m", "weather_temperature", 1.0, false),
    ("relative_humidity_2m", "weather_humidity", 1.0, false),
    ("pressure_msl", "weather_pressure", 0.029_529_983, false),
    ("precipitation", "weather_rain", 1.0, true),
    ("cloud_cover", "weather_clouds", 1.0, false),
    ("sunshine_duration", "weather_sunshine", 1.0 / 3600.0, true),
    ("wind_speed_10m", "weather_wind", 1.0, false),
];
const AIR: &[Field] = &[
    ("uv_index", "weather_uv", 1.0, false),
    ("pm2_5", "weather_pm25", 1.0, false),
    ("us_aqi", "weather_air_quality", 1.0, false),
];

/// Tenths of a degree, so equal places compare equal.
type Cell = (i32, i32);

fn cell(lat: f64, lon: f64) -> Cell {
    ((lat * 10.0).round() as i32, (lon * 10.0).round() as i32)
}

pub struct WeatherConnector {
    config: Weather,
    tz: Tz,
    pool: PgPool,
    http: reqwest::Client,
}

impl WeatherConnector {
    pub fn new(config: Weather, tz: Tz, pool: PgPool) -> Result<Self> {
        let http = reqwest::Client::builder()
            .user_agent(concat!("sandiego/", env!("CARGO_PKG_VERSION")))
            .timeout(std::time::Duration::from_secs(60))
            .build()?;
        Ok(Self { config, tz, pool, http })
    }

    /// The area where most of each day was spent, for days with located visits.
    async fn cells(&self) -> Result<HashMap<NaiveDate, Cell>> {
        let visits: Vec<(DateTime<Utc>, DateTime<Utc>, f64, f64)> = sqlx::query_as(
            "SELECT start_ts, end_ts, (attrs->>'lat')::float8, (attrs->>'lon')::float8 FROM span
             WHERE kind = 'place' AND attrs ? 'lat' AND attrs ? 'lon'",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut time: HashMap<NaiveDate, HashMap<Cell, i64>> = HashMap::new();
        for (start, end, lat, lon) in visits {
            for date in touched(self.tz, start, end) {
                let day = Day::new(self.tz, date);
                let secs = (end.min(day.end) - start.max(day.start)).num_seconds();
                *time.entry(date).or_default().entry(cell(lat, lon)).or_default() += secs;
            }
        }
        Ok(time
            .into_iter()
            .filter_map(|(d, cells)| Some((d, cells.into_iter().max_by_key(|(c, s)| (*s, *c))?.0)))
            .collect())
    }

    async fn hours(&self, url: &str, fields: &[Field], at: Cell, from: NaiveDate, to: NaiveDate) -> Result<Hours> {
        let names: Vec<&str> = fields.iter().map(|f| f.0).collect();
        let query = [
            ("latitude", format!("{:.1}", f64::from(at.0) / 10.0)),
            ("longitude", format!("{:.1}", f64::from(at.1) / 10.0)),
            ("start_date", from.to_string()),
            ("end_date", to.to_string()),
            ("hourly", names.join(",")),
            ("timeformat", "unixtime".into()),
            ("temperature_unit", "fahrenheit".into()),
            ("wind_speed_unit", "mph".into()),
            ("precipitation_unit", "inch".into()),
        ];
        let response = self.http.get(url).query(&query).send().await?;
        if !response.status().is_success() {
            bail!("Open-Meteo answered {}: {}", response.status(), response.text().await.unwrap_or_default());
        }
        let body: serde_json::Value = response.json().await?;
        let mut out = Hours::new();
        let times: Vec<i64> =
            serde_json::from_value(body["hourly"]["time"].clone()).context("no hours in the answer")?;
        for (name, metric, factor, before) in fields {
            let values: Vec<Option<f64>> = serde_json::from_value(body["hourly"][*name].clone()).unwrap_or_default();
            let rows = times.iter().zip(values).filter_map(|(t, v)| {
                let ts = DateTime::from_timestamp(*t, 0)? - Duration::hours(i64::from(*before));
                Some(Sample { ts, width_s: Some(3600), value: v? * factor })
            });
            out.entry(metric).or_default().extend(rows);
        }
        Ok(out)
    }

    /// Fetch and store consecutive days in one area.
    async fn stretch(&self, days: &[NaiveDate], at: Cell, settled: bool, now: DateTime<Utc>) -> Result<usize> {
        let (first, last) = (days[0], days[days.len() - 1]);
        let window = (Day::new(self.tz, first).start, Day::new(self.tz, last).end.min(now));
        // The services count in UTC days, so ask for one more on either side and keep the local days.
        let (from, to) = (first - Days::new(1), last + Days::new(1));
        let weather = if settled {
            "https://archive-api.open-meteo.com/v1/archive"
        } else {
            "https://api.open-meteo.com/v1/forecast"
        };
        let mut found = self.hours(weather, WEATHER, at, from, to).await?;
        let air_since: NaiveDate = AIR_SINCE.parse()?;
        if last >= air_since {
            let air = "https://air-quality-api.open-meteo.com/v1/air-quality";
            found.extend(self.hours(air, AIR, at, from.max(air_since), to).await?);
        }
        let source = write::source_id(&self.pool, SOURCE).await?;
        let mut tx = self.pool.begin().await?;
        let mut changed = 0;
        for (key, mut rows) in found {
            rows.retain(|r| r.ts >= window.0 && r.ts + Duration::hours(1) <= window.1);
            let (metric, _) = write::metric(&self.pool, key).await?;
            changed += write::upsert_samples(&mut tx, self.tz, metric, source, &rows).await?;
        }
        sqlx::query(
            "INSERT INTO weather_day SELECT unnest($1::date[]), $2, $3, $4
             ON CONFLICT (day) DO UPDATE SET lat = excluded.lat, lon = excluded.lon, final = excluded.final",
        )
        .bind(days)
        .bind(at.0 as f32 / 10.0)
        .bind(at.1 as f32 / 10.0)
        .bind(settled)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(changed)
    }
}

type Hours = BTreeMap<&'static str, Vec<Sample>>;

/// Consecutive days in the same area and of the same kind, ready to ask for together.
fn stretches(todo: &[(NaiveDate, Cell, bool)]) -> Vec<(Vec<NaiveDate>, Cell, bool)> {
    let mut out: Vec<(Vec<NaiveDate>, Cell, bool)> = Vec::new();
    for (day, at, settled) in todo {
        match out.last_mut() {
            Some((days, a, s))
                if a == at
                    && s == settled
                    && days.len() < LONGEST
                    && days.last().and_then(|d| d.succ_opt()) == Some(*day) =>
            {
                days.push(*day);
            }
            _ => out.push((vec![*day], *at, *settled)),
        }
    }
    out
}

impl Connector for WeatherConnector {
    fn name(&self) -> &'static str {
        "weather"
    }
    fn interval(&self) -> std::time::Duration {
        std::time::Duration::from_secs(6 * 3600)
    }

    async fn poll(&mut self) -> Result<Polled> {
        let now = Utc::now();
        let today = date_of(self.tz, now);
        let known = self.cells().await?;
        let home = cell(self.config.latitude, self.config.longitude);
        let have: HashMap<NaiveDate, (Cell, bool)> =
            sqlx::query_as::<_, (NaiveDate, f32, f32, bool)>("SELECT day, lat, lon, final FROM weather_day")
                .fetch_all(&self.pool)
                .await?
                .into_iter()
                .map(|(d, lat, lon, f)| (d, (cell(lat.into(), lon.into()), f)))
                .collect();
        let todo: Vec<(NaiveDate, Cell, bool)> = self
            .config
            .since
            .iter_days()
            .take_while(|d| *d <= today)
            .map(|d| (d, known.get(&d).copied().unwrap_or(home), d <= today - SETTLED))
            .filter(|(d, at, _)| have.get(d) != Some(&(*at, true)))
            .collect();
        let mut out = Polled { changed: 0, newest: Some(now), warnings: Vec::new(), feeds: Vec::new() };
        for (days, at, settled) in stretches(&todo) {
            // Each stretch is saved on its own, so an interruption costs little.
            out.changed += self.stretch(&days, at, settled, now).await?;
            tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn days_are_asked_for_in_stretches() {
        let d = |s: &str| s.parse::<NaiveDate>().unwrap();
        let (home, away) = (cell(40.04, -75.0), cell(41.26, -75.0));
        assert_eq!((home, away), ((400, -750), (413, -750)));
        let out = stretches(&[
            (d("2026-01-01"), home, true),
            (d("2026-01-02"), home, true),
            (d("2026-01-03"), away, true),
            (d("2026-01-05"), away, true),
            (d("2026-01-06"), away, false),
        ]);
        assert_eq!(out.iter().map(|s| s.0.len()).collect::<Vec<_>>(), [2, 1, 1, 1]);
    }
}
