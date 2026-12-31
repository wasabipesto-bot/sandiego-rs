//! Local calendar days. A day runs from local midnight to the next local midnight.
use chrono::{DateTime, Days, Duration, NaiveDate, NaiveTime, TimeZone, Utc};
use chrono_tz::Tz;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Day {
    pub date: NaiveDate,
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
}

/// First instant of a local date, also in zones whose clock change skips midnight.
pub fn start_of(tz: Tz, date: NaiveDate) -> DateTime<Utc> {
    let mut local = date.and_time(NaiveTime::MIN);
    loop {
        if let Some(t) = tz.from_local_datetime(&local).earliest() {
            return t.with_timezone(&Utc);
        }
        local += Duration::minutes(15);
    }
}

pub fn date_of(tz: Tz, ts: DateTime<Utc>) -> NaiveDate {
    ts.with_timezone(&tz).date_naive()
}

impl Day {
    pub fn new(tz: Tz, date: NaiveDate) -> Self {
        Day { date, start: start_of(tz, date), end: start_of(tz, date + Days::new(1)) }
    }
}

/// Every local date touched by `[start, end)`; a zero-length interval touches one.
pub fn touched(tz: Tz, start: DateTime<Utc>, end: DateTime<Utc>) -> Vec<NaiveDate> {
    let first = date_of(tz, start);
    let last = if end > start { date_of(tz, end - Duration::microseconds(1)) } else { first };
    first.iter_days().take_while(|d| *d <= last).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono_tz::America::New_York;

    fn d(s: &str) -> NaiveDate {
        s.parse().unwrap()
    }

    #[test]
    fn day_length_follows_clock_changes() {
        let hours = |s| {
            let day = Day::new(New_York, d(s));
            (day.end - day.start).num_hours()
        };
        assert_eq!(hours("2026-03-08"), 23);
        assert_eq!(hours("2026-06-01"), 24);
        assert_eq!(hours("2026-11-01"), 25);
    }

    #[test]
    fn midnight_belongs_to_the_new_day() {
        let day = Day::new(New_York, d("2026-06-01"));
        assert_eq!(date_of(New_York, day.start), d("2026-06-01"));
        assert_eq!(touched(New_York, day.start - Duration::hours(1), day.start), vec![d("2026-05-31")]);
        assert_eq!(touched(New_York, day.start - Duration::hours(1), day.start + Duration::seconds(1)).len(), 2);
    }
}
