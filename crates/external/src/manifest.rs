//! `provider.json`: what an adapter declares before it ever runs.
//!
//! Nothing here executes anything: discovery only reads and validates the manifest. The
//! executable is hashed and checked again at activation time.

use std::path::{Component, Path, PathBuf};

/// Suffix of the manifest inside every adapter folder.
pub const MANIFEST_FILE: &str = "provider.json";

/// The capabilities the host knows, as they travel in `initialize`.
pub const KNOWN_CAPABILITIES: &[&str] =
    &["catalog", "library", "stream", "write", "lyrics", "isrcLookup", "radio", "history"];

/// A validated adapter manifest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdapterManifest {
    pub provider_id: String,
    pub name: String,
    pub version: String,
    pub api_version: String,
    /// Command of the executable, relative to the adapter folder.
    pub command: String,
    /// Extra arguments of the entry point.
    pub args: Vec<String>,
    pub capabilities: Vec<String>,
    pub permissions: ManifestPermissions,
    pub auth: ManifestAuth,
    /// Lowercase hex sha256 of the executable, as declared.
    pub sha256: String,
}

/// What the adapter may need from the user or the network.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ManifestPermissions {
    pub network_hosts: Vec<String>,
    pub allow_local_file_audio: bool,
    pub allow_browser_open: bool,
}

/// How the adapter logs in.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ManifestAuth {
    pub kind: String,
    pub login_url: Option<String>,
    pub fields: Vec<AuthField>,
}

/// One guided-login field.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthField {
    pub key: String,
    pub label: String,
    pub secret: bool,
}

impl AdapterManifest {
    /// Reads `<dir>/provider.json` and validates it strictly.
    pub fn load(dir: &Path) -> Result<Self, String> {
        let path = dir.join(MANIFEST_FILE);
        let text = std::fs::read_to_string(&path)
            .map_err(|error| format!("no se pudo leer provider.json ({error})"))?;
        Self::parse(&text)
    }

    /// Parses and validates manifest text.
    pub fn parse(text: &str) -> Result<Self, String> {
        let value: serde_json::Value =
            serde_json::from_str(text).map_err(|error| format!("provider.json no es JSON válido ({error})"))?;
        let get = |key: &str| value.get(key).ok_or_else(|| format!("falta «{key}» en provider.json"));

        let provider_id = string_field(get("providerId")?, "providerId", 2, 32)?;
        if !is_valid_adapter_id(&provider_id) {
            return Err("providerId debe ser [a-z0-9-]{2,32}".into());
        }
        let name = string_field(get("name")?, "name", 1, 100)?;
        let version = string_field(get("version")?, "version", 1, 32)?;
        let api_version = string_field(get("apiVersion")?, "apiVersion", 1, 16)?;
        if crate::limits::major_of(&api_version).is_none() {
            return Err("apiVersion debe ser «major.minor»".into());
        }

        let entry = get("entry")?;
        let command = entry
            .get("command")
            .and_then(serde_json::Value::as_str)
            .ok_or("falta «entry.command» en provider.json")?;
        check_command(command)?;
        let mut args = Vec::new();
        if let Some(list) = entry.get("args") {
            let list = list.as_array().ok_or("«entry.args» debe ser una lista")?;
            if list.len() > 32 {
                return Err("«entry.args» tiene demasiados argumentos".into());
            }
            for arg in list {
                let arg = arg.as_str().ok_or("«entry.args» solo acepta texto")?;
                if arg.len() > 512 || arg.contains('\n') || arg.contains('\0') {
                    return Err("un argumento de «entry.args» no es válido".into());
                }
                args.push(arg.to_string());
            }
        }

        let capabilities = string_list(get("capabilities")?, "capabilities", 8)?;
        for capability in &capabilities {
            if !KNOWN_CAPABILITIES.contains(&capability.as_str()) {
                return Err(format!("capability desconocida: «{capability}»"));
            }
        }

        let permissions = get("permissions").ok().map(parse_permissions).transpose()?.unwrap_or_default();
        let auth = value.get("auth").map(parse_auth).transpose()?.unwrap_or_default();

        let sha256 = get("sha256")?
            .as_str()
            .ok_or("«sha256» debe ser texto")?
            .trim()
            .to_ascii_lowercase();
        if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("«sha256» debe ser un sha256 en hexadecimal".into());
        }

        Ok(Self {
            provider_id,
            name: name.trim().to_string(),
            version: version.trim().to_string(),
            api_version: api_version.trim().to_string(),
            command: command.to_string(),
            args,
            capabilities,
            permissions,
            auth,
            sha256,
        })
    }

    /// The executable as declared, joined to its folder (still unchecked against the disk).
    pub fn entry_path(&self, dir: &Path) -> PathBuf {
        dir.join(&self.command)
    }
}

/// Whether `id` may name an adapter folder and a provider instance.
pub fn is_valid_adapter_id(id: &str) -> bool {
    let len = id.len();
    (2..=32).contains(&len) && id.bytes().all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'))
}

/// Rejects absolute paths, drive letters, `..` escapes and symlinks tricks at the text level.
/// The disk check in [`resolve_entry`] catches the rest.
fn check_command(command: &str) -> Result<(), String> {
    if command.is_empty() || command.len() > 512 {
        return Err("«entry.command» debe ser una ruta relativa corta".into());
    }
    if command.contains('\n') || command.contains('\0') {
        return Err("«entry.command» no es válido".into());
    }
    let path = Path::new(command);
    if path.is_absolute() {
        return Err("«entry.command» debe ser relativo a su carpeta".into());
    }
    if command.len() >= 2 && command.as_bytes()[1] == b':' {
        return Err("«entry.command» debe ser relativo a su carpeta".into());
    }
    for component in path.components() {
        match component {
            Component::Normal(_) => {}
            // A single `.` or `/` separator is harmless; anything else escapes or hides.
            Component::CurDir => {}
            _ => return Err("«entry.command» no puede salir de su carpeta".into()),
        }
    }
    // `..` as plain text (also with Windows separators) never passes.
    if command.split(['/', '\\']).any(|part| part == "..") {
        return Err("«entry.command» no puede salir de su carpeta".into());
    }
    Ok(())
}

/// Resolves the entry against `dir`: no escape (even through symlinks), an existing regular
/// file. Returns the canonical path.
pub fn resolve_entry(dir: &Path, command: &str) -> Result<PathBuf, String> {
    check_command(command)?;
    let base = dir.canonicalize().map_err(|error| format!("la carpeta del adaptador no se abre ({error})"))?;
    let joined = base.join(command);
    let canonical =
        joined.canonicalize().map_err(|_| "el ejecutable del adaptador no existe".to_string())?;
    if !canonical.starts_with(&base) {
        return Err("el ejecutable sale de su carpeta".into());
    }
    let kind =
        std::fs::symlink_metadata(&canonical).map_err(|_| "el ejecutable del adaptador no existe".to_string())?;
    if !kind.is_file() {
        return Err("el ejecutable del adaptador no es un archivo".into());
    }
    Ok(canonical)
}

/// sha256 of a file, lowercase hex.
pub fn sha256_of(path: &Path) -> Result<String, String> {
    use sha2::Digest;
    let bytes = std::fs::read(path).map_err(|error| format!("no se pudo leer el ejecutable ({error})"))?;
    let mut hasher = sha2::Sha256::new();
    hasher.update(&bytes);
    Ok(hex::encode(hasher.finalize()))
}

fn string_field(value: &serde_json::Value, key: &str, min: usize, max: usize) -> Result<String, String> {
    let text = value.as_str().ok_or_else(|| format!("«{key}» debe ser texto"))?;
    if text.trim().len() < min || text.len() > max {
        return Err(format!("«{key}» no tiene un largo válido"));
    }
    Ok(text.to_string())
}

fn string_list(value: &serde_json::Value, key: &str, max: usize) -> Result<Vec<String>, String> {
    let list = value.as_array().ok_or_else(|| format!("«{key}» debe ser una lista"))?;
    if list.len() > max {
        return Err(format!("«{key}» tiene demasiados elementos"));
    }
    list.iter()
        .map(|item| {
            let text = item.as_str().ok_or_else(|| format!("«{key}» solo acepta texto"))?;
            if text.is_empty() || text.len() > 64 {
                return Err(format!("un elemento de «{key}» no es válido"));
            }
            Ok(text.to_string())
        })
        .collect()
}

fn parse_permissions(value: &serde_json::Value) -> Result<ManifestPermissions, String> {
    let hosts = match value.get("networkHosts") {
        None => Vec::new(),
        Some(list) => {
            let hosts = string_list(list, "networkHosts", 32)?;
            for host in &hosts {
                check_host(host)?;
            }
            hosts
        }
    };
    let flag = |key: &str| match value.get(key) {
        None => Ok(false),
        Some(item) => item.as_bool().ok_or_else(|| format!("«{key}» debe ser verdadero o falso")),
    };
    Ok(ManifestPermissions {
        network_hosts: hosts,
        allow_local_file_audio: flag("allowLocalFileAudio")?,
        allow_browser_open: flag("allowBrowserOpen")?,
    })
}

fn check_host(host: &str) -> Result<(), String> {
    if host.is_empty() || host.len() > 253 {
        return Err(format!("host no válido: «{host}»"));
    }
    if host.contains(['/', ':', '?', '#', '@', ' ', '\n']) || host.contains("..") {
        return Err(format!("host no válido: «{host}»"));
    }
    if !host.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_')) {
        return Err(format!("host no válido: «{host}»"));
    }
    Ok(())
}

fn parse_auth(value: &serde_json::Value) -> Result<ManifestAuth, String> {
    let kind = value
        .get("kind")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("none")
        .trim()
        .to_string();
    if !["none", "oauth", "fields"].contains(&kind.as_str()) {
        return Err("«auth.kind» debe ser none, oauth o fields".into());
    }
    let login_url = match value.get("loginUrl") {
        None => None,
        Some(item) => {
            let url = item.as_str().ok_or("«auth.loginUrl» debe ser texto")?;
            if url.len() > crate::limits::MAX_URL_BYTES {
                return Err("«auth.loginUrl» es demasiado larga".into());
            }
            let lower = url.to_ascii_lowercase();
            if !lower.starts_with("https://") && !lower.starts_with("http://localhost") {
                return Err("«auth.loginUrl» debe ser https".into());
            }
            Some(url.to_string())
        }
    };
    let mut fields = Vec::new();
    if let Some(list) = value.get("fields") {
        let list = list.as_array().ok_or("«auth.fields» debe ser una lista")?;
        if list.len() > 8 {
            return Err("«auth.fields» tiene demasiados campos".into());
        }
        for item in list {
            let key = item.get("key").and_then(serde_json::Value::as_str).ok_or("un campo necesita «key»")?;
            let label =
                item.get("label").and_then(serde_json::Value::as_str).ok_or("un campo necesita «label»")?;
            if key.trim().is_empty() || key.len() > 64 || label.trim().is_empty() || label.len() > 100 {
                return Err("un campo de «auth.fields» no es válido".into());
            }
            fields.push(AuthField {
                key: key.to_string(),
                label: label.to_string(),
                secret: item.get("secret").and_then(serde_json::Value::as_bool).unwrap_or(false),
            });
        }
    }
    Ok(ManifestAuth { kind, login_url, fields })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(command: &str) -> String {
        format!(
            r#"{{
            "providerId": "demo-adaptador",
            "name": "Demo",
            "version": "0.1.0",
            "apiVersion": "1.0",
            "entry": {{"command": "{command}", "args": []}},
            "capabilities": ["catalog", "stream"],
            "permissions": {{"networkHosts": ["audio.example.org"], "allowLocalFileAudio": false, "allowBrowserOpen": true}},
            "auth": {{"kind": "none"}},
            "sha256": "{}"
        }}"#,
            "e".repeat(64)
        )
    }

    #[test]
    fn ids_are_restricted() {
        assert!(is_valid_adapter_id("ab"));
        assert!(is_valid_adapter_id("mi-servidor-2"));
        assert!(!is_valid_adapter_id("a"));
        assert!(!is_valid_adapter_id("Mayúsculas"));
        assert!(!is_valid_adapter_id("con espacios"));
        assert!(!is_valid_adapter_id("con:dos puntos"));
        assert!(!is_valid_adapter_id(&"x".repeat(33)));
    }

    #[test]
    fn bad_commands_are_refused_as_text() {
        for command in ["", "/bin/sh", "C:\\x.exe", "../fuera", "a/../../b", "a\\..\\b"] {
            assert!(check_command(command).is_err(), "{command}");
        }
        assert!(check_command("bin/adapter").is_ok());
        assert!(check_command("./adapter").is_ok());
    }

    #[test]
    fn unknown_capabilities_and_hosts_are_refused() {
        let bad_cap = manifest("bin/a").replace("\"stream\"", "\"volar\"");
        assert!(AdapterManifest::parse(&bad_cap).is_err());
        let bad_host = manifest("bin/a").replace("audio.example.org", "https://evil/x");
        assert!(AdapterManifest::parse(&bad_host).is_err());
        let bad_id = manifest("bin/a").replace("demo-adaptador", "Demo!");
        assert!(AdapterManifest::parse(&bad_id).is_err());
    }

    #[test]
    fn entry_cannot_escape_through_symlinks() {
        let dir = std::env::temp_dir().join(format!("play-external-manifest-{}", std::process::id()));
        let inner = dir.join("inner");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&inner).unwrap();
        let outside = dir.join("outside.sh");
        std::fs::write(&outside, b"#!/bin/sh\necho hi\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let link = inner.join("link.sh");
            let _ = std::fs::remove_file(&link);
            symlink(&outside, &link).unwrap();
            assert!(resolve_entry(&inner, "link.sh").is_err());
            let real = inner.join("real.sh");
            std::fs::write(&real, b"#!/bin/sh\necho hi\n").unwrap();
            assert!(resolve_entry(&inner, "real.sh").is_ok());
            assert!(resolve_entry(&inner, "missing").is_err());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
