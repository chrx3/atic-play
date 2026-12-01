//! [`JellyfinProvider`]: a Jellyfin server as a `play-provider` source.

use std::fmt;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use play_provider::{
    AlbumCard, AlbumDetail, ArtistCard, ArtistDetail, Capabilities, Card, PlaylistCard, Provider,
    ProviderError, ProviderInfo, ProviderStatus, SearchResults, Shelf, StreamInfo, StreamLocation,
    StreamRequest, Track, ids,
};
use serde_json::json;

use crate::client::{Client, ServerInfo};
use crate::config::JellyfinConfig;
use crate::convert;
use crate::model::BaseItem;

/// How many rows each home shelf and each search section shows.
const SHELF_SIZE: usize = 20;
/// Rows per request while listing a collection, and the most requests we make.
const LIBRARY_PAGE: usize = 200;
const LIBRARY_MAX_PAGES: usize = 10;
/// How many history rows we read at most.
const HISTORY_LIMIT: usize = 200;
/// How many similar songs `up_next` answers at most (plus the song itself).
const SIMILAR_LIMIT: usize = 20;
/// How long a login check result is trusted by [`Provider::status`].
const STATUS_TTL: Duration = Duration::from_secs(30);

/// `Display` text of the error for a missing endpoint or extension.
const MSG_UNSUPPORTED_BY_SERVER: &str = "este servidor no ofrece esta función";

/// Fields every song query asks for. The rest (artists, album, images) comes by default.
const SONG_FIELDS: &str = "MediaSources";

/// One Jellyfin server. Cheap to share: wrap it in an `Arc` and give it to the `Hub`.
pub struct JellyfinProvider {
    id: String,
    name: String,
    client: Client,
    /// Whether the server answers the lyrics endpoint. Stays `true` until a song the server
    /// flags with lyrics gets a 404 from it, which means an older server.
    has_lyrics: Mutex<bool>,
    status: Mutex<Option<(Instant, ProviderStatus)>>,
}

impl fmt::Debug for JellyfinProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JellyfinProvider")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("base_url", &self.client.base_url())
            .field("credentials", &"<redacted>")
            .finish()
    }
}

impl JellyfinProvider {
    /// `id` names this instance (see [`ids::is_valid_provider_id`]); `name` is what the UI
    /// shows. Does not touch the network: use [`connect`](Self::connect) to check the login.
    pub fn new(id: impl Into<String>, name: impl Into<String>, config: JellyfinConfig) -> Result<Self, ProviderError> {
        let id = id.into();
        if !ids::is_valid_provider_id(&id) {
            return Err(ProviderError::Other(
                "el identificador del servidor solo puede tener minúsculas, números, - y _".into(),
            ));
        }
        Ok(Self {
            id,
            name: name.into(),
            client: Client::new(&config)?,
            has_lyrics: Mutex::new(true),
            status: Mutex::new(None),
        })
    }

    /// Checks the address and the login and describes the server. For the "test connection"
    /// button of the form.
    pub fn connect(&self) -> Result<ServerInfo, ProviderError> {
        self.client.connect()
    }

    /// Tells the server that a song started (`Playing`). The player calls it after a real
    /// listen starts; `stream` never counts as one. Best effort: old servers may not know the
    /// endpoint.
    pub fn report_playing(&self, native_id: &str) -> Result<(), ProviderError> {
        let body = json!({"ItemId": native_id, "PlayMethod": "DirectPlay", "CanSeek": true});
        self.client.report("/Sessions/Playing", body)
    }

    /// Tells the server where playback is (`Playing/Progress`).
    pub fn report_progress(&self, native_id: &str, position: Duration, paused: bool) -> Result<(), ProviderError> {
        let body = json!({
            "ItemId": native_id,
            "PlayMethod": "DirectPlay",
            "CanSeek": true,
            "IsPaused": paused,
            "PositionTicks": position.as_millis() as i64 * 10_000,
        });
        self.client.report("/Sessions/Playing/Progress", body)
    }

    /// Tells the server that playback ended (`Playing/Stopped`).
    pub fn report_stopped(&self, native_id: &str, position: Duration) -> Result<(), ProviderError> {
        let body = json!({
            "ItemId": native_id,
            "PlayMethod": "DirectPlay",
            "PositionTicks": position.as_millis() as i64 * 10_000,
        });
        self.client.report("/Sessions/Playing/Stopped", body)
    }

    /// Every page of an `Items` query until a short page arrives, as tracks.
    fn song_pages(&self, token: &str, base: &[(&str, &str)], page_size: usize, max_pages: usize) -> Result<Vec<Track>, ProviderError> {
        let mut tracks = Vec::new();
        for page in 0..max_pages {
            let (start, limit) = ((page * page_size).to_string(), page_size.to_string());
            let mut params: Vec<(&str, &str)> = Vec::with_capacity(base.len() + 3);
            params.extend_from_slice(base);
            params.push(("startIndex", start.as_str()));
            params.push(("limit", limit.as_str()));
            let songs = self.client.get_items(&params)?.items;
            let last_page = songs.len() < page_size;
            tracks.extend(songs.iter().map(|song| convert::track(&self.client, token, song)));
            if last_page {
                break;
            }
        }
        Ok(tracks)
    }

    /// Every page of an `Items` query until a short page arrives, mapped with `card`.
    fn card_pages<T>(
        &self,
        token: &str,
        base: &[(&str, &str)],
        card: impl Fn(&Client, &str, &BaseItem) -> T,
    ) -> Result<Vec<T>, ProviderError> {
        let mut cards = Vec::new();
        for page in 0..LIBRARY_MAX_PAGES {
            let (start, limit) = ((page * LIBRARY_PAGE).to_string(), LIBRARY_PAGE.to_string());
            let mut params: Vec<(&str, &str)> = Vec::with_capacity(base.len() + 3);
            params.extend_from_slice(base);
            params.push(("startIndex", start.as_str()));
            params.push(("limit", limit.as_str()));
            let items = self.client.get_items(&params)?.items;
            let last_page = items.len() < LIBRARY_PAGE;
            cards.extend(items.iter().map(|item| card(&self.client, token, item)));
            if last_page {
                break;
            }
        }
        Ok(cards)
    }

    fn liked_params() -> [(&'static str, &'static str); 4] {
        [("recursive", "true"), ("includeItemTypes", "Audio"), ("isFavorite", "true"), ("sortBy", "SortName")]
    }

    pub(crate) fn album_tracks(&self, token: &str, album_id: &str) -> Result<Vec<Track>, ProviderError> {
        let params =
            [("recursive", "true"), ("includeItemTypes", "Audio"), ("parentId", album_id), ("fields", SONG_FIELDS)];
        let mut all: Vec<BaseItem> = Vec::new();
        for page in 0..5 {
            let (start, limit) = ((page * LIBRARY_PAGE).to_string(), LIBRARY_PAGE.to_string());
            let owned = [("startIndex", start.as_str()), ("limit", limit.as_str())];
            let mut query: Vec<(&str, &str)> = Vec::with_capacity(params.len() + 2);
            query.extend_from_slice(&params);
            query.extend_from_slice(&owned);
            let items = self.client.get_items(&query)?.items;
            let last_page = items.len() < LIBRARY_PAGE;
            all.extend(items);
            if last_page {
                break;
            }
        }
        // The server answers in no guaranteed order: disc first, then track number, then name.
        all.sort_by(|left, right| {
            (left.parent_index_number.unwrap_or(0), left.index_number.unwrap_or(0), &left.name).cmp(&(
                right.parent_index_number.unwrap_or(0),
                right.index_number.unwrap_or(0),
                &right.name,
            ))
        });
        Ok(all.iter().map(|song| convert::track(&self.client, token, song)).collect())
    }

    /// The songs of an artist, most played first. Any failure other than a rejected login just
    /// means "none".
    fn top_songs(&self, token: &str, artist_id: &str) -> Result<Vec<Track>, ProviderError> {
        let params = [
            ("recursive", "true"),
            ("includeItemTypes", "Audio"),
            ("artistIds", artist_id),
            ("sortBy", "PlayCount"),
            ("sortOrder", "Descending"),
            ("fields", SONG_FIELDS),
            ("limit", "10"),
        ];
        match self.client.get_items(&params) {
            Ok(answer) => Ok(answer.items.iter().map(|song| convert::track(&self.client, token, song)).collect()),
            Err(ProviderError::SignedOut) => Err(ProviderError::SignedOut),
            Err(error) => {
                log::debug!("jellyfin {}: no top songs: {error}", self.id);
                Ok(Vec::new())
            }
        }
    }
}

fn shelf(title: &str, cards: Vec<Card>) -> Option<Shelf> {
    (!cards.is_empty()).then(|| Shelf { title: title.to_string(), cards })
}

impl Provider for JellyfinProvider {
    fn info(&self) -> ProviderInfo {
        // The lyrics endpoint exists on current servers; an old one proves otherwise on the
        // first lyrics call, and the flag flips then.
        let lyrics = *self.has_lyrics.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        ProviderInfo {
            id: self.id.clone(),
            kind: "jellyfin".into(),
            name: self.name.clone(),
            capabilities: Capabilities {
                catalog: true,
                library: true,
                stream: true,
                write: true,
                lyrics,
                isrc_lookup: false,
                // `Similar` answers one short list, not a radio that keeps going.
                radio: false,
                history: true,
            },
        }
    }

    /// Answers from a login check that is at most 30 seconds old.
    fn status(&self) -> ProviderStatus {
        let mut cached = self.status.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some((at, status)) = *cached
            && at.elapsed() < STATUS_TTL
        {
            return status;
        }
        let status = match self.client.check() {
            Ok(()) => ProviderStatus::Connected,
            Err(ProviderError::SignedOut) => ProviderStatus::Rejected,
            Err(_) => ProviderStatus::Unavailable,
        };
        *cached = Some((Instant::now(), status));
        status
    }

    fn home(&self) -> Result<Vec<Shelf>, ProviderError> {
        let token = self.token()?;
        let limit = SHELF_SIZE.to_string();
        let results: Vec<Result<Option<Shelf>, ProviderError>> = std::thread::scope(|scope| {
            let recent_albums = scope.spawn(|| {
                let params = [
                    ("recursive", "true"),
                    ("includeItemTypes", "MusicAlbum"),
                    ("sortBy", "DateCreated"),
                    ("sortOrder", "Descending"),
                    ("limit", limit.as_str()),
                ];
                let items = self.client.get_items(&params)?.items;
                let cards: Vec<Card> = items
                    .iter()
                    .map(|item| Card::Album(convert::album_card(&self.client, &token, item)))
                    .collect();
                Ok::<_, ProviderError>(shelf("Agregados recientemente", cards))
            });
            let recent_plays = scope.spawn(|| {
                let params = [
                    ("recursive", "true"),
                    ("includeItemTypes", "Audio"),
                    ("filters", "IsPlayed"),
                    ("sortBy", "DatePlayed"),
                    ("sortOrder", "Descending"),
                    ("fields", SONG_FIELDS),
                    ("limit", limit.as_str()),
                ];
                let items = self.client.get_items(&params)?.items;
                let cards: Vec<Card> =
                    items.iter().map(|item| Card::Song(convert::track(&self.client, &token, item))).collect();
                Ok::<_, ProviderError>(shelf("Escuchados hace poco", cards))
            });
            let favorites = scope.spawn(|| {
                let mut params: Vec<(&str, &str)> = Self::liked_params().iter().map(|(k, v)| (*k, *v)).collect();
                params.push(("limit", limit.as_str()));
                let items = self.client.get_items(&params)?.items;
                let cards: Vec<Card> =
                    items.iter().map(|item| Card::Song(convert::track(&self.client, &token, item))).collect();
                Ok::<_, ProviderError>(shelf("Tus canciones favoritas", cards))
            });
            let discover = scope.spawn(|| {
                let params = [
                    ("recursive", "true"),
                    ("includeItemTypes", "MusicAlbum"),
                    ("sortBy", "Random"),
                    ("limit", limit.as_str()),
                ];
                let items = self.client.get_items(&params)?.items;
                let cards: Vec<Card> = items
                    .iter()
                    .map(|item| Card::Album(convert::album_card(&self.client, &token, item)))
                    .collect();
                Ok::<_, ProviderError>(shelf("Para descubrir", cards))
            });
            [recent_albums, recent_plays, favorites, discover]
                .into_iter()
                .map(|job| job.join().unwrap_or_else(|_| Err(ProviderError::Other("falló la carga del inicio".into()))))
                .collect()
        });

        let mut shelves = Vec::new();
        let mut first_error = None;
        for result in results {
            match result {
                Ok(Some(shelf)) => shelves.push(shelf),
                Ok(None) => {}
                Err(ProviderError::SignedOut) => return Err(ProviderError::SignedOut),
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        match (shelves.is_empty(), first_error) {
            (true, Some(error)) => Err(error),
            (false, Some(error)) => {
                // A shelf that failed does not hide the ones that loaded: the start page shows
                // the rest, and says so in the log instead of failing the whole home.
                log::warn!("home: some shelves failed to load ({error}); showing the rest");
                Ok(shelves)
            }
            _ => Ok(shelves),
        }
    }

    fn search(&self, query: &str) -> Result<SearchResults, ProviderError> {
        let query = query.trim();
        // An empty query would list the whole library.
        if query.is_empty() {
            return Ok(SearchResults::default());
        }
        let token = self.token()?;
        let results: [Result<Vec<BaseItem>, ProviderError>; 4] = std::thread::scope(|scope| {
            let songs = scope.spawn(|| {
                let params = [
                    ("recursive", "true"),
                    ("includeItemTypes", "Audio"),
                    ("searchTerm", query),
                    ("fields", SONG_FIELDS),
                    ("limit", "25"),
                ];
                self.client.get_items(&params).map(|answer| answer.items)
            });
            let albums = scope.spawn(|| {
                let params =
                    [("recursive", "true"), ("includeItemTypes", "MusicAlbum"), ("searchTerm", query), ("limit", "10")];
                self.client.get_items(&params).map(|answer| answer.items)
            });
            let artists = scope.spawn(|| {
                let params =
                    [("recursive", "true"), ("includeItemTypes", "MusicArtist"), ("searchTerm", query), ("limit", "10")];
                self.client.get_items(&params).map(|answer| answer.items)
            });
            let playlists = scope.spawn(|| {
                let params =
                    [("recursive", "true"), ("includeItemTypes", "Playlist"), ("searchTerm", query), ("limit", "10")];
                self.client.get_items(&params).map(|answer| answer.items)
            });
            [
                songs.join().unwrap_or_else(|_| Err(ProviderError::Other("falló la búsqueda".into()))),
                albums.join().unwrap_or_else(|_| Err(ProviderError::Other("falló la búsqueda".into()))),
                artists.join().unwrap_or_else(|_| Err(ProviderError::Other("falló la búsqueda".into()))),
                playlists.join().unwrap_or_else(|_| Err(ProviderError::Other("falló la búsqueda".into()))),
            ]
        });
        let [songs, albums, artists, playlists] = results;
        Ok(SearchResults {
            songs: songs?.iter().map(|song| convert::track(&self.client, &token, song)).collect(),
            albums: albums?.iter().map(|album| convert::album_card(&self.client, &token, album)).collect(),
            artists: artists?.iter().map(|artist| convert::artist_card(&self.client, &token, artist)).collect(),
            playlists: playlists?.iter().map(|playlist| convert::playlist_card(&self.client, &token, playlist)).collect(),
        })
    }

    /// There is no suggestions endpoint: a short search, reduced to names.
    fn search_suggestions(&self, query: &str) -> Result<Vec<String>, ProviderError> {
        let query = query.trim();
        if query.is_empty() {
            return Ok(Vec::new());
        }
        let params = [
            ("recursive", "true"),
            ("includeItemTypes", "Audio,MusicAlbum,MusicArtist"),
            ("searchTerm", query),
            ("limit", "11"),
        ];
        let items = self.client.get_items(&params)?.items;
        let mut suggestions: Vec<String> = Vec::new();
        for item in &items {
            let name = match item.kind.as_str() {
                "Audio" => convert::artist_name(item),
                _ => item.name.clone(),
            };
            let name = name.trim();
            if !name.is_empty() && !suggestions.iter().any(|known| known.eq_ignore_ascii_case(name)) {
                suggestions.push(name.to_string());
            }
        }
        suggestions.truncate(8);
        Ok(suggestions)
    }

    fn album(&self, album_id: &str) -> Result<AlbumDetail, ProviderError> {
        let token = self.token()?;
        let (album, songs) = std::thread::scope(|scope| {
            let header = scope.spawn(|| self.client.get_item(album_id));
            let tracks = scope.spawn(|| self.album_tracks(&token, album_id));
            (header.join().unwrap_or_else(|_| Err(ProviderError::Other("falló la carga del álbum".into()))),
             tracks.join().unwrap_or_else(|_| Err(ProviderError::Other("falló la carga del álbum".into()))))
        });
        let album = album?;
        if album.kind != "MusicAlbum" {
            return Err(ProviderError::NotFound);
        }
        Ok(AlbumDetail { album: convert::album_card(&self.client, &token, &album), tracks: songs? })
    }

    fn artist(&self, artist_id: &str) -> Result<ArtistDetail, ProviderError> {
        let token = self.token()?;
        let artist = self.client.get_item(artist_id)?;
        if artist.kind != "MusicArtist" {
            return Err(ProviderError::NotFound);
        }
        let (by_credit, by_song, top) = std::thread::scope(|scope| {
            let by_credit = scope.spawn(|| {
                let params = [("recursive", "true"), ("includeItemTypes", "MusicAlbum"), ("albumArtistIds", artist_id)];
                self.client.get_items(&params).map(|answer| answer.items)
            });
            let by_song = scope.spawn(|| {
                let params = [
                    ("recursive", "true"),
                    ("includeItemTypes", "Audio"),
                    ("artistIds", artist_id),
                    ("fields", SONG_FIELDS),
                    ("limit", "200"),
                ];
                self.client.get_items(&params).map(|answer| answer.items)
            });
            let top = scope.spawn(|| self.top_songs(&token, artist_id));
            (
                by_credit.join().unwrap_or_else(|_| Err(ProviderError::Other("falló la carga del artista".into()))),
                by_song.join().unwrap_or_else(|_| Err(ProviderError::Other("falló la carga del artista".into()))),
                top.join().unwrap_or_else(|_| Err(ProviderError::Other("falló la carga del artista".into()))),
            )
        });
        let mut albums = by_credit?;
        let songs = by_song?;
        // Albums that only credit the artist on their songs (compilations, singles without an
        // album artist) join in through the songs' album.
        for song in &songs {
            if let Some(album_id) = song.album_id.as_deref().filter(|id| !id.is_empty())
                && !albums.iter().any(|album| album.id == album_id)
            {
                albums.push(BaseItem {
                    id: album_id.to_string(),
                    name: song.album.clone().unwrap_or_default(),
                    kind: "MusicAlbum".into(),
                    ..BaseItem::default()
                });
            }
        }
        Ok(ArtistDetail {
            artist: convert::artist_card(&self.client, &token, &artist),
            top_songs: top?,
            albums: albums.iter().map(|album| convert::album_card(&self.client, &token, album)).collect(),
        })
    }

    fn playlist(&self, playlist_id: &str) -> Result<Vec<Track>, ProviderError> {
        let token = self.token()?;
        let mut tracks = Vec::new();
        for page in 0..5 {
            let items = self.client.get_playlist_items(playlist_id, page * LIBRARY_PAGE, LIBRARY_PAGE)?.items;
            let last_page = items.len() < LIBRARY_PAGE;
            tracks.extend(
                items
                    .iter()
                    .filter(|item| item.kind == "Audio")
                    .map(|item| convert::track(&self.client, &token, item)),
            );
            if last_page {
                break;
            }
        }
        Ok(tracks)
    }

    /// The similar songs of the server, starting with the song itself.
    fn up_next(&self, track_id: &str) -> Result<Vec<Track>, ProviderError> {
        let token = self.token()?;
        let (song, similar) = std::thread::scope(|scope| {
            let song = scope.spawn(|| self.client.get_item(track_id));
            let similar = scope.spawn(|| self.client.get_similar(track_id, SIMILAR_LIMIT));
            (
                song.join().unwrap_or_else(|_| Err(ProviderError::Other("falló la carga de similares".into()))),
                similar.join().unwrap_or_else(|_| Err(ProviderError::Other("falló la carga de similares".into()))),
            )
        });
        let song = song?;
        if song.kind != "Audio" {
            return Err(ProviderError::NotFound);
        }
        let mut tracks = vec![convert::track(&self.client, &token, &song)];
        tracks.extend(
            similar?
                .items
                .iter()
                .filter(|item| item.kind == "Audio" && item.id != song.id)
                .map(|item| convert::track(&self.client, &token, item)),
        );
        Ok(tracks)
    }

    /// Always the original file (`static=true`): it is the only answer with an exact length and
    /// byte ranges, which the player needs to seek. A transcoded answer has neither.
    fn stream(&self, native_id: &str, _request: &StreamRequest) -> Result<StreamInfo, ProviderError> {
        let song = self.client.get_item(native_id)?;
        if song.kind != "Audio" {
            return Err(ProviderError::NotFound);
        }
        let source = song.media_sources.first().ok_or_else(|| {
            ProviderError::Unavailable("el servidor no dio el archivo de la canción".into())
        })?;
        let url = self.client.stream_url(native_id);
        let probe = self.client.probe_ranges(&url)?;
        let len = probe.total_len.or_else(|| source.size.filter(|size| *size > 0));
        Ok(StreamInfo {
            location: StreamLocation::Http { url, headers: self.auth_headers()?, len },
            gain_db: convert::gain_db(&song),
            // Jellyfin exposes no peak to limit the gain with.
            peak: None,
            mime: probe.mime,
            bitrate: source.bitrate.filter(|bitrate| *bitrate > 0),
            format: convert::format_of(&song),
            expires_at: None,
        })
    }

    fn lyrics_lrc(&self, native_id: &str) -> Result<String, ProviderError> {
        let song = self.client.get_item(native_id)?;
        if song.kind != "Audio" || !song.has_lyrics.unwrap_or(false) {
            return Err(ProviderError::NotFound);
        }
        match self.client.get_lyrics(native_id) {
            Ok(lyrics) => convert::synced_lrc(&lyrics).ok_or(ProviderError::NotFound),
            Err(ProviderError::NotFound) => {
                // The server flags the song but has no endpoint: an older server.
                *self.has_lyrics.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = false;
                Err(ProviderError::NotFound)
            }
            Err(error) => Err(error),
        }
    }

    fn liked_songs(&self) -> Result<Vec<Track>, ProviderError> {
        let token = self.token()?;
        self.song_pages(&token, &Self::liked_params(), LIBRARY_PAGE, LIBRARY_MAX_PAGES)
    }

    fn library_playlists(&self) -> Result<Vec<PlaylistCard>, ProviderError> {
        let token = self.token()?;
        let params = [("recursive", "true"), ("includeItemTypes", "Playlist")];
        self.card_pages(&token, &params, convert::playlist_card)
    }

    /// The whole library, by name. Up to 2000 albums.
    fn library_albums(&self) -> Result<Vec<AlbumCard>, ProviderError> {
        let token = self.token()?;
        let params = [("recursive", "true"), ("includeItemTypes", "MusicAlbum"), ("sortBy", "SortName")];
        self.card_pages(&token, &params, convert::album_card)
    }

    fn library_artists(&self) -> Result<Vec<ArtistCard>, ProviderError> {
        let token = self.token()?;
        let params = [("recursive", "true"), ("includeItemTypes", "MusicArtist"), ("sortBy", "SortName")];
        self.card_pages(&token, &params, convert::artist_card)
    }

    fn account(&self) -> Result<play_provider::AccountInfo, ProviderError> {
        let user: crate::model::UserRef =
            self.client.with_retry(|session| self.client.get_with(session, "/Users/Me", &[]))?;
        Ok(play_provider::AccountInfo {
            name: user.name.unwrap_or_else(|| self.client_username()),
            handle: None,
            photo: None,
        })
    }

    /// What was played recently, newest first.
    fn history(&self) -> Result<Vec<Track>, ProviderError> {
        let token = self.token()?;
        let params = [
            ("recursive", "true"),
            ("includeItemTypes", "Audio"),
            ("filters", "IsPlayed"),
            ("sortBy", "DatePlayed"),
            ("sortOrder", "Descending"),
            ("fields", SONG_FIELDS),
        ];
        self.song_pages(&token, &params, HISTORY_LIMIT, 1)
    }

    fn set_liked(&self, native_id: &str, liked: bool) -> Result<(), ProviderError> {
        self.client.set_favorite(native_id, liked)
    }

    fn add_to_playlist(&self, playlist_id: &str, native_id: &str) -> Result<(), ProviderError> {
        self.client.add_to_playlist(playlist_id, native_id)
    }

    fn create_playlist(&self, title: &str, native_id: &str) -> Result<String, ProviderError> {
        let id = self.client.create_playlist(title, native_id)?;
        if id.is_empty() {
            return Err(ProviderError::Unavailable(MSG_UNSUPPORTED_BY_SERVER.into()));
        }
        Ok(id)
    }
}

impl JellyfinProvider {
    fn token(&self) -> Result<String, ProviderError> {
        self.client.token()
    }

    fn auth_headers(&self) -> Result<Vec<(String, String)>, ProviderError> {
        let token = self.token()?;
        Ok(vec![("Authorization".into(), self.client.auth_header_for(&token))])
    }

    fn client_username(&self) -> String {
        self.client.username()
    }
}
