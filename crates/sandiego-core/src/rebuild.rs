//! Recomputes `daily` and `intraday_5m` for whole days from samples and spans.
use crate::{
    days::{Day, date_of},
    rollup::{Sample, Span, WHOLE_DAY, hours_covered, sample_interval, sample_stat, span_stat},
};
use anyhow::Result;
use chrono::{DateTime, Duration, NaiveDate, Utc};
use chrono_tz::Tz;
use sqlx::{PgConnection, PgPool};
use std::collections::{BTreeMap, HashMap};

const BUCKET_SECONDS: i64 = 300;
/// Priority of a source the catalog does not rank for a metric: used, but last.
const UNRANKED: i16 = i16::MAX;
/// Priority that rules a source out for a metric.
const NEVER: i16 = 0;

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Metric {
    pub id: i32,
    pub key: String,
    pub daily_stats: Vec<String>,
    pub span_kind: Option<String>,
    pub span_label: Option<String>,
    pub day_rule: String,
    pub intraday: bool,
}

/// What one source knows about one metric on one day.
#[derive(Debug, Default)]
struct Candidate {
    whole_day: Option<f64>,
    samples: Vec<Sample>,
    /// Spans of the metric's kind under any label. Some but none with the right label means a true zero.
    spans: Vec<Span>,
}

#[derive(Debug, PartialEq)]
pub struct Computed {
    pub source: i16,
    pub hours: Option<i16>,
    pub stats: Vec<(String, f64)>,
}

impl Candidate {
    /// Hours of the day with data; `None` when the source speaks for the day as a whole.
    fn hours(&self, metric: &Metric, day: &Day) -> Option<i16> {
        if self.whole_day.is_some() || (!self.spans.is_empty() && metric.day_rule == "end") {
            return None;
        }
        let samples = self.samples.iter().map(sample_interval);
        Some(hours_covered(samples.chain(self.spans.iter().map(|s| (s.start, s.end))), day))
    }

    fn stats(&self, metric: &Metric, day: &Day, tz: Tz) -> Vec<(String, f64)> {
        if let Some(v) = self.whole_day {
            return vec![(metric.daily_stats[0].clone(), v)];
        }
        let matching: Vec<&Span> = self.spans.iter().filter(|s| s.is(metric.span_label.as_deref())).collect();
        let value = |stat: &str| {
            if self.spans.is_empty() {
                sample_stat(stat, &self.samples, day.start, day.end)
            } else {
                span_stat(stat, &matching, day, tz, metric.day_rule == "end")
            }
        };
        metric.daily_stats.iter().filter_map(|s| Some((s.clone(), value(s)?))).collect()
    }
}

/// The best-ranked source, passing over one that covers less than half as many hours as another
/// (a ring worn for an hour should not beat a phone carried all day).
fn choose(candidates: &[(i16, i16, Option<i16>)]) -> Option<i16> {
    let hours = |h: Option<i16>| h.unwrap_or(24);
    let most = candidates.iter().map(|c| hours(c.2)).max()?;
    candidates.iter().filter(|c| hours(c.2) * 2 >= most).min_by_key(|c| c.0).map(|c| c.1)
}

/// What to multiply detail by so that it adds up to the day's total. Beyond a factor of four one of the two is
/// plainly incomplete, and stretching it would invent a shape for the day.
fn scale(total: Option<f64>, detail: f64) -> Option<f64> {
    let factor = total? / detail;
    (detail > 0.0 && (0.25..=4.0).contains(&factor)).then_some(factor)
}

pub struct Rebuilder {
    pub tz: Tz,
    metrics: Vec<Metric>,
    priority: HashMap<(i32, i16), i16>,
    kinds: Vec<String>,
}

impl Rebuilder {
    pub async fn load(pool: &PgPool, tz: Tz) -> Result<Self> {
        let metrics: Vec<Metric> = sqlx::query_as(
            "SELECT id, key, daily_stats, span_kind, span_label, day_rule, intraday FROM metric ORDER BY id",
        )
        .fetch_all(pool)
        .await?;
        let ranks: Vec<(i32, i16, i16)> =
            sqlx::query_as("SELECT metric_id, source_id, priority FROM metric_source").fetch_all(pool).await?;
        let mut kinds: Vec<String> = metrics.iter().filter_map(|m| m.span_kind.clone()).collect();
        kinds.sort();
        kinds.dedup();
        Ok(Self { tz, metrics, priority: ranks.into_iter().map(|(m, s, p)| ((m, s), p)).collect(), kinds })
    }

    /// Rebuild up to `limit` dirty days, newest first. Returns how many were done.
    pub async fn run_dirty(&self, pool: &PgPool, limit: usize) -> Result<usize> {
        let mut done = 0;
        while done < limit {
            let mut tx = pool.begin().await?;
            let day: Option<NaiveDate> = sqlx::query_scalar(
                "DELETE FROM dirty_day WHERE day = (SELECT day FROM dirty_day ORDER BY day DESC LIMIT 1 FOR UPDATE)
                 RETURNING day",
            )
            .fetch_optional(&mut *tx)
            .await?;
            let Some(day) = day else { break };
            self.rebuild(&mut tx, day).await?;
            tx.commit().await?;
            done += 1;
        }
        Ok(done)
    }

    async fn rebuild(&self, tx: &mut PgConnection, date: NaiveDate) -> Result<()> {
        let day = Day::new(self.tz, date);
        let mut found = self.load_day(tx, &day).await?;

        let mut out: Vec<(i32, String, f64, Option<i16>, Option<i16>)> = Vec::new();
        let mut fast: Vec<(i32, DateTime<Utc>, f64, i16)> = Vec::new();
        for m in &self.metrics {
            let mut sources = found.remove(&m.id).unwrap_or_default();
            sources.retain(|s, _| self.rank(m.id, *s) != NEVER);
            if let Some(c) = self.compute(m, &sources, &day) {
                out.extend(c.stats.into_iter().map(|(stat, v)| (m.id, stat, v, Some(c.source), c.hours)));
            }
            if m.intraday {
                fast.extend(self.buckets(m, &sources, &day).into_iter().map(|(ts, v, s)| (m.id, ts, v, s)));
            }
        }

        let overrides: Vec<(i32, String, Option<f64>)> =
            sqlx::query_as("SELECT metric_id, stat, value FROM daily_override WHERE day = $1")
                .bind(date)
                .fetch_all(&mut *tx)
                .await?;
        for (metric, stat, value) in overrides {
            out.retain(|r| (r.0, &r.1) != (metric, &stat));
            out.extend(value.map(|v| (metric, stat, v, None, None)));
        }

        // Detail and total can come from different sources: the ring only gives steps per day, the phone per quarter
        // hour. The total is the trusted number, so totals within the day are scaled to add up to it.
        for m in self.metrics.iter().filter(|m| m.intraday && matches!(m.daily_stats[0].as_str(), "sum" | "hours")) {
            let total = out.iter().find(|r| r.0 == m.id && r.1 == m.daily_stats[0]).map(|r| r.2);
            let detail: f64 = fast.iter().filter(|r| r.0 == m.id).map(|r| r.2).sum();
            if let Some(factor) = scale(total, detail) {
                fast.iter_mut().filter(|r| r.0 == m.id).for_each(|r| r.2 *= factor);
            }
        }

        sqlx::query("DELETE FROM daily WHERE day = $1").bind(date).execute(&mut *tx).await?;
        sqlx::query(
            "INSERT INTO daily (day, metric_id, stat, value, source_id, hours_covered)
             SELECT $1, * FROM unnest($2::int[], $3::text[], $4::float8[], $5::smallint[], $6::smallint[])",
        )
        .bind(date)
        .bind(out.iter().map(|r| r.0).collect::<Vec<_>>())
        .bind(out.iter().map(|r| r.1.clone()).collect::<Vec<_>>())
        .bind(out.iter().map(|r| r.2).collect::<Vec<_>>())
        .bind(out.iter().map(|r| r.3).collect::<Vec<_>>())
        .bind(out.iter().map(|r| r.4).collect::<Vec<_>>())
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM intraday_5m WHERE ts >= $1 AND ts < $2")
            .bind(day.start)
            .bind(day.end)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO intraday_5m (metric_id, ts, value, source_id)
             SELECT * FROM unnest($1::int[], $2::timestamptz[], $3::float8[], $4::smallint[])",
        )
        .bind(fast.iter().map(|r| r.0).collect::<Vec<_>>())
        .bind(fast.iter().map(|r| r.1).collect::<Vec<_>>())
        .bind(fast.iter().map(|r| r.2).collect::<Vec<_>>())
        .bind(fast.iter().map(|r| r.3).collect::<Vec<_>>())
        .execute(&mut *tx)
        .await?;
        Ok(())
    }

    async fn load_day(&self, tx: &mut PgConnection, day: &Day) -> Result<HashMap<i32, BTreeMap<i16, Candidate>>> {
        let mut found: HashMap<i32, BTreeMap<i16, Candidate>> = HashMap::new();
        let samples: Vec<(i32, i16, DateTime<Utc>, Option<i32>, f64)> = sqlx::query_as(
            "SELECT metric_id, source_id, ts, width_s, value FROM sample
             WHERE ts > $1 AND ts < $2 AND (ts >= $3 OR ts + width_s * interval '1 second' > $3) ORDER BY ts",
        )
        .bind(day.start - Duration::seconds(WHOLE_DAY.into()))
        .bind(day.end)
        .bind(day.start)
        .fetch_all(&mut *tx)
        .await?;
        for (metric, source, ts, width_s, value) in samples {
            let c = found.entry(metric).or_default();
            if width_s == Some(WHOLE_DAY) {
                if date_of(self.tz, ts) == day.date {
                    c.entry(source).or_default().whole_day = Some(value);
                }
            } else {
                c.entry(source).or_default().samples.push(Sample { ts, width_s, value });
            }
        }
        let spans: Vec<(i16, String, String, DateTime<Utc>, DateTime<Utc>, Option<String>)> = sqlx::query_as(
            "SELECT source_id, kind, label, start_ts, end_ts, attrs->>'type' FROM span
             WHERE kind = ANY($1) AND end_ts >= $2 AND start_ts < $3 AND start_ts > $2 - interval '40 days'
             ORDER BY start_ts",
        )
        .bind(&self.kinds)
        .bind(day.start)
        .bind(day.end)
        .fetch_all(&mut *tx)
        .await?;
        for (source, kind, label, start, end, r#type) in spans {
            for m in self.metrics.iter().filter(|m| m.span_kind.as_ref() == Some(&kind)) {
                let belongs = if m.day_rule == "end" { date_of(self.tz, end) == day.date } else { end > day.start };
                if belongs {
                    let c = found.entry(m.id).or_default().entry(source).or_default();
                    c.spans.push(Span { label: label.clone(), r#type: r#type.clone(), start, end });
                }
            }
        }
        Ok(found)
    }

    fn rank(&self, metric: i32, source: i16) -> i16 {
        self.priority.get(&(metric, source)).copied().unwrap_or(UNRANKED)
    }

    fn compute(&self, m: &Metric, sources: &BTreeMap<i16, Candidate>, day: &Day) -> Option<Computed> {
        let list: Vec<_> = sources.iter().map(|(s, c)| (self.rank(m.id, *s), *s, c.hours(m, day))).collect();
        let source = choose(&list)?;
        let c = &sources[&source];
        Some(Computed { source, hours: c.hours(m, day), stats: c.stats(m, day, self.tz) })
    }

    /// Five-minute values from the best source that has any detail within the day.
    fn buckets(&self, m: &Metric, sources: &BTreeMap<i16, Candidate>, day: &Day) -> Vec<(DateTime<Utc>, f64, i16)> {
        let detailed: Vec<_> = sources
            .iter()
            .filter(|(_, c)| !c.samples.is_empty() || !c.spans.is_empty())
            .map(|(s, c)| {
                let all = c.samples.iter().map(sample_interval).chain(c.spans.iter().map(|x| (x.start, x.end)));
                (self.rank(m.id, *s), *s, Some(hours_covered(all, day)))
            })
            .collect();
        let Some(source) = choose(&detailed) else { return Vec::new() };
        let c = &sources[&source];
        // A stretch of a span is a sample whose value is its own length in hours.
        let from_spans: Vec<Sample> = c
            .spans
            .iter()
            .filter(|s| s.is(m.span_label.as_deref()))
            .flat_map(|s| pieces(s.start.max(day.start), s.end.min(day.end)))
            .collect();
        let samples = if c.spans.is_empty() { &c.samples } else { &from_spans };

        let mut by_bucket: BTreeMap<i64, Vec<Sample>> = BTreeMap::new();
        for s in samples {
            let (a, b) = sample_interval(s);
            let (a, b) = (a.max(day.start), b.min(day.end));
            let first = (a - day.start).num_seconds() / BUCKET_SECONDS;
            let last = if b > a { ((b - day.start).num_milliseconds() - 1) / (BUCKET_SECONDS * 1000) } else { first };
            for n in first..=last {
                by_bucket.entry(n).or_default().push(*s);
            }
        }
        by_bucket
            .into_iter()
            .filter_map(|(n, samples)| {
                let start = day.start + Duration::seconds(n * BUCKET_SECONDS);
                let value = sample_stat(&m.daily_stats[0], &samples, start, start + Duration::seconds(BUCKET_SECONDS))?;
                Some((start, value, source))
            })
            .collect()
    }
}

/// Cut a stretch into samples no longer than half a day, since a sample cannot exceed one day.
fn pieces(start: DateTime<Utc>, end: DateTime<Utc>) -> Vec<Sample> {
    let mut out = Vec::new();
    let mut at = start;
    while at < end {
        let secs = (end - at).num_seconds().clamp(1, 43_200);
        out.push(Sample { ts: at, width_s: Some(secs as i32), value: secs as f64 / 3600.0 });
        at += Duration::seconds(secs);
    }
    out
}

/// Mark every day that has data, so the whole history is recomputed.
pub async fn mark_all(pool: &PgPool, tz: Tz) -> Result<u64> {
    let done = sqlx::query(
        "INSERT INTO dirty_day
         SELECT generate_series(min(a), max(b), interval '1 day')::date FROM (
             SELECT min(ts AT TIME ZONE $1)::date a, max(ts AT TIME ZONE $1)::date b FROM sample
             UNION ALL SELECT min(start_ts AT TIME ZONE $1)::date, max(end_ts AT TIME ZONE $1)::date FROM span
             UNION ALL SELECT min(day), max(day) FROM daily
             UNION ALL SELECT min(day), max(day) FROM daily_override
         ) x HAVING min(a) IS NOT NULL
         ON CONFLICT (day) DO UPDATE SET day = excluded.day",
    )
    .bind(tz.name())
    .execute(pool)
    .await?;
    Ok(done.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn best_source_needs_reasonable_coverage() {
        // (priority, source, hours)
        assert_eq!(choose(&[(1, 10, Some(20)), (2, 20, Some(24))]), Some(10));
        assert_eq!(choose(&[(1, 10, Some(1)), (2, 20, Some(14))]), Some(20));
        assert_eq!(choose(&[(1, 10, None), (2, 20, Some(24))]), Some(10));
        assert_eq!(choose(&[]), None);
    }

    #[test]
    fn detail_is_scaled_only_within_reason() {
        assert_eq!(scale(Some(7000.0), 14000.0), Some(0.5));
        assert_eq!(scale(Some(7000.0), 100.0), None);
        assert_eq!(scale(Some(7000.0), 0.0), None);
        assert_eq!(scale(None, 100.0), None);
    }
}
