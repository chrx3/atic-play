//! Host integration: the real adapter binary against a fake local archive.org.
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

const ADAPTER_EXE: &str = env!("CARGO_BIN_EXE_play-adapter-archive");
const FAKE_ID: &str = "fake-album-demo";
const FAKE_CREATOR: &str = "Creador Demo";
const AUDIO_BODY: &[u8] = b"0123456789abcdef0123456789abcdef";

fn unique_base(name: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    std::env::temp_dir().join(format!("play-adapter-archive-{name}-{}-{nanos}", std::process::id()))
}

// ------------------------------------------------------------ fake archive.org

fn search_answer() -> String {
    serde_json::json!({
        "response": {
            "numFound": 1,
            "start": 0,
            "docs": [{
                "identifier": FAKE_ID,
                "title": "Disco de mentira",
                "creator": FAKE_CREATOR,
                "downloads": "42",
            }],
        },
    })
    .to_string()
}

fn metadata_answer() -> String {
    serde_json::json!({
        "metadata": {
            "identifier": FAKE_ID,
            "title": "Disco de mentira",
            "creator": FAKE_CREATOR,
            "date": "2024-03-01",
            "mediatype": "audio",
            "collection": ["audio_music"],
        },
        "files": [
            {"name": "song1.flac", "format": "Flac", "size": "4000", "length": "120.5", "title": "Mentira uno", "track": "01", "source": "original"},
            {"name": "song1.mp3", "format": "VBR MP3", "size": "2000", "length": "120.5", "bitrate": "128", "title": "Mentira uno", "track": "01", "source": "derivative"},
            {"name": "song2.mp3", "format": "MP3", "size": "1500", "length": "90", "title": "Mentira dos", "track": "02", "source": "original"},
            {"name": "cover.jpg", "format": "JPEG", "size": "999"},
        ],
    })
    .to_string()
}

struct FakeArchive {
    base: String,
    stop: Arc<AtomicBool>,
}

impl FakeArchive {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("fake server binds");
        listener.set_nonblocking(true).expect("fake server is polled");
        let base = format!("http://{}", listener.local_addr().expect("local addr"));
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(120);
            let mut served = 0u32;
            while !flag.load(Ordering::SeqCst) && Instant::now() < deadline && served < 500 {
                match listener.accept() {
                    Ok((stream, _)) => {
                        served += 1;
                        serve(stream);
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

impl Drop for FakeArchive {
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

fn serve(mut stream: std::net::TcpStream) {
    let head = read_head(&mut stream);
    let path = head.lines().next().unwrap_or_default().split_whitespace().nth(1).unwrap_or_default().to_string();
    let route = path.split('?').next().unwrap_or_default();
    let (status, content_type, payload): (_, &str, Vec<u8>) = if route == "/advancedsearch.php" {
        ("200 OK", "application/json", search_answer().into_bytes())
    } else if route == format!("/metadata/{FAKE_ID}") {
        ("200 OK", "application/json", metadata_answer().into_bytes())
    } else if route.starts_with("/metadata/") {
        ("404 Not Found", "application/json", b"{}".to_vec())
    } else if route.starts_with("/download/") {
        let has_range = head.to_ascii_lowercase().contains("range:");
        if has_range {
            let body = AUDIO_BODY[..1].to_vec();
            let head = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Type: audio/mpeg\r\nContent-Range: bytes 0-0/{}\r\nContent-Length: 1\r\nConnection: close\r\n\r\n",
                AUDIO_BODY.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&body);
            let _ = stream.flush();
            return;
        }
        ("200 OK", "audio/mpeg", AUDIO_BODY.to_vec())
    } else {
        ("200 OK", "application/json", b"{}".to_vec())
    };
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(&payload);
    let _ = stream.flush();
}

// ------------------------------------------------------------ host sandbox

struct Sandbox {
    base: PathBuf,
    host: ExternalHost,
}

impl Sandbox {
    fn start(fake: &FakeArchive, name: &str) -> Self {
        let base = unique_base(name);
        let dir = base.join("adapters").join("archive");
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
            r#"{{"providerId": "archive", "name": "Internet Archive", "version": "0.1.0",
            "apiVersion": "1.0", "entry": {{"command": "adapter", "args": ["--api-base", {:?}]}},
            "capabilities": ["catalog", "stream"],
            "permissions": {{"networkHosts": ["127.0.0.1"], "allowLocalFileAudio": false, "allowBrowserOpen": false}},
            "auth": {{"kind": "none"}}, "sha256": "{hash}"}}"#,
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

fn activated(fake: &FakeArchive, name: &str) -> (Sandbox, Arc<ExternalProvider>) {
    let sandbox = Sandbox::start(fake, name);
    sandbox.host.approve("archive").expect("consent approves");
    let provider = sandbox.host.activate("archive").expect("adapter activates");
    (sandbox, provider)
}

#[test]
fn handshake_search_home_album_and_ranges() {
    let fake = FakeArchive::start();
    let (_sandbox, provider) = activated(&fake, "handshake");

    let info = Provider::info(&*provider);
    assert_eq!(info.id, "archive");
    assert_eq!(info.kind, "external");
    assert!(info.capabilities.catalog && info.capabilities.stream);

    let found = provider.search("mentira").expect("search works");
    assert_eq!(found.albums.len(), 1);
    assert_eq!(found.albums[0].id, FAKE_ID);
    assert!(provider.search("   ").expect("blank search").is_empty());

    let home = provider.home().expect("home works");
    assert_eq!(home.len(), 4);
    assert_eq!(home[0].title, "Conciertos en vivo");

    let detail = provider.album(FAKE_ID).expect("album works");
    assert_eq!(detail.tracks.len(), 2);
    assert_eq!(detail.tracks[0].id, format!("{FAKE_ID}/song1"));
    // The group resolves to the lossless original, not the mp3 twin.
    let info = provider.stream(&detail.tracks[0].id, &StreamRequest::default()).expect("resolves");
    assert_eq!(info.content_length(), Some(AUDIO_BODY.len() as u64));
    assert_eq!(info.bitrate, None);

    assert!(!provider.search_suggestions("ment").expect("suggestions work").is_empty());
    assert_eq!(provider.artist(FAKE_CREATOR).expect("artist works").albums.len(), 1);
    assert_eq!(provider.up_next(&detail.tracks[0].id).expect("up next works").len(), 2);
    assert!(provider.find_by_isrc("ESXYZ1234567").expect("lookup works").is_none());
    assert!(provider.lyrics_lrc(&detail.tracks[0].id).is_err());
    assert!(provider.album("missing-item").is_err());
}

#[test]
fn clean_shutdown_leaves_no_orphans() {
    let fake = FakeArchive::start();
    let (sandbox, provider) = activated(&fake, "orphan");
    let pid = play_external::connection_pid(&provider.connection().expect("live connection")).expect("a live child");
    drop(provider);
    sandbox.host.deactivate("archive");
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
        // The data dir lives under the temp dir; the OS reclaims it.
    }
}

/// Read-only check against the real archive.org (needs network; run by hand).
#[test]
#[ignore]
fn real_archive_search_album_and_range() {
    let mut adapter = DirectAdapter::spawn();
    let hello = adapter.call("initialize", serde_json::json!({"host": {"apiVersion": "1.0", "maxMessageBytes": 8388608, "locale": "es-CL"}}));
    assert_eq!(hello["result"]["providerId"], "archive");

    let search = adapter.call("catalog.search", serde_json::json!({"query": "grateful dead", "limit": 5}));
    let albums = search["result"]["albums"].as_array().expect("albums list");
    assert!(!albums.is_empty(), "the real search answers albums");

    let album = adapter.call("catalog.album", serde_json::json!({"albumId": "japanese-polydor-box"}));
    let tracks = album["result"]["tracks"].as_array().expect("track list");
    assert!(!tracks.is_empty(), "the real item has playable files");
    let track_id = tracks[0]["id"].as_str().expect("track id").to_string();

    let resolved = adapter.call("audio.resolve", serde_json::json!({"trackId": track_id, "quality": {"preference": "high"}}));
    let url = resolved["result"]["url"].as_str().expect("stream url").to_string();
    assert!(url.starts_with("https://archive.org/download/"), "{url}");

    // archive.org must answer 206 to `Range` with a total length (the host requires it).
    let config = ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(20))).build();
    let agent = ureq::Agent::new_with_config(config);
    let response = agent
        .get(&url)
        .header("Range", "bytes=0-0")
        .call()
        .expect("range request answers");
    assert_eq!(response.status().as_u16(), 206);
    let total = response.headers().get("content-range").and_then(|value| value.to_str().ok()).unwrap_or_default().to_string();
    assert!(total.starts_with("bytes 0-0/"), "{total}");
}
