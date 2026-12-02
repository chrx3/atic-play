//! The contract every music provider implements.

use std::fmt;

use crate::error::ProviderError;
use crate::quality::StreamRequest;
use crate::stream::StreamInfo;
use crate::types::{AccountInfo, AlbumCard, AlbumDetail, ArtistCard, ArtistDetail, PlaylistCard, SearchResults, Shelf, Track};

/// What a provider can do. The UI hides what is `false` and [`resolve`](crate::resolve) skips
/// providers that cannot play or look songs up.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Capabilities {
    /// Home, search, albums, artists and playlists.
    pub catalog: bool,
    /// Liked songs, saved playlists/albums/artists.
    pub library: bool,
    /// Can give a playable stream.
    pub stream: bool,
    /// Can like songs and edit playlists.
    pub write: bool,
    pub lyrics: bool,
    /// Can find a song by its ISRC.
    pub isrc_lookup: bool,
    /// Can answer `up_next`.
    pub radio: bool,
    pub history: bool,
}

/// Who a provider is, for the settings and the sources list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderInfo {
    /// Id of this instance, e.g. `ytm` or `casa` (see [`crate::ids::is_valid_provider_id`]).
    /// Two Subsonic servers are two instances with different ids.
    pub id: String,
    /// The kind of service: `ytmusic`, `subsonic`, `jellyfin`, `local`…
    pub kind: String,
    /// Name for the UI.
    pub name: String,
    pub capabilities: Capabilities,
}

/// Whether a provider can be used right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderStatus {
    Connected,
    /// Needs an account and there is no session.
    SignedOut,
    /// There was a session and the service refused it.
    Rejected,
    /// Offline, or the server is down.
    Unavailable,
}

impl ProviderStatus {
    pub fn is_connected(self) -> bool {
        self == ProviderStatus::Connected
    }
}

impl fmt::Display for ProviderStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ProviderStatus::Connected => "Conectado",
            ProviderStatus::SignedOut => "Sin sesión",
            ProviderStatus::Rejected => "Sesión rechazada",
            ProviderStatus::Unavailable => "No disponible",
        })
    }
}

/// One source of music. Every call blocks, and the app calls them from a background thread.
///
/// Ids going in and out are NATIVE: the provider knows nothing about prefixes. Everything but
/// [`info`](Provider::info) answers [`ProviderError::Unsupported`] unless overridden, so a
/// provider only writes what it can do (and says so in its [`Capabilities`]).
pub trait Provider: Send + Sync + 'static {
    fn info(&self) -> ProviderInfo;

    fn status(&self) -> ProviderStatus {
        ProviderStatus::Connected
    }

    // ------------------------------------------------------------ catalog

    fn home(&self) -> Result<Vec<Shelf>, ProviderError> {
        Err(ProviderError::Unsupported)
    }

    fn search(&self, _query: &str) -> Result<SearchResults, ProviderError> {
        Err(ProviderError::Unsupported)
    }

    fn search_suggestions(&self, _query: &str) -> Result<Vec<String>, ProviderError> {
        Err(ProviderError::Unsupported)
    }

    fn album(&self, _album_id: &str) -> Result<AlbumDetail, ProviderError> {
        Err(ProviderError::Unsupported)
    }

    fn artist(&self, _artist_id: &str) -> Result<ArtistDetail, ProviderError> {
        Err(ProviderError::Unsupported)
    }

    fn playlist(&self, _playlist_id: &str) -> Result<Vec<Track>, ProviderError> {
        Err(ProviderError::Unsupported)
    }

    /// The radio that follows a song, starting with the song itself.
    fn up_next(&self, _track_id: &str) -> Result<Vec<Track>, ProviderError> {
        Err(ProviderError::Unsupported)
    }

    // ------------------------------------------------------------ playback

    /// A stream of `native_id` that is no better than `request.max`.
    fn stream(&self, _native_id: &str, _request: &StreamRequest) -> Result<StreamInfo, ProviderError> {
        Err(ProviderError::Unsupported)
    }

    /// The song with this ISRC, or `Ok(None)` when the provider answered and does not have it.
    fn find_by_isrc(&self, _isrc: &str) -> Result<Option<Track>, ProviderError> {
        Err(ProviderError::Unsupported)
    }

    /// Synced lyrics in LRC format; `NotFound` when there are none.
    fn lyrics_lrc(&self, _native_id: &str) -> Result<String, ProviderError> {
        Err(ProviderError::Unsupported)
    }

    /// Tells the service that the user started listening to `native_id`, so the history the
    /// service keeps and the recommendations it builds from it learn the song. Only for services
    /// with a history of their own (YouTube Music); `Unsupported` for the rest.
    fn report_listen(&self, _native_id: &str) -> Result<(), ProviderError> {
        Err(ProviderError::Unsupported)
    }

    // ------------------------------------------------------------ the account

    fn liked_songs(&self) -> Result<Vec<Track>, ProviderError> {
        Err(ProviderError::Unsupported)
    }

    fn library_playlists(&self) -> Result<Vec<PlaylistCard>, ProviderError> {
        Err(ProviderError::Unsupported)
    }

    fn library_albums(&self) -> Result<Vec<AlbumCard>, ProviderError> {
        Err(ProviderError::Unsupported)
    }

    fn library_artists(&self) -> Result<Vec<ArtistCard>, ProviderError> {
        Err(ProviderError::Unsupported)
    }

    /// The signed-in account, for providers that have one.
    fn account(&self) -> Result<AccountInfo, ProviderError> {
        Err(ProviderError::Unsupported)
    }

    /// What was played recently, newest first.
    fn history(&self) -> Result<Vec<Track>, ProviderError> {
        Err(ProviderError::Unsupported)
    }

    fn set_liked(&self, _native_id: &str, _liked: bool) -> Result<(), ProviderError> {
        Err(ProviderError::Unsupported)
    }

    fn add_to_playlist(&self, _playlist_id: &str, _native_id: &str) -> Result<(), ProviderError> {
        Err(ProviderError::Unsupported)
    }

    /// Creates a private playlist with `native_id` in it and answers its native id.
    fn create_playlist(&self, _title: &str, _native_id: &str) -> Result<String, ProviderError> {
        Err(ProviderError::Unsupported)
    }
}
