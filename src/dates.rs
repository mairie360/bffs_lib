//! Dates of the town halls. "Today" is the Paris calendar day, not the UTC one. Users type wall-clock times in the
//! time zone of their town hall while the APIs store UTC instants: every date/time crossing a BFF boundary goes through
//! [`wall_clock_to_utc`] and [`utc_to_wall_clock`], DST included.

use chrono::{
    DateTime, Datelike, Duration, NaiveDate, NaiveDateTime, NaiveTime, Offset, SecondsFormat,
    TimeZone, Utc,
};
use chrono_tz::Tz;

/// Time zone of the town halls.
pub const PARIS_TIME_ZONE: Tz = chrono_tz::Europe::Paris;

/// Calendar date (`YYYY-MM-DD`) of an instant in Europe/Paris.
#[must_use]
pub fn paris_date(at: DateTime<Utc>) -> String {
    at.with_timezone(&PARIS_TIME_ZONE)
        .format("%Y-%m-%d")
        .to_string()
}

/// Adds calendar days to a `YYYY-MM-DD` date; `None` when it is not a date.
#[must_use]
pub fn add_days(date: &str, days: i64) -> Option<String> {
    let parsed = NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()?;
    Some(
        (parsed + Duration::days(days))
            .format("%Y-%m-%d")
            .to_string(),
    )
}

/// `[today, today + days]` as `YYYY-MM-DD`, where today is the Europe/Paris day.
#[must_use]
pub fn paris_date_window(days: i64, at: DateTime<Utc>) -> (String, String) {
    let from = paris_date(at);
    let to = add_days(&from, days).unwrap_or_else(|| from.clone());
    (from, to)
}

fn offset_at(epoch_seconds: i64, tz: Tz) -> i64 {
    let instant = Utc
        .timestamp_opt(epoch_seconds, 0)
        .single()
        .unwrap_or_default();
    i64::from(
        tz.offset_from_utc_datetime(&instant.naive_utc())
            .fix()
            .local_minus_utc(),
    )
}

/// UTC instant (`YYYY-MM-DDTHH:MM:SSZ`) of a wall-clock `date` (`YYYY-MM-DD`) and `time` (`HH:MM[:SS]`) in `tz`: the
/// offset at the wall clock read as UTC, corrected once with the offset at that guess, like the former TypeScript
/// helper. In Europe/Paris (and any zone ahead of UTC) a time skipped by a DST jump resolves to the instant after the
/// jump and a repeated time to its second occurrence; zones behind UTC (America/...) resolve those times differently.
#[must_use]
pub fn wall_clock_to_utc(date: &str, time: &str, tz: Tz) -> Option<String> {
    let day = NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()?;
    let clock = NaiveTime::parse_from_str(time, "%H:%M:%S")
        .or_else(|_| NaiveTime::parse_from_str(time, "%H:%M"))
        .ok()?;
    let as_utc = NaiveDateTime::new(day, clock).and_utc().timestamp();
    let first_guess = as_utc - offset_at(as_utc, tz);
    let corrected = as_utc - offset_at(first_guess, tz);
    Some(
        Utc.timestamp_opt(corrected, 0)
            .single()?
            .to_rfc3339_opts(SecondsFormat::Secs, true),
    )
}

/// Parses an instant the way the APIs write them: RFC 3339, else a naive date-time or a date read as UTC.
#[must_use]
pub fn parse_instant(instant: &str) -> Option<DateTime<Utc>> {
    let text = instant.trim();
    if let Ok(parsed) = DateTime::parse_from_rfc3339(text) {
        return Some(parsed.with_timezone(&Utc));
    }
    for format in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M:%S%.f",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(text, format) {
            return Some(naive.and_utc());
        }
    }
    NaiveDate::parse_from_str(text, "%Y-%m-%d")
        .ok()
        .and_then(|date| date.and_hms_opt(0, 0, 0))
        .map(|naive| naive.and_utc())
}

/// Wall-clock date (`YYYY-MM-DD`) and time (`HH:MM`) shown in `tz` at an upstream UTC instant. A text that is not an
/// instant keeps what it carries.
#[must_use]
pub fn utc_to_wall_clock(instant: &str, tz: Tz) -> (String, String) {
    if let Some(at) = parse_instant(instant) {
        let local = at.with_timezone(&tz);
        return (
            local.format("%Y-%m-%d").to_string(),
            local.format("%H:%M").to_string(),
        );
    }
    let date: String = instant.chars().take(10).collect();
    let time = instant
        .find('T')
        .and_then(|index| instant.get(index + 1..index + 6))
        .filter(|time| {
            time.len() == 5
                && time.as_bytes()[2] == b':'
                && time
                    .bytes()
                    .enumerate()
                    .all(|(i, b)| i == 2 || b.is_ascii_digit())
        });
    (date, time.unwrap_or("00:00").to_owned())
}

/// Today's date (`YYYY-MM-DD`) in `tz`.
#[must_use]
pub fn zoned_today(now: DateTime<Utc>, tz: Tz) -> String {
    now.with_timezone(&tz).format("%Y-%m-%d").to_string()
}

/// First and last day (`YYYY-MM-DD`) of the month containing `date`.
#[must_use]
pub fn month_bounds(date: &str) -> Option<(String, String)> {
    let day = NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()?;
    let first = NaiveDate::from_ymd_opt(day.year(), day.month(), 1)?;
    let next = if day.month() == 12 {
        NaiveDate::from_ymd_opt(day.year() + 1, 1, 1)?
    } else {
        NaiveDate::from_ymd_opt(day.year(), day.month() + 1, 1)?
    };
    Some((
        first.format("%Y-%m-%d").to_string(),
        (next - Duration::days(1)).format("%Y-%m-%d").to_string(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text)
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn computes_paris_days() {
        assert_eq!(paris_date(at("2026-06-30T22:30:00Z")), "2026-07-01");
        assert_eq!(add_days("2026-02-28", 1).unwrap(), "2026-03-01");
        assert_eq!(add_days("bad", 1), None);
        assert_eq!(
            paris_date_window(7, at("2026-01-01T12:00:00Z")),
            ("2026-01-01".into(), "2026-01-08".into())
        );
        assert_eq!(
            zoned_today(at("2026-12-31T23:30:00Z"), PARIS_TIME_ZONE),
            "2027-01-01"
        );
        assert_eq!(
            month_bounds("2024-02-10").unwrap(),
            ("2024-02-01".into(), "2024-02-29".into())
        );
        assert_eq!(
            month_bounds("2026-12-10").unwrap(),
            ("2026-12-01".into(), "2026-12-31".into())
        );
    }

    #[test]
    fn converts_wall_clocks_across_dst() {
        assert_eq!(
            wall_clock_to_utc("2026-07-01", "14:00", PARIS_TIME_ZONE).unwrap(),
            "2026-07-01T12:00:00Z"
        );
        assert_eq!(
            wall_clock_to_utc("2026-01-15", "14:00:30", PARIS_TIME_ZONE).unwrap(),
            "2026-01-15T13:00:30Z"
        );
        // Skipped by the spring jump: the instant after it.
        assert_eq!(
            wall_clock_to_utc("2026-03-29", "02:30", PARIS_TIME_ZONE).unwrap(),
            "2026-03-29T01:30:00Z"
        );
        // Repeated in autumn: the second occurrence.
        assert_eq!(
            wall_clock_to_utc("2026-10-25", "02:30", PARIS_TIME_ZONE).unwrap(),
            "2026-10-25T01:30:00Z"
        );
        assert_eq!(wall_clock_to_utc("x", "14:00", PARIS_TIME_ZONE), None);
    }

    #[test]
    fn reads_upstream_instants() {
        assert_eq!(
            utc_to_wall_clock("2026-07-01T12:00:00Z", PARIS_TIME_ZONE),
            ("2026-07-01".into(), "14:00".into())
        );
        assert_eq!(
            utc_to_wall_clock("2026-01-15T13:00:00+00:00", PARIS_TIME_ZONE),
            ("2026-01-15".into(), "14:00".into())
        );
        assert_eq!(
            utc_to_wall_clock("2026-01-15T13:00:00", PARIS_TIME_ZONE),
            ("2026-01-15".into(), "14:00".into())
        );
        assert_eq!(
            utc_to_wall_clock("2026-01-15", PARIS_TIME_ZONE),
            ("2026-01-15".into(), "01:00".into())
        );
        assert_eq!(
            utc_to_wall_clock("nope", PARIS_TIME_ZONE),
            ("nope".into(), "00:00".into())
        );
        assert_eq!(
            utc_to_wall_clock("2026-13-45T25:61", PARIS_TIME_ZONE),
            ("2026-13-45".into(), "25:61".into())
        );
    }
}
