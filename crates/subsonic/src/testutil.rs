//! Test helpers: a tiny local HTTP server that plays a Subsonic server from the fixtures in
//! `tests/fixtures`. Nothing here touches the network beyond 127.0.0.1.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

use crate::client::token;
use crate::md5::md5_hex;

pub const PASSWORD: &str = "sesame-test-password";
pub const API_KEY: &str = "KEY-test-0123456789";
pub const USERNAME: &str = "ana";

/// The fixture `tests/fixtures/<name>.json`.
macro_rules! fixture {
    ($name:literal) => {
        include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/", $name, ".json"))
    };
}

#[derive(Clone, Debug)]
pub struct Request {
    /// Without the query, e.g. `/rest/stream.view`.
    pub path: String,
    pub query: Vec<(String, String)>,
    pub headers: Vec<(String, String)>,
}

impl Request {
    pub fn endpoint(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or("").trim_end_matches(".view")
    }

    pub fn param(&self, name: &str) -> Option<&str> {
        self.query.iter().find(|(key, _)| key == name).map(|(_, value)| value.as_str())
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(key, _)| key.eq_ignore_ascii_case(name)).map(|(_, value)| value.as_str())
    }

    /// Whether the request carries any login parameter.
    pub fn has_secret_params(&self) -> bool {
        ["u", "t", "s", "p", "apiKey"].iter().any(|name| self.param(name).is_some())
    }
}

pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn json(body: &str) -> Self {
        Self {
            status: 200,
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: body.as_bytes().to_vec(),
        }
    }

    pub fn status(status: u16) -> Self {
        Self { status, headers: Vec::new(), body: Vec::new() }
    }

    pub fn audio(status: u16, body: &[u8]) -> Self {
        Self { status, headers: vec![("Content-Type".into(), "audio/mpeg".into())], body: body.to_vec() }
    }

    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }
}

pub struct FakeServer {
    pub url: String,
    requests: Arc<Mutex<Vec<Request>>>,
}

impl FakeServer {
    pub fn start(handler: impl Fn(&Request) -> Response + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("the socket opens");
        let url = format!("http://{}", listener.local_addr().expect("the socket has an address"));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let handler = Arc::new(handler);
        let seen = Arc::clone(&requests);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let handler = Arc::clone(&handler);
                let seen = Arc::clone(&seen);
                std::thread::spawn(move || {
                    let Some(request) = read_request(&mut stream) else { return };
                    seen.lock().unwrap().push(request.clone());
                    let response = handler(&request);
                    let mut head = format!("HTTP/1.1 {} X\r\nConnection: close\r\n", response.status);
                    if !response.headers.iter().any(|(name, _)| name.eq_ignore_ascii_case("content-length")) {
                        head.push_str(&format!("Content-Length: {}\r\n", response.body.len()));
                    }
                    for (name, value) in &response.headers {
                        head.push_str(&format!("{name}: {value}\r\n"));
                    }
                    head.push_str("\r\n");
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.write_all(&response.body);
                    let _ = stream.flush();
                });
            }
        });
        Self { url, requests }
    }

    /// A Navidrome-like server answering from the fixtures, with the login checked. `extra`
    /// can answer first (for the stream or for a failure).
    pub fn navidrome(extra: impl Fn(&Request) -> Option<Response> + Send + Sync + 'static) -> Self {
        Self::start(move |request| {
            let endpoint = request.endpoint();
            if endpoint != "getOpenSubsonicExtensions" && !login_ok(request) {
                return Response::json(fixture!("error_40"));
            }
            extra(request).unwrap_or_else(|| fixture_response(endpoint))
        })
    }

    pub fn requests(&self) -> Vec<Request> {
        self.requests.lock().unwrap().clone()
    }

    pub fn requests_to(&self, endpoint: &str) -> Vec<Request> {
        self.requests().into_iter().filter(|request| request.endpoint() == endpoint).collect()
    }
}

/// An address where nothing listens.
pub fn closed_port_url() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    url
}

fn login_ok(request: &Request) -> bool {
    if let Some(key) = request.param("apiKey") {
        return key == API_KEY && request.param("u").is_none();
    }
    match (request.param("u"), request.param("t"), request.param("s")) {
        (Some(USERNAME), Some(sent), Some(salt)) => sent == token(PASSWORD, salt) && sent == md5_hex(format!("{PASSWORD}{salt}").as_bytes()),
        _ => false,
    }
}

fn fixture_response(endpoint: &str) -> Response {
    Response::json(match endpoint {
        "ping" | "star" | "unstar" | "updatePlaylist" | "scrobble" => fixture!("ping"),
        "getOpenSubsonicExtensions" => fixture!("extensions"),
        "search3" => fixture!("search3"),
        "getAlbum" => fixture!("album"),
        "getArtist" => fixture!("artist"),
        "getArtists" => fixture!("artists"),
        "getPlaylists" => fixture!("playlists"),
        "getPlaylist" | "createPlaylist" => fixture!("playlist"),
        "getStarred2" => fixture!("starred2"),
        "getAlbumList2" => fixture!("albumlist"),
        "getLyricsBySongId" => fixture!("lyrics_empty"),
        "getTopSongs" => r#"{"subsonic-response":{"status":"ok","version":"1.16.1","topSongs":{}}}"#,
        "getSong" => return song_response(),
        _ => r#"{"subsonic-response":{"status":"failed","version":"1.16.1","error":{"code":0,"message":"unknown"}}}"#,
    })
}

/// `getSong` for any id: the first song of the album fixture.
fn song_response() -> Response {
    let album: serde_json::Value = serde_json::from_str(fixture!("album")).unwrap();
    let song = album["subsonic-response"]["album"]["song"][0].clone();
    Response::json(&serde_json::json!({"subsonic-response": {"status": "ok", "version": "1.16.1", "song": song}}).to_string())
}

fn read_request(stream: &mut std::net::TcpStream) -> Option<Request> {
    let mut data = Vec::new();
    let mut chunk = [0u8; 2048];
    while !data.windows(4).any(|window| window == b"\r\n\r\n") {
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 {
            return None;
        }
        data.extend_from_slice(&chunk[..read]);
    }
    let text = String::from_utf8_lossy(&data).to_string();
    let mut lines = text.lines();
    let target = lines.next()?.split_whitespace().nth(1)?.to_string();
    let (path, query) = target.split_once('?').unwrap_or((&target, ""));
    let query = query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            (percent_decode(key), percent_decode(value))
        })
        .collect();
    let headers = lines
        .take_while(|line| !line.is_empty())
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_string(), value.trim().to_string()))
        .collect();
    Some(Request { path: path.to_string(), query, headers })
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let Ok(value) = u8::from_str_radix(&text[index + 1..index + 3], 16)
        {
            out.push(value);
            index += 3;
            continue;
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}
