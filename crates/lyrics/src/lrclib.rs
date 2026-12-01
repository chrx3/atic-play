//! The client of the LRCLIB public API (https://lrclib.net).
//!
//! Two endpoints do the work:
//!
//! - `GET /api/get` with the song signature: title, artist, album and duration. It answers `404`
//!   when it has nothing that matches.
//! - `GET /api/search` with keywords, up to 20 records that may match.

use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Deserialize;

use crate::clean;
use crate::lrc;
use crate::{Lyrics, Query};

/// Where the API lives.
const BASE_URL: &str = "https://lrclib.net";

/// How many times we try again when the server asks us to slow down.
const MAX_ATTEMPTS: u32 = 3;

/// The longest we ever wait for a `Retry-After`, in seconds.
const MAX_WAIT_SECS: u64 = 60;

/// The pause before trying again after a network hiccup; it grows with each attempt.
const NETWORK_BACKOFF: Duration = Duration::from_millis(500);

/// A pause between two requests, as the API docs ask for.
const REQUEST_DELAY: Duration = Duration::from_millis(200);

/// The most we buffer from one LRCLIB answer. Lyrics are kilobytes; this only stops a
/// runaway response from eating the memory.
const MAX_BODY_BYTES: u64 = 4 * 1024 * 1024;

/// How far a record can be from our song and still be a good match, in seconds.
const DURATION_TOLERANCE_SECS: f64 = 5.0;

/// Something went wrong talking to LRCLIB.
#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    #[error("network error: {0}")]
    Network(String),
    #[error("LRCLIB answered {status}: {message}")]
    Api { status: u16, message: String },
    #[error("LRCLIB answered something we could not read: {0}")]
    Decode(String),
}

/// One lyrics record, as LRCLIB sends it.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Record {
    #[serde(default)]
    pub id: i64,
    #[serde(rename = "trackName", default)]
    pub track_name: String,
    #[serde(rename = "artistName", default)]
    pub artist_name: String,
    #[serde(rename = "albumName", default)]
    pub album_name: Option<String>,
    #[serde(default)]
    pub duration: Option<f64>,
    #[serde(default)]
    pub instrumental: bool,
    #[serde(rename = "plainLyrics", default)]
    pub plain_lyrics: Option<String>,
    #[serde(rename = "syncedLyrics", default)]
    pub synced_lyrics: Option<String>,
}

impl Record {
    /// Does this record have anything we can show?
    fn has_content(&self) -> bool {
        self.instrumental || self.has_synced() || self.has_plain()
    }

    /// Are the words timed?
    fn has_synced(&self) -> bool {
        self.synced_lyrics
            .as_deref()
            .is_some_and(|text| !text.trim().is_empty())
    }

    /// Are there plain words?
    fn has_plain(&self) -> bool {
        self.plain_lyrics
            .as_deref()
            .is_some_and(|text| !text.trim().is_empty())
    }

    /// How far this record is from our song, in seconds. Unknown durations count as zero.
    fn distance_secs(&self, duration: Option<Duration>) -> f64 {
        match (self.duration, duration) {
            (Some(record), Some(ours)) => (record - ours.as_secs_f64()).abs(),
            _ => 0.0,
        }
    }

    /// Is this record from the album we are looking for?
    fn same_album(&self, album: Option<&str>) -> bool {
        match (album, self.album_name.as_deref()) {
            (Some(wanted), Some(found)) => wanted.eq_ignore_ascii_case(found),
            _ => false,
        }
    }

    /// The lyrics of this record, if it has any.
    pub(crate) fn lyrics(&self) -> Option<Lyrics> {
        if self.instrumental {
            return Some(Lyrics::Instrumental);
        }
        if self.has_synced() {
            let lines = lrc::parse(self.synced_lyrics.as_deref().unwrap_or_default());
            if !lines.is_empty() {
                return Some(Lyrics::Synced(lines));
            }
        }
        if self.has_plain() {
            return Some(Lyrics::Plain(
                self.plain_lyrics
                    .as_deref()
                    .unwrap_or_default()
                    .trim()
                    .to_string(),
            ));
        }
        None
    }
}

/// Where the song data comes from. The real one is [`Client`]; the tests use a fake.
pub(crate) trait Source {
    fn get(
        &self,
        track_name: &str,
        artist_name: &str,
        album_name: Option<&str>,
        duration: Option<Duration>,
    ) -> Result<Option<Record>, Error>;

    fn search(&self, track_name: &str, artist_name: &str) -> Result<Vec<Record>, Error>;
}

/// The client that talks to LRCLIB.
pub(crate) struct Client {
    agent: ureq::Agent,
    base_url: String,
}

/// What one HTTP round trip gave back.
struct Reply {
    status: u16,
    retry_after: Option<u64>,
    body: String,
}

/// A failed round trip, and whether trying again could help.
struct Failure {
    message: String,
    transient: bool,
}

impl Client {
    pub(crate) fn new() -> Self {
        Self::with_base_url(BASE_URL)
    }

    fn with_base_url(base_url: &str) -> Self {
        let config = ureq::Agent::config_builder()
            .user_agent(user_agent())
            .timeout_global(Some(Duration::from_secs(20)))
            .http_status_as_error(false)
            .build();
        Self {
            agent: ureq::Agent::new_with_config(config),
            base_url: base_url.trim_end_matches('/').to_string(),
        }
    }

    /// The client every lookup shares, so the connection to LRCLIB is reused.
    pub(crate) fn shared() -> &'static Client {
        static SHARED: OnceLock<Client> = OnceLock::new();
        SHARED.get_or_init(Client::new)
    }

    /// One GET, with no retries.
    fn try_once(&self, path: &str, params: &[(&str, String)]) -> Result<Reply, Failure> {
        let mut request = self.agent.get(format!("{}{path}", self.base_url));
        for (key, value) in params {
            request = request.query(*key, value.as_str());
        }

        let mut response = request.call().map_err(failure)?;
        let status = response.status().as_u16();
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| parse_retry_after(value, SystemTime::now()));
        let body = response
            .body_mut()
            .with_config()
            .limit(MAX_BODY_BYTES)
            .read_to_string()
            .map_err(failure)?;
        Ok(Reply {
            status,
            retry_after,
            body,
        })
    }

    /// Does a GET and gives back the status and the body. It waits and tries again when the
    /// server asks us to slow down (`429`, `503`) and after a network hiccup.
    fn get_json(&self, path: &str, params: &[(&str, String)]) -> Result<(u16, String), Error> {
        for attempt in 1..=MAX_ATTEMPTS {
            let is_last = attempt == MAX_ATTEMPTS;
            match self.try_once(path, params) {
                Ok(reply) => {
                    if matches!(reply.status, 429 | 503) && !is_last {
                        let wait = reply
                            .retry_after
                            .unwrap_or(if reply.status == 503 { 1 } else { 5 });
                        log::warn!(
                            "LRCLIB answered {}; waiting {wait}s before trying again",
                            reply.status
                        );
                        std::thread::sleep(Duration::from_secs(wait.min(MAX_WAIT_SECS)));
                        continue;
                    }
                    return Ok((reply.status, reply.body));
                }
                Err(error) if error.transient && !is_last => {
                    log::warn!("LRCLIB request failed ({}); trying again", error.message);
                    std::thread::sleep(NETWORK_BACKOFF * attempt);
                }
                Err(error) => return Err(Error::Network(error.message)),
            }
        }

        Err(Error::Api {
            status: 429,
            message: "too many requests".to_string(),
        })
    }
}

impl Source for Client {
    /// Looks for the song by its signature. `Ok(None)` means "no exact match".
    fn get(
        &self,
        track_name: &str,
        artist_name: &str,
        album_name: Option<&str>,
        duration: Option<Duration>,
    ) -> Result<Option<Record>, Error> {
        let mut params = vec![
            ("track_name", track_name.to_string()),
            ("artist_name", artist_name.to_string()),
        ];
        if let Some(album) = album_name {
            params.push(("album_name", album.to_string()));
        }
        if let Some(duration) = duration {
            // LRCLIB only accepts durations between 1 and 3600 seconds.
            let seconds = duration.as_secs_f64().round();
            if (1.0..=3600.0).contains(&seconds) {
                params.push(("duration", seconds.to_string()));
            }
        }

        let (status, body) = self.get_json("/api/get", &params)?;
        match status {
            200 => serde_json::from_str::<Record>(&body)
                .map(Some)
                .map_err(|e| Error::Decode(e.to_string())),
            404 => Ok(None),
            status => Err(Error::Api {
                status,
                message: error_message(&body),
            }),
        }
    }

    /// Looks for the song by keywords.
    fn search(&self, track_name: &str, artist_name: &str) -> Result<Vec<Record>, Error> {
        let params = vec![
            ("track_name", track_name.to_string()),
            ("artist_name", artist_name.to_string()),
        ];

        let (status, body) = self.get_json("/api/search", &params)?;
        match status {
            200 => {
                serde_json::from_str::<Vec<Record>>(&body).map_err(|e| Error::Decode(e.to_string()))
            }
            status => Err(Error::Api {
                status,
                message: error_message(&body),
            }),
        }
    }
}

/// Turns a `ureq` error into a [`Failure`]. Dropped connections are worth another try; a
/// timeout already cost us the whole wait, and the rest will not fix itself.
fn failure(error: ureq::Error) -> Failure {
    let transient = matches!(
        error,
        ureq::Error::Io(_) | ureq::Error::ConnectionFailed
    );
    Failure {
        message: error.to_string(),
        transient,
    }
}

/// How many seconds a `Retry-After` header asks us to wait. It is either a number of seconds or
/// an HTTP date (`Wed, 21 Oct 2015 07:28:00 GMT`); a date in the past means "now".
fn parse_retry_after(value: &str, now: SystemTime) -> Option<u64> {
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

/// The `User-Agent` we send, so LRCLIB knows who is calling.
fn user_agent() -> String {
    format!(
        "atic-play/{} (https://github.com/chrx3/atic-play)",
        env!("CARGO_PKG_VERSION")
    )
}

/// The `message` field of the JSON error body, when there is one.
fn error_message(body: &str) -> String {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|value| {
            value
                .get("message")
                .and_then(|message| message.as_str())
                .map(str::to_string)
        })
        .unwrap_or_else(|| body.chars().take(200).collect())
}

/// Looks for the lyrics of a song in LRCLIB.
pub(crate) fn fetch(query: &Query) -> Result<Option<Lyrics>, Error> {
    fetch_from(Client::shared(), query, REQUEST_DELAY)
}

/// The lookup itself, over any [`Source`]. `delay` is the pause between two requests.
fn fetch_from(
    source: &dyn Source,
    query: &Query,
    delay: Duration,
) -> Result<Option<Lyrics>, Error> {
    let title = clean::title(query.title);
    let artist = clean::artist(query.artist);
    if title.is_empty() || artist.is_empty() {
        return Ok(None);
    }

    let album = query
        .album
        .map(clean::album)
        .filter(|album| !album.is_empty());

    // LRCLIB matches the artist as one name: `Tyler, The Creator` is one artist, but `A, B` is
    // usually two. So we ask with the whole name first and, only if that finds nothing, with the
    // first artist alone.
    for (attempt, candidate) in clean::artist_candidates(&artist).into_iter().enumerate() {
        if attempt > 0 {
            std::thread::sleep(delay);
        }
        if let Some(lyrics) = lookup(source, &title, candidate, album.as_deref(), query, delay)? {
            return Ok(Some(lyrics));
        }
    }
    Ok(None)
}

/// Asks LRCLIB about one artist name: the exact match first, then the search.
fn lookup(
    source: &dyn Source,
    title: &str,
    artist: &str,
    album: Option<&str>,
    query: &Query,
    delay: Duration,
) -> Result<Option<Lyrics>, Error> {
    // 1. The exact match: title, artist, album and duration. A record without any words is not
    // the end of the road: the search may know a better one. Neither is a record from another
    // version of the song: like the fuzzy match below, the exact one must be within the
    // duration tolerance when our duration is known.
    let exact = source.get(title, artist, album, query.duration)?;
    let close_enough = query.duration.is_none_or(|ours| {
        exact.as_ref().is_none_or(|record| record.distance_secs(Some(ours)) <= DURATION_TOLERANCE_SECS)
    });
    if close_enough && let Some(record) = exact
        && let Some(lyrics) = record.lyrics()
    {
        return Ok(Some(lyrics));
    }

    // 2. The fuzzy match: the same words, but we pick the closest record ourselves.
    std::thread::sleep(delay);
    let records = source.search(title, artist)?;
    let best = pick_best(&records, query.duration, album);
    if let Some(record) = best {
        log::debug!(
            "LRCLIB matched \"{}\" by {} (id {})",
            record.track_name,
            record.artist_name,
            record.id
        );
    }
    Ok(best.and_then(Record::lyrics))
}

/// Picks the record that fits our song the best.
///
/// When we know how long the song is, records that are more than five seconds apart are set
/// aside: they are usually another version of the song, and its timed lines would drift. If none
/// is close enough there are no lyrics: nothing is better than the wrong ones. Among the rest we
/// prefer the ones with timed words, and then the closest in time and in album. When the duration
/// is unknown there is nothing to compare, so every record with words counts.
pub(crate) fn pick_best<'a>(
    records: &'a [Record],
    duration: Option<Duration>,
    album: Option<&str>,
) -> Option<&'a Record> {
    let mut candidates: Vec<&Record> = records
        .iter()
        .filter(|r| r.has_content())
        .filter(|r| {
            duration.is_none() || r.distance_secs(duration) <= DURATION_TOLERANCE_SECS
        })
        .collect();

    candidates.sort_by(|a, b| {
        b.has_synced()
            .cmp(&a.has_synced())
            .then_with(|| {
                a.distance_secs(duration)
                    .partial_cmp(&b.distance_secs(duration))
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| b.same_album(album).cmp(&a.same_album(album)))
            .then_with(|| a.id.cmp(&b.id))
    });
    candidates.first().copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn records(json: &str) -> Vec<Record> {
        serde_json::from_str(json).expect("the fixture must be valid JSON")
    }

    const SEARCH_RESULTS: &str = include_str!("../tests/fixtures/search_results.json");

    #[test]
    fn reads_the_search_results() {
        let records = records(SEARCH_RESULTS);
        assert_eq!(records.len(), 5);
        assert_eq!(records[0].track_name, "Bohemian Rhapsody");
        assert_eq!(records[0].artist_name, "Queen");
        assert_eq!(records[0].duration, Some(355.0));
        assert!(records[0].has_synced());
        assert!(records[1].has_plain());
        assert!(!records[1].has_synced());
        assert!(records[2].instrumental);
    }

    #[test]
    fn picks_the_closest_record() {
        let records = records(SEARCH_RESULTS);
        let best = pick_best(&records, Some(Duration::from_secs(355)), None).expect("a record");
        assert_eq!(best.id, 1);
    }

    #[test]
    fn prefers_timed_words_over_a_closer_one() {
        let records = records(SEARCH_RESULTS);
        // The synced record is two seconds farther away, but it is the one we want.
        let best = pick_best(&records, Some(Duration::from_secs(357)), None).expect("a record");
        assert_eq!(best.id, 1);
    }

    #[test]
    fn drops_records_that_are_too_far_away() {
        let records = records(SEARCH_RESULTS);
        // Only the instrumental record (120 s) is within five seconds of this one.
        let best = pick_best(&records, Some(Duration::from_secs(121)), None).expect("a record");
        assert_eq!(best.id, 3);
        assert!(best.distance_secs(Some(Duration::from_secs(121))) <= DURATION_TOLERANCE_SECS);
    }

    #[test]
    fn without_a_record_in_tolerance_there_are_no_lyrics() {
        let records = records(SEARCH_RESULTS);
        // The closest one is 55 seconds away: another version, so nothing is better.
        assert!(pick_best(&records, Some(Duration::from_secs(300)), None).is_none());
        // Just past the tolerance on both sides of the 355-357 s records.
        assert!(pick_best(&records, Some(Duration::from_secs(363)), None).is_none());
        assert!(pick_best(&records, Some(Duration::from_secs(362)), None).is_some());
    }

    #[test]
    fn without_a_duration_it_takes_the_first_that_has_words() {
        let records = records(SEARCH_RESULTS);
        let best = pick_best(&records, None, None).expect("a record");
        assert_eq!(best.id, 1);
    }

    #[test]
    fn the_album_breaks_the_tie() {
        let all = records(SEARCH_RESULTS);
        // Only the records without timed words, so the album is what decides.
        let plain: Vec<Record> = all.into_iter().filter(|r| !r.has_synced()).collect();
        let best = pick_best(&plain, Some(Duration::from_secs(356)), Some("Queen Rocks"))
            .expect("a record");
        assert_eq!(best.id, 5);
    }

    #[test]
    fn a_record_without_words_is_not_chosen() {
        let records = vec![Record {
            id: 9,
            track_name: "Nothing".to_string(),
            artist_name: "Nobody".to_string(),
            album_name: None,
            duration: Some(100.0),
            instrumental: false,
            plain_lyrics: None,
            synced_lyrics: None,
        }];
        assert!(pick_best(&records, None, None).is_none());
    }

    #[test]
    fn the_user_agent_says_who_we_are() {
        let agent = user_agent();
        assert!(agent.starts_with("atic-play/"));
        assert!(agent.contains("https://github.com/chrx3/atic-play"));
    }

    use std::cell::RefCell;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    const SYNCED_LRC: &str = "[00:01.00]Hello\n[00:05.00]There";

    fn record_with(synced: Option<&str>, plain: Option<&str>, duration: f64) -> Record {
        Record {
            id: 1,
            track_name: "Song".to_string(),
            artist_name: "Artist".to_string(),
            album_name: None,
            duration: Some(duration),
            instrumental: false,
            plain_lyrics: plain.map(str::to_string),
            synced_lyrics: synced.map(str::to_string),
        }
    }

    /// A source that answers from lists and remembers what it was asked.
    #[derive(Default)]
    struct FakeSource {
        get_answers: RefCell<Vec<Option<Record>>>,
        search_answers: RefCell<Vec<Vec<Record>>>,
        calls: RefCell<Vec<String>>,
    }

    impl Source for FakeSource {
        fn get(
            &self,
            _track: &str,
            artist: &str,
            _album: Option<&str>,
            _duration: Option<Duration>,
        ) -> Result<Option<Record>, Error> {
            self.calls.borrow_mut().push(format!("get:{artist}"));
            Ok(self.get_answers.borrow_mut().remove(0))
        }

        fn search(&self, _track: &str, artist: &str) -> Result<Vec<Record>, Error> {
            self.calls.borrow_mut().push(format!("search:{artist}"));
            Ok(self.search_answers.borrow_mut().remove(0))
        }
    }

    fn query<'a>(artist: &'a str, seconds: u64) -> Query<'a> {
        Query {
            title: "Song",
            artist,
            album: None,
            duration: Some(Duration::from_secs(seconds)),
        }
    }

    #[test]
    fn a_get_without_words_still_tries_the_search() {
        let source = FakeSource::default();
        source
            .get_answers
            .borrow_mut()
            .push(Some(record_with(None, None, 200.0)));
        source
            .search_answers
            .borrow_mut()
            .push(vec![record_with(Some(SYNCED_LRC), None, 201.0)]);

        let lyrics = fetch_from(&source, &query("Artist", 200), Duration::ZERO).unwrap();
        assert!(matches!(lyrics, Some(Lyrics::Synced(_))));
        assert_eq!(*source.calls.borrow(), vec!["get:Artist", "search:Artist"]);
    }

    #[test]
    fn a_get_with_words_skips_the_search() {
        let source = FakeSource::default();
        source
            .get_answers
            .borrow_mut()
            .push(Some(record_with(None, Some("words"), 200.0)));

        let lyrics = fetch_from(&source, &query("Artist", 200), Duration::ZERO).unwrap();
        assert_eq!(lyrics, Some(Lyrics::Plain("words".to_string())));
        assert_eq!(*source.calls.borrow(), vec!["get:Artist"]);
    }

    #[test]
    fn a_get_from_another_version_falls_through_to_the_search() {
        let source = FakeSource::default();
        // The exact match is a minute longer: another version, so the search still runs.
        source
            .get_answers
            .borrow_mut()
            .push(Some(record_with(Some(SYNCED_LRC), None, 260.0)));
        source
            .search_answers
            .borrow_mut()
            .push(vec![record_with(Some(SYNCED_LRC), None, 201.0)]);

        let lyrics = fetch_from(&source, &query("Artist", 200), Duration::ZERO).unwrap();
        assert!(matches!(lyrics, Some(Lyrics::Synced(_))));
        assert_eq!(*source.calls.borrow(), vec!["get:Artist", "search:Artist"]);
    }

    #[test]
    fn a_distant_get_is_accepted_when_the_duration_is_unknown() {
        let source = FakeSource::default();
        source
            .get_answers
            .borrow_mut()
            .push(Some(record_with(None, Some("words"), 260.0)));
        let no_duration = Query {
            title: "Song",
            artist: "Artist",
            album: None,
            duration: None,
        };

        let lyrics = fetch_from(&source, &no_duration, Duration::ZERO).unwrap();
        assert_eq!(lyrics, Some(Lyrics::Plain("words".to_string())));
        assert_eq!(*source.calls.borrow(), vec!["get:Artist"]);
    }

    #[test]
    fn it_asks_with_the_whole_artist_first_and_then_the_first_one() {
        let source = FakeSource::default();
        // Whole name: nothing. First artist: found.
        source.get_answers.borrow_mut().push(None);
        source.search_answers.borrow_mut().push(Vec::new());
        source
            .get_answers
            .borrow_mut()
            .push(Some(record_with(None, Some("words"), 200.0)));

        let lyrics = fetch_from(&source, &query("Tyler, The Creator", 200), Duration::ZERO)
            .unwrap();
        assert!(lyrics.is_some());
        assert_eq!(
            *source.calls.borrow(),
            vec!["get:Tyler, The Creator", "search:Tyler, The Creator", "get:Tyler"]
        );
    }

    #[test]
    fn it_does_not_ask_the_first_artist_when_the_whole_name_works() {
        let source = FakeSource::default();
        source
            .get_answers
            .borrow_mut()
            .push(Some(record_with(None, Some("words"), 200.0)));

        fetch_from(&source, &query("Simon & Garfunkel", 200), Duration::ZERO).unwrap();
        assert_eq!(*source.calls.borrow(), vec!["get:Simon & Garfunkel"]);
    }

    #[test]
    fn a_far_version_gives_no_lyrics_after_both_attempts() {
        let source = FakeSource::default();
        for _ in 0..2 {
            source.get_answers.borrow_mut().push(None);
            source
                .search_answers
                .borrow_mut()
                .push(vec![record_with(Some(SYNCED_LRC), None, 260.0)]);
        }

        let lyrics = fetch_from(&source, &query("A, B", 200), Duration::ZERO).unwrap();
        assert_eq!(lyrics, None);
        assert_eq!(source.calls.borrow().len(), 4);
    }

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
        // A date in the past means "now".
        let later = UNIX_EPOCH + Duration::from_secs(784_111_777 + 100);
        assert_eq!(parse_retry_after(date, later), Some(0));
        // Leap years and the start of March.
        assert_eq!(
            parse_http_date("Thu, 29 Feb 2024 00:00:00 GMT"),
            Some(1_709_164_800)
        );
        assert_eq!(
            parse_http_date("Fri, 01 Mar 2024 00:00:00 GMT"),
            Some(1_709_251_200)
        );
    }

    #[test]
    fn retry_after_ignores_garbage() {
        let now = UNIX_EPOCH;
        assert_eq!(parse_retry_after("soon", now), None);
        assert_eq!(parse_retry_after("", now), None);
        assert_eq!(parse_retry_after("Sun, 06 Foo 1994 08:49:37 GMT", now), None);
        assert_eq!(parse_retry_after("Sun, 06 Nov 1994 08:49:37 PST", now), None);
    }

    /// How a scripted local server treats one connection.
    enum Script {
        /// Closes the connection without saying anything.
        Drop,
        /// Answers with this status, extra headers and body.
        Reply(u16, &'static str, &'static str),
    }

    /// Serves the script on a local port, one entry per connection, and gives the base URL.
    fn serve(script: Vec<Script>) -> (String, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a free local port");
        let url = format!("http://{}", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            for step in script {
                let (mut stream, _) = listener.accept().expect("a connection");
                match step {
                    Script::Drop => drop(stream),
                    Script::Reply(status, headers, body) => {
                        let mut buffer = [0u8; 2048];
                        let _ = stream.read(&mut buffer);
                        let reply = format!(
                            "HTTP/1.1 {status} X\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(reply.as_bytes());
                    }
                }
            }
        });
        (url, handle)
    }

    const OK_BODY: &str = r#"{"id":1,"trackName":"S","artistName":"A","duration":10.0,"instrumental":false,"plainLyrics":"hi","syncedLyrics":null}"#;

    #[test]
    fn it_waits_and_retries_after_a_429_with_a_retry_after_date() {
        let (url, server) = serve(vec![
            Script::Reply(
                429,
                "Retry-After: Sun, 06 Nov 1994 08:49:37 GMT\r\n",
                "{}",
            ),
            Script::Reply(200, "", OK_BODY),
        ]);
        let client = Client::with_base_url(&url);
        let record = client.get("S", "A", None, None).unwrap().expect("a record");
        assert_eq!(record.plain_lyrics.as_deref(), Some("hi"));
        server.join().unwrap();
    }

    #[test]
    fn it_retries_after_a_dropped_connection() {
        let (url, server) = serve(vec![Script::Drop, Script::Reply(200, "", OK_BODY)]);
        let client = Client::with_base_url(&url);
        let record = client.get("S", "A", None, None).unwrap().expect("a record");
        assert_eq!(record.id, 1);
        server.join().unwrap();
    }

    #[test]
    fn a_404_is_not_retried() {
        let (url, server) = serve(vec![Script::Reply(404, "", "{}")]);
        let client = Client::with_base_url(&url);
        assert!(client.get("S", "A", None, None).unwrap().is_none());
        server.join().unwrap();
    }

    #[test]
    fn it_gives_up_with_a_429_after_the_last_attempt() {
        let (url, server) = serve(vec![
            Script::Reply(429, "Retry-After: 0\r\n", r#"{"message":"slow down"}"#),
            Script::Reply(429, "Retry-After: 0\r\n", r#"{"message":"slow down"}"#),
            Script::Reply(429, "Retry-After: 0\r\n", r#"{"message":"slow down"}"#),
        ]);
        let client = Client::with_base_url(&url);
        let error = client.get("S", "A", None, None).unwrap_err();
        assert!(matches!(error, Error::Api { status: 429, .. }));
        server.join().unwrap();
    }

    #[test]
    fn a_runaway_answer_is_rejected_instead_of_filling_the_memory() {
        let big: &'static str = Box::leak("x".repeat(5 * 1024 * 1024).into_boxed_str());
        let (url, server) = serve(vec![Script::Reply(200, "", big)]);
        let client = Client::with_base_url(&url);
        let error = client.get("S", "A", None, None).unwrap_err();
        assert!(matches!(error, Error::Network(_)), "got {error:?}");
        server.join().unwrap();
    }
}
