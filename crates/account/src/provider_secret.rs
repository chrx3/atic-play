//! Text secrets of the music providers (the password or API key of a server, a token).
//!
//! Each provider gets its own credential, named after its id, next to the one of the Google
//! session: the keyring entry `provider-<id>` (with its pieces) on Windows and Linux, the file
//! `atic-play-provider-<id>.json` (`0600`) on macOS. Neither name can collide with the session
//! (`youtube-music`), and one provider can never read the secret of another.
//!
//! The storage, the cutting in pieces and the atomic write are the ones of [`Store`]. A secret
//! travels in the field that holds the cookies of a session: the on-disk format is the same one,
//! so nothing of the existing format changes.

use std::time::SystemTime;

use anyhow::{Context, bail};

use crate::{Session, Store};

/// A secret read from the store. `Debug` never shows it; ask for it with [`Secret::expose`].
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    /// The secret itself. Use it to build a request, never to log it.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

/// Saves the secret of a provider, replacing the previous one.
///
/// `provider_id` is lowercase ascii letters, digits, `_` and `-` (the same rule as provider ids).
/// An empty secret is an error: use [`delete_provider_secret`] to forget one.
pub fn save_provider_secret(provider_id: &str, secret: &str) -> anyhow::Result<()> {
    save_in(&provider_store(provider_id)?, provider_id, secret)
}

/// The secret saved for a provider, if there is one.
///
/// A damaged store is an error, not `None`: the caller can tell "never saved" from "broken".
pub fn load_provider_secret(provider_id: &str) -> anyhow::Result<Option<Secret>> {
    load_in(&provider_store(provider_id)?, provider_id)
}

/// Forgets the secret of a provider. It is not an error if there was none.
pub fn delete_provider_secret(provider_id: &str) -> anyhow::Result<()> {
    delete_in(&provider_store(provider_id)?, provider_id)
}

/// The same rule as `play_provider::ids::is_valid_provider_id`: nothing that could break a file
/// name or be confused with the `provider:native` separator.
fn is_valid_provider_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'))
}

/// The name of the credential (or of the file) of a provider.
fn provider_user(provider_id: &str) -> String {
    format!("provider-{provider_id}")
}

fn provider_store(provider_id: &str) -> anyhow::Result<Store> {
    check_id(provider_id)?;
    Ok(Store::new(crate::SERVICE, provider_user(provider_id)))
}

fn check_id(provider_id: &str) -> anyhow::Result<()> {
    if !is_valid_provider_id(provider_id) {
        bail!("invalid provider id: use only a-z, 0-9, `_` and `-`");
    }
    Ok(())
}

fn save_in(store: &Store, provider_id: &str, secret: &str) -> anyhow::Result<()> {
    if secret.is_empty() {
        bail!("the secret of provider `{provider_id}` is empty");
    }
    store
        .save(&Session {
            cookies: secret.to_string(),
            saved_at: SystemTime::now(),
        })
        .with_context(|| format!("could not save the secret of provider `{provider_id}`"))
}

fn load_in(store: &Store, provider_id: &str) -> anyhow::Result<Option<Secret>> {
    let session = store
        .load()
        .with_context(|| format!("could not read the secret of provider `{provider_id}`"))?;
    Ok(session.map(|session| Secret(session.cookies)))
}

fn delete_in(store: &Store, provider_id: &str) -> anyhow::Result<()> {
    store
        .clear()
        .with_context(|| format!("could not delete the secret of provider `{provider_id}`"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_ids_follow_the_provider_rule() {
        for ok in ["ytm", "casa", "my-server_2", "0"] {
            assert!(is_valid_provider_id(ok), "{ok}");
        }
        for bad in ["", "Casa", "a:b", "a b", "a/b", "../x", "ñandú", "a.b"] {
            assert!(!is_valid_provider_id(bad), "{bad}");
        }
    }

    #[test]
    fn an_invalid_id_is_rejected_before_touching_any_store() {
        assert!(save_provider_secret("a:b", "pw").is_err());
        assert!(load_provider_secret("../x").is_err());
        assert!(delete_provider_secret("").is_err());
    }

    #[test]
    fn debug_does_not_leak_the_secret() {
        let secret = Secret("hunter2-super-secret".into());
        let shown = format!("{secret:?} {:?}", Some(&secret));
        assert!(!shown.contains("hunter2"), "{shown}");
        assert!(shown.contains("redacted"));
    }

    #[test]
    fn the_credential_does_not_collide_with_the_youtube_session() {
        assert_ne!(provider_user("youtube-music"), crate::USER);
    }

    #[cfg(target_os = "macos")]
    mod files {
        use super::*;
        use std::path::PathBuf;

        struct TempDir(PathBuf);

        impl TempDir {
            fn new(name: &str) -> Self {
                let dir = std::env::temp_dir()
                    .join(format!("atic-provider-secret-{name}-{}", std::process::id()));
                let _ = std::fs::remove_dir_all(&dir);
                std::fs::create_dir_all(&dir).unwrap();
                Self(dir)
            }

            fn store(&self, provider_id: &str) -> Store {
                Store::file_in(&self.0, provider_user(provider_id))
            }
        }

        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        #[test]
        fn a_secret_goes_to_the_file_and_comes_back() {
            let dir = TempDir::new("roundtrip");
            let store = dir.store("casa");
            assert_eq!(load_in(&store, "casa").unwrap(), None);

            save_in(&store, "casa", "pässword with \"quotes\" and ñ").unwrap();
            let loaded = load_in(&store, "casa").unwrap().expect("a secret");
            assert_eq!(loaded.expose(), "pässword with \"quotes\" and ñ");

            save_in(&store, "casa", "second").unwrap();
            assert_eq!(load_in(&store, "casa").unwrap().unwrap().expose(), "second");
            assert!(dir.0.join("atic-play-provider-casa.json").exists());
            assert!(!dir.0.join("atic-play-provider-casa.json.part").exists());
        }

        #[test]
        fn deleting_forgets_the_secret_and_is_idempotent() {
            let dir = TempDir::new("delete");
            let store = dir.store("casa");
            save_in(&store, "casa", "pw").unwrap();
            delete_in(&store, "casa").unwrap();
            assert_eq!(load_in(&store, "casa").unwrap(), None);
            delete_in(&store, "casa").unwrap();
        }

        #[test]
        fn an_empty_secret_is_refused() {
            let dir = TempDir::new("empty");
            let store = dir.store("casa");
            assert!(save_in(&store, "casa", "").is_err());
            assert_eq!(load_in(&store, "casa").unwrap(), None);
        }

        #[test]
        fn the_file_is_only_readable_by_the_user() {
            use std::os::unix::fs::PermissionsExt as _;
            let dir = TempDir::new("mode");
            save_in(&dir.store("casa"), "casa", "pw").unwrap();
            let path = dir.0.join("atic-play-provider-casa.json");
            let mode = std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        #[test]
        fn a_damaged_file_is_a_clear_error() {
            let dir = TempDir::new("damaged");
            std::fs::write(dir.0.join("atic-play-provider-casa.json"), "not json").unwrap();
            let err = load_in(&dir.store("casa"), "casa").unwrap_err();
            let message = format!("{err:#}");
            assert!(message.contains("provider `casa`"), "{message}");
            assert!(message.contains("damaged"), "{message}");
        }

        #[test]
        fn a_provider_cannot_read_the_secret_of_another() {
            let dir = TempDir::new("isolation");
            save_in(&dir.store("casa"), "casa", "secret-of-casa").unwrap();
            assert_eq!(load_in(&dir.store("trabajo"), "trabajo").unwrap(), None);

            save_in(&dir.store("trabajo"), "trabajo", "secret-of-trabajo").unwrap();
            assert_eq!(
                load_in(&dir.store("casa"), "casa").unwrap().unwrap().expose(),
                "secret-of-casa"
            );
            delete_in(&dir.store("trabajo"), "trabajo").unwrap();
            assert!(load_in(&dir.store("casa"), "casa").unwrap().is_some());
        }

        #[test]
        fn the_session_store_keeps_its_own_file() {
            let dir = TempDir::new("session");
            let session_store = Store::file_in(&dir.0, crate::USER);
            session_store
                .save(&Session {
                    cookies: "SAPISID=x".into(),
                    saved_at: SystemTime::now(),
                })
                .unwrap();
            save_in(&dir.store("youtube-music"), "youtube-music", "pw").unwrap();
            assert!(dir.0.join("atic-play-youtube-music.json").exists());
            assert!(dir.0.join("atic-play-provider-youtube-music.json").exists());
            assert_eq!(session_store.load().unwrap().unwrap().cookies, "SAPISID=x");
        }
    }
}
