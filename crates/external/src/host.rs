//! The host: discovers manifests (never executing anything), guards activation behind
//! the user's explicit consent, and owns the running providers.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::consent::{ConsentRequest, ConsentStore, consent_request_of};
use crate::error::ExternalError;
use crate::install::InstalledAdapter;
use crate::manifest::{AdapterManifest, is_valid_adapter_id, resolve_entry, sha256_of};
use crate::provider_impl::ExternalProvider;
use crate::sandbox::SandboxMode;
use crate::supervisor::SupervisedAdapter;

/// One adapter found on disk, never executed by discovery itself.
#[derive(Clone, Debug)]
pub struct DiscoveredAdapter {
    pub manifest: AdapterManifest,
    pub dir: PathBuf,
    /// The sha256 of the executable right now (`None` when it cannot be read).
    pub current_hash: Option<String>,
    /// Whether the stored consent covers this exact manifest and hash.
    pub approved: bool,
    /// Whether the stored approval lapses because the executable changed.
    pub hash_changed: bool,
    /// Why the adapter cannot run (`None` when it is runnable once approved).
    pub problem: Option<String>,
}

/// Owns the adapters folder, the consent store and the active providers.
pub struct ExternalHost {
    adapters_dir: PathBuf,
    data_root: PathBuf,
    consent: ConsentStore,
    sandbox: Mutex<SandboxMode>,
    active: Mutex<HashMap<String, Arc<ExternalProvider>>>,
}

impl ExternalHost {
    /// `adapters_dir` holds one folder per adapter (`<id>/provider.json`); `data_root` holds
    /// each adapter's private `ATIC_DATA_DIR`; `consent_file` is the JSON store in the
    /// settings folder.
    pub fn new(adapters_dir: &Path, data_root: &Path, consent_file: &Path) -> Self {
        Self {
            adapters_dir: adapters_dir.to_path_buf(),
            data_root: data_root.to_path_buf(),
            consent: ConsentStore::new(consent_file),
            sandbox: Mutex::new(SandboxMode::Auto),
            active: Mutex::new(HashMap::new()),
        }
    }

    /// Which sandbox mode new activations use (macOS only; a no-op elsewhere).
    pub fn sandbox_mode(&self) -> SandboxMode {
        *self.sandbox.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Changes the sandbox mode for new activations. The user owns this choice: `Off`
    /// runs the third-party program without the Seatbelt sandbox.
    pub fn set_sandbox_mode(&self, mode: SandboxMode) {
        *self.sandbox.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = mode;
    }

    pub fn adapters_dir(&self) -> &Path {
        &self.adapters_dir
    }

    pub fn consent_store(&self) -> &ConsentStore {
        &self.consent
    }

    /// Lists every manifest on disk without executing anything.
    pub fn discover(&self) -> Vec<DiscoveredAdapter> {
        let mut out = Vec::new();
        let Ok(entries) = std::fs::read_dir(&self.adapters_dir) else {
            return out;
        };
        let mut folders: Vec<PathBuf> = entries.filter_map(|entry| entry.ok().map(|entry| entry.path())).collect();
        folders.sort();
        for dir in folders {
            if !dir.is_dir() {
                continue;
            }
            let folder_name = dir.file_name().and_then(|name| name.to_str()).unwrap_or_default().to_string();
            match AdapterManifest::load(&dir) {
                Err(detail) => {
                    // A broken manifest is still reported so the UI can explain it.
                    out.push(DiscoveredAdapter {
                        manifest: placeholder(&folder_name),
                        dir: dir.clone(),
                        current_hash: None,
                        approved: false,
                        hash_changed: false,
                        problem: Some(detail),
                    });
                }
                Ok(manifest) => {
                    let mut problem = None;
                    if manifest.provider_id != folder_name {
                        problem = Some("el providerId no coincide con su carpeta".to_string());
                    } else if !is_valid_adapter_id(&folder_name) {
                        problem = Some("el nombre de la carpeta no es válido".to_string());
                    }
                    let current_hash = resolve_entry(&dir, &manifest.command)
                        .ok()
                        .and_then(|path| sha256_of(&path).ok());
                    if current_hash.is_none() && problem.is_none() {
                        problem = Some("el ejecutable del adaptador no existe".to_string());
                    }
                    let approved = current_hash
                        .as_deref()
                        .is_some_and(|hash| self.consent.is_approved(&manifest, hash));
                    let hash_changed = current_hash
                        .as_deref()
                        .is_some_and(|hash| self.consent.hash_changed(&manifest, hash));
                    out.push(DiscoveredAdapter { manifest, dir: dir.clone(), current_hash, approved, hash_changed, problem });
                }
            }
        }
        out
    }

    /// What the UI must show before the user approves `id`.
    pub fn consent_request(&self, id: &str) -> Result<ConsentRequest, ExternalError> {
        let (manifest, dir, hash) = self.manifest_and_hash(id)?;
        Ok(consent_request_of(&manifest, &dir, &hash))
    }

    /// Remembers the user's explicit approval of `id` (the executable hash of right now).
    pub fn approve(&self, id: &str) -> Result<ConsentRequest, ExternalError> {
        let (manifest, dir, hash) = self.manifest_and_hash(id)?;
        self.consent.approve(&manifest, &hash).map_err(ExternalError::Invalid)?;
        Ok(consent_request_of(&manifest, &dir, &hash))
    }

    /// Starts `id` (spawning its process with a handshake) once approved. Returns the
    /// provider to register in the `Hub`.
    pub fn activate(&self, id: &str) -> Result<Arc<ExternalProvider>, ExternalError> {
        {
            let active = self.active.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(provider) = active.get(id) {
                return Ok(Arc::clone(provider));
            }
        }
        let (manifest, dir, hash) = self.manifest_and_hash(id)?;
        if self.consent.hash_changed(&manifest, &hash) {
            // The executable changed since the approval: forget the stale approval.
            let _ = self.consent.revoke(id);
            return Err(ExternalError::HashChanged);
        }
        if !self.consent.is_approved(&manifest, &hash) {
            return Err(ExternalError::ConsentRequired);
        }
        let data_dir = self.data_root.join(id);
        let supervised = SupervisedAdapter::new(manifest.clone(), &dir, &data_dir);
        supervised.set_sandbox_mode(self.sandbox_mode());
        // The first handshake happens now so activation fails loudly when the adapter is broken.
        let provider = ExternalProvider::start(manifest, &dir, supervised)?;
        {
            let mut active = self.active.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            // Another thread may have won the race.
            if let Some(provider) = active.get(id) {
                return Ok(Arc::clone(provider));
            }
            active.insert(id.to_string(), Arc::clone(&provider));
        }
        Ok(provider)
    }

    /// Stops `id` and forgets its process (the consent stays).
    pub fn deactivate(&self, id: &str) {
        let provider = self.active.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).remove(id);
        if let Some(provider) = provider {
            provider.shutdown();
        }
    }

    /// Whether `id` is currently active.
    pub fn is_active(&self, id: &str) -> bool {
        self.active.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).contains_key(id)
    }

    /// The active provider for `id`, if any.
    pub fn active_provider(&self, id: &str) -> Option<Arc<ExternalProvider>> {
        self.active.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).get(id).cloned()
    }

    /// Copies an adapter folder into this host's adapters dir. Validates strictly,
    /// checks the hash and refuses symlinks; never executes or approves anything.
    pub fn install(&self, src: &Path, overwrite: bool) -> Result<InstalledAdapter, ExternalError> {
        crate::install::install_from_dir(src, &self.adapters_dir, overwrite)
    }

    /// Copies an adapter folder into `adapters_dir`. Same as
    /// [`ExternalHost::install`], without needing a host.
    pub fn install_from_dir(
        src: &Path,
        adapters_dir: &Path,
        overwrite: bool,
    ) -> Result<InstalledAdapter, ExternalError> {
        crate::install::install_from_dir(src, adapters_dir, overwrite)
    }

    /// Removes an installed adapter and revokes its consent. Stops it first when it
    /// runs. Never touches anything outside `<adapters_dir>/<id>/`.
    pub fn uninstall(&self, provider_id: &str) -> Result<(), ExternalError> {
        if !is_valid_adapter_id(provider_id) {
            return Err(ExternalError::Invalid("el identificador del adaptador no es válido".into()));
        }
        self.deactivate(provider_id);
        let dir = self.adapters_dir.join(provider_id);
        // `join` with a validated id cannot escape: still, refuses symlinks at the top.
        if std::fs::symlink_metadata(&dir).is_ok_and(|kind| kind.file_type().is_symlink()) {
            return Err(ExternalError::Invalid("la carpeta instalada no es válida".into()));
        }
        if dir.exists() {
            std::fs::remove_dir_all(&dir).map_err(|error| {
                ExternalError::Invalid(format!("no se pudo desinstalar el adaptador ({error})"))
            })?;
        }
        // Forgetting the approval is best-effort: uninstalling already removed the code.
        let _ = self.consent.revoke(provider_id);
        Ok(())
    }

    fn manifest_and_hash(&self, id: &str) -> Result<(AdapterManifest, PathBuf, String), ExternalError> {
        if !is_valid_adapter_id(id) {
            return Err(ExternalError::Invalid("el identificador del adaptador no es válido".into()));
        }
        let dir = self.adapters_dir.join(id);
        let manifest = AdapterManifest::load(&dir).map_err(ExternalError::Invalid)?;
        if manifest.provider_id != id {
            return Err(ExternalError::Invalid("el providerId no coincide con su carpeta".into()));
        }
        let executable = resolve_entry(&dir, &manifest.command).map_err(ExternalError::Invalid)?;
        let hash = sha256_of(&executable).map_err(ExternalError::Invalid)?;
        Ok((manifest, dir, hash))
    }
}

/// A placeholder so broken manifests still show up in discovery.
fn placeholder(folder: &str) -> AdapterManifest {
    AdapterManifest {
        provider_id: if is_valid_adapter_id(folder) { folder.to_string() } else { "invalido".to_string() },
        name: folder.to_string(),
        version: String::new(),
        api_version: String::new(),
        command: String::new(),
        args: Vec::new(),
        capabilities: Vec::new(),
        permissions: Default::default(),
        auth: Default::default(),
        sha256: String::new(),
    }
}
