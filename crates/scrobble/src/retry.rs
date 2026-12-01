//! Small HTTP helpers shared by both services: `Retry-After` parsing and backoff.
//!
//! `Retry-After` is either a number of seconds or an HTTP date (`Wed, 21 Oct 2015 07:28:00
//! GMT`); a date in the past means "now".

use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The longest we ever wait for one `Retry-After` inside a client, in seconds.
pub(crate) const MAX_WAIT_SECS: u64 = 60;

/// How many seconds a `Retry-After` header asks us to wait, if we can read it.
pub(crate) fn parse_retry_after(value: &str, now: SystemTime) -> Option<u64> {
    let value = value.trim();
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(seconds);
    }
    let at = parse_http_date(value)?;
    let now = now.duration_since(UNIX_EPOCH).ok()?.as_secs() as i64;
    Some((at - now).max(0) as u64)
}

/// Seconds since the Unix epoch of an IMF-fixdate (`Sun, 06 Nov 1994 08:49:37 GMT`).
fn parse_http_date(value: &str) -> Option<i64> {
    let mut parts = value.split_whitespace();
    let weekday = parts.next()?;
    if !weekday.ends_with(',') {
        return None;
    }
    let day: i64 = parts.next()?.parse().ok()?;
    let month_name = parts.next()?;
    let month = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ]
    .iter()
    .position(|name| name.eq_ignore_ascii_case(month_name))? as i64
        + 1;
    let year: i64 = parts.next()?.parse().ok()?;
    let mut clock = parts.next()?.split(':');
    let hour: i64 = clock.next()?.parse().ok()?;
    let minute: i64 = clock.next()?.parse().ok()?;
    let second: i64 = clock.next()?.parse().ok()?;
    if parts.next()? != "GMT" || !(1..=31).contains(&day) || hour > 23 || minute > 59 || second > 60
    {
        return None;
    }

    // Days from the civil calendar to the Unix epoch.
    let shifted_year = if month <= 2 { year - 1 } else { year };
    let era = shifted_year.div_euclid(400);
    let year_of_era = shifted_year - era * 400;
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    Some(days * 86_400 + hour * 3_600 + minute * 60 + second)
}

/// How long the engine waits before trying a failed destination again.
///
/// Exponential backoff from 30 s, capped at 30 minutes: `30 s, 60 s, 120 s, …, 1800 s`.
pub(crate) fn backoff_delay(failures: u32) -> Duration {
    const BASE_SECS: u64 = 30;
    const CAP_SECS: u64 = 1_800;
    let shift = failures.min(6);
    Duration::from_secs((BASE_SECS << shift).min(CAP_SECS))
}

/// Percent-encodes everything but the unreserved characters of RFC 3986.
///
/// Local on purpose: the only encoding the crate needs (form bodies, path segments).
pub(crate) fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Builds an `application/x-www-form-urlencoded` body from ordered parameters.
pub(crate) fn form_body(params: &[(&str, &str)]) -> String {
    let mut body = String::new();
    for (index, (key, value)) in params.iter().enumerate() {
        if index > 0 {
            body.push('&');
        }
        body.push_str(&percent_encode(key));
        body.push('=');
        body.push_str(&percent_encode(value));
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_after_reads_seconds() {
        let now = UNIX_EPOCH + Duration::from_secs(1_000);
        assert_eq!(parse_retry_after("7", now), Some(7));
        assert_eq!(parse_retry_after(" 0 ", now), Some(0));
    }

    #[test]
    fn retry_after_reads_http_dates() {
        // 1994-11-06 08:49:37 UTC is 784111777 seconds after the epoch.
        let date = "Sun, 06 Nov 1994 08:49:37 GMT";
        assert_eq!(parse_http_date(date), Some(784_111_777));
        let now = UNIX_EPOCH + Duration::from_secs(784_111_777 - 12);
        assert_eq!(parse_retry_after(date, now), Some(12));
        let later = UNIX_EPOCH + Duration::from_secs(784_111_777 + 100);
        assert_eq!(parse_retry_after(date, later), Some(0));
    }

    #[test]
    fn retry_after_ignores_garbage() {
        let now = UNIX_EPOCH;
        assert_eq!(parse_retry_after("soon", now), None);
        assert_eq!(parse_retry_after("", now), None);
        assert_eq!(parse_retry_after("Sun, 06 Foo 1994 08:49:37 GMT", now), None);
    }

    #[test]
    fn backoff_grows_and_caps() {
        assert_eq!(backoff_delay(0), Duration::from_secs(30));
        assert_eq!(backoff_delay(1), Duration::from_secs(60));
        assert_eq!(backoff_delay(2), Duration::from_secs(120));
        assert_eq!(backoff_delay(100), Duration::from_secs(1_800));
    }

    #[test]
    fn form_bodies_encode_reserved_characters() {
        let body = form_body(&[("artist", "a&b"), ("track", "ñandú ✓")]);
        assert_eq!(body, "artist=a%26b&track=%C3%B1and%C3%BA%20%E2%9C%93");
    }
}
