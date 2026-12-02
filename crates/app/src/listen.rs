//! What the app remembers about listening accounts and imports, as plain data.
//!
//! Everything here is pure: no network, no keyring, no window. The rules and the words for the
//! Spotify import (with the user's own client id) and for scrobbling to ListenBrainz and Last.fm
//! live here; the threads that use them are in [`crate::sources_ui`] and [`crate::model`].
//!
//! Secrets (tokens, client ids, API secrets, session keys) never reach this file: they travel in
//! [`SpotifySecret`] and [`LastFmSecret`], whose `Debug` shows them redacted, and are kept in the
//! keyring through `play_account::save_provider_secret` from a background thread.

use std::fmt;
use std::time::{Duration, SystemTime};

use play_provider::{MatchCache, Track, cache::Lookup};
use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------- listening preferences

/// What `settings.json › listen` keeps about the listening accounts. Never a secret: tokens, API
/// keys and session keys live in the keyring under `listenbrainz`, `lastfm` and `spotify`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ListenPrefs {
    /// Report finished songs to ListenBrainz when it has a token.
    pub listenbrainz_enabled: bool,
    /// The ListenBrainz user name, shown next to the state.
    pub listenbrainz_username: String,
    /// Report finished songs to Last.fm when it has a session key.
    pub lastfm_enabled: bool,
    /// The Last.fm user name, shown next to the state.
    pub lastfm_username: String,
    /// Tell the user's own server (Subsonic, Jellyfin) what is playing. On by default.
    #[serde(default = "default_true")]
    pub report_server: bool,
    /// Tell YouTube Music what is heard here, so its history and recommendations learn it. On
    /// by default; only does anything for a signed-in YouTube Music account.
    #[serde(default = "default_true")]
    pub report_ytmusic: bool,
}

impl Default for ListenPrefs {
    fn default() -> Self {
        Self {
            listenbrainz_enabled: false,
            listenbrainz_username: String::new(),
            lastfm_enabled: false,
            lastfm_username: String::new(),
            report_server: true,
            report_ytmusic: true,
        }
    }
}

fn default_true() -> bool {
    true
}

impl ListenPrefs {
    /// Reads the section tolerantly: a damaged field only loses itself, like the rest of the file.
    pub fn from_value(value: &serde_json::Value) -> Self {
        let mut prefs = Self::default();
        let Some(object) = value.as_object() else {
            return prefs;
        };
        let flag = |key: &str| object.get(key).and_then(serde_json::Value::as_bool);
        if let Some(enabled) = flag("listenbrainz_enabled") {
            prefs.listenbrainz_enabled = enabled;
        }
        if let Some(enabled) = flag("lastfm_enabled") {
            prefs.lastfm_enabled = enabled;
        }
        if let Some(report) = flag("report_server") {
            prefs.report_server = report;
        }
        if let Some(report) = flag("report_ytmusic") {
            prefs.report_ytmusic = report;
        }
        for (key, slot) in [
            ("listenbrainz_username", &mut prefs.listenbrainz_username),
            ("lastfm_username", &mut prefs.lastfm_username),
        ] {
            if let Some(name) = object.get(key).and_then(|name| name.as_str()) {
                *slot = name.trim().to_string();
            }
        }
        prefs
    }
}

// ---------------------------------------------------------------- secrets (memory only, never in the file)

/// What the keyring keeps under `spotify`: the user's own client id plus the tokens of the last
/// login. `Debug` never shows them; ask for them with the accessors.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpotifySecret {
    #[serde(default)]
    pub client_id: String,
    #[serde(default)]
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: String,
    /// Unix seconds when the access token stops working, 0 when unknown.
    #[serde(default)]
    pub expires_at: i64,
}

impl SpotifySecret {
    pub fn is_complete(&self) -> bool {
        !self.client_id.trim().is_empty() && !self.refresh_token.trim().is_empty()
    }

    /// Encodes the secret for the keyring. The caller saves it with `save_provider_secret`.
    pub fn encode(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    /// Reads what [`SpotifySecret::encode`] wrote. A damaged value is no login.
    pub fn decode(raw: &str) -> Option<Self> {
        serde_json::from_str(raw).ok().filter(|secret: &Self| secret.is_complete())
    }
}

/// What the keyring keeps under `tidal`: the user's own client id plus the tokens of the last
/// login. Same shape as [`SpotifySecret`]; `Debug` never shows them.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TidalSecret {
    #[serde(default)]
    pub client_id: String,
    #[serde(default)]
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: String,
    /// Unix seconds when the access token stops working, 0 when unknown.
    #[serde(default)]
    pub expires_at: i64,
}

impl TidalSecret {
    pub fn is_complete(&self) -> bool {
        !self.client_id.trim().is_empty() && !self.refresh_token.trim().is_empty()
    }

    /// Encodes the secret for the keyring. The caller saves it with `save_provider_secret`.
    pub fn encode(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    /// Reads what [`TidalSecret::encode`] wrote. A damaged value is no login.
    pub fn decode(raw: &str) -> Option<Self> {
        serde_json::from_str(raw).ok().filter(|secret: &Self| secret.is_complete())
    }
}

impl fmt::Debug for TidalSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TidalSecret")
            .field("client_id", &"<redacted>")
            .field("access_token", &"<redacted>")
            .field("refresh_token", &"<redacted>")
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

impl fmt::Debug for SpotifySecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SpotifySecret")
            .field("client_id", &"<redacted>")
            .field("access_token", &"<redacted>")
            .field("refresh_token", &"<redacted>")
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// What the keyring keeps under `lastfm`: the user's own API credentials and the session key.
/// The password is never kept: it only travels inside the `getMobileSession` call.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastFmSecret {
    #[serde(default)]
    pub api_key: String,
    #[serde(default)]
    pub api_secret: String,
    #[serde(default)]
    pub session_key: String,
}

impl LastFmSecret {
    /// Enough to ask for a session key (the user name travels with the password, not here).
    pub fn can_connect(&self) -> bool {
        !self.api_key.trim().is_empty() && !self.api_secret.trim().is_empty()
    }

    /// Enough to scrobble.
    pub fn is_complete(&self) -> bool {
        self.can_connect() && !self.session_key.trim().is_empty()
    }

    /// Encodes the secret for the keyring.
    pub fn encode(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    /// Reads what [`LastFmSecret::encode`] wrote. A damaged value is no login.
    pub fn decode(raw: &str) -> Option<Self> {
        serde_json::from_str(raw).ok()
    }
}

impl fmt::Debug for LastFmSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let session = if self.session_key.is_empty() { "<empty>" } else { "<redacted>" };
        f.debug_struct("LastFmSecret")
            .field("api_key", &"<redacted>")
            .field("api_secret", &"<redacted>")
            .field("session_key", &session)
            .finish()
    }
}

// ---------------------------------------------------------------- validation

/// The client id the user pasted, or why it cannot be used.
pub fn validate_client_id(raw: &str) -> Result<String, &'static str> {
    validate_service_client_id(raw, "Spotify")
}

/// The Tidal client id the user pasted, or why it cannot be used.
pub fn validate_tidal_client_id(raw: &str) -> Result<String, &'static str> {
    validate_service_client_id(raw, "Tidal")
}

fn validate_service_client_id(raw: &str, service: &str) -> Result<String, &'static str> {
    let id = raw.trim().to_string();
    if id.is_empty() {
        return Err(match service {
            "Tidal" => "Pega tu client ID de Tidal",
            _ => "Pega tu client ID de Spotify",
        });
    }
    if id.chars().count() > 128 || id.chars().any(char::is_whitespace) {
        return Err("Ese client ID no parece válido");
    }
    Ok(id)
}

/// A ListenBrainz token the user pasted, or why it cannot be used.
pub fn validate_token(raw: &str) -> Result<String, &'static str> {
    let token = raw.trim().to_string();
    if token.is_empty() {
        return Err("Pega tu token de ListenBrainz");
    }
    Ok(token)
}

/// What the Last.fm "Conectar" form needs: its own API key and secret plus the user and password
/// that are only used to ask for the session key.
pub struct LastFmLogin {
    pub api_key: String,
    pub api_secret: String,
    pub username: String,
    pub password: String,
}

impl fmt::Debug for LastFmLogin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LastFmLogin")
            .field("api_key", &"<redacted>")
            .field("api_secret", &"<redacted>")
            .field("username", &self.username)
            .field("password", &"<redacted>")
            .finish()
    }
}

/// Checks the Last.fm form. The password never reaches the file or a log; see the `Debug` above.
pub fn validate_lastfm(login: &LastFmLogin) -> Result<(), &'static str> {
    if login.api_key.trim().is_empty() || login.api_secret.trim().is_empty() {
        return Err("Escribe tu API key y tu API secret");
    }
    if login.username.trim().is_empty() {
        return Err("Escribe tu usuario de Last.fm");
    }
    if login.password.is_empty() {
        return Err("Escribe tu contraseña de Last.fm");
    }
    Ok(())
}

// ---------------------------------------------------------------- account states

/// What the Preferencias block shows for one listening account.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AccountState {
    /// Nothing configured: the account is off and there is nothing to send.
    #[default]
    Disabled,
    /// Configured and the last request worked.
    Connected,
    /// The service rejected the credentials: sign in again.
    NeedsLogin,
    /// The network or the service failed: finished songs wait in the queue.
    Offline,
    /// The service holds a pending queue but the app has not tried yet.
    Pending,
}

impl AccountState {
    /// From what the scrobbler says plus whether the account is even configured.
    pub fn of(service: play_scrobble::DestinationState, active: bool, queued: usize) -> Self {
        use play_scrobble::DestinationState;
        if !active {
            return AccountState::Disabled;
        }
        match service {
            DestinationState::Connected => AccountState::Connected,
            DestinationState::NeedsLogin => AccountState::NeedsLogin,
            DestinationState::Offline if queued > 0 => AccountState::Offline,
            DestinationState::Offline => AccountState::Pending,
            // On in the prefs but with no usable credentials yet: sign in again.
            DestinationState::Disabled => AccountState::NeedsLogin,
        }
    }

    /// The words under the account name, with how many songs wait when they do.
    pub fn text(self, queued: usize) -> String {
        let pending = |state: &str| {
            if queued > 0 {
                format!("{state} ({} en cola)", count_songs(queued))
            } else {
                state.to_string()
            }
        };
        match self {
            AccountState::Disabled => "Desactivado".into(),
            AccountState::Connected => pending("Conectado"),
            AccountState::NeedsLogin => "Falta iniciar sesión".into(),
            AccountState::Offline => pending("Sin conexión (se enviará después)"),
            AccountState::Pending => "En espera".into(),
        }
    }
}

// ---------------------------------------------------------------- import words

/// "12 playlists, 840 canciones, 35 sin ISRC, 2 playlists solo con metadatos": what the import
/// finished with, so the user knows what came and what still needs matching.
pub fn import_summary(playlists: usize, tracks: usize, without_isrc: usize, metadata_only: usize) -> String {
    let mut parts = vec![count_noun(playlists, "lista"), count_noun(tracks, "canción")];
    if without_isrc > 0 {
        parts.push(format!("{without_isrc} sin ISRC"));
    }
    if metadata_only > 0 {
        parts.push(format!("{} solo con metadatos", count_noun(metadata_only, "lista")));
    }
    parts.join(", ")
}

/// "1 canción", "2 canciones", "1 lista", "4 listas".
fn count_noun(count: usize, noun: &str) -> String {
    match (count, noun) {
        (1, noun) => format!("1 {noun}"),
        (count, "canción") => format!("{count} canciones"),
        (count, "lista") => format!("{count} listas"),
        (count, noun) => format!("{count} {noun}s"),
    }
}

/// "1 canción", "2 canciones", for the queue counts.
fn count_songs(count: usize) -> String {
    count_noun(count, "canción")
}

/// Counts the imported songs and how many lack an ISRC or share only metadata.
pub fn summarize_library(library: &play_import::ImportedLibrary) -> (usize, usize, usize, usize) {
    let playlists = library.playlists.len();
    let tracks = library.track_count();
    let without_isrc = library
        .liked
        .iter()
        .chain(library.playlists.iter().flat_map(|playlist| playlist.tracks.iter()))
        .filter(|track| track.isrc.as_deref().is_none_or(|isrc| isrc.trim().is_empty()))
        .count();
    let metadata_only = library.playlists.iter().filter(|playlist| playlist.metadata_only).count();
    (playlists, tracks, without_isrc, metadata_only)
}

/// The URI the user registers in their Spotify dashboard app, with the loopback port in it.
pub fn redirect_uri(port: u16) -> String {
    play_import::redirect_uri(port)
}

/// The list a loved-songs import joins inside "Importadas".
pub fn loved_list_name(service: &str) -> String {
    format!("Queridas ({service})")
}

// ---------------------------------------------------------------- unmatched songs

/// The tracks of an imported list with no known match in any of `targets`, for the "no
/// encontrada" mark. A track whose match was never tried (`Unknown`) is not listed: it may still
/// sound, and marking it would cry wolf.
pub fn unmatched_ids(tracks: &[Track], matches: &MatchCache, targets: &[String], now: SystemTime) -> Vec<String> {
    tracks
        .iter()
        .filter(|track| {
            !targets.is_empty()
                && targets.iter().all(|target| matches.lookup(&track.id, target, now) == Lookup::Missing)
        })
        .map(|track| track.id.clone())
        .collect()
}

// ---------------------------------------------------------------- play accounting

/// How many heard seconds a play accumulated, excluding pauses and seeks.
///
/// The model feeds the clock position while the song sounds (`sounding`) and freezes it on pause;
/// a jump bigger than a tick (`MAX_STEP_SECS`) is a seek and adds nothing. Pure, so the rule is
/// tested here and the model only wires the clock to it.
#[derive(Clone, Debug, Default)]
pub struct PlayWatch {
    heard_secs: f32,
    last_pos: Option<f32>,
}

/// A clock jump bigger than this is a seek, not listening.
pub const MAX_STEP_SECS: f32 = 2.0;

impl PlayWatch {
    /// Starts watching a new play.
    pub fn start(&mut self) {
        self.heard_secs = 0.;
        self.last_pos = None;
    }

    /// The clock moved to `position` while the song sounds. Pauses never reach this method: the
    /// caller only feeds it while the engine reports `Playing`.
    pub fn sounding(&mut self, position: f32) {
        if !position.is_finite() || position < 0. {
            return;
        }
        if let Some(last) = self.last_pos {
            let step = position - last;
            if (0. ..=MAX_STEP_SECS).contains(&step) {
                self.heard_secs += step;
            }
        }
        self.last_pos = Some(position);
    }

    /// Silence skipping jumped the clock over `skipped` of song time: it was heard, not sought.
    /// The caller diffs the engine counter per play and only feeds the delta.
    pub fn add_skipped(&mut self, skipped: Duration) {
        let secs = skipped.as_secs_f32();
        if secs.is_finite() && secs > 0. {
            self.heard_secs += secs;
        }
    }

    /// The song ended, was skipped or stopped: how many seconds counted.
    pub fn heard_secs(&self) -> u64 {
        self.heard_secs.max(0.) as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ------------------------------------------------------------ prefs

    #[test]
    fn listen_prefs_read_field_by_field() {
        let prefs = ListenPrefs::from_value(&serde_json::json!({
            "listenbrainz_enabled": true,
            "listenbrainz_username": " ana ",
            "report_server": false,
        }));
        assert!(prefs.listenbrainz_enabled);
        assert_eq!(prefs.listenbrainz_username, "ana");
        assert!(!prefs.lastfm_enabled);
        assert!(!prefs.report_server);
        // A damaged field only loses itself; the rest (and the default) survive.
        let prefs = ListenPrefs::from_value(&serde_json::json!({
            "listenbrainz_enabled": "sí",
            "report_server": true,
        }));
        assert!(!prefs.listenbrainz_enabled);
        assert!(prefs.report_server);
        assert_eq!(ListenPrefs::from_value(&serde_json::json!("roto")), ListenPrefs::default());
        assert!(ListenPrefs::default().report_server, "reporting to your own server is on by default");
        assert!(ListenPrefs::default().report_ytmusic, "telling YouTube Music is on by default");
        let prefs = ListenPrefs::from_value(&serde_json::json!({ "report_ytmusic": false }));
        assert!(!prefs.report_ytmusic);
    }

    #[test]
    fn no_secret_field_is_kept_in_the_prefs() {
        let json = serde_json::to_value(ListenPrefs::default()).unwrap();
        let text = serde_json::to_string(&json).unwrap().to_lowercase();
        for key in ["secret", "token", "password", "passwd", "api_key", "apikey", "session"] {
            assert!(!text.contains(&format!("\"{key}\"")), "{text}");
        }
    }

    // ------------------------------------------------------------ secrets

    #[test]
    fn spotify_secrets_encode_and_hide() {
        let secret = SpotifySecret {
            client_id: "client-hunter2".into(),
            access_token: "access-hunter2".into(),
            refresh_token: "refresh-hunter2".into(),
            expires_at: 1_700_000_000,
        };
        assert!(secret.is_complete());
        let back = SpotifySecret::decode(&secret.encode()).unwrap();
        assert_eq!(back, secret);
        let shown = format!("{secret:?}");
        assert!(!shown.contains("hunter2"), "{shown}");
        assert!(shown.contains("<redacted>"), "{shown}");
        assert!(SpotifySecret::decode("not json").is_none());
        assert!(SpotifySecret::decode(r#"{"client_id":"a"}"#).is_none(), "tokens are required");
        assert!(!SpotifySecret::default().is_complete());
    }

    #[test]
    fn tidal_secrets_encode_and_hide() {
        let secret = TidalSecret {
            client_id: "client-hunter2".into(),
            access_token: "access-hunter2".into(),
            refresh_token: "refresh-hunter2".into(),
            expires_at: 1_700_000_000,
        };
        assert!(secret.is_complete());
        let back = TidalSecret::decode(&secret.encode()).unwrap();
        assert_eq!(back, secret);
        let shown = format!("{secret:?}");
        assert!(!shown.contains("hunter2"), "{shown}");
        assert!(shown.contains("<redacted>"), "{shown}");
        assert!(TidalSecret::decode("not json").is_none());
        assert!(TidalSecret::decode(r#"{"client_id":"a"}"#).is_none(), "tokens are required");
        assert!(!TidalSecret::default().is_complete());
    }

    #[test]
    fn lastfm_secrets_keep_the_key_but_never_the_password() {
        let secret = LastFmSecret {
            api_key: "key-hunter2".into(),
            api_secret: "secret-hunter2".into(),
            session_key: "session-hunter2".into(),
        };
        assert!(secret.can_connect() && secret.is_complete());
        let back = LastFmSecret::decode(&secret.encode()).unwrap();
        assert_eq!(back, secret);
        let shown = format!("{secret:?} {secret:?}");
        assert!(!shown.contains("hunter2"), "{shown}");
        let login = LastFmLogin {
            api_key: "k".into(),
            api_secret: "s".into(),
            username: "ana".into(),
            password: "password-hunter2".into(),
        };
        assert!(!format!("{login:?}").contains("hunter2"));
        assert!(validate_lastfm(&login).is_ok());
    }

    // ------------------------------------------------------------ validation

    #[test]
    fn client_ids_tokens_and_logins_are_checked() {
        assert_eq!(validate_client_id("  abc123  ").unwrap(), "abc123");
        assert_eq!(validate_client_id(""), Err("Pega tu client ID de Spotify"));
        assert_eq!(validate_client_id("con espacios"), Err("Ese client ID no parece válido"));
        assert_eq!(validate_tidal_client_id("  abc123  ").unwrap(), "abc123");
        assert_eq!(validate_tidal_client_id(""), Err("Pega tu client ID de Tidal"));
        assert_eq!(validate_tidal_client_id("con espacios"), Err("Ese client ID no parece válido"));
        assert_eq!(validate_token(" tok "), Ok("tok".to_string()));
        assert_eq!(validate_token("  "), Err("Pega tu token de ListenBrainz"));
        let empty =
            LastFmLogin { api_key: "".into(), api_secret: "".into(), username: "".into(), password: "".into() };
        assert_eq!(validate_lastfm(&empty), Err("Escribe tu API key y tu API secret"));
        let no_pass = LastFmLogin { password: "".into(), ..empty_login() };
        assert_eq!(validate_lastfm(&no_pass), Err("Escribe tu contraseña de Last.fm"));
        assert!(validate_lastfm(&empty_login()).is_ok());
    }

    fn empty_login() -> LastFmLogin {
        LastFmLogin {
            api_key: "k".into(),
            api_secret: "s".into(),
            username: "ana".into(),
            password: "p".into(),
        }
    }

    // ------------------------------------------------------------ states

    #[test]
    fn account_states_read_in_spanish() {
        use play_scrobble::DestinationState;
        assert_eq!(AccountState::of(DestinationState::Disabled, false, 0), AccountState::Disabled);
        assert_eq!(AccountState::of(DestinationState::Disabled, true, 0), AccountState::NeedsLogin);
        assert_eq!(AccountState::of(DestinationState::Connected, true, 3), AccountState::Connected);
        assert_eq!(AccountState::of(DestinationState::NeedsLogin, true, 3), AccountState::NeedsLogin);
        assert_eq!(AccountState::of(DestinationState::Offline, true, 0), AccountState::Pending);
        assert_eq!(AccountState::of(DestinationState::Offline, true, 5), AccountState::Offline);
        assert_eq!(AccountState::Disabled.text(0), "Desactivado");
        assert_eq!(AccountState::Connected.text(0), "Conectado");
        assert_eq!(AccountState::Connected.text(2), "Conectado (2 canciones en cola)");
        assert_eq!(AccountState::NeedsLogin.text(9), "Falta iniciar sesión");
        assert_eq!(AccountState::Offline.text(1), "Sin conexión (se enviará después) (1 canción en cola)");
        assert_eq!(AccountState::Pending.text(0), "En espera");
    }

    // ------------------------------------------------------------ import words

    #[test]
    fn import_summaries_count_in_spanish() {
        assert_eq!(
            import_summary(12, 840, 35, 2),
            "12 listas, 840 canciones, 35 sin ISRC, 2 listas solo con metadatos"
        );
        assert_eq!(import_summary(1, 1, 0, 0), "1 lista, 1 canción");
        assert_eq!(loved_list_name("Last.fm"), "Queridas (Last.fm)");
        assert_eq!(loved_list_name("ListenBrainz"), "Queridas (ListenBrainz)");
        assert!(redirect_uri(51234).contains("127.0.0.1:51234/callback"));
    }

    #[test]
    fn a_library_summarizes_itself() {
        let library = play_import::ImportedLibrary {
            version: play_import::FORMAT_VERSION,
            source: play_import::ImportSource::SpotifyApi,
            imported_at: 1_700_000_000,
            playlists: vec![
                play_import::ImportedPlaylist {
                    id: "a".into(),
                    name: "A".into(),
                    snapshot_id: None,
                    metadata_only: false,
                    tracks: vec![track_with_isrc(true), track_with_isrc(false)],
                },
                play_import::ImportedPlaylist {
                    id: "b".into(),
                    name: "B".into(),
                    snapshot_id: None,
                    metadata_only: true,
                    tracks: Vec::new(),
                },
            ],
            liked: vec![track_with_isrc(false)],
            albums: Vec::new(),
            artists: Vec::new(),
        };
        assert_eq!(summarize_library(&library), (2, 3, 2, 1));
    }

    fn track_with_isrc(isrc: bool) -> play_import::ImportedTrack {
        play_import::ImportedTrack {
            title: "T".into(),
            artists: vec!["A".into()],
            album: None,
            duration_ms: None,
            isrc: isrc.then(|| "GBAYE0000001".into()),
            mbid: None,
            source_uri: None,
        }
    }

    // ------------------------------------------------------------ unmatched

    #[test]
    fn only_confirmed_misses_are_listed() {
        use play_provider::MatchKind;
        let now = SystemTime::now();
        let mut matches = MatchCache::default();
        matches.put_missing("imported:a", "casa", now);
        matches.put_missing("imported:a", "nube", now);
        matches.put_missing("imported:b", "casa", now);
        matches.put_found("imported:c", "casa", "s1", MatchKind::Isrc);
        let tracks = ["imported:a", "imported:b", "imported:c", "imported:d"]
            .iter()
            .map(|id| Track {
                id: id.to_string(),
                title: "T".into(),
                artist: "A".into(),
                ..Default::default()
            })
            .collect::<Vec<_>>();
        let targets = ["casa".to_string(), "nube".to_string()];
        // `a` missed everywhere, `b` only missed in one place, `c` was found, `d` was never
        // tried: only `a` is listed.
        assert_eq!(unmatched_ids(&tracks, &matches, &targets, now), ["imported:a"]);
        assert!(unmatched_ids(&tracks, &matches, &[], now).is_empty(), "nowhere to look");
    }

    // ------------------------------------------------------------ play accounting

    #[test]
    fn heard_seconds_exclude_pauses_and_seeks() {
        let mut watch = PlayWatch::default();
        watch.start();
        // A continuous stretch counts.
        watch.sounding(0.0);
        watch.sounding(0.5);
        watch.sounding(1.5);
        assert_eq!(watch.heard_secs(), 1);
        // A seek forward adds nothing, and counting resumes from the new spot.
        watch.sounding(120.0);
        watch.sounding(120.5);
        assert_eq!(watch.heard_secs(), 2);
        // A seek backwards adds nothing either.
        watch.sounding(10.0);
        watch.sounding(10.5);
        assert_eq!(watch.heard_secs(), 2);
        // Garbage never counts.
        watch.sounding(f32::NAN);
        watch.sounding(-3.0);
        assert_eq!(watch.heard_secs(), 2);
    }

    #[test]
    fn a_new_play_starts_from_zero() {
        let mut watch = PlayWatch::default();
        watch.start();
        watch.sounding(100.0);
        watch.sounding(140.0);
        assert_eq!(watch.heard_secs(), 0, "a jump is a seek, not listening");
        watch.start();
        watch.sounding(0.0);
        watch.sounding(30.0);
        assert_eq!(watch.heard_secs(), 0, "a step bigger than a tick is a seek");
        watch.sounding(30.5);
        watch.sounding(31.0);
        assert_eq!(watch.heard_secs(), 1);
    }

    #[test]
    fn skipped_silence_counts_as_heard_not_as_a_seek() {
        use std::time::Duration;
        let mut watch = PlayWatch::default();
        watch.start();
        // Half a second of audio, then the engine jumps over five seconds of silence.
        watch.sounding(0.0);
        watch.sounding(0.5);
        watch.sounding(5.5);
        assert_eq!(watch.heard_secs(), 0, "the jump alone is a seek");
        watch.add_skipped(Duration::from_secs(5));
        assert_eq!(watch.heard_secs(), 5);
        // More audio keeps counting on top, and garbage never counts.
        watch.sounding(6.0);
        watch.add_skipped(Duration::ZERO);
        assert_eq!(watch.heard_secs(), 6);
    }
}
