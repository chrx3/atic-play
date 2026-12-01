//! Tidal login with OAuth 2.0 and PKCE (RFC 7636), for a desktop app.
//!
//! The app owns the flow: it asks for an [`authorize_url`], opens it in the browser itself,
//! then waits for the redirect with [`wait_for_code`] and trades the code with
//! [`exchange_code`]. This crate never opens a browser and never stores anything: [`Tokens`]
//! (reused from [`play_import::pkce`]) lives in memory and the caller (the keychain) keeps it.
//!
//! Only read-only scopes are ever asked for ([`READ_SCOPES`]): the import copies the user's
//! own collection and playlists, it never changes them.
//!
//! Endpoint facts below come from the official OpenAPI specification
//! (`tidal-api-oas.json`, version `2026.12.01.2`); redirect-uri policy is marked
//! `[no verificado]` because the developer portal is a single-page app that does not load
//! without JavaScript, so the registration rule could not be confirmed.
//!
//! Secrets (verifier, codes, tokens) never appear in `Debug`, logs or errors.

pub use play_import::pkce::{
    Tokens, challenge_s256, generate_state, generate_verifier, redirect_uri, wait_for_code, wait_for_code_on,
};
use play_import::ImportError;

/// Where the user grants access (from `securitySchemes.Authorization_Code_PKCE.flows`
/// in the official specification).
pub const AUTHORIZE_URL: &str = "https://login.tidal.com/authorize";
/// Where codes and refresh tokens are traded for access tokens (same source).
pub const TOKEN_URL: &str = "https://auth.tidal.com/v1/oauth2/token";
/// Only the user's own data, read-only. `collection.read` covers the `userCollection*`
/// reads, `playlists.read` the playlist catalogue reads and `user.read` the account read
/// (`GET /users/me`); every one of them is tier `THIRD_PARTY` in the specification, while
/// the legacy `r_usr`/`w_usr` scopes are tier `INTERNAL` and are never requested here.
/// Nothing is written back, and playback scopes are never requested either.
pub const READ_SCOPES: &str = "collection.read playlists.read user.read";
/// How long [`wait_for_code`] listens by default (~3 minutes for the user to log in).
pub const DEFAULT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);

const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);
const MAX_BODY_BYTES: u64 = 1024 * 1024;

/// The url the app opens in the browser. The app opens it; this crate only builds it.
///
/// Like the Spotify flow, the redirect is the loopback listener
/// `http://127.0.0.1:{port}/callback`. [no verificado]: the official portal
/// (https://developer.tidal.com/documentation) does not load without JavaScript, so it
/// could not be confirmed whether Tidal accepts loopback redirect URIs or only exact
/// registered URIs. If loopback is rejected at registration time, use the manual fallback:
/// register any URI the portal accepts and paste the resulting redirect address into
/// [`parse_callback_url`].
pub fn authorize_url(client_id: &str, port: u16, state: &str, challenge: &str) -> Result<String, ImportError> {
    if client_id.trim().is_empty() {
        return Err(ImportError::Config("falta el client id de Tidal".into()));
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

/// Reads the authorization `code` out of a redirect address the user pasted by hand.
///
/// Manual fallback for portals that do not accept the loopback listener: the caller shows
/// the user [`authorize_url`] with any registered redirect URI and asks them to paste the
/// full address the browser landed on. Only a `code` whose `state` equals `expected_state`
/// is accepted; anything else (a denial, another state, no code) is an error.
pub fn parse_callback_url(url: &str, expected_state: &str) -> Result<String, ImportError> {
    let query = url.split_once('?').map(|(_, query)| query).unwrap_or("");
    let mut code: Option<&str> = None;
    let mut state: Option<&str> = None;
    let mut denied = false;
    for pair in query.split('&') {
        let (key, value) = match pair.split_once('=') {
            Some(parts) => parts,
            None => continue,
        };
        match key {
            "code" => code = Some(value),
            "state" => state = Some(value),
            "error" => denied = value == "access_denied",
            _ => {}
        }
    }
    if denied {
        return Err(ImportError::Cancelled);
    }
    match (state, code) {
        (Some(state), Some(code)) if state == expected_state && !code.is_empty() => Ok(code.to_string()),
        _ => Err(ImportError::Parse("la respuesta del navegador no es válida".into())),
    }
}

/// Trades the authorization `code` for [`Tokens`] (PKCE: no client secret is sent).
///
/// The posted form (`grant_type`, `code`, `redirect_uri`, `client_id`, `code_verifier`)
/// follows standard OAuth 2.0 + PKCE. [no verificado]: the specification publishes the
/// token URL but not the accepted form fields, so a real login still has to confirm them.
pub fn exchange_code(
    client_id: &str,
    code: &str,
    verifier: &str,
    port: u16,
) -> Result<Tokens, ImportError> {
    exchange_code_with(TOKEN_URL, client_id, code, verifier, port)
}

/// Same as [`exchange_code`] against another token url. Only the tests use it.
pub fn exchange_code_with(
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

/// Trades the refresh token for new [`Tokens`], preferring the rotated refresh token when
/// the service sends one and keeping the old one otherwise.
pub fn refresh_tokens(client_id: &str, refresh_token: &str) -> Result<Tokens, ImportError> {
    refresh_tokens_with(TOKEN_URL, client_id, refresh_token)
}

/// Same as [`refresh_tokens`] against another token url. Only the tests use it.
pub fn refresh_tokens_with(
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
    // A missing refresh token means no rotation: the old one stays valid.
    if tokens.refresh_token().is_none() {
        Ok(Tokens::new(
            tokens.access_token().to_string(),
            Some(refresh_token.to_string()),
            tokens.expires_at,
        ))
    } else {
        Ok(tokens)
    }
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
        200..=299 => tokens_of(&body),
        400 | 401 => Err(ImportError::Unauthorized),
        429 => Err(ImportError::RateLimited { retry_after_secs: retry_after_secs(response) }),
        500..=599 => Err(ImportError::Unavailable("el login falló; intenta de nuevo".into())),
        _ => Err(ImportError::Parse("el login no se entendió".into())),
    }
}

/// Parses a token endpoint answer (`access_token`, `expires_in`, …) without ever
/// exposing the secrets. The access token lifetime is not documented in the
/// specification ([no verificado]), so a missing `expires_in` assumes one hour.
fn tokens_of(body: &str) -> Result<Tokens, ImportError> {
    let mut value: serde_json::Value =
        serde_json::from_str(body).map_err(|_| ImportError::Parse("el token no es válido".into()))?;
    let map = value.as_object_mut().ok_or_else(|| ImportError::Parse("el token no es válido".into()))?;
    let access = map
        .remove("access_token")
        .and_then(|value| value.as_str().map(str::to_string))
        .filter(|token| !token.is_empty())
        .ok_or_else(|| ImportError::Parse("falta el token de acceso".into()))?;
    let expires_in = map.remove("expires_in").and_then(|value| value.as_u64()).unwrap_or(3600);
    let refresh = map
        .remove("refresh_token")
        .and_then(|value| value.as_str().map(str::to_string))
        .filter(|token| !token.is_empty());
    let expires_at = std::time::SystemTime::now() + std::time::Duration::from_secs(expires_in);
    Ok(Tokens::new(access, refresh, expires_at))
}

fn retry_after_secs(response: &ureq::http::Response<ureq::Body>) -> u64 {
    response
        .headers()
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|secs| *secs > 0)
        .unwrap_or(5)
}

/// A short, fixed description of a transport failure. The `ureq` text can carry the url
/// (and with it the token), so it is never used.
fn transport_error(error: ureq::Error) -> ImportError {
    use ureq::Error;
    let detail = match error {
        Error::Timeout(_) => return ImportError::Timeout,
        Error::HostNotFound => "no se encontró el servidor",
        Error::ConnectionFailed => "no se pudo conectar con el servidor",
        Error::Io(io) if io.kind() == std::io::ErrorKind::ConnectionRefused => "el servidor rechazó la conexión",
        Error::Io(_) => "se cortó la conexión con el servidor",
        Error::Tls(_) => "falló la conexión segura; revisa el certificado",
        Error::BadUri(_) | Error::Http(_) => "la dirección no es válida",
        other if other.to_string().to_ascii_lowercase().contains("certificate") => {
            "falló la conexión segura; revisa el certificado"
        }
        _ => "no se pudo hablar con el servicio",
    };
    log::debug!("tidal: request failed: {detail}");
    ImportError::Network(detail.into())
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
    const QUERY: AsciiSet = CONTROLS.add(b' ').add(b'"').add(b'#').add(b'<').add(b'>').add(b'`').add(b'?').add(b'{')
        .add(b'}').add(b'/').add(b':').add(b';').add(b'=').add(b'&').add(b'$').add(b'+').add(b',').add(b'@');
    utf8_percent_encode(value, &QUERY).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::AtomicBool;
    use std::thread;
    use std::time::Duration;

    // ------------------------------------------------------------ PKCE reuse

    #[test]
    fn reuses_the_rfc7636_vector_from_play_import() {
        // The exact example of RFC 7636, Appendix B.
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert_eq!(challenge_s256(verifier), "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
    }

    #[test]
    fn authorize_url_points_at_tidal_with_read_only_scopes() {
        let url = authorize_url("my-client", 51234, "state-9", "challenge-9").unwrap();
        assert!(url.starts_with("https://login.tidal.com/authorize?"));
        assert!(url.contains("client_id=my-client"));
        assert!(url.contains("127.0.0.1"));
        assert!(url.contains("51234"));
        assert!(!url.contains("localhost"));
        assert!(url.contains("code_challenge_method=S256"));
        assert!(url.contains("collection.read"));
        assert!(url.contains("playlists.read"));
        assert!(url.contains("user.read"));
        assert!(!url.contains("playlists.write"));
        assert!(!url.contains("collection.write"));
        assert!(!url.contains("playback"));
        assert!(authorize_url("  ", 1, "s", "c").is_err());
        assert!(authorize_url("id", 1, "", "c").is_err());
    }

    // ------------------------------------------------------------ manual fallback

    #[test]
    fn pasted_callback_accepts_the_code_with_the_right_state() {
        let code = parse_callback_url("https://mi.app/ya?code=code-1&state=state-1", "state-1").unwrap();
        assert_eq!(code, "code-1");
    }

    #[test]
    fn pasted_callback_rejects_denials_and_wrong_states() {
        assert_eq!(
            parse_callback_url("https://mi.app/ya?error=access_denied&state=s", "s").unwrap_err(),
            ImportError::Cancelled
        );
        assert!(
            parse_callback_url("https://mi.app/ya?code=c&state=other", "expected").is_err()
        );
        assert!(parse_callback_url("https://mi.app/ya?state=s", "s").is_err());
    }

    // ------------------------------------------------------------ token endpoint

    /// A fake token endpoint that answers exactly one connection per entry of `answers`,
    /// then stops. Each wait for a connection is bounded so a test can fail but never hang.
    fn token_server_sequence(
        answers: Vec<(u16, &'static str)>,
    ) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://127.0.0.1:{}/oauth2/token", listener.local_addr().unwrap().port());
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
        let (url, worker) = token_server_sequence(vec![(
            200,
            r#"{"access_token":"abc","token_type":"Bearer","expires_in":3600,"refresh_token":"r"}"#,
        )]);
        let tokens = exchange_code_with(&url, "client", "code", "verifier", 1234).unwrap();
        assert_eq!(tokens.access_token(), "abc");
        assert_eq!(tokens.refresh_token(), Some("r"));
        assert!(!tokens.needs_refresh());
        worker.join().unwrap();
    }

    #[test]
    fn exchange_rejects_a_bad_code_without_secrets() {
        let (url, worker) = token_server_sequence(vec![(400, r#"{"error":"invalid_grant"}"#)]);
        let error = exchange_code_with(&url, "client", "bad", "verifier", 1).unwrap_err();
        assert_eq!(error, ImportError::Unauthorized);
        assert!(!format!("{error:?}").contains("bad"));
        worker.join().unwrap();
    }

    #[test]
    fn refresh_prefers_the_rotated_token_and_keeps_the_old_one() {
        let (url, worker) = token_server_sequence(vec![(
            200,
            r#"{"access_token":"abc","expires_in":3600,"refresh_token":"nuevo"}"#,
        )]);
        let tokens = refresh_tokens_with(&url, "client", "viejo").unwrap();
        assert_eq!(tokens.refresh_token(), Some("nuevo"));
        worker.join().unwrap();

        let (url, worker) =
            token_server_sequence(vec![(200, r#"{"access_token":"abc","expires_in":3600}"#)]);
        let tokens = refresh_tokens_with(&url, "client", "viejo").unwrap();
        // No rotation in the answer: the caller keeps using its own.
        assert_eq!(tokens.refresh_token(), Some("viejo"));
        worker.join().unwrap();
    }

    // ------------------------------------------------------------ loopback listener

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
    fn callback_times_out_instead_of_hanging() {
        let listener = free_listener();
        let worker = thread::spawn(move || {
            wait_for_code_on(&listener, "s", Duration::from_millis(300), &AtomicBool::new(false))
        });
        assert_eq!(worker.join().unwrap().unwrap_err(), ImportError::Timeout);
    }
}
