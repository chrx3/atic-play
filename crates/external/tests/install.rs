//! Installing and uninstalling adapters from a folder.
//!
//! Temp dirs only, never real user paths. Installing never executes anything: the
//! approval stays a separate step.

use std::path::{Path, PathBuf};

use play_external::{ExternalError, ExternalHost};

const DEMO_EXE: &str = env!("CARGO_BIN_EXE_play-external-demo-adapter");

fn unique_base(name: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    std::env::temp_dir().join(format!("play-external-install-{name}-{}-{nanos}", std::process::id()))
}

fn manifest_json(hash: &str) -> String {
    format!(
        r#"{{
        "providerId": "demo",
        "name": "Adaptador demo",
        "version": "0.1.0",
        "apiVersion": "1.0",
        "entry": {{"command": "adapter", "args": []}},
        "capabilities": ["catalog", "library", "stream"],
        "permissions": {{"networkHosts": ["127.0.0.1"]}},
        "auth": {{"kind": "none"}},
        "sha256": "{hash}"
    }}"#
    )
}

/// Stages a source folder with the demo binary and its manifest (with the real hash).
fn stage_source(base: &Path) -> PathBuf {
    let src = base.join("src-demo");
    std::fs::create_dir_all(&src).unwrap();
    let exe = src.join("adapter");
    std::fs::copy(DEMO_EXE, &exe).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = std::fs::metadata(&exe).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&exe, permissions).unwrap();
    }
    let hash = play_external::sha256_of(&exe).unwrap();
    std::fs::write(src.join("provider.json"), manifest_json(&hash)).unwrap();
    src
}

struct Env {
    base: PathBuf,
}

impl Env {
    fn adapters(&self) -> PathBuf {
        self.base.join("adapters")
    }

    fn host(&self) -> ExternalHost {
        ExternalHost::new(
            &self.adapters(),
            &self.base.join("data"),
            &self.base.join("settings").join("consent.json"),
        )
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

#[test]
fn install_copies_and_the_copy_runs_once_approved() {
    let env = Env { base: unique_base("copy") };
    let src = stage_source(&env.base);
    let installed =
        ExternalHost::install_from_dir(&src, &env.adapters(), false).expect("installs");
    assert_eq!(installed.provider_id, "demo");
    assert_eq!(installed.dir, env.adapters().join("demo"));
    assert!(installed.dir.join("provider.json").is_file());
    assert!(installed.dir.join("adapter").is_file());
    // Nothing was approved by installing: discovery shows it pending.
    let host = env.host();
    let found = host.discover();
    assert_eq!(found.len(), 1);
    assert!(!found[0].approved);
    // And the installed copy runs once approved.
    host.approve("demo").unwrap();
    let provider = host.activate("demo").unwrap();
    assert_eq!(play_provider::Provider::search(&*provider, "demo").unwrap().songs.len(), 2);
}

#[test]
fn install_twice_needs_overwrite_and_overwrite_replaces() {
    let env = Env { base: unique_base("twice") };
    let src = stage_source(&env.base);
    ExternalHost::install_from_dir(&src, &env.adapters(), false).unwrap();
    let again = ExternalHost::install_from_dir(&src, &env.adapters(), false).unwrap_err();
    assert!(matches!(again, ExternalError::Invalid(_)), "{again:?}");
    assert!(again.to_string().contains("sobrescribir"));
    // Overwriting replaces the folder: a new file in the source appears.
    std::fs::write(src.join("notas.txt"), b"hola").unwrap();
    ExternalHost::install_from_dir(&src, &env.adapters(), true).unwrap();
    assert!(env.adapters().join("demo").join("notas.txt").is_file());
}

#[test]
fn install_refuses_a_wrong_hash() {
    let env = Env { base: unique_base("hash") };
    let src = stage_source(&env.base);
    std::fs::write(src.join("provider.json"), manifest_json(&"0".repeat(64))).unwrap();
    let error = ExternalHost::install_from_dir(&src, &env.adapters(), false).unwrap_err();
    assert!(matches!(error, ExternalError::Invalid(_)), "{error:?}");
    assert!(!env.adapters().join("demo").exists());
}

#[test]
fn install_refuses_malicious_manifests() {
    let env = Env { base: unique_base("evil") };
    let src = stage_source(&env.base);
    // An entry escaping its folder.
    let evil = manifest_json(&"e".repeat(64)).replace("adapter", "../fuera");
    std::fs::write(src.join("provider.json"), evil).unwrap();
    assert!(ExternalHost::install_from_dir(&src, &env.adapters(), false).is_err());
    assert!(!env.adapters().join("demo").exists());
}

#[test]
#[cfg(unix)]
fn install_refuses_symlinks() {
    let env = Env { base: unique_base("link") };
    let src = stage_source(&env.base);
    std::os::unix::fs::symlink(src.join("adapter"), src.join("link")).unwrap();
    let error = ExternalHost::install_from_dir(&src, &env.adapters(), false).unwrap_err();
    assert!(matches!(error, ExternalError::Invalid(_)), "{error:?}");
    assert!(error.to_string().contains("enlace"));
    assert!(!env.adapters().join("demo").exists());
}

#[test]
fn uninstall_removes_and_revokes() {
    let env = Env { base: unique_base("uninstall") };
    let src = stage_source(&env.base);
    ExternalHost::install_from_dir(&src, &env.adapters(), false).unwrap();
    let host = env.host();
    host.approve("demo").unwrap();
    assert!(host.discover()[0].approved);
    host.uninstall("demo").unwrap();
    assert!(!env.adapters().join("demo").exists());
    assert!(host.discover().is_empty());
    // Idempotent: uninstalling again is fine.
    host.uninstall("demo").unwrap();
}

#[test]
fn uninstall_rejects_bad_ids_and_symlink_dirs() {
    let env = Env { base: unique_base("uninstall-bad") };
    let host = env.host();
    assert!(host.uninstall("Malo!").is_err());
    #[cfg(unix)]
    {
        // A symlink where the adapter folder should be is never followed.
        std::fs::create_dir_all(env.adapters()).unwrap();
        let victim = env.base.join("victima.txt");
        std::fs::write(&victim, b"no me toques").unwrap();
        std::os::unix::fs::symlink(&victim, env.adapters().join("demo")).unwrap();
        assert!(host.uninstall("demo").is_err());
        assert_eq!(std::fs::read(&victim).unwrap(), b"no me toques");
    }
}
