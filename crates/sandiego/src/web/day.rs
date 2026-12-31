//! One day as horizontal bands: sleep, places, activity, heart rate and steps.
use super::{App, Failure};
use askama::Template;
use axum::{
    extract::{Path, State},
    response::{Html, Redirect},
};
use chrono::{DateTime, Days, NaiveDate, Timelike, Utc};
use sandiego_core::days::{Day, date_of};
use std::{collections::BTreeMap, fmt::Write};

const LEFT: f64 = 84.0;
const WIDE: f64 = 900.0;
const BAND: f64 = 30.0;

#[derive(Template)]
#[template(path = "day.html")]
struct Page {
    title: String,
    before: NaiveDate,
    after: Option<NaiveDate>,
    /// Built here from numbers and escaped labels.
    svg: String,
    places: Vec<(String, String, String)>,
    artists: Vec<(String, String)>,
    notes: Vec<(String, String)>,
}

struct Piece {
    label: String,
    from: f64,
    to: f64,
    about: String,
}

pub async fn latest(State(app): State<App>) -> Redirect {
    Redirect::to(&format!("/day/{}", date_of(app.tz, Utc::now())))
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// Fixed colours for what appears every day; anything else keeps one colour per name. All carry white text.
fn colour(label: &str) -> &'static str {
    match label {
        "deep" => "#34507a",
        "light" => "#5a7fae",
        "rem" => "#7a5ca0",
        "awake" => "#a8643a",
        "asleep" | "nap" => "#4a5f8a",
        "Home" => "#3d7a55",
        "Work" => "#4b6ea8",
        "Elsewhere" | "Away" | "other" => "#76716a",
        "still" => "#76716a",
        "walking" => "#3d7a55",
        "running" => "#a8643a",
        "vehicle" => "#7a5ca0",
        "cycling" => "#2f7a80",
        "music" => "#94476b",
        _ => {
            const OTHERS: [&str; 6] = ["#8a5a2b", "#2f7a80", "#94476b", "#5f6b2c", "#6a4f9a", "#9a4a3c"];
            OTHERS[label.bytes().fold(7usize, |h, b| h.wrapping_mul(31).wrapping_add(b.into())) % OTHERS.len()]
        }
    }
}

struct Drawing {
    out: String,
    y: f64,
}

impl Drawing {
    fn name(&mut self, name: &str, height: f64) {
        let y = self.y + height / 2.0 + 4.0;
        _ = write!(self.out, r#"<text x="0" y="{y:.1}">{name}</text>"#);
    }

    fn band(&mut self, name: &str, pieces: &[Piece]) {
        if pieces.is_empty() {
            return;
        }
        self.name(name, BAND);
        for p in pieces {
            let (x, w) = (LEFT + p.from * WIDE, ((p.to - p.from) * WIDE).max(1.0));
            let (y, label, about) = (self.y, escape(&p.label), escape(&p.about));
            _ = write!(
                self.out,
                r#"<g><title>{label}, {about}</title><rect x="{x:.1}" y="{y:.1}" width="{w:.1}" height="{BAND}" fill="{}"/>"#,
                colour(&p.label)
            );
            if w > p.label.chars().count() as f64 * 7.0 + 8.0 {
                _ = write!(self.out, r#"<text class="in" x="{:.1}" y="{:.1}">{label}</text>"#, x + 4.0, y + 19.0);
            }
            self.out.push_str("</g>");
        }
        self.y += BAND + 12.0;
    }

    fn line(&mut self, name: &str, points: &[(f64, f64)]) {
        if points.len() < 2 {
            return;
        }
        let height = 80.0;
        self.name(name, height);
        let lo = (points.iter().map(|p| p.1).fold(f64::MAX, f64::min) / 10.0).floor() * 10.0;
        let hi = (points.iter().map(|p| p.1).fold(f64::MIN, f64::max) / 10.0).ceil() * 10.0;
        let (y0, range) = (self.y, (hi - lo).max(1.0));
        let mut path = String::new();
        let mut last = f64::MIN;
        for (x, v) in points {
            // Half an hour without a reading breaks the line instead of drawing through the gap.
            let step = if x - last > 0.5 / 24.0 { 'M' } else { 'L' };
            _ = write!(path, "{step}{:.1} {:.1}", LEFT + x * WIDE, y0 + height - (v - lo) / range * height);
            last = *x;
        }
        _ = write!(self.out, r#"<path class="beat" d="{path}"/>"#);
        let edge = LEFT - 6.0;
        for (v, y) in [(hi, y0 + 10.0), (lo, y0 + height)] {
            _ = write!(self.out, r#"<text class="axis" text-anchor="end" x="{edge}" y="{y:.1}">{v:.0}</text>"#);
        }
        self.y += height + 14.0;
    }

    fn bars(&mut self, name: &str, quarters: &BTreeMap<u32, f64>) {
        let most = quarters.values().copied().fold(0.0, f64::max);
        if most <= 0.0 {
            return;
        }
        let height = 60.0;
        self.name(name, height);
        for (q, v) in quarters {
            let h = v / most * height;
            _ = write!(
                self.out,
                r#"<rect class="steps" x="{:.1}" y="{:.1}" width="{:.1}" height="{h:.1}"><title>{v:.0} steps from {:02}:{:02}</title></rect>"#,
                LEFT + f64::from(*q) / 96.0 * WIDE,
                self.y + height - h,
                WIDE / 96.0 - 1.0,
                q / 4,
                q % 4 * 15
            );
        }
        let (edge, y) = (LEFT - 6.0, self.y + 10.0);
        _ = write!(self.out, r#"<text class="axis" text-anchor="end" x="{edge}" y="{y:.1}">{most:.0}</text>"#);
        self.y += height + 14.0;
    }
}

pub async fn show(State(app): State<App>, Path(date): Path<NaiveDate>) -> Result<Html<String>, Failure> {
    let day = Day::new(app.tz, date);
    let whole = (day.end - day.start).as_seconds_f64();
    let part = |t: DateTime<Utc>| ((t - day.start).as_seconds_f64() / whole).clamp(0.0, 1.0);
    let clock = |t: DateTime<Utc>| t.with_timezone(&app.tz).format("%-I:%M %p").to_string();

    // One source per kind, chosen much like the daily numbers. Timeline comes first: it is the one that knows about journeys.
    let rows: Vec<(String, String, DateTime<Utc>, DateTime<Utc>, i16, i16)> = sqlx::query_as(
        "SELECT s.kind, s.label, s.start_ts, s.end_ts, s.source_id,
                CASE WHEN x.key = 'google_timeline' THEN 0::smallint ELSE coalesce((SELECT min(ms.priority) FROM metric_source ms JOIN metric m ON m.id = ms.metric_id
                          WHERE m.span_kind = s.kind AND ms.source_id = s.source_id), 99::smallint) END
         FROM span s JOIN source x ON x.id = s.source_id WHERE s.kind IN ('sleep', 'sleep_stage', 'place', 'activity')
             AND s.end_ts > $1 AND s.start_ts < $2 AND s.start_ts > $1 - interval '40 days' ORDER BY s.start_ts",
    )
    .bind(day.start)
    .bind(day.end)
    .fetch_all(&app.pool)
    .await?;
    let mut covered: BTreeMap<(&str, i16, i16), f64> = BTreeMap::new();
    for (kind, _, a, b, source, rank) in &rows {
        *covered.entry((kind, *rank, *source)).or_default() += part(*b) - part(*a);
    }
    let chosen = |kind: &str| {
        let mine = covered.iter().filter(|((k, _, _), _)| *k == kind);
        let most = mine.clone().map(|(_, c)| *c).fold(0.0, f64::max);
        mine.into_iter().find(|(_, c)| **c * 2.0 >= most).map(|((_, _, s), _)| *s)
    };
    let pieces = |kind: &str| -> Vec<Piece> {
        let source = chosen(kind);
        rows.iter()
            .filter(|r| r.0 == kind && Some(r.4) == source)
            .map(|r| Piece {
                label: if r.1 == "main" { "asleep".into() } else { r.1.clone() },
                from: part(r.2),
                to: part(r.3),
                about: format!("{} to {}", clock(r.2), clock(r.3)),
            })
            .collect()
    };

    let values: Vec<(String, DateTime<Utc>, f64)> = sqlx::query_as(
        "SELECT m.key, i.ts, i.value FROM intraday_5m i JOIN metric m ON m.id = i.metric_id
         WHERE m.key IN ('heart_rate', 'steps') AND i.ts >= $1 AND i.ts < $2 ORDER BY i.ts",
    )
    .bind(day.start)
    .bind(day.end)
    .fetch_all(&app.pool)
    .await?;
    let beats: Vec<(f64, f64)> = values.iter().filter(|v| v.0 == "heart_rate").map(|v| (part(v.1), v.2)).collect();
    let mut quarters: BTreeMap<u32, f64> = BTreeMap::new();
    for (_, ts, v) in values.iter().filter(|v| v.0 == "steps") {
        let t = ts.with_timezone(&app.tz);
        *quarters.entry(t.hour() * 4 + t.minute() / 15).or_default() += v;
    }

    let plays: Vec<(String, DateTime<Utc>, DateTime<Utc>)> = sqlx::query_as(
        "SELECT artist, start_ts, end_ts FROM api.listens WHERE end_ts > $1 AND start_ts < $2 ORDER BY start_ts",
    )
    .bind(day.start)
    .bind(day.end)
    .fetch_all(&app.pool)
    .await?;
    // Songs are far too many to draw; a sitting is everything without a ten minute break.
    let mut sittings: Vec<(DateTime<Utc>, DateTime<Utc>)> = Vec::new();
    let mut minutes: BTreeMap<&str, f64> = BTreeMap::new();
    for (artist, a, b) in &plays {
        *minutes.entry(artist).or_default() += ((*b).min(day.end) - (*a).max(day.start)).as_seconds_f64() / 60.0;
        match sittings.last_mut() {
            Some(s) if *a - s.1 < chrono::Duration::minutes(10) => s.1 = s.1.max(*b),
            _ => sittings.push((*a, *b)),
        }
    }
    let music: Vec<Piece> = sittings
        .iter()
        .map(|(a, b)| Piece {
            label: "music".into(),
            from: part(*a),
            to: part(*b),
            about: format!("{} to {}", clock(*a), clock(*b)),
        })
        .collect();
    let mut artists: Vec<(&str, f64)> = minutes.into_iter().filter(|(_, m)| *m >= 0.5).collect();
    artists.sort_by(|a, b| b.1.total_cmp(&a.1));
    let artists = artists.into_iter().take(8).map(|(a, m)| (a.to_string(), format!("{m:.0} min"))).collect();

    let mut d = Drawing { out: String::new(), y: 26.0 };
    let stages = pieces("sleep_stage");
    d.band("Sleep", if stages.is_empty() { &[] } else { &stages });
    if stages.is_empty() {
        d.band("Sleep", &pieces("sleep"));
    }
    let places = pieces("place");
    d.band("Places", &places);
    d.band("Activity", &pieces("activity"));
    d.band("Music", &music);
    d.line("Heart rate", &beats);
    d.bars("Steps", &quarters);
    let height = d.y;
    let mut svg = String::new();
    if height > 26.0 {
        _ = write!(
            svg,
            r#"<svg class="bands" viewBox="0 0 {} {height:.0}" role="img" aria-label="The day hour by hour">"#,
            LEFT + WIDE + 4.0
        );
        for hour in (0..=24).step_by(3) {
            let x = LEFT + f64::from(hour) / 24.0 * WIDE;
            let text = match hour {
                0 | 24 => "midnight".to_string(),
                12 => "noon".to_string(),
                h if h < 12 => format!("{h} AM"),
                h => format!("{} PM", h - 12),
            };
            let anchor = if hour == 24 {
                "end"
            } else if hour == 0 {
                "start"
            } else {
                "middle"
            };
            _ = write!(
                svg,
                r#"<line x1="{x:.1}" x2="{x:.1}" y1="20" y2="{height:.0}"/><text class="axis" text-anchor="{anchor}" x="{x:.1}" y="12">{text}</text>"#
            );
        }
        svg += &d.out;
        svg += "</svg>";
    }

    let notes: Vec<(DateTime<Utc>, String, f64, Option<String>)> = sqlx::query_as(
        "SELECT s.ts, m.key, s.value, s.note FROM sample s JOIN metric m ON m.id = s.metric_id
         JOIN source x ON x.id = s.source_id
         WHERE x.key = 'manual' AND m.key IN ('mood', 'water') AND s.ts >= $1 AND s.ts < $2 ORDER BY s.ts",
    )
    .bind(day.start)
    .bind(day.end)
    .fetch_all(&app.pool)
    .await?;
    let notes = notes
        .into_iter()
        .map(|(ts, key, value, note)| {
            let what = if key == "mood" { super::log::mood(value).to_string() } else { format!("Water, {value} oz") };
            (clock(ts), note.map_or(what.clone(), |n| format!("{what}: {n}")))
        })
        .collect();
    let source = chosen("place");
    let places = rows
        .iter()
        .filter(|r| r.0 == "place" && Some(r.4) == source)
        .map(|r| (r.1.clone(), clock(r.2.max(day.start)), clock(r.3.min(day.end))))
        .collect();
    let today = date_of(app.tz, Utc::now());
    let page = Page {
        title: date.format("%A, %B %-d, %Y").to_string(),
        before: date - Days::new(1),
        after: (date < today).then(|| date + Days::new(1)),
        svg,
        places,
        artists,
        notes,
    };
    Ok(Html(page.render()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_cannot_break_out_of_the_drawing() {
        let mut d = Drawing { out: String::new(), y: 0.0 };
        d.band("Places", &[Piece { label: r#"<script>"&"#.into(), from: 0.0, to: 1.0, about: "all day".into() }]);
        assert!(!d.out.contains("<script>") && d.out.contains("&lt;script&gt;&quot;&amp;"));
    }
}
