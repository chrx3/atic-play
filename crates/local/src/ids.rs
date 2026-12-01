//! Stable native ids.
//!
//! An id is one letter for the kind of thing plus 32 hex digits of a hash:
//! `t` track, `a` album, `r` artist (the Spanish "referente" avoids clashing with `a`), `p`
//! playlist file. The hash is FNV-1a computed twice with different seeds; it is not
//! cryptographic, it only has to be stable across runs, platforms and Rust versions (unlike
//! `std`'s `DefaultHasher`).

const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
const SEED_A: u64 = 0xcbf2_9ce4_8422_2325;
const SEED_B: u64 = 0x8422_2325_cbf2_9ce4;

fn fnv(seed: u64, parts: &[&str]) -> u64 {
    let mut hash = seed;
    for part in parts {
        for byte in part.bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(FNV_PRIME);
        }
        // Separator so ("ab", "c") and ("a", "bc") differ.
        hash ^= 0xff;
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

fn make(kind: char, parts: &[&str]) -> String {
    format!("{kind}{:016x}{:016x}", fnv(SEED_A, parts), fnv(SEED_B, parts))
}

/// Hash of file contents, for naming extracted covers: the same picture always gets the same
/// file name, so the tracks of an album share one file.
pub(crate) fn content_hash(bytes: &[u8]) -> String {
    let hash = |seed: u64| {
        bytes.iter().fold(seed, |hash, &byte| (hash ^ u64::from(byte)).wrapping_mul(FNV_PRIME))
    };
    format!("{:016x}{:016x}", hash(SEED_A), hash(SEED_B))
}

/// A track is identified by its root folder and its path relative to it (with `/` separators).
pub(crate) fn track_id(root: &str, rel: &str) -> String {
    make('t', &[root, rel])
}

pub(crate) fn playlist_id(root: &str, rel: &str) -> String {
    make('p', &[root, rel])
}

/// Albums and artists are identified by their folded names, so tracks tagged
/// "Álbum Uno" and "album uno" belong to the same album.
pub(crate) fn album_id(album_artist_key: &str, album_key: &str, year: Option<u32>) -> String {
    let year = year.map(|y| y.to_string()).unwrap_or_default();
    make('a', &[album_artist_key, album_key, &year])
}

pub(crate) fn artist_id(artist_key: &str) -> String {
    make('r', &[artist_key])
}

/// What an id points at, by its first letter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Track,
    Album,
    Artist,
    Playlist,
}

pub(crate) fn kind_of(id: &str) -> Option<Kind> {
    if id.len() != 33 || !id[1..].bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    match id.as_bytes()[0] {
        b't' => Some(Kind::Track),
        b'a' => Some(Kind::Album),
        b'r' => Some(Kind::Artist),
        b'p' => Some(Kind::Playlist),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_stable_and_distinguish_their_parts() {
        // Pinned values: changing the algorithm would orphan every id the app has saved.
        assert_eq!(track_id("/m", "a.flac"), track_id("/m", "a.flac"));
        assert_ne!(track_id("/m", "a.flac"), track_id("/m", "b.flac"));
        assert_ne!(track_id("/m", "a.flac"), track_id("/n", "a.flac"));
        assert_ne!(track_id("/ma", ".flac"), track_id("/m", "a.flac"));
        assert_eq!(track_id("/m", "a.flac").len(), 33);
        assert_eq!(track_id("/m", "a.flac"), "t1520bce0c25acb0c897459290bb6d8c5");
    }

    #[test]
    fn kinds_come_from_the_first_letter() {
        assert_eq!(kind_of(&track_id("/m", "a")), Some(Kind::Track));
        assert_eq!(kind_of(&album_id("x", "y", Some(2020))), Some(Kind::Album));
        assert_eq!(kind_of(&artist_id("x")), Some(Kind::Artist));
        assert_eq!(kind_of(&playlist_id("/m", "l.m3u")), Some(Kind::Playlist));
        assert_eq!(kind_of("t123"), None);
        assert_eq!(kind_of("zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz"), None);
    }
}
