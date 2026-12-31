//! Odometer entry and what the readings say.
use super::{App, Failure};
use askama::Template;
use axum::{
    Form,
    extract::State,
    http::StatusCode,
    response::{Html, Redirect},
};
use chrono::{DateTime, NaiveDate, Utc};
use sandiego_core::{
    days::{date_of, start_of, touched},
    rollup::Sample,
    write,
};
use serde::Deserialize;

#[derive(Template)]
#[template(path = "miles.html")]
struct Page {
    current: Vec<(String, String)>,
    vehicles: Vec<Summary>,
    today: NaiveDate,
}

struct Summary {
    name: String,
    readings: Vec<(String, String)>,
    years: Vec<(i32, String)>,
}

/// 204006 as 204,006.
fn grouped(v: f64) -> String {
    let digits = format!("{v:.0}");
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

pub async fn show(State(app): State<App>) -> Result<Html<String>, Failure> {
    let mut vehicles = Vec::new();
    for v in app.vehicles.iter() {
        let readings: Vec<(DateTime<Utc>, f64)> = sqlx::query_as(
            "SELECT ts, value FROM sample s JOIN metric m ON m.id = s.metric_id WHERE m.key = $1 ORDER BY ts DESC LIMIT 5",
        )
        .bind(format!("odometer_{}", v.key))
        .fetch_all(&app.pool)
        .await?;
        let years: Vec<(i32, f64)> = sqlx::query_as(
            "SELECT extract(year FROM day)::int, sum(value) FROM daily d JOIN metric m ON m.id = d.metric_id
             WHERE m.key = $1 AND d.stat = 'sum' GROUP BY 1 ORDER BY 1 DESC",
        )
        .bind(format!("miles_{}", v.key))
        .fetch_all(&app.pool)
        .await?;
        vehicles.push(Summary {
            name: v.name.clone(),
            readings: readings.into_iter().map(|(t, m)| (date_of(app.tz, t).to_string(), grouped(m))).collect(),
            years: years.into_iter().map(|(y, m)| (y, grouped(m))).collect(),
        });
    }
    let current = app.vehicles.iter().filter(|v| v.current).map(|v| (v.key.clone(), v.name.clone())).collect();
    Ok(Html(Page { current, vehicles, today: date_of(app.tz, Utc::now()) }.render()?))
}

#[derive(Deserialize)]
pub struct NewReading {
    vehicle: String,
    miles: String,
    /// A past date counts from that day's start, like the spreadsheets; today counts from now.
    date: Option<NaiveDate>,
}

pub async fn add(State(app): State<App>, Form(f): Form<NewReading>) -> Result<Redirect, Failure> {
    let bad = |m: String| Failure::new(StatusCode::BAD_REQUEST, m);
    if !app.vehicles.iter().any(|v| v.key == f.vehicle) {
        return Err(bad("unknown vehicle".into()));
    }
    let miles: f64 =
        f.miles.replace([',', ' '], "").parse().map_err(|_| bad("that is not a number of miles".into()))?;
    let now = Utc::now();
    let ts = match f.date {
        Some(d) if d < date_of(app.tz, now) => start_of(app.tz, d),
        Some(d) if d > date_of(app.tz, now) => return Err(bad("that date is in the future".into())),
        _ => now,
    };
    let (metric, _) = write::metric(&app.pool, &format!("odometer_{}", f.vehicle)).await?;
    // A typing slip here would bend every day around it, so readings must fit between their neighbours.
    let (before, after): (Option<f64>, Option<f64>) = sqlx::query_as(
        "SELECT (SELECT max(value) FROM sample WHERE metric_id = $1 AND ts < $2),
                (SELECT min(value) FROM sample WHERE metric_id = $1 AND ts > $2)",
    )
    .bind(metric)
    .bind(ts)
    .fetch_one(&app.pool)
    .await?;
    if let Some(b) = before.filter(|b| miles < *b) {
        return Err(bad(format!("that is less than an earlier reading of {}", grouped(b))));
    }
    if let Some(a) = after.filter(|a| miles > *a) {
        return Err(bad(format!("that is more than a later reading of {}", grouped(a))));
    }
    if before.is_some_and(|b| miles - b > 20_000.0) {
        return Err(bad("that is over 20,000 miles more than the last reading; check the number".into()));
    }
    let source = write::source_id(&app.pool, "manual").await?;
    let mut tx = app.pool.begin().await?;
    write::upsert_samples(&mut tx, app.tz, metric, source, &[Sample { ts, width_s: None, value: miles }]).await?;
    write::mark_dirty(&mut tx, &touched(app.tz, ts, ts).into_iter().collect()).await?;
    tx.commit().await?;
    sandiego_sources::mileage::recompute(&app.pool, &app.vehicles, app.tz).await?;
    Ok(Redirect::to("/miles"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn thousands_are_grouped() {
        assert_eq!(["55", "30,115", "1,204,006"].map(String::from), [55.0, 30115.0, 1_204_006.0].map(super::grouped));
    }
}
