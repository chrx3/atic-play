//! Where the session of the account is kept.
//!
//! Windows and Linux use the keyring of the system (Credential Manager, Secret Service). The
//! macOS Keychain ties every item to the code identity that wrote it, and an unsigned or ad-hoc
//! signed build changes identity with every rebuild (and the login window is another program):
//! the system then asks for the keychain password again and again. So on macOS the session goes
//! to a small file under the user's data directory, readable only by the user (`0600`): the same
//! treatment a browser gives its own cookies.
//!
//! In the keyring, the entry with the session is a small index that says how many pieces the
//! secret has and when it was saved; the secret itself goes in the pieces `youtube-music#1`,
//! `youtube-music#2`… because the Windows Credential Manager does not take more than about
//! 2.5 KB per secret.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, anyhow, bail};
use serde::{Deserialize, Serialize};

use crate::Session;

#[cfg(not(target_os = "macos"))]
use keyring::v1::{Entry, Error as KeyringError};

#[cfg(not(target_os = "macos"))]
use crate::secret;

/// The name of the service every credential of Atic Play lives under (the keyring), and the start
/// of the file name on macOS.
pub const SERVICE: &str = "atic-play";

/// The name of the credential with the session.
pub const USER: &str = "youtube-music";

/// How many pieces we look for when we clean the leftovers of a broken session.
#[cfg(any(test, not(target_os = "macos")))]
const MAX_PARTS: usize = 32;

/// The version of the format of the session.
const FORMAT_VERSION: u32 = 1;

/// What the keyring entry with the session holds.
#[cfg(not(target_os = "macos"))]
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Index {
    version: u32,
    /// How many pieces the secret has.
    parts: usize,
    /// When the session was saved, in seconds since the epoch.
    saved_at: u64,
}

/// What the file with the session holds on macOS.
#[cfg(target_os = "macos")]
#[derive(Clone, Serialize, Deserialize)]
struct FileSession {
    version: u32,
    saved_at: u64,
    cookies: String,
}

/// The session of an account, in one keyring service (or one file, on macOS).
#[derive(Clone, Debug)]
pub struct Store {
    service: String,
    user: String,
    /// Directory that replaces the real data directory (tests only, macOS file store).
    #[cfg(target_os = "macos")]
    dir: Option<std::path::PathBuf>,
}

impl Default for Store {
    fn default() -> Self {
        Self::new(SERVICE, USER)
    }
}

impl Store {
    /// A store with another service and user name (the tests use one of their own).
    pub fn new(service: impl Into<String>, user: impl Into<String>) -> Self {
        Self {
            service: service.into(),
            user: user.into(),
            #[cfg(target_os = "macos")]
            dir: None,
        }
    }

    /// A store under the default service whose file lives in `dir` instead of the user's data
    /// directory, named after `user` as usual. It lets tests run without touching real files.
    #[cfg(target_os = "macos")]
    pub fn file_in(dir: impl Into<std::path::PathBuf>, user: impl Into<String>) -> Self {
        Self {
            dir: Some(dir.into()),
            ..Self::new(SERVICE, user)
        }
    }

    /// The session saved earlier, if there is one.
    pub fn load(&self) -> anyhow::Result<Option<Session>> {
        #[cfg(target_os = "macos")]
        {
            load_file(&self.path()?)
        }
        #[cfg(not(target_os = "macos"))]
        {
            self.load_keyring()
        }
    }

    /// Saves the session.
    pub fn save(&self, session: &Session) -> anyhow::Result<()> {
        if session.cookies.trim().is_empty() {
            bail!("the session has no cookies");
        }

        #[cfg(target_os = "macos")]
        {
            save_file(&self.path()?, session)
        }
        #[cfg(not(target_os = "macos"))]
        {
            self.save_keyring(session)
        }
    }

    /// Forgets the session.
    pub fn clear(&self) -> anyhow::Result<()> {
        #[cfg(target_os = "macos")]
        {
            clear_file(&self.path()?)
        }
        #[cfg(not(target_os = "macos"))]
        {
            self.clear_keyring()
        }
    }

    /// Where the session file lives on macOS.
    #[cfg(target_os = "macos")]
    fn path(&self) -> anyhow::Result<std::path::PathBuf> {
        let name = format!(
            "{}-{}.json",
            file_part(&self.service),
            file_part(&self.user)
        );
        if let Some(dir) = &self.dir {
            return Ok(dir.join(name));
        }
        let home = std::env::var_os("HOME")
            .filter(|home| !home.is_empty())
            .ok_or_else(|| anyhow!("HOME is not set: there is no place for the session"))?;
        Ok(std::path::PathBuf::from(home)
            .join("Library")
            .join("Application Support")
            .join("atic-play")
            .join(name))
    }

    /// The session saved in the keyring, if there is one.
    #[cfg(not(target_os = "macos"))]
    fn load_keyring(&self) -> anyhow::Result<Option<Session>> {
        let Some(index) = self.read_index()? else {
            return Ok(None);
        };

        let mut pieces = Vec::with_capacity(index.parts);
        for number in 1..=index.parts {
            let piece = self
                .entry(&self.part_user(number))?
                .get_password()
                .with_context(|| {
                    format!(
                        "the session in the keyring is not complete (piece {number} is missing)"
                    )
                })?;
            pieces.push(piece);
        }

        Ok(Some(Session {
            cookies: secret::join(&pieces),
            saved_at: UNIX_EPOCH + Duration::from_secs(index.saved_at),
        }))
    }

    /// Saves the session in the keyring.
    #[cfg(not(target_os = "macos"))]
    fn save_keyring(&self, session: &Session) -> anyhow::Result<()> {
        let parts = secret::split(&session.cookies, secret::MAX_PART_LEN);
        if parts.is_empty() {
            bail!("the session has no cookies");
        }

        // The pieces first and the index at the end: if a piece fails we keep the old session.
        for (number, part) in parts.iter().enumerate() {
            self.entry(&self.part_user(number + 1))?
                .set_password(part)
                .context("could not write the session in the keyring")?;
        }

        let index = Index {
            version: FORMAT_VERSION,
            parts: parts.len(),
            saved_at: to_unix_seconds(session.saved_at),
        };
        let record =
            serde_json::to_string(&index).context("could not write the session in the keyring")?;
        self.entry(&self.user)?
            .set_password(&record)
            .context("could not write the session in the keyring")?;

        // The pieces the new session does not need anymore: the index may say fewer than the
        // broken session left behind, so the whole tail is swept.
        let mut delete = |piece: &str| {
            self.entry(piece)?
                .delete_credential()
                .map(|()| true)
                .or_else(|err| match err {
                    KeyringError::NoEntry => Ok(false),
                    err => Err(anyhow!("could not write the session in the keyring: {err}")),
                })
        };
        sweep_pieces(parts.len() + 1, &self.user, &mut delete)?;

        Ok(())
    }

    /// Forgets the session in the keyring.
    #[cfg(not(target_os = "macos"))]
    fn clear_keyring(&self) -> anyhow::Result<()> {
        match self.entry(&self.user)?.delete_credential() {
            Ok(()) => {}
            Err(KeyringError::NoEntry) => {}
            Err(err) => return Err(anyhow!("could not forget the session: {err}")),
        }

        // The pieces of the session, and the ones a broken session may have left behind: the
        // index may be missing or damaged, so the whole range is swept.
        let mut delete = |piece: &str| {
            self.entry(piece)?
                .delete_credential()
                .map(|()| true)
                .or_else(|err| match err {
                    KeyringError::NoEntry => Ok(false),
                    err => Err(anyhow!("could not forget the session: {err}")),
                })
        };
        sweep_pieces(1, &self.user, &mut delete)
    }

    /// The index of the session: how many pieces it has and when it was saved.
    #[cfg(not(target_os = "macos"))]
    fn read_index(&self) -> anyhow::Result<Option<Index>> {
        let raw = match self.entry(&self.user)?.get_password() {
            Ok(raw) => raw,
            Err(KeyringError::NoEntry) => return Ok(None),
            Err(err) => {
                return Err(anyhow!(
                    "could not read the session from the keyring: {err}"
                ));
            }
        };

        let index: Index =
            serde_json::from_str(&raw).context("the session in the keyring is damaged")?;
        Ok(Some(index))
    }

    /// The name of the credential with a piece of the secret.
    #[cfg(not(target_os = "macos"))]
    fn part_user(&self, number: usize) -> String {
        format!("{}#{number}", self.user)
    }

    /// One credential of the keyring.
    #[cfg(not(target_os = "macos"))]
    fn entry(&self, user: &str) -> anyhow::Result<Entry> {
        Entry::new(&self.service, user)
            .map_err(|err| anyhow!("the keyring of the system is not available: {err}"))
    }
}

/// Deletes the piece credentials from `start` up to [`MAX_PARTS`], tolerating the ones that
/// are not there. `delete` removes one piece and tells whether something was there; any other
/// failure aborts the sweep.
///
/// The whole range is always swept: when the index is missing or damaged, the pieces of a
/// half-written session would otherwise stay behind as orphans. Splitting the range from the
/// keyring itself lets the tests below run with a fake.
#[cfg(any(test, not(target_os = "macos")))]
fn sweep_pieces(
    start: usize,
    user: &str,
    delete: &mut dyn FnMut(&str) -> anyhow::Result<bool>,
) -> anyhow::Result<()> {
    for number in start.max(1)..=MAX_PARTS {
        delete(&format!("{user}#{number}"))?;
    }
    Ok(())
}

/// Seconds since the epoch; times before it become zero.
fn to_unix_seconds(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or(0)
}

/// A part of a file name that is safe to use as it is.
#[cfg(target_os = "macos")]
fn file_part(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect()
}

/// The session in `path`, if the file is there.
#[cfg(target_os = "macos")]
impl std::fmt::Debug for FileSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileSession")
            .field("version", &self.version)
            .field("saved_at", &self.saved_at)
            .field("cookies", &"<redacted>")
            .finish()
    }
}

#[cfg(target_os = "macos")]
fn load_file(path: &std::path::Path) -> anyhow::Result<Option<Session>> {
    // A crash mid-write leaves a half written copy with the cookies: it is of no use and must
    // not stay there.
    let _ = std::fs::remove_file(path.with_extension("json.part"));
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(err).with_context(|| format!("could not read {}", path.display()));
        }
    };

    let file: FileSession = serde_json::from_str(&raw).context("the session file is damaged")?;
    if file.version != FORMAT_VERSION {
        bail!("the session file is from another version");
    }

    Ok(Some(Session {
        cookies: file.cookies,
        saved_at: UNIX_EPOCH + Duration::from_secs(file.saved_at),
    }))
}

/// Writes the session in `path`, readable only by the user.
#[cfg(target_os = "macos")]
fn save_file(path: &std::path::Path, session: &Session) -> anyhow::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;

    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("could not create {}", dir.display()))?;
    }

    let file = FileSession {
        version: FORMAT_VERSION,
        saved_at: to_unix_seconds(session.saved_at),
        cookies: session.cookies.clone(),
    };
    let json = serde_json::to_vec(&file).context("could not write the session")?;

    // Written aside and renamed, so a crash never leaves half a session behind; the mode is set
    // when the file is created, so the secret is never readable by other users, not even for a
    // moment.
    let partial = path.with_extension("json.part");
    {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&partial)
            .with_context(|| format!("could not write {}", partial.display()))?;
        file.write_all(&json)
            .with_context(|| format!("could not write {}", partial.display()))?;
        file.sync_all().ok();
    }
    std::fs::rename(&partial, path).with_context(|| format!("could not write {}", path.display()))
}

/// Deletes the session file, if it is there.
#[cfg(target_os = "macos")]
fn clear_file(path: &std::path::Path) -> anyhow::Result<()> {
    let _ = std::fs::remove_file(path.with_extension("json.part"));
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| format!("could not delete {}", path.display())),
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_path(name: &str) -> PathBuf {
        std::env::temp_dir()
            .join(format!("atic-session-test-{name}-{}", std::process::id()))
            .join("session.json")
    }

    fn session(cookies: &str) -> Session {
        Session {
            cookies: cookies.to_string(),
            saved_at: UNIX_EPOCH + Duration::from_secs(1_700_000_000),
        }
    }

    #[test]
    fn the_session_goes_to_the_file_and_comes_back() {
        let path = temp_path("roundtrip");
        let saved = session("SAPISID=secret; SID=sid");
        save_file(&path, &saved).expect("the session should be written");

        let loaded = load_file(&path).expect("the file should be readable");
        assert_eq!(loaded.expect("a session"), saved);

        clear_file(&path).expect("the session should be deleted");
        assert!(load_file(&path).expect("no file is fine").is_none());
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn the_file_is_only_readable_by_the_user() {
        use std::os::unix::fs::PermissionsExt as _;
        let path = temp_path("mode");
        save_file(&path, &session("SAPISID=secret")).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn a_damaged_file_is_an_error_and_not_a_session() {
        let path = temp_path("damaged");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "not json").unwrap();
        assert!(load_file(&path).is_err());
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn a_file_from_another_version_is_rejected() {
        let path = temp_path("version");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"version":999,"saved_at":0,"cookies":"SAPISID=secret"}"#,
        )
        .unwrap();
        assert!(load_file(&path).is_err());
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn the_path_is_under_the_data_directory_and_has_no_separators() {
        let store = Store::new("atic/play", "youtube music");
        let path = store.path().unwrap();
        assert!(
            path.ends_with("Library/Application Support/atic-play/atic-play-youtube-music.json"),
            "unexpected path: {}",
            path.display()
        );
    }
}

#[cfg(test)]
mod sweep_tests {
    use super::*;
    use std::collections::HashSet;

    /// A fake keyring: the pieces it holds, one piece that fails instead, and every deletion
    /// it was asked for.
    struct FakeKeyring {
        pieces: HashSet<String>,
        fail_on: Option<String>,
        deleted: Vec<String>,
    }

    impl FakeKeyring {
        fn new(held: &[usize], user: &str) -> Self {
            Self {
                pieces: held.iter().map(|n| format!("{user}#{n}")).collect(),
                fail_on: None,
                deleted: Vec::new(),
            }
        }

        fn delete(&mut self, piece: &str) -> anyhow::Result<bool> {
            self.deleted.push(piece.to_string());
            if self.fail_on.as_deref() == Some(piece) {
                anyhow::bail!("the keyring is locked");
            }
            Ok(self.pieces.remove(piece))
        }
    }

    #[test]
    fn the_sweep_deletes_the_whole_range_and_tolerates_missing_pieces() {
        let user = "youtube-music-test-sweep";
        let mut keyring = FakeKeyring::new(&[1, 2, MAX_PARTS], user);
        let mut delete = |piece: &str| keyring.delete(piece);
        sweep_pieces(1, user, &mut delete).expect("missing pieces are tolerated");

        assert!(keyring.pieces.is_empty(), "even the last piece is gone");
        let expected: Vec<String> = (1..=MAX_PARTS).map(|n| format!("{user}#{n}")).collect();
        assert_eq!(keyring.deleted, expected);
    }

    #[test]
    fn the_sweep_starts_where_the_new_session_ends() {
        let user = "youtube-music-test-tail";
        let mut keyring = FakeKeyring::new(&[3, MAX_PARTS], user);
        let mut delete = |piece: &str| keyring.delete(piece);
        sweep_pieces(3, user, &mut delete).expect("missing pieces are tolerated");

        assert!(keyring.pieces.is_empty());
        assert_eq!(keyring.deleted.len(), MAX_PARTS - 2);
        assert!(keyring.deleted.iter().all(|piece| {
            let number: usize = piece.rsplit('#').next().unwrap().parse().unwrap();
            number >= 3
        }));
    }

    #[test]
    fn a_broken_keyring_aborts_the_sweep() {
        let user = "youtube-music-test-broken";
        let mut keyring = FakeKeyring::new(&[1, 2, 3, 4], user);
        keyring.fail_on = Some(format!("{user}#3"));
        let mut delete = |piece: &str| keyring.delete(piece);
        let error = sweep_pieces(1, user, &mut delete).expect_err("the failure aborts");

        assert!(error.to_string().contains("locked"));
        assert!(!keyring.pieces.contains(&format!("{user}#1")));
        assert!(!keyring.pieces.contains(&format!("{user}#2")));
        assert!(keyring.pieces.contains(&format!("{user}#4")), "it stops at the failure");
    }
}
