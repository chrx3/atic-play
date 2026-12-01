//! The author-side conformance checker: the demo passes, defective adapters fail.
//!
//! Temp dirs only, never real user paths. Every check is bounded by the protocol
//! timeouts, so a silent or stuck adapter fails the suite fast instead of hanging it.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use play_external::check::{CheckOptions, run_check};

const DEMO_EXE: &str = env!("CARGO_BIN_EXE_play-external-demo-adapter");
const FAULTY_EXE: &str = env!("CARGO_BIN_EXE_play-external-faulty-adapter");

fn unique_base(name: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    std::env::temp_dir().join(format!("play-external-check-{name}-{}-{nanos}", std::process::id()))
}

fn make_executable(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = std::fs::metadata(path).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(path, permissions).unwrap();
    }
}

/// Stages an adapter folder running `exe` with `args` and its manifest (real hash).
fn stage(name: &str, id: &str, exe: &str, args: &[&str], capabilities: &str) -> PathBuf {
    let base = unique_base(name);
    let dir = base.join("adapters").join(id);
    std::fs::create_dir_all(&dir).unwrap();
    let target = dir.join("adapter");
    std::fs::copy(exe, &target).unwrap();
    make_executable(&target);
    let quoted: Vec<String> = args.iter().map(|arg| format!("{arg:?}")).collect();
    let hash = play_external::sha256_of(&target).unwrap();
    std::fs::write(
        dir.join("provider.json"),
        format!(
            r#"{{
            "providerId": "{id}",
            "name": "Adapter {id}",
            "version": "0.1.0",
            "apiVersion": "1.0",
            "entry": {{"command": "adapter", "args": [{}]}},
            "capabilities": [{capabilities}],
            "permissions": {{"networkHosts": ["127.0.0.1"]}},
            "auth": {{"kind": "none"}},
            "sha256": "{hash}"
        }}"#,
            quoted.join(", ")
        ),
    )
    .unwrap();
    base
}

fn adapter_dir(base: &Path, id: &str) -> PathBuf {
    base.join("adapters").join(id)
}

struct FakeAudio {
    url: String,
}

impl FakeAudio {
    /// Serves `body` with `bytes=0-0` ranges, like the host probes it.
    fn start(body: Vec<u8>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/audio.mp3", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming().take(4) {
                let Ok(mut stream) = stream else { continue };
                let body = body.clone();
                std::thread::spawn(move || {
                    let mut data = Vec::new();
                    let mut chunk = [0u8; 2048];
                    while !data.windows(4).any(|window| window == b"\r\n\r\n") {
                        match stream.read(&mut chunk) {
                            Ok(0) | Err(_) => return,
                            Ok(read) => data.extend_from_slice(&chunk[..read]),
                        }
                        if data.len() > 16 * 1024 {
                            return;
                        }
                    }
                    let payload = body[..1].to_vec();
                    let head = format!(
                        "HTTP/1.1 206 X\r\nContent-Type: audio/mpeg\r\nAccept-Ranges: bytes\r\nContent-Range: bytes 0-0/{}\r\nContent-Length: 1\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.write_all(&payload);
                    let _ = stream.flush();
                });
            }
        });
        Self { url }
    }
}

#[test]
fn the_demo_adapter_passes_quick_and_full() {
    let audio = FakeAudio::start(b"0123456789abcdef".to_vec());
    let args = ["--audio-url", &audio.url];
    let base = stage(
        "demo",
        "demo",
        DEMO_EXE,
        &args,
        r#""catalog", "library", "stream", "write", "lyrics", "isrcLookup", "radio", "history""#,
    );
    let dir = adapter_dir(&base, "demo");
    for quick in [true, false] {
        let report = run_check(&dir, CheckOptions::new(quick));
        assert_eq!(report.failures(), 0, "quick={quick}:\n{}", report.human());
        assert!(report.passes());
        assert!(report.human().contains("Resumen:"));
        assert_eq!(report.to_json()["summary"]["fallos"], serde_json::json!(0));
    }
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn a_missing_folder_fails_without_hanging() {
    let base = unique_base("missing");
    let start = Instant::now();
    let report = run_check(&base.join("adapters").join("demo"), CheckOptions::new(true));
    assert!(start.elapsed() < Duration::from_secs(10));
    assert!(!report.passes());
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn bad_shape_fails_search() {
    let base = stage("bad-shape", "faulty", FAULTY_EXE, &["--fault", "bad-shape"], r#""catalog", "stream""#);
    let report = run_check(&adapter_dir(&base, "faulty"), CheckOptions::new(true));
    assert!(report.failures() >= 1, "\n{}", report.human());
    assert!(report.human().contains("catalog.search"));
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn huge_lists_fail_the_limit() {
    let base = stage("huge-list", "faulty", FAULTY_EXE, &["--fault", "huge-list"], r#""catalog", "stream""#);
    let report = run_check(&adapter_dir(&base, "faulty"), CheckOptions::new(true));
    assert!(report.failures() >= 1, "\n{}", report.human());
    assert!(report.human().contains("500"));
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn colon_ids_fail() {
    let base = stage("colon-id", "faulty", FAULTY_EXE, &["--fault", "colon-id"], r#""catalog", "stream""#);
    let report = run_check(&adapter_dir(&base, "faulty"), CheckOptions::new(true));
    assert!(report.failures() >= 1, "\n{}", report.human());
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn long_urls_fail() {
    let base = stage("long-url", "faulty", FAULTY_EXE, &["--fault", "long-url"], r#""catalog", "stream""#);
    let report = run_check(&adapter_dir(&base, "faulty"), CheckOptions::new(true));
    assert!(report.failures() >= 1, "\n{}", report.human());
    assert!(report.human().contains("2048"));
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn noisy_stdout_fails_the_protocol_probe() {
    let base = stage("noisy", "faulty", FAULTY_EXE, &["--fault", "noisy"], r#""catalog", "stream""#);
    let report = run_check(&adapter_dir(&base, "faulty"), CheckOptions::new(true));
    assert!(report.failures() >= 1, "\n{}", report.human());
    assert!(report.human().contains("stdout"));
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn a_silent_adapter_fails_fast_instead_of_hanging() {
    let base = stage("silent", "faulty", FAULTY_EXE, &["--fault", "silent"], r#""catalog", "stream""#);
    let start = Instant::now();
    let report = run_check(&adapter_dir(&base, "faulty"), CheckOptions::new(true));
    // A 5 s handshake timeout plus probes: bounded well under half a minute.
    assert!(start.elapsed() < Duration::from_secs(25), "took {:?}", start.elapsed());
    assert!(report.failures() >= 1, "\n{}", report.human());
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn an_adapter_that_ignores_eof_fails_shutdown() {
    let base = stage("no-exit", "faulty", FAULTY_EXE, &["--fault", "no-exit"], r#""catalog", "stream""#);
    let start = Instant::now();
    let report = run_check(&adapter_dir(&base, "faulty"), CheckOptions::new(true));
    assert!(start.elapsed() < Duration::from_secs(25), "took {:?}", start.elapsed());
    assert!(report.failures() >= 1, "\n{}", report.human());
    assert!(report.human().contains("apagado"));
    let _ = std::fs::remove_dir_all(&base);
}
