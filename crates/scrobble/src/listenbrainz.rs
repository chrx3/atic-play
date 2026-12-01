//! The client of the ListenBrainz API (`https://listenbrainz.org`).
//!
//! What the crate uses, following the public API documentation:
//!
//! * `GET /1/validate-token` answers whether the token is valid and who it belongs to.
//! * `POST /1/submit-listens` takes `playing_now` (what is sounding), `single` (one finished
//!   song) or `import` (a batch of finished songs, up to 1000 per request).
//! * `GET /1/feedback/user/{user}/get-feedback?score=1` lists the loved songs, paged.
//!
//! The token travels in the `Authorization: Token <token>` header and never in a URL, a log or
//! an error. Requests are spaced at least one second apart, as asked, and `429` answers are
//! honored through their `Retry-After` header.

use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::error::{ScrobbleError, Service, is_transient, transport_error};
use crate::queue::QueuedScrobble;
use crate::retry::{MAX_WAIT_SECS, parse_retry_after};
use crate::types::{ImportedTrack, ListenBrainzConfig, PLAYER_NAME, TrackInfo};

/// Where the API lives.
pub const BASE_URL: &str = "https://api.listenbrainz.org";
/// How many times a request is tried when the server asks us to slow down.
const MAX_ATTEMPTS: u32 = 3;
/// The longest a single answer may be. Listens are kilobytes; this only stops a runaway
/// response from eating the memory.
const MAX_BODY_BYTES: u64 = 4 * 1024 * 1024;
/// The pause between two requests, as the API documentation asks for.
pub(crate) const MIN_REQUEST_INTERVAL: Duration = Duration::from_millis(1_000);
/// How many listens go in one `submit-listens` request (the API takes up to 1000).
pub const MAX_BATCH: usize = 500;
/// How many loved songs each feedback page asks for.
pub const FEEDBACK_PAGE_SIZE: u32 = 100;
/// The most feedback pages `import_loved_tracks` walks through (a safety net).
pub const MAX_FEEDBACK_PAGES: u32 = 50;

/// The client that talks to ListenBrainz.
///
/// `Debug` is written by hand: the token is a secret and must never end up in a log.
///
/// Everything is blocking: call it from a background thread, never from the UI thread.
pub struct ListenBrainzClient {
    agent: ureq::Agent,
    base_url: String,
    token: String,
    user_agent: String,
    min_interval: Duration,
    last_request: Mutex<Option<Instant>>,
}

impl std::fmt::Debug for ListenBrainzClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ListenBrainzClient")
            .field("base_url", &self.base_url)
            .field("token", &"<redacted>")
            .field("user_agent", &self.user_agent)
            .finish_non_exhaustive()
    }
}

impl ListenBrainzClient {
    /// A client from the app configuration.
    pub fn new(config: &ListenBrainzConfig) -> Self {
        Self::with_base_url(BASE_URL, config.token.clone(), config.user_agent.clone())
    }

    /// A client against another base URL (the tests use a fake local server).
    pub fn with_base_url(base_url: &str, token: String, user_agent: String) -> Self {
        let agent_config = ureq::Agent::config_builder()
            .user_agent(user_agent.clone())
            .timeout_global(Some(Duration::from_secs(20)))
            .http_status_as_error(false)
            .build();
        Self {
            agent: ureq::Agent::new_with_config(agent_config),
            base_url: base_url.trim_end_matches('/').to_string(),
            token,
            user_agent,
            min_interval: MIN_REQUEST_INTERVAL,
            last_request: Mutex::new(None),
        }
    }

    /// Shortens the pause between requests (the tests use zero so they run fast).
    #[cfg(test)]
    pub(crate) fn with_no_rate_limit(mut self) -> Self {
        self.min_interval = Duration::ZERO;
        self
    }

    /// Checks the token and gives back the user name it belongs to.
    pub fn validate_token(&self) -> Result<String, ScrobbleError> {
        let (status, body) = self.get("/1/validate-token", &[])?;
        match status {
            200 => {
                let answer: Value =
                    serde_json::from_str(&body).map_err(|_| decode_error())?;
                let valid = answer.get("valid").and_then(Value::as_bool).unwrap_or(false);
                if !valid {
                    return Err(ScrobbleError::NeedsLogin {
                        service: Service::ListenBrainz,
                    });
                }
                answer
                    .get("user_name")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .filter(|name| !name.is_empty())
                    .ok_or_else(decode_error)
            }
            401 | 403 => Err(ScrobbleError::NeedsLogin {
                service: Service::ListenBrainz,
            }),
            _ => Err(api_error(status, &body)),
        }
    }

    /// Tells ListenBrainz what started sounding. Best effort: failures only change the status
    /// the engine shows, they are never queued.
    pub fn submit_playing_now(&self, track: &TrackInfo) -> Result<(), ScrobbleError> {
        if !track.is_valid() {
            return Err(ScrobbleError::InvalidTrack);
        }
        let payload = playing_now_payload(track);
        let (status, body) = self.post_json("/1/submit-listens", &payload)?;
        match status {
            200 => Ok(()),
            400 | 401 | 403 => Err(ScrobbleError::NeedsLogin {
                service: Service::ListenBrainz,
            }),
            _ => Err(api_error(status, &body)),
        }
    }

    /// Sends finished songs. One entry goes as `single`, several as `import`, in batches of
    /// [`MAX_BATCH`].
    pub fn submit_scrobbles(&self, entries: &[QueuedScrobble]) -> Result<(), ScrobbleError> {
        if entries.is_empty() {
            return Ok(());
        }
        if entries.iter().any(|entry| !entry.is_valid()) {
            return Err(ScrobbleError::InvalidTrack);
        }
        for chunk in entries.chunks(MAX_BATCH) {
            let listen_type = if chunk.len() == 1 { "single" } else { "import" };
            let payload = submit_payload(chunk, listen_type);
            let (status, body) = self.post_json("/1/submit-listens", &payload)?;
            match status {
                200 => {}
                400 | 401 | 403 => {
                    return Err(ScrobbleError::NeedsLogin {
                        service: Service::ListenBrainz,
                    });
                }
                _ => return Err(api_error(status, &body)),
            }
        }
        Ok(())
    }

    /// Imports the loved songs of `user` (feedback with `score = 1`), oldest pages first.
    pub fn import_loved_tracks(&self, user: &str) -> Result<Vec<ImportedTrack>, ScrobbleError> {
        let mut loved = Vec::new();
        let mut offset = 0;
        for _ in 0..MAX_FEEDBACK_PAGES {
            let (page, total) = self.feedback_page(user, offset)?;
            loved.extend(page);
            offset = loved.len() as u32;
            if loved.len() as u32 >= total || total == 0 {
                break;
            }
            if loved.len() >= (MAX_FEEDBACK_PAGES * FEEDBACK_PAGE_SIZE) as usize {
                break;
            }
        }
        Ok(loved)
    }

    /// One page of loved songs and the total the server announced.
    fn feedback_page(
        &self,
        user: &str,
        offset: u32,
    ) -> Result<(Vec<ImportedTrack>, u32), ScrobbleError> {
        let path = format!("/1/feedback/user/{}/get-feedback", crate::retry::percent_encode(user));
        let count = FEEDBACK_PAGE_SIZE.to_string();
        let offset_text = offset.to_string();
        let (status, body) = self.get(
            &path,
            &[("score", "1".to_string()), ("count", count), ("offset", offset_text)],
        )?;
        match status {
            200 => {
                let answer: Value =
                    serde_json::from_str(&body).map_err(|_| decode_error())?;
                let total = answer
                    .get("total_count")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as u32;
                let mut tracks = Vec::new();
                if let Some(entries) = answer.get("feedback").and_then(Value::as_array) {
                    for entry in entries {
                        if let Some(track) = feedback_entry(entry) {
                            tracks.push(track);
                        }
                    }
                }
                Ok((tracks, total))
            }
            401 | 403 | 404 => Err(ScrobbleError::NeedsLogin {
                service: Service::ListenBrainz,
            }),
            _ => Err(api_error(status, &body)),
        }
    }

    // ------------------------------------------------------------ HTTP

    /// Waits until a second has passed since the previous request.
    fn pace(&self) {
        let mut last = self.last_request.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let now = Instant::now();
        if let Some(previous) = *last
            && let Some(left) = self.min_interval.checked_sub(now - previous)
        {
            std::thread::sleep(left);
        }
        *last = Some(Instant::now());
    }

    fn get(&self, path: &str, params: &[(&str, String)]) -> Result<(u16, String), ScrobbleError> {
        for attempt in 1..=MAX_ATTEMPTS {
            self.pace();
            match self.try_get(path, params) {
                Ok(reply) => {
                    if matches!(reply.status, 429 | 503) && attempt < MAX_ATTEMPTS {
                        std::thread::sleep(Duration::from_secs(
                            reply.retry_after.unwrap_or(5).min(MAX_WAIT_SECS),
                        ));
                        continue;
                    }
                    if reply.status == 429 {
                        return Err(ScrobbleError::RateLimited {
                            service: Service::ListenBrainz,
                            retry_after_secs: reply.retry_after.unwrap_or(60).min(3_600),
                        });
                    }
                    return Ok((reply.status, reply.body));
                }
                Err(error) if error.transient && attempt < MAX_ATTEMPTS => {
                    log::warn!("ListenBrainz no respondió; reintentando");
                    std::thread::sleep(Duration::from_millis(500) * attempt);
                }
                Err(error) => return Err(error.error),
            }
        }
        Err(ScrobbleError::Temporary {
            service: Service::ListenBrainz,
            detail: "demasiadas peticiones".to_string(),
        })
    }

    fn try_get(&self, path: &str, params: &[(&str, String)]) -> Result<Reply, Attempt> {
        let mut request = self
            .agent
            .get(format!("{}{path}", self.base_url))
            .header("Authorization", format!("Token {}", self.token));
        for (key, value) in params {
            request = request.query(*key, value.as_str());
        }
        let mut response = request.call().map_err(|error| {
            if is_transient(&error) {
                Attempt::transient()
            } else {
                Attempt::fatal(transport_error(Service::ListenBrainz, &error))
            }
        })?;
        read_reply(&mut response).map_err(Attempt::fatal)
    }

    fn post_json(&self, path: &str, payload: &Value) -> Result<(u16, String), ScrobbleError> {
        for attempt in 1..=MAX_ATTEMPTS {
            self.pace();
            match self.try_post(path, payload) {
                Ok(reply) => {
                    if matches!(reply.status, 429 | 503) && attempt < MAX_ATTEMPTS {
                        std::thread::sleep(Duration::from_secs(
                            reply.retry_after.unwrap_or(5).min(MAX_WAIT_SECS),
                        ));
                        continue;
                    }
                    if reply.status == 429 {
                        return Err(ScrobbleError::RateLimited {
                            service: Service::ListenBrainz,
                            retry_after_secs: reply.retry_after.unwrap_or(60).min(3_600),
                        });
                    }
                    return Ok((reply.status, reply.body));
                }
                Err(error) if error.transient && attempt < MAX_ATTEMPTS => {
                    log::warn!("ListenBrainz no respondió; reintentando");
                    std::thread::sleep(Duration::from_millis(500) * attempt);
                }
                Err(error) => return Err(error.error),
            }
        }
        Err(ScrobbleError::Temporary {
            service: Service::ListenBrainz,
            detail: "demasiadas peticiones".to_string(),
        })
    }

    fn try_post(&self, path: &str, payload: &Value) -> Result<Reply, Attempt> {
        let mut response = self
            .agent
            .post(format!("{}{path}", self.base_url))
            .header("Authorization", format!("Token {}", self.token))
            .header("User-Agent", self.user_agent.clone())
            .header("Content-Type", "application/json")
            .send_json(payload.clone())
            .map_err(|error| {
                if is_transient(&error) {
                    Attempt::transient()
                } else {
                    Attempt::fatal(transport_error(Service::ListenBrainz, &error))
                }
            })?;
        read_reply(&mut response).map_err(Attempt::fatal)
    }
}

/// What one HTTP round trip gave back.
struct Reply {
    status: u16,
    retry_after: Option<u64>,
    body: String,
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
                service: Service::ListenBrainz,
                detail: "se cortó la conexión".to_string(),
            },
            transient: true,
        }
    }

    fn fatal(error: ScrobbleError) -> Self {
        Self { error, transient: false }
    }
}

/// Reads the status, the `Retry-After` header and the body of a response.
fn read_reply(response: &mut ureq::http::Response<ureq::Body>) -> Result<Reply, ScrobbleError> {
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
        .map_err(|error| transport_error(Service::ListenBrainz, &error))?;
    Ok(Reply { status, retry_after, body })
}

/// `Ok` when the body is JSON we cannot parse: a decoding problem, never a secret.
fn decode_error() -> ScrobbleError {
    ScrobbleError::Api {
        service: Service::ListenBrainz,
        detail: "la respuesta no se pudo leer".to_string(),
    }
}

/// A non-`200` answer with no dedicated mapping, judged by its status.
fn api_error(status: u16, body: &str) -> ScrobbleError {
    if matches!(status, 500..=599) {
        return ScrobbleError::Temporary {
            service: Service::ListenBrainz,
            detail: "el servidor tuvo un problema".to_string(),
        };
    }
    let detail = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|value| {
            value
                .get("error")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .filter(|message| !message.is_empty() && message.len() <= 200)
        .unwrap_or_else(|| format!("el servidor respondió con el estado {status}"));
    // The message comes from the server and could echo what we sent; only `Debug`-free,
    // short server text is kept, and the token never travels in a URL we could echo.
    ScrobbleError::Api { service: Service::ListenBrainz, detail }
}

// ------------------------------------------------------------ payloads

/// The `playing_now` body for a track that started sounding.
pub(crate) fn playing_now_payload(track: &TrackInfo) -> Value {
    json!({
        "listen_type": "playing_now",
        "payload": [ { "track_metadata": track_metadata(track) } ],
    })
}

/// The `single`/`import` body for finished songs.
pub(crate) fn submit_payload(entries: &[QueuedScrobble], listen_type: &str) -> Value {
    let payload: Vec<Value> = entries
        .iter()
        .map(|entry| {
            json!({
                "listened_at": entry.listened_at,
                "track_metadata": track_metadata(&entry.as_track_info()),
            })
        })
        .collect();
    json!({ "listen_type": listen_type, "payload": payload })
}

/// The `track_metadata` object: names, the release and the player details.
pub(crate) fn track_metadata(track: &TrackInfo) -> Value {
    let mut info = serde_json::Map::new();
    info.insert("artist_name".to_string(), Value::from(track.artist.clone()));
    info.insert("track_name".to_string(), Value::from(track.title.clone()));
    if let Some(album) = track.album.as_deref().filter(|album| !album.is_empty()) {
        info.insert("release_name".to_string(), Value::from(album));
    }
    let mut extra = serde_json::Map::new();
    extra.insert("media_player".to_string(), Value::from(PLAYER_NAME));
    extra.insert("submission_client".to_string(), Value::from(PLAYER_NAME));
    if let Some(duration_ms) = track.duration_ms {
        extra.insert(
            "duration_ms".to_string(),
            Value::from(duration_ms.min(9_999_999_999)),
        );
    }
    if let Some(isrc) = track.isrc.as_deref().filter(|isrc| !isrc.is_empty()) {
        extra.insert("isrc".to_string(), Value::from(isrc));
    }
    if let Some(mbid) = track.mbid.as_deref().filter(|mbid| !mbid.is_empty()) {
        extra.insert("recording_mbid".to_string(), Value::from(mbid));
    }
    info.insert("additional_info".to_string(), Value::Object(extra));
    Value::Object(info)
}

/// One loved song of the feedback answer, if it has an artist and a title.
fn feedback_entry(entry: &Value) -> Option<ImportedTrack> {
    let metadata = entry.get("track_metadata")?;
    let artist = metadata.get("artist_name")?.as_str()?;
    let title = metadata.get("track_name")?.as_str()?;
    if artist.trim().is_empty() || title.trim().is_empty() {
        return None;
    }
    let extra = metadata.get("additional_info");
    let text = |key: &str| {
        metadata
            .get(key)
            .and_then(Value::as_str)
            .map(str::to_string)
            .filter(|value| !value.is_empty())
    };
    let extra_text = |key: &str| {
        extra
            .and_then(|info| info.get(key))
            .and_then(Value::as_str)
            .map(str::to_string)
            .filter(|value| !value.is_empty())
    };
    Some(ImportedTrack {
        title: title.to_string(),
        artist: artist.to_string(),
        album: text("release_name"),
        duration_ms: extra
            .and_then(|info| info.get("duration_ms"))
            .and_then(Value::as_u64),
        isrc: extra_text("isrc"),
        mbid: metadata
            .get("recording_mbid")
            .and_then(Value::as_str)
            .map(str::to_string)
            .filter(|mbid| !mbid.is_empty())
            .or_else(|| extra_text("recording_mbid")),
        loved_at: entry.get("created").and_then(Value::as_i64),
    })
}

/// Seconds since the epoch, for `listened_at`.
pub(crate) fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn track() -> TrackInfo {
        TrackInfo {
            title: "Canción".into(),
            artist: "Artista".into(),
            album: Some("Disco".into()),
            duration_ms: Some(200_000),
            isrc: Some("US-ABC-12-34567".into()),
            mbid: Some("12345678-1234-1234-1234-123456789012".into()),
        }
    }

    #[test]
    fn playing_now_has_no_listened_at() {
        let payload = playing_now_payload(&track());
        assert_eq!(payload["listen_type"], Value::from("playing_now"));
        let metadata = &payload["payload"][0]["track_metadata"];
        assert_eq!(metadata["artist_name"], Value::from("Artista"));
        assert_eq!(metadata["track_name"], Value::from("Canción"));
        assert_eq!(metadata["release_name"], Value::from("Disco"));
        assert!(payload["payload"][0].get("listened_at").is_none());
        let extra = &metadata["additional_info"];
        assert_eq!(extra["media_player"], Value::from("Atic Play"));
        assert_eq!(extra["submission_client"], Value::from("Atic Play"));
        assert_eq!(extra["duration_ms"], Value::from(200_000));
        assert_eq!(extra["isrc"], Value::from("US-ABC-12-34567"));
        assert_eq!(extra["recording_mbid"], Value::from("12345678-1234-1234-1234-123456789012"));
    }

    #[test]
    fn submit_lists_carry_listened_at() {
        let entries = vec![
            QueuedScrobble::new(track(), 1_700_000_000),
            QueuedScrobble::new(track(), 1_700_000_200),
        ];
        let payload = submit_payload(&entries, "import");
        assert_eq!(payload["listen_type"], Value::from("import"));
        assert_eq!(payload["payload"].as_array().unwrap().len(), 2);
        assert_eq!(payload["payload"][0]["listened_at"], Value::from(1_700_000_000));
        assert_eq!(
            payload["payload"][1]["track_metadata"]["artist_name"],
            Value::from("Artista")
        );
    }

    #[test]
    fn empty_names_are_left_out_of_the_payload() {
        let bare = TrackInfo::new("Título", "Artista");
        let metadata = track_metadata(&bare);
        assert!(metadata.get("release_name").is_none());
        assert!(metadata["additional_info"].get("isrc").is_none());
        assert!(metadata["additional_info"].get("recording_mbid").is_none());
    }

    #[test]
    fn client_debug_hides_the_token() {
        let client = ListenBrainzClient::with_base_url("http://127.0.0.1:1", "token-hunter2".into(), "ua".into());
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
    fn serve(script: Vec<Script>) -> (String, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a free local port");
        let url = format!("http://{}", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            for step in script {
                let (mut stream, _) = listener.accept().expect("a connection");
                match step {
                    Script::Drop => drop(stream),
                    Script::Reply(status, headers, body) => {
                        let mut buffer = [0u8; 4096];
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

    fn client_at(url: &str) -> ListenBrainzClient {
        ListenBrainzClient::with_base_url(url, "token-hunter2".into(), "atic-play-test/0.1".into())
            .with_no_rate_limit()
    }

    #[test]
    fn validate_token_returns_the_user_name() {
        let (url, server) = serve(vec![Script::Reply(
            200,
            "",
            r#"{"valid":true,"user_name":"ana","code":200,"message":"Token is valid"}"#,
        )]);
        let name = client_at(&url).validate_token().unwrap();
        assert_eq!(name, "ana");
        server.join().unwrap();
    }

    #[test]
    fn a_rejected_token_needs_a_new_login() {
        for status in [401, 403] {
            let (url, server) = serve(vec![Script::Reply(status, "", "{}")]);
            let error = client_at(&url).validate_token().unwrap_err();
            assert!(error.needs_login(), "{error:?}");
            server.join().unwrap();
        }
    }

    #[test]
    fn it_waits_and_retries_after_a_429_with_retry_after() {
        let (url, server) = serve(vec![
            Script::Reply(429, "Retry-After: 0\r\n", "{}"),
            Script::Reply(200, "", r#"{"status":"ok"}"#),
        ]);
        client_at(&url).submit_playing_now(&track()).unwrap();
        server.join().unwrap();
    }

    #[test]
    fn a_429_on_the_last_attempt_is_rate_limited() {
        let (url, server) = serve(vec![
            Script::Reply(429, "Retry-After: 7\r\n", "{}"),
            Script::Reply(429, "Retry-After: 7\r\n", "{}"),
            Script::Reply(429, "Retry-After: 7\r\n", "{}"),
        ]);
        let error = client_at(&url).submit_playing_now(&track()).unwrap_err();
        match error {
            ScrobbleError::RateLimited { retry_after_secs, .. } => assert_eq!(retry_after_secs, 7),
            other => panic!("expected rate limited, got {other:?}"),
        }
        server.join().unwrap();
    }

    #[test]
    fn it_retries_after_a_dropped_connection() {
        let (url, server) = serve(vec![
            Script::Drop,
            Script::Reply(200, "", r#"{"status":"ok"}"#),
        ]);
        client_at(&url).submit_playing_now(&track()).unwrap();
        server.join().unwrap();
    }

    #[test]
    fn loved_songs_come_paged() {
        let page = |titles: &[&str], total: u32| {
            let entries: Vec<String> = titles
                .iter()
                .map(|title| {
                    format!(
                        r#"{{"score":1,"created":1700000000,"track_metadata":{{"artist_name":"Artista","track_name":"{title}","release_name":"Disco","additional_info":{{"duration_ms":200000}}}}}}"#
                    )
                })
                .collect();
            format!(
                r#"{{"feedback":[{}],"total_count":{total},"offset":0}}"#,
                entries.join(",")
            )
        };
        let first = page(&["Una", "Dos"], 3);
        let second = page(&["Tres"], 3);
        // The bodies must outlive the server thread: leak them for the test.
        let first: &'static str = Box::leak(first.into_boxed_str());
        let second: &'static str = Box::leak(second.into_boxed_str());
        let (url, server) = serve(vec![
            Script::Reply(200, "", first),
            Script::Reply(200, "", second),
        ]);
        let loved = client_at(&url).import_loved_tracks("ana").unwrap();
        assert_eq!(loved.len(), 3);
        assert_eq!(loved[0].title, "Una");
        assert_eq!(loved[2].title, "Tres");
        assert_eq!(loved[0].loved_at, Some(1_700_000_000));
        assert_eq!(loved[0].duration_ms, Some(200_000));
        server.join().unwrap();
    }

    #[test]
    fn blank_tracks_are_refused_before_touching_the_network() {
        let client = client_at("http://127.0.0.1:1");
        let error = client.submit_playing_now(&TrackInfo::new("", "")).unwrap_err();
        assert_eq!(error, ScrobbleError::InvalidTrack);
    }
}
