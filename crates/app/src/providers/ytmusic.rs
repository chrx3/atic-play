//! YouTube Music as a [`Provider`], on top of [`play_ytmusic`].
//!
//! The adapter answers native ids (video ids, browse ids): the [`Hub`](play_provider::Hub) is the
//! one that prefixes them with `ytm:`. Panics from the not-yet-finished client are turned into
//! errors, so a broken call never takes the app down.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Instant, SystemTime};

use play_provider::{
    AccountInfo, AlbumCard, AlbumDetail, ArtistCard, ArtistDetail, Capabilities, Card, Codec,
    PlaylistCard, Provider, ProviderError, ProviderInfo, ProviderStatus, SearchResults, Shelf,
    StreamFormat, StreamInfo, StreamLocation, StreamRequest, Track,
};

use super::{BLOCKED_TEXT, OFFLINE_TEXT, RATE_LIMITED_TEXT, TIMED_OUT_TEXT, YTM_ID, YTM_KIND};

/// The real client. It can be signed in (the session of the keyring) or anonymous (the public
/// catalog); the app builds a new one after a login or a logout and swaps it in the hub.
pub struct YtMusicSource {
    client: Option<play_ytmusic::Client>,
    error: String,
    /// A session could not be used (the one saved or a later renewal): the UI offers the login
    /// again. It is atomic because any call may discover it from a background thread.
    session_rejected: AtomicBool,
}

impl YtMusicSource {
    /// Anonymous: no session, only the public catalog.
    pub fn new(language: &str, region: &str) -> Self {
        Self::build(language, region, None)
    }

    /// Signed in with the session saved in the keyring, or anonymous when there is none.
    ///
    /// Reading the keyring is fast but blocking: this runs once, before the window opens.
    pub fn with_session(language: &str, region: &str) -> Self {
        let session = match play_account::load() {
            Ok(session) => session,
            Err(err) => {
                log::warn!("the account could not be read from the keyring: {err}");
                None
            }
        };
        match session {
            Some(session) if !session.cookies.trim().is_empty() => {
                log::info!("account: a session is saved");
                Self::build(language, region, Some(session.cookies))
            }
            _ => {
                log::info!("account: no session saved; starting anonymous");
                Self::build(language, region, None)
            }
        }
    }

    fn build(language: &str, region: &str, cookies: Option<String>) -> Self {
        let mut session_rejected = false;
        let mut failure = None;
        match cookies {
            Some(cookies) => {
                let started = catch_unwind(AssertUnwindSafe(|| {
                    play_ytmusic::Client::with_cookies(language, region, &cookies)
                }));
                match started {
                    Ok(Ok(client)) => {
                        log::info!("YouTube Music client signed in");
                        return Self {
                            client: Some(client),
                            error: String::new(),
                            session_rejected: Default::default(),
                        };
                    }
                    Ok(Err(err)) => {
                        // The cookies were there but the client cannot sign with them: the app
                        // keeps working as an anonymous client and asks for the login again.
                        log::warn!("the saved session cannot be used ({err}); going anonymous");
                        session_rejected = true;
                    }
                    Err(_) => {
                        failure = Some("el cliente de YouTube Music todavía no está disponible")
                    }
                }
            }
            None => {}
        }
        if failure.is_none() {
            let started = catch_unwind(AssertUnwindSafe(|| {
                play_ytmusic::Client::new(language, region)
            }));
            match started {
                Ok(Ok(client)) => {
                    return Self {
                        client: Some(client),
                        error: String::new(),
                        session_rejected: session_rejected.into(),
                    };
                }
                Ok(Err(err)) => {
                    log::warn!("YouTube Music client could not start: {err}");
                    failure = Some("no se pudo iniciar YouTube Music")
                }
                Err(_) => {
                    failure = Some("el cliente de YouTube Music todavía no está disponible")
                }
            }
        }
        let error = failure.unwrap_or_default().to_string();
        log::warn!("YouTube Music client could not start: {error}");
        Self {
            client: None,
            error,
            session_rejected: session_rejected.into(),
        }
    }

    /// A provider whose client never started, for tests that need the real kind and no network.
    #[cfg(test)]
    pub(super) fn unavailable_for_tests() -> Self {
        Self {
            client: None,
            error: "no se pudo iniciar YouTube Music".into(),
            session_rejected: Default::default(),
        }
    }

    /// Whether the client carries a session that still works.
    fn signed_in(&self) -> bool {
        !self.session_rejected.load(Ordering::Relaxed)
            && self.client.as_ref().is_some_and(|client| client.is_signed_in())
    }

    fn call<T>(
        &self,
        f: impl FnOnce(&play_ytmusic::Client) -> play_ytmusic::Result<T>,
    ) -> Result<T, ProviderError> {
        let Some(client) = &self.client else {
            return Err(ProviderError::Other(self.error.clone()));
        };
        match catch_unwind(AssertUnwindSafe(|| f(client))) {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(err)) => {
                if matches!(err, play_ytmusic::Error::SignedOut) {
                    self.session_rejected.store(true, Ordering::Relaxed);
                }
                Err(map_error(err))
            }
            Err(_) => Err(ProviderError::Other(
                "esa función de YouTube Music todavía no está disponible".into(),
            )),
        }
    }
}

/// Turns the client's errors into the provider's: the sentence the user reads travels in the
/// error and the technical text only goes to the log.
pub(crate) fn map_error(err: play_ytmusic::Error) -> ProviderError {
    use play_ytmusic::Error;
    log::debug!("YouTube Music: {err}");
    match err {
        Error::SignedOut => ProviderError::SignedOut,
        Error::RateLimited { .. } => ProviderError::Unavailable(RATE_LIMITED_TEXT.into()),
        Error::Blocked(_) => ProviderError::Unavailable(BLOCKED_TEXT.into()),
        Error::Timeout(_) => ProviderError::Network(TIMED_OUT_TEXT.into()),
        Error::Network(_) => ProviderError::Network(OFFLINE_TEXT.into()),
        Error::Parse(_) => {
            ProviderError::Other("YouTube Music respondió algo que no se pudo leer".into())
        }
        Error::Unplayable(_) => ProviderError::Other("esta canción no se puede reproducir".into()),
    }
}

impl Provider for YtMusicSource {
    fn info(&self) -> ProviderInfo {
        // The library, the likes and the history need the session: without it the UI hides them.
        let signed_in = self.signed_in();
        ProviderInfo {
            id: YTM_ID.into(),
            kind: YTM_KIND.into(),
            name: "YouTube Music".into(),
            capabilities: Capabilities {
                catalog: true,
                library: signed_in,
                stream: true,
                write: signed_in,
                radio: true,
                history: signed_in,
                ..Capabilities::default()
            },
        }
    }

    /// An anonymous client is connected too: the public catalog and the audio need no account.
    fn status(&self) -> ProviderStatus {
        if self.client.is_none() {
            ProviderStatus::Unavailable
        } else if self.session_rejected.load(Ordering::Relaxed) {
            ProviderStatus::Rejected
        } else {
            ProviderStatus::Connected
        }
    }

    fn home(&self) -> Result<Vec<Shelf>, ProviderError> {
        let shelves = self.call(|c| c.home())?;
        Ok(shelves
            .into_iter()
            .map(|shelf| Shelf {
                title: shelf.title,
                cards: shelf.items.into_iter().map(card_from_item).collect(),
            })
            .filter(|shelf| !shelf.cards.is_empty())
            .collect())
    }

    fn search(&self, query: &str) -> Result<SearchResults, ProviderError> {
        let results = self.call(|c| c.search(query))?;
        Ok(SearchResults {
            songs: results.songs.into_iter().map(track_from_song).collect(),
            albums: results.albums.into_iter().map(album_from_album).collect(),
            artists: results.artists.into_iter().map(artist_from_artist).collect(),
            playlists: results
                .playlists
                .into_iter()
                .map(playlist_from_playlist)
                .collect(),
        })
    }

    fn search_suggestions(&self, query: &str) -> Result<Vec<String>, ProviderError> {
        self.call(|c| c.search_suggestions(query))
    }

    fn album(&self, album_id: &str) -> Result<AlbumDetail, ProviderError> {
        let page = self.call(|c| c.album(album_id))?;
        let album = album_from_album(page.album);
        // The track list often comes without art: the album's cover is the right stand-in.
        let tracks = page
            .tracks
            .into_iter()
            .map(track_from_song)
            .map(|mut track| {
                if track.thumbnail.is_none() {
                    track.thumbnail = album.thumbnail.clone();
                }
                if track.album.is_none() {
                    track.album = Some(album.title.clone());
                    track.album_id = Some(album.id.clone());
                }
                track
            })
            .collect();
        Ok(AlbumDetail { album, tracks })
    }

    fn artist(&self, artist_id: &str) -> Result<ArtistDetail, ProviderError> {
        let page = self.call(|c| c.artist(artist_id))?;
        let artist = artist_from_artist(page.artist);
        let top_songs = page
            .top_songs
            .into_iter()
            .map(track_from_song)
            .map(|mut track| {
                if track.thumbnail.is_none() {
                    track.thumbnail = artist.thumbnail.clone();
                }
                track
            })
            .collect();
        Ok(ArtistDetail {
            artist,
            top_songs,
            albums: page.albums.into_iter().map(album_from_album).collect(),
        })
    }

    fn playlist(&self, playlist_id: &str) -> Result<Vec<Track>, ProviderError> {
        let songs = self.call(|c| c.playlist(playlist_id))?;
        Ok(songs.into_iter().map(track_from_song).collect())
    }

    fn up_next(&self, track_id: &str) -> Result<Vec<Track>, ProviderError> {
        let songs = self.call(|c| c.up_next(track_id))?;
        Ok(songs.into_iter().map(track_from_song).collect())
    }

    /// YouTube Music has one stream per song: `request.max` cannot lower it, and the format that
    /// comes back says what it really is.
    fn report_listen(&self, native_id: &str) -> Result<(), ProviderError> {
        self.call(|client| client.report_playback(native_id))
    }

    fn stream(&self, native_id: &str, _request: &StreamRequest) -> Result<StreamInfo, ProviderError> {
        let stream = self.call(|c| c.stream(native_id))?;
        Ok(stream_info(stream, Instant::now(), SystemTime::now()))
    }

    fn account(&self) -> Result<AccountInfo, ProviderError> {
        let account = self.call(|c| c.account())?;
        Ok(AccountInfo {
            name: account.name,
            handle: account.handle,
            photo: best_thumbnail(&account.photo),
        })
    }

    fn liked_songs(&self) -> Result<Vec<Track>, ProviderError> {
        let songs = self.call(|c| c.liked_songs())?;
        Ok(songs.into_iter().map(track_from_song).collect())
    }

    fn library_playlists(&self) -> Result<Vec<PlaylistCard>, ProviderError> {
        let playlists = self.call(|c| c.library_playlists())?;
        Ok(playlists.into_iter().map(playlist_from_playlist).collect())
    }

    fn library_albums(&self) -> Result<Vec<AlbumCard>, ProviderError> {
        let albums = self.call(|c| c.library_albums())?;
        Ok(albums.into_iter().map(album_from_album).collect())
    }

    fn library_artists(&self) -> Result<Vec<ArtistCard>, ProviderError> {
        let artists = self.call(|c| c.library_artists())?;
        Ok(artists.into_iter().map(artist_from_artist).collect())
    }

    fn history(&self) -> Result<Vec<Track>, ProviderError> {
        let songs = self.call(|c| c.history())?;
        Ok(songs.into_iter().map(track_from_song).collect())
    }

    fn set_liked(&self, native_id: &str, liked: bool) -> Result<(), ProviderError> {
        self.call(|c| c.set_liked(native_id, liked))
    }

    fn add_to_playlist(&self, playlist_id: &str, native_id: &str) -> Result<(), ProviderError> {
        self.call(|c| c.add_to_playlist(playlist_id, native_id))
    }

    fn create_playlist(&self, title: &str, native_id: &str) -> Result<String, ProviderError> {
        let ids = [native_id.to_string()];
        self.call(|c| c.create_playlist(title, &ids))
    }
}

/// The stream of the client as the audio engine and the resolver want it. `now` and `system_now`
/// are the same moment on the two clocks: the client counts expiry on a monotonic clock and the
/// provider contract on wall time.
fn stream_info(stream: play_ytmusic::Stream, now: Instant, system_now: SystemTime) -> StreamInfo {
    let bitrate = (stream.bitrate > 0).then_some(stream.bitrate);
    StreamInfo {
        format: stream_format(&stream.mime_type, bitrate),
        expires_at: Some(system_now + stream.expires_at.saturating_duration_since(now)),
        location: StreamLocation::Http {
            url: stream.url,
            headers: stream.headers,
            len: stream.content_length,
        },
        gain_db: stream.loudness_db.unwrap_or(0.),
        peak: None,
        mime: Some(stream.mime_type),
        bitrate,
    }
}

/// What a mime type like `audio/mp4; codecs="mp4a.40.2"` is. `None` when it is not one the
/// service is known to send: a guess would end up in a badge.
fn stream_format(mime: &str, bitrate_bps: Option<u32>) -> Option<StreamFormat> {
    let mime = mime.to_lowercase();
    let codec = if mime.contains("opus") {
        Codec::Opus
    } else if mime.contains("mp4a") || mime.contains("audio/mp4") {
        Codec::Aac
    } else {
        return None;
    };
    Some(StreamFormat {
        codec,
        bitrate_kbps: bitrate_bps.map(|bps| (bps + 500) / 1000),
        sample_rate: None,
        bit_depth: None,
    })
}

fn track_from_song(song: play_ytmusic::Song) -> Track {
    Track {
        id: song.video_id,
        title: song.title,
        artist: song
            .artists
            .iter()
            .map(|a| a.name.as_str())
            .collect::<Vec<_>>()
            .join(", "),
        album: song.album.as_ref().map(|a| a.title.clone()),
        album_id: song.album.as_ref().map(|a| a.id.clone()),
        duration: song.duration,
        thumbnail: best_thumbnail(&song.thumbnails),
        isrc: None,
        format: None,
    }
}

fn album_from_album(album: play_ytmusic::Album) -> AlbumCard {
    AlbumCard {
        id: album.browse_id,
        title: album.title,
        artist: album
            .artists
            .iter()
            .map(|a| a.name.as_str())
            .collect::<Vec<_>>()
            .join(", "),
        year: album.year,
        thumbnail: best_thumbnail(&album.thumbnails),
    }
}

fn artist_from_artist(artist: play_ytmusic::Artist) -> ArtistCard {
    ArtistCard {
        id: artist.browse_id,
        name: artist.name,
        thumbnail: best_thumbnail(&artist.thumbnails),
    }
}

fn playlist_from_playlist(playlist: play_ytmusic::Playlist) -> PlaylistCard {
    PlaylistCard {
        id: playlist.id,
        title: playlist.title,
        author: playlist.author,
        thumbnail: best_thumbnail(&playlist.thumbnails),
    }
}

fn card_from_item(item: play_ytmusic::Item) -> Card {
    match item {
        play_ytmusic::Item::Song(song) => Card::Song(track_from_song(song)),
        play_ytmusic::Item::Album(album) => Card::Album(album_from_album(album)),
        play_ytmusic::Item::Artist(artist) => Card::Artist(artist_from_artist(artist)),
        play_ytmusic::Item::Playlist(playlist) => Card::Playlist(playlist_from_playlist(playlist)),
    }
}

/// The biggest thumbnail that is still reasonable to decode, or the last one.
fn best_thumbnail(list: &[play_ytmusic::Thumbnail]) -> Option<String> {
    list.iter()
        .rfind(|t| (200..=640).contains(&t.width))
        .or_else(|| list.last())
        .map(|t| t.url.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn stream(mime: &str, bitrate: u32, expires_in: Duration, now: Instant) -> play_ytmusic::Stream {
        play_ytmusic::Stream {
            url: "https://cdn.example/audio?token=SECRET".into(),
            headers: vec![("User-Agent".into(), "x".into())],
            mime_type: mime.into(),
            bitrate,
            content_length: Some(4_000_000),
            duration: None,
            loudness_db: Some(-6.5),
            expires_at: now + expires_in,
        }
    }

    #[test]
    fn a_stream_keeps_where_the_bytes_are_and_what_they_are() {
        let (now, wall) = (Instant::now(), SystemTime::now());
        let info = stream_info(
            stream("audio/mp4; codecs=\"mp4a.40.2\"", 130_811, Duration::from_secs(21_000), now),
            now,
            wall,
        );
        match &info.location {
            StreamLocation::Http { url, headers, len } => {
                assert!(url.contains("token=SECRET"));
                assert_eq!(headers.len(), 1);
                assert_eq!(*len, Some(4_000_000));
            }
            other => panic!("not http: {other:?}"),
        }
        assert_eq!(info.gain_db, -6.5);
        assert_eq!(info.bitrate, Some(130_811));
        assert_eq!(info.format, Some(StreamFormat::lossy(Codec::Aac, 131)));
        assert_eq!(info.format.as_ref().unwrap().badge(), "AAC 131");
        // The expiry is kept, on wall time, instead of being thrown away.
        assert_eq!(info.expires_at, Some(wall + Duration::from_secs(21_000)));
    }

    #[test]
    fn opus_is_told_from_aac_and_unknown_mime_types_are_not_guessed() {
        let opus = stream_format("audio/webm; codecs=\"opus\"", Some(160_000)).unwrap();
        assert_eq!(opus.codec, Codec::Opus);
        assert_eq!(opus.bitrate_kbps, Some(160));
        assert_eq!(stream_format("audio/mp4", None).unwrap().bitrate_kbps, None);
        assert_eq!(stream_format("video/whatever", Some(1)), None);
        // A stream that says nothing about its bitrate has none, instead of zero.
        let (now, wall) = (Instant::now(), SystemTime::now());
        let info = stream_info(stream("audio/mp4", 0, Duration::from_secs(60), now), now, wall);
        assert_eq!(info.bitrate, None);
    }

    #[test]
    fn an_expiry_in_the_past_is_now_not_a_panic() {
        let now = Instant::now();
        let wall = SystemTime::now();
        let late = stream("audio/mp4", 128_000, Duration::ZERO, now);
        let later = now + Duration::from_secs(30);
        assert_eq!(stream_info(late, later, wall).expires_at, Some(wall));
    }

    #[test]
    fn client_errors_become_provider_errors_with_the_sentence_inside() {
        use play_ytmusic::Error;
        assert_eq!(map_error(Error::SignedOut), ProviderError::SignedOut);
        assert!(map_error(Error::SignedOut).is_signed_out());
        let limited = map_error(Error::RateLimited { retry_after: None });
        assert_eq!(limited, ProviderError::Unavailable(RATE_LIMITED_TEXT.into()));
        assert_eq!(map_error(Error::Blocked("HTTP 403".into())), ProviderError::Unavailable(BLOCKED_TEXT.into()));
        assert_eq!(map_error(Error::Timeout("read".into())), ProviderError::Network(TIMED_OUT_TEXT.into()));
        assert_eq!(map_error(Error::Network("dns".into())), ProviderError::Network(OFFLINE_TEXT.into()));
        // The technical text of the client never reaches the user.
        for error in [
            Error::Parse("secret detail".into()),
            Error::Unplayable("secret detail".into()),
            Error::Blocked("HTTP 403 secret detail".into()),
        ] {
            assert!(!map_error(error).to_string().contains("secret"));
        }
    }

    fn without_client(rejected: bool) -> YtMusicSource {
        let source = YtMusicSource::unavailable_for_tests();
        source.session_rejected.store(rejected, Ordering::Relaxed);
        source
    }

    #[test]
    fn a_client_that_did_not_start_is_unavailable_and_answers_in_spanish() {
        let source = without_client(false);
        assert_eq!(source.status(), ProviderStatus::Unavailable);
        assert!(!source.info().capabilities.library);
        let error = source.home().unwrap_err();
        assert_eq!(error, ProviderError::Other("no se pudo iniciar YouTube Music".into()));
    }

    #[test]
    fn the_provider_is_ytm_of_kind_ytmusic_and_hides_the_account_features_while_anonymous() {
        let info = without_client(false).info();
        assert_eq!((info.id.as_str(), info.kind.as_str(), info.name.as_str()), ("ytm", "ytmusic", "YouTube Music"));
        let caps = info.capabilities;
        assert!(caps.catalog && caps.stream && caps.radio);
        assert!(!caps.library && !caps.write && !caps.history && !caps.lyrics && !caps.isrc_lookup);
    }

    /// Manual probe of the signed-in library against the real account:
    /// `cargo test -p atic-play -- --ignored the_saved_session_reads_the_library --nocapture`.
    ///
    /// It only reads: it never likes, unlikes or edits a playlist, so it is safe to run against
    /// the user's own account.
    #[test]
    #[ignore = "hits the network and needs the session saved in the keyring"]
    fn the_saved_session_reads_the_library() {
        let session = play_account::load()
            .expect("the keyring could not be read")
            .expect("there is no saved session");
        let client = play_ytmusic::Client::with_cookies("es", "CL", &session.cookies)
            .expect("the cookies were rejected");
        assert!(client.is_signed_in());

        let account = client.account().expect("the account menu reads");
        println!("account: {} ({:?})", account.name, account.handle);
        assert!(!account.name.is_empty());

        let liked = client.liked_songs().expect("liked songs read");
        println!("liked: {}", liked.len());
        assert!(liked.iter().all(|song| !song.video_id.is_empty()));

        let playlists = client.library_playlists().expect("playlists read");
        println!("playlists: {}", playlists.len());
        assert!(playlists.iter().all(|playlist| !playlist.id.is_empty()));

        let albums = client.library_albums().expect("albums read");
        println!("albums: {}", albums.len());
        assert!(albums.iter().all(|album| !album.browse_id.is_empty()));

        let artists = client.library_artists().expect("artists read");
        println!("artists: {}", artists.len());
        assert!(
            artists.iter().all(|artist| artist.browse_id.starts_with("UC")),
            "a library artist is a channel, not something else the page holds"
        );
        assert!(artists.iter().all(|artist| !artist.name.trim().is_empty()));

        let history = client.history().expect("history reads");
        println!("history: {}", history.len());
        assert!(history.iter().all(|song| !song.video_id.is_empty()));
    }
}
