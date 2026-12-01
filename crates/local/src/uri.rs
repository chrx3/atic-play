//! `file://` URIs for covers.
//!
//! `play_provider` types carry a cover as a `String` that the app used to download. For local
//! covers that string is a `file:///` URI, and the app has to load it from disk instead.

use std::path::{Path, PathBuf};

/// `/music/cover art.jpg` becomes `file:///music/cover%20art.jpg`, and `C:\Music\a.jpg` becomes
/// `file:///C:/Music/a.jpg`.
pub fn file_uri(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    let mut uri = String::from("file://");
    if !text.starts_with('/') {
        uri.push('/');
    }
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/' | b':') {
            uri.push(char::from(byte));
        } else {
            uri.push_str(&format!("%{byte:02X}"));
        }
    }
    uri
}

/// The path out of a thumbnail string: a `file://` URI (as made by [`file_uri`]) or a plain
/// absolute path. `None` for anything else, such as an `https://` URL.
pub fn path_from_file_uri(text: &str) -> Option<PathBuf> {
    let Some(rest) = text.strip_prefix("file://") else {
        return Path::new(text).is_absolute().then(|| PathBuf::from(text));
    };
    let bytes = rest.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok()?;
            decoded.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            decoded.push(bytes[i]);
            i += 1;
        }
    }
    let path = String::from_utf8(decoded).ok()?;
    // "/C:/Music" is a Windows drive path.
    let is_drive = path.len() >= 3 && path.as_bytes()[0] == b'/' && path.as_bytes()[2] == b':' && path.as_bytes()[1].is_ascii_alphabetic();
    let path = if is_drive { path[1..].to_string() } else { path };
    (!path.is_empty()).then(|| PathBuf::from(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unix_paths_round_trip_with_spaces_and_accents() {
        let path = Path::new("/música/Álbum uno/cover #1.jpg");
        let uri = file_uri(path);
        assert!(uri.starts_with("file:///m%C3%BAsica/"), "{uri}");
        assert!(!uri.contains(' ') && !uri.contains('#'));
        assert_eq!(path_from_file_uri(&uri), Some(path.to_path_buf()));
    }

    #[test]
    fn windows_paths_become_drive_uris() {
        let uri = file_uri(Path::new("C:\\Music\\a b.jpg"));
        assert_eq!(uri, "file:///C:/Music/a%20b.jpg");
        assert_eq!(path_from_file_uri(&uri), Some(PathBuf::from("C:/Music/a b.jpg")));
    }

    #[test]
    fn plain_paths_pass_and_urls_do_not() {
        assert_eq!(path_from_file_uri("/tmp/a.png"), Some(PathBuf::from("/tmp/a.png")));
        assert_eq!(path_from_file_uri("https://x/y.jpg"), None);
        assert_eq!(path_from_file_uri("relative/a.png"), None);
        assert_eq!(path_from_file_uri("file://"), None);
    }
}
