//! Demo external adapter: a test double that speaks the provider protocol.
//!
//! It implements `initialize`, the catalog, `audio.resolve` (against an audio url given as
//! `--audio-url <url>`, read from the manifest args so tests need no environment leak),
//! `lyrics.get`, library/history stubs and the guided `auth.*` flow, plus two `test.*`
//! helpers for the host tests. Anything unknown answers METHOD_NOT_FOUND.
//!
//! Special `catalog.search` queries drive failure modes:
//! `crash` exits at once, `sleep…` sleeps 60 s (timeout), `slow…` sleeps in steps so a
//! `$/cancelRequest` can interrupt it, `big` answers with 9 MiB (over the limit).

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use serde_json::{Value, json};

const TRACKS: &[(&str, &str, &str)] = &[
    ("demo-t1", "Canción demo uno", "Ana Demo"),
    ("demo-t2", "Canción demo dos", "Beto Demo"),
];

fn error(code: i64, message: &str) -> Value {
    json!({ "code": code, "message": message })
}

fn not_found(what: &str) -> Value {
    json!({ "code": 1002, "message": format!("not found: {what}") })
}

fn track(id: &str, title: &str, artist: &str) -> Value {
    json!({
        "id": id,
        "title": title,
        "artist": artist,
        "album": "Disco demo",
        "albumId": "demo-al1",
        "durationMs": 189_000,
        "thumbnail": Value::Null,
        "isrc": "ESXYZ1234567",
        "format": { "codec": "mp3", "bitrateKbps": 128, "sampleRate": 44_100 },
    })
}

fn search_result(query: &str) -> Value {
    let query = query.trim().to_ascii_lowercase();
    let songs: Vec<Value> = TRACKS
        .iter()
        .filter(|(_, title, artist)| {
            query.is_empty()
                || title.to_ascii_lowercase().contains(&query)
                || artist.to_ascii_lowercase().contains(&query)
                || "demo".contains(&query)
        })
        .map(|(id, title, artist)| track(id, title, artist))
        .collect();
    json!({ "songs": songs, "albums": [], "artists": [], "playlists": [] })
}

struct State {
    signed_in: Mutex<bool>,
    audio_url: String,
    audio_url_no_range: String,
}

fn handle(method: &str, params: &Value, state: &State, cancelled: &AtomicBool) -> Result<Value, Value> {
    match method {
        "initialize" => Ok(json!({
            "providerId": "demo",
            "name": "Adaptador demo",
            "apiVersion": "1.0",
            "capabilities": ["catalog", "library", "stream", "write", "lyrics", "isrcLookup", "radio", "history"],
            "permissionsInUse": {
                "networkHosts": ["127.0.0.1"],
                "allowLocalFileAudio": false,
                "allowBrowserOpen": true,
            },
        })),
        "catalog.home" => Ok(json!({
            "shelves": [{ "title": "Demo", "cards": [
                { "kind": "song", "id": "demo-t1", "title": "Canción demo uno", "artist": "Ana Demo" },
                { "kind": "album", "id": "demo-al1", "title": "Disco demo", "artist": "Ana Demo" },
            ] }],
        })),
        "catalog.search" => {
            let query = params.get("query").and_then(Value::as_str).unwrap_or_default().to_string();
            if query == "crash" {
                std::process::exit(1);
            }
            if query.starts_with("sleep") {
                // Long enough for any timeout the tests use.
                std::thread::sleep(Duration::from_secs(60));
                return Ok(search_result(""));
            }
            if query.starts_with("slow") {
                for _ in 0..200 {
                    if cancelled.load(Ordering::SeqCst) {
                        return Err(json!({ "code": 1007, "message": "request cancelled" }));
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                return Ok(search_result(""));
            }
            if query == "big" {
                return Ok(json!({ "songs": [], "blob": "x".repeat(9 * 1024 * 1024) }));
            }
            Ok(search_result(&query))
        }
        "catalog.suggestions" => {
            let query = params.get("query").and_then(Value::as_str).unwrap_or_default();
            Ok(json!({ "suggestions": [format!("{query} demo")] }))
        }
        "catalog.album" => {
            let id = params.get("albumId").and_then(Value::as_str).unwrap_or_default();
            if id != "demo-al1" {
                return Err(not_found("album"));
            }
            Ok(json!({
                "album": { "id": "demo-al1", "title": "Disco demo", "artist": "Ana Demo", "year": 2024 },
                "tracks": [track("demo-t1", "Canción demo uno", "Ana Demo")],
            }))
        }
        "catalog.artist" => {
            let id = params.get("artistId").and_then(Value::as_str).unwrap_or_default();
            if id != "demo-ar1" {
                return Err(not_found("artist"));
            }
            Ok(json!({
                "artist": { "id": "demo-ar1", "name": "Ana Demo" },
                "topSongs": [track("demo-t1", "Canción demo uno", "Ana Demo")],
                "albums": [{ "id": "demo-al1", "title": "Disco demo", "artist": "Ana Demo" }],
            }))
        }
        "catalog.playlist" => {
            let id = params.get("playlistId").and_then(Value::as_str).unwrap_or_default();
            if id != "demo-pl1" {
                return Err(not_found("playlist"));
            }
            Ok(json!({ "tracks": [track("demo-t1", "Canción demo uno", "Ana Demo")] }))
        }
        "catalog.upNext" => Ok(json!({ "tracks": [track("demo-t1", "Canción demo uno", "Ana Demo")] })),
        "catalog.lookupIsrc" => {
            let isrc = params.get("isrc").and_then(Value::as_str).unwrap_or_default();
            if isrc.eq_ignore_ascii_case("ESXYZ1234567") {
                Ok(json!({ "track": track("demo-t1", "Canción demo uno", "Ana Demo") }))
            } else {
                Ok(json!({ "track": Value::Null }))
            }
        }
        "audio.resolve" => {
            let id = params.get("trackId").and_then(Value::as_str).unwrap_or_default();
            if id == "missing" {
                return Err(not_found("track"));
            }
            let url =
                if id == "no-range" { state.audio_url_no_range.clone() } else { state.audio_url.clone() };
            if url.is_empty() {
                return Err(not_found("track"));
            }
            Ok(json!({
                "kind": "http",
                "url": url,
                "headers": [],
                "mime": "audio/mpeg",
                "bitrate": 128_000,
                "codec": "mp3",
                "sampleRate": 44_100,
            }))
        }
        "lyrics.get" => {
            let id = params.get("trackId").and_then(Value::as_str).unwrap_or_default();
            if id == "demo-t1" {
                Ok(json!({ "lrc": "[00:01.50]Hola\n" }))
            } else {
                Err(not_found("lyrics"))
            }
        }
        "library.likedSongs" => {
            Ok(json!({ "tracks": [track("demo-t1", "Canción demo uno", "Ana Demo")] }))
        }
        "library.playlists" => {
            Ok(json!([{ "id": "demo-pl1", "title": "Lista demo", "author": "Ana" }]))
        }
        "library.albums" => {
            Ok(json!([{ "id": "demo-al1", "title": "Disco demo", "artist": "Ana Demo" }]))
        }
        "library.artists" => Ok(json!([{ "id": "demo-ar1", "name": "Ana Demo" }])),
        "history" => {
            Ok(json!({ "tracks": [track("demo-t2", "Canción demo dos", "Beto Demo")] }))
        }
        "write.setLiked" | "write.addToPlaylist" => Ok(json!({})),
        "write.createPlaylist" => Ok(json!({ "playlistId": "demo-pl9" })),
        "account" => Ok(json!({ "name": "Ana Demo", "handle": "ana" })),
        "auth.status" => Ok(json!({ "signedIn": *state.signed_in.lock().unwrap() })),
        "auth.startLogin" => {
            Ok(json!({ "step": "askField", "key": "code", "label": "Código", "secret": true }))
        }
        "auth.submitField" => {
            *state.signed_in.lock().unwrap() = true;
            Ok(json!({ "step": "done" }))
        }
        "auth.logout" => {
            *state.signed_in.lock().unwrap() = false;
            Ok(json!({}))
        }
        "test.pid" => Ok(json!({ "pid": std::process::id() })),
        "test.env" => {
            let get = |name: &str| std::env::var(name).ok();
            let cwd = std::env::current_dir().map(|path| path.to_string_lossy().into_owned()).unwrap_or_default();
            Ok(json!({
                "hasParentSecret": std::env::var_os("ATIC_DEMO_PARENT_SECRET").is_some(),
                "hasOtherToken": std::env::var_os("ATIC_DEMO_OTHER_TOKEN").is_some(),
                "hasHome": std::env::var_os("HOME").is_some(),
                "aticProvider": get("ATIC_PROVIDER"),
                "aticDataDir": get("ATIC_DATA_DIR"),
                "noColor": get("NO_COLOR"),
                "lang": get("LANG"),
                "path": get("PATH"),
                "cwd": cwd,
            }))
        }
        "test.noisy" => {
            let mut err = std::io::stderr().lock();
            let chunk = vec![b'e'; 8192];
            for _ in 0..25 {
                let _ = err.write_all(&chunk);
            }
            let _ = err.flush();
            Ok(json!({ "ok": true }))
        }
        "test.write_outside" => {
            // Tries to write where the sandbox forbids it: a fixed spot in the shared
            // `/tmp`, never the private `TMPDIR` the host gives the adapter.
            let path = params
                .get("path")
                .and_then(Value::as_str)
                .unwrap_or("/tmp/atic-play-sandbox-probe")
                .to_string();
            match std::fs::write(&path, b"probe") {
                Ok(_) => {
                    let _ = std::fs::remove_file(&path);
                    Ok(json!({ "wrote": true }))
                }
                Err(error) => Ok(json!({ "wrote": false, "detail": error.to_string() })),
            }
        }
        "test.connect" => {
            // Tries a plain TCP connection; the sandbox profile without network hosts
            // denies it. Only used by the host tests with a loopback fake server.
            let host =
                params.get("host").and_then(Value::as_str).unwrap_or("127.0.0.1").to_string();
            let port = params.get("port").and_then(Value::as_u64).unwrap_or(9) as u16;
            let address = format!("{host}:{port}");
            let socket: std::net::SocketAddr =
                address.parse().unwrap_or(std::net::SocketAddr::from(([127, 0, 0, 1], port)));
            match std::net::TcpStream::connect_timeout(&socket, Duration::from_secs(3)) {
                Ok(_) => Ok(json!({ "connected": true })),
                Err(error) => Ok(json!({ "connected": false, "detail": error.to_string() })),
            }
        }
        _ => Err(error(-32601, &format!("unknown method: {method}"))),
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let mut audio_url = String::new();
    let mut audio_url_no_range = String::new();
    while let Some(arg) = args.next() {
        if arg == "--audio-url" {
            audio_url = args.next().unwrap_or_default();
        } else if arg == "--audio-url-no-range" {
            audio_url_no_range = args.next().unwrap_or_default();
        }
    }
    let state = Arc::new(State {
        signed_in: Mutex::new(false),
        audio_url,
        audio_url_no_range,
    });
    let cancelled: Arc<Mutex<HashMap<u64, Arc<AtomicBool>>>> = Arc::new(Mutex::new(HashMap::new()));
    let stdout = Arc::new(Mutex::new(std::io::stdout()));

    let reader = BufReader::new(std::io::stdin());
    for line in reader.lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let incoming: Value = match serde_json::from_str(&line) {
            Ok(value) => value,
            Err(_) => {
                // Parse error without an id: nothing to answer to.
                continue;
            }
        };
        let method = incoming.get("method").and_then(Value::as_str).unwrap_or_default().to_string();
        let id = incoming.get("id").cloned();
        let params = incoming.get("params").cloned().unwrap_or(Value::Null);

        if method == "$/cancelRequest" {
            let target = params.get("id").and_then(Value::as_u64);
            if let Some(target) = target
                && let Some(flag) = cancelled.lock().unwrap().get(&target)
            {
                flag.store(true, Ordering::SeqCst);
            }
            continue;
        }
        if method == "initialized" {
            continue;
        }
        let Some(id) = id else {
            // Unknown notification: ignore.
            continue;
        };
        let numeric = id.as_u64().unwrap_or(0);
        let flag = Arc::new(AtomicBool::new(false));
        cancelled.lock().unwrap().insert(numeric, Arc::clone(&flag));
        let state = Arc::clone(&state);
        let cancelled_map = Arc::clone(&cancelled);
        let stdout = Arc::clone(&stdout);
        std::thread::spawn(move || {
            let answer = handle(&method, &params, &state, &flag);
            cancelled_map.lock().unwrap().remove(&numeric);
            let line = match answer {
                Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
                Err(error) => json!({ "jsonrpc": "2.0", "id": id, "error": error }),
            };
            let mut text = serde_json::to_string(&line).unwrap_or_default();
            text.push('\n');
            let mut out = stdout.lock().unwrap();
            let _ = out.write_all(text.as_bytes());
            let _ = out.flush();
        });
    }
}
