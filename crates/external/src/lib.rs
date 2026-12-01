//! Host for external provider adapters: third-party programs Atic Play launches as a
//! subprocess and talks to with JSON-RPC 2.0 over stdio.
//!
//! An adapter lives in `<adapters>/<provider-id>/provider.json` and is never executed by
//! discovery itself. Running one needs the user's explicit approval ([`ConsentStore`]): the
//! host remembers the sha256 of the executable and the approved permissions, and the approval
//! lapses when the executable changes. The host never sees the adapter's tokens: the adapter
//! keeps them in its own `ATIC_DATA_DIR` and only answers `auth.status` and a guided login.
//!
//! ```no_run
//! use std::path::Path;
//! use play_external::ExternalHost;
//!
//! let host = ExternalHost::new(
//!     Path::new("/Users/ana/Library/Application Support/atic-play/adapters"),
//!     Path::new("/Users/ana/Library/Application Support/atic-play/adapter-data"),
//!     Path::new("/Users/ana/Library/Application Support/atic-play/external-consent.json"),
//! );
//! for adapter in host.discover() {
//!     println!("{}: {:?}", adapter.manifest.provider_id, adapter.problem);
//! }
//! ```

mod consent;
mod error;
mod host;
mod install;
mod limits;
mod manifest;
mod process;
mod proto;
mod provider_impl;
mod sandbox;
mod supervisor;

pub mod check;

pub use consent::{ConsentRequest, ConsentStore, consent_request_of};
pub use error::{ExternalError, RpcError, provider_error_of};
pub use host::{DiscoveredAdapter, ExternalHost};
pub use install::InstalledAdapter;
pub use play_provider::ProviderError;
pub use limits::{
    API_VERSION, MAX_CARDS_PER_SHELF, MAX_MESSAGE_BYTES, MAX_SHELVES, MAX_TRACKS, MAX_URL_BYTES,
    STDERR_RING_BYTES, compatible, method, timeout_for,
};
pub use manifest::{AdapterManifest, MANIFEST_FILE, is_valid_adapter_id, resolve_entry, sha256_of};
pub use process::{AdapterConnection, AdapterEvent, StartedCall, connection_pid};
pub use sandbox::{SandboxMode, private_tmp_for, sandbox_available, sandbox_profile};
#[cfg(target_os = "macos")]
pub use sandbox::sandbox_wrap;
pub use proto::{
    AccountWire, AlbumDetailWire, AlbumWire, ArtistDetailWire, ArtistWire, AuthStatusWire, AuthStep,
    CardWire, FormatWire, Hello, Incoming, PermissionsInUse, PlaylistWire, SearchWire, ShelfWire,
    StreamSource, TrackWire, WireError, WireErrorData, album_card_of, artist_card_of,
    initialize_params, playlist_card_of, search_of, shelves_of, suggestions_of, track_of, tracks_of,
};
pub use provider_impl::ExternalProvider;
pub use supervisor::{MAX_CONSECUTIVE_FAILURES, SupervisedAdapter, SupervisorState, backoff_for};
