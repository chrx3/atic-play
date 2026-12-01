//! Simple `.m3u` / `.m3u8` playlists: one path per line, `#` lines are comments.

use std::path::{Component, Path, PathBuf};

use crate::uri;

/// The text of a playlist file. `.m3u8` is UTF-8; plain `.m3u` is often Latin-1, so bytes that
/// are not valid UTF-8 are read as Latin-1.
pub(crate) fn decode(bytes: &[u8]) -> String {
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_string(),
        Err(_) => bytes.iter().map(|&b| char::from(b)).collect(),
    }
}

/// The songs a playlist points at, as candidate paths. Relative paths are relative to the
/// playlist's folder. Each line gives its path as written and, when it has backslashes (a
/// playlist made on Windows), the same path with slashes.
pub(crate) fn parse(text: &str, folder: &Path) -> Vec<Vec<PathBuf>> {
    let mut songs = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut variants = Vec::new();
        let mut push = |text: &str| {
            let path = match uri::path_from_file_uri(text) {
                Some(path) => path,
                None => folder.join(text),
            };
            let path = lexical_clean(&path);
            if !variants.contains(&path) {
                variants.push(path);
            }
        };
        push(line);
        if line.contains('\\') {
            push(&line.replace('\\', "/"));
        }
        songs.push(variants);
    }
    songs
}

/// Removes `.` and resolves `..` without touching the disk.
pub(crate) fn lexical_clean(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_become_paths_relative_to_the_playlist_folder() {
        let text = "\u{feff}#EXTM3U\n#EXTINF:10,A\nsub/a.flac\n\n../b.mp3\n/abs/c.ogg\n";
        let songs = parse(text.trim_start_matches('\u{feff}'), Path::new("/music/lists"));
        let first: Vec<&PathBuf> = songs.iter().map(|variants| &variants[0]).collect();
        assert_eq!(
            first,
            [
                &PathBuf::from("/music/lists/sub/a.flac"),
                &PathBuf::from("/music/b.mp3"),
                &PathBuf::from("/abs/c.ogg"),
            ]
        );
    }

    #[test]
    fn windows_separators_give_a_second_candidate() {
        let songs = parse("Album\\01 Song.mp3\n", Path::new("/music"));
        assert_eq!(songs[0].len(), 2);
        assert_eq!(songs[0][1], PathBuf::from("/music/Album/01 Song.mp3"));
    }

    #[test]
    fn decode_handles_bom_and_latin1() {
        assert_eq!(decode(b"\xEF\xBB\xBFa.mp3"), "a.mp3");
        assert_eq!(decode(b"Canci\xF3n.mp3"), "Canción.mp3");
        assert_eq!(decode("Canción.mp3".as_bytes()), "Canción.mp3");
    }
}
