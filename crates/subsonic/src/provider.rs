//! [`SubsonicProvider`]: a Subsonic / OpenSubsonic server as a `play-provider` source.

use std::fmt;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use play_provider::{
    AlbumCard, AlbumDetail, ArtistCard, ArtistDetail, Capabilities, Card, PlaylistCard, Provider,
    ProviderError, ProviderInfo, ProviderStatus, Quality, SearchResults, Shelf, StreamInfo,
    StreamLocation, StreamRequest, Track, ids,
};

use crate::client::{Client, ServerInfo};
use crate::config::{ReplayGainMode, SubsonicConfig};
use crate::convert;
use crate::lrc;
use crate::model::{
    Album, AlbumList, Artist, Artists, LyricsList, Playlist, Playlists, SearchResult, Song,
    Starred, TopSongs,
};

/// How many albums each home shelf and how many favorite songs the favorites shelf shows.
const SHELF_SIZE: usize = 20;
/// Albums per request while listing the whole library, and the most requests we make.
const LIBRARY_PAGE: usize = 500;
const LIBRARY_MAX_PAGES: usize = 10;
/// How long a `ping` result is trusted by [`Provider::status`].
const STATUS_TTL: Duration = Duration::from_secs(30);

/// `Display` text of the error for a missing endpoint or extension.
const MSG_UNSUPPORTED_BY_SERVER: &str = "este servidor no ofrece esta función";

/// One Subsonic server. Cheap to share: wrap it in an `Arc` and give it to the `Hub`.
pub struct SubsonicProvider {
    id: String,
    name: String,
    client: Client,
    replay_gain: Mutex<ReplayGainMode>,
    allow_transcoding: bool,
    status: Mutex<Option<(Instant, ProviderStatus)>>,
}

impl fmt::Debug for SubsonicProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SubsonicProvider")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("base_url", &self.client.base_url())
            .field("credentials", &"<redacted>")
            .finish()
    }
}

impl SubsonicProvider {
    /// `id` names this instance (see [`ids::is_valid_provider_id`]); `name` is what the UI
    /// shows. Does not touch the network: use [`connect`](Self::connect) to check the login.
    pub fn new(id: impl Into<String>, name: impl Into<String>, config: SubsonicConfig) -> Result<Self, ProviderError> {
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
            replay_gain: Mutex::new(config.replay_gain),
            allow_transcoding: config.allow_transcoding,
            status: Mutex::new(None),
        })
    }

    /// Checks the address and the login (`ping`) and describes the server. For the "test
    /// connection" button of the form.
    pub fn connect(&self) -> Result<ServerInfo, ProviderError> {
        self.client.connect()
    }

    /// Changes which ReplayGain value the next streams use, without rebuilding the provider.
    pub fn set_replay_gain(&self, mode: ReplayGainMode) {
        *self.replay_gain.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = mode;
    }

    /// Tells the server that the song was played (`scrobble`, which feeds play counts and
    /// Last.fm). The player calls it after a real listen; `stream` never counts as one.
    pub fn scrobble(&self, native_id: &str) -> Result<(), ProviderError> {
        self.client.call("scrobble", &[("id", native_id), ("submission", "true")]).map(|_| ())
    }

    fn song(&self, native_id: &str) -> Result<Song, ProviderError> {
        self.client.call("getSong", &[("id", native_id)])?.take("song")?.ok_or(ProviderError::NotFound)
    }

    fn album_list(&self, kind: &str, size: usize, offset: usize) -> Result<Vec<Album>, ProviderError> {
        let (size, offset) = (size.to_string(), offset.to_string());
        let list: Option<AlbumList> = self
            .client
            .call("getAlbumList2", &[("type", kind), ("size", &size), ("offset", &offset)])?
            .take("albumList2")?;
        Ok(list.unwrap_or_default().album)
    }

    fn starred(&self) -> Result<Starred, ProviderError> {
        Ok(self.client.call("getStarred2", &[])?.take("starred2")?.unwrap_or_default())
    }

    fn tracks(&self, songs: &[Song]) -> Vec<Track> {
        songs.iter().map(|song| convert::track(&self.client, song)).collect()
    }

    fn album_shelf(&self, title: &str, kind: &str) -> Result<Option<Shelf>, ProviderError> {
        let albums = self.album_list(kind, SHELF_SIZE, 0)?;
        Ok(shelf(
            title,
            albums.iter().map(|album| Card::Album(convert::album_card(&self.client, album))).collect(),
        ))
    }

    fn favorites_shelf(&self) -> Result<Option<Shelf>, ProviderError> {
        let starred = self.starred()?;
        Ok(shelf(
            "Tus canciones favoritas",
            starred.song.iter().take(SHELF_SIZE).map(|song| Card::Song(convert::track(&self.client, song))).collect(),
        ))
    }

    /// Top songs of an artist. Needs Last.fm (or similar) on the server, so any failure other
    /// than a rejected login just means "none".
    fn top_songs(&self, artist: &Artist) -> Result<Vec<Track>, ProviderError> {
        let by_id = self.client.server_info()?.supports("topSongsByArtistId");
        let params: [(&str, &str); 2] = if by_id {
            [("id", &artist.id), ("count", "10")]
        } else {
            [("artist", &artist.name), ("count", "10")]
        };
        match self.client.call("getTopSongs", &params) {
            Ok(mut reply) => {
                let top: Option<TopSongs> = reply.take("topSongs").unwrap_or_default();
                Ok(self.tracks(&top.unwrap_or_default().song))
            }
            Err(ProviderError::SignedOut) => Err(ProviderError::SignedOut),
            Err(error) => {
                log::debug!("subsonic {}: no top songs: {error}", self.id);
                Ok(Vec::new())
            }
        }
    }
}

fn shelf(title: &str, cards: Vec<Card>) -> Option<Shelf> {
    (!cards.is_empty()).then(|| Shelf { title: title.to_string(), cards })
}

/// The bitrate (kbps) we ask the server for when transcoding is allowed.
fn transcode_bitrate(max: Quality) -> Option<u32> {
    match max {
        Quality::Low => Some(96),
        Quality::Normal => Some(160),
        Quality::High => Some(320),
        Quality::Lossless | Quality::HiRes => None,
    }
}

impl Provider for SubsonicProvider {
    fn info(&self) -> ProviderInfo {
        // Lyrics need an OpenSubsonic extension: claim them until the server says it lacks it.
        let lyrics = self.client.cached_info().is_none_or(|info| info.supports("songLyrics"));
        ProviderInfo {
            id: self.id.clone(),
            kind: "subsonic".into(),
            name: self.name.clone(),
            capabilities: Capabilities {
                catalog: true,
                library: true,
                stream: true,
                write: true,
                lyrics,
                isrc_lookup: false,
                radio: false,
                history: false,
            },
        }
    }

    /// Answers from a `ping` that is at most 30 seconds old.
    fn status(&self) -> ProviderStatus {
        let mut cached = self.status.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some((at, status)) = *cached
            && at.elapsed() < STATUS_TTL
        {
            return status;
        }
        let status = match self.client.call("ping", &[]) {
            Ok(_) => ProviderStatus::Connected,
            Err(ProviderError::SignedOut | ProviderError::Other(_)) => ProviderStatus::Rejected,
            Err(_) => ProviderStatus::Unavailable,
        };
        *cached = Some((Instant::now(), status));
        status
    }

    fn home(&self) -> Result<Vec<Shelf>, ProviderError> {
        let results: Vec<Result<Option<Shelf>, ProviderError>> = std::thread::scope(|scope| {
            let jobs = [
                scope.spawn(|| self.album_shelf("Agregados recientemente", "newest")),
                scope.spawn(|| self.album_shelf("Escuchados hace poco", "recent")),
                scope.spawn(|| self.album_shelf("Tus más escuchados", "frequent")),
                scope.spawn(|| self.favorites_shelf()),
                scope.spawn(|| self.album_shelf("Para descubrir", "random")),
            ];
            jobs.into_iter()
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
        let found: SearchResult = self
            .client
            .call("search3", &[("query", query), ("artistCount", "10"), ("albumCount", "10"), ("songCount", "25")])?
            .take("searchResult3")?
            .unwrap_or_default();
        Ok(SearchResults {
            songs: self.tracks(&found.song),
            albums: found.album.iter().map(|album| convert::album_card(&self.client, album)).collect(),
            artists: found.artist.iter().map(|artist| convert::artist_card(&self.client, artist)).collect(),
            // Subsonic cannot search playlists.
            playlists: Vec::new(),
        })
    }

    /// There is no suggestions endpoint: a short search, reduced to names.
    fn search_suggestions(&self, query: &str) -> Result<Vec<String>, ProviderError> {
        let query = query.trim();
        if query.is_empty() {
            return Ok(Vec::new());
        }
        let found: SearchResult = self
            .client
            .call("search3", &[("query", query), ("artistCount", "3"), ("albumCount", "3"), ("songCount", "5")])?
            .take("searchResult3")?
            .unwrap_or_default();
        let names = found
            .artist
            .iter()
            .map(|artist| artist.name.as_str())
            .chain(found.album.iter().map(|album| album.name.as_str()))
            .chain(found.song.iter().map(|song| song.title.as_str()));
        let mut suggestions: Vec<String> = Vec::new();
        for name in names {
            let name = name.trim();
            if !name.is_empty() && !suggestions.iter().any(|known| known.eq_ignore_ascii_case(name)) {
                suggestions.push(name.to_string());
            }
        }
        suggestions.truncate(8);
        Ok(suggestions)
    }

    fn album(&self, album_id: &str) -> Result<AlbumDetail, ProviderError> {
        let album: Album = self.client.call("getAlbum", &[("id", album_id)])?.take("album")?.ok_or(ProviderError::NotFound)?;
        Ok(AlbumDetail { album: convert::album_header(&self.client, &album), tracks: self.tracks(&album.song) })
    }

    fn artist(&self, artist_id: &str) -> Result<ArtistDetail, ProviderError> {
        let artist: Artist = self.client.call("getArtist", &[("id", artist_id)])?.take("artist")?.ok_or(ProviderError::NotFound)?;
        Ok(ArtistDetail {
            artist: convert::artist_card(&self.client, &artist),
            top_songs: self.top_songs(&artist)?,
            albums: artist.album.iter().map(|album| convert::album_card(&self.client, album)).collect(),
        })
    }

    fn playlist(&self, playlist_id: &str) -> Result<Vec<Track>, ProviderError> {
        let playlist: Playlist =
            self.client.call("getPlaylist", &[("id", playlist_id)])?.take("playlist")?.ok_or(ProviderError::NotFound)?;
        Ok(self.tracks(&playlist.entry))
    }

    /// Always the original file (`format=raw`): it is the only way Navidrome answers with an
    /// exact length and byte ranges, which the player needs to seek. When
    /// [`allow_transcoding`](SubsonicConfig::allow_transcoding) is on and the song is better
    /// than `request.max`, the server transcodes instead and the stream cannot seek.
    fn stream(&self, native_id: &str, request: &StreamRequest) -> Result<StreamInfo, ProviderError> {
        let song = self.song(native_id)?;
        let format = convert::format_of(&song);
        let mode = *self.replay_gain.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let gain_db = convert::gain_db(&song, mode);
        let peak = convert::peak(&song, mode);

        let too_good = format.as_ref().is_none_or(|format| format.quality() > request.max);
        if let (true, true, Some(kbps)) = (self.allow_transcoding, too_good, transcode_bitrate(request.max)) {
            let url = self.client.url("stream", &[("id", native_id), ("maxBitRate", &kbps.to_string())]);
            let mut info = StreamInfo::http(url);
            info.gain_db = gain_db;
            info.peak = peak;
            info.bitrate = Some(kbps * 1000);
            return Ok(info);
        }

        let url = self.client.url("stream", &[("id", native_id), ("format", "raw")]);
        let probe = self.client.probe_ranges(&url)?;
        let len = probe.total_len.or(song.size.filter(|size| *size > 0));
        Ok(StreamInfo {
            location: StreamLocation::Http { url, headers: Vec::new(), len },
            gain_db,
            peak,
            mime: song.content_type.clone().filter(|mime| !mime.is_empty()),
            bitrate: song.bit_rate.filter(|kbps| *kbps > 0).map(|kbps| kbps * 1000),
            format,
            expires_at: None,
        })
    }

    fn lyrics_lrc(&self, native_id: &str) -> Result<String, ProviderError> {
        if !self.client.server_info()?.supports("songLyrics") {
            return Err(ProviderError::NotFound);
        }
        let lyrics: LyricsList = self
            .client
            .call("getLyricsBySongId", &[("id", native_id)])?
            .take("lyricsList")?
            .unwrap_or_default();
        lrc::synced_lrc(&lyrics).ok_or(ProviderError::NotFound)
    }

    fn liked_songs(&self) -> Result<Vec<Track>, ProviderError> {
        Ok(self.tracks(&self.starred()?.song))
    }

    fn library_playlists(&self) -> Result<Vec<PlaylistCard>, ProviderError> {
        let playlists: Playlists = self.client.call("getPlaylists", &[])?.take("playlists")?.unwrap_or_default();
        Ok(playlists.playlist.iter().map(|playlist| convert::playlist_card(&self.client, playlist)).collect())
    }

    /// The whole library, by name (Subsonic has no "saved albums"), up to 5000 albums.
    fn library_albums(&self) -> Result<Vec<AlbumCard>, ProviderError> {
        let mut cards = Vec::new();
        for page in 0..LIBRARY_MAX_PAGES {
            let albums = self.album_list("alphabeticalByName", LIBRARY_PAGE, page * LIBRARY_PAGE)?;
            let last_page = albums.len() < LIBRARY_PAGE;
            cards.extend(albums.iter().map(|album| convert::album_card(&self.client, album)));
            if last_page {
                break;
            }
        }
        Ok(cards)
    }

    fn library_artists(&self) -> Result<Vec<ArtistCard>, ProviderError> {
        let artists: Artists = self.client.call("getArtists", &[])?.take("artists")?.unwrap_or_default();
        Ok(artists
            .index
            .iter()
            .flat_map(|index| index.artist.iter())
            .map(|artist| convert::artist_card(&self.client, artist))
            .collect())
    }

    fn set_liked(&self, native_id: &str, liked: bool) -> Result<(), ProviderError> {
        let endpoint = if liked { "star" } else { "unstar" };
        self.client.call(endpoint, &[("id", native_id)]).map(|_| ())
    }

    fn add_to_playlist(&self, playlist_id: &str, native_id: &str) -> Result<(), ProviderError> {
        self.client
            .call("updatePlaylist", &[("playlistId", playlist_id), ("songIdToAdd", native_id)])
            .map(|_| ())
    }

    fn create_playlist(&self, title: &str, native_id: &str) -> Result<String, ProviderError> {
        let playlist: Option<Playlist> =
            self.client.call("createPlaylist", &[("name", title), ("songId", native_id)])?.take("playlist")?;
        match playlist {
            Some(playlist) if !playlist.id.is_empty() => Ok(playlist.id),
            _ => Err(ProviderError::Unavailable(MSG_UNSUPPORTED_BY_SERVER.into())),
        }
    }
}
