//! Example external adapter: the Internet Archive audio collections.
//!
//! A third-party style adapter: it only depends on `serde`, `serde_json` and `ureq`,
//! speaks JSON-RPC 2.0 over stdio, and reads its configuration only from its manifest
//! arguments, `ATIC_DATA_DIR` and the protocol itself (never from the user environment).
//!
//! Endpoints used (read-only, all documented at https://archive.org/developers/):
//! `advancedsearch.php` for search/home, `/metadata/{identifier}` for albums and tracks,
//! `/download/{identifier}/{file}` for audio and `/services/img/{identifier}` for covers.
//! Every item identifier is an album; every audio file group inside it is a song, so
//! track ids look like `{identifier}/{file-stem}` and contain no `:`.
//!
//! Production manifests omit `--api-base`; that flag (or `ATIC_ADAPTER_API_BASE` together
//! with `ATIC_ADAPTER_TEST=1`) only points the adapter at a fake local server in tests.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use serde_json::{Value, json};

const PROVIDER_ID: &str = "archive";
const PROVIDER_NAME: &str = "Internet Archive";
const API_VERSION: &str = "1.0";
const DEFAULT_BASE: &str = "https://archive.org";
const USER_AGENT: &str = concat!(
    "atic-play-adapter-archive/",
    env!("CARGO_PKG_VERSION"),
    " (ejemplo de Atic Play)"
);
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);
const BODY_LIMIT: u64 = 8 * 1024 * 1024;
const MAX_TRACKS: usize = 500;
const MAX_SHELVES: usize = 10;
const MAX_CARDS_PER_SHELF: usize = 100;
const MAX_URL_BYTES: usize = 2048;
/// Audio extensions this adapter knows how to describe (video, images and
/// archive.org derivatives such as torrents or spectrograms are skipped).
const AUDIO_EXTENSIONS: &[&str] =
    &["flac", "wav", "aiff", "aif", "ogg", "oga", "opus", "mp3", "m4a"];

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

fn wire_error_retry(code: i64, detail: &str, retry_after_ms: u64) -> Value {
    json!({ "code": code, "message": detail, "data": { "retryAfterMs": retry_after_ms } })
}

/// 1008 with the Spanish text the host shows.
fn internal_es(text_es: &str) -> Value {
    json!({ "code": 1008, "message": "internal error", "data": { "userMessageEs": text_es } })
}

fn not_found(what: &str) -> Value {
    json!({ "code": 1002, "message": format!("not found: {what}") })
}

fn unsupported(what: &str) -> Value {
    json!({ "code": 1006, "message": format!("unsupported: {what}") })
}

// ------------------------------------------------------------ small helpers

/// Percent-encodes a string for a url query or path segment (RFC 3986 unreserved kept).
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

/// Escapes user text for an archive.org `advancedsearch.php` query (quoted phrases).
fn escape_query(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if matches!(ch, '"' | '\\' | '(' | ')' | ':' | '+' | '-' | '!' | '{' | '}' | '[' | ']' | '^' | '~' | '*' | '?') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

/// Reads a field that may be a string, a number or a list (archive.org mixes them).
fn first_string(value: &Value, key: &str) -> Option<String> {
    let field = value.get(key)?;
    if let Some(text) = field.as_str() {
        let trimmed = text.trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_string());
    }
    if let Some(number) = field.as_i64() {
        return Some(number.to_string());
    }
    if let Some(list) = field.as_array() {
        for item in list {
            if let Some(text) = item.as_str().filter(|text| !text.trim().is_empty()) {
                return Some(text.trim().to_string());
            }
            if let Some(number) = item.as_i64() {
                return Some(number.to_string());
            }
        }
    }
    None
}

fn all_strings(value: &Value, key: &str) -> Vec<String> {
    let mut out = Vec::new();
    let Some(field) = value.get(key) else { return out };
    if let Some(text) = field.as_str() {
        if !text.trim().is_empty() {
            out.push(text.trim().to_string());
        }
    } else if let Some(list) = field.as_array() {
        for item in list {
            if let Some(text) = item.as_str().filter(|text| !text.trim().is_empty()) {
                out.push(text.trim().to_string());
            }
        }
    }
    out
}

/// `1981-05-13` (or `1981`, or `May 1981`) to a year; `None` when there is none.
fn parse_year(metadata: &Value) -> Option<u32> {
    for key in ["year", "date"] {
        let Some(raw) = first_string(metadata, key) else { continue };
        for part in raw.split(|ch: char| !ch.is_ascii_digit()) {
            if part.len() == 4
                && let Ok(year) = part.parse::<u32>()
                && (1000..=2100).contains(&year)
            {
                return Some(year);
            }
        }
    }
    None
}

/// `"195.86"` seconds (or `"3:25"`) to milliseconds.
fn parse_duration_ms(raw: Option<&str>) -> Option<u64> {
    let text = raw?.trim();
    if text.is_empty() {
        return None;
    }
    if text.contains(':') {
        let mut total = 0u64;
        for part in text.split(':') {
            total = total.checked_mul(60)?.checked_add(part.trim().parse::<u64>().ok()?)?;
        }
        return total.checked_mul(1000).filter(|ms| *ms > 0 && *ms < 24 * 3_600_000);
    }
    text.parse::<f64>().ok().filter(|secs| secs.is_finite() && *secs > 0.0 && *secs < 86_400.0).map(|secs| (secs * 1000.0) as u64)
}

fn parse_size(raw: Option<&str>) -> Option<u64> {
    raw?.trim().parse::<u64>().ok().filter(|size| *size > 0)
}

/// `"03"` (or `"3/12"`) to a track number.
fn parse_track_no(raw: Option<&str>) -> Option<u32> {
    let first = raw?.trim().split('/').next()?.trim();
    first.parse::<u32>().ok().filter(|number| *number > 0 && *number < 10_000)
}

/// `http://creativecommons.org/licenses/by-nc-nd/3.0/` to `CC BY-NC-ND 3.0`.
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
    if version.is_empty() {
        Some(label)
    } else {
        Some(format!("{label} {version}"))
    }
}

fn licensed_title(title: &str, license_url: Option<&str>) -> String {
    let Some(url) = license_url else { return title.to_string() };
    let Some(short) = cc_short(url) else { return title.to_string() };
    format!("{title} [{short}]")
}

// ------------------------------------------------------------ audio files

struct ScoredFile {
    name: String,
    rank: u32,
    size: Option<u64>,
    codec: &'static str,
    bitrate_bps: Option<u32>,
    sample_rate: Option<u32>,
    mime: &'static str,
    title: Option<String>,
    artist: Option<String>,
    track_no: Option<u32>,
    duration_ms: Option<u64>,
}

fn extension_of(name: &str) -> Option<String> {
    let base = name.rsplit('/').next().unwrap_or(name);
    let ext = base.rsplit('.').next()?;
    if ext.len() == base.len() || ext.is_empty() || ext.len() > 5 {
        return None;
    }
    Some(ext.to_ascii_lowercase())
}

/// Groups derived files with their original: `Song_64kb` joins `Song`.
fn group_key_of(name: &str) -> Option<String> {
    let ext_len = extension_of(name)?.len();
    let stem = name[..name.len() - ext_len - 1].to_string();
    if stem.is_empty() {
        return None;
    }
    Some(stem.strip_suffix("_64kb").unwrap_or(&stem).to_string())
}

/// Lower is better: FLAC > WAV > Ogg/Opus > M4A > MP3 VBR > MP3.
fn rank_of(ext: &str, format: &str) -> Option<(&'static str, &'static str, u32, bool)> {
    let format_lower = format.to_ascii_lowercase();
    let is_vbr = format_lower.contains("vbr");
    match ext {
        "flac" => Some(("flac", "audio/flac", 0, false)),
        "wav" => Some(("wav", "audio/wav", 1, false)),
        "aiff" | "aif" => Some(("aiff", "audio/aiff", 1, false)),
        "ogg" | "oga" => Some(("vorbis", "audio/ogg", 2, false)),
        "opus" => Some(("opus", "audio/ogg", 2, false)),
        "m4a" => {
            let codec = if format_lower.contains("alac") { "alac" } else { "aac" };
            Some((codec, "audio/mp4", 3, false))
        }
        "mp3" => Some(("mp3", "audio/mpeg", if is_vbr { 4 } else { 5 }, is_vbr)),
        _ => None,
    }
}

fn scored_file(entry: &Value) -> Option<(String, ScoredFile)> {
    let name = entry.get("name")?.as_str()?;
    if name.is_empty() || name.len() > 512 {
        return None;
    }
    let ext = extension_of(name)?;
    if !AUDIO_EXTENSIONS.contains(&ext.as_str()) {
        return None;
    }
    let format = entry.get("format").and_then(Value::as_str).unwrap_or_default();
    // Skips previews and analysis sidecars even when they carry an audio extension.
    if name.contains("_spectrogram.") || name.ends_with(".mp3.xml") {
        return None;
    }
    let (codec, mime, mut rank, _vbr) = rank_of(&ext, format)?;
    // Original uploads win over server-made derivatives (`_64kb` previews).
    let source = entry.get("source").and_then(Value::as_str).unwrap_or("original");
    if source.eq_ignore_ascii_case("derivative") || name.contains("_64kb.") {
        rank += 10;
    }
    let bitrate_bps = entry
        .get("bitrate")
        .and_then(Value::as_str)
        .and_then(|raw| raw.trim().parse::<f64>().ok())
        .filter(|kbps| *kbps > 0.0 && *kbps < 20_000.0)
        .map(|kbps| (kbps * 1000.0) as u32);
    let sample_rate = entry
        .get("sampleRate")
        .and_then(Value::as_str)
        .and_then(|raw| raw.trim().parse::<u32>().ok())
        .filter(|rate| *rate > 0 && *rate <= 384_000);
    let key = group_key_of(name)?;
    Some((
        key,
        ScoredFile {
            name: name.to_string(),
            rank,
            size: parse_size(entry.get("size").and_then(Value::as_str)),
            codec,
            bitrate_bps,
            sample_rate,
            mime,
            title: entry.get("title").and_then(Value::as_str).map(str::trim).filter(|t| !t.is_empty()).map(str::to_string),
            artist: entry.get("artist").and_then(Value::as_str).map(str::trim).filter(|t| !t.is_empty()).map(str::to_string),
            track_no: parse_track_no(entry.get("track").and_then(Value::as_str)),
            duration_ms: parse_duration_ms(entry.get("length").and_then(Value::as_str)),
        },
    ))
}

struct Song {
    key: String,
    files: Vec<ScoredFile>,
}

impl Song {
    fn best(&self) -> Option<&ScoredFile> {
        self.files.iter().min_by_key(|file| (file.rank, std::cmp::Reverse(file.size.unwrap_or(0)), file.name.clone()))
    }

    fn title(&self) -> String {
        let mut by_rank: Vec<&ScoredFile> = self.files.iter().collect();
        by_rank.sort_by_key(|file| (file.rank, file.name.clone()));
        for file in &by_rank {
            if let Some(title) = file.title.as_deref() {
                return title.to_string();
            }
        }
        // Falls back to the file stem with path and suffixes trimmed for display.
        let display = self.key.rsplit('/').next().unwrap_or(&self.key);
        display.trim_end_matches("_64kb").replace('_', " ")
    }

    fn artist(&self, fallback: &str) -> String {
        for file in &self.files {
            if let Some(artist) = file.artist.as_deref() {
                return artist.to_string();
            }
        }
        fallback.to_string()
    }

    fn track_no(&self) -> Option<u32> {
        self.files.iter().filter_map(|file| file.track_no).min()
    }

    fn duration_ms(&self) -> Option<u64> {
        self.files.iter().filter_map(|file| file.duration_ms).next()
    }
}

/// Groups the metadata `files` into one song per stem, ordered by track number and name.
fn songs_of(files: &[Value]) -> Vec<Song> {
    let mut groups: HashMap<String, Vec<ScoredFile>> = HashMap::new();
    for entry in files {
        if let Some((key, scored)) = scored_file(entry) {
            groups.entry(key).or_default().push(scored);
        }
    }
    let mut songs: Vec<Song> =
        groups.into_iter().map(|(key, files)| Song { key, files }).collect();
    songs.sort_by(|a, b| (a.track_no().unwrap_or(u32::MAX), a.key.clone()).cmp(&(b.track_no().unwrap_or(u32::MAX), b.key.clone())));
    songs.truncate(MAX_TRACKS);
    songs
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

    /// GETs `url`; never logs the url (it may carry identifiers).
    fn get(&self, url: &str) -> Result<(u16, Value), Value> {
        let mut response = self.agent.get(url).call().map_err(|error| transport_error(&error))?;
        let status = response.status().as_u16();
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .and_then(parse_retry_after_ms);
        let body = response
            .body_mut()
            .with_config()
            .limit(BODY_LIMIT)
            .read_to_string()
            .map_err(|_| wire_error(1004, "network error"))?;
        if status == 429 {
            return Err(wire_error_retry(1003, "rate limited", retry_after_ms(retry_after)));
        }
        if status >= 400 {
            return Err(http_status_error(status));
        }
        serde_json::from_str(&body).map(|json| (status, json)).map_err(|_| internal_es("El servicio respondió algo inesperado"))
    }

    fn get_json(&self, url: &str) -> Result<Value, Value> {
        self.get(url).map(|(_, json)| json)
    }
}

fn retry_after_ms(parsed: Option<u64>) -> u64 {
    parsed.unwrap_or(30_000)
}

/// `Retry-After: 12` (seconds) to milliseconds, capped; dates are left to the default.
fn parse_retry_after_ms(raw: &str) -> Option<u64> {
    let secs = raw.trim().parse::<u64>().ok()?;
    secs.min(300).checked_mul(1000)
}

fn transport_error(error: &ureq::Error) -> Value {
    use ureq::Error;
    match error {
        Error::Timeout(_) => wire_error(1005, "timeout"),
        _ => wire_error(1004, "network error"),
    }
}

fn http_status_error(status: u16) -> Value {
    match status {
        404 => not_found("item"),
        429 => wire_error_retry(1003, "rate limited", 30_000),
        500..=599 => wire_error(1004, "network error"),
        _ => internal_es("El servicio respondió algo inesperado"),
    }
}

// ------------------------------------------------------------ archive.org calls

fn search_docs(http: &Http, base: &str, query: &str, rows: usize) -> Result<Vec<Value>, Value> {
    let url = format!("{base}/advancedsearch.php?q={}&fl%5B%5D=identifier&fl%5B%5D=title&fl%5B%5D=creator&fl%5B%5D=year&fl%5B%5D=date&fl%5B%5D=licenseurl&fl%5B%5D=downloads&rows={}&output=json",
        percent_encode(query),
        rows.min(50));
    let json = http.get_json(&url)?;
    let docs = json
        .get("response")
        .and_then(|response| response.get("docs"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Ok(docs.into_iter().filter(|doc| doc.get("identifier").and_then(Value::as_str).is_some_and(|id| !id.trim().is_empty())).collect())
}

fn user_query(query: &str) -> String {
    let escaped = escape_query(query.trim());
    format!("(mediatype:audio OR mediatype:etree) AND (title:\"{escaped}\" OR creator:\"{escaped}\" OR identifier:{escaped})")
}

fn thumbnail_of(base: &str, identifier: &str) -> String {
    format!("{base}/services/img/{}", percent_encode(identifier))
}

fn album_card_of(base: &str, doc: &Value, license_suffix: bool) -> Option<Value> {
    let identifier = doc.get("identifier")?.as_str()?;
    if identifier.trim().is_empty() || identifier.len() > 256 {
        return None;
    }
    let creators = all_strings(doc, "creator");
    let artist = if creators.is_empty() { "Artista desconocido".to_string() } else { creators.join(", ") };
    let raw_title = first_string(doc, "title").unwrap_or_else(|| identifier.to_string());
    let license = doc.get("licenseurl").and_then(Value::as_str);
    let title = if license_suffix { licensed_title(&raw_title, license) } else { raw_title };
    let mut card = json!({
        "id": identifier,
        "title": title,
        "artist": artist,
        "thumbnail": thumbnail_of(base, identifier),
    });
    if let Some(year) = doc.get("year").and_then(Value::as_str).and_then(|raw| raw.trim().parse::<u32>().ok()).filter(|year| (1000..=2100).contains(year)) {
        card["year"] = year.into();
    }
    Some(card)
}

fn artist_cards_of(docs: &[Value]) -> Vec<Value> {
    let mut seen = Vec::new();
    let mut out = Vec::new();
    for doc in docs {
        for creator in all_strings(doc, "creator") {
            if creator.len() > 256 {
                continue;
            }
            if seen.iter().any(|known: &String| known.eq_ignore_ascii_case(&creator)) {
                continue;
            }
            seen.push(creator.clone());
            out.push(json!({ "id": creator, "name": creator }));
            if out.len() >= 25 {
                return out;
            }
        }
    }
    out
}

fn fetch_metadata(http: &Http, base: &str, identifier: &str) -> Result<Value, Value> {
    if identifier.is_empty() || identifier.len() > 256 || identifier.contains('/') || identifier.contains(':') || identifier == "." || identifier == ".." {
        return Err(wire_error(-32602, "invalid params: albumId"));
    }
    let url = format!("{base}/metadata/{}", percent_encode(identifier));
    http.get_json(&url)
}

fn album_and_songs(base: &str, identifier: &str, metadata: &Value) -> Result<(Value, Vec<Value>), Value> {
    let meta = metadata.get("metadata").ok_or_else(|| not_found("item"))?;
    let title = first_string(meta, "title").unwrap_or_else(|| identifier.to_string());
    let creators = all_strings(meta, "creator");
    let artist = if creators.is_empty() { "Artista desconocido".to_string() } else { creators.join(", ") };
    let license = meta.get("licenseurl").and_then(Value::as_str);
    let mut album = json!({
        "id": identifier,
        "title": licensed_title(&title, license),
        "artist": artist,
        "thumbnail": thumbnail_of(base, identifier),
    });
    if let Some(year) = parse_year(meta) {
        album["year"] = year.into();
    }
    let files = metadata.get("files").and_then(Value::as_array).cloned().unwrap_or_default();
    let thumb = thumbnail_of(base, identifier);
    let tracks = songs_of(&files)
        .iter()
        .map(|song| {
            let mut track = json!({
                "id": format!("{identifier}/{}", song.key),
                "title": licensed_title(&song.title(), license),
                "artist": song.artist(&artist),
                "album": title,
                "albumId": identifier,
                "thumbnail": thumb,
            });
            if let Some(ms) = song.duration_ms() {
                track["durationMs"] = ms.into();
            }
            track
        })
        .collect();
    Ok((album, tracks))
}

fn download_url(base: &str, identifier: &str, file_name: &str) -> Option<String> {
    let encoded: Vec<String> = file_name.split('/').map(percent_encode).collect();
    let url = format!("{base}/download/{}/{}", percent_encode(identifier), encoded.join("/"));
    (url.len() <= MAX_URL_BYTES).then_some(url)
}

fn resolve_track(base: &str, identifier: &str, file_key: Option<&str>, metadata: &Value) -> Result<Value, Value> {
    let files = metadata.get("files").and_then(Value::as_array).cloned().unwrap_or_default();
    let songs = songs_of(&files);
    if songs.is_empty() {
        return Err(not_found("track"));
    }
    let song = match file_key {
        Some(key) => songs.iter().find(|song| song.key == key).ok_or_else(|| not_found("track"))?,
        None => songs
            .iter()
            .min_by_key(|song| song.best().map(|file| (file.rank, std::cmp::Reverse(file.size.unwrap_or(0)))).unwrap_or((u32::MAX, std::cmp::Reverse(0))))
            .ok_or_else(|| not_found("track"))?,
    };
    let file = song.best().ok_or_else(|| not_found("track"))?;
    let url = download_url(base, identifier, &file.name).ok_or_else(|| internal_es("La dirección del audio es demasiado larga"))?;
    let mut source = json!({
        "kind": "http",
        "url": url,
        "mime": file.mime,
        "codec": file.codec,
    });
    if let Some(size) = file.size {
        source["contentLength"] = size.into();
    }
    if let Some(bps) = file.bitrate_bps {
        source["bitrate"] = bps.into();
    }
    if let Some(rate) = file.sample_rate {
        source["sampleRate"] = rate.into();
    }
    Ok(source)
}

// ------------------------------------------------------------ request handling

struct Ctx {
    config: Config,
    http: Http,
    cancelled: Arc<AtomicBool>,
}

fn check_cancelled(ctx: &Ctx) -> Result<(), Value> {
    if ctx.cancelled.load(Ordering::SeqCst) {
        Err(wire_error(1007, "request cancelled"))
    } else {
        Ok(())
    }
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
            "capabilities": ["catalog", "stream"],
            "permissionsInUse": {
                "networkHosts": ["archive.org"],
                "allowLocalFileAudio": false,
                "allowBrowserOpen": false,
            },
        })),
        "catalog.home" => {
            let shelves: [(&str, &str); 4] = [
                ("Conciertos en vivo", "(mediatype:etree)"),
                ("Discos de 78 rpm", "(collection:78rpm AND mediatype:audio)"),
                ("Netlabels", "(collection:netlabels AND mediatype:audio)"),
                ("Dominio público", "(collection:opensource_audio AND mediatype:audio)"),
            ];
            let mut out = Vec::new();
            for (title, query) in shelves {
                check_cancelled(ctx)?;
                let full = format!("{query} AND downloads:*");
                // Sorts by downloads need the field present; falls back to plain order.
                let docs = search_docs_sorted(&ctx.http, &base, &full, 10).or_else(|_| search_docs(&ctx.http, &base, &full, 10));
                match docs {
                    Ok(docs) => {
                        let cards: Vec<Value> =
                            docs.iter().take(MAX_CARDS_PER_SHELF).filter_map(|doc| album_card_of(&base, doc, true)).collect();
                        if !cards.is_empty() {
                            out.push(json!({ "title": title, "cards": cards_with_kind(cards, "album") }));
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
            check_cancelled(ctx)?;
            let docs = search_docs_sorted(&ctx.http, &base, &user_query(&query), 25)
                .or_else(|_| search_docs(&ctx.http, &base, &user_query(&query), 25))?;
            check_cancelled(ctx)?;
            let albums: Vec<Value> =
                docs.iter().filter_map(|doc| album_card_of(&base, doc, true)).take(25).collect();
            let artists = artist_cards_of(&docs);
            Ok(json!({ "songs": [], "albums": albums, "artists": artists, "playlists": [] }))
        }
        "catalog.suggestions" => {
            let query = param_str(params, "query").unwrap_or("").trim().to_string();
            if query.is_empty() {
                return Ok(json!({ "suggestions": [] }));
            }
            let docs = search_docs(&ctx.http, &base, &user_query(&query), 8).unwrap_or_default();
            let mut suggestions = Vec::new();
            for doc in &docs {
                if let Some(title) = first_string(doc, "title")
                    && !suggestions.iter().any(|known: &String| known.eq_ignore_ascii_case(&title))
                {
                    suggestions.push(title);
                    if suggestions.len() >= 8 {
                        break;
                    }
                }
            }
            // A failing suggestion lookup answers empty rather than failing the keystrokes.
            Ok(json!({ "suggestions": suggestions }))
        }
        "catalog.album" => {
            let id = param_str(params, "albumId").unwrap_or("").trim().to_string();
            check_cancelled(ctx)?;
            let metadata = fetch_metadata(&ctx.http, &base, &id)?;
            check_cancelled(ctx)?;
            let (album, tracks) = album_and_songs(&base, &id, &metadata)?;
            Ok(json!({ "album": album, "tracks": tracks }))
        }
        "catalog.artist" => {
            let id = param_str(params, "artistId").unwrap_or("").trim().to_string();
            if id.is_empty() || id.len() > 256 {
                return Err(wire_error(-32602, "invalid params: artistId"));
            }
            check_cancelled(ctx)?;
            let escaped = id.replace('\\', "\\\\").replace('"', "\\\"");
            let query = format!("(creator:\"{escaped}\" AND (mediatype:audio OR mediatype:etree))");
            let docs = search_docs_sorted(&ctx.http, &base, &query, 50).or_else(|_| search_docs(&ctx.http, &base, &query, 50))?;
            check_cancelled(ctx)?;
            let albums: Vec<Value> =
                docs.iter().filter_map(|doc| album_card_of(&base, doc, true)).take(50).collect();
            if albums.is_empty() {
                return Err(not_found("artist"));
            }
            Ok(json!({ "artist": { "id": id, "name": id }, "topSongs": [], "albums": albums }))
        }
        "catalog.playlist" => Err(unsupported("playlists")),
        "catalog.upNext" => {
            let track_id = param_str(params, "trackId").unwrap_or("").trim().to_string();
            let (identifier, key) = track_id.split_once('/').ok_or_else(|| not_found("track"))?;
            if identifier.is_empty() || key.is_empty() {
                return Err(not_found("track"));
            }
            check_cancelled(ctx)?;
            let metadata = fetch_metadata(&ctx.http, &base, identifier)?;
            check_cancelled(ctx)?;
            let meta = metadata.get("metadata").ok_or_else(|| not_found("item"))?;
            let title = first_string(meta, "title").unwrap_or_else(|| identifier.to_string());
            let creators = all_strings(meta, "creator");
            let artist = if creators.is_empty() { "Artista desconocido".to_string() } else { creators.join(", ") };
            let license = meta.get("licenseurl").and_then(Value::as_str);
            let thumb = thumbnail_of(&base, identifier);
            let files = metadata.get("files").and_then(Value::as_array).cloned().unwrap_or_default();
            let songs = songs_of(&files);
            let start = songs.iter().position(|song| song.key == key).ok_or_else(|| not_found("track"))?;
            let mut tracks = Vec::new();
            for song in songs.iter().cycle().skip(start).take(songs.len().min(MAX_TRACKS)) {
                let mut track = json!({
                    "id": format!("{identifier}/{}", song.key),
                    "title": licensed_title(&song.title(), license),
                    "artist": song.artist(&artist),
                    "album": title,
                    "albumId": identifier,
                    "thumbnail": thumb,
                });
                if let Some(ms) = song.duration_ms() {
                    track["durationMs"] = ms.into();
                }
                tracks.push(track);
            }
            Ok(json!({ "tracks": tracks }))
        }
        "catalog.lookupIsrc" => Ok(json!({ "track": Value::Null })),
        "audio.resolve" => {
            let track_id = param_str(params, "trackId").unwrap_or("").trim().to_string();
            if track_id.is_empty() || track_id.len() > 1024 {
                return Err(wire_error(-32602, "invalid params: trackId"));
            }
            check_cancelled(ctx)?;
            let (identifier, key) = match track_id.split_once('/') {
                Some((identifier, key)) if !identifier.is_empty() && !key.is_empty() => (identifier.to_string(), Some(key.to_string())),
                _ => (track_id.clone(), None),
            };
            let metadata = fetch_metadata(&ctx.http, &base, &identifier)?;
            check_cancelled(ctx)?;
            // The quality preference is accepted; archive.org serves its original uploads,
            // so the best available original wins (FLAC > WAV > Ogg > MP3 VBR > MP3).
            resolve_track(&base, &identifier, key.as_deref(), &metadata)
        }
        "lyrics.get" => Err(unsupported("lyrics")),
        "library.likedSongs" | "library.playlists" | "library.albums" | "library.artists" | "history" | "account" => {
            Err(unsupported("library"))
        }
        "write.setLiked" | "write.addToPlaylist" | "write.createPlaylist" => Err(unsupported("write")),
        "auth.status" => Ok(json!({ "signedIn": true })),
        "auth.startLogin" | "auth.submitField" | "auth.logout" => Err(unsupported("auth")),
        _ => Err(json!({ "code": -32601, "message": format!("unknown method: {method}") })),
    }
}

fn search_docs_sorted(http: &Http, base: &str, query: &str, rows: usize) -> Result<Vec<Value>, Value> {
    let url = format!(
        "{base}/advancedsearch.php?q={}&fl%5B%5D=identifier&fl%5B%5D=title&fl%5B%5D=creator&fl%5B%5D=year&fl%5B%5D=date&fl%5B%5D=licenseurl&fl%5B%5D=downloads&sort%5B%5D=downloads+desc&rows={}&output=json",
        percent_encode(query),
        rows.min(50)
    );
    let json = http.get_json(&url)?;
    let docs = json
        .get("response")
        .and_then(|response| response.get("docs"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Ok(docs.into_iter().filter(|doc| doc.get("identifier").and_then(Value::as_str).is_some_and(|id| !id.trim().is_empty())).collect())
}

fn cards_with_kind(cards: Vec<Value>, kind: &str) -> Vec<Value> {
    cards
        .into_iter()
        .map(|card| match card {
            Value::Object(object) => {
                let mut ordered = serde_json::Map::with_capacity(object.len() + 1);
                ordered.insert("kind".to_string(), kind.into());
                for (key, value) in object {
                    if key != "kind" {
                        ordered.insert(key, value);
                    }
                }
                Value::Object(ordered)
            }
            other => other,
        })
        .collect()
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
    eprintln!("archive adapter ready");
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
        let stdout = Arc::clone(&stdout);
        std::thread::spawn(move || {
            let ctx = Ctx { config: Config { api_base: base }, http: Http::new(), cancelled: flag };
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
