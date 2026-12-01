//! Import your own Spotify playlists and library into Atic Play, then play them elsewhere.
//!
//! The import is a user-initiated transfer of the user's own data into their local library,
//! not a live integration and not a Spotify player. Only the minimum for matching is kept
//! (titles, artists, album, length, ISRC, origin uri): no analytics, no profiles, and
//! [`model::forget_all`] (plus [`ImportedProvider::forget`]) wipes it on request.
//!
//! ## Spotify policy posture (read before wiring the UI)
//!
//! * The user registers **their own Spotify client ID** (a dashboard app in development mode:
//!   the owner's Premium account, up to 5 users). No client ID is distributed with Atic Play.
//! * Only read-only scopes are ever requested ([`pkce::READ_SCOPES`]); nothing is written back.
//! * The app opens the browser itself from [`pkce::authorize_url`]; this crate never does.
//! * Content is attributed back to Spotify (track URIs are kept in
//!   [`model::ImportedTrack::source_uri`]); it is never downloaded, re-served to others, or
//! * fed to machine learning. This mirrors Spotify's Developer Policy sections III.5
//!   (no circumvention of rights or access controls), III.9 (keep attribution and links) and
//!   II.5 (no transfer of data to third parties / ad networks): the data stays on the user's
//!   machine and only serves playback matching.
//!
//! ## Spotify data-package posture
//!
//! The "Download your data" ZIP has no documented file names or shapes, so [`takeout`] finds
//! `Playlist*.json` and `YourLibrary.json` by pattern and parses tolerantly. The `zip` crate
//! is not in the workspace lockfile and this crate adds no new third-party dependencies, so
//! the caller unzips first and passes the folder. That format carries no ISRCs; use
//! [`musicbrainz`] to complete them.
//!
//! Blocking (`ureq`): call it from a background thread.

pub mod error;
pub mod model;
pub mod musicbrainz;
pub mod pkce;
pub mod provider;
pub mod spotify;
pub mod takeout;

pub use error::ImportError;
pub use model::{
    FILE_NAME, FORMAT_VERSION, ImportSource, ImportedAlbum, ImportedArtist, ImportedLibrary, ImportedPlaylist,
    ImportedTrack, forget_all, load, now_secs, save,
};
pub use musicbrainz::{MusicBrainzClient, MusicBrainzConfig, Recording};
pub use pkce::{Tokens, authorize_url, challenge_s256, exchange_code, generate_state, generate_verifier, redirect_uri, refresh_tokens, wait_for_code, wait_for_code_on, AUTHORIZE_URL, CALLBACK_PATH, DEFAULT_TIMEOUT, READ_SCOPES, TOKEN_URL};
pub use provider::{ImportedProvider, DEFAULT_ID, KIND};
pub use spotify::{Progress, SpotifyClient, API_BASE, PAGE_LIMIT};
pub use takeout::import_dir;
