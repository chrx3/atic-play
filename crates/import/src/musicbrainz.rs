//! ISRC lookups and recording searches on MusicBrainz.
//!
//! Tracks from the "Download your data" package carry no ISRC, so [`MusicBrainzClient`]
//! fills the gap: [`MusicBrainzClient::lookup_isrc`] resolves a code to its recordings and
//! [`MusicBrainzClient::search_recording`] finds one by title, artist and length (Lucene
//! query with `recording:"…" AND artist:"…"` plus `dur`). [`MusicBrainzClient::complete_track`]
//! applies whichever works to one imported track and is best-effort: it never fails the import.
//!
//! Etiquette, per https://musicbrainz.org/doc: at most one request per second, a descriptive
//! `User-Agent` (mandatory here) and a short retry on 503. Answers are cached in memory.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::error::{ImportError, body_says_quota, retry_after_secs, transport_error};
use crate::model::ImportedTrack;

/// The public database; tests point it elsewhere with [`MusicBrainzConfig::base_url`].
pub const BASE_URL: &str = "https://musicbrainz.org";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_BODY_BYTES: u64 = 1024 * 1024;
/// One request per second, per MusicBrainz etiquette.
const DEFAULT_MIN_INTERVAL: Duration = Duration::from_secs(1);
const DEFAULT_RETRY_DELAY: Duration = Duration::from_secs(2);
const DEFAULT_MAX_RETRIES: u32 = 3;

#[derive(Clone, Debug)]
pub struct MusicBrainzConfig {
    pub user_agent: String,
    pub base_url: String,
    pub min_interval: Duration,
    pub retry_delay: Duration,
    pub max_retries: u32,
}

impl MusicBrainzConfig {
    pub fn new(user_agent: impl Into<String>) -> Result<Self, ImportError> {
        let config = Self {
            user_agent: user_agent.into(),
            base_url: BASE_URL.into(),
            min_interval: DEFAULT_MIN_INTERVAL,
            retry_delay: DEFAULT_RETRY_DELAY,
            max_retries: DEFAULT_MAX_RETRIES,
        };
        config.validated()
    }

    pub fn validated(self) -> Result<Self, ImportError> {
        if self.user_agent.trim().is_empty() {
            return Err(ImportError::Config("falta el user agent de MusicBrainz".into()));
        }
        if self.base_url.trim().is_empty() {
            return Err(ImportError::Config("falta la dirección de MusicBrainz".into()));
        }
        Ok(self)
    }
}

/// One recording the database knows, with what matching needs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Recording {
    /// The MusicBrainz recording id (MBID).
    pub id: String,
    pub title: String,
    pub artist: String,
    pub duration_ms: Option<u64>,
    pub isrcs: Vec<String>,
}

pub struct MusicBrainzClient {
    agent: ureq::Agent,
    config: MusicBrainzConfig,
    last_request: Mutex<Option<Instant>>,
    cache: Mutex<HashMap<String, Vec<Recording>>>,
}

impl MusicBrainzClient {
    pub fn new(user_agent: impl Into<String>) -> Result<Self, ImportError> {
        Self::with_config(MusicBrainzConfig::new(user_agent)?)
    }

    pub fn with_config(config: MusicBrainzConfig) -> Result<Self, ImportError> {
        let config = config.validated()?;
        let agent_config = ureq::Agent::config_builder()
            .user_agent(&config.user_agent)
            .timeout_global(Some(REQUEST_TIMEOUT))
            .http_status_as_error(false)
            .build();
        Ok(Self {
            agent: ureq::Agent::new_with_config(agent_config),
            config,
            last_request: Mutex::new(None),
            cache: Mutex::new(HashMap::new()),
        })
    }

    /// The recordings behind an ISRC (`/ws/2/isrc/{isrc}?inc=artist-credits+releases&fmt=json`).
    pub fn lookup_isrc(&self, isrc: &str) -> Result<Vec<Recording>, ImportError> {
        let code = normalize_isrc(isrc);
        if code.is_empty() {
            return Err(ImportError::Config("el ISRC está vacío".into()));
        }
        let key = format!("isrc:{code}");
        if let Some(cached) = self.cached(&key) {
            return Ok(cached);
        }
        let url =
            format!("{}/ws/2/isrc/{}?inc=artist-credits%2Breleases&fmt=json", self.config.base_url, encode(&code));
        let recordings = self.get_recordings(&url)?;
        self.store(key, recordings.clone());
        Ok(recordings)
    }

    /// Recordings matching title, artist and length. `duration_ms` narrows with `dur`
    /// (a few seconds of tolerance on the caller's side is expected).
    pub fn search_recording(
        &self,
        title: &str,
        artist: &str,
        duration_ms: Option<u64>,
    ) -> Result<Vec<Recording>, ImportError> {
        let title = title.trim();
        let artist = artist.trim();
        if title.is_empty() && artist.is_empty() {
            return Err(ImportError::Config("faltan datos para buscar".into()));
        }
        let key = format!("search:{}|{}|{}", title, artist, duration_ms.unwrap_or(0));
        if let Some(cached) = self.cached(&key) {
            return Ok(cached);
        }
        let mut query = String::new();
        if !title.is_empty() {
            query.push_str(&format!("recording:\"{}\"", escape_lucene(title)));
        }
        if !artist.is_empty() {
            if !query.is_empty() {
                query.push_str(" AND ");
            }
            query.push_str(&format!("artist:\"{}\"", escape_lucene(artist)));
        }
        let mut url = format!("{}/ws/2/recording?query={}&fmt=json&limit=10", self.config.base_url, encode(&query));
        if let Some(millis) = duration_ms {
            url.push_str(&format!("&dur={millis}"));
        }
        let recordings = self.get_recordings(&url)?;
        self.store(key, recordings.clone());
        Ok(recordings)
    }

    /// Fills `mbid` (and a missing `isrc`) of one track. Best-effort: any failure keeps the
    /// track as it was instead of failing the import.
    pub fn complete_track(&self, track: &ImportedTrack) -> ImportedTrack {
        let mut filled = track.clone();
        let found = match (&track.isrc, &track.mbid) {
            (Some(_), Some(_)) => None,
            (Some(isrc), None) => self.lookup_isrc(isrc).ok().and_then(|list| list.into_iter().next()),
            (None, _) => self
                .search_recording(&track.title, &track.artist_display(), track.duration_ms)
                .ok()
                .and_then(|list| list.into_iter().next()),
        };
        if let Some(recording) = found {
            if filled.mbid.is_none() && !recording.id.is_empty() {
                filled.mbid = Some(recording.id);
            }
            if filled.isrc.is_none() {
                filled.isrc = recording.isrcs.into_iter().next();
            }
        } else {
            log::debug!("musicbrainz: no match for {}", track.title);
        }
        filled
    }

    fn get_recordings(&self, url: &str) -> Result<Vec<Recording>, ImportError> {
        self.throttle();
        let mut attempt = 0;
        loop {
            let mut response = self
                .agent
                .get(url)
                .header("User-Agent", self.config.user_agent.as_str())
                .call()
                .map_err(transport_error)?;
            self.last_request.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).replace(Instant::now());
            let status = response.status().as_u16();
            let body = response
                .body_mut()
                .with_config()
                .limit(MAX_BODY_BYTES)
                .read_to_string()
                .map_err(|_| ImportError::Network("se cortó la respuesta de MusicBrainz".into()))?;
            match status {
                200..=299 => {
                    return recordings_of(&body);
                }
                503 if attempt < self.config.max_retries => {
                    attempt += 1;
                    let wait = header_secs(&response).unwrap_or(self.config.retry_delay);
                    log::debug!("musicbrainz: busy, retrying ({attempt})");
                    std::thread::sleep(wait.min(Duration::from_secs(5)));
                }
                503 => return Err(ImportError::Unavailable("MusicBrainz está ocupado; intenta más tarde".into())),
                400 | 404 => return Err(ImportError::Parse("MusicBrainz no entendió la búsqueda".into())),
                429 if body_says_quota(&body) => return Err(ImportError::QuotaExceeded),
                429 => return Err(ImportError::RateLimited { retry_after_secs: retry_after_secs(&response) }),
                500..=599 => return Err(ImportError::Unavailable("MusicBrainz falló; intenta más tarde".into())),
                _ => return Err(ImportError::Parse("la respuesta de MusicBrainz no se entendió".into())),
            }
        }
    }

    fn throttle(&self) {
        let mut last = self.last_request.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(when) = *last {
            let gap = when.elapsed();
            if gap < self.config.min_interval {
                std::thread::sleep(self.config.min_interval - gap);
            }
        }
        *last = Some(Instant::now());
    }

    fn cached(&self, key: &str) -> Option<Vec<Recording>> {
        self.cache.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).get(key).cloned()
    }

    fn store(&self, key: String, recordings: Vec<Recording>) {
        self.cache.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(key, recordings);
    }
}

impl std::fmt::Debug for MusicBrainzClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MusicBrainzClient").field("base_url", &self.config.base_url).finish()
    }
}

/// An ISRC the way services compare it: letters and digits only, upper case (so `gb-aye-00-00001`
/// and `GBAYE0000001` are the same code).
pub(crate) fn normalize_isrc(raw: &str) -> String {
    raw.chars().filter(|c| c.is_ascii_alphanumeric()).flat_map(|c| c.to_uppercase()).collect()
}

fn escape_lucene(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(c, '"' | '\\' | '+' | '-' | '=' | '!' | '(' | ')' | '{' | '}' | '[' | ']' | '^' | '~' | '*' | '?' | ':') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn encode(value: &str) -> String {
    use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
    const QUERY: &AsciiSet = &CONTROLS.add(b' ').add(b'"').add(b'#').add(b'<').add(b'>').add(b'`').add(b'?').add(b'{')
        .add(b'}').add(b'/').add(b':').add(b';').add(b'=').add(b'&').add(b'$').add(b'+').add(b',').add(b'@');
    utf8_percent_encode(value, QUERY).to_string()
}

fn header_secs(response: &ureq::http::Response<ureq::Body>) -> Option<Duration> {
    response
        .headers()
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(Duration::from_secs)
}

fn recordings_of(body: &str) -> Result<Vec<Recording>, ImportError> {
    let value: serde_json::Value =
        serde_json::from_str(body).map_err(|_| ImportError::Parse("la respuesta de MusicBrainz no se entendió".into()))?;
    let list = value.get("recordings").and_then(|value| value.as_array()).cloned().unwrap_or_default();
    Ok(list.iter().filter_map(recording_of).collect())
}

fn recording_of(value: &serde_json::Value) -> Option<Recording> {
    let id = value.get("id").and_then(|value| value.as_str()).unwrap_or_default();
    let title = value.get("title").and_then(|value| value.as_str()).unwrap_or_default();
    if id.is_empty() || title.is_empty() {
        return None;
    }
    let artist = value
        .get("artist-credit")
        .and_then(|value| value.as_array())
        .map(|credit| {
            credit
                .iter()
                .map(|entry| {
                    let name = entry
                        .get("name")
                        .and_then(|value| value.as_str())
                        .or_else(|| entry.get("artist").and_then(|artist| artist.get("name")).and_then(|value| value.as_str()))
                        .unwrap_or_default();
                    let join = entry.get("joinphrase").and_then(|value| value.as_str()).unwrap_or_default();
                    format!("{name}{join}")
                })
                .collect::<String>()
                .trim()
                .to_string()
        })
        .filter(|artist| !artist.is_empty())
        .or_else(|| value.get("artist").and_then(|value| value.as_str()).map(str::to_string))
        .unwrap_or_default();
    let duration_ms = value
        .get("length")
        .and_then(|value| value.as_u64().or_else(|| value.as_str().and_then(|text| text.parse().ok())));
    let isrcs = value
        .get("isrcs")
        .and_then(|value| value.as_array())
        .map(|list| {
            list.iter()
                .filter_map(|isrc| isrc.as_str())
                .map(|isrc| normalize_isrc(isrc))
                .filter(|isrc| !isrc.is_empty())
                .collect()
        })
        .unwrap_or_default();
    Some(Recording { id: id.to_string(), title: title.to_string(), artist, duration_ms, isrcs })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex as StdMutex};
    use std::thread;

    fn fast_config(base: &str) -> MusicBrainzConfig {
        MusicBrainzConfig {
            user_agent: "test-import/0.1".into(),
            base_url: base.into(),
            min_interval: Duration::ZERO,
            retry_delay: Duration::ZERO,
            max_retries: 3,
        }
    }

    fn serve(
        expect: usize,
        handler: impl Fn(&str, usize) -> (u16, String) + Send + 'static,
    ) -> (String, thread::JoinHandle<()>, Arc<StdMutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let recorded = Arc::clone(&seen);
        let worker = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut served = 0;
            while served < expect && Instant::now() < deadline {
                let (stream, _) = match listener.accept() {
                    Ok(pair) => pair,
                    Err(_) => {
                        thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                };
                let _ = stream.set_nonblocking(false);
                let mut stream = stream;
                stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut raw = Vec::new();
                let mut chunk = [0u8; 1024];
                loop {
                    match stream.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(read) => {
                            raw.extend_from_slice(&chunk[..read]);
                            if raw.windows(4).any(|window| window == b"\r\n\r\n") {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                let text = String::from_utf8_lossy(&raw).into_owned();
                let target = text.lines().next().unwrap_or_default().to_string();
                recorded.lock().unwrap().push(target.clone());
                let path = target.split_whitespace().nth(1).unwrap_or("/").to_string();
                let (status, body) = handler(&path, served);
                let answer = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(answer.as_bytes());
                served += 1;
            }
        });
        (base, worker, seen)
    }

    const ISRC_ANSWER: &str = r#"{
        "isrc": "GBAYE0000001",
        "recordings": [
            {"id": "mbid-1", "title": "Yellow", "length": 266000,
             "artist-credit": [{"name": "Coldplay", "joinphrase": ""}],
             "isrcs": ["GBAYE0000001"]},
            {"id": "", "title": ""},
            {"title": "No id here"}
        ]
    }"#;

    #[test]
    fn lookup_resolves_an_isrc_and_caches_it() {
        let (base, worker, seen) = serve(1, |_, _| (200, ISRC_ANSWER.into()));
        let client = MusicBrainzClient::with_config(fast_config(&base)).unwrap();
        let recordings = client.lookup_isrc("gbaye-0000001").unwrap();
        assert_eq!(recordings.len(), 1);
        assert_eq!(recordings[0].id, "mbid-1");
        assert_eq!(recordings[0].artist, "Coldplay");
        assert_eq!(recordings[0].duration_ms, Some(266_000));
        assert_eq!(recordings[0].isrcs, ["GBAYE0000001"]);
        // The query normalizes the code and asks for releases.
        assert!(seen.lock().unwrap()[0].contains("/ws/2/isrc/GBAYE0000001"));
        assert!(seen.lock().unwrap()[0].contains("artist-credits"));
        // Second call comes from the cache: no new request.
        assert_eq!(client.lookup_isrc("GBAYE0000001").unwrap().len(), 1);
        worker.join().unwrap();
    }

    #[test]
    fn search_uses_lucene_fields_and_duration() {
        let (base, worker, seen) = serve(1, |_, _| (200, r#"{"recordings": []}"#.into()));
        let client = MusicBrainzClient::with_config(fast_config(&base)).unwrap();
        assert!(client.search_recording("Yellow", "Coldplay", Some(266_000)).unwrap().is_empty());
        let target = seen.lock().unwrap()[0].clone();
        assert!(target.contains("/ws/2/recording?"), "{target}");
        assert!(target.contains("fmt=json"), "{target}");
        assert!(target.contains("dur=266000"), "{target}");
        worker.join().unwrap();
    }

    #[test]
    fn busy_server_is_retried() {
        let (base, worker, seen) = serve(2, |_, call| {
            if call == 0 { (503, r#"{"error": "busy"}"#.into()) } else { (200, ISRC_ANSWER.into()) }
        });
        let client = MusicBrainzClient::with_config(fast_config(&base)).unwrap();
        assert_eq!(client.lookup_isrc("GBAYE0000001").unwrap().len(), 1);
        assert_eq!(seen.lock().unwrap().len(), 2);
        worker.join().unwrap();
    }

    #[test]
    fn complete_track_fills_mbid_and_isrc_best_effort() {
        let (base, worker, _) = serve(2, |_, _| (200, ISRC_ANSWER.into()));
        let client = MusicBrainzClient::with_config(fast_config(&base)).unwrap();
        // With an ISRC it looks the code up and keeps an MBID.
        let track = ImportedTrack {
            title: "Yellow".into(),
            artists: vec!["Coldplay".into()],
            isrc: Some("GBAYE0000001".into()),
            ..ImportedTrack::default()
        };
        let filled = client.complete_track(&track);
        assert_eq!(filled.mbid.as_deref(), Some("mbid-1"));
        assert_eq!(filled.isrc.as_deref(), Some("GBAYE0000001"));
        // Without one it searches and takes the ISRC of the match.
        let bare = ImportedTrack { title: "Yellow".into(), artists: vec!["Coldplay".into()], ..ImportedTrack::default() };
        let filled = client.complete_track(&bare);
        assert_eq!(filled.mbid.as_deref(), Some("mbid-1"));
        assert_eq!(filled.isrc.as_deref(), Some("GBAYE0000001"));
        worker.join().unwrap();
    }

    #[test]
    fn user_agent_is_mandatory() {
        assert!(matches!(MusicBrainzClient::new("  "), Err(ImportError::Config(_))));
        assert!(matches!(client_with_bad_base(), Err(ImportError::Config(_))));
    }

    fn client_with_bad_base() -> Result<MusicBrainzClient, ImportError> {
        MusicBrainzClient::with_config(MusicBrainzConfig {
            user_agent: "test/1".into(),
            base_url: "  ".into(),
            min_interval: Duration::ZERO,
            retry_delay: Duration::ZERO,
            max_retries: 1,
        })
    }

    #[test]
    fn empty_isrc_and_empty_search_are_config_errors() {
        let client = MusicBrainzClient::new("test/1").unwrap();
        assert!(matches!(client.lookup_isrc(" - "), Err(ImportError::Config(_))));
        assert!(matches!(client.search_recording("  ", "", None), Err(ImportError::Config(_))));
        assert!(!format!("{:?}", client).contains("secret"));
    }
}
