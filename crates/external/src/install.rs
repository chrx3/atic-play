//! Installing adapters from a folder: copy, never execute, never approve.
//!
//! `install_from_dir` validates the manifest strictly (the same rules as discovery),
//! checks that the declared `sha256` matches the real executable, refuses symlinks and
//! escaping paths, and copies the folder to `<adapters_dir>/<providerId>/` atomically
//! (staging dir plus rename). It never runs anything and never approves anything: the
//! explicit consent stays a separate step. `ExternalHost::uninstall` removes the folder
//! and revokes its consent.
//!
//! There is deliberately no `.zip` install: `zip` is not in the dependency lock and
//! no new third-party dependency is allowed for this crate.

use std::path::{Path, PathBuf};

use crate::error::ExternalError;
use crate::manifest::{AdapterManifest, is_valid_adapter_id, resolve_entry, sha256_of};

/// An adapter copied into the adapters folder, still unapproved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstalledAdapter {
    pub provider_id: String,
    /// The new home of the adapter (`<adapters_dir>/<providerId>/`).
    pub dir: PathBuf,
}

/// Copies `src` (a folder holding `provider.json`) into
/// `<adapters_dir>/<providerId>/`. Fails when the destination exists unless
/// `overwrite` is set. Never executes anything.
pub fn install_from_dir(
    src: &Path,
    adapters_dir: &Path,
    overwrite: bool,
) -> Result<InstalledAdapter, ExternalError> {
    if !src.is_dir() {
        return Err(ExternalError::Invalid("la carpeta del adaptador no existe".into()));
    }
    let manifest = AdapterManifest::load(src).map_err(ExternalError::Invalid)?;
    if !is_valid_adapter_id(&manifest.provider_id) {
        return Err(ExternalError::Invalid("el providerId no es válido".into()));
    }
    // Resolves the entry inside `src`: refuses escapes (even through symlinks) and
    // demands an existing regular file. The hash must match the real bytes.
    let executable = resolve_entry(src, &manifest.command).map_err(ExternalError::Invalid)?;
    let current = sha256_of(&executable).map_err(ExternalError::Invalid)?;
    if !current.eq_ignore_ascii_case(&manifest.sha256) {
        return Err(ExternalError::Invalid("el hash declarado no coincide con el ejecutable".into()));
    }
    // Refuses any symlink in the tree: a link could point anywhere once installed.
    check_tree_for_links(src, src)?;
    // A sanity cap so a broken folder cannot fill the disk.
    check_tree_size(src, src)?;

    let dest = adapters_dir.join(&manifest.provider_id);
    if dest.exists() && !overwrite {
        return Err(ExternalError::Invalid(
            "ese adaptador ya está instalado (usa «sobrescribir» para reemplazarlo)".into(),
        ));
    }

    // Stages into a sibling temp dir, then renames: readers never see half a copy.
    let staging = staged_dir(adapters_dir, &manifest.provider_id);
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging).map_err(|error| {
        ExternalError::Invalid(format!("no se pudo preparar la instalación ({error})"))
    })?;
    let copied = copy_tree(src, &staging);
    if copied.is_err() {
        let _ = std::fs::remove_dir_all(&staging);
    }
    copied?;
    chmod_entry(&staging.join(&manifest.command));
    if overwrite && dest.exists() {
        std::fs::remove_dir_all(&dest).map_err(|error| {
            let _ = std::fs::remove_dir_all(&staging);
            ExternalError::Invalid(format!("no se pudo reemplazar el adaptador ({error})"))
        })?;
    }
    if let Err(error) = std::fs::rename(&staging, &dest) {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(ExternalError::Invalid(format!("no se pudo instalar el adaptador ({error})")));
    }
    Ok(InstalledAdapter { provider_id: manifest.provider_id, dir: dest })
}

/// A unique sibling of the final folder, so the rename stays on one filesystem.
fn staged_dir(adapters_dir: &Path, provider_id: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    adapters_dir.join(format!(".{provider_id}.tmp-{}-{nanos}", std::process::id()))
}

/// Refuses symlinks anywhere under `dir` (relative display from `root`).
fn check_tree_for_links(root: &Path, dir: &Path) -> Result<(), ExternalError> {
    let entries = std::fs::read_dir(dir)
        .map_err(|error| ExternalError::Invalid(format!("no se pudo leer la carpeta ({error})")))?;
    for entry in entries {
        let entry = entry.map_err(|error| {
            ExternalError::Invalid(format!("no se pudo leer la carpeta ({error})"))
        })?;
        let kind = entry.file_type().map_err(|error| {
            ExternalError::Invalid(format!("no se pudo leer la carpeta ({error})"))
        })?;
        if kind.is_symlink() {
            let relative = entry.path().strip_prefix(root).unwrap_or(&entry.path()).to_path_buf();
            return Err(ExternalError::Invalid(format!(
                "la carpeta trae un enlace simbólico ({}); quítalo antes de instalar",
                relative.to_string_lossy()
            )));
        }
        if kind.is_dir() {
            check_tree_for_links(root, &entry.path())?;
        }
    }
    Ok(())
}

/// Refuses trees over 256 MiB in regular files.
fn check_tree_size(root: &Path, dir: &Path) -> Result<(), ExternalError> {
    const MAX_TREE_BYTES: u64 = 256 * 1024 * 1024;
    let mut total = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(next) = stack.pop() {
        let entries = std::fs::read_dir(&next)
            .map_err(|error| ExternalError::Invalid(format!("no se pudo leer la carpeta ({error})")))?;
        for entry in entries {
            let entry = entry.map_err(|error| {
                ExternalError::Invalid(format!("no se pudo leer la carpeta ({error})"))
            })?;
            let kind = entry.file_type().map_err(|error| {
                ExternalError::Invalid(format!("no se pudo leer la carpeta ({error})"))
            })?;
            if kind.is_symlink() {
                continue;
            }
            if kind.is_dir() {
                stack.push(entry.path());
            } else if kind.is_file() {
                total += entry.metadata().map(|info| info.len()).unwrap_or(0);
                if total > MAX_TREE_BYTES {
                    let _ = root;
                    return Err(ExternalError::Invalid(
                        "la carpeta supera los 256 MiB; revisa qué trae antes de instalar".into(),
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Copies regular files and dirs from `src` to `dest` (no symlinks: checked before).
fn copy_tree(src: &Path, dest: &Path) -> Result<(), ExternalError> {
    let failed = |error: std::io::Error| ExternalError::Invalid(format!("no se pudo copiar ({error})"));
    let entries = std::fs::read_dir(src).map_err(failed)?;
    for entry in entries {
        let entry = entry.map_err(failed)?;
        let from = entry.path();
        let to = dest.join(entry.file_name());
        let kind = std::fs::symlink_metadata(&from).map_err(failed)?.file_type();
        if kind.is_symlink() {
            return Err(ExternalError::Invalid("la carpeta trae un enlace simbólico".into()));
        }
        if kind.is_dir() {
            std::fs::create_dir_all(&to).map_err(failed)?;
            copy_tree(&from, &to)?;
        } else if kind.is_file() {
            std::fs::copy(&from, &to).map_err(failed)?;
        }
    }
    Ok(())
}

/// Makes the installed entry executable on unix (authors often zip without the bit).
fn chmod_entry(entry: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(info) = std::fs::metadata(entry) {
            let mut permissions = info.permissions();
            permissions.set_mode(permissions.mode() | 0o111);
            let _ = std::fs::set_permissions(entry, permissions);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = entry;
    }
}
