//! Optional macOS Seatbelt sandbox for third-party adapters.
//!
//! The sandbox only exists on macOS: everywhere else this module is a no-op and the
//! adapter runs with the same clean environment as before. On macOS the host wraps the
//! adapter with `/usr/bin/sandbox-exec -p <profile> -- <entry> <args>` when the mode is
//! [`SandboxMode::Auto`] and `sandbox-exec` is present.
//!
//! The profile is generated from the manifest permissions:
//!
//! - reading: the adapter folder, its data dir, its private temp dir and the system
//!   locations a program needs to start (`/usr`, `/bin`, `/System`, `/Library`…).
//! - writing: ONLY its `ATIC_DATA_DIR` and its own private temp dir.
//! - network: denied when `networkHosts` is empty; when the manifest declares hosts the
//!   profile allows outbound traffic. Seatbelt cannot filter by hostname, so this is
//!   documented honestly: a declared host list means "any outbound traffic is allowed".
//! - no access to the keychain, to other apps' data or to the user's `~/Library`.
//!
//! What the sandbox does NOT do (read this before approving anything):
//!
//! - it cannot restrict traffic to the declared hosts only;
//! - it does not limit CPU or memory;
//! - it does not hide the files the adapter is allowed to read (system files, its own
//!   folder); a malicious adapter can still exfiltrate what it can read when the network
//!   is allowed.
//!
//! On Windows and Linux there is no OS sandbox yet: the permissions are shown in the
//! consent dialog and pinned there, but not enforced. The defense stays the same as
//! before: only approve adapters whose origin you trust.

use std::path::{Path, PathBuf};

/// How the host launches an adapter on macOS. Everywhere else both modes behave the
/// same (no sandbox available).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SandboxMode {
    /// Use the Seatbelt sandbox on macOS when `sandbox-exec` exists and the profile
    /// builds cleanly; otherwise run like before. This is the default.
    #[default]
    Auto,
    /// Never use the sandbox, even on macOS. The user takes responsibility.
    Off,
}

/// Which interpreter toolchain the adapter may re-exec into (mirrored via
/// `DEVELOPER_DIR`), if any. Prefers the Command Line Tools (already covered by the
/// static `/Library` rules); falls back to the user's Xcode selection, which the
/// profile then allows explicitly. Kept narrow on purpose.
#[cfg(target_os = "macos")]
pub fn toolchain_dir() -> Option<PathBuf> {
    let clt = PathBuf::from("/Library/Developer/CommandLineTools");
    if clt.join("usr/bin/python3").is_file() {
        return Some(clt);
    }
    let target = std::fs::read_link("/var/select/developer_dir").ok()?;
    let text = target.to_string_lossy().into_owned();
    if text.starts_with("/Applications/") || text.starts_with("/Library/Developer/") {
        Some(target)
    } else {
        None
    }
}

/// What the profile must allow for `toolchain`: the toolchain itself, widened to the
/// enclosing `.app` bundle when it lives inside one (the shim also reads the bundle
/// `Info.plist` next to `Contents/Developer`).
#[cfg(target_os = "macos")]
pub fn toolchain_profile_dir(toolchain: &Path) -> PathBuf {
    for ancestor in toolchain.ancestors() {
        if ancestor.extension().is_some_and(|extension| extension == "app") {
            return ancestor.to_path_buf();
        }
    }
    toolchain.to_path_buf()
}

pub fn sandbox_available() -> bool {
    #[cfg(target_os = "macos")]
    {
        Path::new("/usr/bin/sandbox-exec").is_file()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// Builds the Seatbelt profile for an adapter. Pure function so it can be unit tested
/// (path quoting with spaces and quotes included).
///
/// `network_hosts` is informational for Seatbelt: empty means "no network", anything
/// else means "network traffic in general" (Seatbelt cannot filter by hostname).
/// `toolchain` is the user's selected developer-tools dir (see `process.rs`): the
/// Apple shims (`/usr/bin/python3`, `git`, …) re-exec into it, so it stays readable
/// and runnable while `file-write*` stays confined to the data and temp dirs.
/// Interpreters under `/Library` are covered the same way by the static rules.
pub fn sandbox_profile(
    adapter_dir: &Path,
    data_dir: &Path,
    tmp_dir: &Path,
    network_hosts: &[String],
    toolchain: Option<&Path>,
) -> String {
    let adapter = quoted(&adapter_dir.to_string_lossy());
    let data = quoted(&data_dir.to_string_lossy());
    let tmp = quoted(&tmp_dir.to_string_lossy());
    let mut profile = String::from("(version 1)\n(deny default)\n");
    profile.push_str("; Reading: the adapter itself, its own data, and the system it needs to start.\n");
    profile.push_str("(allow file-read*\n");
    for dir in ["/usr", "/bin", "/sbin", "/System", "/Library", "/private/var/db/dyld", "/private/etc"] {
        profile.push_str(&format!("  (subpath {})\n", quoted(dir)));
    }
    for dir in [&adapter, &data, &tmp] {
        profile.push_str(&format!("  (subpath {dir})\n"));
    }
    if let Some(tools) = toolchain {
        // The user's own toolchain: the Apple shims re-exec here (see `process.rs`).
        profile.push_str(&format!("  (subpath {})\n", quoted(&tools.to_string_lossy())));
    }
    for device in ["/dev/null", "/dev/random", "/dev/urandom"] {
        profile.push_str(&format!("  (literal {})\n", quoted(device)));
    }
    // The Xcode tools shim (`/usr/bin/python3`, `git`, …) locates its toolchain
    // through `/var/select`, which the sandbox hides and no profile rule can allow:
    // `process.rs` mirrors the user's own selection via `DEVELOPER_DIR` instead.
    // The runtime stats the root directory at startup (`file-read-data /`).
    profile.push_str(&format!("  (literal {})\n", quoted("/")));
    profile.push_str(")\n");
    profile.push_str("; Writing: ONLY the adapter data dir and its own temp dir.\n");
    profile.push_str("(allow file-write*\n");
    profile.push_str(&format!("  (subpath {data})\n"));
    profile.push_str(&format!("  (subpath {tmp})\n"));
    profile.push_str(&format!("  (literal {})\n", quoted("/dev/null")));
    profile.push_str(")\n");
    profile.push_str("; Running itself and the system helpers it needs.\n");
    profile.push_str("(allow process-exec\n");
    profile.push_str(&format!("  (subpath {adapter})\n"));
    // The system interpreter shims (notably `/usr/bin/python3`, which re-execs into
    // `/Library/Developer/...`) must stay runnable: adapter scripts in Python or
    // Node depend on them, and they cannot plant anything new because `file-write*`
    // stays confined to the data and temp dirs.
    for dir in ["/usr", "/bin", "/sbin", "/System", "/Library"] {
        profile.push_str(&format!("  (subpath {})\n", quoted(dir)));
    }
    if let Some(tools) = toolchain {
        // Xcode lives outside the static dirs: only the user's own selection.
        profile.push_str(&format!("  (subpath {})\n", quoted(&tools.to_string_lossy())));
    }
    profile.push_str(")\n");
    profile.push_str("(allow process-fork)\n");
    profile.push_str("(allow sysctl-read)\n");
    profile.push_str("(allow mach-lookup)\n");
    profile.push_str("(allow ipc-posix-shm)\n");
    if network_hosts.is_empty() {
        profile.push_str("; The manifest declares no hosts: no network at all.\n");
        profile.push_str("(deny network*)\n");
    } else {
        profile.push_str("; Seatbelt cannot filter by hostname, so any declared host list\n");
        profile.push_str("; means network traffic in general. The list stays informational.\n");
        for host in network_hosts {
            profile.push_str(&format!(";   host: {host}\n"));
        }
        profile.push_str("(allow network*)\n");
    }
    profile
}

/// The private temp dir of an adapter: a sibling of its data dir, never shared.
pub fn private_tmp_for(data_dir: &Path) -> PathBuf {
    let name = data_dir.file_name().and_then(|name| name.to_str()).unwrap_or("adapter");
    data_dir.with_file_name(format!("{name}.tmp"))
}

/// Wraps `executable + args` with `sandbox-exec` (macOS only). `None` when the sandbox
/// is off or unavailable: the caller then runs the executable directly.
#[cfg(target_os = "macos")]
pub fn sandbox_wrap(
    mode: SandboxMode,
    executable: &Path,
    args: &[String],
    profile: &str,
) -> Option<(PathBuf, Vec<String>)> {
    if mode == SandboxMode::Off || !sandbox_available() {
        return None;
    }
    let mut argv = vec!["-p".to_string(), profile.to_string(), "--".to_string(), executable.to_string_lossy().into_owned()];
    argv.extend(args.iter().cloned());
    Some((PathBuf::from("/usr/bin/sandbox-exec"), argv))
}

/// Quote a path for the Seatbelt language: double quotes with `\` and `"` escaped.
fn quoted(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_with_spaces_and_quotes_are_escaped() {
        let profile = sandbox_profile(
            Path::new("/tmp/mi adaptador"),
            Path::new("/tmp/datos \"raros\""),
            Path::new("/tmp/base\\tmp"),
            &[],
            None,
        );
        assert!(profile.contains(r#""/tmp/mi adaptador""#), "{profile}");
        assert!(profile.contains(r#""/tmp/datos \"raros\"""#), "{profile}");
        assert!(profile.contains(r#""/tmp/base\\tmp""#), "{profile}");
        assert!(profile.contains("(deny network*)"), "{profile}");
    }

    #[test]
    fn declared_hosts_allow_outbound_and_stay_listed() {
        let profile = sandbox_profile(
            Path::new("/a"),
            Path::new("/b"),
            Path::new("/c"),
            &["audio.ejemplo.org".to_string()],
            None,
        );
        assert!(profile.contains("(allow network*)"), "{profile}");
        assert!(profile.contains("audio.ejemplo.org"), "{profile}");
        assert!(!profile.contains("(deny network*)"), "{profile}");
    }

    #[test]
    fn writing_is_confined_to_data_and_tmp() {
        let profile = sandbox_profile(Path::new("/a"), Path::new("/d"), Path::new("/t"), &[], None);
        let writes: Vec<&str> = profile.lines().skip_while(|line| !line.contains("file-write*")).take(5).collect();
        let writes = writes.join("\n");
        assert!(writes.contains(r#""/d""#), "{writes}");
        assert!(writes.contains(r#""/t""#), "{writes}");
        assert!(!writes.contains(r#""/a""#), "{writes}");
    }

    #[test]
    fn sandbox_mode_defaults_to_auto() {
        assert_eq!(SandboxMode::default(), SandboxMode::Auto);
    }

    #[test]
    fn toolchain_profile_dir_widens_to_the_app_bundle() {
        assert_eq!(
            toolchain_profile_dir(Path::new("/Applications/Xcode.app/Contents/Developer")),
            PathBuf::from("/Applications/Xcode.app")
        );
        assert_eq!(
            toolchain_profile_dir(Path::new("/Library/Developer/CommandLineTools")),
            PathBuf::from("/Library/Developer/CommandLineTools")
        );
    }
}
