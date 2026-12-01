//! Faulty adapters for the conformance checker tests: each `--fault` breaks one rule.
//!
//! Like the demo adapter it speaks JSON-RPC 2.0 over stdio, but every fault makes it
//! fail exactly one verification: `bad-shape`, `huge-list`, `colon-id`, `long-url`,
//! `noisy`, `silent` and `no-exit`. Anything else answers validly (or with a coherent
//! typed error) so the report fails only where it should.

use std::io::{BufRead, BufReader, Write};

use serde_json::{Value, json};

fn track(id: &str) -> Value {
    json!({ "id": id, "title": "Tema", "artist": "Artista" })
}

fn typed(code: i64, message: &str) -> Value {
    json!({ "code": code, "message": message })
}

fn handle(method: &str, fault: &str) -> Result<Value, Value> {
    match method {
        "initialize" => Ok(json!({
            "providerId": "faulty",
            "name": "Faulty",
            "apiVersion": "1.0",
            "capabilities": ["catalog", "stream"],
            "permissionsInUse": {},
        })),
        "catalog.search" => Ok(match fault {
            "bad-shape" => json!({
                "songs": "esto-no-es-una-lista",
                "albums": [],
                "artists": [],
                "playlists": [],
            }),
            "huge-list" => {
                let songs: Vec<Value> = (0..600).map(|i| track(&format!("t{i}"))).collect();
                json!({ "songs": songs, "albums": [], "artists": [], "playlists": [] })
            }
            "colon-id" => json!({
                "songs": [track("a:b")],
                "albums": [],
                "artists": [],
                "playlists": [],
            }),
            _ => json!({ "songs": [], "albums": [], "artists": [], "playlists": [] }),
        }),
        "catalog.suggestions" => Ok(json!({ "suggestions": [] })),
        "catalog.home" => Ok(json!({ "shelves": [] })),
        "audio.resolve" => Ok(match fault {
            "long-url" => json!({ "kind": "http", "url": format!("https://ejemplo.org/{}", "a".repeat(3000)) }),
            _ => json!({ "kind": "http", "url": "https://127.0.0.1/cancion.mp3" }),
        }),
        "account" => Ok(json!({ "name": "Faulty" })),
        "auth.status" => Ok(json!({ "signedIn": false })),
        _ if method.starts_with("catalog.")
            || method.starts_with("library.")
            || method == "history"
            || method == "lyrics.get"
            || method.starts_with("write.") =>
        {
            Err(typed(1002, "not found"))
        }
        _ => Err(typed(-32601, "unknown method")),
    }
}

fn main() {
    let mut fault = String::new();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--fault" {
            fault = args.next().unwrap_or_default();
        }
    }
    let reader = BufReader::new(std::io::stdin());
    let stdout = std::sync::Mutex::new(std::io::stdout());
    for line in reader.lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let incoming: Value = match serde_json::from_str(&line) {
            Ok(value) => value,
            Err(_) => continue,
        };
        let method = incoming.get("method").and_then(Value::as_str).unwrap_or_default().to_string();
        let Some(id) = incoming.get("id").cloned() else {
            continue; // notifications (`initialized`, `$/cancelRequest`) need no answer.
        };
        if fault == "silent" {
            continue; // never answers: the checker must time out instead of hanging.
        }
        if fault == "noisy" {
            let mut out = stdout.lock().unwrap();
            let _ = out.write_all(b"hola, soy ruido por stdout\n");
            let _ = out.flush();
        }
        let line = match handle(&method, &fault) {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err(error) => json!({ "jsonrpc": "2.0", "id": id, "error": error }),
        };
        let mut text = serde_json::to_string(&line).unwrap_or_default();
        text.push('\n');
        let mut out = stdout.lock().unwrap();
        let _ = out.write_all(text.as_bytes());
        let _ = out.flush();
    }
    if fault == "no-exit" {
        // Ignores the stdin EOF: the checker must report it and kill the process.
        std::thread::sleep(std::time::Duration::from_secs(60));
    }
}
