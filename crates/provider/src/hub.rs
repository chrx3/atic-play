//! All the providers the user has, in order of preference.
//!
//! The hub is the only thing that knows about composite ids. Calls that start from an item
//! (`album`, `stream`, `set_liked`…) take a composite id, cut it and call the owner with the
//! native id. Calls that start from nothing (`home`, `search`, `liked_songs`…) say which
//! provider they mean. Whatever comes back has its ids turned composite.
//!
//! There is deliberately no merged view across providers: the UI picks one.

use std::sync::Arc;

use crate::error::ProviderError;
use crate::ids;
use crate::provider::{Provider, ProviderInfo, ProviderStatus};
use crate::quality::StreamRequest;
use crate::stream::StreamInfo;
use crate::types::{
    AlbumCard, AlbumDetail, ArtistCard, ArtistDetail, Card, PlaylistCard, SearchResults, Shelf,
    Track,
};

/// A provider's description together with how it is doing right now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderEntry {
    pub info: ProviderInfo,
    pub status: ProviderStatus,
}

pub struct Hub {
    providers: Vec<Arc<dyn Provider>>,
}

impl Hub {
    /// `providers` in order of preference. A provider whose id is not valid
    /// ([`ids::is_valid_provider_id`]) or repeats an earlier one is left out and logged, since
    /// its ids could not be routed.
    pub fn new(providers: Vec<Arc<dyn Provider>>) -> Self {
        let mut kept: Vec<Arc<dyn Provider>> = Vec::with_capacity(providers.len());
        for provider in providers {
            let id = provider.info().id;
            if !ids::is_valid_provider_id(&id) {
                log::warn!("provider {id:?} left out: its id is not valid");
            } else if kept.iter().any(|other| other.info().id == id) {
                log::warn!("provider {id:?} left out: the id is repeated");
            } else {
                kept.push(provider);
            }
        }
        Self { providers: kept }
    }

    /// A new hub where `provider` takes the place of the one with the same id (same position in
    /// the order of preference), or goes last when there is none. The hub itself never changes,
    /// so calls already running keep the provider they started with: swap the `Arc<Hub>` you
    /// hold, for example after a login or a changed server address.
    pub fn replacing(&self, provider: Arc<dyn Provider>) -> Hub {
        let id = provider.info().id;
        let mut providers = self.providers.clone();
        match providers.iter().position(|other| other.info().id == id) {
            Some(index) => providers[index] = provider,
            None => providers.push(provider),
        }
        Hub::new(providers)
    }

    pub fn providers(&self) -> &[Arc<dyn Provider>] {
        &self.providers
    }

    pub fn by_id(&self, id: &str) -> Option<&Arc<dyn Provider>> {
        self.providers.iter().find(|provider| provider.info().id == id)
    }

    pub fn infos(&self) -> Vec<ProviderInfo> {
        self.providers.iter().map(|provider| provider.info()).collect()
    }

    /// Infos with the current status of each provider.
    pub fn entries(&self) -> Vec<ProviderEntry> {
        self.providers
            .iter()
            .map(|provider| ProviderEntry { info: provider.info(), status: provider.status() })
            .collect()
    }

    /// Whether some connected provider has a library, to decide if the Library page exists.
    pub fn any_library(&self) -> bool {
        self.providers
            .iter()
            .any(|provider| provider.info().capabilities.library && provider.status().is_connected())
    }

    // ------------------------------------------------------------ by provider

    pub fn home(&self, provider: &str) -> Result<Vec<Shelf>, ProviderError> {
        let shelves = self.named(provider)?.home()?;
        Ok(shelves
            .into_iter()
            .map(|shelf| Shelf {
                title: shelf.title,
                cards: shelf.cards.into_iter().map(|card| qualify_card(card, provider)).collect(),
            })
            .collect())
    }

    pub fn search(&self, provider: &str, query: &str) -> Result<SearchResults, ProviderError> {
        let results = self.named(provider)?.search(query)?;
        Ok(SearchResults {
            songs: qualify_tracks(results.songs, provider),
            albums: results.albums.into_iter().map(|a| qualify_album(a, provider)).collect(),
            artists: results.artists.into_iter().map(|a| qualify_artist(a, provider)).collect(),
            playlists: results.playlists.into_iter().map(|p| qualify_playlist(p, provider)).collect(),
        })
    }

    pub fn search_suggestions(&self, provider: &str, query: &str) -> Result<Vec<String>, ProviderError> {
        self.named(provider)?.search_suggestions(query)
    }

    pub fn find_by_isrc(&self, provider: &str, isrc: &str) -> Result<Option<Track>, ProviderError> {
        let found = self.named(provider)?.find_by_isrc(isrc)?;
        Ok(found.map(|track| qualify_track(track, provider)))
    }

    pub fn liked_songs(&self, provider: &str) -> Result<Vec<Track>, ProviderError> {
        Ok(qualify_tracks(self.named(provider)?.liked_songs()?, provider))
    }

    pub fn library_playlists(&self, provider: &str) -> Result<Vec<PlaylistCard>, ProviderError> {
        let lists = self.named(provider)?.library_playlists()?;
        Ok(lists.into_iter().map(|p| qualify_playlist(p, provider)).collect())
    }

    pub fn library_albums(&self, provider: &str) -> Result<Vec<AlbumCard>, ProviderError> {
        let albums = self.named(provider)?.library_albums()?;
        Ok(albums.into_iter().map(|a| qualify_album(a, provider)).collect())
    }

    pub fn library_artists(&self, provider: &str) -> Result<Vec<ArtistCard>, ProviderError> {
        let artists = self.named(provider)?.library_artists()?;
        Ok(artists.into_iter().map(|a| qualify_artist(a, provider)).collect())
    }

    pub fn history(&self, provider: &str) -> Result<Vec<Track>, ProviderError> {
        Ok(qualify_tracks(self.named(provider)?.history()?, provider))
    }

    // ------------------------------------------------------------ by composite id

    pub fn album(&self, album_id: &str) -> Result<AlbumDetail, ProviderError> {
        let (provider, native) = self.route(album_id)?;
        let detail = provider.album(native)?;
        let owner = owner_of(album_id);
        Ok(AlbumDetail {
            album: qualify_album(detail.album, owner),
            tracks: qualify_tracks(detail.tracks, owner),
        })
    }

    pub fn artist(&self, artist_id: &str) -> Result<ArtistDetail, ProviderError> {
        let (provider, native) = self.route(artist_id)?;
        let detail = provider.artist(native)?;
        let owner = owner_of(artist_id);
        Ok(ArtistDetail {
            artist: qualify_artist(detail.artist, owner),
            top_songs: qualify_tracks(detail.top_songs, owner),
            albums: detail.albums.into_iter().map(|a| qualify_album(a, owner)).collect(),
        })
    }

    pub fn playlist(&self, playlist_id: &str) -> Result<Vec<Track>, ProviderError> {
        let (provider, native) = self.route(playlist_id)?;
        Ok(qualify_tracks(provider.playlist(native)?, owner_of(playlist_id)))
    }

    pub fn up_next(&self, track_id: &str) -> Result<Vec<Track>, ProviderError> {
        let (provider, native) = self.route(track_id)?;
        Ok(qualify_tracks(provider.up_next(native)?, owner_of(track_id)))
    }

    /// Tells the owner of `track_id` that the user is listening to it (see
    /// [`Provider::report_listen`]).
    pub fn report_listen(&self, track_id: &str) -> Result<(), ProviderError> {
        let (provider, native) = self.route(track_id)?;
        provider.report_listen(native)
    }

    /// A stream straight from the owner of `track_id`, with no matching or fallback. Playback
    /// goes through [`resolve`](crate::resolve) instead.
    pub fn stream(&self, track_id: &str, request: &StreamRequest) -> Result<StreamInfo, ProviderError> {
        let (provider, native) = self.route(track_id)?;
        provider.stream(native, request)
    }

    pub fn lyrics_lrc(&self, track_id: &str) -> Result<String, ProviderError> {
        let (provider, native) = self.route(track_id)?;
        provider.lyrics_lrc(native)
    }

    pub fn set_liked(&self, track_id: &str, liked: bool) -> Result<(), ProviderError> {
        let (provider, native) = self.route(track_id)?;
        provider.set_liked(native, liked)
    }

    /// The playlist and the song must belong to the same provider; otherwise it is
    /// [`ProviderError::Unsupported`].
    pub fn add_to_playlist(&self, playlist_id: &str, track_id: &str) -> Result<(), ProviderError> {
        let (provider, playlist_native) = self.route(playlist_id)?;
        let (track_owner, track_native) = ids::split(track_id).ok_or(ProviderError::NotFound)?;
        if track_owner != owner_of(playlist_id) {
            return Err(ProviderError::Unsupported);
        }
        provider.add_to_playlist(playlist_native, track_native)
    }

    /// Creates the playlist in the provider that owns `track_id` and answers its composite id.
    pub fn create_playlist(&self, title: &str, track_id: &str) -> Result<String, ProviderError> {
        let (provider, native) = self.route(track_id)?;
        let created = provider.create_playlist(title, native)?;
        Ok(ids::compose(owner_of(track_id), &created))
    }

    // ------------------------------------------------------------ routing

    fn named(&self, provider: &str) -> Result<&dyn Provider, ProviderError> {
        self.by_id(provider).map(|p| p.as_ref()).ok_or(ProviderError::NotFound)
    }

    /// The provider that owns `composite` and the native id inside it.
    fn route<'a>(&self, composite: &'a str) -> Result<(&dyn Provider, &'a str), ProviderError> {
        let (owner, native) = ids::split(composite).ok_or(ProviderError::NotFound)?;
        Ok((self.named(owner)?, native))
    }
}

/// The prefix of an id that [`Hub::route`] already accepted.
fn owner_of(composite: &str) -> &str {
    ids::provider_of(composite).unwrap_or_default()
}

fn qualify_track(mut track: Track, provider: &str) -> Track {
    track.id = ids::compose(provider, &track.id);
    track.album_id = track.album_id.map(|id| ids::compose(provider, &id));
    track
}

fn qualify_tracks(tracks: Vec<Track>, provider: &str) -> Vec<Track> {
    tracks.into_iter().map(|track| qualify_track(track, provider)).collect()
}

fn qualify_album(mut album: AlbumCard, provider: &str) -> AlbumCard {
    album.id = ids::compose(provider, &album.id);
    album
}

fn qualify_artist(mut artist: ArtistCard, provider: &str) -> ArtistCard {
    artist.id = ids::compose(provider, &artist.id);
    artist
}

fn qualify_playlist(mut playlist: PlaylistCard, provider: &str) -> PlaylistCard {
    playlist.id = ids::compose(provider, &playlist.id);
    playlist
}

fn qualify_card(card: Card, provider: &str) -> Card {
    match card {
        Card::Song(track) => Card::Song(qualify_track(track, provider)),
        Card::Album(album) => Card::Album(qualify_album(album, provider)),
        Card::Artist(artist) => Card::Artist(qualify_artist(artist, provider)),
        Card::Playlist(playlist) => Card::Playlist(qualify_playlist(playlist, provider)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::Capabilities;
    use crate::testing::{FakeProvider, full_caps, track, with_isrc};

    fn hub() -> Hub {
        let ytm = FakeProvider::new("ytm", full_caps())
            .with_tracks(vec![with_isrc(track("v1", "Yellow", "Coldplay", 266), "ISRC-v1")]);
        let home = FakeProvider::new("casa", Capabilities { catalog: true, stream: true, ..Default::default() })
            .with_tracks(vec![track("s9", "Clocks", "Coldplay", 307)]);
        Hub::new(vec![Arc::new(ytm), Arc::new(home)])
    }

    #[test]
    fn keeps_the_order_and_finds_by_id() {
        let hub = hub();
        let ids: Vec<String> = hub.infos().into_iter().map(|i| i.id).collect();
        assert_eq!(ids, ["ytm", "casa"]);
        assert!(hub.by_id("casa").is_some());
        assert!(hub.by_id("otro").is_none());
    }

    #[test]
    fn invalid_and_repeated_ids_are_left_out() {
        let hub = Hub::new(vec![
            Arc::new(FakeProvider::new("ytm", full_caps())),
            Arc::new(FakeProvider::new("Mi Servidor", full_caps())),
            Arc::new(FakeProvider::new("ytm", Capabilities::default())),
        ]);
        assert_eq!(hub.providers().len(), 1);
        assert!(hub.by_id("ytm").unwrap().info().capabilities.stream);
    }

    #[test]
    fn replacing_swaps_in_place_and_leaves_the_old_hub_alone() {
        let hub = hub();
        let before = hub.by_id("ytm").unwrap().clone();
        let newer: Arc<dyn Provider> = Arc::new(FakeProvider::new("ytm", Capabilities::default()));
        let swapped = hub.replacing(newer.clone());
        let ids: Vec<String> = swapped.infos().into_iter().map(|i| i.id).collect();
        assert_eq!(ids, ["ytm", "casa"]);
        assert!(Arc::ptr_eq(swapped.by_id("ytm").unwrap(), &newer));
        assert!(!swapped.by_id("ytm").unwrap().info().capabilities.stream);
        assert!(swapped.by_id("casa").is_some());
        // The hub that was already in use still has the provider it had.
        assert!(Arc::ptr_eq(hub.by_id("ytm").unwrap(), &before));
        // An id the hub did not have goes last; an invalid one is left out as in `new`.
        let added = hub.replacing(Arc::new(FakeProvider::new("nuevo", full_caps())));
        assert_eq!(added.providers().len(), 3);
        assert_eq!(added.infos()[2].id, "nuevo");
        let invalid = hub.replacing(Arc::new(FakeProvider::new("Mal Id", full_caps())));
        assert_eq!(invalid.providers().len(), 2);
    }

    #[test]
    fn any_library_needs_a_connected_provider_with_one() {
        let hub = hub();
        assert!(hub.any_library());
        let ytm = FakeProvider::new("ytm", full_caps());
        ytm.set_status(ProviderStatus::SignedOut);
        let signed_out = Hub::new(vec![Arc::new(ytm)]);
        assert!(!signed_out.any_library());
        let no_library = Hub::new(vec![Arc::new(FakeProvider::new(
            "casa",
            Capabilities { catalog: true, ..Default::default() },
        ))]);
        assert!(!no_library.any_library());
    }

    #[test]
    fn calls_by_composite_id_reach_the_owner_with_the_native_id() {
        let hub = hub();
        let stream = hub.stream("casa:s9", &StreamRequest::default()).unwrap();
        assert_eq!(stream.url(), Some("https://fake/casa/s9"));
        let casa = hub.by_id("casa").unwrap();
        assert_eq!(casa.info().id, "casa");
        assert_eq!(hub.stream("ytm:nada", &StreamRequest::default()), Err(ProviderError::NotFound));
    }

    #[test]
    fn unroutable_ids_are_not_found() {
        let hub = hub();
        assert_eq!(hub.up_next("sin-prefijo"), Err(ProviderError::NotFound));
        assert_eq!(hub.up_next("nube:abc"), Err(ProviderError::NotFound));
        assert_eq!(hub.search("nube", "x"), Err(ProviderError::NotFound));
    }

    #[test]
    fn results_come_back_with_composite_ids() {
        let hub = hub();
        let results = hub.search("ytm", "yellow").unwrap();
        assert_eq!(results.songs[0].id, "ytm:v1");
        let liked = hub.liked_songs("ytm").unwrap();
        assert_eq!(liked[0].id, "ytm:v1");
        let found = hub.find_by_isrc("ytm", "ISRC-v1").unwrap().unwrap();
        assert_eq!(found.id, "ytm:v1");
        // What comes back can be fed to the by-id calls.
        assert!(hub.stream(&found.id, &StreamRequest::default()).is_ok());
    }

    #[test]
    fn a_provider_without_a_capability_answers_unsupported() {
        let hub = hub();
        assert_eq!(hub.liked_songs("casa"), Err(ProviderError::Unsupported));
        assert_eq!(hub.set_liked("casa:s9", true), Err(ProviderError::Unsupported));
    }

    #[test]
    fn playlists_cannot_mix_providers() {
        let hub = hub();
        assert_eq!(hub.add_to_playlist("ytm:pl", "casa:s9"), Err(ProviderError::Unsupported));
        assert_eq!(hub.add_to_playlist("ytm:pl", "ytm:v1"), Ok(()));
        assert_eq!(hub.create_playlist("Nueva", "ytm:v1").unwrap(), "ytm:new-playlist");
    }
}
