//! The parts of the Subsonic / OpenSubsonic JSON that the adapter reads. Everything is lenient:
//! missing fields fall back to defaults and ids may arrive as strings or numbers, because
//! servers other than Navidrome are less strict about types.

use serde::{Deserialize, Deserializer};

/// Accepts a JSON string or number and gives it back as a string.
fn id_string<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Raw {
        Text(String),
        Integer(i64),
        Float(f64),
    }
    Ok(match Raw::deserialize(deserializer)? {
        Raw::Text(text) => text,
        Raw::Integer(number) => number.to_string(),
        Raw::Float(number) => number.to_string(),
    })
}

fn optional_id<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Raw {
        Text(String),
        Integer(i64),
    }
    Ok(Option::<Raw>::deserialize(deserializer)?.map(|raw| match raw {
        Raw::Text(text) => text,
        Raw::Integer(number) => number.to_string(),
    }))
}

/// An array, a single object (older servers collapse one-element lists) or `null`.
fn many<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Raw<T> {
        Many(Vec<T>),
        One(T),
    }
    Ok(match Option::<Raw<T>>::deserialize(deserializer)? {
        Some(Raw::Many(items)) => items,
        Some(Raw::One(item)) => vec![item],
        None => Vec::new(),
    })
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct ReplayGain {
    pub track_gain: Option<f64>,
    pub album_gain: Option<f64>,
    pub fallback_gain: Option<f64>,
    pub track_peak: Option<f64>,
    pub album_peak: Option<f64>,
}

/// A song (`Child` in the API).
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct Song {
    #[serde(deserialize_with = "id_string")]
    pub id: String,
    pub title: String,
    pub album: Option<String>,
    pub artist: Option<String>,
    pub display_artist: Option<String>,
    #[serde(deserialize_with = "optional_id")]
    pub album_id: Option<String>,
    #[serde(deserialize_with = "optional_id")]
    pub cover_art: Option<String>,
    pub size: Option<u64>,
    pub content_type: Option<String>,
    pub suffix: Option<String>,
    pub duration: Option<f64>,
    pub bit_rate: Option<u32>,
    pub sampling_rate: Option<u32>,
    pub bit_depth: Option<u32>,
    #[serde(deserialize_with = "many")]
    pub isrc: Vec<String>,
    pub replay_gain: Option<ReplayGain>,
}

/// An album as listed (`AlbumID3`), with its songs when the call returns them.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct Album {
    #[serde(deserialize_with = "id_string")]
    pub id: String,
    pub name: String,
    pub artist: Option<String>,
    pub display_artist: Option<String>,
    #[serde(deserialize_with = "optional_id")]
    pub cover_art: Option<String>,
    pub year: Option<u32>,
    #[serde(deserialize_with = "many")]
    pub song: Vec<Song>,
}

/// An artist (`ArtistID3`), with its albums when the call returns them.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct Artist {
    #[serde(deserialize_with = "id_string")]
    pub id: String,
    pub name: String,
    #[serde(deserialize_with = "optional_id")]
    pub cover_art: Option<String>,
    #[serde(deserialize_with = "many")]
    pub album: Vec<Album>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct Playlist {
    #[serde(deserialize_with = "id_string")]
    pub id: String,
    pub name: String,
    pub owner: Option<String>,
    #[serde(deserialize_with = "optional_id")]
    pub cover_art: Option<String>,
    #[serde(deserialize_with = "many")]
    pub entry: Vec<Song>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct Playlists {
    #[serde(deserialize_with = "many")]
    pub playlist: Vec<Playlist>,
}

/// `searchResult3`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct SearchResult {
    #[serde(deserialize_with = "many")]
    pub artist: Vec<Artist>,
    #[serde(deserialize_with = "many")]
    pub album: Vec<Album>,
    #[serde(deserialize_with = "many")]
    pub song: Vec<Song>,
}

/// `starred2` has the same three lists as a search.
pub(crate) type Starred = SearchResult;

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct AlbumList {
    #[serde(deserialize_with = "many")]
    pub album: Vec<Album>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct TopSongs {
    #[serde(deserialize_with = "many")]
    pub song: Vec<Song>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct ArtistIndex {
    #[serde(deserialize_with = "many")]
    pub artist: Vec<Artist>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct Artists {
    #[serde(deserialize_with = "many")]
    pub index: Vec<ArtistIndex>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct LyricLine {
    /// Milliseconds from the start of the song; absent in unsynced lyrics.
    pub start: Option<i64>,
    pub value: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct StructuredLyrics {
    pub synced: bool,
    /// Milliseconds; positive means the lyrics appear sooner.
    pub offset: Option<i64>,
    /// `main` when absent.
    pub kind: Option<String>,
    #[serde(deserialize_with = "many")]
    pub line: Vec<LyricLine>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct LyricsList {
    #[serde(deserialize_with = "many")]
    pub structured_lyrics: Vec<StructuredLyrics>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct Extension {
    pub name: String,
}
