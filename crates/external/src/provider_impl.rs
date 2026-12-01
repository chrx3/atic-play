//! [`ExternalProvider`]: one approved external adapter as a `play_provider::Provider`.
//!
//! Every trait call becomes one JSON-RPC call with native ids. `http` streams are probed
//! with `Range: bytes=0-0` like `play-subsonic` does: without ranges the stream is refused.
//! `file` streams need `allowLocalFileAudio` and an existing canonical path.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use play_provider::{
    AccountInfo, AlbumCard, AlbumDetail, ArtistCard, ArtistDetail, Capabilities, PlaylistCard,
    Provider, ProviderError, ProviderInfo, ProviderStatus, Quality, SearchResults, Shelf,
    StreamInfo, StreamLocation, StreamRequest, Track,
};
use serde_json::Value;

use crate::error::{ExternalError, provider_error_of};
use crate::limits::method;
use crate::manifest::AdapterManifest;
use crate::proto::{
    AccountWire, AlbumDetailWire, ArtistDetailWire, AuthStatusWire, AuthStep, SearchWire, ShelfWire,
    StreamSource, TrackWire, shelves_of, search_of, suggestions_of, tracks_of,
};
use crate::supervisor::{SupervisedAdapter, SupervisorState};

const RANGE_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_ERROR_BODY_BYTES: u64 = 64 * 1024;

const MSG_NO_SEEK: &str = "el adaptador no permite saltar en esta canción";
const MSG_FILE_FORBIDDEN: &str = "el adaptador no tiene permiso para usar archivos locales";

/// One external adapter behind the provider contract. Share it with an `Arc` in the `Hub`.
pub struct ExternalProvider {
    id: String,
    name: String,
    dir: PathBuf,
    manifest: AdapterManifest,
    supervised: SupervisedAdapter,
    capabilities: Capabilities,
    agent: ureq::Agent,
}

impl std::fmt::Debug for ExternalProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExternalProvider")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("manifest", &self.manifest.provider_id)
            .field("capabilities", &self.capabilities)
            .finish()
    }
}

impl ExternalProvider {
    /// Wraps an approved manifest; shakes hands with the adapter right away so a broken
    /// adapter fails activation loudly instead of on first use.
    pub fn start(
        manifest: AdapterManifest,
        dir: &std::path::Path,
        supervised: SupervisedAdapter,
    ) -> Result<Arc<Self>, ExternalError> {
        let id = manifest.provider_id.clone();
        if !play_provider::ids::is_valid_provider_id(&id) {
            return Err(ExternalError::Invalid("el providerId no es válido".into()));
        }
        // The handshake happens now, inside `connection()`: a broken adapter fails here.
        let hello = supervised.connection()?.hello();
        let capabilities = capabilities_of(&hello.capabilities);
        let agent_config = ureq::Agent::config_builder()
            .user_agent(concat!("atic-play-external/", env!("CARGO_PKG_VERSION")))
            .timeout_global(Some(RANGE_TIMEOUT))
            .http_status_as_error(false)
            .build();
        Ok(Arc::new(Self {
            name: manifest.name.clone(),
            id,
            dir: dir.to_path_buf(),
            manifest,
            supervised,
            capabilities,
            agent: ureq::Agent::new_with_config(agent_config),
        }))
    }

    /// Stops the adapter process.
    pub fn shutdown(&self) {
        self.supervised.stop();
    }

    /// The adapter folder, for the UI.
    pub fn dir(&self) -> PathBuf {
        self.dir.clone()
    }

    /// The supervisor behind this provider (state, reactivation).
    pub fn supervisor_state(&self) -> SupervisorState {
        self.supervised.state()
    }

    /// Forgets the disabled state so the next call tries again.
    pub fn reactivate(&self) {
        self.supervised.reactivate();
    }

    fn rpc<T: serde::de::DeserializeOwned>(&self, rpc_method: &str, params: Value) -> Result<T, ExternalError> {
        let connection = self
            .supervised
            .connection()
            .inspect_err(|error| {
                if connection_dead(error) {
                    self.supervised.note_failure();
                }
            })?;
        let result = connection.call::<T>(rpc_method, params);
        if connection.is_dead() {
            self.supervised.note_failure();
        }
        result
    }

    /// A list answer: either the bare array or `{key: [...]}`.
    fn value_list(&self, rpc_method: &str, params: Value, key: &str) -> Result<Value, ExternalError> {
        self.rpc::<Value>(rpc_method, params).map(|value| {
            value.get(key).cloned().unwrap_or(value)
        })
    }

    fn decode_tracks(&self, rpc_method: &str, params: Value) -> Result<Vec<Track>, ProviderError> {
        self.value_list(rpc_method, params, "tracks")
            .and_then(|value| {
                serde_json::from_value::<Vec<TrackWire>>(value)
                    .map_err(|error| ExternalError::Invalid(format!("el adaptador respondió algo inesperado ({error})")))
            })
            .map(tracks_of)
            .map_err(|error| provider_error_of(&error))
    }

    fn auth_signed_in(&self) -> Result<bool, ExternalError> {
        let status: AuthStatusWire = self.rpc(method::AUTH_STATUS, serde_json::json!({}))?;
        Ok(status.signed_in)
    }

    // ------------------------------------------------------------ auth for the UI

    /// Whether the adapter holds a login.
    pub fn auth_status(&self) -> Result<bool, ProviderError> {
        self.auth_signed_in().map_err(|error| provider_error_of(&error))
    }

    /// Starts the guided login; the UI renders the returned step.
    pub fn start_login(&self) -> Result<AuthStep, ProviderError> {
        self.rpc::<AuthStep>(method::AUTH_START, serde_json::json!({})).map_err(|error| provider_error_of(&error))
    }

    /// Sends one field of the guided login. `value` is a secret: it never reaches logs.
    pub fn submit_field(&self, key: &str, value: &str) -> Result<AuthStep, ProviderError> {
        let params = serde_json::json!({ "key": key, "value": value });
        self.rpc::<AuthStep>(method::AUTH_FIELD, params).map_err(|error| provider_error_of(&error))
    }

    /// Forgets the login the adapter keeps in its own data dir.
    pub fn logout(&self) -> Result<(), ProviderError> {
        self.rpc::<Value>(method::AUTH_LOGOUT, serde_json::json!({})).map(|_| ()).map_err(|error| provider_error_of(&error))
    }

    /// The live connection, spawning it again when the adapter had crashed.
    /// The UI uses it to cancel a slow call or to read the log view process.
    pub fn connection(&self) -> Result<Arc<crate::process::AdapterConnection>, ExternalError> {
        self.supervised.connection()
    }

    /// A raw JSON-RPC call to the adapter (the app's log view and tests use it for
    /// adapter-specific helpers). Times out per method.
    pub fn raw_call(&self, rpc_method: &str, params: Value) -> Result<Value, ExternalError> {
        let connection = self.supervised.connection()?;
        let result = connection.call_raw(rpc_method, params);
        if connection.is_dead() {
            self.supervised.note_failure();
        }
        result
    }

    /// The last bytes of the adapter's `stderr`, for the «Ver registros» view.
    pub fn stderr_log(&self) -> String {
        self.supervised.live().map(|connection| connection.stderr_log()).unwrap_or_default()
    }

    /// Whether the process is currently running.
    pub fn is_running(&self) -> bool {
        self.supervised.live().is_some()
    }

    // ------------------------------------------------------------ streams

    fn resolve_source(&self, native_id: &str, request: &StreamRequest) -> Result<StreamSource, ProviderError> {
        let params = serde_json::json!({
            "trackId": native_id,
            "quality": { "preference": preference_of(request.max), "maxBitrateKb": max_kbps_of(request.max) },
        });
        self.rpc::<StreamSource>(method::RESOLVE, params).map_err(|error| provider_error_of(&error))
    }

    fn stream_from(&self, source: StreamSource) -> Result<StreamInfo, ProviderError> {
        match source {
            StreamSource::Http { url, headers, content_length, mime, bitrate, codec, sample_rate, depth, gain_db, peak, .. } => {
                StreamSource::check_http_url(&url)
                    .map_err(|_| ProviderError::Unavailable("el adaptador dio una dirección inválida".into()))?;
                let headers: Vec<(String, String)> =
                    headers.into_iter().filter(|header| !header.name.trim().is_empty()).take(16).map(|header| (header.name, header.value)).collect();
                let probe = self.probe_ranges(&url, &headers)?;
                let format = format_of(codec, bitrate, sample_rate, depth);
                Ok(StreamInfo {
                    location: StreamLocation::Http {
                        url,
                        headers,
                        len: probe.or(content_length).filter(|len| *len > 0),
                    },
                    gain_db: gain_db.unwrap_or(0.),
                    peak: peak.filter(|peak| *peak > 0. && *peak <= 2.),
                    mime: mime.filter(|mime| !mime.trim().is_empty()),
                    bitrate,
                    format,
                    expires_at: None,
                })
            }
            StreamSource::File { path, mime, bitrate, codec, sample_rate, depth, gain_db, peak, .. } => {
                if !self.manifest.permissions.allow_local_file_audio {
                    return Err(ProviderError::Other(MSG_FILE_FORBIDDEN.into()));
                }
                let canonical = PathBuf::from(&path)
                    .canonicalize()
                    .map_err(|_| ProviderError::NotFound)?;
                if !canonical.is_file() {
                    return Err(ProviderError::NotFound);
                }
                let format = format_of(codec, bitrate, sample_rate, depth);
                let mut info = StreamInfo::file(canonical);
                info.gain_db = gain_db.unwrap_or(0.);
                info.peak = peak.filter(|peak| *peak > 0. && *peak <= 2.);
                info.mime = mime.filter(|mime| !mime.trim().is_empty());
                info.bitrate = bitrate;
                info.format = format;
                Ok(info)
            }
        }
    }

    /// Asks the url for its first byte to learn whether the player can seek in it.
    fn probe_ranges(&self, url: &str, headers: &[(String, String)]) -> Result<Option<u64>, ProviderError> {
        let mut request = self.agent.get(url);
        for (name, value) in headers {
            request = request.header(name, value);
        }
        let mut response = request
            .header("Range", "bytes=0-0")
            .call()
            .map_err(|error| ProviderError::Network(transport_detail(&error)))?;
        let status = response.status().as_u16();
        let header = |name: &str| {
            response.headers().get(name).and_then(|value| value.to_str().ok()).map(|value| value.trim().to_string())
        };
        let content_type = header("content-type").unwrap_or_default().to_ascii_lowercase();
        if content_type.contains("json") {
            let body = response
                .body_mut()
                .with_config()
                .limit(MAX_ERROR_BODY_BYTES)
                .read_to_string()
                .unwrap_or_default();
            return Err(reply_error(status, &body));
        }
        match status {
            206 => Ok(header("content-range").as_deref().and_then(range_total)),
            200 if header("accept-ranges").is_some_and(|value| value.eq_ignore_ascii_case("bytes")) => {
                Ok(header("content-length").and_then(|value| value.parse().ok()))
            }
            401 | 403 => Err(ProviderError::SignedOut),
            404 => Err(ProviderError::NotFound),
            500..=599 => Err(ProviderError::Unavailable(format!("el servicio respondió con un error ({status})"))),
            _ => Err(ProviderError::Unavailable(MSG_NO_SEEK.into())),
        }
    }
}

/// Maps the declared wire capabilities to the provider contract.
fn capabilities_of(declared: &[String]) -> Capabilities {
    let has = |name: &str| declared.iter().any(|item| item == name);
    Capabilities {
        catalog: has("catalog"),
        library: has("library"),
        stream: has("stream"),
        write: has("write"),
        lyrics: has("lyrics"),
        isrc_lookup: has("isrcLookup"),
        radio: has("radio"),
        history: has("history"),
    }
}

fn connection_dead(error: &ExternalError) -> bool {
    matches!(error, ExternalError::Unavailable(_))
}

fn preference_of(max: Quality) -> &'static str {
    match max {
        Quality::Low => "low",
        Quality::Normal => "normal",
        Quality::High => "high",
        Quality::Lossless => "lossless",
        Quality::HiRes => "hi_res",
    }
}

fn max_kbps_of(max: Quality) -> Option<u32> {
    match max {
        Quality::Low => Some(96),
        Quality::Normal => Some(160),
        Quality::High => Some(320),
        Quality::Lossless | Quality::HiRes => None,
    }
}

fn format_of(
    codec: Option<String>,
    bitrate_bps: Option<u32>,
    sample_rate: Option<u32>,
    depth: Option<u8>,
) -> Option<play_provider::StreamFormat> {
    let name = codec?;
    let lower = name.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    let codec = match lower.as_str() {
        "aac" | "mp4a" => play_provider::Codec::Aac,
        "mp3" => play_provider::Codec::Mp3,
        "flac" => play_provider::Codec::Flac,
        "alac" => play_provider::Codec::Alac,
        "vorbis" => play_provider::Codec::Vorbis,
        "opus" => play_provider::Codec::Opus,
        "wav" => play_provider::Codec::Wav,
        "aiff" => play_provider::Codec::Aiff,
        _ => play_provider::Codec::Other(name.trim().to_uppercase()),
    };
    Some(play_provider::StreamFormat {
        codec,
        bitrate_kbps: bitrate_bps.filter(|bps| *bps > 0).map(|bps| bps / 1000).filter(|kbps| *kbps > 0),
        sample_rate: sample_rate.filter(|rate| *rate > 0),
        bit_depth: depth.filter(|depth| (1..=64).contains(depth)),
    })
}

/// `bytes 0-0/6556160` -> `6556160`.
fn range_total(content_range: &str) -> Option<u64> {
    content_range.rsplit_once('/')?.1.trim().parse().ok()
}

/// A short fixed description of a transport failure. The `ureq` text can carry the url (and
/// with it headers or tokens), so it is never used.
fn transport_detail(error: &ureq::Error) -> String {
    use ureq::Error;
    match error {
        Error::Timeout(_) => "se agotó el tiempo de espera".into(),
        Error::HostNotFound => "no se encontró el servidor".into(),
        Error::ConnectionFailed => "no se pudo conectar con el servicio".into(),
        Error::Io(io) if io.kind() == std::io::ErrorKind::ConnectionRefused => "el servicio rechazó la conexión".into(),
        Error::Io(_) => "se cortó la conexión con el servicio".into(),
        Error::Tls(_) => "falló la conexión segura del servicio".into(),
        Error::BadUri(_) | Error::Http(_) => "la dirección del servicio no es válida".into(),
        _ => "no se pudo hablar con el servicio".into(),
    }
}

/// An answer with a JSON body where audio was expected: it is the adapter's own error page.
fn reply_error(http_status: u16, _body: &str) -> ProviderError {
    match http_status {
        401 | 403 => ProviderError::SignedOut,
        404 => ProviderError::NotFound,
        429 => ProviderError::Unavailable("el servicio recibió demasiadas peticiones; intenta de nuevo en un rato".into()),
        500..=599 => ProviderError::Unavailable(format!("el servicio respondió con un error ({http_status})")),
        _ => ProviderError::Unavailable(MSG_NO_SEEK.into()),
    }
}

// ------------------------------------------------------------ the Provider contract

impl Provider for ExternalProvider {
    fn info(&self) -> ProviderInfo {
        ProviderInfo {
            id: self.id.clone(),
            kind: "external".into(),
            name: self.name.clone(),
            capabilities: self.capabilities,
        }
    }

    fn status(&self) -> ProviderStatus {
        if self.supervised.state() != SupervisorState::Running {
            return ProviderStatus::Unavailable;
        }
        let Some(connection) = self.supervised.live() else {
            return ProviderStatus::Unavailable;
        };
        if connection.is_dead() {
            return ProviderStatus::Unavailable;
        }
        match connection.call::<AuthStatusWire>(method::AUTH_STATUS, serde_json::json!({})) {
            Ok(status) if status.signed_in => ProviderStatus::Connected,
            Ok(_) => ProviderStatus::SignedOut,
            Err(ExternalError::Adapter(error)) if error.code == 1001 => ProviderStatus::SignedOut,
            Err(ExternalError::Adapter(error)) if error.code == 1006 => ProviderStatus::Connected,
            Err(_) => ProviderStatus::Unavailable,
        }
    }

    fn home(&self) -> Result<Vec<Shelf>, ProviderError> {
        self.value_list(method::HOME, serde_json::json!({}), "shelves")
            .and_then(|value| {
                serde_json::from_value::<Vec<ShelfWire>>(value)
                    .map_err(|error| ExternalError::Invalid(format!("el adaptador respondió algo inesperado ({error})")))
            })
            .map(shelves_of)
            .map_err(|error| provider_error_of(&error))
    }

    fn search(&self, query: &str) -> Result<SearchResults, ProviderError> {
        let query = query.trim();
        if query.is_empty() {
            return Ok(SearchResults::default());
        }
        self.rpc::<SearchWire>(method::SEARCH, serde_json::json!({ "query": query, "limit": 25 }))
            .map(search_of)
            .map_err(|error| provider_error_of(&error))
    }

    fn search_suggestions(&self, query: &str) -> Result<Vec<String>, ProviderError> {
        let query = query.trim();
        if query.is_empty() {
            return Ok(Vec::new());
        }
        self.rpc::<Value>(method::SUGGESTIONS, serde_json::json!({ "query": query }))
            .map(|value| value.get("suggestions").cloned().unwrap_or(value))
            .map(|value| value.as_array().cloned().unwrap_or_default())
            .map(suggestions_of)
            .map_err(|error| provider_error_of(&error))
    }

    fn album(&self, album_id: &str) -> Result<AlbumDetail, ProviderError> {
        let detail: AlbumDetailWire =
            self.rpc(method::ALBUM, serde_json::json!({ "albumId": album_id })).map_err(|error| provider_error_of(&error))?;
        let Some(album) = album_of(detail.album) else {
            return Err(ProviderError::NotFound);
        };
        Ok(AlbumDetail { album, tracks: tracks_of(detail.tracks) })
    }

    fn artist(&self, artist_id: &str) -> Result<ArtistDetail, ProviderError> {
        let detail: ArtistDetailWire = self
            .rpc(method::ARTIST, serde_json::json!({ "artistId": artist_id }))
            .map_err(|error| provider_error_of(&error))?;
        let Some(artist) = artist_of(detail.artist) else {
            return Err(ProviderError::NotFound);
        };
        Ok(ArtistDetail {
            artist,
            top_songs: tracks_of(detail.top_songs),
            albums: detail.albums.into_iter().filter_map(album_of).collect(),
        })
    }

    fn playlist(&self, playlist_id: &str) -> Result<Vec<Track>, ProviderError> {
        self.decode_tracks(method::PLAYLIST, serde_json::json!({ "playlistId": playlist_id }))
    }

    fn up_next(&self, track_id: &str) -> Result<Vec<Track>, ProviderError> {
        self.decode_tracks(method::UP_NEXT, serde_json::json!({ "trackId": track_id }))
    }

    fn stream(&self, native_id: &str, request: &StreamRequest) -> Result<StreamInfo, ProviderError> {
        let source = self.resolve_source(native_id, request)?;
        self.stream_from(source)
    }

    fn find_by_isrc(&self, isrc: &str) -> Result<Option<Track>, ProviderError> {
        if isrc.trim().is_empty() {
            return Ok(None);
        }
        self.rpc::<Value>(method::LOOKUP_ISRC, serde_json::json!({ "isrc": isrc.trim() }))
            .map(|value| value.get("track").cloned().unwrap_or(Value::Null))
            .and_then(|value| {
                if value.is_null() {
                    return Ok(None);
                }
                serde_json::from_value::<TrackWire>(value)
                    .map_err(|error| ExternalError::Invalid(format!("el adaptador respondió algo inesperado ({error})")))
                    .map(crate::proto::track_of)
            })
            .map_err(|error| provider_error_of(&error))
    }

    fn lyrics_lrc(&self, native_id: &str) -> Result<String, ProviderError> {
        let value: Value =
            self.rpc(method::LYRICS, serde_json::json!({ "trackId": native_id })).map_err(|error| provider_error_of(&error))?;
        value
            .get("lrc")
            .and_then(Value::as_str)
            .filter(|lrc| !lrc.trim().is_empty())
            .map(str::to_string)
            .ok_or(ProviderError::NotFound)
    }

    fn liked_songs(&self) -> Result<Vec<Track>, ProviderError> {
        self.decode_tracks(method::LIKED, serde_json::json!({}))
    }

    fn library_playlists(&self) -> Result<Vec<PlaylistCard>, ProviderError> {
        self.value_list(method::LIB_PLAYLISTS, serde_json::json!({}), "playlists")
            .and_then(|value| {
                serde_json::from_value::<Vec<crate::proto::PlaylistWire>>(value)
                    .map_err(|error| ExternalError::Invalid(format!("el adaptador respondió algo inesperado ({error})")))
            })
            .map(|wires| wires.into_iter().filter_map(crate::proto::playlist_card_of).collect())
            .map_err(|error| provider_error_of(&error))
    }

    fn library_albums(&self) -> Result<Vec<AlbumCard>, ProviderError> {
        self.value_list(method::LIB_ALBUMS, serde_json::json!({}), "albums")
            .and_then(|value| {
                serde_json::from_value::<Vec<crate::proto::AlbumWire>>(value)
                    .map_err(|error| ExternalError::Invalid(format!("el adaptador respondió algo inesperado ({error})")))
            })
            .map(|wires| wires.into_iter().filter_map(crate::proto::album_card_of).collect())
            .map_err(|error| provider_error_of(&error))
    }

    fn library_artists(&self) -> Result<Vec<ArtistCard>, ProviderError> {
        self.value_list(method::LIB_ARTISTS, serde_json::json!({}), "artists")
            .and_then(|value| {
                serde_json::from_value::<Vec<crate::proto::ArtistWire>>(value)
                    .map_err(|error| ExternalError::Invalid(format!("el adaptador respondió algo inesperado ({error})")))
            })
            .map(|wires| wires.into_iter().filter_map(crate::proto::artist_card_of).collect())
            .map_err(|error| provider_error_of(&error))
    }

    fn account(&self) -> Result<AccountInfo, ProviderError> {
        let account: AccountWire =
            self.rpc(method::ACCOUNT, serde_json::json!({})).map_err(|error| provider_error_of(&error))?;
        if account.name.trim().is_empty() {
            return Err(ProviderError::NotFound);
        }
        Ok(AccountInfo {
            name: account.name.trim().to_string(),
            handle: account.handle.and_then(|handle| {
                let trimmed = handle.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_string())
            }),
            photo: account.photo.and_then(|photo| {
                let trimmed = photo.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_string())
            }),
        })
    }

    fn history(&self) -> Result<Vec<Track>, ProviderError> {
        self.decode_tracks(method::HISTORY, serde_json::json!({}))
    }

    fn set_liked(&self, native_id: &str, liked: bool) -> Result<(), ProviderError> {
        self.rpc::<Value>(method::SET_LIKED, serde_json::json!({ "trackId": native_id, "liked": liked }))
            .map(|_| ())
            .map_err(|error| provider_error_of(&error))
    }

    fn add_to_playlist(&self, playlist_id: &str, native_id: &str) -> Result<(), ProviderError> {
        self.rpc::<Value>(
            method::ADD_TO_PLAYLIST,
            serde_json::json!({ "playlistId": playlist_id, "trackId": native_id }),
        )
        .map(|_| ())
        .map_err(|error| provider_error_of(&error))
    }

    fn create_playlist(&self, title: &str, native_id: &str) -> Result<String, ProviderError> {
        let value: Value = self
            .rpc(method::CREATE_PLAYLIST, serde_json::json!({ "title": title, "trackId": native_id }))
            .map_err(|error| provider_error_of(&error))?;
        value
            .get("playlistId")
            .and_then(Value::as_str)
            .filter(|id| !id.trim().is_empty())
            .map(str::to_string)
            .ok_or(ProviderError::NotFound)
    }
}

fn album_of(wire: crate::proto::AlbumWire) -> Option<AlbumCard> {
    crate::proto::album_card_of(wire)
}

fn artist_of(wire: crate::proto::ArtistWire) -> Option<ArtistCard> {
    crate::proto::artist_card_of(wire)
}
