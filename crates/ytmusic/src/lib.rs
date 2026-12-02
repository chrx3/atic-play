//! A small YouTube Music client, written from scratch against the public web endpoints.
//!
//! Everything is blocking (`ureq`): call it from a background thread, never from the UI thread.
//! The public types below are the contract the app codes against; keep their names and fields.

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Map, Value};

mod auth;
mod http;
mod paging;
mod parse;
mod retry;

/// Errors the app can tell apart.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("network error: {0}")]
    Network(String),
    #[error("YouTube Music answered something we could not read: {0}")]
    Parse(String),
    #[error("this song cannot be played: {0}")]
    Unplayable(String),
    /// The call needed an account: there are no cookies, or they expired.
    #[error("the YouTube Music session is not signed in, or its cookies expired")]
    SignedOut,
    /// The request (or its answer) did not arrive in time, even after retrying reads.
    #[error("the request to YouTube Music timed out: {0}")]
    Timeout(String),
    /// HTTP 429. `retry_after` is the server's wait, when it gave one in whole seconds.
    #[error("YouTube Music is limiting requests right now; try again in a moment")]
    RateLimited { retry_after: Option<Duration> },
    /// An anonymous request was refused (HTTP 401/403): the network address is blocked, or
    /// YouTube wants a bot check. Signing in would not fix it, so this is not [`Error::SignedOut`].
    #[error(
        "YouTube Music refused the request ({0}); the network may be blocked or asking for a check"
    )]
    Blocked(String),
}

pub type Result<T> = std::result::Result<T, Error>;

/// One size of an image; lists are ordered from smallest to largest.
#[derive(Clone, Debug, PartialEq)]
pub struct Thumbnail {
    pub url: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ArtistRef {
    pub name: String,
    /// Browse id (`UC…`), when the artist has a page.
    pub id: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AlbumRef {
    pub title: String,
    /// Browse id (`MPREb_…`).
    pub id: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Song {
    pub video_id: String,
    pub title: String,
    pub artists: Vec<ArtistRef>,
    pub album: Option<AlbumRef>,
    pub duration: Option<Duration>,
    pub thumbnails: Vec<Thumbnail>,
    pub explicit: bool,
}

/// A song as it appears in a playlist, with the id of its slot in that list.
#[derive(Clone, Debug, PartialEq)]
pub struct PlaylistTrack {
    pub song: Song,
    /// Identifies this entry inside the playlist (the same video can be listed twice); the id
    /// [`Client::remove_from_playlist`] needs. `None` when the page did not carry one.
    pub set_video_id: Option<String>,
}

/// A playlist page: its header and its tracks.
#[derive(Clone, Debug, PartialEq)]
pub struct PlaylistDetail {
    /// Without the `VL` prefix.
    pub id: String,
    pub title: String,
    pub author: Option<String>,
    /// The track count the header states ("205 pistas"). Best effort: `None` when the header is
    /// in a language the parser does not know; `tracks.len()` is what was actually read.
    pub track_count: Option<u32>,
    pub thumbnails: Vec<Thumbnail>,
    pub tracks: Vec<PlaylistTrack>,
    /// True when the list was cut short (item or page limit, or a continuation that repeated).
    pub truncated: bool,
}

/// What a paged call read, and whether it stopped before the end of the list.
#[derive(Clone, Debug, PartialEq)]
pub struct Listing<T> {
    pub items: Vec<T>,
    /// True when the list has more than `items` holds.
    pub truncated: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Album {
    pub browse_id: String,
    pub title: String,
    pub artists: Vec<ArtistRef>,
    pub year: Option<u32>,
    pub thumbnails: Vec<Thumbnail>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Artist {
    pub browse_id: String,
    pub name: String,
    pub thumbnails: Vec<Thumbnail>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Playlist {
    /// Without the `VL` prefix.
    pub id: String,
    pub title: String,
    pub author: Option<String>,
    pub thumbnails: Vec<Thumbnail>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Item {
    Song(Song),
    Album(Album),
    Artist(Artist),
    Playlist(Playlist),
}

/// The signed-in YouTube Music account.
#[derive(Clone, Debug, PartialEq)]
pub struct Account {
    pub name: String,
    /// `@handle`, the email, or whatever byline the account menu sends.
    pub handle: Option<String>,
    pub photo: Vec<Thumbnail>,
}

/// A titled row of the home page ("Quick picks", "New releases"…).
#[derive(Clone, Debug, PartialEq)]
pub struct Shelf {
    pub title: String,
    pub items: Vec<Item>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AlbumPage {
    pub album: Album,
    pub tracks: Vec<Song>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ArtistPage {
    pub artist: Artist,
    pub top_songs: Vec<Song>,
    pub albums: Vec<Album>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SearchResults {
    pub songs: Vec<Song>,
    pub albums: Vec<Album>,
    pub artists: Vec<Artist>,
    pub playlists: Vec<Playlist>,
}

/// A playable audio stream: open `url` with these `headers`, in byte ranges.
///
/// `url` and `headers` carry tokens: `Debug` redacts them, so they never end up in a log.
#[derive(Clone)]
pub struct Stream {
    pub url: String,
    pub headers: Vec<(String, String)>,
    /// e.g. `audio/mp4; codecs="mp4a.40.2"`.
    pub mime_type: String,
    pub bitrate: u32,
    /// Total size in bytes, when known.
    pub content_length: Option<u64>,
    pub duration: Option<Duration>,
    /// Loudness relative to the reference, for volume normalization.
    pub loudness_db: Option<f32>,
    pub expires_at: Instant,
}

impl std::fmt::Debug for Stream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Stream")
            .field("url", &"<redacted>")
            .field("headers", &format_args!("<{} redacted>", self.headers.len()))
            .field("mime_type", &self.mime_type)
            .field("bitrate", &self.bitrate)
            .field("content_length", &self.content_length)
            .field("duration", &self.duration)
            .field("loudness_db", &self.loudness_db)
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// Shared client: holds the HTTP agent, the session id and the language. Cheap to clone.
#[derive(Clone)]
pub struct Client {
    http: Arc<http::Http>,
}

/// How many items one library list or playlist is allowed to page through.
const LIBRARY_LIMIT: usize = 5000;

/// Defensive cap on the pages of one list, whatever the item count says.
const MAX_PAGES: usize = 200;

impl Client {
    /// `language` like `"es"`, `region` like `"CL"`.
    ///
    /// Creates the anonymous session: it makes one request to get the `visitorData` YouTube
    /// Music needs. Empty values fall back to `"es"` / `"CL"`.
    pub fn new(language: &str, region: &str) -> Result<Self> {
        Ok(Self {
            http: Arc::new(http::Http::new(language, region, None)?),
        })
    }

    /// Same as [`Client::new`], signed in with these cookies (a `Cookie` header value).
    ///
    /// Empty cookies fall back to an anonymous client. Cookies without a `SAPISID`-like cookie
    /// cannot sign requests, so they are rejected with [`Error::SignedOut`].
    pub fn with_cookies(language: &str, region: &str, cookies: &str) -> Result<Self> {
        let auth = if cookies.trim().is_empty() {
            None
        } else {
            Some(auth::Auth::parse(cookies).ok_or(Error::SignedOut)?)
        };
        Ok(Self {
            http: Arc::new(http::Http::new(language, region, auth)?),
        })
    }

    /// True when the client was built with cookies. Calls may still return
    /// [`Error::SignedOut`] if they expired.
    pub fn is_signed_in(&self) -> bool {
        self.http.is_signed_in()
    }

    /// Name, handle and photo of the signed-in account.
    pub fn account(&self) -> Result<Account> {
        self.ensure_signed_in()?;
        let answer = self
            .http
            .post("account/account_menu", &http::WEB, Map::new())?;
        // The menu also comes back signed out, just without an account header. But an answer
        // without the menu at all is not "signed out": the page changed shape.
        if let Some(account) = parse::account(&answer) {
            return Ok(account);
        }
        if parse::has_account_menu(&answer) {
            return Err(Error::SignedOut);
        }
        Err(Error::Parse(
            "account/account_menu: the answer has no account menu".to_string(),
        ))
    }

    /// The songs marked "me gusta", newest first.
    pub fn liked_songs(&self) -> Result<Vec<Song>> {
        Ok(self.liked_songs_listing()?.items)
    }

    /// Like [`Client::liked_songs`], also telling whether the list was cut at the limit.
    pub fn liked_songs_listing(&self) -> Result<Listing<Song>> {
        self.library_listing("FEmusic_liked_videos", parse::songs_in_page, |song| {
            song.video_id.clone()
        })
    }

    /// The playlists saved in the account's library.
    pub fn library_playlists(&self) -> Result<Vec<Playlist>> {
        Ok(self.library_playlists_listing()?.items)
    }

    /// Like [`Client::library_playlists`], also telling whether the list was cut at the limit.
    pub fn library_playlists_listing(&self) -> Result<Listing<Playlist>> {
        self.library_listing(
            "FEmusic_liked_playlists",
            parse::playlists_in_page,
            |playlist| playlist.id.clone(),
        )
    }

    /// The albums saved in the account's library.
    pub fn library_albums(&self) -> Result<Vec<Album>> {
        Ok(self.library_albums_listing()?.items)
    }

    /// Like [`Client::library_albums`], also telling whether the list was cut at the limit.
    pub fn library_albums_listing(&self) -> Result<Listing<Album>> {
        self.library_listing("FEmusic_liked_albums", parse::albums_in_page, |album| {
            album.browse_id.clone()
        })
    }

    /// The artists of the account's library.
    ///
    /// YouTube Music has answered this page under more than one browse id over time
    /// (`FEmusic_library_corpus_track_artists` is the one `WEB_REMIX` uses today); the first one
    /// that answers with artists wins, so a renamed page does not empty the tab.
    pub fn library_artists(&self) -> Result<Vec<Artist>> {
        Ok(self.library_artists_listing()?.items)
    }

    /// Like [`Client::library_artists`], also telling whether the list was cut at the limit.
    pub fn library_artists_listing(&self) -> Result<Listing<Artist>> {
        const PAGES: [&str; 3] = [
            "FEmusic_library_corpus_artists",
            "FEmusic_library_corpus_track_artists",
            "FEmusic_library_artists",
        ];
        let mut listing = Listing {
            items: Vec::new(),
            truncated: false,
        };
        for browse_id in PAGES {
            listing = self.library_listing(browse_id, parse::artists_in_page, |artist| {
                artist.browse_id.clone()
            })?;
            if !listing.items.is_empty() {
                break;
            }
        }
        Ok(listing)
    }

    /// What the account played recently, newest first.
    pub fn history(&self) -> Result<Vec<Song>> {
        Ok(self.history_listing()?.items)
    }

    /// Like [`Client::history`], also telling whether the list was cut at the limit.
    pub fn history_listing(&self) -> Result<Listing<Song>> {
        self.library_listing("FEmusic_history", parse::songs_in_page, |song| {
            song.video_id.clone()
        })
    }

    /// Marks a song as liked (or removes the like).
    pub fn set_liked(&self, video_id: &str, liked: bool) -> Result<()> {
        self.ensure_signed_in()?;
        if video_id.trim().is_empty() {
            return Err(Error::Parse("set_liked needs a video id".to_string()));
        }
        let endpoint = if liked {
            "like/like"
        } else {
            "like/removelike"
        };
        let mut body = Map::new();
        body.insert("target".to_string(), target(video_id));
        self.http.post_write(endpoint, &http::WEB, body)?;
        Ok(())
    }

    /// Adds a song at the end of one of the account's playlists.
    pub fn add_to_playlist(&self, playlist_id: &str, video_id: &str) -> Result<()> {
        self.ensure_signed_in()?;
        let playlist_id = playlist_id.strip_prefix("VL").unwrap_or(playlist_id);
        if playlist_id.trim().is_empty() || video_id.trim().is_empty() {
            return Err(Error::Parse(
                "add_to_playlist needs a playlist id and a video id".to_string(),
            ));
        }

        let mut action = Map::new();
        action.insert("action".to_string(), Value::from("ACTION_ADD_VIDEO"));
        action.insert("addedVideoId".to_string(), Value::from(video_id));

        let mut body = Map::new();
        body.insert("playlistId".to_string(), Value::from(playlist_id));
        body.insert(
            "actions".to_string(),
            Value::Array(vec![Value::Object(action)]),
        );

        let answer = self
            .http
            .post_write("browse/edit_playlist", &http::WEB, body)?;
        parse::playlist_edit_status(&answer)
    }

    /// Creates a private playlist and returns its id (without the `VL` prefix).
    pub fn create_playlist(&self, title: &str, video_ids: &[String]) -> Result<String> {
        self.ensure_signed_in()?;
        let title = title.trim();
        if title.is_empty() {
            return Err(Error::Parse("a playlist needs a title".to_string()));
        }

        let mut body = Map::new();
        body.insert("title".to_string(), Value::from(title));
        body.insert("privacyStatus".to_string(), Value::from("PRIVATE"));
        body.insert(
            "videoIds".to_string(),
            Value::Array(
                video_ids
                    .iter()
                    .map(|id| Value::from(id.as_str()))
                    .collect(),
            ),
        );

        let answer = self.http.post_write("playlist/create", &http::WEB, body)?;
        parse::created_playlist_id(&answer)
    }

    /// Removes one entry of one of the account's playlists.
    ///
    /// `set_video_id` is [`PlaylistTrack::set_video_id`]: it picks the entry, so a video listed
    /// twice loses only the one asked for.
    ///
    /// UNVERIFIED against a real account. It mirrors [`Client::add_to_playlist`] with the
    /// opposite action (`ACTION_REMOVE_VIDEO`, `removedVideoId`, `setVideoId`). The slot id
    /// comes from observed playlist pages, but no anonymous answer shows the removal request
    /// itself, so the action name and the field names are inferred.
    pub fn remove_from_playlist(
        &self,
        playlist_id: &str,
        video_id: &str,
        set_video_id: &str,
    ) -> Result<()> {
        self.ensure_signed_in()?;
        let playlist_id = playlist_id.strip_prefix("VL").unwrap_or(playlist_id);
        if playlist_id.trim().is_empty()
            || video_id.trim().is_empty()
            || set_video_id.trim().is_empty()
        {
            return Err(Error::Parse(
                "remove_from_playlist needs a playlist id, a video id and a set video id"
                    .to_string(),
            ));
        }

        let mut action = Map::new();
        action.insert("action".to_string(), Value::from("ACTION_REMOVE_VIDEO"));
        action.insert("removedVideoId".to_string(), Value::from(video_id));
        action.insert("setVideoId".to_string(), Value::from(set_video_id));

        let mut body = Map::new();
        body.insert("playlistId".to_string(), Value::from(playlist_id));
        body.insert(
            "actions".to_string(),
            Value::Array(vec![Value::Object(action)]),
        );

        let answer = self
            .http
            .post_write("browse/edit_playlist", &http::WEB, body)?;
        parse::playlist_edit_status(&answer)
    }

    /// Deletes one of the account's playlists. This cannot be undone.
    ///
    /// UNVERIFIED against a real account. It mirrors [`Client::create_playlist`]: the endpoint
    /// name `playlist/delete` and the `playlistId` field are inferred, not observed.
    pub fn delete_playlist(&self, playlist_id: &str) -> Result<()> {
        self.ensure_signed_in()?;
        let playlist_id = playlist_id.strip_prefix("VL").unwrap_or(playlist_id);
        if playlist_id.trim().is_empty() {
            return Err(Error::Parse(
                "delete_playlist needs a playlist id".to_string(),
            ));
        }

        let mut body = Map::new();
        body.insert("playlistId".to_string(), Value::from(playlist_id));
        let answer = self.http.post_write("playlist/delete", &http::WEB, body)?;
        parse::playlist_edit_status(&answer)
    }

    /// Saves a playlist to the library, or removes it from there (not the same as deleting an
    /// own playlist).
    ///
    /// UNVERIFIED against a real account. It reuses the `like/like` / `like/removelike` pair of
    /// [`Client::set_liked`] with a `playlistId` target. Anonymous album pages show that pair
    /// (a `likeEndpoint` with `status` and a `playlistId` target) for albums; for plain
    /// playlists the page only offers a sign-in prompt, so this is an extrapolation.
    pub fn set_playlist_saved(&self, playlist_id: &str, saved: bool) -> Result<()> {
        self.ensure_signed_in()?;
        let playlist_id = playlist_id.strip_prefix("VL").unwrap_or(playlist_id);
        if playlist_id.trim().is_empty() {
            return Err(Error::Parse(
                "set_playlist_saved needs a playlist id".to_string(),
            ));
        }
        self.set_library_target("playlistId", playlist_id, saved)
    }

    /// Saves an album (by its `MPREb_…` browse id) to the library, or removes it.
    ///
    /// UNVERIFIED against a real account. The library refers to an album by its audio playlist
    /// (`OLAK5uy…`), which is read from the album page; the removal call
    /// (`likeEndpoint` with `INDIFFERENT` and that playlist as target) is visible in anonymous
    /// album pages, the save call is its inferred opposite.
    pub fn set_album_saved(&self, browse_id: &str, saved: bool) -> Result<()> {
        self.ensure_signed_in()?;
        if browse_id.trim().is_empty() {
            return Err(Error::Parse(
                "set_album_saved needs a browse id".to_string(),
            ));
        }

        let mut body = Map::new();
        body.insert("browseId".to_string(), Value::from(browse_id));
        let page = self.http.post("browse", &http::WEB, body)?;
        let playlist_id = parse::album_audio_playlist_id(&page).ok_or_else(|| {
            Error::Parse("the album page did not name its audio playlist".to_string())
        })?;
        self.set_library_target("playlistId", &playlist_id, saved)
    }

    /// Subscribes to an artist (by its `UC…` browse id, which is also its channel id) or
    /// unsubscribes.
    ///
    /// UNVERIFIED against a real account. Anonymous artist pages show a `subscribeEndpoint` and
    /// an `unsubscribeEndpoint` with a `channelIds` list, so the body is observed; the endpoint
    /// names (`subscription/subscribe`, `subscription/unsubscribe`) are inferred. The page's
    /// subscribe endpoint also carries a `params` string that is not sent here.
    pub fn set_artist_subscribed(&self, browse_id: &str, subscribed: bool) -> Result<()> {
        self.ensure_signed_in()?;
        if browse_id.trim().is_empty() {
            return Err(Error::Parse(
                "set_artist_subscribed needs an artist id".to_string(),
            ));
        }
        let endpoint = if subscribed {
            "subscription/subscribe"
        } else {
            "subscription/unsubscribe"
        };
        let mut body = Map::new();
        body.insert(
            "channelIds".to_string(),
            Value::Array(vec![Value::from(browse_id)]),
        );
        let answer = self.http.post_write(endpoint, &http::WEB, body)?;
        parse::playlist_edit_status(&answer)
    }

    /// `like/like` or `like/removelike` on a target other than a video.
    fn set_library_target(&self, field: &str, id: &str, saved: bool) -> Result<()> {
        let endpoint = if saved {
            "like/like"
        } else {
            "like/removelike"
        };
        let mut target = Map::new();
        target.insert(field.to_string(), Value::from(id));
        let mut body = Map::new();
        body.insert("target".to_string(), Value::Object(target));
        self.http.post_write(endpoint, &http::WEB, body)?;
        Ok(())
    }

    /// Walks a library browse id (and its continuations) up to [`LIBRARY_LIMIT`] items.
    fn library_listing<T>(
        &self,
        browse_id: &str,
        extract: impl Fn(&Value) -> Vec<T>,
        key: impl Fn(&T) -> String,
    ) -> Result<Listing<T>> {
        self.ensure_signed_in()?;
        paging::collect_pages(
            |token| {
                let mut body = Map::new();
                match token {
                    None => body.insert("browseId".to_string(), Value::from(browse_id)),
                    Some(token) => body.insert("continuation".to_string(), Value::from(token)),
                };
                self.http.post("browse", &http::WEB, body)
            },
            extract,
            key,
            parse::continuation,
            paging::Paging {
                limit: LIBRARY_LIMIT,
                max_pages: MAX_PAGES,
                detect_sign_in: true,
            },
        )
    }

    fn ensure_signed_in(&self) -> Result<()> {
        if self.is_signed_in() {
            Ok(())
        } else {
            Err(Error::SignedOut)
        }
    }

    pub fn search_suggestions(&self, input: &str) -> Result<Vec<String>> {
        if input.trim().is_empty() {
            return Ok(Vec::new());
        }
        let mut body = Map::new();
        body.insert("input".to_string(), Value::from(input));
        let answer = self
            .http
            .post("music/get_search_suggestions", &http::WEB, body)?;
        Ok(parse::suggestions(&answer))
    }

    pub fn search(&self, query: &str) -> Result<SearchResults> {
        let mut body = Map::new();
        body.insert("query".to_string(), Value::from(query));
        let answer = self.http.post("search", &http::WEB, body)?;
        Ok(parse::search_results(&answer))
    }

    pub fn home(&self) -> Result<Vec<Shelf>> {
        let mut body = Map::new();
        body.insert("browseId".to_string(), Value::from("FEmusic_home"));
        let answer = self.http.post("browse", &http::WEB, body)?;
        Ok(parse::home_shelves(&answer))
    }

    pub fn album(&self, browse_id: &str) -> Result<AlbumPage> {
        let mut body = Map::new();
        body.insert("browseId".to_string(), Value::from(browse_id));
        let answer = self.http.post("browse", &http::WEB, body)?;
        parse::album_page(&answer, browse_id)
    }

    pub fn artist(&self, browse_id: &str) -> Result<ArtistPage> {
        let mut body = Map::new();
        body.insert("browseId".to_string(), Value::from(browse_id));
        let answer = self.http.post("browse", &http::WEB, body)?;
        parse::artist_page(&answer, browse_id)
    }

    /// The songs of a playlist, following its continuations (up to a few thousand).
    ///
    /// A playlist can list the same video twice; both entries are returned. Use
    /// [`Client::playlist_detail`] for the header, the entry ids and the truncation flag.
    pub fn playlist(&self, playlist_id: &str) -> Result<Vec<Song>> {
        let (_, listing) = self.playlist_pages(playlist_id)?;
        Ok(listing.items.into_iter().map(|track| track.song).collect())
    }

    /// A playlist with its header (title, author, track count) and every track read, each with
    /// the id of its slot in the list.
    pub fn playlist_detail(&self, playlist_id: &str) -> Result<PlaylistDetail> {
        let (header, listing) = self.playlist_pages(playlist_id)?;
        let header =
            header.ok_or_else(|| Error::Parse("playlist page without a header".to_string()))?;
        Ok(PlaylistDetail {
            id: playlist_id
                .strip_prefix("VL")
                .unwrap_or(playlist_id)
                .to_string(),
            title: header.title,
            author: header.author,
            track_count: header.track_count,
            thumbnails: header.thumbnails,
            tracks: listing.items,
            truncated: listing.truncated,
        })
    }

    /// Reads a playlist page and the continuations of its track shelf.
    fn playlist_pages(
        &self,
        playlist_id: &str,
    ) -> Result<(Option<parse::PlaylistHeader>, Listing<PlaylistTrack>)> {
        let browse_id = if playlist_id.starts_with("VL") {
            playlist_id.to_string()
        } else {
            format!("VL{playlist_id}")
        };

        // The header lives on the first page only; keep it while the pages are walked.
        let mut header = None;
        let listing = paging::collect_pages(
            |token| {
                let mut body = Map::new();
                match token {
                    None => body.insert("browseId".to_string(), Value::from(browse_id.as_str())),
                    Some(token) => body.insert("continuation".to_string(), Value::from(token)),
                };
                let answer = self.http.post("browse", &http::WEB, body)?;
                if token.is_none() {
                    header = parse::playlist_header(&answer);
                }
                Ok(answer)
            },
            parse::playlist_tracks,
            |track| {
                track
                    .set_video_id
                    .clone()
                    .unwrap_or_else(|| track.song.video_id.clone())
            },
            parse::playlist_continuation,
            paging::Paging {
                limit: LIBRARY_LIMIT,
                max_pages: MAX_PAGES,
                detect_sign_in: false,
            },
        )?;
        Ok((header, listing))
    }

    /// The radio / "up next" queue that follows a song (the song itself comes first).
    pub fn up_next(&self, video_id: &str) -> Result<Vec<Song>> {
        // Asking for the song's radio (`RDAMVM<video>`) makes the server list the whole queue;
        // with only a `videoId` it sends just the current song.
        let radio = format!("RDAMVM{video_id}");
        let mut body = Map::new();
        body.insert("videoId".to_string(), Value::from(video_id));
        body.insert("playlistId".to_string(), Value::from(radio));
        let answer = self.http.post("next", &http::WEB, body)?;
        let songs = parse::queue_songs(&answer);
        if !songs.is_empty() {
            return Ok(songs);
        }

        let mut body = Map::new();
        body.insert("videoId".to_string(), Value::from(video_id));
        let answer = self.http.post("next", &http::WEB, body)?;
        Ok(parse::queue_songs(&answer))
    }

    /// Tells YouTube Music that the signed-in account listened to `video_id`, the way the web
    /// player does when a song starts: its history, and so «Vuelve a escucharlo» and the
    /// recommendations, learn it. Does nothing without a session.
    ///
    /// The tracking address comes from a `player` request of the signed-in web client (the audio
    /// clients are anonymous, so theirs would not be the account's) and is pinged once.
    pub fn report_playback(&self, video_id: &str) -> Result<()> {
        if !self.is_signed_in() {
            return Ok(());
        }
        let mut body = Map::new();
        body.insert("videoId".to_string(), Value::from(video_id));
        body.insert("contentCheckOk".to_string(), Value::from(true));
        body.insert("racyCheckOk".to_string(), Value::from(true));
        let answer = self.http.post("player", &http::WEB, body)?;
        let base = parse::playback_tracking_url(&answer)
            .ok_or_else(|| Error::Parse("el reproductor no trajo dirección de seguimiento".to_string()))?;
        self.http.get_signed(&parse::playback_ping_url(&base, &parse::random_cpn()))
    }

    /// The best audio stream the `play-audio` crate can decode (AAC in MP4 for now).
    pub fn stream(&self, video_id: &str) -> Result<Stream> {
        let mut last_reason = None;
        let mut last_network_error = None;

        for client in http::PLAYER_CLIENTS {
            let mut body = Map::new();
            body.insert("videoId".to_string(), Value::from(video_id));
            body.insert("contentCheckOk".to_string(), Value::from(true));
            body.insert("racyCheckOk".to_string(), Value::from(true));

            let answer = match self.http.post("player", &client, body) {
                Ok(answer) => answer,
                Err(err) => {
                    log::debug!("player with {} failed: {err}", client.name);
                    last_network_error = Some(err);
                    continue;
                }
            };

            match parse::stream_from_player(&answer, client.user_agent) {
                Ok(stream) => {
                    log::debug!(
                        "stream for {video_id} via {} ({}, {} kbps)",
                        client.name,
                        stream.mime_type,
                        stream.bitrate / 1000
                    );
                    return Ok(stream);
                }
                Err(reason) => {
                    log::debug!(
                        "player with {} cannot play {video_id}: {reason}",
                        client.name
                    );
                    last_reason = Some(reason);
                }
            }
        }

        match (last_reason, last_network_error) {
            (Some(reason), _) => Err(Error::Unplayable(reason)),
            (None, Some(err)) => Err(err),
            (None, None) => Err(Error::Unplayable(
                "no player client could be used".to_string(),
            )),
        }
    }
}

/// `{"videoId": …}`, the target of like/unlike calls.
fn target(video_id: &str) -> Value {
    let mut target = Map::new();
    target.insert("videoId".to_string(), Value::from(video_id));
    Value::Object(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_redacts_the_url_and_the_headers() {
        let stream = Stream {
            url: "https://rr1---sn-x.googlevideo.com/videoplayback?token=SECRET".to_string(),
            headers: vec![
                ("User-Agent".to_string(), "test-agent".to_string()),
                ("Cookie".to_string(), "SID=SUPER-SECRET".to_string()),
            ],
            mime_type: "audio/mp4".to_string(),
            bitrate: 137_000,
            content_length: Some(5_983_881),
            duration: Some(Duration::from_secs(370)),
            loudness_db: None,
            expires_at: Instant::now() + Duration::from_secs(3600),
        };
        let text = format!("{stream:?}");
        assert!(!text.contains("SECRET"), "{text}");
        assert!(!text.contains("googlevideo"), "{text}");
        assert!(!text.contains("Cookie"), "{text}");
        assert!(text.contains("<redacted>"), "{text}");
        assert!(text.contains("<2 redacted>"), "{text}");
        // The rest is still there for the logs.
        assert!(text.contains("audio/mp4"), "{text}");
    }
}
