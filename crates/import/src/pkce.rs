//! Spotify login with OAuth 2.0 and PKCE (RFC 7636), for a desktop app.
//!
//! The app owns the flow: it asks for an [`authorize_url`], opens it in the browser itself,
//! then calls [`wait_for_code`] for the redirect and [`exchange_code`] for the tokens. This
//! crate never opens a browser and never stores anything: [`Tokens`] live in memory and the
//! caller (the keychain) keeps them.
//!
//! Only read-only scopes are ever asked for ([`READ_SCOPES`]): the import copies the user's
//! own playlists and library, it never changes them.
//!
//! Secrets (verifier, codes, tokens) never appear in `Debug`, logs or errors.

use std::fmt;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;

use crate::error::{ImportError, transport_error};

/// Where the user grants access.
pub const AUTHORIZE_URL: &str = "https://accounts.spotify.com/authorize";
/// Where codes and refresh tokens are traded for access tokens.
pub const TOKEN_URL: &str = "https://accounts.spotify.com/api/token";
/// Only the user's own data, read-only. Never write scopes.
pub const READ_SCOPES: &str =
    "playlist-read-private playlist-read-collaborative user-library-read user-follow-read";
/// Path of the local redirect inside [`redirect_uri`].
pub const CALLBACK_PATH: &str = "/callback";
/// How long [`wait_for_code`] listens by default (~3 minutes for the user to log in).
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(180);
/// Refresh this far ahead of the expiry so a page walk never runs dry.
const REFRESH_MARGIN: Duration = Duration::from_secs(60);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_BODY_BYTES: u64 = 1024 * 1024;
const MAX_REQUEST_BYTES: usize = 16 * 1024;

/// The tokens of one login. Memory only: whoever calls [`exchange_code`] stores them
/// (the keychain) and passes them back in.
#[derive(Clone)]
pub struct Tokens {
    access_token: String,
    refresh_token: Option<String>,
    /// When the access token stops working.
    pub expires_at: SystemTime,
    token_type: String,
}

impl Tokens {
    pub fn new(
        access_token: String,
        refresh_token: Option<String>,
        expires_at: SystemTime,
    ) -> Self {
        Self { access_token, refresh_token, expires_at, token_type: "Bearer".into() }
    }

    pub fn access_token(&self) -> &str {
        &self.access_token
    }

    pub fn refresh_token(&self) -> Option<&str> {
        self.refresh_token.as_deref()
    }

    /// The value of the `Authorization` header for API calls.
    pub fn authorization(&self) -> String {
        format!("{} {}", self.token_type, self.access_token)
    }

    /// True when the token already expired or will within the next minute.
    pub fn needs_refresh(&self) -> bool {
        SystemTime::now() + REFRESH_MARGIN >= self.expires_at
    }

    /// Parses a token endpoint answer (`access_token`, `expires_in`, …).
    pub(crate) fn from_value(mut value: serde_json::Value) -> Result<Self, ImportError> {
        let map = value.as_object_mut().ok_or_else(|| ImportError::Parse("el token no es válido".into()))?;
        let access = map
            .remove("access_token")
            .and_then(|value| value.as_str().map(str::to_string))
            .filter(|token| !token.is_empty())
            .ok_or_else(|| ImportError::Parse("falta el token de acceso".into()))?;
        let token_type = map
            .remove("token_type")
            .and_then(|value| value.as_str().map(str::to_string))
            .unwrap_or_else(|| "Bearer".into());
        let expires_in = map
            .remove("expires_in")
            .and_then(|value| value.as_u64())
            .unwrap_or(3600);
        let refresh = map
            .remove("refresh_token")
            .and_then(|value| value.as_str().map(str::to_string))
            .filter(|token| !token.is_empty());
        let expires_at = SystemTime::now() + Duration::from_secs(expires_in);
        Ok(Self { access_token: access, refresh_token: refresh, expires_at, token_type })
    }

    /// The same tokens with a rotated refresh token (Spotify may send a new one).
    pub(crate) fn rotated(mut self, refresh: Option<String>) -> Self {
        if refresh.is_some() {
            self.refresh_token = refresh;
        }
        self
    }
}

impl fmt::Debug for Tokens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Tokens")
            .field("access_token", &"<redacted>")
            .field("refresh_token", &self.refresh_token.as_ref().map(|_| "<redacted>"))
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// `http://127.0.0.1:{port}/callback`: numeric IP on purpose, `localhost` may resolve
/// to IPv6 and Spotify must see the same address that is registered.
pub fn redirect_uri(port: u16) -> String {
    format!("http://127.0.0.1:{port}{CALLBACK_PATH}")
}

/// A random verifier of 43 url-safe characters (RFC 7636 allows 43–128).
pub fn generate_verifier() -> Result<String, ImportError> {
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes)
        .map_err(|_| ImportError::Unavailable("no se pudo generar el código de acceso".into()))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

/// `BASE64URL(SHA256(verifier))`, the RFC 7636 Appendix B vector included in the tests.
pub fn challenge_s256(verifier: &str) -> String {
    use sha2::{Digest, Sha256};
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// The url the app opens in the browser. The app opens it; this crate only builds it.
pub fn authorize_url(client_id: &str, port: u16, state: &str, challenge: &str) -> Result<String, ImportError> {
    if client_id.trim().is_empty() {
        return Err(ImportError::Config("falta el client id de Spotify".into()));
    }
    if state.is_empty() || state.len() > 128 {
        return Err(ImportError::Config("el estado de la sesión no es válido".into()));
    }
    Ok(format!(
        "{AUTHORIZE_URL}?response_type=code&client_id={}&redirect_uri={}&scope={}&state={}&code_challenge_method=S256&code_challenge={}",
        encode(client_id),
        encode(&redirect_uri(port)),
        encode(READ_SCOPES),
        encode(state),
        encode(challenge),
    ))
}

/// A random `state` to tie the redirect to the request that started it.
pub fn generate_state() -> Result<String, ImportError> {
    generate_verifier()
}

/// Waits for the browser redirect on `127.0.0.1:port` and answers the authorization `code`.
///
/// Binds the port itself. Refuses anything whose `state` differs from `expected_state`,
/// skips stray requests (favicons…), honors `cancel` and gives up after `timeout`.
pub fn wait_for_code(
    port: u16,
    expected_state: &str,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<String, ImportError> {
    let listener = TcpListener::bind(format!("127.0.0.1:{port}"))
        .map_err(|_| ImportError::Unavailable("no se pudo escuchar la respuesta del navegador".into()))?;
    wait_for_code_on(&listener, expected_state, timeout, cancel)
}

/// Same as [`wait_for_code`] on a listener the caller bound (lets tests use port 0).
pub fn wait_for_code_on(
    listener: &TcpListener,
    expected_state: &str,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<String, ImportError> {
    listener
        .set_nonblocking(true)
        .map_err(|_| ImportError::Unavailable("no se pudo escuchar la respuesta del navegador".into()))?;
    let deadline = SystemTime::now() + timeout;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(ImportError::Cancelled);
        }
        if SystemTime::now() >= deadline {
            return Err(ImportError::Timeout);
        }
        match listener.accept() {
            Ok((stream, _)) => {
                let _ = stream.set_nonblocking(false);
                if let Some(code) = handle_connection(stream, expected_state)? {
                    return Ok(code);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

/// Serves one browser connection. `Ok(None)` means "stray request, keep waiting".
fn handle_connection(mut stream: std::net::TcpStream, expected_state: &str) -> Result<Option<String>, ImportError> {
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .map_err(|_| ImportError::Network("se cortó la conexión con el navegador".into()))?;
    let mut raw = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => {
                raw.extend_from_slice(&chunk[..read]);
                if raw.len() >= MAX_REQUEST_BYTES || end_of_headers(&raw) {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let request = parse_path(&raw).unwrap_or_default();
    let (path, query) = match request.split_once('?') {
        Some(parts) => parts,
        None => (request.as_str(), ""),
    };
    if path != CALLBACK_PATH {
        let _ = stream.write_all(&http_response(404, "No hay nada aquí; vuelve a la página de Atic Play."));
        return Ok(None);
    }
    let params = query_params(query);
    if let Some(error) = params.iter().find_map(|(key, value)| (*key == "error").then_some(*value)) {
        let _ = stream.write_all(&http_response(200, "Se canceló el acceso; puedes cerrar esta pestaña."));
        return Err(match error {
            "access_denied" => ImportError::Cancelled,
            _ => ImportError::Unauthorized,
        });
    }
    let state = params.iter().find_map(|(key, value)| (*key == "state").then_some(*value));
    let code = params.iter().find_map(|(key, value)| (*key == "code").then_some(*value));
    match (state, code) {
        (Some(state), Some(code)) if state == expected_state && !code.is_empty() => {
            let _ = stream.write_all(&http_response(
                200,
                "¡Listo! Ya puedes volver a Atic Play; esta pestaña se puede cerrar.",
            ));
            Ok(Some(code.to_string()))
        }
        _ => {
            let _ = stream.write_all(&http_response(200, "Esta respuesta no es válida; vuelve a intentarlo."));
            Err(ImportError::Parse("la respuesta del navegador no es válida".into()))
        }
    }
}

fn end_of_headers(raw: &[u8]) -> bool {
    raw.windows(4).any(|window| window == b"\r\n\r\n")
}

fn parse_path(raw: &[u8]) -> Option<String> {
    let mut headers = [httparse::EMPTY_HEADER; 16];
    let mut parsed = httparse::Request::new(&mut headers);
    if !matches!(parsed.parse(raw), Ok(httparse::Status::Complete(_))) {
        return None;
    }
    (parsed.method == Some("GET")).then(|| parsed.path.unwrap_or_default().to_string())
}

fn query_params(query: &str) -> Vec<(&str, &str)> {
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .collect()
}

fn http_response(status: u16, message: &str) -> Vec<u8> {
    let body = format!(
        "<!doctype html><html lang=\"es\"><meta charset=\"utf-8\"><body style=\"font-family:sans-serif\">\
         <p>{message}</p></body></html>"
    );
    format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        if status == 200 { "OK" } else { "Not Found" },
        body.len(),
    )
    .into_bytes()
}

/// Trades the authorization `code` for [`Tokens`] (PKCE: no client secret is sent).
pub fn exchange_code(
    token_url: &str,
    client_id: &str,
    code: &str,
    verifier: &str,
    port: u16,
) -> Result<Tokens, ImportError> {
    let agent = agent();
    let mut response = agent
        .post(token_url)
        .send_form([
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", &redirect_uri(port)),
            ("client_id", client_id),
            ("code_verifier", verifier),
        ])
        .map_err(transport_error)?;
    token_answer(&mut response)
}

/// Trades the refresh token for new [`Tokens`], keeping the old refresh token when the
/// service does not rotate it.
pub fn refresh_tokens(
    token_url: &str,
    client_id: &str,
    refresh_token: &str,
) -> Result<Tokens, ImportError> {
    let agent = agent();
    let mut response = agent
        .post(token_url)
        .send_form([("grant_type", "refresh_token"), ("refresh_token", refresh_token), ("client_id", client_id)])
        .map_err(transport_error)?;
    let status = response.status().as_u16();
    if status == 400 || status == 401 {
        return Err(ImportError::Unauthorized);
    }
    let tokens = token_answer(&mut response)?;
    // Spotify rotates the refresh token; when it does not, the old one stays valid.
    Ok(tokens.rotated(Some(refresh_token.to_string())))
}

fn token_answer(response: &mut ureq::http::Response<ureq::Body>) -> Result<Tokens, ImportError> {
    let status = response.status().as_u16();
    let body = response
        .body_mut()
        .with_config()
        .limit(MAX_BODY_BYTES)
        .read_to_string()
        .map_err(|_| ImportError::Network("se cortó la respuesta del login".into()))?;
    match status {
        200..=299 => serde_json::from_str(&body)
            .map_err(|_| ImportError::Parse("el token no es válido".into()))
            .and_then(Tokens::from_value),
        400 | 401 => Err(ImportError::Unauthorized),
        429 => Err(ImportError::RateLimited { retry_after_secs: crate::error::retry_after_secs(response) }),
        500..=599 => Err(ImportError::Unavailable("el login falló; intenta de nuevo".into())),
        _ => Err(ImportError::Parse("el login no se entendió".into())),
    }
}

fn agent() -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .user_agent(concat!("atic-play-import/", env!("CARGO_PKG_VERSION")))
        .timeout_global(Some(REQUEST_TIMEOUT))
        .http_status_as_error(false)
        .build();
    ureq::Agent::new_with_config(config)
}

fn encode(value: &str) -> String {
    use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
    const QUERY: &AsciiSet = &CONTROLS.add(b' ').add(b'"').add(b'#').add(b'<').add(b'>').add(b'`').add(b'?').add(b'{')
        .add(b'}').add(b'/').add(b':').add(b';').add(b'=').add(b'&').add(b'$').add(b'+').add(b',').add(b'@');
    utf8_percent_encode(value, QUERY).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpStream;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::thread;
    use std::time::Duration;

    // ------------------------------------------------------------ RFC 7636

    #[test]
    fn rfc7636_appendix_b_vector() {
        // The exact example of RFC 7636, Appendix B.
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert_eq!(challenge_s256(verifier), "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
    }

    #[test]
    fn verifier_is_43_url_safe_chars() {
        let verifier = generate_verifier().unwrap();
        assert_eq!(verifier.len(), 43);
        assert!(verifier.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'));
        // No two runs agree.
        assert_ne!(generate_verifier().unwrap(), verifier);
    }

    #[test]
    fn authorize_url_points_at_spotify_with_pkce() {
        let url = authorize_url("my-client", 51234, "state-9", "challenge-9").unwrap();
        assert!(url.starts_with("https://accounts.spotify.com/authorize?"));
        assert!(url.contains("client_id=my-client"));
        assert!(url.contains("127.0.0.1"));
        assert!(url.contains("51234"));
        assert!(!url.contains("localhost"));
        assert!(url.contains("code_challenge_method=S256"));
        assert!(url.contains("playlist-read-private"));
        assert!(!url.contains("playlist-modify"));
        assert!(authorize_url("  ", 1, "s", "c").is_err());
        assert!(authorize_url("id", 1, "", "c").is_err());
    }

    #[test]
    fn tokens_hide_secrets_in_debug() {
        let tokens = Tokens::new("abc".into(), Some("def".into()), SystemTime::now() + Duration::from_secs(60));
        let debug = format!("{tokens:?}");
        assert!(!debug.contains("abc"));
        assert!(!debug.contains("def"));
        assert!(debug.contains("<redacted>"));
    }

    #[test]
    fn tokens_need_a_refresh_a_minute_before_expiring() {
        let soon = Tokens::new("a".into(), None, SystemTime::now() + Duration::from_secs(59));
        assert!(soon.needs_refresh());
        let later = Tokens::new("a".into(), None, SystemTime::now() + Duration::from_secs(3600));
        assert!(!later.needs_refresh());
    }

    // ------------------------------------------------------------ callback

    fn free_listener() -> TcpListener {
        TcpListener::bind("127.0.0.1:0").unwrap()
    }

    fn get(listener_port: u16, target: &str) -> TcpStream {
        let mut stream = TcpStream::connect(format!("127.0.0.1:{listener_port}")).unwrap();
        write!(stream, "GET {target} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").unwrap();
        stream
    }

    fn read_all(mut stream: TcpStream) -> String {
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut out = String::new();
        let _ = stream.read_to_string(&mut out);
        out
    }

    #[test]
    fn callback_accepts_the_code_with_the_right_state() {
        let listener = free_listener();
        let port = listener.local_addr().unwrap().port();
        let worker = thread::spawn(move || {
            wait_for_code_on(&listener, "state-1", Duration::from_secs(10), &AtomicBool::new(false))
        });
        thread::sleep(Duration::from_millis(50));
        let answer = read_all(get(port, "/callback?code=code-1&state=state-1"));
        assert!(answer.contains("200 OK"));
        assert!(answer.contains("Atic Play"));
        assert_eq!(worker.join().unwrap().unwrap(), "code-1");
    }

    #[test]
    fn callback_rejects_the_wrong_state() {
        let listener = free_listener();
        let port = listener.local_addr().unwrap().port();
        let worker = thread::spawn(move || {
            wait_for_code_on(&listener, "expected", Duration::from_secs(10), &AtomicBool::new(false))
        });
        thread::sleep(Duration::from_millis(50));
        let mut client = get(port, "/callback?code=c&state=other");
        client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut out = String::new();
        let _ = client.read_to_string(&mut out);
        assert!(worker.join().unwrap().is_err());
    }

    #[test]
    fn callback_skips_stray_requests_and_times_out() {
        let listener = free_listener();
        let port = listener.local_addr().unwrap().port();
        let worker = thread::spawn(move || {
            wait_for_code_on(&listener, "s", Duration::from_millis(300), &AtomicBool::new(false))
        });
        thread::sleep(Duration::from_millis(50));
        let answer = read_all(get(port, "/favicon.ico"));
        assert!(answer.contains("404"));
        assert_eq!(worker.join().unwrap().unwrap_err(), ImportError::Timeout);
    }

    #[test]
    fn callback_honors_cancellation() {
        let listener = free_listener();
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancel);
        let worker = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            flag.store(true, Ordering::Relaxed);
            wait_for_code_on(&listener, "s", Duration::from_secs(10), &flag)
        });
        assert_eq!(worker.join().unwrap().unwrap_err(), ImportError::Cancelled);
    }

    #[test]
    fn denied_access_is_a_cancel_and_other_errors_reject() {
        for (query, expected) in
            [("/callback?error=access_denied&state=s", ImportError::Cancelled), ("/callback?error=boom&state=s", ImportError::Unauthorized)]
        {
            let listener = free_listener();
            let port = listener.local_addr().unwrap().port();
            let worker =
                thread::spawn(move || wait_for_code_on(&listener, "s", Duration::from_secs(10), &AtomicBool::new(false)));
            thread::sleep(Duration::from_millis(50));
            let _ = read_all(get(port, query));
            assert_eq!(worker.join().unwrap().unwrap_err(), expected);
        }
    }

    // ------------------------------------------------------------ token endpoint

    fn token_server(status: u16, body: &'static str) -> (String, thread::JoinHandle<()>) {
        token_server_sequence(vec![(status, body)])
    }

    /// A fake token endpoint that answers exactly one connection per entry of `answers`, then
    /// stops. Each wait for a connection is bounded so a test can fail but never hang.
    fn token_server_sequence(
        answers: Vec<(u16, &'static str)>,
    ) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://127.0.0.1:{}/api/token", listener.local_addr().unwrap().port());
        let worker = thread::spawn(move || {
            for (status, body) in answers {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            if std::time::Instant::now() > deadline {
                                return;
                            }
                            thread::sleep(std::time::Duration::from_millis(10));
                        }
                        Err(_) => return,
                    }
                };
                stream.set_nonblocking(false).unwrap();
                stream.set_read_timeout(Some(std::time::Duration::from_secs(5))).ok();
                let mut raw = [0u8; 4096];
                let _ = stream.read(&mut raw);
                let answer = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(answer.as_bytes());
            }
        });
        (url, worker)
    }

    #[test]
    fn exchange_trades_a_code_for_tokens() {
        let (url, worker) = token_server(
            200,
            r#"{"access_token":"abc","token_type":"Bearer","expires_in":3600,"refresh_token":"r","scope":"user-library-read"}"#,
        );
        let tokens = exchange_code(&url, "client", "code", "verifier", 1234).unwrap();
        assert_eq!(tokens.access_token(), "abc");
        assert_eq!(tokens.refresh_token(), Some("r"));
        assert!(!tokens.needs_refresh());
        worker.join().unwrap();
    }

    #[test]
    fn exchange_rejects_a_bad_code_without_secrets() {
        let (url, worker) = token_server(400, r#"{"error":"invalid_grant"}"#);
        let error = exchange_code(&url, "client", "bad", "verifier", 1).unwrap_err();
        assert_eq!(error, ImportError::Unauthorized);
        assert!(!format!("{error:?}").contains("bad"));
        worker.join().unwrap();
    }

    #[test]
    fn refresh_keeps_the_old_token_when_the_service_does_not_rotate() {
        let (url, worker) = token_server(200, r#"{"access_token":"abc","expires_in":3600}"#);
        // The fake server answers the same body twice; the second call is never needed here.
        let _ = worker;
        let tokens = refresh_tokens(&url, "client", "old-refresh").unwrap();
        // No rotation in the answer: the caller keeps using its own.
        assert_eq!(tokens.refresh_token(), Some("old-refresh"));
        assert_eq!(tokens.access_token(), "abc");
    }
}
