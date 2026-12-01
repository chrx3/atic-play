//! Protocol limits, method names and timeouts.
//!
//! One JSON-RPC 2.0 message per line over stdio, UTF-8, no embedded newlines. `stderr` is
//! human logs only and is kept in a bounded ring for the «Ver registros» view.

use std::time::Duration;

/// Major and minor of the host side of the protocol.
pub const API_VERSION: &str = "1.0";
/// Largest single JSON-RPC line the host accepts.
pub const MAX_MESSAGE_BYTES: usize = 8 * 1024 * 1024;
/// Home page bounds.
pub const MAX_SHELVES: usize = 10;
pub const MAX_CARDS_PER_SHELF: usize = 100;
/// Largest track list in one answer (playlist, history, up-next…).
pub const MAX_TRACKS: usize = 500;
/// Largest url the host accepts from an adapter.
pub const MAX_URL_BYTES: usize = 2048;
/// How much of `stderr` is kept for the log view.
pub const STDERR_RING_BYTES: usize = 64 * 1024;
/// Largest suggestions answer.
pub const MAX_SUGGESTIONS: usize = 8;

/// Method names on the wire.
pub mod method {
    pub const INITIALIZE: &str = "initialize";
    pub const INITIALIZED: &str = "initialized";
    pub const CANCEL: &str = "$/cancelRequest";
    pub const AUTH_CHANGED: &str = "authChanged";
    pub const CATALOG_CHANGED: &str = "catalogChanged";
    pub const HOME: &str = "catalog.home";
    pub const SEARCH: &str = "catalog.search";
    pub const SUGGESTIONS: &str = "catalog.suggestions";
    pub const ALBUM: &str = "catalog.album";
    pub const ARTIST: &str = "catalog.artist";
    pub const PLAYLIST: &str = "catalog.playlist";
    pub const UP_NEXT: &str = "catalog.upNext";
    pub const LOOKUP_ISRC: &str = "catalog.lookupIsrc";
    pub const RESOLVE: &str = "audio.resolve";
    pub const LYRICS: &str = "lyrics.get";
    pub const LIKED: &str = "library.likedSongs";
    pub const LIB_PLAYLISTS: &str = "library.playlists";
    pub const LIB_ALBUMS: &str = "library.albums";
    pub const LIB_ARTISTS: &str = "library.artists";
    pub const HISTORY: &str = "history";
    pub const SET_LIKED: &str = "write.setLiked";
    pub const ADD_TO_PLAYLIST: &str = "write.addToPlaylist";
    pub const CREATE_PLAYLIST: &str = "write.createPlaylist";
    pub const ACCOUNT: &str = "account";
    pub const AUTH_STATUS: &str = "auth.status";
    pub const AUTH_START: &str = "auth.startLogin";
    pub const AUTH_FIELD: &str = "auth.submitField";
    pub const AUTH_LOGOUT: &str = "auth.logout";
}

/// How long a call may take before the host cancels it.
pub fn timeout_for(method: &str) -> Duration {
    match method {
        method::INITIALIZE => Duration::from_secs(5),
        method::RESOLVE => Duration::from_secs(10),
        method::SEARCH | method::SUGGESTIONS => Duration::from_secs(15),
        _ => Duration::from_secs(20),
    }
}

/// The major of `1.2`, `1.0`, `2.0`… `None` when it is not a version.
pub fn major_of(version: &str) -> Option<&str> {
    let major = version.split('.').next()?;
    (!major.is_empty() && major.bytes().all(|b| b.is_ascii_digit())).then_some(major)
}

/// Whether two `major.minor` versions may talk to each other.
pub fn compatible(host: &str, adapter: &str) -> bool {
    match (major_of(host), major_of(adapter)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeouts_follow_the_spec() {
        assert_eq!(timeout_for(method::INITIALIZE), Duration::from_secs(5));
        assert_eq!(timeout_for(method::RESOLVE), Duration::from_secs(10));
        assert_eq!(timeout_for(method::SEARCH), Duration::from_secs(15));
        assert_eq!(timeout_for(method::SUGGESTIONS), Duration::from_secs(15));
        assert_eq!(timeout_for(method::HOME), Duration::from_secs(20));
        assert_eq!(timeout_for("anything.else"), Duration::from_secs(20));
    }

    #[test]
    fn compatibility_is_by_major_only() {
        assert!(compatible("1.0", "1.7"));
        assert!(!compatible("1.0", "2.0"));
        assert!(!compatible("1.0", "nope"));
    }
}
