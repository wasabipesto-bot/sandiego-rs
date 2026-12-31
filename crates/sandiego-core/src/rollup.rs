//! Pure statistics: samples and spans in, one number out.
use crate::days::Day;
use chrono::{DateTime, Duration, Utc};
use chrono_tz::Tz;

/// `width_s` of a value that stands for a whole local day.
pub const WHOLE_DAY: i32 = 86_400;
/// Weight of a moment in a mean, in seconds. Only matters when moments and intervals are mixed.
const MOMENT_WEIGHT: f64 = 60.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Sample {
    pub ts: DateTime<Utc>,
    pub width_s: Option<i32>,
    pub value: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Span {
    pub label: String,
    /// What the span counts as besides its label, such as a named flat that was home.
    pub r#type: Option<String>,
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
}

impl Span {
    pub fn is(&self, wanted: Option<&str>) -> bool {
        wanted.is_none_or(|w| self.label == w || self.r#type.as_deref() == Some(w))
    }
}

/// The part of a sample that falls inside a window.
#[derive(Debug, Clone, Copy)]
struct Part {
    start: DateTime<Utc>,
    weight: f64,
    share: f64,
    value: f64,
}

fn clip(s: &Sample, from: DateTime<Utc>, to: DateTime<Utc>) -> Option<Part> {
    let Some(width) = s.width_s else {
        return (s.ts >= from && s.ts < to).then_some(Part {
            start: s.ts,
            weight: MOMENT_WEIGHT,
            share: 1.0,
            value: s.value,
        });
    };
    let start = s.ts.max(from);
    let end = (s.ts + Duration::seconds(width.into())).min(to);
    let secs = (end - start).as_seconds_f64();
    (secs > 0.0).then(|| Part { start, weight: secs, share: secs / f64::from(width), value: s.value })
}

/// One statistic over `[from, to)`. Totals are split in proportion to time, means are weighted by it.
pub fn sample_stat(stat: &str, samples: &[Sample], from: DateTime<Utc>, to: DateTime<Utc>) -> Option<f64> {
    let parts: Vec<Part> = samples.iter().filter_map(|s| clip(s, from, to)).collect();
    if parts.is_empty() {
        return None;
    }
    let values = || parts.iter().map(|p| p.value);
    match stat {
        // A duration metric can also arrive as plain numbers ("0.2 hours in this quarter hour").
        "sum" | "hours" => Some(parts.iter().map(|p| p.value * p.share).sum()),
        "mean" => {
            let weight: f64 = parts.iter().map(|p| p.weight).sum();
            Some(parts.iter().map(|p| p.value * p.weight).sum::<f64>() / weight)
        }
        "min" => values().reduce(f64::min),
        "max" => values().reduce(f64::max),
        "count" => Some(parts.len() as f64),
        "last" => parts.iter().max_by_key(|p| p.start).map(|p| p.value),
        _ => {
            let pct: f64 = stat.strip_prefix('p')?.parse().ok()?;
            let mut parts = parts;
            parts.sort_by(|a, b| a.value.total_cmp(&b.value));
            // Uneven widths (a dense workout, a sparse night) need weighing, or the dense part would dominate.
            if parts.iter().any(|p| (p.weight - parts[0].weight).abs() > 1e-6) {
                let goal = pct / 100.0 * parts.iter().map(|p| p.weight).sum::<f64>();
                let mut seen = 0.0;
                return parts
                    .iter()
                    .find(|p| {
                        seen += p.weight;
                        seen >= goal
                    })
                    .or(parts.last())
                    .map(|p| p.value);
            }
            let sorted: Vec<f64> = parts.iter().map(|p| p.value).collect();
            let pos = pct / 100.0 * (sorted.len() - 1) as f64;
            let (lo, hi) = (pos.floor() as usize, pos.ceil() as usize);
            Some(sorted[lo] + (sorted[hi] - sorted[lo]) * (pos - lo as f64))
        }
    }
}

pub fn known_stat(stat: &str) -> bool {
    matches!(stat, "sum" | "hours" | "mean" | "min" | "max" | "count" | "last" | "start" | "end")
        || stat.strip_prefix('p').and_then(|p| p.parse::<f64>().ok()).is_some_and(|p| (0.0..=100.0).contains(&p))
}

/// One statistic over spans already chosen for the day. With `whole` a span counts in full (sleep),
/// otherwise only its part inside the day does.
pub fn span_stat(stat: &str, spans: &[&Span], day: &Day, tz: Tz, whole: bool) -> Option<f64> {
    let clock = |t: DateTime<Utc>| {
        let midnight = day.date.and_time(chrono::NaiveTime::MIN);
        (t.with_timezone(&tz).naive_local() - midnight).as_seconds_f64() / 3600.0
    };
    match stat {
        // Folding from positive zero: an empty float sum is -0.0, which would show as "-0".
        "hours" => Some(
            spans
                .iter()
                .map(|s| {
                    let (a, b) = if whole { (s.start, s.end) } else { (s.start.max(day.start), s.end.min(day.end)) };
                    (b - a).as_seconds_f64().max(0.0) / 3600.0
                })
                .fold(0.0, |total, h| total + h),
        ),
        "count" => Some(spans.len() as f64),
        "start" => spans.iter().map(|s| s.start).min().map(clock),
        "end" => spans.iter().map(|s| s.end).max().map(clock),
        _ => None,
    }
}

/// Hours of the day (0 to 25) touched by at least one of the intervals.
pub fn hours_covered(intervals: impl Iterator<Item = (DateTime<Utc>, DateTime<Utc>)>, day: &Day) -> i16 {
    let mut seen = [false; 26];
    for (a, b) in intervals {
        let (a, b) = (a.max(day.start), b.min(day.end));
        if b < a || a >= day.end {
            continue;
        }
        let last = if b > a { b - Duration::microseconds(1) } else { a };
        for h in (a - day.start).num_hours()..=(last - day.start).num_hours() {
            if let Some(slot) = seen.get_mut(h as usize) {
                *slot = true;
            }
        }
    }
    seen.iter().filter(|s| **s).count() as i16
}

pub fn sample_interval(s: &Sample) -> (DateTime<Utc>, DateTime<Utc>) {
    (s.ts, s.ts + Duration::seconds(s.width_s.unwrap_or(0).into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono_tz::America::New_York;

    fn day() -> Day {
        Day::new(New_York, "2026-06-02".parse().unwrap())
    }
    fn at(h: f64) -> DateTime<Utc> {
        day().start + Duration::seconds((h * 3600.0) as i64)
    }
    fn s(h: f64, width: Option<i32>, value: f64) -> Sample {
        Sample { ts: at(h), width_s: width, value }
    }
    fn stat(name: &str, v: &[Sample]) -> Option<f64> {
        sample_stat(name, v, day().start, day().end)
    }

    #[test]
    fn totals_split_at_midnight() {
        let v = [s(-0.5, Some(3600), 100.0), s(12.0, Some(60), 7.0), s(23.75, Some(1800), 40.0)];
        assert_eq!(stat("sum", &v), Some(50.0 + 7.0 + 20.0));
    }

    #[test]
    fn means_weigh_by_time() {
        assert_eq!(stat("mean", &[s(0.0, Some(3600), 70.0), s(1.0, Some(3 * 3600), 74.0)]), Some(73.0));
        assert_eq!(stat("mean", &[s(1.0, None, 60.0), s(2.0, None, 80.0)]), Some(70.0));
    }

    #[test]
    fn nothing_is_not_zero() {
        assert_eq!(stat("sum", &[]), None);
        assert_eq!(stat("sum", &[s(30.0, Some(60), 5.0)]), None);
        assert_eq!(stat("sum", &[s(3.0, Some(60), 0.0)]), Some(0.0));
    }

    #[test]
    fn percentiles_interpolate() {
        let v: Vec<Sample> = (0..5).map(|i| s(f64::from(i), None, f64::from(i) * 10.0)).collect();
        assert_eq!(stat("p50", &v), Some(20.0));
        assert_eq!(stat("p10", &v), Some(4.0));
    }

    #[test]
    fn percentiles_weigh_uneven_readings() {
        // Three hours at 60, one minute-by-minute burst at 150.
        let mut v = vec![s(1.0, Some(3 * 3600), 60.0)];
        v.extend((0..10).map(|i| s(5.0 + f64::from(i) / 60.0, Some(60), 150.0)));
        assert_eq!(stat("p50", &v), Some(60.0));
        assert_eq!(stat("p99", &v), Some(150.0));
    }

    #[test]
    fn bedtime_is_hours_from_midnight() {
        let night = Span { label: "main".into(), r#type: None, start: at(-0.5), end: at(7.0) };
        assert_eq!(span_stat("start", &[&night], &day(), New_York, true), Some(-0.5));
        assert_eq!(span_stat("end", &[&night], &day(), New_York, true), Some(7.0));
        assert_eq!(span_stat("hours", &[&night], &day(), New_York, true), Some(7.5));
        assert_eq!(span_stat("hours", &[&night], &day(), New_York, false), Some(7.0));
    }

    #[test]
    fn coverage_counts_distinct_hours() {
        let v = [s(1.0, Some(60), 1.0), s(1.5, None, 1.0), s(3.5, Some(3600), 1.0)];
        assert_eq!(hours_covered(v.iter().map(sample_interval), &day()), 3);
    }
}
