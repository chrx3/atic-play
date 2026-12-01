//! Host integration: the real adapter binary against a fake local Jamendo API.
//!
//! Nothing here touches the public internet or real user paths: the HTTP server only
//! listens on 127.0.0.1, every folder is a fresh temporary dir, and `accept()` runs in a
//! non-blocking loop with a deadline (never an unbounded blocking accept).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

use play_external::{ExternalHost, ExternalProvider};
use play_provider::{Provider, StreamRequest};

const ADAPTER_EXE: &str = env!("CARGO_BIN_EXE_play-adapter-jamendo");
const GOOD_ID: &str = "test-client-id";
const AUDIO_BODY: &[u8] = b"0123456789abcdef0123456789abcdef";

fn unique_base(name: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    std::env::temp_dir().join(format!("play-adapter-jamendo-{name}-{}-{nanos}", std::process::id()))
}

// ------------------------------------------------------------ fake Jamendo API

fn track_json(audio_base: &str, with_lyrics: bool) -> serde_json::Value {
    let mut track = serde_json::json!({
        "id": "1234",
        "name": "Canción de prueba",
        "duration": 189,
        "artist_id": "42",
        "artist_name": "Artista Demo",
        "album_id": "77",
        "album_name": "Disco Demo",
        "image": "https://usercontent.jamendo.com/?type=album&id=77&width=200",
        "audio": format!("{audio_base}/audio/track1234.mp32"),
        "audiodownload": format!("{audio_base}/audio/track1234.flac"),
        "audiodownload_allowed": true,
        "license_ccurl": "https://creativecommons.org/licenses/by-nc-sa/3.0/",
    });
    if with_lyrics {
        track["lyrics"] = serde_json::json!("línea uno\nlínea dos\n");
    }
    track
}

fn ok_answer(results: serde_json::Value) -> String {
    serde_json::json!({
        "headers": {"status": "success", "code": 0, "error_message": "", "warnings": "", "results_count": 1},
        "results": results,
    })
    .to_string()
}

fn failed_answer(code: i64) -> String {
    serde_json::json!({
        "headers": {"status": "failed", "code": code, "error_message": "bad client", "warnings": "", "results_count": 0},
        "results": [],
    })
    .to_string()
}

struct FakeJamendo {
    base: String,
    stop: Arc<AtomicBool>,
}

impl FakeJamendo {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("fake server binds");
        listener.set_nonblocking(true).expect("fake server is polled");
        let base = format!("http://{}", listener.local_addr().expect("local addr"));
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let base_for_thread = base.clone();
        std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(120);
            let mut served = 0u32;
            while !flag.load(Ordering::SeqCst) && Instant::now() < deadline && served < 500 {
                match listener.accept() {
                    Ok((stream, _)) => {
                        served += 1;
                        serve(stream, &base_for_thread);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self { base, stop }
    }
}

impl Drop for FakeJamendo {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

fn read_head(stream: &mut std::net::TcpStream) -> String {
    stream.set_read_timeout(Some(Duration::from_secs(10))).ok();
    let mut data = Vec::new();
    let mut chunk = [0u8; 2048];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                data.extend_from_slice(&chunk[..read]);
                if data.windows(4).any(|window| window == b"\r\n\r\n") || data.len() > 64 * 1024 {
                    break;
                }
            }
        }
    }
    String::from_utf8_lossy(&data).to_string()
}

fn query_value(path: &str, key: &str) -> String {
    let query = path.split('?').nth(1).unwrap_or_default();
    for pair in query.split('&') {
        let mut parts = pair.splitn(2, '=');
        if parts.next().unwrap_or_default() == key {
            return parts.next().unwrap_or_default().to_string();
        }
    }
    String::new()
}

fn serve(mut stream: std::net::TcpStream, audio_base: &str) {
    let head = read_head(&mut stream);
    let path = head.lines().next().unwrap_or_default().split_whitespace().nth(1).unwrap_or_default().to_string();
    let route = path.split('?').next().unwrap_or_default().to_string();

    if route.starts_with("/audio/") {
        let has_range = head.to_ascii_lowercase().contains("range:");
        if has_range {
            let head = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Type: audio/mpeg\r\nContent-Range: bytes 0-0/{}\r\nContent-Length: 1\r\nConnection: close\r\n\r\n",
                AUDIO_BODY.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&AUDIO_BODY[..1]);
            let _ = stream.flush();
            return;
        }
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            AUDIO_BODY.len()
        );
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(AUDIO_BODY);
        let _ = stream.flush();
        return;
    }

    // Every API answer needs a valid client id, like the real one.
    let body = if query_value(&path, "client_id") != GOOD_ID {
        failed_answer(5)
    } else if route == "/v3.0/tracks/" {
        let with_lyrics = path.contains("include=lyrics");
        ok_answer(serde_json::json!([track_json(audio_base, with_lyrics)]))
    } else if route == "/v3.0/tracks/similar/" {
        ok_answer(serde_json::json!([track_json(audio_base, false)]))
    } else if route == "/v3.0/albums/" {
        ok_answer(serde_json::json!([{
            "id": "77", "name": "Disco Demo", "artist_id": "42", "artist_name": "Artista Demo",
            "releasedate": "2024-03-01",
            "image": "https://usercontent.jamendo.com/?type=album&id=77&width=200",
        }]))
    } else if route == "/v3.0/albums/tracks/" {
        ok_answer(serde_json::json!([track_json(audio_base, false)]))
    } else if route == "/v3.0/artists/" {
        ok_answer(serde_json::json!([{"id": "42", "name": "Artista Demo"}]))
    } else if route == "/v3.0/artists/tracks/" {
        ok_answer(serde_json::json!([track_json(audio_base, false)]))
    } else if route == "/v3.0/artists/albums/" {
        ok_answer(serde_json::json!([{"id": "77", "name": "Disco Demo", "artist_name": "Artista Demo"}]))
    } else if route == "/v3.0/playlists/" {
        ok_answer(serde_json::json!([{"id": "9", "name": "Tarde", "user_name": "Ana"}]))
    } else if route == "/v3.0/playlists/tracks/" {
        ok_answer(serde_json::json!([track_json(audio_base, false)]))
    } else {
        failed_answer(7)
    };
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body.as_bytes());
    let _ = stream.flush();
}

// ------------------------------------------------------------ host sandbox

struct Sandbox {
    base: PathBuf,
    host: ExternalHost,
}

impl Sandbox {
    fn start(fake: &FakeJamendo, name: &str) -> Self {
        let base = unique_base(name);
        let dir = base.join("adapters").join("jamendo");
        std::fs::create_dir_all(&dir).expect("sandbox dir");
        let exe = dir.join("adapter");
        std::fs::copy(ADAPTER_EXE, &exe).expect("adapter binary copies");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = std::fs::metadata(&exe).expect("binary metadata").permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(&exe, permissions).expect("binary is executable");
        }
        let hash = play_external::sha256_of(&exe).expect("binary hashes");
        let manifest = format!(
            r#"{{"providerId": "jamendo", "name": "Jamendo", "version": "0.1.0",
            "apiVersion": "1.0", "entry": {{"command": "adapter", "args": ["--api-base", {:?}]}},
            "capabilities": ["catalog", "stream", "lyrics"],
            "permissions": {{"networkHosts": ["127.0.0.1"], "allowLocalFileAudio": false, "allowBrowserOpen": false}},
            "auth": {{"kind": "fields", "fields": [{{"key": "client_id", "label": "Client ID de Jamendo", "secret": true}}]}},
            "sha256": "{hash}"}}"#,
            fake.base
        );
        std::fs::write(dir.join("provider.json"), manifest).expect("manifest writes");
        let host = ExternalHost::new(
            &base.join("adapters"),
            &base.join("data"),
            &base.join("settings").join("consent.json"),
        );
        Self { base, host }
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

fn activated(fake: &FakeJamendo, name: &str) -> (Sandbox, Arc<ExternalProvider>) {
    let sandbox = Sandbox::start(fake, name);
    sandbox.host.approve("jamendo").expect("consent approves");
    let provider = sandbox.host.activate("jamendo").expect("adapter activates");
    (sandbox, provider)
}

#[test]
fn login_search_home_resolve_lyrics_and_logout() {
    let fake = FakeJamendo::start();
    let (_sandbox, provider) = activated(&fake, "login");

    let info = Provider::info(&*provider);
    assert_eq!(info.id, "jamendo");
    assert!(info.capabilities.catalog && info.capabilities.stream && info.capabilities.lyrics);

    // Without a client id every catalog call asks for login.
    assert!(!provider.auth_status().expect("auth status works"));
    assert!(matches!(provider.search("rock"), Err(play_external::ProviderError::SignedOut)));

    let step = provider.start_login().expect("login starts");
    assert!(matches!(step, play_external::AuthStep::AskField { .. }));
    assert!(provider.submit_field("client_id", "wrong").is_err());
    assert!(matches!(
        provider.submit_field("client_id", GOOD_ID).expect("login works"),
        play_external::AuthStep::Done
    ));
    assert!(provider.auth_status().expect("signed in"));

    let found = provider.search("prueba").expect("search works");
    assert_eq!(found.songs.len(), 1);
    assert_eq!(found.songs[0].title, "Canción de prueba [CC BY-NC-SA 3.0]");
    assert_eq!(found.albums.len(), 1);
    assert_eq!(found.artists.len(), 1);
    assert_eq!(found.playlists.len(), 1);

    let home = provider.home().expect("home works");
    assert_eq!(home.len(), 6);
    assert_eq!(home[0].title, "Populares esta semana");

    let detail = provider.album("77").expect("album works");
    assert_eq!(detail.tracks.len(), 1);
    assert_eq!(provider.artist("42").expect("artist works").top_songs.len(), 1);
    assert_eq!(provider.playlist("9").expect("playlist works").len(), 1);
    assert_eq!(provider.up_next("1234").expect("up next works").len(), 2);
    assert!(provider.find_by_isrc("ESXYZ1234567").expect("lookup works").is_none());

    let stream = provider.stream("1234", &StreamRequest::default()).expect("resolves");
    assert_eq!(stream.content_length(), Some(AUDIO_BODY.len() as u64));
    assert_eq!(stream.bitrate, None);

    let lossless = provider
        .stream("1234", &play_provider::StreamRequest { max: play_provider::Quality::Lossless })
        .expect("lossless resolves");
    assert_eq!(lossless.content_length(), Some(AUDIO_BODY.len() as u64));

    assert_eq!(provider.lyrics_lrc("1234").expect("lyrics work"), "línea uno\nlínea dos");

    provider.logout().expect("logout works");
    assert!(!provider.auth_status().expect("signed out again"));
}

#[test]
fn clean_shutdown_leaves_no_orphans() {
    let fake = FakeJamendo::start();
    let (sandbox, provider) = activated(&fake, "orphan");
    let pid = play_external::connection_pid(&provider.connection().expect("live connection")).expect("a live child");
    drop(provider);
    sandbox.host.deactivate("jamendo");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let gone = std::process::Command::new("ps").arg("-p").arg(pid.to_string()).output().is_ok_and(|out| !out.status.success());
        if gone || Instant::now() > deadline {
            assert!(gone, "the adapter process {pid} is still alive");
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

// ------------------------------------------------------------ direct stdio driver (real network, ignored)

struct DirectAdapter {
    child: std::process::Child,
    stdin: std::process::ChildStdin,
    reader: BufReader<std::process::ChildStdout>,
    next_id: u64,
}

impl DirectAdapter {
    fn spawn() -> Self {
        let data = unique_base("real");
        std::fs::create_dir_all(&data).expect("data dir");
        let mut child = std::process::Command::new(ADAPTER_EXE)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("ATIC_PROVIDER", "1")
            .env("ATIC_DATA_DIR", &data)
            .spawn()
            .expect("adapter spawns");
        let stdin = child.stdin.take().expect("stdin pipes");
        let stdout = child.stdout.take().expect("stdout pipes");
        Self { child, stdin, reader: BufReader::new(stdout), next_id: 1 }
    }

    fn call(&mut self, method: &str, params: serde_json::Value) -> serde_json::Value {
        let id = self.next_id;
        self.next_id += 1;
        let line = serde_json::json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string();
        self.stdin.write_all(line.as_bytes()).expect("writes");
        self.stdin.write_all(b"\n").expect("newline");
        self.stdin.flush().expect("flushes");
        let mut answer = String::new();
        self.reader.read_line(&mut answer).expect("reads an answer");
        serde_json::from_str(&answer).expect("answer is JSON")
    }
}

impl Drop for DirectAdapter {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Read-only check against the real Jamendo API.
/// Needs your own free id: `JAMENDO_CLIENT_ID=xxxx cargo test -p play-adapter-jamendo -- --ignored`.
#[test]
#[ignore]
fn real_jamendo_login_search_and_range() {
    let Ok(client_id) = std::env::var("JAMENDO_CLIENT_ID") else {
        eprintln!("skipped: set JAMENDO_CLIENT_ID with your free id from https://devportal.jamendo.com");
        return;
    };
    let mut adapter = DirectAdapter::spawn();
    let hello = adapter.call("initialize", serde_json::json!({"host": {"apiVersion": "1.0", "maxMessageBytes": 8388608, "locale": "es-CL"}}));
    assert_eq!(hello["result"]["providerId"], "jamendo");
    assert_eq!(hello["result"]["auth"], serde_json::Value::Null);

    assert_eq!(adapter.call("auth.status", serde_json::json!({}))["result"]["signedIn"], false);
    let done = adapter.call("auth.submitField", serde_json::json!({"key": "client_id", "value": client_id}));
    assert_eq!(done["result"]["step"], "done", "{done}");

    let search = adapter.call("catalog.search", serde_json::json!({"query": "rock", "limit": 5}));
    let songs = search["result"]["songs"].as_array().expect("songs list");
    assert!(!songs.is_empty(), "the real search answers songs");
    let track_id = songs[0]["id"].as_str().expect("track id").to_string();

    let resolved = adapter.call("audio.resolve", serde_json::json!({"trackId": track_id, "quality": {"preference": "high"}}));
    let url = resolved["result"]["url"].as_str().expect("stream url").to_string();
    assert!(url.starts_with("https://"), "{url}");

    // The host only plays urls that answer 206 to `Range` (or 200 with `Accept-Ranges`).
    let config = ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(20))).build();
    let agent = ureq::Agent::new_with_config(config);
    let response = agent.get(&url).header("Range", "bytes=0-0").call().expect("range request answers");
    let status = response.status().as_u16();
    let accepts =
        response.headers().get("accept-ranges").and_then(|value| value.to_str().ok()).unwrap_or_default().to_ascii_lowercase();
    assert!(status == 206 || (status == 200 && accepts == "bytes"), "status {status}");

    adapter.call("auth.logout", serde_json::json!({}));
}
