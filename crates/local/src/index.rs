//! The on-disk index: one JSON file with an entry per audio file.
//!
//! It is only a cache of what the files say. If it cannot be read for any reason, the library
//! starts empty and the next scan rebuilds it.

use std::fs;
use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::entry::{FileEntry, PlaylistFile};

/// Bump when an existing field changes meaning or goes away. An index with another version is
/// ignored and rebuilt.
pub const INDEX_VERSION: u32 = 1;

#[derive(Clone, Debug, Default)]
pub(crate) struct Index {
    pub entries: Vec<FileEntry>,
    pub playlists: Vec<PlaylistFile>,
}

#[derive(Serialize)]
struct IndexOut<'a> {
    version: u32,
    entries: &'a [FileEntry],
    playlists: &'a [PlaylistFile],
}

#[derive(Deserialize)]
struct IndexIn {
    version: u32,
    #[serde(default)]
    entries: Vec<FileEntry>,
    #[serde(default)]
    playlists: Vec<PlaylistFile>,
}

pub(crate) struct Loaded {
    pub index: Index,
    /// There was a file but it could not be used (corrupt, or from another version).
    pub rebuilt: bool,
}

pub(crate) fn load(path: &Path) -> Loaded {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Loaded { index: Index::default(), rebuilt: false };
        }
        Err(error) => {
            log::warn!("local index {} cannot be read ({error}); rebuilding", path.display());
            return Loaded { index: Index::default(), rebuilt: true };
        }
    };
    match serde_json::from_slice::<IndexIn>(&bytes) {
        Ok(file) if file.version == INDEX_VERSION => Loaded {
            index: Index { entries: file.entries, playlists: file.playlists },
            rebuilt: false,
        },
        Ok(file) => {
            log::info!("local index has version {}, expected {INDEX_VERSION}; rebuilding", file.version);
            Loaded { index: Index::default(), rebuilt: true }
        }
        Err(error) => {
            log::warn!("local index {} is corrupt ({error}); rebuilding", path.display());
            Loaded { index: Index::default(), rebuilt: true }
        }
    }
}

/// Writes next to the final file and renames, so a crash never leaves a half-written index.
pub(crate) fn save(path: &Path, entries: &[FileEntry], playlists: &[PlaylistFile]) -> io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_vec(&IndexOut { version: INDEX_VERSION, entries, playlists })
        .map_err(io::Error::other)?;
    let mut temp = path.as_os_str().to_owned();
    temp.push(".tmp");
    let temp = std::path::PathBuf::from(temp);
    fs::write(&temp, json)?;
    fs::rename(&temp, path).inspect_err(|_| {
        let _ = fs::remove_file(&temp);
    })
}
