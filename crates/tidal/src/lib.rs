//! Import your own Tidal playlists and library into Atic Play, then play them elsewhere.
//!
//! The import is a user-initiated transfer of the user's own data into their local library,
//! not a live integration and not a Tidal player. Only the minimum for matching is kept
//! (titles, artists, album, length, ISRC, origin uri): no analytics, no profiles, and the
//! "Desconectar y borrar" button (`play_import::forget_all` plus `ImportedProvider::forget`
//! plus deleting the keychain tokens) wipes it on request.
//!
//! ## Tidal developer posture (read before wiring the UI)
//!
//! * The user registers **their own Tidal client ID** in the developer portal
//!   (https://developer.tidal.com, an app in development mode). No client ID is
//!   distributed with Atic Play.
//! * Only read-only scopes are ever requested ([`auth::READ_SCOPES`]); nothing is written
//!   back, nothing is played, and no playback scopes are requested.
//! * Content is attributed back to Tidal (track URIs are kept in
//!   [`play_import::ImportedTrack::source_uri`]); it is never downloaded, re-served to
//!   others, or fed to machine learning. The data stays on the user's machine and only
//!   serves playback matching.
//! * The user is responsible for complying with the Tidal developer terms (v3.0,
//!   non-commercial use, approval required for certain uses; see `README.md`): Atic Play
//!   neither plays nor stores any Tidal audio.
//!
//! ## What this crate does not do
//!
//! No playback, no track manifests, no previews, no downloads: the official API exposes
//! media reads (`trackManifests`, `trackFiles`, downloads) only to higher access tiers,
//! and this import never asks for them. The resolver of `play-provider` pairs each
//! imported song with the user's other sources by ISRC or metadata.
//!
//! Blocking (`ureq`): call it from a background thread.

pub mod auth;
pub mod client;
pub mod import;

pub use auth::{
    Tokens, AUTHORIZE_URL, DEFAULT_TIMEOUT, READ_SCOPES, TOKEN_URL, authorize_url, challenge_s256,
    exchange_code, exchange_code_with, generate_state, generate_verifier, parse_callback_url, redirect_uri,
    refresh_tokens, refresh_tokens_with, wait_for_code, wait_for_code_on,
};
pub use client::{PlaylistItems, PlaylistMeta, Progress, Quality, TidalClient, API_BASE, has_atmos, parse_iso8601_duration,
    quality_from_tags, stage,
};
pub use import::{TrackMeta, import_library, lookup_isrc};
