//! HTTP plumbing: one shared agent, the anonymous visitor id and the JSON POST helper.
//!
//! Everything is blocking, so callers must run it on a background thread.

use std::sync::RwLock;
use std::time::{Duration, Instant};

use serde_json::{Map, Value};

use crate::auth::{self, Auth};
use crate::retry::{self, Failed, Failure};
use crate::{Error, Result};

/// User agent of the web client. Also used to bootstrap `sw.js_data`.
pub(crate) const WEB_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) \
     Chrome/131.0.0.0 Safari/537.36";

/// `WEB_REMIX` version used if `sw.js_data` does not tell us the current one.
const FALLBACK_WEB_VERSION: &str = "1.20261104.00.00";

const SW_JS_DATA: &str = "https://music.youtube.com/sw.js_data";
const API_ROOT: &str = "https://music.youtube.com/youtubei/v1";
const ORIGIN: &str = "https://music.youtube.com";

/// Refuse to buffer more than this from one API response.
const MAX_RESPONSE_BYTES: u64 = 64 * 1024 * 1024;

/// Whole-request budget. Every call made through [`Http`] is a small JSON exchange (the audio
/// bytes are downloaded by another crate), so this is much shorter than a stream download.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// The session data is not re-fetched more often than this, so a persistent failure cannot
/// turn every call into two requests.
const MIN_REFRESH_INTERVAL: Duration = Duration::from_secs(15);

/// Which inner client we pretend to be.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClientKind {
    /// Browser on music.youtube.com (`WEB_REMIX`).
    Web,
    /// Meta Quest VR app: direct, un-ciphered audio URLs.
    AndroidVr,
    /// Apple Vision Pro app: the fallback when the VR client is rejected.
    VisionOs,
    /// Smart TV client: last resort.
    Tv,
}

/// One `clientName` / `clientVersion` pair and the headers that go with it.
#[derive(Clone, Copy)]
pub(crate) struct ClientSpec {
    pub(crate) name: &'static str,
    /// Numeric id, sent as `X-YouTube-Client-Name`.
    pub(crate) id: &'static str,
    /// Empty means "the `WEB_REMIX` version discovered at startup".
    pub(crate) version: &'static str,
    pub(crate) user_agent: &'static str,
    pub(crate) kind: ClientKind,
}

/// The browser client used for search, browse and next.
pub(crate) const WEB: ClientSpec = ClientSpec {
    name: "WEB_REMIX",
    id: "67",
    version: "",
    user_agent: WEB_USER_AGENT,
    kind: ClientKind::Web,
};

const ANDROID_VR: ClientSpec = ClientSpec {
    name: "ANDROID_VR",
    id: "28",
    version: "1.65.10",
    user_agent: "com.google.android.apps.youtube.vr.oculus/1.65.10 (Linux; U; Android 12L; \
                 eureka-user Build/SQ3A.220605.009.A1) gzip",
    kind: ClientKind::AndroidVr,
};

const VISIONOS: ClientSpec = ClientSpec {
    name: "VISIONOS",
    id: "101",
    version: "1.03.00",
    user_agent: "Mozilla/5.0 (VisionOS; 1.3; Vision Pro) AppleWebKit/605.1.15 (KHTML, like \
                 Gecko) Version/17.4 Safari/605.1.15",
    kind: ClientKind::VisionOs,
};

const TVHTML5: ClientSpec = ClientSpec {
    name: "TVHTML5",
    id: "7",
    version: "7.20250101.19.00",
    user_agent: "Mozilla/5.0 (ChromiumStylePlatform) Cobalt/Version",
    kind: ClientKind::Tv,
};

/// Clients to try, in order, when we need a direct audio URL.
///
/// The order matters: the `ANDROID_VR` URLs stop serving data after about a megabyte (the
/// `n` parameter of the URL is not transformed, so YouTube throttles the download), which is
/// not enough for a whole song. The other clients serve the whole file.
pub(crate) const PLAYER_CLIENTS: [ClientSpec; 3] = [VISIONOS, TVHTML5, ANDROID_VR];

/// What the web client needs to introduce itself, fetched from `sw.js_data`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Session {
    /// Empty when `sw.js_data` could not be read. The web endpoints accept that and answer with
    /// a fresh id, which [`Http::adopt_visitor`] picks up.
    visitor_data: String,
    web_version: String,
    /// True when these are backup values because `sw.js_data` failed; the next call tries again.
    fallback: bool,
}

impl Session {
    fn backup() -> Self {
        Self {
            visitor_data: String::new(),
            web_version: FALLBACK_WEB_VERSION.to_string(),
            fallback: true,
        }
    }
}

struct SessionState {
    session: Session,
    /// When the session data was last requested (successfully or not).
    refreshed_at: Instant,
}

/// Small HTTP client shared by every call of a [`crate::Client`].
pub(crate) struct Http {
    agent: ureq::Agent,
    /// Behind a lock because the client is shared (`Arc`) and the data can be refreshed.
    state: RwLock<SessionState>,
    language: String,
    region: String,
    /// Present when the client was built with the cookies of a signed-in session.
    auth: Option<Auth>,
}

impl Http {
    /// Builds the client. A failing `sw.js_data` (after its retries) does not abort: the client
    /// starts with backup values and refreshes them on a later call.
    pub(crate) fn new(language: &str, region: &str, auth: Option<Auth>) -> Result<Self> {
        let language = default_language(language);
        let region = default_region(region);
        let agent = build_agent();
        // The cookies go along so the visitor id belongs to the signed-in session too.
        let (session, refreshed_at) =
            match bootstrap(&agent, &language, &region, auth.as_ref(), true) {
                Ok((visitor_data, web_version)) => {
                    log::debug!("visitor id ready ({} bytes)", visitor_data.len());
                    (
                        Session {
                            visitor_data,
                            web_version,
                            fallback: false,
                        },
                        Instant::now(),
                    )
                }
                Err(err) => {
                    log::warn!("could not fetch the session data, using backup values: {err}");
                    // Let the first call try once more instead of waiting out the interval.
                    let now = Instant::now();
                    (
                        Session::backup(),
                        now.checked_sub(MIN_REFRESH_INTERVAL).unwrap_or(now),
                    )
                }
            };
        Ok(Self {
            agent,
            state: RwLock::new(SessionState {
                session,
                refreshed_at,
            }),
            language,
            region,
            auth,
        })
    }

    pub(crate) fn is_signed_in(&self) -> bool {
        self.auth.is_some()
    }

    /// GETs `url` as the signed-in browser: the ping that makes YouTube add a song to the
    /// account's history. Never retried (a second delivery would count the song twice), and
    /// refused for anything but https youtube.com, since it carries the account's cookies.
    /// Does nothing when there is no session.
    pub(crate) fn get_signed(&self, url: &str) -> Result<()> {
        let Some(auth) = self.auth.as_ref() else {
            return Ok(());
        };
        if !crate::parse::is_youtube_https(url) {
            return Err(Error::Parse("la dirección de seguimiento no es de YouTube".to_string()));
        }
        let authorization = auth.authorization(auth::now_seconds());
        self.agent
            .get(url)
            .header("Cookie", auth.cookies())
            .header("Authorization", authorization.as_str())
            .header("X-Goog-AuthUser", "0")
            .header("Origin", ORIGIN)
            .header("Referer", "https://music.youtube.com/")
            .header("User-Agent", WEB_USER_AGENT)
            .call()
            .map_err(|err| transport_failure("playback", &err).error)?;
        Ok(())
    }

    fn session(&self) -> Session {
        self.state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .session
            .clone()
    }

    /// Fetches `sw.js_data` again, once and without retries, unless that was done very recently.
    /// Returns true when the session data was replaced.
    fn refresh_session(&self, reason: &str) -> bool {
        {
            let mut state = self
                .state
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.refreshed_at.elapsed() < MIN_REFRESH_INTERVAL {
                return false;
            }
            state.refreshed_at = Instant::now();
        }

        log::debug!("refreshing the session data: {reason}");
        match bootstrap(
            &self.agent,
            &self.language,
            &self.region,
            self.auth.as_ref(),
            false,
        ) {
            Ok((visitor_data, web_version)) => {
                let mut state = self
                    .state
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                state.session = Session {
                    visitor_data,
                    web_version,
                    fallback: false,
                };
                true
            }
            Err(err) => {
                log::debug!("the session data could not be refreshed: {err}");
                false
            }
        }
    }

    /// When the web client answers with a visitor id other than the one it sent, the server did
    /// not accept ours (it was empty, stale or invalid) and issued a new one: keep that one.
    ///
    /// Only the web client is looked at: the player clients are always answered with an id of
    /// their own. A signed-in session keeps its id unless it has none.
    fn adopt_visitor(&self, kind: ClientKind, used: &Session, answer: &Value) {
        if kind != ClientKind::Web {
            return;
        }
        let Some(new) = replacement_visitor(answer, &used.visitor_data) else {
            return;
        };
        if self.auth.is_some() && !used.visitor_data.is_empty() {
            return;
        }
        let mut state = self
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.session.visitor_data == used.visitor_data {
            log::debug!("the server issued a new visitor id; using it");
            state.session.visitor_data = new;
        }
    }

    /// POSTs one read-only `youtubei` request and returns the parsed JSON body.
    ///
    /// Reads are idempotent, so timeouts, network errors, 429 and 5xx are retried a couple of
    /// times with backoff. Use [`Http::post_write`] for anything that changes the account.
    pub(crate) fn post(
        &self,
        endpoint: &str,
        client: &ClientSpec,
        body: Map<String, Value>,
    ) -> Result<Value> {
        self.post_with(endpoint, client, body, true)
    }

    /// Like [`Http::post`] for requests that change the account: never retried, because a second
    /// delivery could add a song twice or create two playlists.
    pub(crate) fn post_write(
        &self,
        endpoint: &str,
        client: &ClientSpec,
        body: Map<String, Value>,
    ) -> Result<Value> {
        self.post_with(endpoint, client, body, false)
    }

    fn post_with(
        &self,
        endpoint: &str,
        client: &ClientSpec,
        body: Map<String, Value>,
        idempotent: bool,
    ) -> Result<Value> {
        if self.session().fallback {
            self.refresh_session("the startup data was missing");
        }

        let mut refreshed = false;
        loop {
            let session = self.session();
            let outcome = retry::run(idempotent, std::thread::sleep, retry::random_jitter, |_| {
                self.send_once(endpoint, client, &body, &session)
            });

            match outcome {
                Ok(answer) => {
                    if client.kind != ClientKind::Web {
                        log::debug!("{endpoint} answered by the {} client", client.name);
                    }
                    self.adopt_visitor(client.kind, &session, &answer);
                    return Ok(answer);
                }
                Err(failed)
                    if failed.failure == Failure::SessionRejected && idempotent && !refreshed =>
                {
                    // The server did not like our session data: get a new one and ask again.
                    refreshed = true;
                    if !self.refresh_session(&format!("{endpoint} was rejected")) {
                        return Err(failed.error);
                    }
                }
                Err(failed) => return Err(failed.error),
            }
        }
    }

    /// One attempt: send, read the whole answer, turn the status into a [`Failed`] or the JSON.
    fn send_once(
        &self,
        endpoint: &str,
        client: &ClientSpec,
        body: &Map<String, Value>,
        session: &Session,
    ) -> std::result::Result<Value, Failed> {
        let version = if client.version.is_empty() {
            session.web_version.as_str()
        } else {
            client.version
        };

        let mut payload = Map::new();
        payload.insert(
            "context".to_string(),
            Value::Object(self.context(client, version, &session.visitor_data)),
        );
        for (key, value) in body {
            payload.insert(key.clone(), value.clone());
        }

        let url = format!("{API_ROOT}/{endpoint}?prettyPrint=false");
        let mut request = self
            .agent
            .post(&url)
            .header("Content-Type", "application/json")
            .header("X-Goog-Api-Format-Version", "1")
            .header("X-YouTube-Client-Name", client.id)
            .header("X-YouTube-Client-Version", version)
            .header("Origin", ORIGIN)
            .header("X-Origin", ORIGIN)
            .header("Referer", "https://music.youtube.com/")
            .header("Accept-Language", self.accept_language())
            .header("User-Agent", client.user_agent);
        if !session.visitor_data.is_empty() {
            request = request.header("X-Goog-Visitor-Id", session.visitor_data.as_str());
        }

        // The browser client carries the account; the audio clients stay anonymous.
        let signed = client.kind == ClientKind::Web && self.auth.is_some();
        if let (true, Some(auth)) = (signed, self.auth.as_ref()) {
            let authorization = auth.authorization(auth::now_seconds());
            request = request
                .header("Cookie", auth.cookies())
                .header("Authorization", authorization.as_str())
                .header("X-Goog-AuthUser", "0");
        }

        let response = request
            .send_json(Value::Object(payload))
            .map_err(|err| transport_failure(endpoint, &err))?;

        let status = response.status().as_u16();
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .and_then(retry::parse_retry_after);
        let text = response
            .into_body()
            .with_config()
            .limit(MAX_RESPONSE_BYTES)
            .read_to_string()
            .map_err(|err| transport_failure(endpoint, &err))?;

        if let Some(failed) =
            failure_for_response(endpoint, status, client.kind, signed, retry_after, &text)
        {
            return Err(failed);
        }

        serde_json::from_str(&text)
            .map_err(|err| Failed::permanent(Error::Parse(format!("{endpoint}: {err}"))))
    }

    fn context(
        &self,
        client: &ClientSpec,
        version: &str,
        visitor_data: &str,
    ) -> Map<String, Value> {
        let mut ctx_client = Map::new();
        ctx_client.insert("clientName".into(), Value::from(client.name));
        ctx_client.insert("clientVersion".into(), Value::from(version));
        ctx_client.insert("hl".into(), Value::from(self.language.as_str()));
        ctx_client.insert("gl".into(), Value::from(self.region.as_str()));
        if !visitor_data.is_empty() {
            ctx_client.insert("visitorData".into(), Value::from(visitor_data));
        }

        match client.kind {
            ClientKind::Web => {}
            ClientKind::AndroidVr => {
                ctx_client.insert("osName".into(), Value::from("Android"));
                ctx_client.insert("osVersion".into(), Value::from("12L"));
                ctx_client.insert("androidSdkVersion".into(), Value::from(32));
                ctx_client.insert("deviceMake".into(), Value::from("Oculus"));
                ctx_client.insert("deviceModel".into(), Value::from("Quest 3"));
            }
            ClientKind::VisionOs => {
                ctx_client.insert("osName".into(), Value::from("visionOS"));
                ctx_client.insert("osVersion".into(), Value::from("1.3"));
                ctx_client.insert("deviceMake".into(), Value::from("Apple"));
                ctx_client.insert("deviceModel".into(), Value::from("Vision Pro"));
            }
            ClientKind::Tv => {
                ctx_client.insert("platform".into(), Value::from("TV"));
            }
        }

        let mut context = Map::new();
        context.insert("client".into(), Value::Object(ctx_client));
        context
    }

    fn accept_language(&self) -> String {
        format!("{}-{},{};q=0.9", self.language, self.region, self.language)
    }
}

fn build_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(REQUEST_TIMEOUT))
        .timeout_connect(Some(CONNECT_TIMEOUT))
        // We want to read the error body instead of ureq turning 4xx into an opaque error.
        .http_status_as_error(false)
        .user_agent(WEB_USER_AGENT)
        .build()
        .into()
}

/// Fetches the session data: `visitorData` plus the current `WEB_REMIX` version.
///
/// With `may_retry` it makes up to [`retry::MAX_ATTEMPTS`] tries; without it, exactly one.
fn bootstrap(
    agent: &ureq::Agent,
    language: &str,
    region: &str,
    auth: Option<&Auth>,
    may_retry: bool,
) -> Result<(String, String)> {
    retry::run(may_retry, std::thread::sleep, retry::random_jitter, |_| {
        fetch_session_data(agent, language, region, auth)
    })
    .map_err(|failed| failed.error)
}

/// One request to `sw.js_data`.
fn fetch_session_data(
    agent: &ureq::Agent,
    language: &str,
    region: &str,
    auth: Option<&Auth>,
) -> std::result::Result<(String, String), Failed> {
    let accept_language = format!("{language}-{region},{language};q=0.9");
    let mut request = agent
        .get(SW_JS_DATA)
        .header("Accept-Language", accept_language.as_str())
        .header("User-Agent", WEB_USER_AGENT);
    if let Some(auth) = auth {
        request = request.header("Cookie", auth.cookies());
    }
    let response = request
        .call()
        .map_err(|err| transport_failure("visitor id", &err))?;

    let status = response.status().as_u16();
    let retry_after = response
        .headers()
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .and_then(retry::parse_retry_after);
    let text = response
        .into_body()
        .with_config()
        .limit(4 * 1024 * 1024)
        .read_to_string()
        .map_err(|err| transport_failure("visitor id", &err))?;

    if !(200..300).contains(&status) {
        return Err(status_failure("visitor id", status, retry_after, &text));
    }

    let data: Value = serde_json::from_str(strip_anti_xssi(&text))
        .map_err(|err| Failed::permanent(Error::Parse(format!("visitor id: {err}"))))?;

    let visitor_data = find_visitor_data(&data).ok_or_else(|| {
        Failed::permanent(Error::Parse(
            "visitor id: sw.js_data did not contain a visitorData".to_string(),
        ))
    })?;
    let web_version =
        find_client_version(&data).unwrap_or_else(|| FALLBACK_WEB_VERSION.to_string());

    Ok((visitor_data, web_version))
}

/// Maps a `ureq` failure (no HTTP answer at all) to the retry policy and the public error.
fn transport_failure(context: &str, err: &ureq::Error) -> Failed {
    let timed_out = match err {
        ureq::Error::Timeout(_) => true,
        ureq::Error::Io(io) => matches!(
            io.kind(),
            std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
        ),
        _ => false,
    };
    if timed_out {
        return Failed {
            failure: Failure::Timeout,
            retry_after: None,
            error: Error::Timeout(format!("{context}: {err}")),
        };
    }

    let transient = matches!(
        err,
        ureq::Error::Io(_) | ureq::Error::HostNotFound | ureq::Error::ConnectionFailed
    );
    Failed {
        failure: if transient {
            Failure::Transport
        } else {
            Failure::Permanent
        },
        retry_after: None,
        error: Error::Network(format!("{context}: {err}")),
    }
}

/// Maps a non-success HTTP status to the retry policy and the public error.
fn status_failure(context: &str, status: u16, retry_after: Option<Duration>, body: &str) -> Failed {
    let failure = if retry::is_retryable_status(status) {
        Failure::Status(status)
    } else {
        Failure::Permanent
    };
    let error = match status {
        408 => Error::Timeout(format!("{context}: HTTP 408")),
        429 => Error::RateLimited { retry_after },
        _ => Error::Network(format!("{context}: HTTP {status}: {}", snippet(body))),
    };
    Failed {
        failure,
        retry_after,
        error,
    }
}

/// Decides what an API answer means. `None` is success.
///
/// A 401/403 only means "signed out" when the request carried the account's cookies. An
/// anonymous request that is refused is an IP block, a bot check or a bad visitor id: signing
/// in would not help, so it must not look like a session problem to the app.
fn failure_for_response(
    endpoint: &str,
    status: u16,
    kind: ClientKind,
    signed: bool,
    retry_after: Option<Duration>,
    body: &str,
) -> Option<Failed> {
    if (200..300).contains(&status) {
        return None;
    }

    if status == 401 || status == 403 {
        // The player clients have their own anonymous auth, so their 401/403 stay ordinary
        // network errors (the caller moves on to the next client).
        let error = match (kind, signed) {
            (ClientKind::Web, true) => Error::SignedOut,
            (ClientKind::Web, false) => Error::Blocked(format!("{endpoint}: HTTP {status}")),
            _ => Error::Network(format!("{endpoint}: HTTP {status}: {}", snippet(body))),
        };
        return Some(Failed::permanent(error));
    }

    if status == 400 && is_failed_precondition(body) {
        return Some(Failed {
            failure: Failure::SessionRejected,
            retry_after: None,
            error: Error::Network(format!(
                "{endpoint}: HTTP 400: the server rejected the session data"
            )),
        });
    }

    Some(status_failure(endpoint, status, retry_after, body))
}

/// `{"error": {"status": "FAILED_PRECONDITION"}}`: what the API says when the request context
/// (client version, visitor data) is not acceptable.
fn is_failed_precondition(body: &str) -> bool {
    serde_json::from_str::<Value>(body).is_ok_and(|json| {
        json.get("error")
            .and_then(|error| error.get("status"))
            .and_then(Value::as_str)
            == Some("FAILED_PRECONDITION")
    })
}

/// The visitor id the server put in `responseContext`, when it differs from `current`.
fn replacement_visitor(answer: &Value, current: &str) -> Option<String> {
    let new = answer
        .get("responseContext")?
        .get("visitorData")?
        .as_str()?;
    // The same id can come percent-encoded or not.
    let canonical = |id: &str| id.replace("%3D", "=").trim_end_matches('=').to_string();
    (is_visitor_data(new) && canonical(new) != canonical(current)).then(|| new.to_string())
}

/// `sw.js_data` (and some other endpoints) prefix JSON with `)]}'` to defeat old XSS tricks.
pub(crate) fn strip_anti_xssi(text: &str) -> &str {
    let trimmed = text.trim_start();
    match trimmed.strip_prefix(")]}'") {
        Some(rest) => rest.trim_start(),
        None => trimmed,
    }
}

/// Walks the JSON looking for the anonymous visitor id, a base64url string starting with `Cg`.
///
/// `sw.js_data` carries the id in a positional array next to the client version (see the
/// `sw_js_data.json` fixture), so that shape is tried first: a blind sweep in key order could pick a
/// stray `Cg…` string from elsewhere in the document just because its key sorts first.
pub(crate) fn find_visitor_data(value: &Value) -> Option<String> {
    find_in_known_shape(value, is_visitor_data, is_client_version)
        .or_else(|| sweep(value, is_visitor_data))
}

/// Looks for the `WEB_REMIX` version, a string like `1.20260101.01.00`.
///
/// Like [`find_visitor_data`], the array that also holds the visitor id wins over the blind
/// sweep.
pub(crate) fn find_client_version(value: &Value) -> Option<String> {
    find_in_known_shape(value, is_client_version, is_visitor_data)
        .or_else(|| sweep(value, is_client_version))
}

/// The wanted string inside an array that also holds a companion of the known shape (the
/// visitor id travels next to the client version in `sw.js_data`). Arrays keep the document
/// order, so the first match there is the one the endpoint really sent.
fn find_in_known_shape(
    value: &Value,
    wanted: fn(&str) -> bool,
    companion: fn(&str) -> bool,
) -> Option<String> {
    match value {
        Value::Array(items) => {
            let has_companion = items
                .iter()
                .filter_map(|item| item.as_str())
                .any(companion);
            if has_companion
                && let Some(found) = items
                    .iter()
                    .filter_map(|item| item.as_str())
                    .find(|text| wanted(text))
            {
                return Some(found.to_string());
            }
            items.iter().find_map(|item| find_in_known_shape(item, wanted, companion))
        }
        Value::Object(map) => map
            .values()
            .find_map(|child| find_in_known_shape(child, wanted, companion)),
        _ => None,
    }
}

/// Every string of the document, in key order for objects, that has the wanted shape.
fn sweep(value: &Value, wanted: fn(&str) -> bool) -> Option<String> {
    match value {
        Value::String(text) => wanted(text).then(|| text.to_string()),
        Value::Array(items) => items.iter().find_map(|item| sweep(item, wanted)),
        Value::Object(map) => map.values().find_map(|item| sweep(item, wanted)),
        _ => None,
    }
}

fn is_visitor_data(text: &str) -> bool {
    // It is a URL-encoded base64 protobuf, so `%` and `=` show up when the id has padding.
    text.len() >= 30
        && text.len() <= 4096
        && text.starts_with("Cg")
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'%' | b'='))
}

fn is_client_version(text: &str) -> bool {
    let mut parts = text.split('.');
    let (Some(a), Some(b), Some(c), Some(d), None) = (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) else {
        return false;
    };
    !a.is_empty()
        && a.len() <= 3
        && a.bytes().all(|x| x.is_ascii_digit())
        && b.len() == 8
        && b.bytes().all(|x| x.is_ascii_digit())
        && c.len() == 2
        && c.bytes().all(|x| x.is_ascii_digit())
        && d.len() == 2
        && d.bytes().all(|x| x.is_ascii_digit())
}

fn default_language(language: &str) -> String {
    let language = language.trim();
    if language.is_empty() {
        "es".to_string()
    } else {
        language.to_lowercase()
    }
}

fn default_region(region: &str) -> String {
    let region = region.trim();
    if region.is_empty() {
        "CL".to_string()
    } else {
        region.to_uppercase()
    }
}

/// First line of an HTML/JSON error body, for error messages.
fn snippet(text: &str) -> String {
    let line = text.lines().next().unwrap_or("").trim();
    let mut out: String = line.chars().take(200).collect();
    if line.chars().count() > 200 {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn sw_js_data() -> Value {
        let raw = include_str!("../tests/fixtures/sw_js_data.json");
        serde_json::from_str(strip_anti_xssi(raw)).expect("the fixture is JSON after the prefix")
    }

    #[test]
    fn the_anti_xssi_prefix_is_removed() {
        assert_eq!(strip_anti_xssi(")]}'\n\n[[1]]"), "[[1]]");
        assert_eq!(strip_anti_xssi(")]}'[1]"), "[1]");
        assert_eq!(strip_anti_xssi("  [[1]]"), "[[1]]");
    }

    #[test]
    fn the_visitor_id_is_found_in_sw_js_data() {
        let data = sw_js_data();
        assert_eq!(
            find_visitor_data(&data).as_deref(),
            Some("CgtmYWtlLXZpc2l0b3ItaWQtb25seS1mb3ItdGVzdHM")
        );
    }

    #[test]
    fn the_web_client_version_is_found_in_sw_js_data() {
        let data = sw_js_data();
        assert_eq!(
            find_client_version(&data).as_deref(),
            Some("1.20261104.00.00")
        );
    }

    #[test]
    fn a_stray_id_that_sorts_first_does_not_win() {
        // In document order the real pair comes first, but its key sorts last: a blind sweep
        // in key order would pick the stray strings.
        let data = json!({
            "z": ["CgtmYWtlLXZpc2l0b3ItaWQtb25seS1mb3ItdGVzdHM", "1.20261104.00.00"],
            "a": "CgstcmF5LXRoaW5nLWVsc2V3aGVyZS1pbi10aGUtZG9jdW1lbnQ",
            "m": "9.99999999.99.99"
        });
        assert_eq!(
            find_visitor_data(&data).as_deref(),
            Some("CgtmYWtlLXZpc2l0b3ItaWQtb25seS1mb3ItdGVzdHM")
        );
        assert_eq!(
            find_client_version(&data).as_deref(),
            Some("1.20261104.00.00")
        );
    }

    #[test]
    fn client_version_shapes_are_checked() {
        assert!(is_client_version("1.20261104.00.00"));
        assert!(is_client_version("1.20000101.00.00"));
        assert!(!is_client_version("1.20261104.00"));
        assert!(!is_client_version("v1.20261104.00.00"));
        assert!(!is_client_version("1.2026110.00.00"));
        assert!(!is_client_version(""));
    }

    fn failure(
        status: u16,
        kind: ClientKind,
        signed: bool,
        retry_after: Option<Duration>,
        body: &str,
    ) -> Option<Failed> {
        failure_for_response("search", status, kind, signed, retry_after, body)
    }

    #[test]
    fn success_statuses_are_not_failures() {
        assert!(failure(200, ClientKind::Web, false, None, "{}").is_none());
        assert!(failure(204, ClientKind::Web, true, None, "").is_none());
    }

    #[test]
    fn a_refused_signed_in_call_means_signed_out() {
        for status in [401, 403] {
            let failed = failure(status, ClientKind::Web, true, None, "").unwrap();
            assert!(matches!(failed.error, Error::SignedOut), "{status}");
            assert_eq!(failed.failure, Failure::Permanent);
        }
    }

    #[test]
    fn a_refused_anonymous_call_is_blocked_not_signed_out() {
        for status in [401, 403] {
            let failed =
                failure(status, ClientKind::Web, false, None, "<html>captcha</html>").unwrap();
            match failed.error {
                Error::Blocked(message) => assert!(message.contains(&status.to_string())),
                other => panic!("expected Blocked, got {other:?}"),
            }
            assert_eq!(failed.failure, Failure::Permanent);
        }
    }

    #[test]
    fn a_refused_player_client_stays_a_network_error() {
        for kind in [ClientKind::AndroidVr, ClientKind::VisionOs, ClientKind::Tv] {
            let failed = failure(403, kind, false, None, "nope").unwrap();
            assert!(matches!(failed.error, Error::Network(_)));
        }
    }

    #[test]
    fn rate_limits_carry_the_servers_wait() {
        let wait = Some(Duration::from_secs(12));
        let failed = failure(429, ClientKind::Web, false, wait, "").unwrap();
        assert_eq!(failed.failure, Failure::Status(429));
        assert_eq!(failed.retry_after, wait);
        match failed.error {
            Error::RateLimited { retry_after } => assert_eq!(retry_after, wait),
            other => panic!("expected RateLimited, got {other:?}"),
        }
    }

    #[test]
    fn server_errors_are_retryable_network_errors() {
        for status in [500, 502, 503, 504] {
            let failed =
                failure(status, ClientKind::Web, false, None, "oops\nsecond line").unwrap();
            assert_eq!(failed.failure, Failure::Status(status));
            match failed.error {
                Error::Network(message) => {
                    assert!(message.contains(&format!("HTTP {status}")));
                    assert!(!message.contains("second line"));
                }
                other => panic!("expected Network, got {other:?}"),
            }
        }
    }

    #[test]
    fn other_client_errors_are_final() {
        for status in [400, 404, 410] {
            let failed = failure(status, ClientKind::Web, false, None, "{}").unwrap();
            assert_eq!(failed.failure, Failure::Permanent, "{status}");
            assert!(matches!(failed.error, Error::Network(_)));
        }
    }

    #[test]
    fn a_failed_precondition_means_the_session_data_was_rejected() {
        let body = r#"{"error":{"code":400,"status":"FAILED_PRECONDITION"}}"#;
        let failed = failure(400, ClientKind::Web, false, None, body).unwrap();
        assert_eq!(failed.failure, Failure::SessionRejected);

        // Any other 400 is an ordinary bad request.
        let other = r#"{"error":{"code":400,"status":"INVALID_ARGUMENT"}}"#;
        assert_eq!(
            failure(400, ClientKind::Web, false, None, other)
                .unwrap()
                .failure,
            Failure::Permanent
        );
        assert_eq!(
            failure(400, ClientKind::Web, false, None, "<html>")
                .unwrap()
                .failure,
            Failure::Permanent
        );
    }

    #[test]
    fn request_timeouts_are_timeouts() {
        let failed = failure(408, ClientKind::Web, false, None, "").unwrap();
        assert!(matches!(failed.error, Error::Timeout(_)));
        assert_eq!(failed.failure, Failure::Status(408));
    }

    #[test]
    fn transport_errors_are_classified_for_retrying() {
        let timeout = transport_failure("x", &ureq::Error::Timeout(ureq::Timeout::Global));
        assert_eq!(timeout.failure, Failure::Timeout);
        assert!(matches!(timeout.error, Error::Timeout(_)));

        let io_timeout = transport_failure(
            "x",
            &ureq::Error::Io(std::io::Error::from(std::io::ErrorKind::TimedOut)),
        );
        assert_eq!(io_timeout.failure, Failure::Timeout);

        let reset = transport_failure(
            "x",
            &ureq::Error::Io(std::io::Error::from(std::io::ErrorKind::ConnectionReset)),
        );
        assert_eq!(reset.failure, Failure::Transport);
        assert!(matches!(reset.error, Error::Network(_)));

        for err in [ureq::Error::HostNotFound, ureq::Error::ConnectionFailed] {
            assert_eq!(transport_failure("x", &err).failure, Failure::Transport);
        }

        let bad = transport_failure("x", &ureq::Error::BadUri("nope".to_string()));
        assert_eq!(bad.failure, Failure::Permanent);
    }

    const VISITOR_A: &str = "CgtnTlNGX1U5ODhZSSipm7vYBjIKCgJDTBIEGgAgPkgB";
    const VISITOR_B: &str = "CgtvdEVmREozb1R1cyjwm7vYBjIKCgJDTBIEGgAgKg%3D%3D";

    #[test]
    fn a_visitor_id_the_server_issued_is_a_replacement() {
        let answer = json!({ "responseContext": { "visitorData": VISITOR_B } });
        assert_eq!(
            replacement_visitor(&answer, VISITOR_A).as_deref(),
            Some(VISITOR_B)
        );
        // Starting from nothing, any valid id is a replacement.
        assert_eq!(replacement_visitor(&answer, "").as_deref(), Some(VISITOR_B));
    }

    #[test]
    fn the_same_visitor_id_is_not_a_replacement() {
        let answer = json!({ "responseContext": { "visitorData": VISITOR_B } });
        assert_eq!(replacement_visitor(&answer, VISITOR_B), None);
        // Same id with the padding written the other way.
        let decoded = VISITOR_B.replace("%3D", "=");
        assert_eq!(replacement_visitor(&answer, &decoded), None);
        // An answer that says nothing keeps the current id.
        assert_eq!(
            replacement_visitor(&json!({ "responseContext": {} }), VISITOR_A),
            None
        );
        assert_eq!(replacement_visitor(&json!({}), VISITOR_A), None);
        // Garbage is not an id.
        let garbage = json!({ "responseContext": { "visitorData": "not an id" } });
        assert_eq!(replacement_visitor(&garbage, VISITOR_A), None);
    }

    fn http_with(visitor: &str, auth: Option<Auth>) -> Http {
        Http {
            agent: build_agent(),
            state: RwLock::new(SessionState {
                session: Session {
                    visitor_data: visitor.to_string(),
                    web_version: FALLBACK_WEB_VERSION.to_string(),
                    fallback: false,
                },
                refreshed_at: Instant::now(),
            }),
            language: "es".to_string(),
            region: "CL".to_string(),
            auth,
        }
    }

    fn issued(visitor: &str) -> Value {
        json!({ "responseContext": { "visitorData": visitor } })
    }

    #[test]
    fn an_anonymous_session_adopts_the_visitor_id_the_server_issues() {
        let http = http_with(VISITOR_A, None);
        let used = http.session();
        http.adopt_visitor(ClientKind::Web, &used, &issued(VISITOR_B));
        assert_eq!(http.session().visitor_data, VISITOR_B);
    }

    #[test]
    fn an_empty_visitor_id_is_filled_in_even_when_signed_in() {
        let auth = Auth::parse("SAPISID=abc; SID=def");
        assert!(auth.is_some());
        let http = http_with("", auth);
        let used = http.session();
        http.adopt_visitor(ClientKind::Web, &used, &issued(VISITOR_B));
        assert_eq!(http.session().visitor_data, VISITOR_B);
    }

    #[test]
    fn a_signed_in_session_keeps_its_visitor_id() {
        let http = http_with(VISITOR_A, Auth::parse("SAPISID=abc; SID=def"));
        let used = http.session();
        http.adopt_visitor(ClientKind::Web, &used, &issued(VISITOR_B));
        assert_eq!(http.session().visitor_data, VISITOR_A);
    }

    #[test]
    fn player_clients_never_change_the_visitor_id() {
        // They always answer with an id of their own.
        let http = http_with(VISITOR_A, None);
        let used = http.session();
        for kind in [ClientKind::AndroidVr, ClientKind::VisionOs, ClientKind::Tv] {
            http.adopt_visitor(kind, &used, &issued(VISITOR_B));
        }
        assert_eq!(http.session().visitor_data, VISITOR_A);
    }

    #[test]
    fn a_stale_answer_does_not_overwrite_a_newer_visitor_id() {
        let http = http_with(VISITOR_A, None);
        let stale = Session {
            visitor_data: "CgtzdGFsZS12aXNpdG9yLWlkLWZyb20tYW4tb2xkLXJlcXVlc3Q".to_string(),
            web_version: FALLBACK_WEB_VERSION.to_string(),
            fallback: false,
        };
        http.adopt_visitor(ClientKind::Web, &stale, &issued(VISITOR_B));
        assert_eq!(http.session().visitor_data, VISITOR_A);
    }

    #[test]
    fn the_backup_session_has_a_known_version_and_no_visitor_id() {
        let backup = Session::backup();
        assert!(backup.fallback);
        assert!(backup.visitor_data.is_empty());
        assert!(is_client_version(&backup.web_version));
    }

    #[test]
    fn the_refresh_is_throttled() {
        // `refreshed_at` is "just now", so no request is made and nothing changes.
        let http = http_with(VISITOR_A, None);
        assert!(!http.refresh_session("test"));
        assert_eq!(http.session().visitor_data, VISITOR_A);
    }

    #[test]
    fn the_web_context_omits_an_empty_visitor_id() {
        let http = http_with("", None);
        let context = http.context(&WEB, FALLBACK_WEB_VERSION, "");
        let client = context["client"].as_object().unwrap();
        assert!(!client.contains_key("visitorData"));
        assert_eq!(client["clientName"], "WEB_REMIX");

        let context = http.context(&WEB, FALLBACK_WEB_VERSION, VISITOR_A);
        assert_eq!(context["client"]["visitorData"], VISITOR_A);
    }

    #[test]
    fn short_visitor_like_strings_do_not_count() {
        assert!(!is_visitor_data("Cg"));
        assert!(!is_visitor_data("Cgsomething with spaces inside here"));
        assert!(is_visitor_data(
            "CgtmYWtlLXZpc2l0b3ItaWQtb25seS1mb3ItdGVzdHM"
        ));
        // Real ids come percent-encoded from sw.js_data.
        assert!(is_visitor_data(
            "CgtIZHQ2NC1fTnEtMCiAiNLXBjIKCgJDTBIEGgAgYEgBYqoCCqcCQ3RvQkNBVVNqQUVCUkQ%3D%3D"
        ));
    }
}
