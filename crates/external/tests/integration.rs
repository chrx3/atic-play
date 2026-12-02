//! End-to-end tests of the external host against the demo adapter.
//!
//! Nothing here touches the network beyond 127.0.0.1 or real user paths: every folder is a
//! fresh temporary dir and every audio url is a local fake TCP server.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use play_external::{ExternalHost, ExternalProvider, ProviderError};
use play_provider::Provider;

const DEMO_EXE: &str = env!("CARGO_BIN_EXE_play-external-demo-adapter");

struct TestEnv {
    base: PathBuf,
    host: ExternalHost,
}

impl TestEnv {
    fn adapter_dir(&self) -> PathBuf {
        self.base.join("adapters").join("demo")
    }

    fn data_dir(&self) -> PathBuf {
        self.base.join("data").join("demo")
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

fn unique_base(name: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    std::env::temp_dir().join(format!("play-external-{name}-{}-{nanos}", std::process::id()))
}

fn manifest_json(hash: &str, extra_args: &[String]) -> String {
    let args: Vec<String> = extra_args.iter().map(|arg| format!("{arg:?}")).collect();
    format!(
        r#"{{
        "providerId": "demo",
        "name": "Adaptador demo",
        "version": "0.1.0",
        "apiVersion": "1.0",
        "entry": {{"command": "adapter", "args": [{}]}},
        "capabilities": ["catalog", "library", "stream", "write", "lyrics", "isrcLookup", "radio", "history"],
        "permissions": {{"networkHosts": ["127.0.0.1"], "allowLocalFileAudio": false, "allowBrowserOpen": true}},
        "auth": {{"kind": "fields", "fields": [{{"key": "code", "label": "Código", "secret": true}}]}},
        "sha256": "{hash}"
    }}"#,
        args.join(", ")
    )
}

/// Installs the demo adapter into a fresh sandbox and returns its host (not activated yet).
fn sandbox(name: &str, extra_args: &[String]) -> TestEnv {
    let base = unique_base(name);
    let dir = base.join("adapters").join("demo");
    std::fs::create_dir_all(&dir).unwrap();
    let exe = dir.join("adapter");
    std::fs::copy(DEMO_EXE, &exe).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = std::fs::metadata(&exe).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&exe, permissions).unwrap();
    }
    let hash = play_external::sha256_of(&exe).unwrap();
    std::fs::write(dir.join("provider.json"), manifest_json(&hash, extra_args)).unwrap();
    let host = ExternalHost::new(
        &base.join("adapters"),
        &base.join("data"),
        &base.join("settings").join("consent.json"),
    );
    TestEnv { base, host }
}

fn activated(name: &str, extra_args: &[String]) -> (TestEnv, Arc<ExternalProvider>) {
    let env = sandbox(name, extra_args);
    env.host.approve("demo").unwrap();
    let provider = env.host.activate("demo").unwrap();
    (env, provider)
}

// ------------------------------------------------------------ a fake audio server

struct FakeAudio {
    url: String,
    requests: Arc<std::sync::Mutex<Vec<String>>>,
}

impl FakeAudio {
    /// Serves `body`: 206 with `Content-Range` when the request carries `Range`, else 200.
    /// With `with_ranges = false` the 200 answers without `Accept-Ranges` (no seeking).
    fn start(body: Vec<u8>, with_ranges: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/audio.mp3", listener.local_addr().unwrap());
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_clone = Arc::clone(&seen);
        std::thread::spawn(move || {
            for stream in listener.incoming().take(8) {
                let Ok(mut stream) = stream else { continue };
                let seen = Arc::clone(&seen_clone);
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
                    let text = String::from_utf8_lossy(&data).to_string();
                    seen.lock().unwrap().push(text.clone());
                    let has_range = text.to_ascii_lowercase().contains("range:");
                    let (status, headers, payload) = if has_range && with_ranges {
                        (
                            206,
                            format!(
                                "Accept-Ranges: bytes\r\nContent-Range: bytes 0-0/{}\r\nContent-Length: 1\r\n",
                                body.len()
                            ),
                            body[..1].to_vec(),
                        )
                    } else if with_ranges {
                        (
                            200,
                            format!("Accept-Ranges: bytes\r\nContent-Length: {}\r\n", body.len()),
                            body,
                        )
                    } else {
                        (200, format!("Content-Length: {}\r\n", body.len()), body)
                    };
                    let head = format!(
                        "HTTP/1.1 {status} X\r\nContent-Type: audio/mpeg\r\n{headers}Connection: close\r\n\r\n"
                    );
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.write_all(&payload);
                    let _ = stream.flush();
                });
            }
        });
        Self { url, requests: seen }
    }
}

// ------------------------------------------------------------ the suite

#[test]
fn handshake_search_and_capabilities() {
    let (_env, provider) = activated("handshake", &[]);
    let info = Provider::info(&*provider);
    assert_eq!(info.id, "demo");
    assert_eq!(info.kind, "external");
    assert_eq!(info.name, "Adaptador demo");
    assert!(info.capabilities.catalog && info.capabilities.stream && info.capabilities.lyrics);
    assert!(info.capabilities.isrc_lookup && info.capabilities.radio && info.capabilities.history);

    let found = provider.search("demo").unwrap();
    assert_eq!(found.songs.len(), 2);
    assert_eq!(found.songs[0].title, "Canción demo uno");
    assert_eq!(found.songs[0].id, "demo-t1");
    assert!(provider.search("   ").unwrap().is_empty());

    let suggestions = provider.search_suggestions("canción").unwrap();
    assert!(!suggestions.is_empty());

    let home = provider.home().unwrap();
    assert_eq!(home.len(), 1);
    assert_eq!(home[0].title, "Demo");

    let detail = provider.album("demo-al1").unwrap();
    assert_eq!(detail.tracks.len(), 1);
    assert_eq!(provider.artist("demo-ar1").unwrap().top_songs.len(), 1);
    assert_eq!(provider.playlist("demo-pl1").unwrap().len(), 1);
    assert_eq!(provider.up_next("demo-t1").unwrap().len(), 1);
    assert_eq!(provider.find_by_isrc("esxyz1234567").unwrap().unwrap().id, "demo-t1");
    assert!(provider.find_by_isrc("ZZZZZZZZZZZZ").unwrap().is_none());
    assert_eq!(provider.lyrics_lrc("demo-t1").unwrap(), "[00:01.50]Hola\n");
    assert_eq!(provider.liked_songs().unwrap().len(), 1);
    assert_eq!(provider.library_playlists().unwrap().len(), 1);
    assert_eq!(provider.library_albums().unwrap().len(), 1);
    assert_eq!(provider.library_artists().unwrap().len(), 1);
    assert_eq!(provider.history().unwrap().len(), 1);
    assert_eq!(provider.account().unwrap().name, "Ana Demo");
    provider.set_liked("demo-t1", true).unwrap();
    provider.add_to_playlist("demo-pl1", "demo-t1").unwrap();
    assert_eq!(provider.create_playlist("Nueva", "demo-t1").unwrap(), "demo-pl9");

    // The guided login: signed out, one secret field, then done.
    assert!(!provider.auth_status().unwrap());
    assert_eq!(Provider::status(&*provider), play_provider::ProviderStatus::SignedOut);
    let step = provider.start_login().unwrap();
    assert!(matches!(step, play_external::AuthStep::AskField { .. }));
    assert!(matches!(provider.submit_field("code", "123456").unwrap(), play_external::AuthStep::Done));
    assert!(provider.auth_status().unwrap());
    assert_eq!(Provider::status(&*provider), play_provider::ProviderStatus::Connected);
    provider.logout().unwrap();
    assert!(!provider.auth_status().unwrap());
}

#[test]
fn resolve_checks_ranges_like_subsonic() {
    let audio = FakeAudio::start(b"0123456789abcdef".to_vec(), true);
    let no_range = FakeAudio::start(b"0123456789abcdef".to_vec(), false);
    let args = vec![
        "--audio-url".to_string(),
        audio.url.clone(),
        "--audio-url-no-range".to_string(),
        no_range.url.clone(),
    ];
    let (_env, provider) = activated("ranges", &args);

    let info = provider.stream("demo-t1", &play_provider::StreamRequest::default()).unwrap();
    assert_eq!(info.content_length(), Some(16));
    assert_eq!(info.bitrate, Some(128_000));
    let probe = audio.requests.lock().unwrap();
    assert!(probe.iter().any(|request| request.to_ascii_lowercase().contains("range: bytes=0-0")), "{probe:?}");

    let error = provider.stream("no-range", &play_provider::StreamRequest::default()).unwrap_err();
    assert!(matches!(error, ProviderError::Unavailable(_)), "{error:?}");

    assert_eq!(
        provider.stream("missing", &play_provider::StreamRequest::default()).unwrap_err(),
        ProviderError::NotFound
    );
}

#[test]
fn a_hanging_adapter_times_out() {
    let (_env, provider) = activated("timeout", &[]);
    let connection = provider_connection(&provider);
    let error = connection
        .call_raw_with_timeout("catalog.search", serde_json::json!({"query": "sleep"}), Duration::from_millis(400))
        .unwrap_err();
    assert!(matches!(error, play_external::ExternalError::Network(_)), "{error:?}");
}

#[test]
fn a_slow_call_is_cancelled() {
    let (_env, provider) = activated("cancel", &[]);
    let connection = provider_connection(&provider);
    let call = connection.start_call("catalog.search", serde_json::json!({"query": "slow"})).unwrap();
    std::thread::sleep(Duration::from_millis(400));
    connection.cancel(call.id);
    let error = connection.wait_call(call, Duration::from_secs(10)).unwrap_err();
    assert!(matches!(error, play_external::ExternalError::Cancelled), "{error:?}");
}

#[test]
fn an_oversized_answer_kills_the_connection() {
    let (_env, provider) = activated("big", &[]);
    let connection = provider_connection(&provider);
    let error = connection
        .call_raw_with_timeout("catalog.search", serde_json::json!({"query": "big"}), Duration::from_secs(10))
        .unwrap_err();
    assert!(matches!(error, play_external::ExternalError::Unavailable(_)), "{error:?}");
    assert!(connection.is_dead());
}

#[test]
fn crash_restarts_lazily_and_repeated_spawn_failures_disable() {
    let (_env, provider) = activated("crash", &[]);
    assert_eq!(provider.search("demo").unwrap().songs.len(), 2);
    // The crash kills the process; the call fails.
    let error = provider.search("crash").unwrap_err();
    assert!(matches!(error, ProviderError::Unavailable(_)), "{error:?}");
    // The next call respawns lazily and works again.
    assert_eq!(provider.search("demo").unwrap().songs.len(), 2);

    // Now break the executable: three spawn failures disable the adapter.
    let exe = provider.dir().join("adapter");
    std::fs::remove_file(&exe).unwrap();
    // Drops the live connection first so the next call must respawn.
    provider.shutdown();
    for _ in 0..3 {
        assert!(provider.search("demo").is_err());
    }
    let error = provider.search("demo").unwrap_err();
    assert!(matches!(error, ProviderError::Unavailable(_)), "{error:?}");
    assert!(error.to_string().contains("desactivado"));
    provider.reactivate();
}

#[test]
fn a_changed_executable_revokes_the_consent() {
    let (env, provider) = activated("hash", &[]);
    assert_eq!(provider.search("demo").unwrap().songs.len(), 2);
    // Tamper with the executable on disk.
    let exe = env.adapter_dir().join("adapter");
    let mut bytes = std::fs::read(&exe).unwrap();
    bytes.extend_from_slice(b"tampered");
    std::fs::write(&exe, &bytes).unwrap();
    drop(provider);
    env.host.deactivate("demo");
    let error = env.host.activate("demo").unwrap_err();
    assert!(matches!(error, play_external::ExternalError::HashChanged), "{error:?}");
    // The stored approval lapses: even the request must be approved again.
    assert!(env.host.consent_request("demo").is_ok());
}

#[test]
fn malicious_manifests_never_run() {
    let base = unique_base("malicious");
    let adapters = base.join("adapters");
    // An id with uppercase and a command escaping its folder.
    let evil = adapters.join("demo");
    std::fs::create_dir_all(&evil).unwrap();
    std::fs::write(
        evil.join("provider.json"),
        r#"{"providerId": "Malo!","name": "x","version": "1","apiVersion": "1.0",
        "entry": {"command": "../fuera", "args": []}, "capabilities": [],
        "permissions": {}, "auth": {"kind": "none"}, "sha256": "aabb"}"#,
    )
    .unwrap();
    let host = ExternalHost::new(&adapters, &base.join("data"), &base.join("consent.json"));
    let found = host.discover();
    assert_eq!(found.len(), 1);
    assert!(found[0].problem.is_some());
    assert!(host.activate("demo").is_err());
    // Nothing was ever launched: no data dir appeared.
    assert!(!base.join("data").join("demo").exists());
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn the_adapter_sees_a_clean_environment() {
    // Secrets of the parent must never reach the child.
    unsafe {
        std::env::set_var("ATIC_DEMO_PARENT_SECRET", "secreto-del-padre");
        std::env::set_var("ATIC_DEMO_OTHER_TOKEN", "otro-secreto");
    }
    let (env, provider) = activated("env", &[]);
    let report = provider.raw_call("test.env", serde_json::json!({})).unwrap();
    unsafe {
        std::env::remove_var("ATIC_DEMO_PARENT_SECRET");
        std::env::remove_var("ATIC_DEMO_OTHER_TOKEN");
    }
    assert_eq!(report.get("hasParentSecret").and_then(|value| value.as_bool()), Some(false));
    assert_eq!(report.get("hasOtherToken").and_then(|value| value.as_bool()), Some(false));
    assert_eq!(report.get("aticProvider").and_then(|value| value.as_str()), Some("1"));
    assert_eq!(report.get("path").and_then(|value| value.as_str()), Some("/usr/bin:/bin:/usr/sbin:/sbin"));
    // The adapter gets the real path of its data dir (macOS symlinks `/var`).
    let child_data = report.get("aticDataDir").and_then(|value| value.as_str()).unwrap().to_string();
    assert_eq!(
        std::fs::canonicalize(&child_data).unwrap(),
        std::fs::canonicalize(env.data_dir()).unwrap()
    );
    // macOS symlinks `/var` to `/private/var`: compare canonical paths.
    let child_cwd = report.get("cwd").and_then(|value| value.as_str()).unwrap().to_string();
    let child_cwd = std::fs::canonicalize(&child_cwd).unwrap_or(child_cwd.into());
    let our_cwd = std::fs::canonicalize(env.adapter_dir()).unwrap();
    assert_eq!(child_cwd, our_cwd);
}

#[test]
fn stderr_is_bounded() {
    let (_env, provider) = activated("stderr", &[]);
    provider.raw_call("test.noisy", serde_json::json!({})).unwrap();
    // The adapter wrote 200 KiB; the ring keeps the last 64 KiB.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let log = provider.stderr_log();
        if log.len() >= 64 * 1024 || Instant::now() > deadline {
            assert!(log.len() <= 64 * 1024, "{}", log.len());
            assert!(!log.is_empty());
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn no_orphans_remain_after_shutdown() {
    let (env, provider) = activated("orphan", &[]);
    let pid = provider_pid(&provider).expect("a live child");
    drop(provider);
    env.host.deactivate("demo");
    // The child is reaped: `ps -p` must fail soon.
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

#[test]
fn discovery_never_executes_and_activation_needs_consent() {
    let env = sandbox("consent", &[]);
    let found = env.host.discover();
    assert_eq!(found.len(), 1);
    assert!(found[0].problem.is_none());
    assert!(!found[0].approved);
    let error = env.host.activate("demo").unwrap_err();
    assert!(matches!(error, play_external::ExternalError::ConsentRequired), "{error:?}");
    let request = env.host.consent_request("demo").unwrap();
    assert_eq!(request.provider_id, "demo");
    assert!(request.warning_es().contains("tercero"));
    env.host.approve("demo").unwrap();
    assert!(env.host.discover()[0].approved);
    let provider = env.host.activate("demo").unwrap();
    assert_eq!(provider.search("demo").unwrap().songs.len(), 2);
}

// ------------------------------------------------------------ helpers reaching the live process

fn provider_connection(provider: &Arc<ExternalProvider>) -> Arc<play_external::AdapterConnection> {
    // The provider shook hands at `start`, so a live connection exists.
    provider.connection().expect("the adapter runs")
}

fn provider_pid(provider: &Arc<ExternalProvider>) -> Option<u32> {
    let report = provider.raw_call("test.pid", serde_json::json!({})).ok()?;
    report.get("pid").and_then(|value| value.as_u64()).map(|pid| pid as u32)
}
