//! The Google account of Atic Play.
//!
//! The session of the account lives in the keyring of the system (Windows Credential Manager,
//! Secret Service on Linux) and never in a file of ours. On macOS, where the Keychain asks for
//! its password again with every rebuild of an unsigned app, it goes to a private file instead
//! (`0600`, under the user's data directory). The library reads and writes it, and can open the
//! login window that signs in with Google.
//!
//! It does not touch a GUI: [`run_login`] launches `atic-play-login`, a program that lives next to
//! the app, and waits for its answer.
//!
//! Everything is blocking: call it from a background thread, never from the UI thread.
//!
//! When Google does not let the login window in, [`import_cookies`] is the way out: the user
//! pastes the cookies of a signed-in browser (a `Cookie:` header, a `cookies.txt` file or the JSON
//! of a cookie extension) and the same session is saved.
//!
//! The app has to be built with the whole workspace (`cargo build --workspace`), so the login
//! window lands next to it.

mod import;
mod login;
mod provider_secret;
#[cfg(not(target_os = "macos"))]
mod secret;
mod store;

pub mod cookies;

use std::path::PathBuf;
use std::time::SystemTime;

pub use cookies::Cookie;
pub use import::{import_cookies, import_cookies_with, parse_cookie_import};
pub use login::{LOGIN_TIMEOUT, LoginCancel, run_login_cancellable};
pub use provider_secret::{
    Secret, delete_provider_secret, load_provider_secret, save_provider_secret,
};
pub use store::{SERVICE, Store, USER};

/// The session of an account: the cookies that say who the user is.
///
/// `Debug` is written by hand: the cookies are a secret and must never end up in a log by
/// accident (`{:?}` of a `Session` shows them redacted).
#[derive(Clone, PartialEq, Eq)]
pub struct Session {
    /// The value of the `Cookie` header: `name=value; name=value`.
    pub cookies: String,
    /// When the session was saved.
    pub saved_at: SystemTime,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("cookies", &"<redacted>")
            .field("saved_at", &self.saved_at)
            .finish()
    }
}

/// The session saved in the keyring, if there is one.
pub fn load() -> anyhow::Result<Option<Session>> {
    Store::default().load()
}

/// Saves the session in the keyring.
///
/// The secret is cut in pieces when it does not fit in one keyring entry.
pub fn save(session: &Session) -> anyhow::Result<()> {
    Store::default().save(session)
}

/// Forgets the session.
pub fn clear() -> anyhow::Result<()> {
    Store::default().clear()
}

/// Where the login window keeps the data of its web view (its cookies and its cache).
///
/// It is a directory of our own so the web view does not mix with the ones of other programs.
pub fn webview_data_dir() -> PathBuf {
    let base = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
    } else if cfg!(target_os = "macos") {
        std::env::var_os("HOME").map(|home| {
            PathBuf::from(home)
                .join("Library")
                .join("Application Support")
        })
    } else {
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .map(|home| PathBuf::from(home).join(".local").join("share"))
            })
    };

    base.unwrap_or_else(std::env::temp_dir)
        .join("atic-play")
        .join("webview")
}

/// Forgets the session and deletes the data of the login window.
///
/// The secret goes first: if deleting the browser leftovers fails, the account is still signed
/// out (and the caller is told about the leftovers).
pub fn logout() -> anyhow::Result<()> {
    let mut failures = Vec::new();

    if let Err(err) = clear() {
        failures.push(format!("could not forget the session: {err:#}"));
    }

    let dir = webview_data_dir();
    if dir.exists()
        && let Err(err) = std::fs::remove_dir_all(&dir)
    {
        failures.push(format!("could not delete {}: {err}", dir.display()));
    }

    // macOS keeps the web view store outside our data directory (see the note in `bin`).
    #[cfg(target_os = "macos")]
    if let Err(err) = clear_macos_browser_leftovers() {
        failures.push(format!("could not delete the browser leftovers: {err:#}"));
    }

    if failures.is_empty() {
        Ok(())
    } else {
        Err(anyhow::anyhow!(failures.join("; ")))
    }
}

/// Deletes what WKWebView writes outside our data directory: its cookie storage, its web data
/// and its cache. The login window now runs incognito, so these are only the leftovers of older
/// versions; they hold a signed-in Google session and must not stay on disk.
#[cfg(target_os = "macos")]
pub fn clear_macos_browser_leftovers() -> anyhow::Result<()> {
    let Some(home) = std::env::var_os("HOME").filter(|home| !home.is_empty()) else {
        return Ok(());
    };
    let home = PathBuf::from(home);
    let files = [
        home.join("Library/HTTPStorages/atic-play-login.binarycookies"),
        home.join("Library/WebKit/atic-play-login"),
        home.join("Library/Caches/atic-play-login"),
    ];
    for path in files {
        let result = if path.is_dir() {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        match result {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(anyhow::anyhow!(
                    "could not delete {}: {err}",
                    path.display()
                ));
            }
        }
    }
    Ok(())
}

/// The path of the login window: it lives next to the app.
///
/// The app has to be built with the whole workspace, so this program is next to it.
pub fn login_binary_path() -> PathBuf {
    login::login_binary_path()
}

/// Opens the login window and waits for it, at most [`LOGIN_TIMEOUT`] (five minutes): after that
/// the window is closed and the error says so.
///
/// `Ok(None)` when the user closed the window without signing in. [`run_login_cancellable`] gives
/// a handle to close the window from another thread.
pub fn run_login() -> anyhow::Result<Option<Session>> {
    login::run_login()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_login_window_lives_next_to_the_app() {
        let path = login_binary_path();
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        assert!(
            name.starts_with("atic-play-login"),
            "unexpected name: {name}"
        );
        if cfg!(windows) {
            assert!(name.ends_with(".exe"), "unexpected name: {name}");
        }
    }

    #[test]
    fn the_web_view_data_is_ours() {
        let dir = webview_data_dir();
        assert!(
            dir.ends_with("webview"),
            "unexpected dir: {}",
            dir.display()
        );
        assert!(
            dir.parent().unwrap().ends_with("atic-play"),
            "unexpected dir: {}",
            dir.display()
        );
    }
}
