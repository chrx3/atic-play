//! A Subsonic / OpenSubsonic server (Navidrome, Airsonic…) as a [`play_provider::Provider`].
//!
//! ```no_run
//! use play_subsonic::{Auth, SubsonicConfig, SubsonicProvider};
//!
//! let config = SubsonicConfig::new("https://music.example.org", "ana", Auth::Password("secret".into()));
//! let provider = SubsonicProvider::new("casa", "Mi servidor", config)?;
//! let server = provider.connect()?; // checks the address and the login
//! # Ok::<(), play_subsonic::ProviderError>(())
//! ```
//!
//! This crate stores nothing: the app keeps the secret (keychain) and passes it in memory.
//! Secrets never appear in `Debug`, logs or errors. Ids in and out are the server's own;
//! the `Hub` adds the `subsonic:` style prefix.
//!
//! Playback always asks for the original file (`stream?format=raw`) and checks that the server
//! answers byte ranges, because the audio engine seeks with them.
//!
//! Blocking (`ureq`): call it from a background thread.

mod client;
mod config;
mod convert;
mod lrc;
mod md5;
mod model;
mod provider;

#[cfg(test)]
mod testutil;
#[cfg(test)]
mod tests;

pub use client::ServerInfo;
pub use config::{Auth, ReplayGainMode, SubsonicConfig};
pub use play_provider::ProviderError;
pub use provider::SubsonicProvider;
