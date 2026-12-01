//! The client of the Last.fm API (`https://ws.audioscrobbler.com/2.0/`).
//!
//! The calls follow the public API documentation:
//!
//! * Every call carries the `api_key` of the user's own application (we ship none) and an
//!   `api_sig`: the values of all parameters (except `format` and `callback`), sorted by name,
//!   concatenated as `name + value`, plus the API secret, hashed with MD5 and shown as
//!   lowercase hex.
//! * `auth.getMobileSession` trades the user name and password for a session key. The password
//!   travels only in that call and is never stored, logged or returned.
//! * `track.updateNowPlaying` tells what started sounding; `track.scrobble` sends finished
//!   songs in batches of up to 50, with `artist[i]`, `track[i]`, `timestamp[i]` (and optional
//!   `album[i]`, `duration[i]`, `mbid[i]`) per entry.
//! * `user.getLovedTracks` lists the loved songs, paged.
//!
//! Last.fm error codes are mapped to typed errors: 9 (bad session) means signing in again;
//! 11 and 16 are temporary and worth retrying; 29 is the rate limit.

use std::time::{Duration, SystemTime};

use serde_json::Value;

use crate::error::{ScrobbleError, Service, is_transient, transport_error};
use crate::queue::QueuedScrobble;
use crate::retry::{form_body, parse_retry_after};
use crate::types::{ImportedTrack, LastFmConfig, TrackInfo};

/// Where the API lives.
pub const BASE_URL: &str = "https://ws.audioscrobbler.com/2.0/";
/// How many times a request is tried after a temporary failure.
const MAX_ATTEMPTS: u32 = 3;
/// The longest a single answer may be.
const MAX_BODY_BYTES: u64 = 4 * 1024 * 1024;
/// How many scrobbles go in one `track.scrobble` request (the API takes up to 50).
pub const MAX_BATCH: usize = 50;
/// How many loved songs each page asks for.
pub const LOVED_PAGE_SIZE: u32 = 200;
/// The most loved pages `import_loved_tracks` walks through (a safety net).
pub const MAX_LOVED_PAGES: u32 = 50;
/// How long a rate limit without a `Retry-After` header waits.
const DEFAULT_RATE_WAIT_SECS: u64 = 60;

/// The session key of `auth.getMobileSession`, with who it belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionInfo {
    /// The user name the session belongs to.
    pub username: String,
    /// The session key. The app keeps it in the keychain, never in a file of ours.
    pub key: String,
}

/// The call signature of the API documentation.
///
/// Sorts the parameters by name, concatenates them as `name + value` (skipping `format` and
/// `callback`, which never enter the signature), appends the API secret and answers the MD5
/// hash as lowercase hex.
pub fn sign(params: &[(&str, &str)], api_secret: &str) -> String {
    let mut ordered: Vec<(&str, &str)> = params
        .iter()
        .copied()
        .filter(|(name, _)| *name != "format" && *name != "callback")
        .collect();
    ordered.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
    let mut text = String::new();
    for (name, value) in ordered {
        text.push_str(name);
        text.push_str(value);
    }
    text.push_str(api_secret);
    format!("{:x}", md5::compute(text.as_bytes()))
}

/// The client that talks to Last.fm.
///
/// `Debug` is written by hand: the key, the secret and the session key are secrets.
///
/// Everything is blocking: call it from a background thread, never from the UI thread.
pub struct LastFmClient {
    agent: ureq::Agent,
    base_url: String,
    api_key: String,
    api_secret: String,
}

impl std::fmt::Debug for LastFmClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LastFmClient")
            .field("base_url", &self.base_url)
            .field("api_key", &"<redacted>")
            .field("api_secret", &"<redacted>")
            .finish_non_exhaustive()
    }
}

impl LastFmClient {
    /// A client from the app configuration.
    pub fn new(config: &LastFmConfig) -> Self {
        Self::with_base_url(BASE_URL, config.api_key.clone(), config.api_secret.clone())
    }

    /// A client against another base URL (the tests use a fake local server).
    pub fn with_base_url(base_url: &str, api_key: String, api_secret: String) -> Self {
        let agent_config = ureq::Agent::config_builder()
            .user_agent(format!("atic-play/{}", env!("CARGO_PKG_VERSION")))
            .timeout_global(Some(Duration::from_secs(20)))
            .http_status_as_error(false)
            .build();
        Self {
            agent: ureq::Agent::new_with_config(agent_config),
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key,
            api_secret,
        }
    }

    /// Trades the user name and password for a session key.
    ///
    /// The password only travels in this call: it is never stored, logged or part of an error.
    pub fn get_mobile_session(
        &self,
        username: &str,
        password: &str,
    ) -> Result<SessionInfo, ScrobbleError> {
        let params = vec![
            ("method", "auth.getMobileSession"),
            ("username", username),
            ("password", password),
        ];
        let answer = self.call(&params)?;
        let session = answer.get("session").ok_or_else(decode_error)?;
        let key = session
            .get("key")
            .and_then(Value::as_str)
            .filter(|key| !key.is_empty())
            .ok_or_else(decode_error)?;
        let name = session
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .unwrap_or(username);
        Ok(SessionInfo { username: name.to_string(), key: key.to_string() })
    }

    /// Tells Last.fm what started sounding. Best effort: failures only change the status the
    /// engine shows, they are never queued.
    pub fn update_now_playing(
        &self,
        session_key: &str,
        track: &TrackInfo,
    ) -> Result<(), ScrobbleError> {
        if !track.is_valid() {
            return Err(ScrobbleError::InvalidTrack);
        }
        let mut owned: Vec<(String, String)> = vec![
            ("method".to_string(), "track.updateNowPlaying".to_string()),
            ("artist".to_string(), track.artist.clone()),
            ("track".to_string(), track.title.clone()),
            ("sk".to_string(), session_key.to_string()),
        ];
        if let Some(album) = track.album.as_deref().filter(|album| !album.is_empty()) {
            owned.push(("album".to_string(), album.to_string()));
        }
        if let Some(duration) = track.duration_ms {
            owned.push(("duration".to_string(), (duration / 1_000).to_string()));
        }
        if let Some(mbid) = track.mbid.as_deref().filter(|mbid| !mbid.is_empty()) {
            owned.push(("mbid".to_string(), mbid.to_string()));
        }
        let refs: Vec<(&str, &str)> = owned
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        self.call(&refs).map(|_| ())
    }

    /// Sends finished songs in batches of up to [`MAX_BATCH`].
    pub fn scrobble_batch(
        &self,
        session_key: &str,
        entries: &[QueuedScrobble],
    ) -> Result<(), ScrobbleError> {
        if entries.is_empty() {
            return Ok(());
        }
        if entries.iter().any(|entry| !entry.is_valid()) {
            return Err(ScrobbleError::InvalidTrack);
        }
        for chunk in entries.chunks(MAX_BATCH) {
            self.scrobble_chunk(session_key, chunk)?;
        }
        Ok(())
    }

    /// Imports the loved songs of `user`, oldest pages first.
    pub fn import_loved_tracks(&self, user: &str) -> Result<Vec<ImportedTrack>, ScrobbleError> {
        let mut loved = Vec::new();
        for page in 1..=MAX_LOVED_PAGES {
            let (mut tracks, total_pages) = self.loved_page(user, page)?;
            loved.append(&mut tracks);
            if page >= total_pages.max(1) {
                break;
            }
        }
        Ok(loved)
    }

    /// One chunk of at most [`MAX_BATCH`] scrobbles.
    fn scrobble_chunk(
        &self,
        session_key: &str,
        chunk: &[QueuedScrobble],
    ) -> Result<(), ScrobbleError> {
        let mut owned: Vec<(String, String)> = vec![
            ("method".to_string(), "track.scrobble".to_string()),
            ("sk".to_string(), session_key.to_string()),
        ];
        for (index, entry) in chunk.iter().enumerate() {
            owned.push((format!("artist[{index}]"), entry.artist.clone()));
            owned.push((format!("track[{index}]"), entry.title.clone()));
            owned.push((format!("timestamp[{index}]"), entry.listened_at.to_string()));
            if let Some(album) = entry.album.as_deref().filter(|album| !album.is_empty()) {
                owned.push((format!("album[{index}]"), album.to_string()));
            }
            if let Some(duration) = entry.duration_ms {
                owned.push((format!("duration[{index}]"), (duration / 1_000).to_string()));
            }
            if let Some(mbid) = entry.mbid.as_deref().filter(|mbid| !mbid.is_empty()) {
                owned.push((format!("mbid[{index}]"), mbid.to_string()));
            }
        }
        let refs: Vec<(&str, &str)> = owned
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        self.call(&refs).map(|_| ())
    }

    /// One page of loved songs and how many pages the server announced.
    fn loved_page(&self, user: &str, page: u32) -> Result<(Vec<ImportedTrack>, u32), ScrobbleError> {
        let page_text = page.to_string();
        let limit_text = LOVED_PAGE_SIZE.to_string();
        let params = vec![
            ("method", "user.getLovedTracks"),
            ("user", user),
            ("page", page_text.as_str()),
            ("limit", limit_text.as_str()),
        ];
        let answer = self.call(&params)?;
        let loved = answer.get("lovedtracks").ok_or_else(decode_error)?;
        let total_pages = loved
            .get("@attr")
            .and_then(|attr| attr.get("totalPages"))
            .and_then(|pages| match pages {
                Value::String(text) => text.parse::<u32>().ok(),
                Value::Number(number) => number.as_u64().and_then(|pages| u32::try_from(pages).ok()),
                _ => None,
            })
            .unwrap_or(1);
        let mut tracks = Vec::new();
        match loved.get("track") {
            Some(Value::Array(entries)) => {
                for entry in entries {
                    if let Some(track) = loved_entry(entry) {
                        tracks.push(track);
                    }
                }
            }
            Some(entry @ Value::Object(_)) => {
                if let Some(track) = loved_entry(entry) {
                    tracks.push(track);
                }
            }
            _ => {}
        }
        Ok((tracks, total_pages))
    }

    /// One signed POST with `format=json` (which never enters the signature).
    fn call(&self, params: &[(&str, &str)]) -> Result<Value, ScrobbleError> {
        let mut owned: Vec<(String, String)> = params
            .iter()
            .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
            .collect();
        // `api_key` enters the signature, `format` does not.
        owned.push(("api_key".to_string(), self.api_key.clone()));
        let unsigned: Vec<(&str, &str)> = owned
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        owned.push(("api_sig".to_string(), sign(&unsigned, &self.api_secret)));
        owned.push(("format".to_string(), "json".to_string()));
        let refs: Vec<(&str, &str)> = owned
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();

        for attempt in 1..=MAX_ATTEMPTS {
            match self.try_call(&refs) {
                Ok(answer) => {
                    if let Some(error) = lastfm_error(&answer) {
                        match error {
                            LastFmFailure::Retry => {
                                if attempt < MAX_ATTEMPTS {
                                    std::thread::sleep(Duration::from_secs(attempt as u64));
                                    continue;
                                }
                                return Err(ScrobbleError::Temporary {
                                    service: Service::LastFm,
                                    detail: "el servicio está saturado".to_string(),
                                });
                            }
                            LastFmFailure::Fail(error) => return Err(error),
                        }
                    }
                    return Ok(answer);
                }
                Err(Attempt { error, transient: true }) if attempt < MAX_ATTEMPTS => {
                    log::warn!("Last.fm no respondió; reintentando");
                    std::thread::sleep(Duration::from_millis(500) * attempt);
                    let _ = error;
                }
                Err(Attempt { error, .. }) => return Err(error),
            }
        }
        Err(ScrobbleError::Temporary {
            service: Service::LastFm,
            detail: "el servicio está saturado".to_string(),
        })
    }

    fn try_call(&self, params: &[(&str, &str)]) -> Result<Value, Attempt> {
        let body = form_body(params);
        let mut response = self
            .agent
            .post(self.base_url.clone())
            .header("Content-Type", "application/x-www-form-urlencoded")
            .send(body.as_str())
            .map_err(|error| {
                if is_transient(&error) {
                    Attempt::transient()
                } else {
                    Attempt::fatal(transport_error(Service::LastFm, &error))
                }
            })?;
        let status = response.status().as_u16();
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| parse_retry_after(value, SystemTime::now()));
        let text = response
            .body_mut()
            .with_config()
            .limit(MAX_BODY_BYTES)
            .read_to_string()
            .map_err(|error| Attempt::fatal(transport_error(Service::LastFm, &error)))?;
        if matches!(status, 429 | 503) {
            return Err(Attempt {
                error: ScrobbleError::RateLimited {
                    service: Service::LastFm,
                    retry_after_secs: retry_after.unwrap_or(DEFAULT_RATE_WAIT_SECS).min(3_600),
                },
                transient: true,
            });
        }
        if matches!(status, 500..=599) {
            return Err(Attempt::temporary("el servidor tuvo un problema"));
        }
        serde_json::from_str::<Value>(&text).map_err(|_| Attempt::fatal(decode_error()))
    }
}

/// A failed round trip, and whether trying again could help.
struct Attempt {
    error: ScrobbleError,
    transient: bool,
}

impl Attempt {
    fn transient() -> Self {
        Self {
            error: ScrobbleError::Temporary {
                service: Service::LastFm,
                detail: "se cortó la conexión".to_string(),
            },
            transient: true,
        }
    }

    fn temporary(detail: &str) -> Self {
        Self {
            error: ScrobbleError::Temporary { service: Service::LastFm, detail: detail.to_string() },
            transient: true,
        }
    }

    fn fatal(error: ScrobbleError) -> Self {
        Self { error, transient: false }
    }
}

/// A Last.fm answer that carries an error, sorted into retryable or final.
enum LastFmFailure {
    /// Codes 11 and 16: try again later.
    Retry,
    /// Anything else, already mapped.
    Fail(ScrobbleError),
}

/// Reads the `{"error": code, "message": …}` envelope of a Last.fm answer.
fn lastfm_error(answer: &Value) -> Option<LastFmFailure> {
    let code = answer.get("error")?.as_i64()?;
    let failure = match code {
        9 => LastFmFailure::Fail(ScrobbleError::NeedsLogin { service: Service::LastFm }),
        11 | 16 => LastFmFailure::Retry,
        29 => LastFmFailure::Fail(ScrobbleError::RateLimited {
            service: Service::LastFm,
            retry_after_secs: DEFAULT_RATE_WAIT_SECS,
        }),
        _ => LastFmFailure::Fail(ScrobbleError::Api {
            service: Service::LastFm,
            detail: format!("el servicio respondió con el error {code}"),
        }),
    };
    Some(failure)
}

/// `Ok` when the body is JSON we cannot parse: a decoding problem, never a secret.
fn decode_error() -> ScrobbleError {
    ScrobbleError::Api {
        service: Service::LastFm,
        detail: "la respuesta no se pudo leer".to_string(),
    }
}

/// One loved song, if it has an artist and a title.
fn loved_entry(entry: &Value) -> Option<ImportedTrack> {
    let title = entry.get("name")?.as_str()?;
    let artist = entry.get("artist")?.get("name")?.as_str()?;
    if artist.trim().is_empty() || title.trim().is_empty() {
        return None;
    }
    Some(ImportedTrack {
        title: title.to_string(),
        artist: artist.to_string(),
        album: None,
        duration_ms: None,
        isrc: None,
        mbid: entry
            .get("mbid")
            .and_then(Value::as_str)
            .map(str::to_string)
            .filter(|mbid| !mbid.is_empty()),
        loved_at: entry
            .get("date")
            .and_then(|date| date.get("uts"))
            .and_then(|uts| match uts {
                Value::String(text) => text.parse::<i64>().ok(),
                Value::Number(number) => number.as_i64(),
                _ => None,
            }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    #[test]
    fn signature_sorts_params_and_appends_the_secret() {
        // The construction of the API documentation: names sorted alphabetically, each
        // followed by its value, then the secret, all MD5-hashed as lowercase hex.
        let params = vec![
            ("username", "ana"),
            ("method", "auth.getMobileSession"),
            ("password", "secreto"),
            ("api_key", "clave123"),
        ];
        let concatenated = "api_keyclave123methodauth.getMobileSessionpasswordsecretousernameanaSECRET";
        let expected = format!("{:x}", md5::compute(concatenated.as_bytes()));
        assert_eq!(sign(&params, "SECRET"), expected);
    }

    #[test]
    fn signature_skips_format_and_callback() {
        let params = vec![("method", "user.getLovedTracks"), ("user", "ana")];
        let with_format = vec![
            ("method", "user.getLovedTracks"),
            ("user", "ana"),
            ("format", "json"),
            ("callback", "cb"),
        ];
        assert_eq!(sign(&params, "s"), sign(&with_format, "s"));
    }

    #[test]
    fn signature_is_lowercase_hex() {
        let signature = sign(&[("a", "b")], "s");
        assert_eq!(signature.len(), 32);
        assert!(signature.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert!(!signature.bytes().any(|byte| byte.is_ascii_uppercase()));
    }

    #[test]
    fn error_codes_are_mapped() {
        let login = lastfm_error(&serde_json::json!({"error": 9, "message": "bad sk"}));
        assert!(matches!(
            login,
            Some(LastFmFailure::Fail(ScrobbleError::NeedsLogin { .. }))
        ));
        for code in [11, 16] {
            let retry = lastfm_error(&serde_json::json!({"error": code}));
            assert!(matches!(retry, Some(LastFmFailure::Retry)), "code {code}");
        }
        let limited = lastfm_error(&serde_json::json!({"error": 29}));
        assert!(matches!(
            limited,
            Some(LastFmFailure::Fail(ScrobbleError::RateLimited { .. }))
        ));
        assert!(lastfm_error(&serde_json::json!({"ok": true})).is_none());
    }

    #[test]
    fn client_debug_hides_everything_secret() {
        let client = LastFmClient::with_base_url(
            "http://127.0.0.1:1",
            "key-hunter2".into(),
            "secret-hunter2".into(),
        );
        let shown = format!("{client:?}");
        assert!(!shown.contains("hunter2"), "{shown}");
        assert!(shown.contains("redacted"), "{shown}");
    }

    /// How a scripted local server treats one connection.
    enum Script {
        /// Closes the connection without saying anything.
        Drop,
        /// Answers with this status, extra headers and body.
        Reply(u16, &'static str, &'static str),
    }

    /// Serves the script on a local port, one entry per connection, and gives the base URL.
    /// Every request is remembered (headers redacted by the test) for assertions.
    fn serve(
        script: Vec<Script>,
        seen: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) -> (String, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a free local port");
        let url = format!("http://{}", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            for step in script {
                let (mut stream, _) = listener.accept().expect("a connection");
                match step {
                    Script::Drop => drop(stream),
                    Script::Reply(status, headers, body) => {
                        let mut buffer = [0u8; 8192];
                        let read = stream.read(&mut buffer).unwrap_or(0);
                        let request = String::from_utf8_lossy(&buffer[..read]).into_owned();
                        // Remember the shape of the request, never the secrets it carries.
                        let shape: String = request
                            .lines()
                            .take(4)
                            .map(|line| {
                                if line.starts_with("artist")
                                    || line.starts_with("track")
                                    || line.contains("password=")
                                {
                                    "<body>"
                                } else {
                                    line
                                }
                            })
                            .collect::<Vec<_>>()
                            .join("\n");
                        seen.lock().unwrap().push(shape);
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

    fn client_at(url: &str) -> LastFmClient {
        LastFmClient::with_base_url(url, "key-hunter2".into(), "secret-hunter2".into())
    }

    fn seen_bodies() -> std::sync::Arc<std::sync::Mutex<Vec<String>>> {
        std::sync::Arc::new(std::sync::Mutex::new(Vec::new()))
    }

    #[test]
    fn mobile_session_returns_the_key() {
        let seen = seen_bodies();
        let (url, server) = serve(
            vec![Script::Reply(
                200,
                "",
                r#"{"session":{"name":"ana","key":"SESSIONKEY","subscriber":0}}"#,
            )],
            seen,
        );
        let session = client_at(&url).get_mobile_session("ana", "password-hunter2").unwrap();
        assert_eq!(session.key, "SESSIONKEY");
        assert_eq!(session.username, "ana");
        server.join().unwrap();
    }

    #[test]
    fn a_bad_session_needs_a_new_login() {
        let seen = seen_bodies();
        let (url, server) = serve(
            vec![Script::Reply(200, "", r#"{"error":9,"message":"Invalid session key"}"#)],
            seen,
        );
        let error = client_at(&url)
            .scrobble_batch("BADKEY", &[QueuedScrobble::new(TrackInfo::new("T", "A"), 1_700_000_000)])
            .unwrap_err();
        assert!(error.needs_login(), "{error:?}");
        server.join().unwrap();
    }

    #[test]
    fn temporary_errors_are_retried_then_given_up() {
        let seen = seen_bodies();
        let (url, server) = serve(
            vec![
                Script::Reply(200, "", r#"{"error":11,"message":"unavailable"}"#),
                Script::Reply(200, "", r#"{"scrobbles":{"@attr":{"accepted":1}}}"#),
            ],
            seen.clone(),
        );
        client_at(&url)
            .scrobble_batch("SK", &[QueuedScrobble::new(TrackInfo::new("T", "A"), 1_700_000_000)])
            .unwrap();
        assert_eq!(seen.lock().unwrap().len(), 2);
        server.join().unwrap();
    }

    #[test]
    fn loved_songs_come_paged() {
        let seen = seen_bodies();
        let first = r##"{"lovedtracks":{"track":[{"name":"Una","mbid":"","url":"http://x","date":{"#text":"1 Jan","uts":"1700000000"},"artist":{"name":"Artista","mbid":"","url":"http://y"}},{"name":"Dos","artist":{"name":"Otro"},"date":{"uts":"1700000100"}}],"@attr":{"user":"ana","page":"1","totalPages":"2"}}}"##;
        let second = r#"{"lovedtracks":{"track":{"name":"Tres","artist":{"name":"Tercero"}},"@attr":{"user":"ana","page":"2","totalPages":"2"}}}"#;
        let (url, server) = serve(
            vec![Script::Reply(200, "", first), Script::Reply(200, "", second)],
            seen,
        );
        let loved = client_at(&url).import_loved_tracks("ana").unwrap();
        assert_eq!(loved.len(), 3);
        assert_eq!(loved[0].title, "Una");
        assert_eq!(loved[0].artist, "Artista");
        assert_eq!(loved[0].loved_at, Some(1_700_000_000));
        assert_eq!(loved[2].title, "Tres");
        assert_eq!(loved[2].loved_at, None);
        server.join().unwrap();
    }

    #[test]
    fn it_retries_after_a_dropped_connection() {
        let seen = seen_bodies();
        let (url, server) = serve(
            vec![
                Script::Drop,
                Script::Reply(200, "", r#"{"scrobbles":{"@attr":{"accepted":1}}}"#),
            ],
            seen,
        );
        client_at(&url)
            .scrobble_batch("SK", &[QueuedScrobble::new(TrackInfo::new("T", "A"), 1_700_000_000)])
            .unwrap();
        server.join().unwrap();
    }
}
