//! What the adapter needs to talk to one server. Nothing here is stored by this crate: the app
//! keeps the secret in the keychain and hands it over in memory.

use std::fmt;

use play_provider::ProviderError;

/// How the user proves who they are. The secret never reaches `Debug`, logs or errors.
#[derive(Clone, PartialEq, Eq)]
pub enum Auth {
    /// The account password. It is never sent: each request carries `md5(password + salt)`.
    Password(String),
    /// An API key (OpenSubsonic `apiKeyAuthentication`). Sent as `apiKey`, with no username.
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

/// Which ReplayGain value is used to even out the volume.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ReplayGainMode {
    /// Per song (`trackGain`).
    #[default]
    Track,
    /// Per album (`albumGain`), which keeps the dynamics between the songs of an album.
    Album,
}

/// One Subsonic / OpenSubsonic server and the account used on it.
#[derive(Clone, PartialEq, Eq)]
pub struct SubsonicConfig {
    /// Where the server lives, e.g. `https://music.example.org` or `http://nas:4533/navidrome`.
    pub base_url: String,
    pub username: String,
    pub auth: Auth,
    /// Accept self-signed or otherwise invalid TLS certificates (home servers). Off by default.
    pub allow_invalid_certs: bool,
    pub replay_gain: ReplayGainMode,
    /// Let the server transcode when the requested quality is below lossless. Off by default:
    /// transcoded streams have no length and no ranges, so the player cannot seek in them.
    pub allow_transcoding: bool,
}

impl SubsonicConfig {
    pub fn new(base_url: impl Into<String>, username: impl Into<String>, auth: Auth) -> Self {
        Self {
            base_url: base_url.into(),
            username: username.into(),
            auth,
            allow_invalid_certs: false,
            replay_gain: ReplayGainMode::default(),
            allow_transcoding: false,
        }
    }
}

impl fmt::Debug for SubsonicConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SubsonicConfig")
            .field("base_url", &self.base_url)
            .field("username", &self.username)
            .field("auth", &self.auth)
            .field("allow_invalid_certs", &self.allow_invalid_certs)
            .field("replay_gain", &self.replay_gain)
            .field("allow_transcoding", &self.allow_transcoding)
            .finish()
    }
}

/// Cleans what the user typed into the address of the server: `http` or `https`, no trailing
/// slash, no `/rest` suffix, no query, no credentials in the address.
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
    let mut path = rest[authority.len()..].trim_end_matches('/').to_string();
    if path.to_ascii_lowercase().ends_with("/rest") {
        path.truncate(path.len() - "/rest".len());
    }
    Ok(format!("{}://{authority}{path}", scheme.to_ascii_lowercase()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_hides_the_secret() {
        let config = SubsonicConfig::new("https://m.example", "ana", Auth::Password("hunter2-secret".into()));
        let text = format!("{config:?} {:?}", config.auth);
        assert!(!text.contains("hunter2"), "{text}");
        assert!(text.contains("<redacted>"), "{text}");
        let key = SubsonicConfig::new("https://m.example", "ana", Auth::ApiKey("KEY-abc-123".into()));
        assert!(!format!("{key:?}").contains("KEY-abc"));
    }

    #[test]
    fn defaults_are_the_safe_ones() {
        let config = SubsonicConfig::new("https://m.example", "ana", Auth::ApiKey("k".into()));
        assert!(!config.allow_invalid_certs);
        assert!(!config.allow_transcoding);
        assert_eq!(config.replay_gain, ReplayGainMode::Track);
    }

    #[test]
    fn base_url_is_normalized() {
        assert_eq!(normalize_base_url("https://m.example/").unwrap(), "https://m.example");
        assert_eq!(normalize_base_url("  m.example:4533 ").unwrap(), "https://m.example:4533");
        assert_eq!(normalize_base_url("HTTP://nas/navidrome/rest/").unwrap(), "http://nas/navidrome");
        assert_eq!(normalize_base_url("http://nas:4533/music?x=1").unwrap(), "http://nas:4533/music");
    }

    #[test]
    fn bad_base_urls_are_refused_without_echoing_them() {
        for raw in ["", "   ", "ftp://x", "https://", "https://user:pass@host"] {
            let error = normalize_base_url(raw).unwrap_err().to_string();
            assert!(!error.contains("pass"), "{error}");
        }
    }
}
