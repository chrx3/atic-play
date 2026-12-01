//! The user approval of third-party adapters.
//!
//! One JSON file in the settings folder (given by the caller) remembers, per adapter id, the
//! approved sha256 of the executable, the approved permissions and the date. Writes are atomic
//! (temporary file plus rename). If the executable hash changes, the approval lapses.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::manifest::AdapterManifest;

/// What the UI shows before the user approves a third-party adapter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConsentRequest {
    pub provider_id: String,
    pub name: String,
    pub version: String,
    pub directory: PathBuf,
    /// Lowercase hex sha256 of the executable right now.
    pub executable_hash: String,
    pub capabilities: Vec<String>,
    pub network_hosts: Vec<String>,
    pub allow_local_file_audio: bool,
    pub allow_browser_open: bool,
}

impl ConsentRequest {
    /// The warning the UI must show next to the details.
    pub fn warning_es(&self) -> &'static str {
        "Este adaptador es código de un tercero: se ejecuta como un programa aparte en tu equipo \
        y puede usar la red según sus permisos. En macOS corre con el sandbox del sistema cuando \
        está activo; fuera de eso, o con el sandbox desactivado, no hay quién lo contenga. \
        Revisa su origen antes de aprobarlo."
    }
}

impl std::fmt::Display for ConsentRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "«{}» ({})", self.name, self.provider_id)
    }
}

/// One remembered approval.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct Approval {
    sha256: String,
    network_hosts: Vec<String>,
    allow_local_file_audio: bool,
    allow_browser_open: bool,
    approved_at: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct StoreFile {
    #[serde(default)]
    adapters: BTreeMap<String, Approval>,
}

/// The JSON consent store. Cheap to clone: it only keeps the file path.
#[derive(Clone, Debug)]
pub struct ConsentStore {
    path: PathBuf,
}

impl ConsentStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn read(&self) -> StoreFile {
        let Ok(text) = std::fs::read_to_string(&self.path) else {
            return StoreFile::default();
        };
        serde_json::from_str(&text).unwrap_or_default()
    }

    fn write(&self, file: &StoreFile) -> Result<(), String> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| format!("no se pudo guardar la aprobación ({error})"))?;
        }
        let text =
            serde_json::to_string_pretty(file).map_err(|error| format!("no se pudo guardar la aprobación ({error})"))?;
        let tmp = self.path.with_extension("tmp");
        std::fs::write(&tmp, text).map_err(|error| format!("no se pudo guardar la aprobación ({error})"))?;
        std::fs::rename(&tmp, &self.path).map_err(|error| format!("no se pudo guardar la aprobación ({error})"))?;
        Ok(())
    }

    /// Whether the manifest may run with the executable hash of right now.
    pub fn is_approved(&self, manifest: &AdapterManifest, current_hash: &str) -> bool {
        let file = self.read();
        file.adapters.get(&manifest.provider_id).is_some_and(|approval| {
            approval.sha256.eq_ignore_ascii_case(current_hash)
                && approval.sha256.eq_ignore_ascii_case(&manifest.sha256)
                && approval.network_hosts == manifest.permissions.network_hosts
                && approval.allow_local_file_audio == manifest.permissions.allow_local_file_audio
                && approval.allow_browser_open == manifest.permissions.allow_browser_open
        })
    }

    /// Whether the stored approval lapses because the executable changed.
    pub fn hash_changed(&self, manifest: &AdapterManifest, current_hash: &str) -> bool {
        let file = self.read();
        match file.adapters.get(&manifest.provider_id) {
            None => false,
            Some(approval) => {
                !approval.sha256.eq_ignore_ascii_case(current_hash)
                    || !current_hash.eq_ignore_ascii_case(&manifest.sha256)
            }
        }
    }

    /// Remembers the approval of this exact manifest and hash.
    pub fn approve(&self, manifest: &AdapterManifest, current_hash: &str) -> Result<(), String> {
        if !current_hash.eq_ignore_ascii_case(&manifest.sha256) {
            return Err("el hash declarado no coincide con el ejecutable".into());
        }
        let mut file = self.read();
        file.adapters.insert(
            manifest.provider_id.clone(),
            Approval {
                sha256: current_hash.to_ascii_lowercase(),
                network_hosts: manifest.permissions.network_hosts.clone(),
                allow_local_file_audio: manifest.permissions.allow_local_file_audio,
                allow_browser_open: manifest.permissions.allow_browser_open,
                approved_at: now_iso(),
            },
        );
        self.write(&file)
    }

    /// Forgets one adapter (deactivation also calls it when asked).
    pub fn revoke(&self, provider_id: &str) -> Result<(), String> {
        let mut file = self.read();
        file.adapters.remove(provider_id);
        self.write(&file)
    }
}

/// Builds the consent request of a discovered adapter.
pub fn now_iso() -> String {
    // Seconds since the epoch: enough for an audit trail, no clock crate needed.
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    format!("{secs}")
}

pub fn consent_request_of(
    manifest: &AdapterManifest,
    dir: &Path,
    current_hash: &str,
) -> ConsentRequest {
    ConsentRequest {
        provider_id: manifest.provider_id.clone(),
        name: manifest.name.clone(),
        version: manifest.version.clone(),
        directory: dir.to_path_buf(),
        executable_hash: current_hash.to_ascii_lowercase(),
        capabilities: manifest.capabilities.clone(),
        network_hosts: manifest.permissions.network_hosts.clone(),
        allow_local_file_audio: manifest.permissions.allow_local_file_audio,
        allow_browser_open: manifest.permissions.allow_browser_open,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest() -> AdapterManifest {
        AdapterManifest {
            provider_id: "demo".into(),
            name: "Demo".into(),
            version: "0.1.0".into(),
            api_version: "1.0".into(),
            command: "adapter".into(),
            args: Vec::new(),
            capabilities: vec!["catalog".into()],
            permissions: crate::manifest::ManifestPermissions {
                network_hosts: vec!["audio.example.org".into()],
                allow_local_file_audio: false,
                allow_browser_open: true,
            },
            auth: Default::default(),
            sha256: "a".repeat(64),
        }
    }

    fn store() -> (ConsentStore, PathBuf) {
        let path = std::env::temp_dir().join(format!(
            "play-external-consent-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_nanos())
        ));
        (ConsentStore::new(path.clone()), path)
    }

    #[test]
    fn approval_round_trips_and_lapses_on_hash_change() {
        let (store, path) = store();
        let manifest = manifest();
        assert!(!store.is_approved(&manifest, &"a".repeat(64)));
        store.approve(&manifest, &"a".repeat(64)).unwrap();
        assert!(store.is_approved(&manifest, &"a".repeat(64)));
        assert!(!store.is_approved(&manifest, &"b".repeat(64)));
        assert!(store.hash_changed(&manifest, &"b".repeat(64)));
        store.revoke("demo").unwrap();
        assert!(!store.is_approved(&manifest, &"a".repeat(64)));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn the_warning_names_third_party_code() {
        let request = consent_request_of(&manifest(), Path::new("/tmp/x"), &"a".repeat(64));
        assert!(request.warning_es().contains("tercero"));
    }
}
