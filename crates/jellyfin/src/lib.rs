//! A Jellyfin server as a [`play_provider::Provider`].
//!
//! ```no_run
//! use play_jellyfin::{Auth, JellyfinConfig, JellyfinProvider};
//!
//! let config = JellyfinConfig::new("https://jellyfin.example.org", "ana", Auth::Password("secret".into()));
//! let provider = JellyfinProvider::new("casa", "Mi servidor", config)?;
//! let server = provider.connect()?; // checks the address and the login
//! # Ok::<(), play_jellyfin::ProviderError>(())
//! ```
//!
//! This crate stores nothing: the app keeps the secret (keychain) and passes it in memory.
//! Secrets never appear in `Debug`, logs or errors. Ids in and out are the server's own;
//! the `Hub` adds the `jellyfin:` style prefix.
//!
//! Playback always asks for the original file (`stream?static=true`) and checks that the server
//! answers byte ranges, because the audio engine seeks with them.
//!
//! Blocking (`ureq`): call it from a background thread.

mod client;
mod config;
mod convert;
mod model;
mod provider;

#[cfg(test)]
mod testutil;
#[cfg(test)]
mod tests;

pub use client::ServerInfo;
pub use config::{Auth, JellyfinConfig};
pub use play_provider::ProviderError;
pub use provider::JellyfinProvider;
