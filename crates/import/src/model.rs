//! The neutral model of an import: playlists, liked songs, albums and artists.
//!
//! It only keeps what matching needs (titles, artists, album, length, ISRC, origin uri):
//! no play counts, no analytics, no audio. Saved as one versioned JSON file with an atomic
//! write; a damaged file is reported, never loaded half-way.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use play_provider::Track;
use serde::{Deserialize, Serialize};

use crate::error::ImportError;

/// The file inside the caller-owned directory that holds the library.
pub const FILE_NAME: &str = "imported.json";
/// Bumped whenever the shape of [`ImportedLibrary`] changes.
pub const FORMAT_VERSION: u32 = 1;

/// Where the data came from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportSource {
    /// The Spotify Web API (with the user's own login).
    SpotifyApi,
    /// The Tidal API (with the user's own login, through `play-tidal`).
    TidalApi,
    /// The "Download your data" folder, already unzipped.
    Takeout,
    /// Nothing imported yet, or the source is unknown.
    #[default]
    Unknown,
}

/// One song to match elsewhere. No audio, no play counts: only what matching needs.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportedTrack {
    pub title: String,
    pub artists: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// International recording code, when the source knew it (the API knows, the ZIP does not).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isrc: Option<String>,
    /// MusicBrainz recording id, filled by [`crate::musicbrainz`] when missing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mbid: Option<String>,
    /// Where it came from (`spotify:track:…`, …) for stable ids and attribution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_uri: Option<String>,
}

impl ImportedTrack {
    /// "Ana, Beto" or "" when nobody is listed.
    pub fn artist_display(&self) -> String {
        self.artists.join(", ")
    }
}

/// One imported playlist. `metadata_only` means the service refused the items (a playlist
/// that is not ours answers 403): the name is kept, the songs are not, and the import
/// goes on instead of aborting.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportedPlaylist {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_id: Option<String>,
    #[serde(default)]
    pub metadata_only: bool,
    #[serde(default)]
    pub tracks: Vec<ImportedTrack>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportedAlbum {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub artist: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportedArtist {
    pub id: String,
    pub name: String,
}

/// Everything an import produced, ready to save and to serve through [`crate::ImportedProvider`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportedLibrary {
    pub version: u32,
    pub source: ImportSource,
    /// Unix seconds of when the import ran.
    pub imported_at: u64,
    #[serde(default)]
    pub playlists: Vec<ImportedPlaylist>,
    #[serde(default)]
    pub liked: Vec<ImportedTrack>,
    #[serde(default)]
    pub albums: Vec<ImportedAlbum>,
    #[serde(default)]
    pub artists: Vec<ImportedArtist>,
}

impl ImportedLibrary {
    pub fn empty(source: ImportSource) -> Self {
        Self {
            version: FORMAT_VERSION,
            source,
            imported_at: now_secs(),
            playlists: Vec::new(),
            liked: Vec::new(),
            albums: Vec::new(),
            artists: Vec::new(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.playlists.is_empty() && self.liked.is_empty() && self.albums.is_empty() && self.artists.is_empty()
    }

    /// Songs everywhere (playlists plus liked), for counting and matching.
    pub fn track_count(&self) -> usize {
        self.liked.len() + self.playlists.iter().map(|playlist| playlist.tracks.len()).sum::<usize>()
    }
}

/// Seconds since the Unix epoch, for [`ImportedLibrary::imported_at`].
pub fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|elapsed| elapsed.as_secs()).unwrap_or(0)
}

/// Saves the library as `dir/imported.json` with an atomic write (temp file plus rename),
/// so a crash never leaves half a file behind. The directory is created when missing.
pub fn save(dir: &Path, library: &ImportedLibrary) -> Result<(), ImportError> {
    std::fs::create_dir_all(dir).map_err(|error| ImportError::Io(describe_io(&error)))?;
    let mut library = library.clone();
    library.version = FORMAT_VERSION;
    let json = serde_json::to_string_pretty(&library)
        .map_err(|_| ImportError::Parse("la biblioteca no se pudo guardar".into()))?;
    let path = dir.join(FILE_NAME);
    let temp = dir.join(format!("{FILE_NAME}.tmp"));
    std::fs::write(&temp, json).map_err(|error| ImportError::Io(describe_io(&error)))?;
    std::fs::rename(&temp, &path).map_err(|error| ImportError::Io(describe_io(&error)))?;
    Ok(())
}

/// Reads `dir/imported.json`. A missing file is an empty library; a damaged one or a newer
/// version is an error, never a half-loaded library.
pub fn load(dir: &Path) -> Result<ImportedLibrary, ImportError> {
    let path = dir.join(FILE_NAME);
    let json = match std::fs::read_to_string(&path) {
        Ok(json) => json,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ImportedLibrary::empty(ImportSource::Unknown));
        }
        Err(error) => return Err(ImportError::Io(describe_io(&error))),
    };
    let library: ImportedLibrary =
        serde_json::from_str(&json).map_err(|_| ImportError::Corrupt("el archivo no es un JSON válido".into()))?;
    if library.version != FORMAT_VERSION {
        return Err(ImportError::Corrupt(format!("versión {} no compatible", library.version)));
    }
    Ok(library)
}

/// Deletes the saved file, if there is one. The in-memory provider is cleared separately
/// (see [`crate::ImportedProvider::forget`]).
pub fn forget_all(dir: &Path) -> Result<(), ImportError> {
    match std::fs::remove_file(dir.join(FILE_NAME)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(ImportError::Io(describe_io(&error))),
    }
}

fn describe_io(error: &std::io::Error) -> String {
    use std::io::ErrorKind;
    match error.kind() {
        ErrorKind::NotFound => "no se encontró".into(),
        ErrorKind::PermissionDenied => "sin permiso".into(),
        ErrorKind::AlreadyExists => "ya existe".into(),
        _ => "error de lectura o escritura".into(),
    }
}

/// A provider-neutral song for an imported track. `native_id` is stable (see
/// [`crate::ImportedProvider`]) and carries ISRC plus length so `resolve` can match it.
pub fn to_provider_track(native_id: &str, imported: &ImportedTrack) -> Track {
    Track {
        id: native_id.to_string(),
        title: imported.title.clone(),
        artist: imported.artist_display(),
        album: imported.album.clone(),
        duration: imported.duration_ms.map(std::time::Duration::from_millis),
        thumbnail: None,
        isrc: imported.isrc.clone(),
        album_id: None,
        format: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn sample_track() -> ImportedTrack {
        ImportedTrack {
            title: "Yellow".into(),
            artists: vec!["Coldplay".into()],
            album: Some("Parachutes".into()),
            duration_ms: Some(266_000),
            isrc: Some("GBAYE0000001".into()),
            mbid: None,
            source_uri: Some("spotify:track:abc".into()),
        }
    }

    pub(crate) fn sample_library() -> ImportedLibrary {
        ImportedLibrary {
            version: FORMAT_VERSION,
            source: ImportSource::SpotifyApi,
            imported_at: 1_700_000_000,
            playlists: vec![ImportedPlaylist {
                id: "pl-1".into(),
                name: "Mix".into(),
                snapshot_id: Some("snap-1".into()),
                metadata_only: false,
                tracks: vec![sample_track()],
            }],
            liked: vec![sample_track()],
            albums: vec![ImportedAlbum { id: "al-1".into(), title: "Parachutes".into(), artist: "Coldplay".into() }],
            artists: vec![ImportedArtist { id: "ar-1".into(), name: "Coldplay".into() }],
        }
    }

    fn temp_dir(name: &str) -> std::path::PathBuf {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        std::env::temp_dir().join(format!("play-import-{}-{}-{}", std::process::id(), id, name))
    }

    #[test]
    fn round_trip_through_json() {
        let library = sample_library();
        let json = serde_json::to_string(&library).unwrap();
        // Only matching data is stored: no popularity, no play counts.
        assert!(!json.contains("popularity"));
        let back: ImportedLibrary = serde_json::from_str(&json).unwrap();
        assert_eq!(back, library);
        assert_eq!(back.track_count(), 2);
        assert!(!back.is_empty());
    }

    #[test]
    fn save_and_load_are_atomic_and_versioned() {
        let dir = temp_dir("model");
        save(&dir, &sample_library()).unwrap();
        let loaded = load(&dir).unwrap();
        assert_eq!(loaded, {
            let mut expected = sample_library();
            expected.imported_at = sample_library().imported_at;
            expected
        });
        // No temp file is left behind.
        assert!(!dir.join(format!("{FILE_NAME}.tmp")).exists());
        forget_all(&dir).unwrap();
        assert!(load(&dir).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_file_is_an_empty_library() {
        let dir = temp_dir("missing");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(load(&dir).unwrap().is_empty());
    }

    #[test]
    fn corrupt_file_is_an_error_not_a_panic() {
        let dir = temp_dir("corrupt");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(FILE_NAME), "{ not json").unwrap();
        let error = load(&dir).unwrap_err();
        assert!(matches!(error, ImportError::Corrupt(_)));
        // A newer version is refused too.
        std::fs::write(dir.join(FILE_NAME), r#"{"version":99,"source":"unknown","imported_at":0}"#).unwrap();
        let error = load(&dir).unwrap_err();
        assert!(matches!(error, ImportError::Corrupt(_)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tidal_source_round_trips_through_json() {
        let mut library = sample_library();
        library.source = ImportSource::TidalApi;
        let json = serde_json::to_string(&library).unwrap();
        assert!(json.contains("tidal_api"));
        let back: ImportedLibrary = serde_json::from_str(&json).unwrap();
        assert_eq!(back.source, ImportSource::TidalApi);
    }

    #[test]
    fn provider_tracks_carry_isrc_and_length_for_matching() {
        let track = to_provider_track("imported:t1", &sample_track());
        assert_eq!(track.id, "imported:t1");
        assert_eq!(track.artist, "Coldplay");
        assert_eq!(track.isrc.as_deref(), Some("GBAYE0000001"));
        assert_eq!(track.duration, Some(std::time::Duration::from_millis(266_000)));
    }
}
