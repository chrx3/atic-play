//! The wire: JSON-RPC 2.0 envelopes plus the camelCase provider shapes.
//!
//! Field names follow `play_provider::types` in camelCase. Ids are NATIVE here; the `Hub`
//! composes them. Every collection is truncated to the documented limit on decode.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::RpcError;
use crate::limits::{MAX_CARDS_PER_SHELF, MAX_SHELVES, MAX_SUGGESTIONS, MAX_TRACKS, MAX_URL_BYTES};

/// A JSON-RPC 2.0 request or notification on the wire.
#[derive(Clone, Debug, Serialize)]
pub struct RpcRequest {
    pub jsonrpc: String,
    pub method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<u64>,
}

impl RpcRequest {
    pub fn call(id: u64, method: &str, params: Value) -> Self {
        Self { jsonrpc: "2.0".into(), method: method.into(), params: Some(params), id: Some(id) }
    }

    pub fn notify(method: &str, params: Value) -> Self {
        Self { jsonrpc: "2.0".into(), method: method.into(), params: Some(params), id: None }
    }
}

/// A JSON-RPC 2.0 response or notification as read from the adapter. Public so the log
/// view can show what arrived on the wire.
#[derive(Clone, Debug, Deserialize)]
pub struct Incoming {
    #[serde(default)]
    pub jsonrpc: Option<String>,
    #[serde(default)]
    pub id: Option<serde_json::Value>,
    #[serde(default)]
    pub method: Option<String>,
    #[serde(default)]
    pub params: Option<Value>,
    #[serde(default)]
    pub result: Option<Value>,
    #[serde(default)]
    pub error: Option<WireError>,
}

/// An error object as it travels on the wire.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct WireError {
    pub code: i64,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub data: Option<WireErrorData>,
}

/// The extra data of application errors: `{retryAfterMs, userMessageEs}`.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WireErrorData {
    #[serde(default)]
    pub retry_after_ms: Option<u64>,
    #[serde(default)]
    pub user_message_es: Option<String>,
}

impl From<WireError> for RpcError {
    fn from(error: WireError) -> Self {
        RpcError {
            code: error.code,
            message: error.message,
            retry_after_ms: error.data.as_ref().and_then(|data| data.retry_after_ms),
            user_message: error.data.as_ref().and_then(|data| data.user_message_es.clone()),
        }
    }
}

impl From<RpcError> for WireError {
    fn from(error: RpcError) -> Self {
        let data = match (error.retry_after_ms, error.user_message) {
            (None, None) => None,
            (retry_after_ms, user_message_es) => Some(WireErrorData { retry_after_ms, user_message_es }),
        };
        WireError { code: error.code, message: error.message, data }
    }
}

/// What `initialize` sends: `{host: {apiVersion, maxMessageBytes, locale}}`.
pub fn initialize_params() -> Value {
    serde_json::json!({
        "host": {
            "apiVersion": crate::limits::API_VERSION,
            "maxMessageBytes": crate::limits::MAX_MESSAGE_BYTES,
            "locale": "es-CL",
        }
    })
}

/// The adapter side of the handshake.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Hello {
    pub provider_id: String,
    pub name: String,
    pub api_version: String,
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub permissions_in_use: PermissionsInUse,
}

/// Which permissions the adapter really uses right now.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PermissionsInUse {
    #[serde(default)]
    pub network_hosts: Vec<String>,
    #[serde(default)]
    pub allow_local_file_audio: bool,
    #[serde(default)]
    pub allow_browser_open: bool,
}

/// A playable source as the adapter describes it.
#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum StreamSource {
    #[serde(rename = "http")]
    Http {
        url: String,
        #[serde(default)]
        headers: Vec<WireHeader>,
        #[serde(default)]
        content_length: Option<u64>,
        #[serde(default)]
        mime: Option<String>,
        #[serde(default)]
        bitrate: Option<u32>,
        #[serde(default)]
        codec: Option<String>,
        #[serde(default)]
        sample_rate: Option<u32>,
        #[serde(default)]
        channels: Option<u8>,
        #[serde(default)]
        depth: Option<u8>,
        #[serde(default)]
        gain_db: Option<f32>,
        #[serde(default)]
        peak: Option<f32>,
    },
    #[serde(rename = "file")]
    File {
        path: String,
        #[serde(default)]
        mime: Option<String>,
        #[serde(default)]
        bitrate: Option<u32>,
        #[serde(default)]
        codec: Option<String>,
        #[serde(default)]
        sample_rate: Option<u32>,
        #[serde(default)]
        channels: Option<u8>,
        #[serde(default)]
        depth: Option<u8>,
        #[serde(default)]
        gain_db: Option<f32>,
        #[serde(default)]
        peak: Option<f32>,
    },
}

impl StreamSource {
    /// Rejects urls that are too long or use a surprising scheme.
    pub fn check_http_url(url: &str) -> Result<(), String> {
        if url.len() > MAX_URL_BYTES {
            return Err(format!("url de {} bytes", url.len()));
        }
        let lower = url.to_ascii_lowercase();
        if lower.starts_with("https://") || lower.starts_with("http://") {
            Ok(())
        } else {
            Err("esquema no_soportado".into())
        }
    }
}

/// One HTTP header of a stream source.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct WireHeader {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub value: String,
}

/// A track as it travels: the shape of `play_provider::Track` in camelCase.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackWire {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub artist: String,
    #[serde(default)]
    pub album: Option<String>,
    #[serde(default)]
    pub album_id: Option<String>,
    #[serde(default)]
    pub duration_ms: Option<u64>,
    #[serde(default)]
    pub thumbnail: Option<String>,
    #[serde(default)]
    pub isrc: Option<String>,
    #[serde(default)]
    pub format: Option<FormatWire>,
}

/// The format of a track or a stream source.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FormatWire {
    #[serde(default)]
    pub codec: Option<String>,
    #[serde(default)]
    pub bitrate_kbps: Option<u32>,
    #[serde(default)]
    pub sample_rate: Option<u32>,
    #[serde(default)]
    pub channels: Option<u8>,
    #[serde(default)]
    pub depth: Option<u8>,
}

/// An album, artist or playlist card on the wire.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AlbumWire {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub artist: String,
    #[serde(default)]
    pub year: Option<u32>,
    #[serde(default)]
    pub thumbnail: Option<String>,
}

/// An artist card on the wire.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtistWire {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub thumbnail: Option<String>,
}

/// A playlist card on the wire.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaylistWire {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub thumbnail: Option<String>,
}

/// A shelf card: `{kind: song|album|artist|playlist, …}`.
#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum CardWire {
    #[serde(rename = "song")]
    Song(TrackWire),
    #[serde(rename = "album")]
    Album(AlbumWire),
    #[serde(rename = "artist")]
    Artist(ArtistWire),
    #[serde(rename = "playlist")]
    Playlist(PlaylistWire),
}

/// A home shelf on the wire.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShelfWire {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub cards: Vec<CardWire>,
}

/// A search answer on the wire.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchWire {
    #[serde(default)]
    pub songs: Vec<TrackWire>,
    #[serde(default)]
    pub albums: Vec<AlbumWire>,
    #[serde(default)]
    pub artists: Vec<ArtistWire>,
    #[serde(default)]
    pub playlists: Vec<PlaylistWire>,
}

/// An album page on the wire.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AlbumDetailWire {
    #[serde(default)]
    pub album: AlbumWire,
    #[serde(default)]
    pub tracks: Vec<TrackWire>,
}

/// An artist page on the wire.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtistDetailWire {
    #[serde(default)]
    pub artist: ArtistWire,
    #[serde(default)]
    pub top_songs: Vec<TrackWire>,
    #[serde(default)]
    pub albums: Vec<AlbumWire>,
}

/// The signed-in account on the wire.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountWire {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub handle: Option<String>,
    #[serde(default)]
    pub photo: Option<String>,
}

/// The auth status on the wire: `{signedIn}`.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthStatusWire {
    #[serde(default)]
    pub signed_in: bool,
}

/// A guided login step for the UI to render. The host never opens a browser itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthStep {
    /// Show `url` so the user opens it (only when `allowBrowserOpen` was approved).
    OpenUrl(String),
    /// Ask the user for one field (password, code…); `secret` hides the typing.
    AskField { key: String, label: String, secret: bool },
    /// The login finished.
    Done,
}

impl<'de> Deserialize<'de> for AuthStep {
    fn deserialize<D: serde::Deserializer<'de>>(loader: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Raw {
            #[serde(default)]
            step: String,
            #[serde(default)]
            url: Option<String>,
            #[serde(default)]
            key: Option<String>,
            #[serde(default)]
            label: Option<String>,
            #[serde(default)]
            secret: bool,
        }
        let raw = Raw::deserialize(loader)?;
        match raw.step.as_str() {
            "openUrl" => raw
                .url
                .filter(|url| !url.is_empty())
                .map(AuthStep::OpenUrl)
                .ok_or_else(|| serde::de::Error::custom("openUrl needs url")),
            "askField" => match (raw.key, raw.label) {
                (Some(key), Some(label)) if !key.is_empty() && !label.is_empty() => {
                    Ok(AuthStep::AskField { key, label, secret: raw.secret })
                }
                _ => Err(serde::de::Error::custom("askField needs key and label")),
            },
            "done" => Ok(AuthStep::Done),
            other => Err(serde::de::Error::custom(format!("unknown auth step: {other}"))),
        }
    }
}

impl Serialize for AuthStep {
    fn serialize<S: serde::Serializer>(&self, out: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        match self {
            AuthStep::OpenUrl(url) => {
                let mut step = out.serialize_struct("AuthStep", 2)?;
                step.serialize_field("step", "openUrl")?;
                step.serialize_field("url", url)?;
                step.end()
            }
            AuthStep::AskField { key, label, secret } => {
                let mut step = out.serialize_struct("AuthStep", 4)?;
                step.serialize_field("step", "askField")?;
                step.serialize_field("key", key)?;
                step.serialize_field("label", label)?;
                step.serialize_field("secret", secret)?;
                step.end()
            }
            AuthStep::Done => {
                let mut step = out.serialize_struct("AuthStep", 1)?;
                step.serialize_field("step", "done")?;
                step.end()
            }
        }
    }
}

// ------------------------------------------------------------ conversions

fn empty_to_none(text: Option<String>) -> Option<String> {
    text.and_then(|text| {
        let trimmed = text.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    })
}

fn codec_of(name: Option<String>) -> Option<play_provider::Codec> {
    let name = name?;
    let lower = name.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    Some(match lower.as_str() {
        "aac" | "mp4a" => play_provider::Codec::Aac,
        "mp3" => play_provider::Codec::Mp3,
        "flac" => play_provider::Codec::Flac,
        "alac" => play_provider::Codec::Alac,
        "vorbis" => play_provider::Codec::Vorbis,
        "opus" => play_provider::Codec::Opus,
        "wav" => play_provider::Codec::Wav,
        "aiff" => play_provider::Codec::Aiff,
        _ => play_provider::Codec::Other(name.trim().to_uppercase()),
    })
}

fn format_of(wire: Option<FormatWire>) -> Option<play_provider::StreamFormat> {
    let wire = wire?;
    let codec = codec_of(wire.codec)?;
    // Unknown bit depths or rates are dropped rather than guessed.
    let sample_rate = wire.sample_rate.filter(|rate| *rate > 0);
    let bit_depth = wire.depth.filter(|depth| (1..=64).contains(depth));
    Some(play_provider::StreamFormat {
        codec,
        bitrate_kbps: wire.bitrate_kbps.filter(|kbps| *kbps > 0),
        sample_rate,
        bit_depth,
    })
}

fn isrc_of(raw: Option<String>) -> Option<String> {
    let text = empty_to_none(raw)?;
    // Adapters sometimes send blanks or lists; keep the first plausible code.
    for part in text.split([',', ';', ' ', '\n', '\t']) {
        let candidate = part.trim().to_ascii_uppercase();
        if candidate.len() == 12 && candidate.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return Some(candidate);
        }
    }
    None
}

/// Decodes a track, dropping empty ids and titles.
pub fn track_of(wire: TrackWire) -> Option<play_provider::Track> {
    if wire.id.trim().is_empty() || wire.title.trim().is_empty() {
        log::debug!("external: adapter sent a track without id or title");
        return None;
    }
    let duration = wire.duration_ms.and_then(|ms| {
        (ms > 0 && ms < 24 * 3_600_000).then(|| Duration::from_millis(ms))
    });
    Some(play_provider::Track {
        id: wire.id.trim().to_string(),
        title: wire.title.trim().to_string(),
        artist: {
            let artist = wire.artist.trim();
            if artist.is_empty() { "Artista desconocido".into() } else { artist.to_string() }
        },
        album: empty_to_none(wire.album),
        album_id: empty_to_none(wire.album_id),
        duration,
        thumbnail: empty_to_none(wire.thumbnail),
        isrc: isrc_of(wire.isrc),
        format: format_of(wire.format),
    })
}

/// Decodes an album card, dropping empty ids and titles.
pub fn album_card_of(wire: AlbumWire) -> Option<play_provider::AlbumCard> {
    if wire.id.trim().is_empty() || wire.title.trim().is_empty() {
        return None;
    }
    Some(play_provider::AlbumCard {
        id: wire.id.trim().to_string(),
        title: wire.title.trim().to_string(),
        artist: {
            let artist = wire.artist.trim();
            if artist.is_empty() { "Artista desconocido".into() } else { artist.to_string() }
        },
        year: wire.year.filter(|year| (1000..=3000).contains(year)),
        thumbnail: empty_to_none(wire.thumbnail),
    })
}

/// Decodes an artist card, dropping empty ids and names.
pub fn artist_card_of(wire: ArtistWire) -> Option<play_provider::ArtistCard> {
    if wire.id.trim().is_empty() || wire.name.trim().is_empty() {
        return None;
    }
    Some(play_provider::ArtistCard {
        id: wire.id.trim().to_string(),
        name: wire.name.trim().to_string(),
        thumbnail: empty_to_none(wire.thumbnail),
    })
}

/// Decodes a playlist card, dropping empty ids and titles.
pub fn playlist_card_of(wire: PlaylistWire) -> Option<play_provider::PlaylistCard> {
    if wire.id.trim().is_empty() || wire.title.trim().is_empty() {
        return None;
    }
    Some(play_provider::PlaylistCard {
        id: wire.id.trim().to_string(),
        title: wire.title.trim().to_string(),
        author: empty_to_none(wire.author),
        thumbnail: empty_to_none(wire.thumbnail),
    })
}

fn card_of(wire: CardWire) -> Option<play_provider::Card> {
    match wire {
        CardWire::Song(track) => track_of(track).map(play_provider::Card::Song),
        CardWire::Album(album) => album_card_of(album).map(play_provider::Card::Album),
        CardWire::Artist(artist) => artist_card_of(artist).map(play_provider::Card::Artist),
        CardWire::Playlist(list) => playlist_card_of(list).map(play_provider::Card::Playlist),
    }
}

/// Decodes shelves, truncated to 10 × 100. Empty shelves are dropped.
pub fn shelves_of(wires: Vec<ShelfWire>) -> Vec<play_provider::Shelf> {
    wires
        .into_iter()
        .take(MAX_SHELVES)
        .filter_map(|shelf| {
            let title = shelf.title.trim().to_string();
            if title.is_empty() {
                return None;
            }
            let cards: Vec<play_provider::Card> =
                shelf.cards.into_iter().take(MAX_CARDS_PER_SHELF).filter_map(card_of).collect();
            (!cards.is_empty()).then_some(play_provider::Shelf { title, cards })
        })
        .collect()
}

/// Decodes a search answer.
pub fn search_of(wire: SearchWire) -> play_provider::SearchResults {
    play_provider::SearchResults {
        songs: wire.songs.into_iter().take(MAX_TRACKS).filter_map(track_of).collect(),
        albums: wire.albums.into_iter().filter_map(album_card_of).collect(),
        artists: wire.artists.into_iter().filter_map(artist_card_of).collect(),
        playlists: wire.playlists.into_iter().filter_map(playlist_card_of).collect(),
    }
}

/// Decodes a track list, truncated to 500.
pub fn tracks_of(wires: Vec<TrackWire>) -> Vec<play_provider::Track> {
    wires.into_iter().take(MAX_TRACKS).filter_map(track_of).collect()
}

/// Decodes suggestions, keeping at most 8 distinct non-empty names.
pub fn suggestions_of(values: Vec<Value>) -> Vec<String> {
    let mut out = Vec::new();
    for value in values {
        let Some(text) = value.as_str().map(str::trim) else { continue };
        if text.is_empty() || text.len() > 200 {
            continue;
        }
        if !out.iter().any(|known: &String| known.eq_ignore_ascii_case(text)) {
            out.push(text.to_string());
        }
        if out.len() >= MAX_SUGGESTIONS {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_urls_are_refused() {
        assert!(StreamSource::check_http_url("https://m.example/a").is_ok());
        assert!(StreamSource::check_http_url("ftp://m.example/a").is_err());
        assert!(StreamSource::check_http_url(&format!("https://m.example/{}", "a".repeat(3000))).is_err());
    }

    #[test]
    fn tracks_drop_empties_and_clean_isrcs() {
        let wire = TrackWire {
            id: " s1 ".into(),
            title: " Song ".into(),
            artist: "".into(),
            isrc: Some("xx, ESXYZ1234567 ".into()),
            duration_ms: Some(189_000),
            ..TrackWire::default()
        };
        let track = track_of(wire).unwrap();
        assert_eq!(track.id, "s1");
        assert_eq!(track.artist, "Artista desconocido");
        assert_eq!(track.isrc.as_deref(), Some("ESXYZ1234567"));
        assert_eq!(track.duration, Some(Duration::from_millis(189_000)));
        assert!(track_of(TrackWire::default()).is_none());
    }

    #[test]
    fn shelves_truncate_and_drop_empties() {
        let cards: Vec<CardWire> =
            (0..150).map(|i| CardWire::Song(TrackWire { id: format!("s{i}"), title: format!("T{i}"), artist: "A".into(), ..TrackWire::default() })).collect();
        let shelves = shelves_of(vec![
            ShelfWire { title: " Mix ".into(), cards },
            ShelfWire { title: "  ".into(), cards: Vec::new() },
        ]);
        assert_eq!(shelves.len(), 1);
        assert_eq!(shelves[0].cards.len(), MAX_CARDS_PER_SHELF);
    }

    #[test]
    fn auth_steps_round_trip() {
        let open = AuthStep::OpenUrl("https://m.example/login".into());
        let json = serde_json::to_value(&open).unwrap();
        assert_eq!(serde_json::from_value::<AuthStep>(json).unwrap(), open);
        let ask = AuthStep::AskField { key: "code".into(), label: "Código".into(), secret: true };
        let json = serde_json::to_value(&ask).unwrap();
        assert_eq!(serde_json::from_value::<AuthStep>(json).unwrap(), ask);
        assert!(serde_json::from_value::<AuthStep>(serde_json::json!({"step": "weird"})).is_err());
    }

    #[test]
    fn error_data_round_trips() {
        let rpc = RpcError { code: 1003, message: "slow down".into(), retry_after_ms: Some(500), user_message: None };
        let wire = WireError::from(rpc.clone());
        assert_eq!(RpcError::from(wire).retry_after_ms, Some(500));
        assert_eq!(RpcError::from(WireError { code: 1008, message: "x".into(), data: None }).code, 1008);
    }
}
