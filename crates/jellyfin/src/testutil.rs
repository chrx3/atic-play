//! Test helpers: a tiny local HTTP server that plays a Jellyfin server from the fixtures in
//! `tests/fixtures`. Nothing here touches the network beyond 127.0.0.1.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

pub const PASSWORD: &str = "sesame-test-password";
pub const API_KEY: &str = "KEY-test-0123456789";
pub const USERNAME: &str = "ana";
pub const USER_ID: &str = "4ed1b8b42a7c4ea682f0fe5d08d4e278";
pub const TOKEN: &str = "TOKEN-test-0123456789abcdef";

/// The fixture `tests/fixtures/<name>.json`.
macro_rules! fixture {
    ($name:literal) => {
        include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/", $name, ".json"))
    };
}

/// The body of the login answer, with the token of the fake server. The shape comes from
/// the `auth` fixture.
pub fn auth_body() -> String {
    let mut value: serde_json::Value = serde_json::from_str(fixture!("auth")).unwrap();
    value["AccessToken"] = serde_json::Value::String(TOKEN.to_string());
    value["User"]["Id"] = serde_json::Value::String(USER_ID.to_string());
    value.to_string()
}

#[derive(Clone, Debug)]
pub struct Request {
    /// Without the query, e.g. `/Audio/abc/Lyrics`.
    pub path: String,
    pub method: String,
    pub query: Vec<(String, String)>,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    /// The last two path segments without percent-encoding, e.g. `["Audio", "abc", "Lyrics"]`.
    pub fn segments(&self) -> Vec<String> {
        self.path.split('/').filter(|part| !part.is_empty()).map(percent_decode).collect()
    }

    pub fn param(&self, name: &str) -> Option<&str> {
        self.query.iter().find(|(key, _)| key == name).map(|(_, value)| value.as_str())
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(key, _)| key.eq_ignore_ascii_case(name)).map(|(_, value)| value.as_str())
    }

    /// The token of the `Authorization: MediaBrowser …, Token="…"` header, if any.
    pub fn token(&self) -> Option<String> {
        self.header("authorization").and_then(|value| {
            value.rsplit_once("Token=\"")?.1.strip_suffix('"').map(str::to_string)
        })
    }

    /// Whether the request carries the login (header token or the cover `api_key`).
    /// Both the session token and a real API key open the fake server.
    pub fn is_logged_in(&self) -> bool {
        let logged = |value: Option<&str>| value == Some(TOKEN) || value == Some(API_KEY);
        logged(self.token().as_deref()) || logged(self.param("api_key"))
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

    /// A Jellyfin-like server answering from the fixtures, with the login checked. `extra`
    /// can answer first (for the stream or for a failure).
    pub fn jellyfin(extra: impl Fn(&Request) -> Option<Response> + Send + Sync + 'static) -> Self {
        Self::start(move |request| {
            let segments = request.segments();
            // The login call checks the user and the password.
            if segments == ["Users", "AuthenticateByName"] {
                let body = String::from_utf8_lossy(&request.body).to_string();
                return if body.contains(USERNAME) && body.contains(PASSWORD) {
                    Response::json(&auth_body())
                } else {
                    Response::status(401)
                };
            }
            if segments == ["System", "Info", "Public"] {
                return extra(request).unwrap_or_else(|| Response::json(fixture!("public_info")));
            }
            if !request.is_logged_in() {
                return Response::status(401);
            }
            extra(request).unwrap_or_else(|| fixture_response(request))
        })
    }

    pub fn requests(&self) -> Vec<Request> {
        self.requests.lock().unwrap().clone()
    }

    pub fn requests_to(&self, path: &str) -> Vec<Request> {
        self.requests().into_iter().filter(|request| request.path == path).collect()
    }
}

/// An address where nothing listens.
pub fn closed_port_url() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    url
}

fn fixture_response(request: &Request) -> Response {
    let segments = request.segments();
    let matches = |method: &str, path: &str| request.method == method && request.path == path;
    if matches("GET", "/Users/Me") {
        return Response::json(fixture!("user_me"));
    }
    if matches("GET", "/Items") {
        return items_response(request);
    }
    if segments.len() == 2 && segments[0] == "Items" {
        return item_response(&segments[1]);
    }
    if segments.len() == 3 && segments[0] == "Items" && segments[2] == "Similar" {
        return Response::json(fixture!("similar"));
    }
    if segments.len() == 3 && segments[0] == "Audio" && segments[2] == "Lyrics" {
        return lyrics_response(&segments[1]);
    }
    if segments.len() == 3 && segments[0] == "Playlists" && segments[2] == "Items" {
        return playlist_items_response(request);
    }
    if segments == ["Playlists"] && request.method == "POST" {
        return Response::json(fixture!("playlist_created"));
    }
    if segments.len() == 2 && segments[0] == "UserFavoriteItems" {
        return Response::status(200);
    }
    if request.path == "/Sessions/Playing"
        || request.path == "/Sessions/Playing/Progress"
        || request.path == "/Sessions/Playing/Stopped"
    {
        return Response::status(204);
    }
    Response::status(404)
}

fn items_response(request: &Request) -> Response {
    let include = request.param("includeItemTypes").unwrap_or("");
    if request.param("searchTerm").is_some() {
        return Response::json(fixture!("search"));
    }
    if request.param("parentId").is_some() {
        return paged(request, fixture!("album_tracks"));
    }
    if request.param("filters") == Some("IsPlayed") {
        return paged(request, fixture!("audio"));
    }
    if request.param("isFavorite") == Some("true") {
        return paged(request, fixture!("audio"));
    }
    if include.contains("Audio") {
        return paged(request, fixture!("audio"));
    }
    if include.contains("MusicAlbum") {
        return paged(request, fixture!("albums"));
    }
    if include.contains("MusicArtist") {
        return paged(request, fixture!("artists"));
    }
    if include.contains("Playlist") {
        return paged(request, fixture!("playlists"));
    }
    Response::json(r#"{"Items":[],"TotalRecordCount":0}"#)
}

/// The fake server only holds one page: the first page answers the fixture, later ones are empty.
fn paged(request: &Request, fixture: &str) -> Response {
    let start: usize = request.param("startIndex").and_then(|value| value.parse().ok()).unwrap_or(0);
    if start > 0 {
        return Response::json(r#"{"Items":[],"TotalRecordCount":0}"#);
    }
    Response::json(fixture)
}

fn item_response(id: &str) -> Response {
    match id {
        "f21ea9ece4e6e26ec26ebfb81b82ad78" => Response::json(fixture!("album")),
        "9ebcc113abb3ee375dbf1d68c9576ed5" => Response::json(fixture!("artist")),
        _ => {
            let audio: serde_json::Value = serde_json::from_str(fixture!("audio")).unwrap();
            match audio["Items"].as_array().and_then(|items| items.iter().find(|item| item["Id"] == id)) {
                Some(song) => Response::json(&song.to_string()),
                None => Response::status(404),
            }
        }
    }
}

fn lyrics_response(id: &str) -> Response {
    match id {
        "84f8c616561f3d3d5c82ae6796be204b" => Response::json(fixture!("lyrics")),
        _ => Response::status(404),
    }
}

fn playlist_items_response(request: &Request) -> Response {
    if request.method == "POST" {
        return Response::status(204);
    }
    paged(request, fixture!("playlist_items"))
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
    let header_end = data.windows(4).position(|window| window == b"\r\n\r\n")?;
    let text = String::from_utf8_lossy(&data[..header_end]).to_string();
    let mut lines = text.lines();
    let mut request_line = lines.next()?.split_whitespace();
    let (method, target) = (request_line.next()?.to_string(), request_line.next()?.to_string());
    let content_length: usize =
        text.lines().filter_map(|line| line.split_once(':')).find(|(name, _)| name.trim().eq_ignore_ascii_case("content-length")).and_then(
            |(_, value)| value.trim().parse().ok(),
        ).unwrap_or(0);
    let mut body = data[header_end + 4..].to_vec();
    while body.len() < content_length {
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    body.truncate(content_length);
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
    Some(Request { path: path.to_string(), method, query, headers, body })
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
