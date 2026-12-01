//! The macOS Seatbelt sandbox around adapters.
//!
//! The demo adapter learns two `test.*` helpers for this: `test.write_outside` tries a
//! file write where the sandbox forbids it, and `test.connect` tries a loopback TCP
//! connection. With the sandbox active both fail; with `Off` both succeed.

#![cfg(target_os = "macos")]

use std::io::Read;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use play_external::{ExternalHost, SandboxMode, sandbox_available};

const DEMO_EXE: &str = env!("CARGO_BIN_EXE_play-external-demo-adapter");

struct Env {
    base: PathBuf,
}

impl Env {
    fn host(&self, mode: SandboxMode) -> ExternalHost {
        let host = ExternalHost::new(
            &self.base.join("adapters"),
            &self.base.join("data"),
            &self.base.join("settings").join("consent.json"),
        );
        host.set_sandbox_mode(mode);
        host
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

fn unique_base(name: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    std::env::temp_dir().join(format!("play-external-sandbox-{name}-{}-{nanos}", std::process::id()))
}

fn manifest_json(hash: &str, network_hosts: &str) -> String {
    format!(
        r#"{{
        "providerId": "demo",
        "name": "Adaptador demo",
        "version": "0.1.0",
        "apiVersion": "1.0",
        "entry": {{"command": "adapter", "args": []}},
        "capabilities": ["catalog"],
        "permissions": {{"networkHosts": [{network_hosts}]}},
        "auth": {{"kind": "none"}},
        "sha256": "{hash}"
    }}"#
    )
}

fn stage(base: &Path, network_hosts: &str) {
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
    std::fs::write(dir.join("provider.json"), manifest_json(&hash, network_hosts)).unwrap();
}

fn probe_path(name: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    // A fixed spot in the shared `/tmp`, never the private `TMPDIR` of the adapter.
    PathBuf::from(format!("/tmp/atic-play-sandbox-probe-{name}-{}-{nanos}", std::process::id()))
}

#[test]
fn sandbox_is_available_on_this_mac() {
    assert!(sandbox_available(), "sandbox-exec should exist on macOS");
}

#[test]
fn writing_outside_fails_with_sandbox_and_works_without() {
    let path = probe_path("write");
    let _ = std::fs::remove_file(&path);
    let path_text = path.to_string_lossy().to_string();

    for mode in [SandboxMode::Auto, SandboxMode::Off] {
        let env = Env { base: unique_base("write") };
        stage(&env.base, r#""127.0.0.1""#);
        let host = env.host(mode);
        host.approve("demo").unwrap();
        let provider = host.activate("demo").unwrap();
        let report = provider
            .raw_call("test.write_outside", serde_json::json!({ "path": path_text }))
            .expect("the probe answers");
        if mode == SandboxMode::Auto {
            assert_eq!(report.get("wrote"), Some(&serde_json::Value::Bool(false)), "{report:?}");
        } else {
            assert_eq!(report.get("wrote"), Some(&serde_json::Value::Bool(true)), "{report:?}");
        }
    }
    let _ = std::fs::remove_file(&path);
}

#[test]
fn connecting_fails_without_network_hosts_and_works_without_sandbox() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming().take(4) {
            let Ok(mut stream) = stream else { continue };
            let mut chunk = [0u8; 64];
            let _ = stream.read(&mut chunk);
        }
    });
    let params = serde_json::json!({ "host": "127.0.0.1", "port": port });

    // No hosts declared: the sandbox denies the network.
    let env = Env { base: unique_base("nonet") };
    stage(&env.base, "");
    let host = env.host(SandboxMode::Auto);
    host.approve("demo").unwrap();
    let provider = host.activate("demo").unwrap();
    let report = provider.raw_call("test.connect", params.clone()).expect("the probe answers");
    assert_eq!(report.get("connected"), Some(&serde_json::Value::Bool(false)), "{report:?}");

    // Same adapter without sandbox: the loopback connection works.
    let env = Env { base: unique_base("nonet-off") };
    stage(&env.base, "");
    let host = env.host(SandboxMode::Off);
    host.approve("demo").unwrap();
    let provider = host.activate("demo").unwrap();
    let report = provider.raw_call("test.connect", params).expect("the probe answers");
    assert_eq!(report.get("connected"), Some(&serde_json::Value::Bool(true)), "{report:?}");
}

#[test]
fn declared_hosts_keep_loopback_working_under_sandbox() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming().take(2) {
            let Ok(mut stream) = stream else { continue };
            let mut chunk = [0u8; 64];
            let _ = stream.read(&mut chunk);
        }
    });
    // Seatbelt cannot filter by hostname (documented honestly): declared hosts mean
    // network traffic is allowed, so loopback keeps working.
    let env = Env { base: unique_base("hosts") };
    stage(&env.base, r#""127.0.0.1""#);
    let host = env.host(SandboxMode::Auto);
    host.approve("demo").unwrap();
    let provider = host.activate("demo").unwrap();
    let report = provider
        .raw_call("test.connect", serde_json::json!({ "host": "127.0.0.1", "port": port }))
        .expect("the probe answers");
    assert_eq!(report.get("connected"), Some(&serde_json::Value::Bool(true)), "{report:?}");
}

#[test]
fn killing_the_child_kills_the_adapter_under_sandbox() {
    let env = Env { base: unique_base("orphan") };
    stage(&env.base, r#""127.0.0.1""#);
    let host = env.host(SandboxMode::Auto);
    host.approve("demo").unwrap();
    let provider = host.activate("demo").unwrap();
    let report = provider.raw_call("test.pid", serde_json::json!({})).expect("pid");
    let pid = report.get("pid").and_then(|value| value.as_u64()).expect("a pid") as u32;
    drop(provider);
    host.deactivate("demo");
    // The child IS the sandboxed adapter (`sandbox-exec` execs it): `ps` must fail soon.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let gone = std::process::Command::new("ps").arg("-p").arg(pid.to_string()).output().is_ok_and(|out| !out.status.success());
        if gone || Instant::now() > deadline {
            assert!(gone, "the sandboxed adapter {pid} is still alive");
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}
