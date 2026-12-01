//! The public types: what is played, what is loved, how each service is configured.
//!
//! Secrets (tokens, API secrets, session keys) live in [`ListenBrainzConfig`] and
//! [`LastFmConfig`], whose `Debug` shows them redacted. Everything else is plain metadata.

use std::fmt;

/// A scrobble is registered when the track lasts at least this long.
pub const MIN_TRACK_MS: u64 = 30_000;
/// Four minutes in milliseconds: the "or four minutes" half of the scrobble rule.
pub const FOUR_MIN_MS: u64 = 240_000;
/// Scrobbles older than this are discarded instead of sent (14 days, in seconds).
pub const MAX_QUEUE_AGE_SECS: i64 = 14 * 24 * 3_600;
/// The most pending scrobbles kept per service; older ones are dropped first.
pub const MAX_QUEUE_PER_SERVICE: usize = 1_000;
/// Name shown in `additional_info` and `User-Agent` as the player.
pub const PLAYER_NAME: &str = "Atic Play";

/// One song, as both scrobbling services describe it.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TrackInfo {
    /// The song title.
    pub title: String,
    /// The artist name.
    pub artist: String,
    /// The album title, when it is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album: Option<String>,
    /// The length of the song, when it is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// The International Standard Recording Code, when it is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isrc: Option<String>,
    /// The MusicBrainz recording id, when it is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mbid: Option<String>,
}

impl TrackInfo {
    /// A track with just a title and an artist.
    pub fn new(title: impl Into<String>, artist: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            artist: artist.into(),
            album: None,
            duration_ms: None,
            isrc: None,
            mbid: None,
        }
    }

    /// Whether the services would accept this track: both names must have something.
    pub fn is_valid(&self) -> bool {
        !self.title.trim().is_empty() && !self.artist.trim().is_empty()
    }

    /// Identifies one play of one song, so repeats can be told apart from duplicates.
    pub fn fingerprint(&self) -> String {
        format!(
            "{}\0{}\0{}",
            self.title.trim().to_lowercase(),
            self.artist.trim().to_lowercase(),
            self.album.as_deref().unwrap_or_default().trim().to_lowercase()
        )
    }
}

/// Builds a [`TrackInfo`] from a provider-neutral track.
///
/// The recording MBID is not part of [`play_provider::Track`], so it is left empty.
pub fn track_info_from_provider(track: &play_provider::Track) -> TrackInfo {
    TrackInfo {
        title: track.title.clone(),
        artist: track.artist.clone(),
        album: track.album.clone().filter(|album| !album.is_empty()),
        duration_ms: track.duration.map(|length| length.as_millis().min(u128::from(u64::MAX)) as u64),
        isrc: track.isrc.clone().filter(|isrc| !isrc.is_empty()),
        mbid: None,
    }
}

/// A loved ("querida") song imported from a service, with when it was loved.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ImportedTrack {
    /// The song title.
    pub title: String,
    /// The artist name.
    pub artist: String,
    /// The album title, when the service said it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album: Option<String>,
    /// The length of the song, when the service said it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// The International Standard Recording Code, when the service said it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isrc: Option<String>,
    /// The MusicBrainz recording id, when the service said it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mbid: Option<String>,
    /// When the song was marked as loved (Unix seconds), when the service said it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loved_at: Option<i64>,
}

impl ImportedTrack {
    /// The same song as plain track metadata.
    pub fn as_track_info(&self) -> TrackInfo {
        TrackInfo {
            title: self.title.clone(),
            artist: self.artist.clone(),
            album: self.album.clone(),
            duration_ms: self.duration_ms,
            isrc: self.isrc.clone(),
            mbid: self.mbid.clone(),
        }
    }
}

/// How to talk to ListenBrainz. The app keeps the token in the keychain (see
/// `play_account::save_provider_secret`) and hands it over in memory.
#[derive(Clone, PartialEq, Eq)]
pub struct ListenBrainzConfig {
    /// The user token from `https://listenbrainz.org/profile/`.
    pub token: String,
    /// The ListenBrainz user name; needed to import loved songs.
    pub username: Option<String>,
    /// Sent as `User-Agent`, e.g. `atic-play/0.1.0 (contacto@example.org)`.
    pub user_agent: String,
    /// `false` (or `None` in [`ScrobbleConfig`]) disables the destination.
    pub enabled: bool,
}

impl ListenBrainzConfig {
    /// A configuration with a token and a `User-Agent` contact.
    pub fn new(token: impl Into<String>, user_agent: impl Into<String>) -> Self {
        Self {
            token: token.into(),
            username: None,
            user_agent: user_agent.into(),
            enabled: true,
        }
    }

    /// Whether this destination can be used.
    pub fn is_active(&self) -> bool {
        self.enabled && !self.token.trim().is_empty() && !self.user_agent.trim().is_empty()
    }
}

impl fmt::Debug for ListenBrainzConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ListenBrainzConfig")
            .field("token", &"<redacted>")
            .field("username", &self.username)
            .field("user_agent", &self.user_agent)
            .field("enabled", &self.enabled)
            .finish()
    }
}

/// How to talk to Last.fm. The API key and secret belong to the user (we ship none); the app
/// keeps them and the session key in the keychain and hands them over in memory.
#[derive(Clone, PartialEq, Eq)]
pub struct LastFmConfig {
    /// The API key of the user's own Last.fm application.
    pub api_key: String,
    /// The shared secret of the user's own Last.fm application.
    pub api_secret: String,
    /// The session key from `auth.getMobileSession`; `None` means "sign in again".
    pub session_key: Option<String>,
    /// The Last.fm user name; needed to import loved songs.
    pub username: Option<String>,
    /// `false` (or `None` in [`ScrobbleConfig`]) disables the destination.
    pub enabled: bool,
}

impl LastFmConfig {
    /// A configuration that still needs `auth.getMobileSession` (no session key yet).
    pub fn new(api_key: impl Into<String>, api_secret: impl Into<String>) -> Self {
        Self {
            api_key: api_key.into(),
            api_secret: api_secret.into(),
            session_key: None,
            username: None,
            enabled: true,
        }
    }

    /// Whether scrobbles can be sent (a session key is required).
    pub fn is_active(&self) -> bool {
        self.enabled
            && !self.api_key.trim().is_empty()
            && !self.api_secret.trim().is_empty()
            && self.session_key.as_deref().is_some_and(|key| !key.trim().is_empty())
    }
}

impl fmt::Debug for LastFmConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LastFmConfig")
            .field("api_key", &"<redacted>")
            .field("api_secret", &"<redacted>")
            .field("session_key", &self.session_key.as_ref().map(|_| "<redacted>"))
            .field("username", &self.username)
            .field("enabled", &self.enabled)
            .finish()
    }
}

/// Which destinations the scrobbler feeds. `None` (or `enabled: false`) disables one.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScrobbleConfig {
    /// ListenBrainz, when configured.
    pub listenbrainz: Option<ListenBrainzConfig>,
    /// Last.fm, when configured.
    pub lastfm: Option<LastFmConfig>,
}

/// What the UI shows for one destination.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DestinationState {
    /// The destination is not configured; nothing is sent or queued for it.
    #[default]
    Disabled,
    /// The last request worked.
    Connected,
    /// The credentials were rejected; the app must ask for a new login.
    NeedsLogin,
    /// The network or the service failed; queued scrobbles are retried later.
    Offline,
}

/// The state of both destinations, for the UI to show.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DestinationStatuses {
    /// The state of ListenBrainz.
    pub listenbrainz: DestinationState,
    /// The state of Last.fm.
    pub lastfm: DestinationState,
}

/// How many seconds of a song must be heard before it counts as a scrobble.
///
/// The standard rule: at least half the song, or four minutes, whichever comes *first*; songs
/// shorter than 30 seconds never count. With an unknown length there is nothing to take half
/// of, so the four-minute rule applies.
pub fn scrobble_threshold_secs(duration_ms: Option<u64>) -> Option<u64> {
    match duration_ms {
        None => Some(FOUR_MIN_MS / 1_000),
        Some(length) if length < MIN_TRACK_MS => None,
        Some(length) => Some((length / 1_000 / 2).min(FOUR_MIN_MS / 1_000)),
    }
}

/// Whether `played_secs` of listening is enough to scrobble a song of this length.
pub fn should_scrobble(duration_ms: Option<u64>, played_secs: u64) -> bool {
    match scrobble_threshold_secs(duration_ms) {
        None => false,
        Some(threshold) => played_secs >= threshold,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configs_hide_their_secrets() {
        let lb = ListenBrainzConfig {
            token: "token-hunter2".into(),
            username: Some("ana".into()),
            user_agent: "atic-play/0.1.0 (ana@example.org)".into(),
            enabled: true,
        };
        let shown = format!("{lb:?}");
        assert!(!shown.contains("hunter2"), "{shown}");
        assert!(shown.contains("ana"), "{shown}");

        let lfm = LastFmConfig {
            api_key: "key-hunter2".into(),
            api_secret: "secret-hunter2".into(),
            session_key: Some("session-hunter2".into()),
            username: Some("ana".into()),
            enabled: true,
        };
        let shown = format!("{lfm:?}");
        assert!(!shown.contains("hunter2"), "{shown}");
        assert!(shown.contains("ana"), "{shown}");
    }

    #[test]
    fn inactive_configs_are_not_used() {
        assert!(!ListenBrainzConfig::new("", "ua").is_active());
        assert!(!ListenBrainzConfig::new("t", "").is_active());
        let mut lb = ListenBrainzConfig::new("t", "ua");
        lb.enabled = false;
        assert!(!lb.is_active());

        let mut lfm = LastFmConfig::new("key", "secret");
        assert!(!lfm.is_active(), "no session key yet");
        lfm.session_key = Some("sk".into());
        assert!(lfm.is_active());
        lfm.session_key = Some("  ".into());
        assert!(!lfm.is_active());
    }

    #[test]
    fn short_songs_never_scrobble() {
        assert!(!should_scrobble(Some(29_999), 3600));
        assert!(!should_scrobble(Some(0), 3600));
    }

    #[test]
    fn half_the_song_or_four_minutes_whichever_comes_first() {
        // A 3-minute song: half (90 s) comes first.
        assert!(!should_scrobble(Some(180_000), 89));
        assert!(should_scrobble(Some(180_000), 90));
        // A 20-minute song: four minutes come first.
        assert!(!should_scrobble(Some(1_200_000), 239));
        assert!(should_scrobble(Some(1_200_000), 240));
        // Exactly 30 s: the threshold is 15 s.
        assert!(!should_scrobble(Some(30_000), 14));
        assert!(should_scrobble(Some(30_000), 15));
    }

    #[test]
    fn unknown_length_needs_four_minutes() {
        assert!(!should_scrobble(None, 239));
        assert!(should_scrobble(None, 240));
    }

    #[test]
    fn provider_tracks_become_track_info() {
        let track = play_provider::Track {
            title: "Canción".into(),
            artist: "Artista".into(),
            album: Some("Disco".into()),
            duration: Some(std::time::Duration::from_secs(200)),
            isrc: Some("US-ABC-12-34567".into()),
            ..Default::default()
        };
        let info = track_info_from_provider(&track);
        assert_eq!(info.title, "Canción");
        assert_eq!(info.duration_ms, Some(200_000));
        assert_eq!(info.isrc.as_deref(), Some("US-ABC-12-34567"));
        assert!(info.is_valid());
    }

    #[test]
    fn blank_names_are_not_valid() {
        assert!(!TrackInfo::new("", "Artista").is_valid());
        assert!(!TrackInfo::new("Título", "   ").is_valid());
    }
}
