//! Just enough about dates to tell whether an episode is out yet, and to say
//! when it will be. The services give times as `2026-12-22T12:55:00Z`.

use std::time::{SystemTime, UNIX_EPOCH};

const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

/// A year this far off is a service's way of writing "never".
const NEVER_YEAR: i64 = 9000;

struct Stamp {
    year: i64,
    month: u32,
    day: u32,
    seconds_into_day: i64,
}

fn read(text: &str) -> Option<Stamp> {
    let t = text.trim();
    let (date, time) = match t.split_once(['T', 't', ' ']) {
        Some((d, rest)) => (d, rest),
        None => (t, ""),
    };
    let mut parts = date.split('-');
    let year: i64 = parts.next()?.parse().ok()?;
    let month: u32 = parts.next()?.parse().ok()?;
    let day: u32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    // hours, minutes and whole seconds; a zone offset or fraction is dropped,
    // which is far finer than "is it out yet" needs
    let clock = time.trim_end_matches(['Z', 'z']);
    let mut seconds_into_day = 0i64;
    for (piece, weight) in clock.split(':').zip([3600i64, 60, 1]) {
        let digits: String = piece.chars().take_while(|c| c.is_ascii_digit()).collect();
        seconds_into_day += digits.parse::<i64>().unwrap_or(0) * weight;
    }
    Some(Stamp { year, month, day, seconds_into_day })
}

/// Days from 1970-01-01 to a calendar date.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (month as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Seconds since 1970 for a time the services wrote, taken as UTC.
pub fn parse(text: &str) -> Option<i64> {
    let s = read(text)?;
    Some(days_from_civil(s.year, s.month, s.day) * 86_400 + s.seconds_into_day)
}

/// Seconds since 1970, now.
pub fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// Whether a time the services wrote is still to come.
pub fn is_future(text: &str, now: i64) -> bool {
    parse(text).is_some_and(|at| at > now)
}

/// Whether a time is the far-off placeholder a service uses for "never".
pub fn is_never(text: &str) -> bool {
    read(text).is_some_and(|s| s.year >= NEVER_YEAR)
}

/// A date as "Dec 22", for a label. None for anything unreadable or "never".
pub fn short_day(text: &str) -> Option<String> {
    let s = read(text)?;
    (s.year < NEVER_YEAR).then(|| format!("{} {}", MONTHS[(s.month - 1) as usize], s.day))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_service_time_becomes_seconds_since_1970() {
        assert_eq!(parse("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse("2000-03-01T00:00:00Z"), Some(951_868_800));
        assert_eq!(parse("2026-12-22T12:55:00Z"), Some(1_797_944_100));
        assert_eq!(parse("2026-12-22"), parse("2026-12-22T00:00:00Z"));
        assert_eq!(parse("2024-02-29T23:59:59.500Z"), Some(1_709_251_199));
    }

    #[test]
    fn things_that_are_not_dates_are_not_read_as_one() {
        for text in ["", "null", "soon", "2026-13-01", "2026-00-10", "12/22/26", "2026-12"] {
            assert_eq!(parse(text), None, "{text:?}");
        }
    }

    #[test]
    fn an_episode_is_out_once_its_time_has_passed() {
        let now = parse("2026-12-12T18:00:00Z").unwrap();
        assert!(is_future("2026-12-22T12:55:00Z", now));
        assert!(!is_future("2026-12-12T17:59:59Z", now));
        assert!(!is_future("2026-10-06T12:55:06Z", now));
        assert!(!is_future("null", now), "no date means nothing is known to be holding it back");
    }

    #[test]
    fn a_date_is_shown_as_month_and_day() {
        assert_eq!(short_day("2026-12-22T12:55:00Z").as_deref(), Some("Dec 22"));
        assert_eq!(short_day("2027-01-05").as_deref(), Some("Jan 5"));
        assert_eq!(short_day("whenever"), None);
    }

    #[test]
    fn the_placeholder_for_never_is_recognised_and_not_shown_as_a_date() {
        assert!(is_never("9998-11-30T17:45:00Z"));
        assert!(!is_never("2026-03-27T15:00:00Z"));
        assert_eq!(short_day("9998-11-30T17:45:00Z"), None);
    }
}
