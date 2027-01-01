//! Google Timeline's phone export (`Timeline.json`). Each file replaces what earlier files said about its period, so
//! overlapping exports are fine.
use crate::{finish, sha256};
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Duration, NaiveDate, Utc};
use chrono_tz::Tz;
use sandiego_core::{
    config::Place,
    days::{date_of, touched},
    rollup::Sample,
    write::{self, NewSpan},
};
use serde::Deserialize;
use sqlx::PgPool;
use std::{
    collections::{HashMap, HashSet},
    fmt::Write,
    path::Path,
};

const SOURCE: &str = "google_timeline";
const METERS_PER_MILE: f64 = 1609.344;
/// A named place at least this wide is an area, such as a campus. Google sometimes files a whole stay under one, and
/// then the finer points it also kept say where in the area it was.
const AREA_RADIUS: f64 = 500.0;
/// Points within a building scatter this much, whatever its radius in the config.
const SCATTER: f64 = 150.0;
/// A phone that lies still records nothing, so silence between two sightings of one place means staying there.
const LONGEST_SILENCE: Duration = Duration::hours(14);
/// How long a single sighting speaks for the time around it when the next one is somewhere else.
const SIGHTING: Duration = Duration::hours(2);
/// The label of visits with no name yet.
const UNNAMED: &str = "Elsewhere";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Export {
    semantic_segments: Vec<Segment>,
}

/// A visit, a journey, a list of points along the way, or a memory, which is skipped.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Segment {
    start_time: DateTime<Utc>,
    end_time: DateTime<Utc>,
    visit: Option<Visit>,
    activity: Option<Journey>,
    #[serde(default)]
    timeline_path: Vec<PathPoint>,
}

#[derive(Deserialize)]
struct PathPoint {
    /// Coordinates, written as in `Point`.
    point: String,
    time: DateTime<Utc>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Visit {
    /// 0 is the place itself; higher levels are places within it, such as a shop in a mall.
    #[serde(default)]
    hierarchy_level: i32,
    top_candidate: VisitCandidate,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct VisitCandidate {
    place_id: Option<String>,
    semantic_type: Option<String>,
    place_location: Option<Point>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Point {
    lat_lng: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Journey {
    distance_meters: Option<f64>,
    top_candidate: Option<JourneyCandidate>,
}

#[derive(Deserialize)]
struct JourneyCandidate {
    r#type: String,
}

/// `50.0506312°, 14.3439906°`, or `geo:50.05,14.34` in some versions.
fn coordinates(text: &str) -> Option<(f64, f64)> {
    let text = text.trim_start_matches("geo:").replace('°', "");
    let (lat, lon) = text.split_once(',')?;
    Some((lat.trim().parse().ok()?, lon.trim().parse().ok()?))
}

fn meters(a: (f64, f64), b: (f64, f64)) -> f64 {
    let (p1, p2) = (a.0.to_radians(), b.0.to_radians());
    let (dp, dl) = (p2 - p1, (b.1 - a.1).to_radians());
    let h = (dp / 2.0).sin().powi(2) + p1.cos() * p2.cos() * (dl / 2.0).sin().powi(2);
    2.0 * 6_371_000.0 * h.sqrt().asin()
}

/// The place's name, and what it counts as. Your own names win: the smallest place that contains the point, and the
/// nearest of several equally small ones, so a building beats the campus around it and a shop beats its neighbour.
/// A name does not hide that Google saw home or work there: moving house changes that over the years, a name does not.
fn name(at: Option<(f64, f64)>, semantic: Option<&str>, day: NaiveDate, places: &[Place]) -> (String, Option<String>) {
    let near = at.and_then(|at| {
        places
            .iter()
            .map(|p| (p, meters(at, (p.latitude, p.longitude))))
            .filter(|(p, distance)| *distance <= p.radius_m)
            .min_by(|(a, x), (b, y)| a.radius_m.total_cmp(&b.radius_m).then(x.total_cmp(y)))
            .map(|(p, _)| p)
    });
    let guess = match semantic.unwrap_or_default().to_uppercase().as_str() {
        "HOME" | "INFERRED_HOME" => Some("Home"),
        "WORK" | "INFERRED_WORK" => Some("Work"),
        _ => None,
    };
    match near {
        Some(p) => {
            let now = p.from.is_none_or(|d| day >= d) && p.until.is_none_or(|d| day < d);
            let counts = match &p.counts_as {
                Some(c) if now => Some(c.clone()),
                // Outside those days the place is not that; Google may still know it as something else.
                Some(c) => guess.filter(|g| g != c).map(String::from),
                None => guess.map(String::from),
            };
            (p.name.clone(), counts)
        }
        None => (guess.unwrap_or(UNNAMED).into(), guess.map(String::from)),
    }
}

/// The building within an area that a point is in or next to.
fn building(at: (f64, f64), area: &Place, places: &[Place]) -> Option<usize> {
    let inside = |p: &Place| {
        p.radius_m < AREA_RADIUS && meters((area.latitude, area.longitude), (p.latitude, p.longitude)) <= area.radius_m
    };
    let near = places.iter().enumerate().filter(|(_, p)| inside(p)).map(|(i, p)| {
        let distance = meters(at, (p.latitude, p.longitude));
        (i, distance, distance <= p.radius_m.max(SCATTER))
    });
    near.filter(|n| n.2).min_by(|a, b| a.1.total_cmp(&b.1)).map(|n| n.0)
}

/// Somewhere the phone was for a while, or at one moment. `None` is in the area but in no named building.
type Sighting = (DateTime<Utc>, DateTime<Utc>, Option<usize>);

/// Cut a stay in an area into stretches at the buildings seen during it. Time nothing speaks for stays with the area.
fn refine(from: DateTime<Utc>, to: DateTime<Utc>, seen: &[Sighting]) -> Vec<Sighting> {
    let mut known: Vec<Sighting> = Vec::new();
    for (i, (start, end, place)) in seen.iter().enumerate() {
        let before = i.checked_sub(1).map(|j| seen[j]);
        let after = seen.get(i + 1);
        // Towards the same place, all the way; towards another, halfway but not far; towards the stay's ends, not far.
        let reach = |gap: Duration, neighbour: Option<Option<usize>>| match neighbour {
            Some(other) if other == *place && gap <= LONGEST_SILENCE => gap,
            Some(_) => (gap / 2).min(SIGHTING),
            None => gap.min(SIGHTING),
        };
        let back = reach(*start - before.map_or(from, |b| b.1), before.map(|b| b.2));
        let ahead = reach(after.map_or(to, |a| a.0) - *end, after.map(|a| a.2));
        known.push(((*start - back).max(from), (*end + ahead).min(to), *place));
    }
    let mut out: Vec<Sighting> = Vec::new();
    let mut add = |a: DateTime<Utc>, b: DateTime<Utc>, place: Option<usize>| {
        if b <= a {
            return;
        }
        match out.last_mut() {
            Some(last) if last.2 == place && last.1 == a => last.1 = b,
            _ => out.push((a, b, place)),
        }
    };
    let mut at = from;
    for (a, b, place) in known {
        add(at, a, None);
        add(a.max(at), b, place);
        at = at.max(b);
    }
    add(at, to, None);
    out
}

/// What was seen during a stay: smaller visits Google nested in it, and points outside of those.
fn sightings(
    stay: &Segment,
    nested: &[&Segment],
    points: &[(DateTime<Utc>, (f64, f64))],
    area: &Place,
    places: &[Place],
) -> Vec<Sighting> {
    let mut out: Vec<Sighting> = nested
        .iter()
        .filter(|n| n.start_time >= stay.start_time && n.end_time <= stay.end_time)
        .filter_map(|n| {
            let at = coordinates(&n.visit.as_ref()?.top_candidate.place_location.as_ref()?.lat_lng)?;
            Some((n.start_time, n.end_time, building(at, area, places)))
        })
        .collect();
    let visits = out.clone();
    let first = points.partition_point(|p| p.0 < stay.start_time);
    for (time, at) in points[first..].iter().take_while(|p| p.0 < stay.end_time) {
        if !visits.iter().any(|v| v.0 <= *time && *time <= v.1) {
            out.push((*time, *time, building(*at, area, places)));
        }
    }
    out.sort_by_key(|s| (s.0, s.1));
    // Nested visits can overlap each other slightly.
    for i in 1..out.len() {
        out[i].0 = out[i].0.max(out[i - 1].1);
        out[i].1 = out[i].1.max(out[i].0);
    }
    out
}

fn mode(kind: &str) -> &'static str {
    match kind {
        "IN_PASSENGER_VEHICLE" | "IN_VEHICLE" | "IN_ROAD_VEHICLE" | "IN_TAXI" | "MOTORCYCLING" => "vehicle",
        "WALKING" | "ON_FOOT" | "HIKING" => "walking",
        "RUNNING" => "running",
        "CYCLING" | "ON_BICYCLE" => "cycling",
        "IN_BUS" => "bus",
        "FLYING" => "flight",
        "IN_TRAIN" | "IN_SUBWAY" | "IN_TRAM" | "IN_RAIL_VEHICLE" => "train",
        "IN_FERRY" | "BOATING" | "SAILING" => "boat",
        _ => "other",
    }
}

/// What is known about a visit beyond its name.
struct Located {
    external_id: String,
    r#type: Option<String>,
    at: Option<(f64, f64)>,
    place_id: Option<String>,
}

#[derive(Default)]
struct Parsed {
    places: Vec<NewSpan>,
    journeys: Vec<NewSpan>,
    located: Vec<Located>,
    drive: Vec<Sample>,
    walk: Vec<Sample>,
}

fn parse(segments: &[Segment], places: &[Place], tz: Tz) -> Parsed {
    let mut out = Parsed::default();
    let nested: Vec<&Segment> =
        segments.iter().filter(|s| s.visit.as_ref().is_some_and(|v| v.hierarchy_level != 0)).collect();
    let mut points: Vec<(DateTime<Utc>, (f64, f64))> =
        segments.iter().flat_map(|s| &s.timeline_path).filter_map(|p| Some((p.time, coordinates(&p.point)?))).collect();
    points.sort_by_key(|p| p.0);
    for s in segments.iter().filter(|s| s.end_time > s.start_time) {
        let id = s.start_time.timestamp_millis().to_string();
        let span = |kind: &str, label: &str| NewSpan {
            kind: kind.into(),
            label: label.into(),
            start: s.start_time,
            end: s.end_time,
            external_id: id.clone(),
        };
        // Time spent in one place is known not to be driving or walking: a real zero, not missing data.
        let mut miles = (0.0, 0.0);
        if let Some(v) = &s.visit {
            if v.hierarchy_level != 0 {
                continue;
            }
            let at = v.top_candidate.place_location.as_ref().and_then(|p| coordinates(&p.lat_lng));
            let semantic = v.top_candidate.semantic_type.as_deref();
            out.journeys.push(span("activity", "still"));
            let (label, r#type) = name(at, semantic, date_of(tz, s.start_time), places);
            let area = places.iter().find(|p| p.name == label && p.radius_m >= AREA_RADIUS);
            let stretches = if let Some(area) = area {
                refine(s.start_time, s.end_time, &sightings(s, &nested, &points, area, places))
            } else {
                vec![(s.start_time, s.end_time, None)]
            };
            for (n, (start, end, place)) in stretches.into_iter().enumerate() {
                let external_id = if n == 0 { id.clone() } else { format!("{id}/{n}") };
                let (label, r#type, at) = match place.map(|i| &places[i]) {
                    Some(p) => {
                        let at = Some((p.latitude, p.longitude));
                        let (label, counts) = name(at, None, date_of(tz, start), places);
                        (label, counts, at)
                    }
                    None => (label.clone(), r#type.clone(), at),
                };
                out.places.push(NewSpan { kind: "place".into(), label, start, end, external_id: external_id.clone() });
                out.located.push(Located { external_id, r#type, at, place_id: v.top_candidate.place_id.clone() });
            }
        } else if let Some(j) = &s.activity {
            let label = mode(j.top_candidate.as_ref().map_or("", |c| &c.r#type));
            out.journeys.push(span("activity", label));
            let distance = j.distance_meters.unwrap_or(0.0) / METERS_PER_MILE;
            match label {
                "vehicle" => miles.0 = distance,
                "walking" | "running" => miles.1 = distance,
                _ => {}
            }
        } else {
            continue;
        }
        out.drive.extend(pieces(s.start_time, s.end_time, miles.0));
        out.walk.extend(pieces(s.start_time, s.end_time, miles.1));
    }
    out
}

/// A total over a stretch, cut so that no sample is as long as a day.
fn pieces(start: DateTime<Utc>, end: DateTime<Utc>, total: f64) -> Vec<Sample> {
    let all = (end - start).num_seconds().max(1);
    let mut out = Vec::new();
    let mut done = 0;
    while done < all {
        let width = (all - done).min(43_200);
        out.push(Sample {
            ts: start + Duration::seconds(done),
            width_s: Some(width as i32),
            value: total * width as f64 / all as f64,
        });
        done += width;
    }
    out
}

pub async fn import(pool: &PgPool, file: &Path, places: &[Place], tz: Tz, apply: bool) -> Result<String> {
    let bytes = std::fs::read(file).with_context(|| format!("reading {}", file.display()))?;
    let export: Export = serde_json::from_slice(&bytes)
        .context("this does not look like a Timeline export from an Android phone (no semanticSegments)")?;
    let parsed = parse(&export.semantic_segments, places, tz);
    let first = parsed.journeys.iter().map(|s| s.start).min();
    let last = parsed.journeys.iter().map(|s| s.start).max();
    let (Some(first), Some(last)) = (first, last) else { anyhow::bail!("the export holds no visits or journeys") };
    let range = (first, last + Duration::milliseconds(1));
    ensure!(!parsed.places.is_empty(), "the export holds no visits");

    let source = write::source_id(pool, SOURCE).await?;
    let mut report = String::new();
    let day = |t: DateTime<Utc>| t.with_timezone(&tz).date_naive();
    writeln!(report, "{} to {}", day(first), day(last))?;
    let mut tx = pool.begin().await?;
    for (kind, spans) in [("place", &parsed.places), ("activity", &parsed.journeys)] {
        let changed = write::replace_spans_between(&mut tx, tz, source, kind, range, spans).await?;
        writeln!(report, "{kind}: {} stretches, {changed} new, changed or removed", spans.len())?;
    }
    for (key, rows) in [("drive_distance", &parsed.drive), ("walk_distance", &parsed.walk)] {
        let (metric, _) = write::metric(pool, key).await?;
        // The last stretch may be cut into pieces that start after it did.
        let until = rows.iter().map(|r| r.ts).max().map_or(range.1, |t| t + Duration::milliseconds(1));
        write::replace_samples_between(&mut tx, tz, metric, source, (range.0, until), rows).await?;
        writeln!(report, "{key}: {:.0} miles", rows.iter().map(|r| r.value).sum::<f64>())?;
    }
    // Coordinates stay in the private part of the span; no view or API shows them.
    let changed: Vec<(DateTime<Utc>, DateTime<Utc>)> = sqlx::query_as(
        "UPDATE span SET attrs = x.attrs FROM (
             SELECT id, jsonb_strip_nulls(jsonb_build_object('lat', lat, 'lon', lon, 'place_id', place, 'type', type)) AS attrs
             FROM unnest($2::text[], $3::float8[], $4::float8[], $5::text[], $6::text[]) AS u(id, lat, lon, place, type)) x
         WHERE source_id = $1 AND kind = 'place' AND external_id = x.id AND span.attrs IS DISTINCT FROM x.attrs
         RETURNING start_ts, end_ts",
    )
    .bind(source)
    .bind(parsed.located.iter().map(|l| l.external_id.clone()).collect::<Vec<_>>())
    .bind(parsed.located.iter().map(|l| l.at.map(|a| a.0)).collect::<Vec<_>>())
    .bind(parsed.located.iter().map(|l| l.at.map(|a| a.1)).collect::<Vec<_>>())
    .bind(parsed.located.iter().map(|l| l.place_id.clone()).collect::<Vec<_>>())
    .bind(parsed.located.iter().map(|l| l.r#type.clone()).collect::<Vec<_>>())
    .fetch_all(&mut *tx)
    .await?;
    write::mark_dirty(&mut tx, &changed.iter().flat_map(|(a, b)| touched(tz, *a, *b)).collect()).await?;
    let hours = |wanted: &str| -> f64 {
        let ids: HashSet<&str> = parsed
            .located
            .iter()
            .filter(|l| l.r#type.as_deref() == Some(wanted))
            .map(|l| l.external_id.as_str())
            .collect();
        let visits = parsed.places.iter().filter(|s| ids.contains(s.external_id.as_str()));
        visits.map(|s| (s.end - s.start).as_seconds_f64() / 3600.0).sum()
    };
    writeln!(report, "counted as home: {:.0} h, as work: {:.0} h", hours("Home"), hours("Work"))?;
    unnamed(&parsed, &mut report)?;
    finish(tx, "google-timeline", &sha256(&bytes), &mut report, apply).await?;
    Ok(report)
}

/// The unnamed places with the most hours, ready to paste into the config.
fn unnamed(parsed: &Parsed, report: &mut String) -> Result<()> {
    let at: HashMap<&str, &Located> = parsed.located.iter().map(|l| (l.external_id.as_str(), l)).collect();
    let mut totals: HashMap<String, (f64, usize, (f64, f64))> = HashMap::new();
    for s in parsed.places.iter().filter(|s| s.label == UNNAMED) {
        if let Some((l, at)) = at.get(s.external_id.as_str()).and_then(|l| Some((l, l.at?))) {
            let key = l.place_id.clone().unwrap_or_else(|| format!("{:.3},{:.3}", at.0, at.1));
            let t = totals.entry(key).or_insert((0.0, 0, at));
            t.0 += (s.end - s.start).as_seconds_f64() / 3600.0;
            t.1 += 1;
        }
    }
    let mut list: Vec<_> = totals.into_values().collect();
    list.sort_by(|a, b| b.0.total_cmp(&a.0));
    if !list.is_empty() {
        writeln!(report, "\nPlaces without a name, most time first. Add a [[place]] to the config and import again:")?;
    }
    for (hours, visits, (lat, lon)) in list.iter().take(15) {
        writeln!(report, "  {hours:7.0} h in {visits:4} visits  latitude = {lat:.5}, longitude = {lon:.5}")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono_tz::America::New_York as TZ;

    const EXPORT: &str = r#"{"semanticSegments": [
        {"startTime": "2026-06-01T00:00:00.000-04:00", "endTime": "2026-06-01T08:00:00.000-04:00",
         "startTimeTimezoneUtcOffsetMinutes": -240,
         "visit": {"hierarchyLevel": 0, "probability": 0.9, "topCandidate": {"placeId": "a", "semanticType": "INFERRED_HOME",
             "probability": 0.8, "placeLocation": {"latLng": "40.0000000°, -75.0000000°"}}}},
        {"startTime": "2026-06-01T08:00:00.000-04:00", "endTime": "2026-06-01T08:30:00.000-04:00",
         "activity": {"start": {"latLng": "40.0°, -75.0°"}, "end": {"latLng": "40.1°, -75.0°"}, "distanceMeters": 16093.44,
             "topCandidate": {"type": "IN_PASSENGER_VEHICLE", "probability": 0.7}}},
        {"startTime": "2026-06-01T08:30:00.000-04:00", "endTime": "2026-06-01T09:00:00.000-04:00",
         "visit": {"hierarchyLevel": 0, "topCandidate": {"placeId": "b", "semanticType": "UNKNOWN",
             "placeLocation": {"latLng": "40.1000100°, -75.0000000°"}}}},
        {"startTime": "2026-06-01T08:35:00.000-04:00", "endTime": "2026-06-01T08:50:00.000-04:00",
         "visit": {"hierarchyLevel": 1, "topCandidate": {"placeId": "c"}}},
        {"startTime": "2026-06-01T08:00:00.000-04:00", "endTime": "2026-06-01T10:00:00.000-04:00",
         "timelinePath": [{"point": "40.0°, -75.0°", "time": "2026-06-01T08:05:00.000-04:00"}]}],
        "rawSignals": [], "userLocationProfile": {}}"#;

    #[test]
    fn visits_and_journeys() {
        let export: Export = serde_json::from_str(EXPORT).unwrap();
        let cafe = Place {
            name: "Café".into(),
            latitude: 40.1,
            longitude: -75.0,
            radius_m: 100.0,
            counts_as: None,
            from: None,
            until: None,
        };
        let out = parse(&export.semantic_segments, &[cafe], TZ);
        assert_eq!(out.places.iter().map(|s| s.label.as_str()).collect::<Vec<_>>(), ["Home", "Café"]);
        assert_eq!(out.journeys.iter().map(|s| s.label.as_str()).collect::<Vec<_>>(), ["still", "vehicle", "still"]);
        assert_eq!(out.drive.iter().map(|s| s.value).sum::<f64>(), 10.0);
        assert!(out.walk.iter().all(|s| s.value == 0.0));
        assert_eq!(parse(&export.semantic_segments, &[], TZ).places[1].label, UNNAMED);
    }

    #[test]
    fn the_nearest_of_the_smallest_places_wins() {
        let place = |name: &str, latitude: f64, radius_m: f64| Place {
            name: name.into(),
            latitude,
            longitude: -75.0,
            radius_m,
            counts_as: None,
            from: None,
            until: None,
        };
        // The two shops are about 67 m apart, inside each other's circles.
        let mut places = [place("Campus", 40.0, 1200.0), place("Pizza", 40.0, 100.0), place("Grocer", 40.0006, 100.0)];
        let find = |lat: f64, semantic: Option<&str>, places: &[Place]| {
            let (name, counts) = name(Some((lat, -75.0)), semantic, "2026-06-01".parse().unwrap(), places);
            (name, counts.unwrap_or_default())
        };
        let is = |a: &str, b: &str| (a.to_string(), b.to_string());
        assert_eq!(find(40.0006, None, &places), is("Grocer", ""));
        assert_eq!(find(40.0001, None, &places), is("Pizza", ""));
        // Naming a place keeps what it was to you.
        assert_eq!(find(40.005, Some("WORK"), &places), is("Campus", "Work"));
        assert_eq!(find(40.05, Some("INFERRED_HOME"), &places), is("Home", "Home"));
        places[1].counts_as = Some("Home".into());
        assert_eq!(find(40.0, None, &places), is("Pizza", "Home"));
    }

    #[test]
    fn a_home_is_home_only_while_it_was() {
        let d = |s: &str| s.parse::<NaiveDate>().unwrap();
        let flat = Place {
            name: "Flat".into(),
            latitude: 40.0,
            longitude: -75.0,
            radius_m: 100.0,
            counts_as: Some("Home".into()),
            from: Some(d("2017-08-17")),
            until: Some(d("2018-08-16")),
        };
        let counts = |day: &str, semantic| name(Some((40.0, -75.0)), semantic, d(day), std::slice::from_ref(&flat)).1;
        assert_eq!(counts("2017-08-17", None).as_deref(), Some("Home"));
        assert_eq!(counts("2017-08-16", None), None);
        assert_eq!(counts("2018-08-16", Some("HOME")), None);
        assert_eq!(counts("2020-01-01", Some("WORK")).as_deref(), Some("Work"));
    }

    #[test]
    fn only_buildings_inside_the_area_count() {
        let place = |latitude: f64, radius_m: f64| Place {
            name: String::new(),
            latitude,
            longitude: -75.0,
            radius_m,
            counts_as: None,
            from: None,
            until: None,
        };
        let campus = place(40.0, 1000.0);
        let places = [place(40.005, 100.0), place(40.5, 100.0)];
        assert_eq!(building((40.0051, -75.0), &campus, &places), Some(0));
        assert_eq!(building((40.5, -75.0), &campus, &places), None);
    }

    #[test]
    fn a_stay_in_an_area_is_split_by_what_was_seen() {
        let t = |h: i64| DateTime::from_timestamp(1_800_000_000, 0).unwrap() + Duration::hours(h);
        let hours = |v: Vec<Sighting>| -> Vec<(i64, i64, Option<usize>)> {
            v.into_iter().map(|s| ((s.0 - t(0)).num_hours(), (s.1 - t(0)).num_hours(), s.2)).collect()
        };
        // Seen in the dormitory in the evening and again in the morning: there all night.
        let night = [(t(6), t(6), Some(0)), (t(15), t(15), Some(0))];
        assert_eq!(hours(refine(t(0), t(24), &night)), [(0, 4, None), (4, 17, Some(0)), (17, 24, None)]);
        // Then lunch elsewhere: the switch is halfway, and neither speaks for more than two hours.
        let lunch = [(t(2), t(2), Some(0)), (t(4), t(5), Some(1)), (t(20), t(20), None)];
        assert_eq!(hours(refine(t(0), t(24), &lunch)), [(0, 3, Some(0)), (3, 7, Some(1)), (7, 24, None)]);
        // Too long a silence proves nothing.
        let far = [(t(1), t(1), Some(0)), (t(23), t(23), Some(0))];
        assert_eq!(hours(refine(t(0), t(24), &far)), [(0, 3, Some(0)), (3, 21, None), (21, 24, Some(0))]);
        assert_eq!(hours(refine(t(0), t(24), &[])), [(0, 24, None)]);
    }

    #[test]
    fn distance_between_points() {
        assert!((meters((40.0, -75.0), (41.0, -75.0)) - 111_195.0).abs() < 100.0);
    }

    #[test]
    fn long_stretches_are_cut_without_losing_miles() {
        let start = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let out = pieces(start, start + Duration::hours(60), 100.0);
        assert_eq!(out.len(), 5);
        assert!((out.iter().map(|s| s.value).sum::<f64>() - 100.0).abs() < 1e-9);
    }
}
