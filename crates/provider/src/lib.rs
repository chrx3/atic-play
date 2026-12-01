//! Many music providers behind one interface.
//!
//! A provider is anything that can list and play songs: a streaming service, a Subsonic or
//! Jellyfin server, a folder of files. Importers (Spotify playlists…) only produce [`Track`]s
//! that the other providers then play, so they need no playback of their own.
//!
//! * [`Provider`] is the contract; everything it does not implement answers `Unsupported`.
//! * [`Hub`] holds the user's providers in order of preference and routes composite ids
//!   (`provider:native_id`, see [`ids`]) to their owner.
//! * [`resolve`] turns "play this song" into a stream: it finds the song in the right provider
//!   ([`matching`] decides what counts as the same song), respects the quality limits in
//!   [`prefs`], falls back when a provider fails and reuses work through [`cache`].
//!
//! Everything is blocking and `Send + Sync`: call it from a background thread. There is no
//! network code here; each provider brings its own.

pub mod cache;
pub mod error;
pub mod hub;
pub mod ids;
pub mod matching;
pub mod prefs;
pub mod provider;
pub mod quality;
pub mod resolve;
pub mod stream;
pub mod types;

#[cfg(any(test, feature = "testing"))]
pub mod testing;

pub use cache::{MatchCache, MatchKind, StreamCache};
pub use error::ProviderError;
pub use hub::{Hub, ProviderEntry};
pub use prefs::{AudioPrefs, Prefs, ProviderConfig, SelectionMode};
pub use provider::{Capabilities, Provider, ProviderInfo, ProviderStatus};
pub use quality::{Codec, Quality, StreamFormat, StreamRequest};
pub use resolve::{Candidate, ResolveCache, Resolved, plan, resolve};
pub use stream::{StreamInfo, StreamLocation};
pub use types::{
    AccountInfo, AlbumCard, AlbumDetail, ArtistCard, ArtistDetail, Card, PlaylistCard, SearchResults, Shelf,
    Track,
};
