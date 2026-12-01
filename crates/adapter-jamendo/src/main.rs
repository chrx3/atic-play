//! Example external adapter: Jamendo Creative Commons music.
//!
//! A third-party style adapter: it only depends on `serde`, `serde_json` and `ureq`,
//! speaks JSON-RPC 2.0 over stdio, and reads its configuration only from its manifest
//! arguments, `ATIC_DATA_DIR` and the protocol itself (never from the user environment).
//!
//! Endpoints used (read-only, documented at https://developer.jamendo.com/v3.0):
//! `/v3.0/tracks/`, `/v3.0/albums/`, `/v3.0/artists/`, `/v3.0/playlists/` and their
//! `tracks`/`albums` sub-entities, always over HTTPS with the user's own `client_id`.
//! No client id is shipped with this adapter: every user registers their own free one
//! at https://devportal.jamendo.com and enters it through the guided `auth.*` login.
//! The id is stored in `ATIC_DATA_DIR/jamendo.json` with owner-only permissions.
//!
//! Production manifests pass no arguments; `--api-base` (or `ATIC_ADAPTER_API_BASE`
//! together with `ATIC_ADAPTER_TEST=1`) only points the adapter at a fake local
//! server in tests.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use serde_json::{Value, json};

const PROVIDER_ID: &str = "jamendo";
const PROVIDER_NAME: &str = "Jamendo";
const API_VERSION: &str = "1.0";
const DEFAULT_BASE: &str = "https://api.jamendo.com";
const USER_AGENT: &str =
    concat!("atic-play-adapter-jamendo/", env!("CARGO_PKG_VERSION"), " (ejemplo de Atic Play)");
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);
const BODY_LIMIT: u64 = 8 * 1024 * 1024;
const MAX_TRACKS: usize = 500;
const MAX_SHELVES: usize = 10;
const MAX_CARDS_PER_SHELF: usize = 100;
const MAX_URL_BYTES: usize = 2048;
const SECRET_FILE: &str = "jamendo.json";

// ------------------------------------------------------------ configuration

struct Config {
    api_base: String,
}

impl Config {
    fn from_process() -> Self {
        let args: Vec<String> = std::env::args().skip(1).collect();
        Self { api_base: api_base_from(&args) }
    }
}

fn api_base_from(args: &[String]) -> String {
    let mut pending_value = false;
    for arg in args {
        if pending_value {
            let trimmed = arg.trim().trim_end_matches('/');
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
            pending_value = false;
        } else if arg == "--api-base" {
            pending_value = true;
        }
    }
    // Test hook: an environment override is only honoured when the test flag is set,
    // so a production launch never reads the user environment for configuration.
    if std::env::var("ATIC_ADAPTER_TEST").as_deref() == Ok("1")
        && let Ok(value) = std::env::var("ATIC_ADAPTER_API_BASE")
    {
        let trimmed = value.trim().trim_end_matches('/');
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    DEFAULT_BASE.to_string()
}

// ------------------------------------------------------------ wire errors

/// Builds `{"code", "message"}`; `detail` is a fixed English tag, never a url or secret.
fn wire_error(code: i64, detail: &str) -> Value {
    json!({ "code": code, "message": detail })
}

/// 1008 with the Spanish text the host shows.
fn internal_es(text_es: &str) -> Value {
    json!({ "code": 1008, "message": "internal error", "data": { "userMessageEs": text_es } })
}

fn not_found(what: &str) -> Value {
    json!({ "code": 1002, "message": format!("not found: {what}") })
}

fn unauthenticated() -> Value {
    json!({ "code": 1001, "message": "missing or invalid client id" })
}

fn unsupported(what: &str) -> Value {
    json!({ "code": 1006, "message": format!("unsupported: {what}") })
}

// ------------------------------------------------------------ small helpers

/// Percent-encodes a string for a url query (RFC 3986 unreserved kept).
fn percent_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn non_empty(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => {
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn field(item: &Value, key: &str) -> Option<String> {
    item.get(key).and_then(non_empty)
}

/// `http://creativecommons.org/licenses/by-nc-sa/3.0/` to `CC BY-NC-SA 3.0`.
fn cc_short(license_url: &str) -> Option<String> {
    let lower = license_url.trim().to_ascii_lowercase();
    let rest = lower.split("creativecommons.org/licenses/").nth(1)?;
    let mut parts = rest.split('/').filter(|part| !part.is_empty());
    let slug = parts.next()?;
    let version = parts.next().unwrap_or_default();
    if slug.is_empty() || slug.len() > 16 || !slug.bytes().all(|b| b.is_ascii_lowercase() || b == b'-') {
        return None;
    }
    let label = format!("CC {}", slug.to_ascii_uppercase());
    if version.is_empty() { Some(label) } else { Some(format!("{label} {version}")) }
}

fn licensed_title(title: &str, license_url: Option<&str>) -> String {
    let Some(url) = license_url else { return title.to_string() };
    let Some(short) = cc_short(url) else { return title.to_string() };
    format!("{title} [{short}]")
}

fn parse_year(raw: Option<&str>) -> Option<u32> {
    let text = raw?.trim();
    let year: u32 = text.get(..4)?.parse().ok()?;
    (1000..=2100).contains(&year).then_some(year)
}

// ------------------------------------------------------------ secrets storage

fn data_dir() -> Result<PathBuf, Value> {
    let dir = std::env::var("ATIC_DATA_DIR").unwrap_or_default();
    if dir.trim().is_empty() {
        return Err(internal_es("El adaptador no tiene carpeta de datos"));
    }
    Ok(PathBuf::from(dir))
}

fn secret_path() -> Result<PathBuf, Value> {
    Ok(data_dir()?.join(SECRET_FILE))
}

fn load_client_id() -> Option<String> {
    let path = secret_path().ok()?;
    let text = std::fs::read_to_string(path).ok()?;
    let id = serde_json::from_str::<Value>(&text).ok()?.get("client_id")?.as_str()?.trim().to_string();
    (!id.is_empty()).then_some(id)
}

fn valid_client_id_shape(id: &str) -> bool {
    let id = id.trim();
    !id.is_empty()
        && id.len() <= 128
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// Writes `jamendo.json` atomically (temporary file plus rename) with owner-only
/// permissions, so a crash never leaves a half-written secret behind.
fn save_client_id(id: &str) -> Result<(), Value> {
    let path = secret_path()?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|_| internal_es("No se pudo guardar el Client ID"))?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::json!({ "client_id": id.trim() }).to_string())
        .map_err(|_| internal_es("No se pudo guardar el Client ID"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600)).ok();
    }
    std::fs::rename(&tmp, &path).map_err(|_| {
        let _ = std::fs::remove_file(&tmp);
        internal_es("No se pudo guardar el Client ID")
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).ok();
    }
    Ok(())
}

fn clear_client_id() {
    if let Ok(path) = secret_path() {
        let _ = std::fs::remove_file(path);
    }
}

// ------------------------------------------------------------ HTTP

struct Http {
    agent: ureq::Agent,
}

impl Http {
    fn new() -> Self {
        let config = ureq::Agent::config_builder()
            .user_agent(USER_AGENT)
            .timeout_global(Some(HTTP_TIMEOUT))
            .http_status_as_error(false)
            .build();
        Self { agent: ureq::Agent::new_with_config(config) }
    }

    fn get(&self, url: &str) -> Result<(u16, String), Value> {
        let mut response = self.agent.get(url).call().map_err(|error| transport_error(&error))?;
        let status = response.status().as_u16();
        let body = response
            .body_mut()
            .with_config()
            .limit(BODY_LIMIT)
            .read_to_string()
            .map_err(|_| wire_error(1004, "network error"))?;
        Ok((status, body))
    }
}

fn transport_error(error: &ureq::Error) -> Value {
    use ureq::Error;
    match error {
        Error::Timeout(_) => wire_error(1005, "timeout"),
        _ => wire_error(1004, "network error"),
    }
}

// ------------------------------------------------------------ Jamendo API

/// Calls `{base}/v3.0/{path}/` and returns `results`, mapping the documented header
/// codes (`code` 5 = bad client id, 6 = rate limit) to the protocol error codes.
fn jamendo_results(
    http: &Http,
    base: &str,
    client_id: &str,
    path: &str,
    params: &[(&str, &str)],
) -> Result<Vec<Value>, Value> {
    let mut url = format!("{base}/v3.0/{path}/?client_id={}&format=json", percent_encode(client_id));
    for (key, value) in params {
        url.push('&');
        url.push_str(key);
        url.push('=');
        url.push_str(&percent_encode(value));
    }
    let (status, body) = http.get(&url)?;
    if status == 429 {
        return Err(json!({ "code": 1003, "message": "rate limited" }));
    }
    if !(200..300).contains(&status) {
        return Err(wire_error(1004, "network error"));
    }
    let json: Value = serde_json::from_str(&body).map_err(|_| internal_es("Jamendo respondió algo inesperado"))?;
    let headers = json.get("headers").cloned().unwrap_or(Value::Null);
    let code = headers.get("code").and_then(Value::as_i64).unwrap_or(-1);
    let ok = headers.get("status").and_then(Value::as_str).is_some_and(|status| status == "success") && code == 0;
    if !ok {
        return Err(match code {
            5 | 11 | 12 => unauthenticated(),
            6 => json!({ "code": 1003, "message": "rate limited" }),
            _ => internal_es("Jamendo respondió algo inesperado"),
        });
    }
    Ok(json.get("results").and_then(Value::as_array).cloned().unwrap_or_default())
}

fn require_client_id() -> Result<String, Value> {
    load_client_id().ok_or_else(unauthenticated)
}

fn license_url_of(item: &Value) -> Option<String> {
    for key in ["license_ccurl", "licenseccurl", "ccurl", "license_url"] {
        if let Some(url) = field(item, key) {
            return Some(url);
        }
    }
    if let Some(licenses) = item.get("licenses") {
        for key in ["ccurl", "cc", "url", "license_ccurl"] {
            if let Some(url) = field(licenses, key) {
                return Some(url);
            }
        }
    }
    None
}

fn track_of(item: &Value) -> Option<Value> {
    let id = field(item, "id")?;
    let name = field(item, "name")?;
    if id.len() > 64 || name.len() > 300 {
        return None;
    }
    let artist = field(item, "artist_name").unwrap_or_else(|| "Artista desconocido".into());
    let album = field(item, "album_name").filter(|album| !album.is_empty());
    let album_id = field(item, "album_id").filter(|album_id| !album_id.is_empty() && album_id != "0");
    let mut track = json!({
        "id": id,
        "title": licensed_title(&name, license_url_of(item).as_deref()),
        "artist": artist,
        "thumbnail": field(item, "image").or_else(|| field(item, "album_image")),
        "format": { "codec": "mp3" },
    });
    if let Some(album) = album {
        track["album"] = album.into();
    }
    if let Some(album_id) = album_id {
        track["albumId"] = album_id.into();
    }
    if let Some(duration) = item.get("duration").and_then(Value::as_u64).filter(|secs| *secs > 0 && *secs < 86_400) {
        track["durationMs"] = (duration * 1000).into();
    }
    Some(track)
}

fn album_of(item: &Value) -> Option<Value> {
    let id = field(item, "id")?;
    let name = field(item, "name")?;
    if id.len() > 64 || name.is_empty() {
        return None;
    }
    let mut album = json!({
        "id": id,
        "title": name,
        "artist": field(item, "artist_name").unwrap_or_else(|| "Artista desconocido".into()),
        "thumbnail": field(item, "image"),
    });
    if let Some(year) = parse_year(field(item, "releasedate").as_deref()) {
        album["year"] = year.into();
    }
    Some(album)
}

fn artist_of(item: &Value) -> Option<Value> {
    let id = field(item, "id")?;
    let name = field(item, "name")?;
    if id.len() > 64 || name.is_empty() {
        return None;
    }
    Some(json!({ "id": id, "name": name, "thumbnail": field(item, "image") }))
}

fn playlist_of(item: &Value) -> Option<Value> {
    let id = field(item, "id")?;
    let name = field(item, "name")?;
    if id.len() > 64 || name.is_empty() {
        return None;
    }
    let mut playlist = json!({ "id": id, "title": name });
    if let Some(author) = field(item, "user_name") {
        playlist["author"] = author.into();
    }
    Some(playlist)
}

fn lyrics_text_of(item: &Value) -> Option<String> {
    if let Some(text) = field(item, "lyrics") {
        return Some(text);
    }
    if let Some(lyrics) = item.get("lyrics") {
        for key in ["text", "content", "lyrics"] {
            if let Some(text) = field(lyrics, key) {
                return Some(text);
            }
        }
    }
    field(item, "lyrics_text")
}

/// `low` streams mp31 (96 kbps), `normal`/`high` mp32, `lossless`/`hi_res` flac.
fn audio_format_of(preference: &str) -> (&'static str, &'static str, &'static str, Option<u32>) {
    match preference {
        "low" => ("mp31", "mp3", "audio/mpeg", Some(96_000)),
        "lossless" | "hi_res" => ("flac", "flac", "audio/flac", None),
        _ => ("mp32", "mp3", "audio/mpeg", None),
    }
}

// ------------------------------------------------------------ request handling

struct Ctx {
    config: Config,
    http: Http,
    cancelled: Arc<AtomicBool>,
    notifier: Arc<dyn Fn(&str) + Send + Sync>,
}

fn check_cancelled(ctx: &Ctx) -> Result<(), Value> {
    if ctx.cancelled.load(Ordering::SeqCst) {
        Err(wire_error(1007, "request cancelled"))
    } else {
        Ok(())
    }
}

fn notify(ctx: &Ctx, method: &str) {
    (ctx.notifier)(method);
}

fn param_str<'a>(params: &'a Value, key: &str) -> Option<&'a str> {
    params.get(key)?.as_str()
}

fn handle(method: &str, params: &Value, ctx: &Ctx) -> Result<Value, Value> {
    let base = ctx.config.api_base.clone();
    match method {
        "initialize" => Ok(json!({
            "providerId": PROVIDER_ID,
            "name": PROVIDER_NAME,
            "apiVersion": API_VERSION,
            "capabilities": ["catalog", "stream", "lyrics"],
            "permissionsInUse": {
                "networkHosts": ["api.jamendo.com"],
                "allowLocalFileAudio": false,
                "allowBrowserOpen": false,
            },
        })),
        "auth.status" => Ok(json!({ "signedIn": load_client_id().is_some() })),
        "auth.startLogin" => Ok(json!({
            "step": "askField",
            "key": "client_id",
            "label": "Client ID de Jamendo. Consigue el tuyo gratis en https://devportal.jamendo.com",
            "secret": true,
        })),
        "auth.submitField" => {
            let key = param_str(params, "key").unwrap_or("");
            let value = param_str(params, "value").unwrap_or("").trim().to_string();
            if key != "client_id" || !valid_client_id_shape(&value) {
                return Err(wire_error(-32602, "invalid params: key"));
            }
            check_cancelled(ctx)?;
            // Validates the id with a real read-only call before storing it.
            jamendo_results(&ctx.http, &base, &value, "tracks", &[("limit", "1")])?;
            check_cancelled(ctx)?;
            save_client_id(&value)?;
            notify(ctx, "authChanged");
            Ok(json!({ "step": "done" }))
        }
        "auth.logout" => {
            clear_client_id();
            notify(ctx, "authChanged");
            Ok(json!({}))
        }
        "catalog.home" => {
            let client_id = require_client_id()?;
            let shelves: Vec<(&str, Vec<(String, String)>)> = vec![
                ("Populares esta semana", vec![("order".into(), "popularity_week".into()), ("limit".into(), "10".into())]),
                ("Nuevos lanzamientos", vec![("order".into(), "releasedate_desc".into()), ("limit".into(), "10".into())]),
                ("Rock", vec![("fuzzytags".into(), "rock".into()), ("order".into(), "popularity_month".into()), ("limit".into(), "10".into())]),
                ("Pop", vec![("fuzzytags".into(), "pop".into()), ("order".into(), "popularity_month".into()), ("limit".into(), "10".into())]),
                ("Electrónica", vec![("fuzzytags".into(), "electronic".into()), ("order".into(), "popularity_month".into()), ("limit".into(), "10".into())]),
                ("Jazz", vec![("fuzzytags".into(), "jazz".into()), ("order".into(), "popularity_month".into()), ("limit".into(), "10".into())]),
            ];
            let mut out = Vec::new();
            for (title, extra) in shelves {
                check_cancelled(ctx)?;
                let mut query: Vec<(&str, &str)> =
                    vec![("include", "licenses"), ("imagesize", "200"), ("audioformat", "mp32"), ("type", "single albumtrack")];
                for (key, value) in &extra {
                    query.push((key, value));
                }
                match jamendo_results(&ctx.http, &base, &client_id, "tracks", &query) {
                    Ok(items) => {
                        let songs: Vec<Value> = items
                            .iter()
                            .take(MAX_CARDS_PER_SHELF)
                            .filter_map(track_of)
                            .map(|track| with_kind(track, "song"))
                            .collect();
                        if !songs.is_empty() {
                            out.push(json!({ "title": title, "cards": songs }));
                        }
                    }
                    Err(_) => {
                        // One failing shelf does not sink the whole home page.
                    }
                }
                if out.len() >= MAX_SHELVES {
                    break;
                }
            }
            if out.is_empty() {
                return Err(wire_error(1004, "network error"));
            }
            Ok(json!({ "shelves": out }))
        }
        "catalog.search" => {
            let query = param_str(params, "query").unwrap_or("").trim().to_string();
            if query.is_empty() {
                return Ok(json!({ "songs": [], "albums": [], "artists": [], "playlists": [] }));
            }
            let client_id = require_client_id()?;
            check_cancelled(ctx)?;
            let track_params: Vec<(&str, &str)> = vec![
                ("search", query.as_str()),
                ("limit", "25"),
                ("include", "licenses"),
                ("imagesize", "200"),
                ("audioformat", "mp32"),
                ("type", "single albumtrack"),
            ];
            let songs: Vec<Value> = jamendo_results(&ctx.http, &base, &client_id, "tracks", &track_params)?
                .iter()
                .take(MAX_TRACKS)
                .filter_map(track_of)
                .collect();
            check_cancelled(ctx)?;
            let albums: Vec<Value> = jamendo_results(&ctx.http, &base, &client_id, "albums", &[("namesearch", &query), ("limit", "25")])?
                .iter()
                .filter_map(album_of)
                .take(25)
                .collect();
            check_cancelled(ctx)?;
            let artists: Vec<Value> = jamendo_results(&ctx.http, &base, &client_id, "artists", &[("namesearch", &query), ("limit", "25")])?
                .iter()
                .filter_map(artist_of)
                .take(25)
                .collect();
            check_cancelled(ctx)?;
            let playlists: Vec<Value> = jamendo_results(&ctx.http, &base, &client_id, "playlists", &[("namesearch", &query), ("limit", "25")])?
                .iter()
                .filter_map(playlist_of)
                .take(25)
                .collect();
            Ok(json!({ "songs": songs, "albums": albums, "artists": artists, "playlists": playlists }))
        }
        "catalog.suggestions" => {
            let query = param_str(params, "query").unwrap_or("").trim().to_string();
            if query.is_empty() {
                return Ok(json!({ "suggestions": [] }));
            }
            let client_id = require_client_id()?;
            let items = jamendo_results(&ctx.http, &base, &client_id, "tracks", &[("search", &query), ("limit", "8")]).unwrap_or_default();
            let mut suggestions = Vec::new();
            for item in &items {
                if let Some(name) = field(item, "name")
                    && !suggestions.iter().any(|known: &String| known.eq_ignore_ascii_case(&name))
                {
                    suggestions.push(name);
                    if suggestions.len() >= 8 {
                        break;
                    }
                }
            }
            Ok(json!({ "suggestions": suggestions }))
        }
        "catalog.album" => {
            let id = param_str(params, "albumId").unwrap_or("").trim().to_string();
            if id.is_empty() || id.len() > 64 {
                return Err(wire_error(-32602, "invalid params: albumId"));
            }
            let client_id = require_client_id()?;
            check_cancelled(ctx)?;
            let albums = jamendo_results(&ctx.http, &base, &client_id, "albums", &[("id", &id)])?;
            let album = albums.iter().filter_map(album_of).next().ok_or_else(|| not_found("album"))?;
            check_cancelled(ctx)?;
            let tracks: Vec<Value> = jamendo_results(&ctx.http, &base, &client_id, "albums/tracks", &[("id", &id), ("limit", "200"), ("include", "licenses"), ("audioformat", "mp32")])?
                .iter()
                .take(MAX_TRACKS)
                .filter_map(track_of)
                .collect();
            Ok(json!({ "album": album, "tracks": tracks }))
        }
        "catalog.artist" => {
            let id = param_str(params, "artistId").unwrap_or("").trim().to_string();
            if id.is_empty() || id.len() > 64 {
                return Err(wire_error(-32602, "invalid params: artistId"));
            }
            let client_id = require_client_id()?;
            check_cancelled(ctx)?;
            let artists = jamendo_results(&ctx.http, &base, &client_id, "artists", &[("id", &id)])?;
            let artist = artists.iter().filter_map(artist_of).next().ok_or_else(|| not_found("artist"))?;
            check_cancelled(ctx)?;
            let top_songs: Vec<Value> = jamendo_results(
                &ctx.http,
                &base,
                &client_id,
                "artists/tracks",
                &[("id", &id), ("limit", "50"), ("include", "licenses"), ("audioformat", "mp32")],
            )?
            .iter()
            .take(MAX_TRACKS)
            .filter_map(track_of)
            .collect();
            check_cancelled(ctx)?;
            let albums: Vec<Value> = jamendo_results(&ctx.http, &base, &client_id, "artists/albums", &[("id", &id), ("limit", "50")])?
                .iter()
                .filter_map(album_of)
                .take(50)
                .collect();
            Ok(json!({ "artist": artist, "topSongs": top_songs, "albums": albums }))
        }
        "catalog.playlist" => {
            let id = param_str(params, "playlistId").unwrap_or("").trim().to_string();
            if id.is_empty() || id.len() > 64 {
                return Err(wire_error(-32602, "invalid params: playlistId"));
            }
            let client_id = require_client_id()?;
            check_cancelled(ctx)?;
            let tracks: Vec<Value> = jamendo_results(
                &ctx.http,
                &base,
                &client_id,
                "playlists/tracks",
                &[("id", &id), ("limit", "200"), ("include", "licenses"), ("audioformat", "mp32")],
            )?
            .iter()
            .take(MAX_TRACKS)
            .filter_map(track_of)
            .collect();
            if tracks.is_empty() {
                return Err(not_found("playlist"));
            }
            Ok(json!({ "tracks": tracks }))
        }
        "catalog.upNext" => {
            let id = param_str(params, "trackId").unwrap_or("").trim().to_string();
            if id.is_empty() || id.len() > 64 {
                return Err(wire_error(-32602, "invalid params: trackId"));
            }
            let client_id = require_client_id()?;
            check_cancelled(ctx)?;
            let items = jamendo_results(&ctx.http, &base, &client_id, "tracks", &[("id", &id), ("include", "licenses"), ("audioformat", "mp32")])?;
            let current = items.iter().filter_map(track_of).next().ok_or_else(|| not_found("track"))?;
            check_cancelled(ctx)?;
            let similar: Vec<Value> = jamendo_results(&ctx.http, &base, &client_id, "tracks/similar", &[("id", &id), ("limit", "10")])
                .unwrap_or_default()
                .iter()
                .take(MAX_TRACKS)
                .filter_map(track_of)
                .collect();
            let mut tracks = vec![current];
            tracks.extend(similar.into_iter().take(MAX_TRACKS - 1));
            Ok(json!({ "tracks": tracks }))
        }
        "catalog.lookupIsrc" => Ok(json!({ "track": Value::Null })),
        "audio.resolve" => {
            let id = param_str(params, "trackId").unwrap_or("").trim().to_string();
            if id.is_empty() || id.len() > 64 {
                return Err(wire_error(-32602, "invalid params: trackId"));
            }
            let client_id = require_client_id()?;
            let preference = params.get("quality").and_then(|quality| quality.get("preference")).and_then(Value::as_str).unwrap_or("normal");
            let (format, codec, mime, bitrate_bps) = audio_format_of(preference);
            check_cancelled(ctx)?;
            let items = jamendo_results(
                &ctx.http,
                &base,
                &client_id,
                "tracks",
                &[("id", &id), ("include", "licenses"), ("audioformat", format), ("audiodlformat", "flac")],
            )?;
            let item = items.first().ok_or_else(|| not_found("track"))?;
            check_cancelled(ctx)?;
            let lossless = matches!(preference, "lossless" | "hi_res");
            let download_allowed = item.get("audiodownload_allowed").and_then(Value::as_bool).unwrap_or(false);
            let download = field(item, "audiodownload");
            if lossless && download_allowed && let Some(url) = download {
                if url.len() > MAX_URL_BYTES {
                    return Err(internal_es("La dirección del audio es demasiado larga"));
                }
                return Ok(json!({ "kind": "http", "url": url, "mime": "audio/flac", "codec": "flac" }));
            }
            let url = field(item, "audio").ok_or_else(|| not_found("track"))?;
            if url.len() > MAX_URL_BYTES {
                return Err(internal_es("La dirección del audio es demasiado larga"));
            }
            let mut source = json!({ "kind": "http", "url": url, "mime": mime, "codec": codec });
            if let Some(bps) = bitrate_bps {
                source["bitrate"] = bps.into();
            }
            Ok(source)
        }
        "lyrics.get" => {
            let id = param_str(params, "trackId").unwrap_or("").trim().to_string();
            if id.is_empty() || id.len() > 64 {
                return Err(wire_error(-32602, "invalid params: trackId"));
            }
            let client_id = require_client_id()?;
            check_cancelled(ctx)?;
            let items = jamendo_results(&ctx.http, &base, &client_id, "tracks", &[("id", &id), ("include", "lyrics")])?;
            let item = items.first().ok_or_else(|| not_found("track"))?;
            let text = lyrics_text_of(item).ok_or_else(|| not_found("lyrics"))?;
            Ok(json!({ "lrc": text }))
        }
        "library.likedSongs" | "library.playlists" | "library.albums" | "library.artists" | "history" | "account" => {
            Err(unsupported("library"))
        }
        "write.setLiked" | "write.addToPlaylist" | "write.createPlaylist" => Err(unsupported("write")),
        _ => Err(json!({ "code": -32601, "message": format!("unknown method: {method}") })),
    }
}

fn with_kind(track: Value, kind: &str) -> Value {
    match track {
        Value::Object(object) => {
            let mut ordered = serde_json::Map::with_capacity(object.len() + 1);
            ordered.insert("kind".to_string(), kind.into());
            for (key, value) in object.iter() {
                ordered.insert(key.clone(), value.clone());
            }
            let _ = object;
            Value::Object(ordered)
        }
        other => other,
    }
}

// ------------------------------------------------------------ stdio loop

fn write_line(stdout: &Arc<Mutex<std::io::Stdout>>, text: &str) {
    if let Ok(mut out) = stdout.lock() {
        let _ = out.write_all(text.as_bytes());
        let _ = out.write_all(b"\n");
        let _ = out.flush();
    }
}

fn answer(stdout: &Arc<Mutex<std::io::Stdout>>, id: &Value, result: Result<Value, Value>) {
    let line = match result {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err(error) => json!({ "jsonrpc": "2.0", "id": id, "error": error }),
    };
    write_line(stdout, &serde_json::to_string(&line).unwrap_or_else(|_| "{\"jsonrpc\":\"2.0\",\"id\":null,\"error\":{\"code\":-32603,\"message\":\"encode error\"}}".to_string()));
}

fn main() {
    let config = Config::from_process();
    eprintln!("jamendo adapter ready");
    let stdout = Arc::new(Mutex::new(std::io::stdout()));
    let cancelled: Arc<Mutex<HashMap<u64, Arc<AtomicBool>>>> = Arc::new(Mutex::new(HashMap::new()));
    let reader = BufReader::new(std::io::stdin());
    for line in reader.lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let incoming: Value = match serde_json::from_str(&line) {
            Ok(value) => value,
            Err(_) => continue, // No id to answer to; the host times out and retries.
        };
        let method = incoming.get("method").and_then(Value::as_str).unwrap_or_default().to_string();
        let id = incoming.get("id").cloned();
        let params = incoming.get("params").cloned().unwrap_or(Value::Null);

        if method == "$/cancelRequest" {
            if let Some(target) = params.get("id").and_then(Value::as_u64)
                && let Some(flag) = cancelled.lock().ok().and_then(|map| map.get(&target).cloned())
            {
                flag.store(true, Ordering::SeqCst);
            }
            continue;
        }
        if method == "initialized" {
            continue;
        }
        let Some(id) = id else { continue };
        let numeric = id.as_u64().unwrap_or(0);
        let flag = Arc::new(AtomicBool::new(false));
        if numeric != 0
            && let Ok(mut map) = cancelled.lock()
        {
            map.insert(numeric, Arc::clone(&flag));
        }
        let base = config.api_base.clone();
        let cancelled_map = Arc::clone(&cancelled);
        let stdout_notify = Arc::clone(&stdout);
        let stdout = Arc::clone(&stdout);
        std::thread::spawn(move || {
            let notifier: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(move |event: &str| {
                write_line(&stdout_notify, &json!({"jsonrpc": "2.0", "method": event, "params": {}}).to_string());
            });
            let ctx = Ctx { config: Config { api_base: base }, http: Http::new(), cancelled: flag, notifier };
            let result = handle(&method, &params, &ctx);
            // Unexpected shapes never kill the adapter: they become a Spanish 1008.
            let result = match result {
                Ok(value) => Ok(value),
                Err(error) if error.get("code").is_some() => Err(error),
                Err(_) => Err(internal_es("El adaptador respondió algo inesperado")),
            };
            answer(&stdout, &id, result);
            if numeric != 0
                && let Ok(mut map) = cancelled_map.lock()
            {
                map.remove(&numeric);
            }
        });
    }
}

#[cfg(test)]
mod tests;
