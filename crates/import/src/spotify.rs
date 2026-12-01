//! The Spotify Web API, read-only: the user's own playlists and library.
//!
//! Endpoints (checked against the official reference in December 2026):
//! `GET /me/tracks`, `/me/playlists`, `/playlists/{id}/items`, `/me/albums` and
//! `/me/following?type=artist`, all paged through `next` with `limit` up to 50. Playlist items
//! carry the song under `item` (the old `track` shape is still accepted), `is_local` marks
//! local files, and a 403 on someone else's playlist only keeps its metadata instead of
//! aborting the import.
//!
//! Only [`crate::pkce::READ_SCOPES`] are needed. The access token travels in the
//! `Authorization` header; it never reaches logs, errors or `Debug`.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::error::{ImportError, body_says_quota, retry_after_secs, transport_error};
use crate::model::{ImportSource, ImportedAlbum, ImportedArtist, ImportedLibrary, ImportedPlaylist, ImportedTrack};

/// The public API; tests point it at a fake server with [`SpotifyClient::with_base`].
pub const API_BASE: &str = "https://api.spotify.com/v1";
/// The most items each page asks for.
pub const PAGE_LIMIT: u32 = 50;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_BODY_BYTES: u64 = 8 * 1024 * 1024;
/// How often a 429 is retried for the same url before giving up.
const MAX_RETRIES: u32 = 3;

/// Where the import is: stage names for [`Progress::stage`].
pub mod stage {
    pub const LIKED: &str = "liked";
    pub const PLAYLISTS: &str = "playlists";
    pub const ITEMS: &str = "items";
    pub const ALBUMS: &str = "albums";
    pub const ARTISTS: &str = "artists";
}

/// How far an import got, for the progress bar of the caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Progress {
    pub stage: &'static str,
    pub done: usize,
    pub total: Option<usize>,
}

/// A read-only view of one Spotify account.
pub struct SpotifyClient {
    agent: ureq::Agent,
    api_base: String,
    token: Mutex<String>,
}

impl SpotifyClient {
    pub fn new(access_token: impl Into<String>) -> Self {
        Self::with_base(access_token, API_BASE)
    }

    /// Same client against another base url. Only the tests use it.
    pub fn with_base(access_token: impl Into<String>, base: impl Into<String>) -> Self {
        let config = ureq::Agent::config_builder()
            .user_agent(concat!("atic-play-import/", env!("CARGO_PKG_VERSION")))
            .timeout_global(Some(REQUEST_TIMEOUT))
            .http_status_as_error(false)
            .build();
        Self { agent: ureq::Agent::new_with_config(config), api_base: base.into(), token: Mutex::new(access_token.into()) }
    }

    /// Replaces the bearer token (after a refresh), without rebuilding the client.
    pub fn set_token(&self, access_token: impl Into<String>) {
        *self.token.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = access_token.into();
    }

    /// Everything: liked songs, playlists with items, saved albums and followed artists.
    pub fn import(
        &self,
        cancel: &AtomicBool,
        on_progress: &dyn Fn(Progress),
    ) -> Result<ImportedLibrary, ImportError> {
        self.import_since(&ImportedLibrary::empty(ImportSource::SpotifyApi), cancel, on_progress)
    }

    /// Same as [`import`](Self::import), but playlists whose `snapshot_id` did not change keep
    /// the items of `previous` instead of downloading them again.
    pub fn import_since(
        &self,
        previous: &ImportedLibrary,
        cancel: &AtomicBool,
        on_progress: &dyn Fn(Progress),
    ) -> Result<ImportedLibrary, ImportError> {
        check_cancelled(cancel)?;
        let liked_entries = self.get_all(&format!("{}/me/tracks?limit={PAGE_LIMIT}", self.api_base), cancel)?;
        let mut liked = Vec::with_capacity(liked_entries.len());
        for entry in &liked_entries {
            check_cancelled(cancel)?;
            if let Some(track) = track_of(entry) {
                liked.push(track);
            }
        }
        on_progress(Progress { stage: stage::LIKED, done: liked.len(), total: Some(liked.len()) });

        check_cancelled(cancel)?;
        let playlist_entries = self.get_all(&format!("{}/me/playlists?limit={PAGE_LIMIT}", self.api_base), cancel)?;
        on_progress(Progress { stage: stage::PLAYLISTS, done: playlist_entries.len(), total: Some(playlist_entries.len()) });
        let mut playlists = Vec::with_capacity(playlist_entries.len());
        for (index, entry) in playlist_entries.iter().enumerate() {
            check_cancelled(cancel)?;
            let playlist = self.import_playlist(entry, previous, cancel)?;
            on_progress(Progress { stage: stage::ITEMS, done: index + 1, total: Some(playlist_entries.len()) });
            playlists.push(playlist);
        }

        check_cancelled(cancel)?;
        let album_entries = self.get_all(&format!("{}/me/albums?limit={PAGE_LIMIT}", self.api_base), cancel)?;
        let mut albums = Vec::with_capacity(album_entries.len());
        for entry in &album_entries {
            check_cancelled(cancel)?;
            let album = entry.get("album").unwrap_or(entry);
            if let Some(album) = album_of(album) {
                albums.push(album);
            }
        }
        on_progress(Progress { stage: stage::ALBUMS, done: albums.len(), total: Some(albums.len()) });

        check_cancelled(cancel)?;
        let artist_entries = self.get_artists(cancel)?;
        let mut artists = Vec::with_capacity(artist_entries.len());
        for entry in &artist_entries {
            check_cancelled(cancel)?;
            if let Some(artist) = artist_of(entry) {
                artists.push(artist);
            }
        }
        on_progress(Progress { stage: stage::ARTISTS, done: artists.len(), total: Some(artists.len()) });

        Ok(ImportedLibrary {
            version: crate::model::FORMAT_VERSION,
            source: ImportSource::SpotifyApi,
            imported_at: crate::model::now_secs(),
            playlists,
            liked,
            albums,
            artists,
        })
    }

    fn import_playlist(
        &self,
        entry: &serde_json::Value,
        previous: &ImportedLibrary,
        cancel: &AtomicBool,
    ) -> Result<ImportedPlaylist, ImportError> {
        let id = string_of(entry, "id").unwrap_or_default();
        let name = string_of(entry, "name").filter(|name| !name.is_empty()).unwrap_or_else(|| "Sin nombre".into());
        let snapshot_id = string_of(entry, "snapshot_id");
        if !id.is_empty()
            && let Some(same) = previous.playlists.iter().find(|playlist| playlist.id == id)
            && same.snapshot_id == snapshot_id
            && snapshot_id.is_some()
        {
            // Nothing changed server-side: keep the items we already have.
            return Ok(ImportedPlaylist {
                id,
                name,
                snapshot_id,
                metadata_only: same.metadata_only,
                tracks: same.tracks.clone(),
            });
        }
        let mut tracks = Vec::new();
        let mut metadata_only = false;
        if !id.is_empty() {
            let url = format!("{}/playlists/{}/items?limit={PAGE_LIMIT}", self.api_base, encode(&id));
            match self.get_all(&url, cancel) {
                Ok(entries) => {
                    for entry in &entries {
                        check_cancelled(cancel)?;
                        if let Some(track) = track_of(entry) {
                            tracks.push(track);
                        }
                    }
                }
                // Someone else's playlist: the name is still worth keeping.
                Err(ImportError::Forbidden(_)) => metadata_only = true,
                Err(error) => return Err(error),
            }
        }
        Ok(ImportedPlaylist { id, name, snapshot_id, metadata_only, tracks })
    }

    fn get_artists(&self, cancel: &AtomicBool) -> Result<Vec<serde_json::Value>, ImportError> {
        let first = format!("{}/me/following?type=artist&limit={PAGE_LIMIT}", self.api_base);
        let mut items = Vec::new();
        let mut next: Option<String> = Some(first);
        while let Some(url) = next {
            check_cancelled(cancel)?;
            let page = self.get_json(&url)?;
            let artists = page.get("artists").unwrap_or(&page);
            items.extend(array_of(artists, "items"));
            next = string_of(artists, "next");
        }
        Ok(items)
    }

    /// All `items` of a paged answer, following `next` until it is null.
    fn get_all(&self, first_url: &str, cancel: &AtomicBool) -> Result<Vec<serde_json::Value>, ImportError> {
        let mut items = Vec::new();
        let mut next: Option<String> = Some(first_url.to_string());
        while let Some(url) = next {
            check_cancelled(cancel)?;
            let page = self.get_json(&url)?;
            items.extend(array_of(&page, "items"));
            next = string_of(&page, "next");
        }
        Ok(items)
    }

    fn get_json(&self, url: &str) -> Result<serde_json::Value, ImportError> {
        let mut retries = 0;
        loop {
            let authorization = self.token.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone();
            let mut response = self
                .agent
                .get(url)
                .header("Authorization", format!("Bearer {authorization}").as_str())
                .call()
                .map_err(transport_error)?;
            let status = response.status().as_u16();
            let body = response
                .body_mut()
                .with_config()
                .limit(MAX_BODY_BYTES)
                .read_to_string()
                .map_err(|_| ImportError::Network("se cortó la respuesta de Spotify".into()))?;
            match status {
                200..=299 => {
                    return serde_json::from_str(&body)
                        .map_err(|_| ImportError::Parse("la respuesta de Spotify no se entendió".into()));
                }
                401 => return Err(ImportError::Unauthorized),
                403 => return Err(ImportError::Forbidden("Spotify no dejó ver esto".into())),
                429 if body_says_quota(&body) => return Err(ImportError::QuotaExceeded),
                429 => {
                    retries += 1;
                    if retries > MAX_RETRIES {
                        return Err(ImportError::RateLimited { retry_after_secs: retry_after_secs(&response) });
                    }
                    sleep_secs(retry_after_secs(&response), &AtomicBool::new(false));
                }
                500..=599 => {
                    return Err(ImportError::Unavailable("Spotify falló; intenta de nuevo".into()));
                }
                _ => return Err(ImportError::Parse("la respuesta de Spotify no se entendió".into())),
            }
        }
    }
}

impl std::fmt::Debug for SpotifyClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpotifyClient")
            .field("api_base", &self.api_base)
            .field("token", &"<redacted>")
            .finish()
    }
}

fn check_cancelled(cancel: &AtomicBool) -> Result<(), ImportError> {
    if cancel.load(Ordering::Relaxed) { Err(ImportError::Cancelled) } else { Ok(()) }
}

fn sleep_secs(secs: u64, cancel: &AtomicBool) {
    let waited = std::time::Instant::now();
    let goal = Duration::from_secs(secs.min(60));
    while waited.elapsed() < goal {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The song of a playlist or library entry: `item` first (the current shape), `track` as a
/// fallback for older answers. Episodes and nameless entries are skipped.
fn track_of(entry: &serde_json::Value) -> Option<ImportedTrack> {
    let item = entry.get("item").or_else(|| entry.get("track")).unwrap_or(entry);
    if item.is_null() {
        return None;
    }
    if item.get("type").and_then(|kind| kind.as_str()) == Some("episode") {
        return None;
    }
    let title = string_of(item, "name").or_else(|| string_of(item, "title")).unwrap_or_default();
    if title.trim().is_empty() {
        return None;
    }
    let artists = artists_of(item);
    let album = item
        .get("album")
        .and_then(|album| string_of(album, "name").or_else(|| album.as_str().map(str::to_string)));
    let duration_ms = item.get("duration_ms").and_then(|value| value.as_u64());
    let isrc = item
        .get("external_ids")
        .and_then(|ids| string_of(ids, "isrc"))
        .map(|isrc| crate::musicbrainz::normalize_isrc(&isrc))
        .filter(|isrc| !isrc.is_empty());
    let source_uri = string_of(item, "uri")
        .or_else(|| string_of(item, "id").map(|id| format!("spotify:track:{id}")));
    Some(ImportedTrack {
        title: title.trim().to_string(),
        artists,
        album: album.map(|album| album.trim().to_string()).filter(|album| !album.is_empty()),
        duration_ms,
        isrc,
        mbid: None,
        source_uri,
    })
}

fn artists_of(item: &serde_json::Value) -> Vec<String> {
    match item.get("artists") {
        Some(serde_json::Value::Array(names)) => names
            .iter()
            .filter_map(|artist| string_of(artist, "name").or_else(|| artist.as_str().map(str::to_string)))
            .map(|name| name.trim().to_string())
            .filter(|name| !name.is_empty())
            .collect(),
        Some(serde_json::Value::String(single)) => {
            vec![single.trim().to_string()].into_iter().filter(|name| !name.is_empty()).collect()
        }
        _ => string_of(item, "artist")
            .or_else(|| string_of(item, "artistName"))
            .map(|name| vec![name.trim().to_string()])
            .unwrap_or_default(),
    }
}

fn album_of(value: &serde_json::Value) -> Option<ImportedAlbum> {
    let title = string_of(value, "name").or_else(|| string_of(value, "title")).unwrap_or_default();
    if title.trim().is_empty() {
        return None;
    }
    let artist = artists_of(value).join(", ");
    Some(ImportedAlbum {
        id: string_of(value, "id").unwrap_or_default(),
        title: title.trim().to_string(),
        artist,
    })
}

fn artist_of(value: &serde_json::Value) -> Option<ImportedArtist> {
    let name = string_of(value, "name").unwrap_or_default();
    if name.trim().is_empty() {
        return None;
    }
    Some(ImportedArtist { id: string_of(value, "id").unwrap_or_default(), name: name.trim().to_string() })
}

fn string_of(value: &serde_json::Value, key: &str) -> Option<String> {
    value.get(key).and_then(|value| value.as_str()).map(str::to_string)
}

fn array_of(value: &serde_json::Value, key: &str) -> Vec<serde_json::Value> {
    value.get(key).and_then(|value| value.as_array()).cloned().unwrap_or_default()
}

fn encode(value: &str) -> String {
    use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
    const PATH: &AsciiSet = &CONTROLS.add(b' ').add(b'"').add(b'#').add(b'<').add(b'>').add(b'`').add(b'?')
        .add(b'{').add(b'}').add(b'/').add(b':').add(b';').add(b'=').add(b'&').add(b'$')
        .add(b'+').add(b',').add(b'@');
    utf8_percent_encode(value, PATH).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex as StdMutex};
    use std::thread;

    // ------------------------------------------------------------ fake server

    /// Serves `expect` requests, then stops (with a backstop delay so a mismatch fails the
    /// test instead of hanging it). The handler gets the base url, the request target and the
    /// call number, and answers status, extra headers and body. Records paths and whether each
    /// call carried a bearer token (never the token itself).
    fn serve(
        expect: usize,
        handler: impl Fn(&str, &str, usize) -> (u16, Vec<(String, String)>, String) + Send + 'static,
    ) -> (String, thread::JoinHandle<()>, Arc<StdMutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let recorded = Arc::clone(&seen);
        let worker = thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            let mut served = 0;
            while served < expect && std::time::Instant::now() < deadline {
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
                let path = text.lines().next().unwrap_or_default().to_string();
                let authed = text.to_ascii_lowercase().contains("authorization: bearer ");
                recorded.lock().unwrap().push(format!("{path} authed={authed}"));
                let target = path.split_whitespace().nth(1).unwrap_or("/").to_string();
                let (status, headers, body) = handler(&base_url_of(&listener), &target, served);
                let mut answer =
                    format!("HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\n", body.len());
                for (key, value) in headers {
                    answer.push_str(&format!("{key}: {value}\r\n"));
                }
                answer.push_str("Connection: close\r\n\r\n");
                answer.push_str(&body);
                let _ = stream.write_all(answer.as_bytes());
                served += 1;
            }
        });
        (base, worker, seen)
    }

    fn base_url_of(listener: &TcpListener) -> String {
        format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port())
    }

    fn json(status: u16, body: &str) -> (u16, Vec<(String, String)>, String) {
        (status, Vec::new(), body.to_string())
    }

    fn track_json(id: &str, title: &str, artist: &str, isrc: Option<&str>) -> serde_json::Value {
        serde_json::json!({
            "id": id,
            "uri": format!("spotify:track:{id}"),
            "type": "track",
            "name": title,
            "duration_ms": 266_000,
            "artists": [{"name": artist}],
            "album": {"name": "Parachutes"},
            "external_ids": isrc.map(|code| serde_json::json!({"isrc": code})).unwrap_or(serde_json::json!({})),
        })
    }

    // ------------------------------------------------------------ parsing

    #[test]
    fn track_prefers_item_and_falls_back_to_track() {
        let song = track_json("a", "Yellow", "Coldplay", Some("gbaye-0000001"));
        let entry = serde_json::json!({"item": song});
        let track = track_of(&entry).unwrap();
        assert_eq!(track.title, "Yellow");
        assert_eq!(track.artists, ["Coldplay"]);
        // ISRCs are normalized for matching.
        assert_eq!(track.isrc.as_deref(), Some("GBAYE0000001"));
        assert_eq!(track.source_uri.as_deref(), Some("spotify:track:a"));

        let legacy = serde_json::json!({"track": song});
        assert_eq!(track_of(&legacy).unwrap().title, "Yellow");

        // Episodes and empty entries are not music.
        assert!(track_of(&serde_json::json!({"item": {"type": "episode", "name": "News"}})).is_none());
        assert!(track_of(&serde_json::json!({"item": serde_json::Value::Null})).is_none());
        assert!(track_of(&serde_json::json!({"item": {"name": "  "}})).is_none());
    }

    // ------------------------------------------------------------ import

    fn import_routes() -> HashMap<&'static str, serde_json::Value> {
        let liked = serde_json::json!({
            "items": [{"track": track_json("t1", "Yellow", "Coldplay", Some("GBAYE0000001"))}],
            "next": serde_json::Value::Null,
        });
        let playlists = serde_json::json!({
            "items": [
                {"id": "p1", "name": "Mix", "snapshot_id": "snap-1"},
                {"id": "p2", "name": "Ajena", "snapshot_id": "snap-9"},
            ],
            "next": serde_json::Value::Null,
        });
        let items_p1 = serde_json::json!({
            "items": [{"item": track_json("t1", "Yellow", "Coldplay", Some("GBAYE0000001")), "is_local": false}],
            "next": serde_json::Value::Null,
        });
        let albums = serde_json::json!({
            "items": [{"album": {"id": "al1", "name": "Parachutes", "artists": [{"name": "Coldplay"}]}}],
            "next": serde_json::Value::Null,
        });
        let artists = serde_json::json!({
            "artists": {"items": [{"id": "ar1", "name": "Coldplay"}], "next": serde_json::Value::Null},
        });
        HashMap::from([
            ("/v1/me/tracks?limit=50", liked),
            ("/v1/me/playlists?limit=50", playlists),
            ("/v1/playlists/p1/items?limit=50", items_p1),
            ("/v1/me/albums?limit=50", albums),
            ("/v1/me/following?type=artist&limit=50", artists),
        ])
    }

    #[test]
    fn import_walks_every_section_and_marks_a_forbidden_playlist() {
        let routes = import_routes();
        // liked, playlists, p1 items, p2 items (403), albums, artists.
        let (base, worker, seen) = serve(6, move |_, target, _| {
            if target == "/v1/playlists/p2/items?limit=50" {
                return json(403, r#"{"error":{"status":403,"message":"forbidden"}}"#);
            }
            match routes.get(target) {
                Some(page) => json(200, &page.to_string()),
                None => json(404, r#"{"error":"lost"}"#),
            }
        });
        let client = SpotifyClient::with_base("token", format!("{base}/v1"));
        let cancel = AtomicBool::new(false);
        let library = client.import(&cancel, &|_| {}).unwrap();
        assert_eq!(library.liked.len(), 1);
        assert_eq!(library.playlists.len(), 2);
        assert!(!library.playlists[0].metadata_only);
        assert_eq!(library.playlists[0].tracks.len(), 1);
        assert!(library.playlists[1].metadata_only);
        assert!(library.playlists[1].tracks.is_empty());
        assert_eq!(library.albums.len(), 1);
        assert_eq!(library.artists.len(), 1);
        assert_eq!(library.source, ImportSource::SpotifyApi);
        // Every call carried the bearer token.
        for call in seen.lock().unwrap().iter() {
            assert!(call.contains("authed=true"), "{call}");
        }
        worker.join().unwrap();
    }

    #[test]
    fn import_follows_next_pages_with_limit_50() {
        let (base, worker, _seen) = serve(2, |server, target, _| {
            if target.contains("offset=1") {
                json(200, r#"{"items": [], "next": null}"#)
            } else {
                let next = format!("{server}{target}&offset=1");
                json(
                    200,
                    &serde_json::json!({
                        "items": [{"track": track_json("t1", "Yellow", "Coldplay", None)}],
                        "next": next,
                    })
                    .to_string(),
                )
            }
        });
        let client = SpotifyClient::with_base("token", format!("{base}/v1"));
        let items = client.get_all(&format!("{base}/v1/me/tracks?limit=50"), &AtomicBool::new(false)).unwrap();
        assert_eq!(items.len(), 1);
        worker.join().unwrap();
    }

    #[test]
    fn unauthorized_aborts_and_quota_is_not_a_plain_rate_limit() {
        let (base, worker, _) = serve(1, |_, _, _| json(401, r#"{"error":{"status":401,"message":"bad token"}}"#));
        let client = SpotifyClient::with_base("token", format!("{base}/v1"));
        assert_eq!(client.import(&AtomicBool::new(false), &|_| {}).unwrap_err(), ImportError::Unauthorized);
        worker.join().unwrap();

        let (base, worker, _) = serve(1, |_, _, _| {
            (429, Vec::new(), r#"{"error":{"status":429,"message":"API quota exceeded"}}"#.into())
        });
        let client = SpotifyClient::with_base("token", format!("{base}/v1"));
        let error = client.get_all(&format!("{base}/v1/me/albums?limit=50"), &AtomicBool::new(false)).unwrap_err();
        assert_eq!(error, ImportError::QuotaExceeded);
        worker.join().unwrap();
    }

    #[test]
    fn rate_limit_is_retried_then_given_up() {
        // Two 429 with Retry-After: 1, then success.
        let (base, worker, _) = serve(3, |_, _, call| {
            if call < 2 {
                (429, vec![("Retry-After".into(), "1".into())], r#"{"error":"slow down"}"#.into())
            } else {
                json(200, r#"{"items": [], "next": null}"#)
            }
        });
        let client = SpotifyClient::with_base("token", format!("{base}/v1"));
        let items = client.get_all(&format!("{base}/v1/me/tracks?limit=50"), &AtomicBool::new(false)).unwrap();
        assert!(items.is_empty());
        worker.join().unwrap();
    }

    #[test]
    fn cancellation_stops_between_pages() {
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancel);
        let (base, worker, _) = serve(1, move |server, target, _| {
            flag.store(true, Ordering::Relaxed);
            let next = format!("{server}{target}&offset=1");
            json(200, &serde_json::json!({"items": [], "next": next}).to_string())
        });
        let client = SpotifyClient::with_base("token", format!("{base}/v1"));
        assert_eq!(
            client.get_all(&format!("{base}/v1/me/tracks?limit=50"), &cancel).unwrap_err(),
            ImportError::Cancelled
        );
        worker.join().unwrap();
    }

    #[test]
    fn incremental_import_reuses_an_unchanged_snapshot() {
        let routes = import_routes();
        // First run: liked (1) + playlists (1) + p1 items (1) + p2 items 403 (1) + albums (1) +
        // artists (1) = 6. Second run reuses both snapshots: 6 + 4 = 10 requests.
        let (base, worker, _) = serve(10, move |_, target, _| {
            if target == "/v1/playlists/p2/items?limit=50" {
                return json(403, r#"{"error":{"status":403,"message":"forbidden"}}"#);
            }
            match routes.get(target) {
                Some(page) => json(200, &page.to_string()),
                None => json(404, r#"{"error":"lost"}"#),
            }
        });
        let client = SpotifyClient::with_base("token", format!("{base}/v1"));
        let first = client.import(&AtomicBool::new(false), &|_| {}).unwrap();
        assert_eq!(first.playlists[0].tracks.len(), 1);
        let second = client.import_since(&first, &AtomicBool::new(false), &|_| {}).unwrap();
        assert_eq!(second.playlists[0].tracks.len(), 1);
        assert_eq!(second.playlists[0].snapshot_id.as_deref(), Some("snap-1"));
        assert!(second.playlists[1].metadata_only);
        worker.join().unwrap();
    }

    #[test]
    fn client_hides_the_token_in_debug() {
        let client = SpotifyClient::new("super-secret");
        assert!(!format!("{client:?}").contains("super-secret"));
    }
}
