//! The imported library as a read-only [`Provider`](play_provider::Provider).
//!
//! `ImportedProvider` serves what an import produced (playlists, liked songs, saved albums
//! and artists) so the UI can show it like any other source. It never plays: [`Provider::stream`]
//! answers `Unsupported` and the resolver of `play-provider` matches each song by ISRC or
//! metadata with the providers that do play. Capabilities are honest: library only.
//!
//! Native ids are stable for a given library order: playlists are `pl-{spotify id}` (or
//! `pl-{position}` when the id is not a Spotify one), their songs `{playlist}/t{n}` and the
//! liked songs `liked/t{n}`.

use std::fmt;
use std::sync::RwLock;

use play_provider::{
    AlbumCard, ArtistCard, Capabilities, PlaylistCard, Provider, ProviderError, ProviderInfo, Track, ids,
};

use crate::error::ImportError;
use crate::model::{self, ImportSource, ImportedLibrary};

/// The default instance id (`imported`), used when the app holds a single import.
pub const DEFAULT_ID: &str = "imported";
/// The kind reported in [`ProviderInfo`].
pub const KIND: &str = "imported";

pub struct ImportedProvider {
    id: String,
    name: String,
    inner: RwLock<ImportedLibrary>,
}

impl ImportedProvider {
    /// `id` must satisfy [`ids::is_valid_provider_id`]; `name` is what the UI shows.
    pub fn new(id: impl Into<String>, name: impl Into<String>, library: ImportedLibrary) -> Result<Self, ImportError> {
        let id = id.into();
        if !ids::is_valid_provider_id(&id) {
            return Err(ImportError::Config("el identificador de la fuente no es válido".into()));
        }
        Ok(Self { id, name: name.into(), inner: RwLock::new(library) })
    }

    pub fn empty(id: impl Into<String>, name: impl Into<String>) -> Result<Self, ImportError> {
        Self::new(id, name, ImportedLibrary::empty(ImportSource::Unknown))
    }

    /// Replaces the whole library (a fresh import). Cheap: one lock.
    pub fn replace(&self, library: ImportedLibrary) {
        *self.inner.write().unwrap_or_else(|poisoned| poisoned.into_inner()) = library;
    }

    /// Forgets everything in memory. The saved file is removed with
    /// [`crate::model::forget_all`], which the app calls with its own directory.
    pub fn forget(&self) {
        self.replace(ImportedLibrary::empty(ImportSource::Unknown));
    }

    /// Songs everywhere (playlists plus liked), for badges and counts.
    pub fn track_count(&self) -> usize {
        self.snapshot().track_count()
    }

    /// A copy of the whole library, for summaries and saving.
    pub fn snapshot(&self) -> ImportedLibrary {
        self.snapshot_inner()
    }

    fn snapshot_inner(&self) -> ImportedLibrary {
        self.inner.read().unwrap_or_else(|poisoned| poisoned.into_inner()).clone()
    }
}

impl fmt::Debug for ImportedProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ImportedProvider")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("tracks", &self.track_count())
            .finish()
    }
}

/// `pl-{spotify id}` when the id looks like one, else `pl-{position}`.
fn playlist_native(index: usize, id: &str) -> String {
    if is_spotify_id(id) { format!("pl-{id}") } else { format!("pl-{index}") }
}

fn is_spotify_id(id: &str) -> bool {
    id.len() >= 8 && id.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

fn find_playlist(library: &ImportedLibrary, native: &str) -> Option<usize> {
    let rest = native.strip_prefix("pl-")?;
    if let Some(index) = library.playlists.iter().position(|playlist| playlist.id == rest) {
        return Some(index);
    }
    rest.parse::<usize>().ok().filter(|index| *index < library.playlists.len())
}

fn playlist_card(index: usize, playlist: &crate::model::ImportedPlaylist) -> PlaylistCard {
    PlaylistCard {
        id: playlist_native(index, &playlist.id),
        title: playlist.name.clone(),
        author: None,
        thumbnail: None,
    }
}

impl Provider for ImportedProvider {
    fn info(&self) -> ProviderInfo {
        ProviderInfo {
            id: self.id.clone(),
            kind: KIND.into(),
            name: self.name.clone(),
            capabilities: Capabilities { library: true, ..Capabilities::default() },
        }
    }

    fn library_playlists(&self) -> Result<Vec<PlaylistCard>, ProviderError> {
        let library = self.snapshot();
        Ok(library.playlists.iter().enumerate().map(|(index, playlist)| playlist_card(index, playlist)).collect())
    }

    fn playlist(&self, playlist_id: &str) -> Result<Vec<Track>, ProviderError> {
        let library = self.snapshot();
        let index = find_playlist(&library, playlist_id).ok_or(ProviderError::NotFound)?;
        let native = playlist_native(index, &library.playlists[index].id);
        Ok(library.playlists[index]
            .tracks
            .iter()
            .enumerate()
            .map(|(position, track)| model::to_provider_track(&format!("{native}/t{position}"), track))
            .collect())
    }

    fn liked_songs(&self) -> Result<Vec<Track>, ProviderError> {
        let library = self.snapshot();
        Ok(library
            .liked
            .iter()
            .enumerate()
            .map(|(position, track)| model::to_provider_track(&format!("liked/t{position}"), track))
            .collect())
    }

    fn library_albums(&self) -> Result<Vec<AlbumCard>, ProviderError> {
        let library = self.snapshot();
        Ok(library
            .albums
            .iter()
            .enumerate()
            .map(|(index, album)| AlbumCard {
                id: if is_spotify_id(&album.id) { format!("al-{}", album.id) } else { format!("al-{index}") },
                title: album.title.clone(),
                artist: album.artist.clone(),
                year: None,
                thumbnail: None,
            })
            .collect())
    }

    fn library_artists(&self) -> Result<Vec<ArtistCard>, ProviderError> {
        let library = self.snapshot();
        Ok(library
            .artists
            .iter()
            .enumerate()
            .map(|(index, artist)| ArtistCard {
                id: if is_spotify_id(&artist.id) { format!("ar-{}", artist.id) } else { format!("ar-{index}") },
                name: artist.name.clone(),
                thumbnail: None,
            })
            .collect())
    }

    /// Never: imports do not play. `play-provider::resolve` matches these songs with the
    /// providers that do.
    fn stream(
        &self,
        _native_id: &str,
        _request: &play_provider::StreamRequest,
    ) -> Result<play_provider::StreamInfo, ProviderError> {
        Err(ProviderError::Unsupported)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ImportedAlbum, ImportedArtist, ImportedPlaylist, ImportedTrack};

    fn track(title: &str, isrc: Option<&str>) -> ImportedTrack {
        ImportedTrack {
            title: title.into(),
            artists: vec!["Coldplay".into()],
            album: Some("Parachutes".into()),
            duration_ms: Some(266_000),
            isrc: isrc.map(str::to_string),
            mbid: None,
            source_uri: Some("spotify:track:abc".into()),
        }
    }

    pub(crate) fn sample_library() -> ImportedLibrary {
        ImportedLibrary {
            version: crate::model::FORMAT_VERSION,
            source: ImportSource::SpotifyApi,
            imported_at: 1_700_000_000,
            playlists: vec![ImportedPlaylist {
                id: "spotifyplaylistid000001".into(),
                name: "Mix".into(),
                snapshot_id: Some("snap".into()),
                metadata_only: false,
                tracks: vec![track("Yellow", Some("GBAYE0000001"))],
            }],
            liked: vec![track("Clocks", None)],
            albums: vec![ImportedAlbum { id: "al1".into(), title: "Parachutes".into(), artist: "Coldplay".into() }],
            artists: vec![ImportedArtist { id: "ar1".into(), name: "Coldplay".into() }],
        }
    }

    fn provider() -> ImportedProvider {
        ImportedProvider::new("imported", "Importadas", sample_library()).unwrap()
    }

    #[test]
    fn serves_the_library_read_only() {
        let provider = provider();
        let info = provider.info();
        assert_eq!(info.id, "imported");
        assert_eq!(info.kind, "imported");
        assert!(info.capabilities.library);
        assert!(!info.capabilities.catalog);
        assert!(!info.capabilities.stream);
        assert!(!info.capabilities.write);

        let playlists = provider.library_playlists().unwrap();
        assert_eq!(playlists.len(), 1);
        assert_eq!(playlists[0].title, "Mix");

        let songs = provider.playlist(&playlists[0].id).unwrap();
        assert_eq!(songs.len(), 1);
        assert_eq!(songs[0].title, "Yellow");
        assert_eq!(songs[0].isrc.as_deref(), Some("GBAYE0000001"));

        // The card id opens the same songs the card promised.
        assert_eq!(provider.playlist("pl-spotifyplaylistid000001").unwrap().len(), 1);
        assert_eq!(provider.playlist("pl-99").unwrap_err(), ProviderError::NotFound);

        assert_eq!(provider.liked_songs().unwrap().len(), 1);
        assert_eq!(provider.library_albums().unwrap().len(), 1);
        assert_eq!(provider.library_artists().unwrap().len(), 1);
        assert_eq!(provider.stream("x", &play_provider::StreamRequest::default()), Err(ProviderError::Unsupported));
    }

    #[test]
    fn native_ids_are_stable_and_parseable() {
        let provider = provider();
        let playlists = provider.library_playlists().unwrap();
        assert_eq!(playlists[0].id, "pl-spotifyplaylistid000001");
        let songs = provider.playlist(&playlists[0].id).unwrap();
        assert_eq!(songs[0].id, "pl-spotifyplaylistid000001/t0");
        let liked = provider.liked_songs().unwrap();
        assert_eq!(liked[0].id, "liked/t0");
        assert_eq!(provider.track_count(), 2);
    }

    #[test]
    fn replace_and_forget_swap_the_whole_library() {
        let provider = provider();
        provider.forget();
        assert!(provider.library_playlists().unwrap().is_empty());
        assert!(provider.liked_songs().unwrap().is_empty());
        assert_eq!(provider.track_count(), 0);
        provider.replace(sample_library());
        assert_eq!(provider.track_count(), 2);
    }

    #[test]
    fn rejects_a_bad_instance_id() {
        assert!(matches!(ImportedProvider::new("Mal Id", "x", sample_library()), Err(ImportError::Config(_))));
    }

    #[test]
    fn the_snapshot_copies_the_library_for_summaries() {
        let library = provider().snapshot();
        assert_eq!(library.track_count(), 2);
        assert_eq!(library.playlists.len(), 1);
        assert_eq!(library.playlists[0].tracks.len(), 1);
    }

    #[test]
    fn an_imported_song_resolves_by_isrc_in_another_source() {
        use play_provider::testing::{FakeProvider, full_caps, track as fake_track, with_isrc};
        use play_provider::{Hub, Prefs, resolve};
        use std::sync::Arc;

        let imported: Arc<dyn Provider> = Arc::new(provider());
        let casa = Arc::new(
            FakeProvider::new("casa", full_caps())
                .with_tracks(vec![with_isrc(fake_track("s1", "Yellow", "Coldplay", 266), "GBAYE0000001")]),
        );
        let hub = Hub::new(vec![imported, casa]);
        let songs = hub.liked_songs("imported").unwrap();
        assert_eq!(songs.len(), 1);

        // The liked song has no ISRC; use the playlist one, which does.
        let playlists = hub.library_playlists("imported").unwrap();
        let songs = hub.playlist(&playlists[0].id).unwrap();
        assert_eq!(songs[0].id, "imported:pl-spotifyplaylistid000001/t0");
        let resolved = resolve(&hub, &songs[0], &Prefs::default(), &play_provider::ResolveCache::new()).unwrap();
        assert_eq!(resolved.provider, "casa");
        assert_eq!(resolved.native_id, "s1");
        assert_eq!(resolved.matched, play_provider::MatchKind::Isrc);
    }
}
