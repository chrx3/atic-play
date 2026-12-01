//! Import from Spotify's "Download your data" package, already unzipped.
//!
//! Spotify sends a ZIP whose file names and shapes are NOT documented, so this module finds
//! files by pattern and parses with tolerance: `Playlist*.json` files hold playlists and
//! `YourLibrary.json` holds the saved library. Anything else is ignored, and anything
//! half-known is kept with what it has instead of aborting the import.
//!
//! Why a folder and not the ZIP: the `zip` crate is not in the workspace `Cargo.lock` and
//! this crate adds no new third-party dependencies, so the caller unzips first (any tool)
//! and points here at the folder. The ZIP format carries no ISRCs, so every track here
//! waits for [`crate::musicbrainz`] or metadata matching.
//!
//! The JSON shapes below mirror Spotify's own description of the package ("playlists with
//! their tracks, your library"), but the exact field names drift: every reader below accepts
//! several spellings (`trackName`/`track_name`/`name`/`title`, …).

use std::path::{Path, PathBuf};

use crate::error::ImportError;
use crate::model::{ImportSource, ImportedAlbum, ImportedArtist, ImportedLibrary, ImportedPlaylist, ImportedTrack};

/// Reads an unzipped data package at `dir` (subfolders included, one level deep).
pub fn import_dir(dir: &Path) -> Result<ImportedLibrary, ImportError> {
    let files = collect_json(dir)?;
    let mut library = ImportedLibrary::empty(ImportSource::Takeout);
    for file in files {
        let name = file.file_name().and_then(|name| name.to_str()).unwrap_or_default().to_ascii_lowercase();
        if name == "yourlibrary.json" || name == "your_library.json" {
            read_library_file(&file, &mut library);
        } else if name.starts_with("playlist") {
            read_playlist_file(&file, &mut library);
        } else {
            log::debug!("takeout: ignoring {}", short_name(&file));
        }
    }
    Ok(library)
}

fn short_name(path: &Path) -> String {
    path.file_name().and_then(|name| name.to_str()).unwrap_or("?").to_string()
}

fn collect_json(dir: &Path, ) -> Result<Vec<PathBuf>, ImportError> {
    let entries = std::fs::read_dir(dir).map_err(|_| ImportError::Io("no se pudo abrir la carpeta".into()))?;
    let mut files = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            // The package sometimes unzips into one inner folder (`MyData/…`).
            if let Ok(inner) = std::fs::read_dir(&path) {
                files.extend(inner.flatten().map(|entry| entry.path()).filter(|path| {
                    path.extension().and_then(|ext| ext.to_str()).is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
                }));
            }
        } else if path.extension().and_then(|ext| ext.to_str()).is_some_and(|ext| ext.eq_ignore_ascii_case("json")) {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

fn read_file(path: &Path) -> Option<serde_json::Value> {
    match std::fs::read_to_string(path) {
        Ok(text) => match serde_json::from_str(&text) {
            Ok(value) => Some(value),
            Err(_) => {
                log::warn!("takeout: {} is not JSON; skipped", short_name(path));
                None
            }
        },
        Err(_) => {
            log::warn!("takeout: {} could not be read; skipped", short_name(path));
            None
        }
    }
}

fn read_playlist_file(path: &Path, library: &mut ImportedLibrary) {
    let Some(value) = read_file(path) else { return };
    let stem = path.file_stem().and_then(|stem| stem.to_str()).unwrap_or("Lista").to_string();
    if let Some(playlists) = value.get("playlists").and_then(|value| value.as_array()) {
        for playlist in playlists.iter().filter(|playlist| playlist.is_object()) {
            library.playlists.push(playlist_of(playlist, &stem));
        }
    } else if value.get("name").is_some() || value.get("items").is_some() || value.get("tracks").is_some() {
        library.playlists.push(playlist_of(&value, &stem));
    } else if let Some(songs) = value.as_array() {
        if songs.iter().any(|song| song.get("name").is_some() || track_of(song).is_some()) {
            let tracks = songs.iter().filter_map(track_of).collect();
            library.playlists.push(ImportedPlaylist {
                id: stem.clone(),
                name: stem.clone(),
                snapshot_id: None,
                metadata_only: false,
                tracks,
            });
        }
    } else {
        log::warn!("takeout: {} has no playlists; skipped", short_name(path));
    }
}

fn read_library_file(path: &Path, library: &mut ImportedLibrary) {
    let Some(value) = read_file(path) else { return };
    for key in ["tracks", "savedTracks", "saved_tracks", "liked", "songs"] {
        if let Some(songs) = value.get(key).and_then(|value| value.as_array()) {
            library.liked.extend(songs.iter().filter_map(track_of));
        }
    }
    if let Some(songs) = value.as_array() {
        library.liked.extend(songs.iter().filter_map(track_of));
    }
    for key in ["albums", "savedAlbums"] {
        if let Some(albums) = value.get(key).and_then(|value| value.as_array()) {
            library.albums.extend(albums.iter().filter_map(album_of));
        }
    }
    for key in ["artists", "followedArtists", "followed_artists"] {
        if let Some(artists) = value.get(key).and_then(|value| value.as_array()) {
            library.artists.extend(artists.iter().filter_map(artist_of));
        }
    }
    if library.liked.is_empty() && library.albums.is_empty() && library.artists.is_empty() {
        log::warn!("takeout: {} has no library entries; skipped", short_name(path));
    }
}

fn playlist_of(value: &serde_json::Value, fallback_name: &str) -> ImportedPlaylist {
    let name = string_of(value, &["name", "title"])
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| fallback_name.to_string());
    let id = string_of(value, &["id", "uri"]).unwrap_or_else(|| name.clone());
    let tracks = value
        .get("items")
        .or_else(|| value.get("tracks"))
        .or_else(|| value.get("songs"))
        .and_then(|value| value.as_array())
        .map(|songs| songs.iter().filter_map(track_of).collect())
        .unwrap_or_default();
    ImportedPlaylist { id, name, snapshot_id: None, metadata_only: false, tracks }
}

/// A track under any of the spellings the package has used. No ISRCs here, by format.
fn track_of(value: &serde_json::Value) -> Option<ImportedTrack> {
    // A wrapper like {"track": {...}} or {"trackName": …, "artistName": …} both work.
    let inner = value.get("track").unwrap_or(value);
    if inner.is_null() {
        return None;
    }
    let title = string_of(inner, &["trackName", "track_name", "track", "name", "title"]).unwrap_or_default();
    if title.trim().is_empty() {
        return None;
    }
    let artists = artists_of(inner);
    let album = string_of(inner, &["albumName", "album_name", "album"]);
    let duration_ms = ["durationMs", "duration_ms", "msPlayed", "ms_played", "duration"]
        .iter()
        .filter_map(|key| inner.get(*key).and_then(|value| value.as_u64()))
        .next();
    let source_uri = string_of(inner, &["spotifyTrackUri", "spotify_track_uri", "trackUri", "track_uri", "uri", "spotifyUri"]);
    Some(ImportedTrack {
        title: title.trim().to_string(),
        artists,
        album: album.map(|album| album.trim().to_string()).filter(|album| !album.is_empty()),
        duration_ms,
        isrc: None,
        mbid: None,
        source_uri,
    })
}

fn artists_of(value: &serde_json::Value) -> Vec<String> {
    if let Some(names) = value.get("artists").and_then(|value| value.as_array()) {
        return names
            .iter()
            .filter_map(|artist| {
                string_of(artist, &["name"]).or_else(|| artist.as_str().map(str::to_string))
            })
            .map(|name| name.trim().to_string())
            .filter(|name| !name.is_empty())
            .collect();
    }
    string_of(value, &["artistName", "artist_name", "artist"])
        .map(|name| vec![name.trim().to_string()])
        .unwrap_or_default()
        .into_iter()
        .filter(|name| !name.is_empty())
        .collect()
}

fn album_of(value: &serde_json::Value) -> Option<ImportedAlbum> {
    let title = string_of(value, &["albumName", "album_name", "name", "title"]).unwrap_or_default();
    if title.trim().is_empty() {
        return None;
    }
    Some(ImportedAlbum {
        id: string_of(value, &["id", "uri"]).unwrap_or_default(),
        title: title.trim().to_string(),
        artist: artists_of(value).join(", "),
    })
}

fn artist_of(value: &serde_json::Value) -> Option<ImportedArtist> {
    let name = string_of(value, &["name", "artistName", "artist"]).unwrap_or_default();
    if name.trim().is_empty() {
        return None;
    }
    Some(ImportedArtist {
        id: string_of(value, &["id", "uri"]).unwrap_or_default(),
        name: name.trim().to_string(),
    })
}

fn string_of(value: &serde_json::Value, keys: &[&str]) -> Option<String> {
    keys.iter().filter_map(|key| value.get(*key).and_then(|value| value.as_str())).map(str::to_string).next()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    fn temp_dir(name: &str) -> PathBuf {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        std::env::temp_dir().join(format!("play-import-takeout-{}-{}-{}", std::process::id(), id, name))
    }

    fn copy_fixtures_to(dir: &Path) {
        let source = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/takeout");
        std::fs::create_dir_all(dir).unwrap();
        for entry in std::fs::read_dir(source).unwrap().flatten() {
            let to = dir.join(entry.file_name());
            std::fs::copy(entry.path(), to).unwrap();
        }
    }

    #[test]
    fn reads_the_documented_file_patterns() {
        let dir = temp_dir("patterns");
        copy_fixtures_to(&dir);
        let library = import_dir(&dir).unwrap();
        assert_eq!(library.source, ImportSource::Takeout);
        assert_eq!(library.playlists.len(), 2);
        assert_eq!(library.playlists[0].name, "Para correr");
        assert_eq!(library.playlists[0].tracks.len(), 2);
        assert_eq!(library.playlists[0].tracks[0].title, "Yellow");
        assert!(library.playlists[0].tracks[0].isrc.is_none());
        assert_eq!(library.liked.len(), 1);
        assert_eq!(library.albums.len(), 1);
        assert_eq!(library.artists.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tolerates_other_spellings_and_skips_garbage() {
        let dir = temp_dir("spellings");
        std::fs::create_dir_all(&dir).unwrap();
        let mut file = std::fs::File::create(dir.join("PlaylistX.json")).unwrap();
        write!(
            file,
            "{}",
            serde_json::json!({
                "playlists": [
                    {"name": "Raras", "items": [
                        {"track_name": "Halo", "artist_name": "Beyoncé"},
                        {"name": 42},
                        {"track": None::<String>},
                    ]},
                    "not a playlist",
                ]
            })
        )
        .unwrap();
        std::fs::write(dir.join("notes.txt"), "hello").unwrap();
        std::fs::write(dir.join("PlaylistBroken.json"), "{oops").unwrap();
        let library = import_dir(&dir).unwrap();
        assert_eq!(library.playlists.len(), 1);
        assert_eq!(library.playlists[0].tracks.len(), 1);
        assert_eq!(library.playlists[0].tracks[0].title, "Halo");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_folder_is_an_error_not_a_panic() {
        let dir = temp_dir("nope");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(matches!(import_dir(&dir), Err(ImportError::Io(_))));
    }

    #[test]
    fn single_playlist_and_bare_arrays_work() {
        let dir = temp_dir("shapes");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("PlaylistSolo.json"),
            serde_json::json!({"name": "Una", "tracks": [{"name": "Song", "artist": "Ana", "duration_ms": 200_000}]}).to_string(),
        )
        .unwrap();
        let library = import_dir(&dir).unwrap();
        assert_eq!(library.playlists.len(), 1);
        assert_eq!(library.playlists[0].tracks[0].duration_ms, Some(200_000));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
