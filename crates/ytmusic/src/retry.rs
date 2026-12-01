//! Retry policy for the API calls: which failures are worth another attempt and how long to wait.
//!
//! The decisions are pure functions so they can be tested without a network; [`run`] only wires
//! them to a closure that makes one attempt.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::time::Duration;

use crate::Error;

/// Total tries per request, the first one included.
pub(crate) const MAX_ATTEMPTS: u32 = 3;

/// Wait before the second try; it doubles after every failure.
const BASE_DELAY: Duration = Duration::from_millis(500);
/// The exponential part never grows past this.
const MAX_BACKOFF: Duration = Duration::from_secs(8);
/// A `Retry-After` longer than this is not waited for: a UI thread should not sleep for
/// minutes, so the caller gets the rate-limit error right away instead.
pub(crate) const MAX_RETRY_AFTER: Duration = Duration::from_secs(10);

/// Why an attempt failed, as far as the retry decision is concerned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Failure {
    /// The request or the answer timed out.
    Timeout,
    /// Connection, DNS or I/O trouble before a complete answer arrived.
    Transport,
    /// The server answered with this HTTP status.
    Status(u16),
    /// The server refused the session data (visitor id, client version). Retrying the same
    /// request is useless; the caller refreshes the session and tries again itself.
    SessionRejected,
    /// Retrying cannot help (bad request, parse error, sign-in needed…).
    Permanent,
}

/// One failed attempt: how to treat it, what the server asked for, and the error to report if
/// it ends up being the last one.
#[derive(Debug)]
pub(crate) struct Failed {
    pub(crate) failure: Failure,
    /// Parsed `Retry-After`, in whole seconds.
    pub(crate) retry_after: Option<Duration>,
    pub(crate) error: Error,
}

impl Failed {
    pub(crate) fn permanent(error: Error) -> Self {
        Self {
            failure: Failure::Permanent,
            retry_after: None,
            error,
        }
    }
}

/// Statuses that usually clear up by themselves: request timeout, rate limit and server errors.
pub(crate) fn is_retryable_status(status: u16) -> bool {
    status == 408 || status == 429 || (500..=599).contains(&status)
}

fn is_retryable(failure: Failure) -> bool {
    match failure {
        Failure::Timeout | Failure::Transport => true,
        Failure::Status(status) => is_retryable_status(status),
        Failure::SessionRejected | Failure::Permanent => false,
    }
}

/// Whether to try again after `attempt` (1-based) failed.
///
/// Only idempotent reads are ever retried: repeating a write could do it twice.
pub(crate) fn should_retry(
    idempotent: bool,
    attempt: u32,
    failure: Failure,
    retry_after: Option<Duration>,
) -> bool {
    idempotent
        && attempt < MAX_ATTEMPTS
        && is_retryable(failure)
        && retry_after.is_none_or(|wait| wait <= MAX_RETRY_AFTER)
}

/// How long to sleep after `attempt` (1-based) failed.
///
/// Exponential (500 ms, 1 s, 2 s…) with "equal jitter": the delay is somewhere between half of
/// the exponential step and all of it, picked by `jitter` (0.0 to 1.0). A `Retry-After` from the
/// server is a floor.
pub(crate) fn backoff_delay(attempt: u32, retry_after: Option<Duration>, jitter: f64) -> Duration {
    let doublings = attempt.saturating_sub(1).min(10);
    let step = BASE_DELAY.saturating_mul(1 << doublings).min(MAX_BACKOFF);
    let jitter = if jitter.is_finite() {
        jitter.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let delay = step.mul_f64(0.5 + 0.5 * jitter);
    match retry_after {
        Some(wait) => delay.max(wait),
        None => delay,
    }
}

/// `Retry-After` as a whole number of seconds. The HTTP-date form is not supported and yields
/// `None`, which falls back to the plain backoff.
pub(crate) fn parse_retry_after(value: &str) -> Option<Duration> {
    let value = value.trim();
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    value.parse::<u64>().ok().map(Duration::from_secs)
}

/// A fraction in `0.0..1.0` that differs between calls (the std hasher is randomly seeded, which
/// saves a dependency just for jitter).
pub(crate) fn random_jitter() -> f64 {
    let bits = RandomState::new().build_hasher().finish();
    (bits >> 11) as f64 / (1u64 << 53) as f64
}

/// Runs `attempt` (given its 1-based number) until it succeeds, fails for good, or the tries run
/// out. `sleep` and `jitter` are parameters so tests do not wait.
pub(crate) fn run<T>(
    idempotent: bool,
    mut sleep: impl FnMut(Duration),
    mut jitter: impl FnMut() -> f64,
    mut attempt: impl FnMut(u32) -> Result<T, Failed>,
) -> Result<T, Failed> {
    let mut number = 1;
    loop {
        let failed = match attempt(number) {
            Ok(value) => return Ok(value),
            Err(failed) => failed,
        };
        if !should_retry(idempotent, number, failed.failure, failed.retry_after) {
            return Err(failed);
        }
        let delay = backoff_delay(number, failed.retry_after, jitter());
        log::debug!(
            "attempt {number}/{MAX_ATTEMPTS} failed ({:?}); retrying in {} ms",
            failed.failure,
            delay.as_millis()
        );
        sleep(delay);
        number += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failed(failure: Failure, retry_after: Option<Duration>) -> Failed {
        Failed {
            failure,
            retry_after,
            error: Error::Network(format!("{failure:?}")),
        }
    }

    #[test]
    fn timeouts_transport_errors_429_and_5xx_are_retried_for_reads() {
        for failure in [
            Failure::Timeout,
            Failure::Transport,
            Failure::Status(408),
            Failure::Status(429),
            Failure::Status(500),
            Failure::Status(502),
            Failure::Status(503),
            Failure::Status(504),
        ] {
            assert!(should_retry(true, 1, failure, None), "{failure:?}");
            assert!(should_retry(true, 2, failure, None), "{failure:?}");
        }
    }

    #[test]
    fn client_errors_and_session_problems_are_not_retried() {
        for failure in [
            Failure::Status(400),
            Failure::Status(401),
            Failure::Status(403),
            Failure::Status(404),
            Failure::SessionRejected,
            Failure::Permanent,
        ] {
            assert!(!should_retry(true, 1, failure, None), "{failure:?}");
        }
    }

    #[test]
    fn writes_are_never_retried() {
        for failure in [Failure::Timeout, Failure::Transport, Failure::Status(503)] {
            assert!(!should_retry(false, 1, failure, None), "{failure:?}");
        }
    }

    #[test]
    fn the_third_failure_is_final() {
        assert!(should_retry(true, MAX_ATTEMPTS - 1, Failure::Timeout, None));
        assert!(!should_retry(true, MAX_ATTEMPTS, Failure::Timeout, None));
    }

    #[test]
    fn a_long_retry_after_is_not_waited_for() {
        let short = Some(Duration::from_secs(3));
        let exact = Some(MAX_RETRY_AFTER);
        let long = Some(MAX_RETRY_AFTER + Duration::from_secs(1));
        assert!(should_retry(true, 1, Failure::Status(429), short));
        assert!(should_retry(true, 1, Failure::Status(429), exact));
        assert!(!should_retry(true, 1, Failure::Status(429), long));
    }

    #[test]
    fn backoff_doubles_and_jitter_stays_inside_the_step() {
        // Step 500 ms, then 1 s, then 2 s; the delay is 50 % to 100 % of the step.
        assert_eq!(backoff_delay(1, None, 0.0), Duration::from_millis(250));
        assert_eq!(backoff_delay(1, None, 1.0), Duration::from_millis(500));
        assert_eq!(backoff_delay(2, None, 0.0), Duration::from_millis(500));
        assert_eq!(backoff_delay(2, None, 1.0), Duration::from_millis(1000));
        assert_eq!(backoff_delay(3, None, 1.0), Duration::from_millis(2000));
        assert_eq!(backoff_delay(1, None, 0.5), Duration::from_millis(375));
    }

    #[test]
    fn backoff_is_capped_and_survives_odd_inputs() {
        assert_eq!(backoff_delay(40, None, 1.0), MAX_BACKOFF);
        assert_eq!(backoff_delay(0, None, 1.0), Duration::from_millis(500));
        assert_eq!(backoff_delay(1, None, f64::NAN), Duration::from_millis(250));
        assert_eq!(backoff_delay(1, None, 7.0), Duration::from_millis(500));
        assert_eq!(backoff_delay(1, None, -3.0), Duration::from_millis(250));
    }

    #[test]
    fn retry_after_is_a_floor_for_the_delay() {
        let wait = Some(Duration::from_secs(4));
        assert_eq!(backoff_delay(1, wait, 1.0), Duration::from_secs(4));
        // A tiny Retry-After does not shorten the backoff.
        let tiny = Some(Duration::from_millis(0));
        assert_eq!(backoff_delay(2, tiny, 1.0), Duration::from_millis(1000));
    }

    #[test]
    fn retry_after_accepts_whole_seconds_only() {
        assert_eq!(parse_retry_after("7"), Some(Duration::from_secs(7)));
        assert_eq!(parse_retry_after(" 120 "), Some(Duration::from_secs(120)));
        assert_eq!(parse_retry_after("0"), Some(Duration::ZERO));
        assert_eq!(parse_retry_after(""), None);
        assert_eq!(parse_retry_after("-5"), None);
        assert_eq!(parse_retry_after("1.5"), None);
        assert_eq!(parse_retry_after("Wed, 21 Oct 2026 07:28:00 GMT"), None);
        assert_eq!(parse_retry_after("99999999999999999999999"), None);
    }

    #[test]
    fn random_jitter_is_a_fraction() {
        for _ in 0..200 {
            let value = random_jitter();
            assert!((0.0..1.0).contains(&value), "{value}");
        }
    }

    #[test]
    fn run_returns_the_first_success_without_sleeping() {
        let mut slept = Vec::new();
        let result = run(true, |d| slept.push(d), || 0.0, |_| Ok::<_, Failed>(7));
        assert_eq!(result.unwrap(), 7);
        assert!(slept.is_empty());
    }

    #[test]
    fn run_retries_a_read_until_it_works() {
        let mut slept = Vec::new();
        let mut calls = Vec::new();
        let result = run(
            true,
            |d| slept.push(d),
            || 1.0,
            |n| {
                calls.push(n);
                if n < 3 {
                    Err(failed(Failure::Status(503), None))
                } else {
                    Ok("fine")
                }
            },
        );
        assert_eq!(result.unwrap(), "fine");
        assert_eq!(calls, vec![1, 2, 3]);
        assert_eq!(
            slept,
            vec![Duration::from_millis(500), Duration::from_millis(1000)]
        );
    }

    #[test]
    fn run_gives_up_after_three_attempts_with_the_last_error() {
        let mut calls = 0;
        let result: Result<(), Failed> = run(
            true,
            |_| {},
            || 0.0,
            |_| {
                calls += 1;
                Err(failed(Failure::Timeout, None))
            },
        );
        assert_eq!(calls, MAX_ATTEMPTS);
        assert_eq!(result.unwrap_err().failure, Failure::Timeout);
    }

    #[test]
    fn run_does_not_repeat_writes_or_permanent_errors() {
        let mut calls = 0;
        let result: Result<(), Failed> = run(
            false,
            |_| panic!("a write must not sleep"),
            || 0.0,
            |_| {
                calls += 1;
                Err(failed(Failure::Status(503), None))
            },
        );
        assert!(result.is_err());
        assert_eq!(calls, 1);

        let mut calls = 0;
        let result: Result<(), Failed> = run(
            true,
            |_| panic!("a permanent error must not sleep"),
            || 0.0,
            |_| {
                calls += 1;
                Err(Failed::permanent(Error::Parse("nope".into())))
            },
        );
        assert!(result.is_err());
        assert_eq!(calls, 1);
    }

    #[test]
    fn run_waits_for_a_short_retry_after_and_skips_a_long_one() {
        let mut slept = Vec::new();
        let _ = run(
            true,
            |d| slept.push(d),
            || 0.0,
            |n| {
                if n == 1 {
                    Err(failed(Failure::Status(429), Some(Duration::from_secs(5))))
                } else {
                    Ok(())
                }
            },
        );
        assert_eq!(slept, vec![Duration::from_secs(5)]);

        let mut calls = 0;
        let result: Result<(), Failed> = run(
            true,
            |_| panic!("must not wait a minute"),
            || 0.0,
            |_| {
                calls += 1;
                Err(failed(Failure::Status(429), Some(Duration::from_secs(60))))
            },
        );
        assert_eq!(calls, 1);
        assert_eq!(
            result.unwrap_err().retry_after,
            Some(Duration::from_secs(60))
        );
    }
}
