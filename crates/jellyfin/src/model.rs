//! The parts of the Jellyfin JSON that the adapter reads. Everything is lenient: missing
//! fields fall back to defaults, because servers of different versions answer with different
//! shapes.

use std::collections::HashMap;

use serde::Deserialize;

/// One row of a query answer (`Items`, `Similar`, playlist items…).
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
pub(crate) struct QueryResult<T> {
    pub items: Vec<T>,
    pub total_record_count: Option<i64>,
}

/// A music piece, album, artist or playlist. Only the fields the adapter reads are here.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
pub(crate) struct BaseItem {
    pub id: String,
    pub name: String,
    /// `Audio`, `MusicAlbum`, `MusicArtist`, `Playlist`…
    #[serde(rename = "Type")]
    pub kind: String,
    /// `music` for a music library, `playlists`…
    pub collection_type: Option<String>,
    /// File extension without the dot (`mp3`, `flac`), when the server says it.
    pub container: Option<String>,
    pub index_number: Option<i64>,
    pub parent_index_number: Option<i64>,
    /// 100 ns ticks; divide by 10 000 for milliseconds.
    pub run_time_ticks: Option<i64>,
    pub production_year: Option<u32>,
    pub is_folder: bool,
    pub parent_id: Option<String>,
    #[serde(default)]
    pub artists: Vec<String>,
    #[serde(default)]
    pub artist_items: Vec<NameId>,
    pub album: Option<String>,
    pub album_id: Option<String>,
    pub album_artist: Option<String>,
    #[serde(default)]
    pub album_artists: Vec<NameId>,
    pub album_primary_image_tag: Option<String>,
    #[serde(default)]
    pub image_tags: HashMap<String, String>,
    pub parent_backdrop_item_id: Option<String>,
    #[serde(default)]
    pub media_sources: Vec<MediaSource>,
    pub normalization_gain: Option<f64>,
    pub has_lyrics: Option<bool>,
    pub child_count: Option<i64>,
    #[serde(default)]
    pub provider_ids: HashMap<String, String>,
}

/// A named id, as in `ArtistItems` and `AlbumArtists`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
pub(crate) struct NameId {
    pub name: String,
    pub id: String,
}

/// One playable file of an item.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
pub(crate) struct MediaSource {
    pub container: Option<String>,
    pub size: Option<u64>,
    /// Bits per second of the whole file.
    pub bitrate: Option<u32>,
    pub run_time_ticks: Option<i64>,
    #[serde(default)]
    pub media_streams: Vec<MediaStream>,
}

/// One stream inside a file. The adapter only reads audio ones.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
pub(crate) struct MediaStream {
    /// `mp3`, `flac`, `aac`…
    pub codec: Option<String>,
    /// Bits per second.
    pub bit_rate: Option<u32>,
    pub channels: Option<u32>,
    pub sample_rate: Option<u32>,
    pub bit_depth: Option<u32>,
    /// `Audio`, `Video`, `Subtitle`…
    #[serde(rename = "Type")]
    pub kind: String,
}

/// The answer of `AuthenticateByName`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
pub(crate) struct AuthResult {
    pub access_token: Option<String>,
    pub server_id: Option<String>,
    pub user: Option<UserRef>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
pub(crate) struct UserRef {
    pub id: String,
    pub name: Option<String>,
}

/// The answer of `System/Info/Public`: no login needed.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
pub(crate) struct PublicInfo {
    pub server_name: Option<String>,
    pub version: Option<String>,
    pub id: Option<String>,
}

/// The answer of `Audio/{id}/Lyrics`. `Start` is in 100 ns ticks.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
pub(crate) struct LyricDto {
    #[serde(default)]
    pub lyrics: Vec<LyricLine>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
pub(crate) struct LyricLine {
    pub text: String,
    pub start: Option<i64>,
}

/// The answer of creating a playlist.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "PascalCase")]
pub(crate) struct PlaylistCreated {
    pub id: String,
}
