//! The HTTP side: authentication, calls and the range probe. Every failure becomes a
//! [`ProviderError`] that is safe to show.
//!
//! Secrets live in two places only: the login body and the `Authorization` header (plus the
//! `api_key` query of cover urls, which image loaders fetch without headers). Request urls and
//! server answers are never logged.

use std::sync::Mutex;
use std::time::Duration;

use play_provider::ProviderError;
use serde::de::DeserializeOwned;
use serde_json::json;

use crate::config::{Auth, JellyfinConfig, normalize_base_url};
use crate::model::{AuthResult, BaseItem, PublicInfo, QueryResult, UserRef};

/// What the app shows for the "test connection" button of the form.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ServerInfo {
    pub name: String,
    pub version: Option<String>,
}

const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
/// Answers with `MediaSources` are the biggest ones; songs carry their full file description.
const MAX_BODY_BYTES: u64 = 16 * 1024 * 1024;

const MSG_NOT_JELLYFIN: &str = "el servidor no respondió como un servidor Jellyfin; revisa la dirección";
const MSG_NO_SEEK: &str = "el servidor no permite saltar en la canción…";

/// The login of this client: the token every request carries and the user it belongs to.
/// No `Debug`: it holds the token.
#[derive(Clone)]
pub(crate) struct Session {
    token: String,
    user_id: String,
}

pub(crate) struct Client {
    agent: ureq::Agent,
    base_url: String,
    username: String,
    auth: Auth,
    device_name: String,
    device_id: String,
    session: Mutex<Option<Session>>,
}

impl Client {
    pub(crate) fn new(config: &JellyfinConfig) -> Result<Self, ProviderError> {
        let base_url = normalize_base_url(&config.base_url)?;
        let mut tls = ureq::tls::TlsConfig::builder();
        if config.allow_invalid_certs {
            tls = tls.disable_verification(true);
        }
        let agent_config = ureq::Agent::config_builder()
            .user_agent(concat!("atic-play-jellyfin/", env!("CARGO_PKG_VERSION")))
            .timeout_global(Some(REQUEST_TIMEOUT))
            .http_status_as_error(false)
            .tls_config(tls.build())
            .build();
        Ok(Self {
            agent: ureq::Agent::new_with_config(agent_config),
            base_url,
            username: config.username.clone(),
            auth: config.auth.clone(),
            device_name: config.device_name.clone(),
            device_id: config.device_id.clone(),
            session: Mutex::new(None),
        })
    }

    pub(crate) fn base_url(&self) -> &str {
        &self.base_url
    }

    pub(crate) fn username(&self) -> String {
        self.username.clone()
    }

    // ------------------------------------------------------------ urls

    /// `GET {base}/Audio/{id}/stream?static=true`. It carries no token: the player sends the
    /// login in a header (see [`StreamLocation::Http`](play_provider::StreamLocation)). Never
    /// transcode (`static=true`): a transcoded answer has no length and no ranges, so the
    /// player cannot seek in it.
    pub(crate) fn stream_url(&self, native_id: &str) -> String {
        format!("{}/Audio/{}/stream?static=true", self.base_url, percent_encode(native_id))
    }

    /// The signed url of a cover (`api_key` because image loaders send no headers). It carries
    /// the login: never log it. Only real API keys open every server; session tokens work
    /// where the server allows them.
    pub(crate) fn cover_url(&self, token: &str, item_id: &str) -> String {
        format!(
            "{}/Items/{}/Images/Primary?maxWidth=300&api_key={}",
            self.base_url,
            percent_encode(item_id),
            percent_encode(token)
        )
    }

    fn url(&self, path: &str, params: &[(&str, &str)]) -> String {
        let mut url = format!("{}{path}", self.base_url);
        let mut push = |key: &str, value: &str| {
            url.push(if url.contains('?') { '&' } else { '?' });
            url.push_str(&percent_encode(key));
            url.push('=');
            url.push_str(&percent_encode(value));
        };
        for (key, value) in params {
            push(key, value);
        }
        url
    }

    /// The `Authorization` header of every logged-in request. It carries the token: never log it.
    pub(crate) fn auth_header_for(&self, token: &str) -> String {
        self.auth_header(token)
    }

    fn auth_header(&self, token: &str) -> String {
        format!(
            "MediaBrowser Client=\"Atic Play\", Device=\"{}\", DeviceId=\"{}\", Version=\"{}\", Token=\"{token}\"",
            self.device_name,
            self.device_id,
            env!("CARGO_PKG_VERSION"),
        )
    }

    /// The header of the login call: same client description, no token yet.
    fn login_header(&self) -> String {
        format!(
            "MediaBrowser Client=\"Atic Play\", Device=\"{}\", DeviceId=\"{}\", Version=\"{}\"",
            self.device_name,
            self.device_id,
            env!("CARGO_PKG_VERSION"),
        )
    }

    // ------------------------------------------------------------ session

    /// The current login, authenticating first when there is none. Does not touch the network
    /// twice: once logged in, the token is reused until the server refuses it.
    fn ensure_session(&self) -> Result<Session, ProviderError> {
        if let Some(session) = self.session.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone() {
            return Ok(session);
        }
        let session = self.authenticate()?;
        *self.session.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(session.clone());
        Ok(session)
    }

    /// Logs in (password) or checks the key (API key) and answers the session to use.
    fn authenticate(&self) -> Result<Session, ProviderError> {
        match &self.auth {
            Auth::Password(password) => {
                let url = self.url("/Users/AuthenticateByName", &[]);
                let body = json!({"Username": self.username, "Pw": password}).to_string();
                let mut response = self
                    .agent
                    .post(&url)
                    .header("Content-Type", "application/json")
                    .header("Authorization", self.login_header())
                    .send(body.as_str())
                    .map_err(|error| transport_error("login", &error))?;
                let status = response.status().as_u16();
                if status == 401 || status == 403 {
                    return Err(ProviderError::SignedOut);
                }
                if !(200..300).contains(&status) {
                    return Err(map_status(status));
                }
                let body = read_limited(response.body_mut(), MAX_BODY_BYTES, "login")?;
                let result: AuthResult = serde_json::from_str(&body).map_err(|_| ProviderError::Unavailable(MSG_NOT_JELLYFIN.into()))?;
                match (result.access_token, result.user) {
                    (Some(token), Some(user)) if !token.is_empty() && !user.id.is_empty() => Ok(Session { token, user_id: user.id }),
                    _ => Err(ProviderError::Unavailable(MSG_NOT_JELLYFIN.into())),
                }
            }
            Auth::ApiKey(key) => {
                let url = self.url("/Users/Me", &[]);
                let mut response = self
                    .agent
                    .get(&url)
                    .header("Authorization", self.auth_header(key))
                    .call()
                    .map_err(|error| transport_error("login", &error))?;
                let status = response.status().as_u16();
                if status == 401 || status == 403 {
                    return Err(ProviderError::SignedOut);
                }
                if !(200..300).contains(&status) {
                    return Err(map_status(status));
                }
                let body = read_limited(response.body_mut(), MAX_BODY_BYTES, "login")?;
                let user: UserRef = serde_json::from_str(&body).map_err(|_| ProviderError::Unavailable(MSG_NOT_JELLYFIN.into()))?;
                if user.id.is_empty() {
                    return Err(ProviderError::Unavailable(MSG_NOT_JELLYFIN.into()));
                }
                Ok(Session { token: key.clone(), user_id: user.id })
            }
        }
    }

    /// Runs `op` with the login; when the server refuses the token, a password login is
    /// refreshed once and `op` runs again. An API key cannot expire, so its 401 stays a
    /// `SignedOut`.
    pub(crate) fn with_retry<T>(&self, op: impl Fn(&Session) -> Result<T, ProviderError>) -> Result<T, ProviderError> {
        let session = self.ensure_session()?;
        match op(&session) {
            Err(ProviderError::SignedOut) if matches!(self.auth, Auth::Password(_)) => {
                let fresh = self.authenticate()?;
                *self.session.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(fresh.clone());
                op(&fresh)
            }
            other => other,
        }
    }

    // ------------------------------------------------------------ calls

    /// Checks the address and the login: the public info needs no login, `Users/Me` proves the
    /// login works. For the "test connection" button of the form.
    pub(crate) fn connect(&self) -> Result<ServerInfo, ProviderError> {
        let url = self.url("/System/Info/Public", &[]);
        let mut response = self.agent.get(&url).call().map_err(|error| transport_error("connect", &error))?;
        if !(200..300).contains(&response.status().as_u16()) {
            return Err(map_status(response.status().as_u16()));
        }
        let body = read_limited(response.body_mut(), MAX_BODY_BYTES, "connect")?;
        let info: PublicInfo = serde_json::from_str(&body).map_err(|_| ProviderError::Unavailable(MSG_NOT_JELLYFIN.into()))?;
        // The login check: a wrong password or key ends here.
        let session = self.ensure_session()?;
        self.get_with::<UserRef>(&session, "/Users/Me", &[])?;
        Ok(ServerInfo { name: info.server_name.unwrap_or_else(|| "Jellyfin".into()), version: info.version })
    }

    /// The token for cover urls (see [`cover_url`](Self::cover_url)).
    pub(crate) fn token(&self) -> Result<String, ProviderError> {
        Ok(self.ensure_session()?.token)
    }

    pub(crate) fn get_item(&self, native_id: &str) -> Result<BaseItem, ProviderError> {
        let path = format!("/Items/{}", percent_encode(native_id));
        self.with_retry(|session| {
            let params = [("userId", session.user_id.as_str())];
            self.get_with(session, &path, &params)
        })
    }

    /// One page of `GET /Items`. The caller pages with `limit`/`startIndex`.
    pub(crate) fn get_items(&self, params: &[(&str, &str)]) -> Result<QueryResult<BaseItem>, ProviderError> {
        self.with_retry(|session| {
            let mut owned: Vec<(&str, &str)> = Vec::with_capacity(params.len() + 2);
            owned.push(("userId", session.user_id.as_str()));
            owned.extend_from_slice(params);
            self.get_with(session, "/Items", &owned)
        })
    }

    /// A fresh login check against the server. Used by `status`, which must not trust a
    /// remembered session.
    pub(crate) fn check(&self) -> Result<(), ProviderError> {
        self.with_retry(|session| self.get_with::<UserRef>(session, "/Users/Me", &[]).map(|_| ()))
    }

    pub(crate) fn get_similar(&self, native_id: &str, limit: usize) -> Result<QueryResult<BaseItem>, ProviderError> {
        let path = format!("/Items/{}/Similar", percent_encode(native_id));
        let limit = limit.to_string();
        self.with_retry(|session| {
            let params = [("userId", session.user_id.as_str()), ("includeItemTypes", "Audio"), ("limit", limit.as_str())];
            self.get_with(session, &path, &params)
        })
    }

    pub(crate) fn get_playlist_items(&self, playlist_id: &str, start: usize, limit: usize) -> Result<QueryResult<BaseItem>, ProviderError> {
        let path = format!("/Playlists/{}/Items", percent_encode(playlist_id));
        let (start, limit) = (start.to_string(), limit.to_string());
        self.with_retry(|session| {
            let params = [("userId", session.user_id.as_str()), ("startIndex", start.as_str()), ("limit", limit.as_str())];
            self.get_with(session, &path, &params)
        })
    }

    pub(crate) fn get_lyrics(&self, native_id: &str) -> Result<crate::model::LyricDto, ProviderError> {
        let path = format!("/Audio/{}/Lyrics", percent_encode(native_id));
        self.with_retry(|session| self.get_with(session, &path, &[]))
    }

    pub(crate) fn set_favorite(&self, native_id: &str, favorite: bool) -> Result<(), ProviderError> {
        let path = format!("/UserFavoriteItems/{}", percent_encode(native_id));
        self.with_retry(|session| {
            let params = [("userId", session.user_id.as_str())];
            let url = self.url(&path, &params);
            let auth = self.auth_header(&session.token);
            let action = if favorite { "favorito" } else { "quitar favorito" };
            let status = if favorite {
                self.agent
                    .post(&url)
                    .header("Authorization", auth)
                    .send_empty()
                    .map_err(|error| transport_error(action, &error))?
                    .status()
                    .as_u16()
            } else {
                self.agent
                    .delete(&url)
                    .header("Authorization", auth)
                    .call()
                    .map_err(|error| transport_error(action, &error))?
                    .status()
                    .as_u16()
            };
            match status {
                200..=299 => Ok(()),
                401 | 403 => Err(ProviderError::SignedOut),
                404 => Err(ProviderError::NotFound),
                _ => Err(map_status(status)),
            }
        })
    }

    pub(crate) fn add_to_playlist(&self, playlist_id: &str, native_id: &str) -> Result<(), ProviderError> {
        let path = format!("/Playlists/{}/Items", percent_encode(playlist_id));
        self.with_retry(|session| {
            let params = [
                ("userId", session.user_id.as_str()),
                ("ids", native_id),
            ];
            let url = self.url(&path, &params);
            let response = self
                .agent
                .post(&url)
                .header("Authorization", self.auth_header(&session.token))
                .send_empty()
                .map_err(|error| transport_error("lista", &error))?;
            match response.status().as_u16() {
                200..=299 => Ok(()),
                401 | 403 => Err(ProviderError::SignedOut),
                404 => Err(ProviderError::NotFound),
                status => Err(map_status(status)),
            }
        })
    }

    pub(crate) fn create_playlist(&self, title: &str, native_id: &str) -> Result<String, ProviderError> {
        self.with_retry(|session| {
            let params = [
                ("userId", session.user_id.as_str()),
                ("name", title),
                ("ids", native_id),
                ("mediaType", "Audio"),
            ];
            let url = self.url("/Playlists", &params);
            let mut response = self
                .agent
                .post(&url)
                .header("Authorization", self.auth_header(&session.token))
                .send_empty()
                .map_err(|error| transport_error("lista", &error))?;
            match response.status().as_u16() {
                200..=299 => {
                    let body = read_limited(response.body_mut(), MAX_BODY_BYTES, "lista")?;
                    let created: crate::model::PlaylistCreated =
                        serde_json::from_str(&body).map_err(|_| ProviderError::Unavailable(MSG_NOT_JELLYFIN.into()))?;
                    if created.id.is_empty() {
                        return Err(ProviderError::Unavailable("este servidor no ofrece esta función".into()));
                    }
                    Ok(created.id)
                }
                401 | 403 => Err(ProviderError::SignedOut),
                404 => Err(ProviderError::NotFound),
                status => Err(map_status(status)),
            }
        })
    }

    /// Reports playback (`Playing`, `Playing/Progress`, `Playing/Stopped`). The app calls it
    /// after a real listen; `stream` never counts as one.
    pub(crate) fn report(&self, path: &str, body: serde_json::Value) -> Result<(), ProviderError> {
        self.with_retry(|session| {
            let url = self.url(path, &[]);
            let response = self
                .agent
                .post(&url)
                .header("Content-Type", "application/json")
                .header("Authorization", self.auth_header(&session.token))
                .send(body.to_string().as_str())
                .map_err(|error| transport_error("reproducción", &error))?;
            match response.status().as_u16() {
                200..=299 => Ok(()),
                401 | 403 => Err(ProviderError::SignedOut),
                404 => Err(ProviderError::Unavailable("este servidor no ofrece esta función".into())),
                status => Err(map_status(status)),
            }
        })
    }

    pub(crate) fn get_with<T: DeserializeOwned>(&self, session: &Session, path: &str, params: &[(&str, &str)]) -> Result<T, ProviderError> {
        let url = self.url(path, params);
        let mut response =
            self.agent.get(&url).header("Authorization", self.auth_header(&session.token)).call().map_err(|error| {
                transport_error("jellyfin", &error)
            })?;
        let status = response.status().as_u16();
        if !(200..300).contains(&status) {
            return Err(map_status(status));
        }
        let body = read_limited(response.body_mut(), MAX_BODY_BYTES, "jellyfin")?;
        serde_json::from_str(&body).map_err(|_| ProviderError::Unavailable(MSG_NOT_JELLYFIN.into()))
    }

    /// Asks the server for the first bytes of `url` to learn whether it can seek.
    pub(crate) fn probe_ranges(&self, url: &str) -> Result<RangeProbe, ProviderError> {
        let session = self.ensure_session()?;
        let response = self
            .agent
            .get(url)
            .header("Authorization", self.auth_header(&session.token))
            .header("Range", "bytes=0-0")
            .call()
            .map_err(|error| transport_error("stream", &error))?;
        let status = response.status().as_u16();
        let header = |name: &str| {
            response.headers().get(name).and_then(|value| value.to_str().ok()).map(|value| value.trim().to_string())
        };
        let content_type = header("content-type").unwrap_or_default().to_ascii_lowercase();
        let accepts_ranges = header("accept-ranges").is_some_and(|value| value.eq_ignore_ascii_case("bytes"));
        let content_range = header("content-range");
        let content_length = header("content-length").and_then(|value| value.parse::<u64>().ok());

        if content_type.contains("json") {
            return Err(ProviderError::Unavailable(MSG_NOT_JELLYFIN.into()));
        }
        match status {
            206 => Ok(RangeProbe {
                total_len: content_range.as_deref().and_then(range_total),
                mime: non_empty(header("content-type")),
            }),
            200 if accepts_ranges && content_length.is_some() => {
                Ok(RangeProbe { total_len: content_length, mime: non_empty(header("content-type")) })
            }
            401 | 403 => Err(ProviderError::SignedOut),
            404 => Err(ProviderError::NotFound),
            500..=599 => Err(ProviderError::Unavailable(format!("el servidor respondió con un error ({status})"))),
            _ => Err(ProviderError::Unavailable(MSG_NO_SEEK.into())),
        }
    }
}

/// What a range probe found out.
pub(crate) struct RangeProbe {
    /// The full size of the file, when the server said it.
    pub total_len: Option<u64>,
    /// The `Content-Type` of the stream, when the server said it.
    pub mime: Option<String>,
}

/// `bytes 0-0/6556160` -> `6556160`.
fn range_total(content_range: &str) -> Option<u64> {
    content_range.rsplit_once('/')?.1.trim().parse().ok()
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|text| !text.trim().is_empty())
}

fn read_limited(body: &mut ureq::Body, limit: u64, endpoint: &str) -> Result<String, ProviderError> {
    body.with_config().limit(limit).read_to_string().map_err(|error| transport_error(endpoint, &error))
}

/// A status with no usable body: judge it by the number alone.
fn map_status(status: u16) -> ProviderError {
    match status {
        401 | 403 => ProviderError::SignedOut,
        404 => ProviderError::NotFound,
        429 => ProviderError::Unavailable("el servidor recibió demasiadas peticiones; intenta de nuevo en un rato".into()),
        500..=599 => ProviderError::Unavailable(format!("el servidor respondió con un error ({status})")),
        _ => ProviderError::Unavailable(MSG_NOT_JELLYFIN.into()),
    }
}

// ---------------------------------------------------------------- errors

/// A short, fixed description of a transport failure. The `ureq` text can carry the url (and
/// with it the token), so it is never used.
fn transport_error(endpoint: &str, error: &ureq::Error) -> ProviderError {
    use ureq::Error;
    let detail = match error {
        Error::Timeout(_) => "se agotó el tiempo de espera",
        Error::HostNotFound => "no se encontró el servidor",
        Error::ConnectionFailed => "no se pudo conectar con el servidor",
        Error::Io(io) if io.kind() == std::io::ErrorKind::ConnectionRefused => "el servidor rechazó la conexión",
        Error::Io(_) => "se cortó la conexión con el servidor",
        Error::Tls(_) => "falló la conexión segura; revisa el certificado del servidor",
        Error::BadUri(_) | Error::Http(_) => "la dirección del servidor no es válida",
        other if other.to_string().to_ascii_lowercase().contains("certificate") => {
            "falló la conexión segura; revisa el certificado del servidor"
        }
        _ => "no se pudo hablar con el servidor",
    };
    log::debug!("jellyfin: {endpoint} failed: {detail}");
    ProviderError::Network(detail.into())
}

/// Percent-encodes everything but the unreserved characters of RFC 3986.
pub(crate) fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}
