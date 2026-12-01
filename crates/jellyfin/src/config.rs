//! What the adapter needs to talk to one server. Nothing here is stored by this crate: the
//! app keeps the secret in the keychain and hands it over in memory.

use std::fmt;

use play_provider::ProviderError;

/// How the user proves who they are. The secret never reaches `Debug`, logs or errors.
#[derive(Clone, PartialEq, Eq)]
pub enum Auth {
    /// The account password. It is only sent once, in the body of `AuthenticateByName`, over
    /// the login call; every other request carries the session token it returns.
    Password(String),
    /// A Jellyfin API key. It is sent as the session token in the `Authorization` header, so
    /// there is no login call. The key belongs to a user of the server; the adapter learns
    /// which one from `Users/Me`.
    ApiKey(String),
}

impl fmt::Debug for Auth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Auth::Password(_) => f.write_str("Password(<redacted>)"),
            Auth::ApiKey(_) => f.write_str("ApiKey(<redacted>)"),
        }
    }
}

/// One Jellyfin server and the account used on it.
#[derive(Clone, PartialEq, Eq)]
pub struct JellyfinConfig {
    /// Where the server lives, e.g. `https://jellyfin.example.org` or `http://nas:8096/jellyfin`.
    pub base_url: String,
    pub username: String,
    pub auth: Auth,
    /// Accept self-signed or otherwise invalid TLS certificates (home servers). Off by default.
    pub allow_invalid_certs: bool,
    /// Shown in the server dashboard as the client name.
    pub device_name: String,
    /// Stable per app install; the server uses it to tell sessions apart. The app should
    /// generate one and keep it, so the server does not pile up a session per start.
    pub device_id: String,
}

impl JellyfinConfig {
    pub fn new(base_url: impl Into<String>, username: impl Into<String>, auth: Auth) -> Self {
        Self {
            base_url: base_url.into(),
            username: username.into(),
            auth,
            allow_invalid_certs: false,
            device_name: "Atic Play".into(),
            device_id: new_device_id(),
        }
    }
}

impl fmt::Debug for JellyfinConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JellyfinConfig")
            .field("base_url", &self.base_url)
            .field("username", &self.username)
            .field("auth", &self.auth)
            .field("allow_invalid_certs", &self.allow_invalid_certs)
            .field("device_name", &self.device_name)
            .field("device_id", &self.device_id)
            .finish()
    }
}

/// Cleans what the user typed into the address of the server: `http` or `https`, no trailing
/// slash, no query, no credentials in the address. A subpath (`/jellyfin`) is kept: many home
/// servers live under one.
pub(crate) fn normalize_base_url(raw: &str) -> Result<String, ProviderError> {
    let invalid = |detail: &str| ProviderError::Other(format!("La dirección del servidor no es válida: {detail}"));

    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(invalid("está vacía"));
    }
    let with_scheme = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    };
    let (scheme, rest) = with_scheme.split_once("://").unwrap_or(("", ""));
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return Err(invalid("debe empezar con http:// o https://"));
    }
    let rest = rest.split(['?', '#']).next().unwrap_or("");
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() {
        return Err(invalid("falta el nombre del servidor"));
    }
    if authority.contains('@') {
        return Err(invalid("quita el usuario y la contraseña de la dirección"));
    }
    let path = rest[authority.len()..].trim_end_matches('/').to_string();
    Ok(format!("{}://{authority}{path}", scheme.to_ascii_lowercase()))
}

/// 32 lowercase hex characters. A device id is a nonce, not a secret, so the randomness of the
/// standard library's hasher seeds is enough.
fn new_device_id() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::BuildHasher;
    use std::time::{SystemTime, UNIX_EPOCH};

    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_nanos());
    let mut parts = [0u64; 2];
    for (index, part) in parts.iter_mut().enumerate() {
        *part = RandomState::new().hash_one((nanos, index, std::process::id()));
    }
    format!("{:016x}{:016x}", parts[0], parts[1].rotate_left(17))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_hides_the_secret() {
        let config = JellyfinConfig::new("https://m.example", "ana", Auth::Password("hunter2-secret".into()));
        let text = format!("{config:?} {:?}", config.auth);
        assert!(!text.contains("hunter2"), "{text}");
        assert!(text.contains("<redacted>"), "{text}");
        let key = JellyfinConfig::new("https://m.example", "ana", Auth::ApiKey("KEY-abc-123".into()));
        assert!(!format!("{key:?}").contains("KEY-abc"));
    }

    #[test]
    fn defaults_are_the_safe_ones() {
        let config = JellyfinConfig::new("https://m.example", "ana", Auth::ApiKey("k".into()));
        assert!(!config.allow_invalid_certs);
        assert_eq!(config.device_name, "Atic Play");
        assert_eq!(config.device_id.len(), 32);
        assert!(config.device_id.bytes().all(|b| b.is_ascii_hexdigit()));
    }

    #[test]
    fn base_url_is_normalized() {
        assert_eq!(normalize_base_url("https://m.example/").unwrap(), "https://m.example");
        assert_eq!(normalize_base_url("  m.example:8096 ").unwrap(), "https://m.example:8096");
        assert_eq!(normalize_base_url("HTTP://nas/jellyfin/").unwrap(), "http://nas/jellyfin");
        assert_eq!(normalize_base_url("http://nas:8096/music?x=1").unwrap(), "http://nas:8096/music");
    }

    #[test]
    fn bad_base_urls_are_refused_without_echoing_them() {
        for raw in ["", "   ", "ftp://x", "https://", "https://user:pass@host"] {
            let error = normalize_base_url(raw).unwrap_err().to_string();
            assert!(!error.contains("pass"), "{error}");
        }
    }
}
