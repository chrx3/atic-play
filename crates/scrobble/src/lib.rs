//! Scrobbling to ListenBrainz and Last.fm, plus importing loved songs.
//!
//! The app creates one [`Scrobbler`] with its [`ScrobbleConfig`] and a data directory, then
//! reports what plays:
//!
//! ```no_run
//! use std::path::PathBuf;
//! use play_scrobble::{ScrobbleConfig, Scrobbler, TrackInfo};
//!
//! let scrobbler = Scrobbler::start(ScrobbleConfig::default(), PathBuf::from("/tmp/atic"));
//! let track = TrackInfo::new("Canción", "Artista");
//! scrobbler.track_started(track.clone());
//! // …when the song ends, with how many seconds were heard:
//! scrobbler.track_finished(200);
//! ```
//!
//! What is not sent yet waits in `scrobble-queue.json` inside the data directory and is sent
//! when the next scrobbler opens it. [`Scrobbler::statuses`] tells the UI the state of each
//! destination ([`DestinationState`]).
//!
//! Tokens, API secrets and session keys live in [`ListenBrainzConfig`] and [`LastFmConfig`]
//! (whose `Debug` shows them redacted). The app keeps them in the keychain —
//! `play_account::save_provider_secret` / `load_provider_secret` — and hands them over in
//! memory; this crate never writes them to a file, a log or an error.
//!
//! Everything that touches the network is blocking: call it from a background thread (the
//! [`Scrobbler`] already does), never from the UI thread.

mod engine;
mod error;
mod lastfm;
mod listenbrainz;
mod queue;
mod retry;
mod types;

pub use engine::Scrobbler;
pub use error::{ScrobbleError, Service};
pub use lastfm::{LastFmClient, SessionInfo, sign as lastfm_sign};
pub use listenbrainz::ListenBrainzClient;
pub use queue::{Destination, QueueStore, QueuedScrobble};
pub use types::{
    DestinationState, DestinationStatuses, ImportedTrack, LastFmConfig, ListenBrainzConfig,
    ScrobbleConfig, TrackInfo, should_scrobble, track_info_from_provider,
};
