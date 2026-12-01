//! The HTTP side: signs requests, calls endpoints and turns every failure into a
//! [`ProviderError`] that is safe to show.
//!
//! Secrets live in two places only: the signed query string (`t`/`s` or `apiKey`) and the
//! memory of [`Client`]. URLs and server answers are never logged.

use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use play_provider::ProviderError;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

use crate::config::{Auth, SubsonicConfig, normalize_base_url};
use crate::md5::md5_hex;

/// Version of the Subsonic API we speak.
const API_VERSION: &str = "1.16.1";
/// Name the server shows for this client.
const CLIENT_NAME: &str = "atic-play";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
/// Libraries with tens of thousands of songs make big `getStarred2` answers.
const MAX_BODY_BYTES: u64 = 64 * 1024 * 1024;
/// The most we read of an unexpected answer to a stream request.
const MAX_ERROR_BODY_BYTES: u64 = 64 * 1024;

const MSG_NOT_SUBSONIC: &str = "el servidor no respondió como un servidor Subsonic; revisa la dirección";
const MSG_NO_SEEK: &str = "el servidor no permite saltar en la canción; desactiva la transcodificación forzada";

/// What the server says about itself (`ping` plus `getOpenSubsonicExtensions`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ServerInfo {
    /// `navidrome`, `airsonic-advanced`… as the server names itself, when it does.
    pub server_type: Option<String>,
    pub server_version: Option<String>,
    /// Version of the Subsonic API the server speaks.
    pub api_version: Option<String>,
    pub open_subsonic: bool,
    /// Names of the OpenSubsonic extensions it supports.
    pub extensions: Vec<String>,
}

impl ServerInfo {
    pub fn supports(&self, extension: &str) -> bool {
        self.extensions.iter().any(|name| name == extension)
    }
}

/// An answer that went through the `subsonic-response` envelope with status `ok`.
pub(crate) struct Reply {
    map: Map<String, Value>,
}

impl Reply {
    /// Takes the field `key` out of the answer. `Ok(None)` when it is not there.
    pub(crate) fn take<T: DeserializeOwned>(&mut self, key: &str) -> Result<Option<T>, ProviderError> {
        match self.map.remove(key) {
            None | Some(Value::Null) => Ok(None),
            Some(value) => serde_json::from_value(value)
                .map(Some)
                .map_err(|_| ProviderError::Unavailable(MSG_NOT_SUBSONIC.into())),
        }
    }

    fn text(&self, key: &str) -> Option<String> {
        self.map.get(key).and_then(Value::as_str).map(str::to_string)
    }

    fn info(&self) -> ServerInfo {
        ServerInfo {
            server_type: self.text("type"),
            server_version: self.text("serverVersion"),
            api_version: self.text("version"),
            open_subsonic: self.map.get("openSubsonic").and_then(Value::as_bool).unwrap_or(false),
            extensions: Vec::new(),
        }
    }
}

pub(crate) struct Client {
    agent: ureq::Agent,
    base_url: String,
    username: String,
    auth: Auth,
    /// One salt for the whole life of the client, so the token and therefore every url this
    /// client builds (covers, streams) stays the same and image caches can reuse them.
    salt: String,
    token: Option<String>,
    info: Mutex<Option<Arc<ServerInfo>>>,
}

impl Client {
    pub(crate) fn new(config: &SubsonicConfig) -> Result<Self, ProviderError> {
        let base_url = normalize_base_url(&config.base_url)?;
        let mut tls = ureq::tls::TlsConfig::builder();
        if config.allow_invalid_certs {
            tls = tls.disable_verification(true);
        }
        let agent_config = ureq::Agent::config_builder()
            .user_agent(concat!("atic-play-subsonic/", env!("CARGO_PKG_VERSION")))
            .timeout_global(Some(REQUEST_TIMEOUT))
            .http_status_as_error(false)
            .tls_config(tls.build())
            .build();

        let salt = new_salt();
        let token = match &config.auth {
            Auth::Password(password) => Some(token(password, &salt)),
            Auth::ApiKey(_) => None,
        };
        Ok(Self {
            agent: ureq::Agent::new_with_config(agent_config),
            base_url,
            username: config.username.clone(),
            auth: config.auth.clone(),
            salt,
            token,
            info: Mutex::new(None),
        })
    }

    pub(crate) fn base_url(&self) -> &str {
        &self.base_url
    }

    // ------------------------------------------------------------ urls

    /// The signed url of `endpoint`. It carries the login token or the API key: never log it.
    pub(crate) fn url(&self, endpoint: &str, params: &[(&str, &str)]) -> String {
        self.build_url(endpoint, params, true)
    }

    fn build_url(&self, endpoint: &str, params: &[(&str, &str)], signed: bool) -> String {
        let mut url = format!("{}/rest/{endpoint}.view?", self.base_url);
        let mut push = |key: &str, value: &str| {
            if !url.ends_with('?') {
                url.push('&');
            }
            url.push_str(key);
            url.push('=');
            url.push_str(&percent_encode(value));
        };
        if signed {
            match (&self.auth, &self.token) {
                (Auth::ApiKey(key), _) => push("apiKey", key),
                (Auth::Password(_), token) => {
                    push("u", &self.username);
                    push("t", token.as_deref().unwrap_or_default());
                    push("s", &self.salt);
                }
            }
        }
        push("v", API_VERSION);
        push("c", CLIENT_NAME);
        push("f", "json");
        for (key, value) in params {
            push(key, value);
        }
        url
    }

    // ------------------------------------------------------------ calls

    /// Calls `endpoint` signed with the account and gives back the answer.
    pub(crate) fn call(&self, endpoint: &str, params: &[(&str, &str)]) -> Result<Reply, ProviderError> {
        self.ensure_auth_supported()?;
        self.request(endpoint, params, true)
    }

    fn request(&self, endpoint: &str, params: &[(&str, &str)], signed: bool) -> Result<Reply, ProviderError> {
        let url = self.build_url(endpoint, params, signed);
        let mut response = self.agent.get(&url).call().map_err(|error| transport_error(endpoint, &error))?;
        let status = response.status().as_u16();
        let body = response
            .body_mut()
            .with_config()
            .limit(MAX_BODY_BYTES)
            .read_to_string()
            .map_err(|error| transport_error(endpoint, &error))?;
        parse_reply(status, &body)
    }

    /// What the server is and what it supports. Asked once and remembered; a network failure
    /// is not remembered.
    pub(crate) fn server_info(&self) -> Result<Arc<ServerInfo>, ProviderError> {
        if let Some(info) = self.cached_info() {
            return Ok(info);
        }
        // The extensions list needs no login. Some servers ask for one anyway.
        let reply = match self.request("getOpenSubsonicExtensions", &[], false) {
            Err(ProviderError::SignedOut) => self.request("getOpenSubsonicExtensions", &[], true),
            other => other,
        };
        let info = match reply {
            Ok(mut reply) => {
                let mut info = reply.info();
                let listed: Vec<crate::model::Extension> = reply.take("openSubsonicExtensions")?.unwrap_or_default();
                info.extensions = listed.into_iter().map(|extension| extension.name).collect();
                info
            }
            // A plain Subsonic server does not know the endpoint: it has no extensions.
            Err(ProviderError::Other(_) | ProviderError::NotFound) => ServerInfo::default(),
            // A server that is failing right now may know them later: do not remember this.
            Err(ProviderError::Unavailable(_)) => return Ok(Arc::new(ServerInfo::default())),
            Err(error) => return Err(error),
        };
        let info = Arc::new(info);
        *self.info.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::clone(&info));
        Ok(info)
    }

    /// Checks the login with `ping` and describes the server.
    pub(crate) fn connect(&self) -> Result<ServerInfo, ProviderError> {
        let reply = self.call("ping", &[])?;
        let mut info = reply.info();
        info.extensions = self.server_info()?.extensions.clone();
        Ok(info)
    }

    /// Only what is already known; never touches the network.
    pub(crate) fn cached_info(&self) -> Option<Arc<ServerInfo>> {
        self.info.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone()
    }

    /// A key is only sent to servers that announce they take it.
    fn ensure_auth_supported(&self) -> Result<(), ProviderError> {
        if matches!(self.auth, Auth::ApiKey(_)) && !self.server_info()?.supports("apiKeyAuthentication") {
            return Err(ProviderError::Other(
                "este servidor no admite claves de API; usa tu contraseña".into(),
            ));
        }
        Ok(())
    }

    /// Asks the server for the first bytes of `url` to learn whether it can seek.
    pub(crate) fn probe_ranges(&self, url: &str) -> Result<RangeProbe, ProviderError> {
        let mut response = self
            .agent
            .get(url)
            .header("Range", "bytes=0-0")
            .call()
            .map_err(|error| transport_error("stream", &error))?;
        let status = response.status().as_u16();
        let header = |name: &str| {
            response
                .headers()
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(|value| value.trim().to_string())
        };
        let content_type = header("content-type").unwrap_or_default().to_ascii_lowercase();
        let accepts_ranges = header("accept-ranges").is_some_and(|value| value.eq_ignore_ascii_case("bytes"));
        let content_range = header("content-range");
        let content_length = header("content-length").and_then(|value| value.parse::<u64>().ok());

        // Subsonic reports a bad id or a bad login in the body of a 200.
        if content_type.contains("json") || content_type.contains("xml") {
            let body = response
                .body_mut()
                .with_config()
                .limit(MAX_ERROR_BODY_BYTES)
                .read_to_string()
                .unwrap_or_default();
            return match parse_reply(status, &body) {
                Err(error) => Err(error),
                Ok(_) => Err(ProviderError::Unavailable(MSG_NOT_SUBSONIC.into())),
            };
        }
        match status {
            206 => Ok(RangeProbe { total_len: content_range.as_deref().and_then(range_total) }),
            200 if accepts_ranges && content_length.is_some() => Ok(RangeProbe { total_len: content_length }),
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
}

/// `bytes 0-0/6556160` -> `6556160`.
fn range_total(content_range: &str) -> Option<u64> {
    content_range.rsplit_once('/')?.1.trim().parse().ok()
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
    log::debug!("subsonic: {endpoint} failed: {detail}");
    ProviderError::Network(detail.into())
}

/// Reads the `subsonic-response` envelope of an HTTP answer.
fn parse_reply(http_status: u16, body: &str) -> Result<Reply, ProviderError> {
    let envelope = serde_json::from_str::<Value>(body).ok().and_then(|value| match value {
        Value::Object(mut root) => match root.remove("subsonic-response") {
            Some(Value::Object(inner)) => Some(inner),
            _ => None,
        },
        _ => None,
    });
    let Some(mut map) = envelope else {
        return Err(http_error(http_status));
    };
    match map.get("status").and_then(Value::as_str) {
        Some("ok") => Ok(Reply { map }),
        Some("failed") => {
            let code = map
                .remove("error")
                .and_then(|error| error.get("code").and_then(Value::as_i64))
                .unwrap_or(0);
            Err(api_error(code))
        }
        _ => Err(ProviderError::Unavailable(MSG_NOT_SUBSONIC.into())),
    }
}

/// An answer with no envelope: judge it by its HTTP status.
fn http_error(status: u16) -> ProviderError {
    match status {
        401 | 403 => ProviderError::SignedOut,
        429 => ProviderError::Unavailable("el servidor recibió demasiadas peticiones; intenta de nuevo en un rato".into()),
        500..=599 => ProviderError::Unavailable(format!("el servidor respondió con un error ({status})")),
        _ => ProviderError::Unavailable(MSG_NOT_SUBSONIC.into()),
    }
}

/// The Subsonic error codes (`error.code`). The server's own message is not used: it is meant
/// for developers and could echo what we sent.
fn api_error(code: i64) -> ProviderError {
    match code {
        40 | 41 | 42 | 44 => ProviderError::SignedOut,
        50 => ProviderError::Other("no tienes permiso para hacer esto en este servidor".into()),
        70 => ProviderError::NotFound,
        20 | 30 => ProviderError::Other("la versión de este servidor no es compatible".into()),
        other => ProviderError::Other(format!("el servidor respondió con el error {other}")),
    }
}

// ---------------------------------------------------------------- tokens and encoding

/// `md5(password + salt)` as the Subsonic login token.
pub(crate) fn token(password: &str, salt: &str) -> String {
    md5_hex(format!("{password}{salt}").as_bytes())
}

/// 16 lowercase hex characters, different on every run. A salt is a nonce, not a secret, so the
/// randomness of the standard library's hasher seeds is enough.
fn new_salt() -> String {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_nanos());
    let mut parts = [0u64; 2];
    for (index, part) in parts.iter_mut().enumerate() {
        *part = RandomState::new().hash_one((nanos, index, std::process::id()));
    }
    format!("{:016x}", parts[0] ^ parts[1].rotate_left(17))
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
