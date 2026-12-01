//! A made-up catalog so the app can be opened, clicked and themed while the client or the
//! network is not ready (`ATIC_PLAY_SOURCE=fake`): no files, no network, no audio.

use std::time::Duration;

use play_provider::{
    AccountInfo, AlbumCard, AlbumDetail, ArtistCard, ArtistDetail, Capabilities, Card, PlaylistCard,
    Provider, ProviderError, ProviderInfo, SearchResults, Shelf, StreamInfo, StreamRequest, Track,
};

use super::{FAKE_ID, FAKE_KIND};

/// A small, made-up catalog: no files, no network, no audio.
pub struct FakeSource {
    albums: Vec<AlbumCard>,
    artists: Vec<ArtistCard>,
    tracks: Vec<Track>,
    playlists: Vec<PlaylistCard>,
}

const FAKE_ALBUMS: [(&str, &str, u32); 8] = [
    ("Midnight Lagoon", "Nova Reyes", 228),
    ("Golden Hour", "The Amber Coast", 32),
    ("Velvet Static", "Lumen", 186),
    ("Moss & Moonlight", "Fern Hollow", 140),
    ("Paper Planes", "Kite Season", 356),
    ("Deep Blue Radio", "Marina Sol", 262),
    ("Neon Garden", "Orchid Club", 330),
    ("Slow Orbit", "Halden", 208),
];

const FAKE_TRACKS: [(&str, usize, u32); 18] = [
    ("Glass Tide", 0, 222),
    ("Night Swim", 0, 245),
    ("Amber Road", 1, 206),
    ("Sunbleached", 1, 178),
    ("Static Bloom", 2, 272),
    ("Moth to Signal", 2, 227),
    ("Fern Song", 3, 213),
    ("Under the Canopy", 3, 302),
    ("Paper Planes", 4, 171),
    ("Kitefall", 4, 200),
    ("Sonar", 5, 235),
    ("Harbor Lights", 5, 260),
    ("Petal Pulse", 6, 192),
    ("After Hours", 6, 224),
    ("Perihelion", 7, 288),
    ("Drift", 7, 216),
    ("Low Lanterns", 0, 198),
    ("Last Light", 1, 251),
];

impl FakeSource {
    pub fn new() -> Self {
        let albums: Vec<AlbumCard> = FAKE_ALBUMS
            .iter()
            .enumerate()
            .map(|(i, (title, artist, _))| AlbumCard {
                id: format!("fake-album-{i}"),
                title: (*title).to_string(),
                artist: (*artist).to_string(),
                year: Some(2024 - (i as u32 % 4)),
                thumbnail: None,
            })
            .collect();
        let tracks: Vec<Track> = FAKE_TRACKS
            .iter()
            .enumerate()
            .map(|(i, (title, album, secs))| Track {
                id: format!("fake-track-{i}"),
                title: (*title).to_string(),
                artist: albums[*album].artist.clone(),
                album: Some(albums[*album].title.clone()),
                album_id: Some(albums[*album].id.clone()),
                duration: Some(Duration::from_secs(*secs as u64)),
                ..Track::default()
            })
            .collect();
        let mut artists: Vec<ArtistCard> = Vec::new();
        for album in &albums {
            if artists.iter().any(|a| a.name == album.artist) {
                continue;
            }
            artists.push(ArtistCard {
                id: format!("fake-artist-{}", artists.len()),
                name: album.artist.clone(),
                thumbnail: None,
            });
        }
        let playlists = vec![
            PlaylistCard {
                id: "fake-playlist-late".into(),
                title: "Viaje de noche".into(),
                author: Some("Tú".into()),
                thumbnail: None,
            },
            PlaylistCard {
                id: "fake-playlist-sunday".into(),
                title: "Domingo tranquilo".into(),
                author: Some("Tú".into()),
                thumbnail: None,
            },
        ];
        Self {
            albums,
            artists,
            tracks,
            playlists,
        }
    }

    fn album_index(&self, id: &str) -> Option<usize> {
        self.albums.iter().position(|a| a.id == id)
    }
}

impl Provider for FakeSource {
    fn info(&self) -> ProviderInfo {
        ProviderInfo {
            id: FAKE_ID.into(),
            kind: FAKE_KIND.into(),
            name: "catálogo de prueba".into(),
            // It pretends to be signed in, so the library can be looked at with no network at
            // all. Nothing is ever written: the calls only answer yes.
            capabilities: Capabilities {
                catalog: true,
                library: true,
                stream: true,
                write: true,
                radio: true,
                history: true,
                ..Capabilities::default()
            },
        }
    }

    fn home(&self) -> Result<Vec<Shelf>, ProviderError> {
        let album_cards = |list: &[usize]| -> Vec<Card> {
            list.iter()
                .map(|&i| Card::Album(self.albums[i].clone()))
                .collect()
        };
        let all: Vec<usize> = (0..self.albums.len()).collect();
        let recent: Vec<usize> = all.iter().rev().copied().collect();
        let songs = |list: &[usize]| -> Vec<Card> {
            list.iter()
                .map(|&i| Card::Song(self.tracks[i].clone()))
                .collect()
        };
        Ok(vec![
            Shelf {
                title: "Hecho para ti".into(),
                cards: album_cards(&all),
            },
            Shelf {
                title: "Canciones que te pueden gustar".into(),
                cards: songs(&[0, 4, 7, 9, 12, 15, 2, 10, 17, 6]),
            },
            Shelf {
                title: "Lanzamientos".into(),
                cards: album_cards(&recent[..5]),
            },
            Shelf {
                title: "Artistas".into(),
                cards: self
                    .artists
                    .iter()
                    .map(|a| Card::Artist(a.clone()))
                    .collect(),
            },
            Shelf {
                title: "Tus listas".into(),
                cards: self
                    .playlists
                    .iter()
                    .map(|p| Card::Playlist(p.clone()))
                    .collect(),
            },
            Shelf {
                title: "Escuchado hace poco".into(),
                cards: songs(&[1, 3, 5, 8, 11, 13, 16]),
            },
        ])
    }

    fn search(&self, query: &str) -> Result<SearchResults, ProviderError> {
        let query = query.trim().to_lowercase();
        if query.is_empty() {
            return Ok(SearchResults::default());
        }
        let has = |text: &str| text.to_lowercase().contains(&query);
        let mut results = SearchResults::default();
        results.songs = self
            .tracks
            .iter()
            .filter(|t| has(&t.title) || has(&t.artist) || t.album.as_deref().is_some_and(has))
            .cloned()
            .collect();
        results.albums = self
            .albums
            .iter()
            .filter(|a| has(&a.title) || has(&a.artist))
            .cloned()
            .collect();
        results.artists = self
            .artists
            .iter()
            .filter(|a| has(&a.name))
            .cloned()
            .collect();
        results.playlists = self
            .playlists
            .iter()
            .filter(|p| has(&p.title))
            .cloned()
            .collect();
        Ok(results)
    }

    fn search_suggestions(&self, query: &str) -> Result<Vec<String>, ProviderError> {
        let query = query.trim().to_lowercase();
        if query.is_empty() {
            return Ok(Vec::new());
        }
        let mut out: Vec<String> = Vec::new();
        for track in &self.tracks {
            if out.len() >= 6 {
                break;
            }
            if track.title.to_lowercase().contains(&query) {
                out.push(track.title.clone());
            }
        }
        for album in &self.albums {
            if out.len() >= 6 {
                break;
            }
            if album.title.to_lowercase().contains(&query) {
                out.push(album.title.clone());
            }
        }
        Ok(out)
    }

    fn album(&self, album_id: &str) -> Result<AlbumDetail, ProviderError> {
        let index = self.album_index(album_id).ok_or(ProviderError::NotFound)?;
        Ok(AlbumDetail {
            album: self.albums[index].clone(),
            tracks: self
                .tracks
                .iter()
                .filter(|t| t.album_id.as_deref() == Some(album_id))
                .cloned()
                .collect(),
        })
    }

    fn artist(&self, artist_id: &str) -> Result<ArtistDetail, ProviderError> {
        let artist = self
            .artists
            .iter()
            .find(|a| a.id == artist_id)
            .cloned()
            .ok_or(ProviderError::NotFound)?;
        Ok(ArtistDetail {
            top_songs: self
                .tracks
                .iter()
                .filter(|t| t.artist == artist.name)
                .cloned()
                .collect(),
            albums: self
                .albums
                .iter()
                .filter(|a| a.artist == artist.name)
                .cloned()
                .collect(),
            artist,
        })
    }

    fn playlist(&self, playlist_id: &str) -> Result<Vec<Track>, ProviderError> {
        let list: &[usize] = match playlist_id {
            "fake-playlist-late" => &[0, 2, 5, 11, 14, 8],
            "fake-playlist-sunday" => &[6, 3, 16, 12, 1],
            _ => return Err(ProviderError::NotFound),
        };
        Ok(list.iter().map(|&i| self.tracks[i].clone()).collect())
    }

    fn up_next(&self, track_id: &str) -> Result<Vec<Track>, ProviderError> {
        let Some(index) = self.tracks.iter().position(|t| t.id == track_id) else {
            return Ok(Vec::new());
        };
        let current = &self.tracks[index];
        let mut list: Vec<Track> = vec![current.clone()];
        list.extend(
            self.tracks
                .iter()
                .enumerate()
                .filter(|(i, t)| *i != index && t.album_id == current.album_id)
                .map(|(_, t)| t.clone()),
        );
        list.extend(
            self.tracks
                .iter()
                .enumerate()
                .filter(|(i, t)| *i != index && t.album_id != current.album_id)
                .map(|(_, t)| t.clone()),
        );
        list.truncate(12);
        Ok(list)
    }

    fn stream(&self, _native_id: &str, _request: &StreamRequest) -> Result<StreamInfo, ProviderError> {
        Err(ProviderError::Unavailable(
            "el modo de prueba no tiene audio: usa ATIC_PLAY_SOURCE=yt".into(),
        ))
    }

    fn account(&self) -> Result<AccountInfo, ProviderError> {
        Ok(AccountInfo {
            name: "Cuenta de prueba".into(),
            handle: Some("@atic-play".into()),
            photo: None,
        })
    }

    fn liked_songs(&self) -> Result<Vec<Track>, ProviderError> {
        Ok(self.tracks.iter().rev().take(6).cloned().collect())
    }

    fn library_playlists(&self) -> Result<Vec<PlaylistCard>, ProviderError> {
        Ok(self.playlists.clone())
    }

    fn library_albums(&self) -> Result<Vec<AlbumCard>, ProviderError> {
        Ok(self.albums.clone())
    }

    fn library_artists(&self) -> Result<Vec<ArtistCard>, ProviderError> {
        Ok(self.artists.clone())
    }

    fn history(&self) -> Result<Vec<Track>, ProviderError> {
        Ok(self.tracks.iter().take(10).cloned().collect())
    }

    fn set_liked(&self, _native_id: &str, _liked: bool) -> Result<(), ProviderError> {
        Ok(())
    }

    fn add_to_playlist(&self, _playlist_id: &str, _native_id: &str) -> Result<(), ProviderError> {
        Ok(())
    }

    fn create_playlist(&self, title: &str, _native_id: &str) -> Result<String, ProviderError> {
        Ok(format!("fake-created-{}", title.len()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use play_provider::{Hub, ids};
    use std::sync::Arc;

    #[test]
    fn fake_catalog_is_consistent() {
        let source = FakeSource::new();
        let shelves = source.home().unwrap();
        assert!(!shelves.is_empty());
        for shelf in &shelves {
            assert!(!shelf.cards.is_empty(), "{}", shelf.title);
        }
        let album = source.album("fake-album-0").unwrap();
        assert!(!album.tracks.is_empty());
        assert!(album.tracks.iter().all(|t| t.album_id.as_deref() == Some("fake-album-0")));
    }

    #[test]
    fn fake_search_finds_titles_and_artists() {
        let source = FakeSource::new();
        let results = source.search("amber").unwrap();
        assert!(!results.songs.is_empty());
        assert!(!results.albums.is_empty());
        assert!(source.search("   ").unwrap().is_empty());
    }

    #[test]
    fn up_next_starts_with_the_song_and_stays_on_the_album_first() {
        let source = FakeSource::new();
        let list = source.up_next("fake-track-0").unwrap();
        assert_eq!(list[0].id, "fake-track-0");
        assert!(list.iter().take(3).all(|t| t.album_id.as_deref() == Some("fake-album-0")));
    }

    #[test]
    fn through_the_hub_every_id_is_composite_and_routes_back() {
        let hub = Hub::new(vec![Arc::new(FakeSource::new())]);
        let shelves = hub.home(FAKE_ID).unwrap();
        let song = shelves
            .iter()
            .flat_map(|shelf| shelf.cards.iter())
            .find_map(|card| match card {
                Card::Song(track) => Some(track.clone()),
                _ => None,
            })
            .unwrap();
        assert!(song.id.starts_with("fake:fake-track-"), "{}", song.id);
        assert!(song.album_id.as_deref().unwrap().starts_with("fake:fake-album-"));
        let album = hub.album(song.album_id.as_deref().unwrap()).unwrap();
        assert!(album.tracks.iter().any(|track| track.id == song.id));
        let radio = hub.up_next(&song.id).unwrap();
        assert_eq!(radio[0].id, song.id);
        assert!(radio.iter().all(|track| ids::provider_of(&track.id) == Some(FAKE_ID)));
        assert_eq!(hub.playlist("fake:fake-playlist-late").unwrap().len(), 6);
        assert!(hub.set_liked(&song.id, true).is_ok());
        assert_eq!(hub.create_playlist("Hola", &song.id).unwrap(), "fake:fake-created-4");
    }

    #[test]
    fn the_fake_catalog_has_no_audio_and_says_so() {
        let error = FakeSource::new().stream("fake-track-0", &StreamRequest::default()).unwrap_err();
        assert!(matches!(error, ProviderError::Unavailable(_)));
    }
}
