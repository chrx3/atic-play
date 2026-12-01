//! The library handle: opens the index, rescans, and serves covers.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, RwLock, TryLockError};

use crate::catalog::Catalog;
use crate::config::{GainMode, LocalConfig};
use crate::error::LocalError;
use crate::ids::{self, Kind};
use crate::index;
use crate::probe;
use crate::scan::{self, ScanProgress, ScanReport};

/// A cover image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cover {
    /// e.g. `image/jpeg`.
    pub mime: String,
    pub bytes: Vec<u8>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LibraryStats {
    pub tracks: usize,
    pub albums: usize,
    pub artists: usize,
    pub playlists: usize,
}

pub struct LocalLibrary {
    pub(crate) id: String,
    pub(crate) name: String,
    gain_mode: Mutex<GainMode>,
    index_path: PathBuf,
    roots: RwLock<Vec<PathBuf>>,
    catalog: RwLock<Arc<Catalog>>,
    scanning: Mutex<()>,
    index_rebuilt: bool,
}

impl LocalLibrary {
    /// Loads the index (if any) and is ready to serve what it knew at the last scan. It does
    /// not scan: call [`rescan`](Self::rescan) from a background thread. A missing, corrupt or
    /// outdated index just means an empty library until the next scan.
    pub fn open(config: LocalConfig) -> LocalLibrary {
        let loaded = index::load(&config.index_path);
        LocalLibrary {
            id: config.provider_id,
            name: config.name,
            gain_mode: Mutex::new(config.gain_mode),
            index_path: config.index_path,
            roots: RwLock::new(config.roots),
            catalog: RwLock::new(Arc::new(Catalog::build(loaded.index))),
            scanning: Mutex::new(()),
            index_rebuilt: loaded.rebuilt,
        }
    }

    /// The index existed but could not be used when the library was opened.
    pub fn index_was_rebuilt(&self) -> bool {
        self.index_rebuilt
    }

    /// Which ReplayGain value the next streams use. It takes effect at once, with no rescan.
    pub fn set_gain_mode(&self, mode: GainMode) {
        *self.gain_mode.lock().unwrap_or_else(|e| e.into_inner()) = mode;
    }

    pub(crate) fn gain_mode(&self) -> GainMode {
        *self.gain_mode.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn index_path(&self) -> &Path {
        &self.index_path
    }

    /// Makes every rescan answer `ScanInProgress` while the guard lives.
    #[cfg(test)]
    pub(crate) fn pretend_scanning(&self) -> std::sync::MutexGuard<'_, ()> {
        self.scanning.lock().unwrap()
    }

    pub fn roots(&self) -> Vec<PathBuf> {
        self.roots.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Changes the folders. Nothing is added or removed until the next [`rescan`](Self::rescan);
    /// that scan drops the songs of folders that are no longer listed.
    pub fn set_roots(&self, roots: Vec<PathBuf>) {
        *self.roots.write().unwrap_or_else(|e| e.into_inner()) = roots;
    }

    pub fn stats(&self) -> LibraryStats {
        let catalog = self.catalog();
        LibraryStats {
            tracks: catalog.entries.len(),
            albums: catalog.albums.len(),
            artists: catalog.artists.len(),
            playlists: catalog.playlists.len(),
        }
    }

    pub(crate) fn catalog(&self) -> Arc<Catalog> {
        Arc::clone(&self.catalog.read().unwrap_or_else(|e| e.into_inner()))
    }

    /// Looks at the folders again and reads only the files that are new or changed (by size and
    /// modification time). Files that are gone leave the library. Blocking: run it on a
    /// background thread.
    ///
    /// `on_progress` is called as folders are listed and files read. Set `cancel` to stop early;
    /// what was read so far is kept. Songs can still be played from the old catalog while the
    /// scan runs, and the new one replaces it at the end. Errors in single files are listed in
    /// the report and do not stop the scan. Only one scan runs at a time.
    pub fn rescan(
        &self,
        cancel: &AtomicBool,
        on_progress: &mut dyn FnMut(&ScanProgress),
    ) -> Result<ScanReport, LocalError> {
        let _running = match self.scanning.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(TryLockError::WouldBlock) => return Err(LocalError::ScanInProgress),
        };

        let current = self.catalog();
        let old_playlists: Vec<_> = current.playlists.iter().map(|p| p.file.clone()).collect();
        let covers_dir = covers_dir(&self.index_path);
        let output = scan::scan(
            &self.roots(),
            &current.entries,
            &old_playlists,
            Some(&covers_dir),
            cancel,
            on_progress,
        );
        let mut report = output.report;
        let changed = report.added + report.updated + report.removed > 0
            || output.index.playlists.len() != old_playlists.len();
        let next = Catalog::build(output.index);

        if changed || !self.index_path.exists() {
            let playlists: Vec<_> = next.playlists.iter().map(|p| p.file.clone()).collect();
            if let Err(error) = index::save(&self.index_path, &next.entries, &playlists) {
                log::warn!("local index {} cannot be saved: {error}", self.index_path.display());
                report.index_error = Some(format!("no se pudo guardar el índice: {error}"));
            }
        }
        if !report.cancelled {
            prune_covers(&covers_dir, &next);
        }
        *self.catalog.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(next);
        Ok(report)
    }

    /// The cover of a track, album or artist (by native id, as given in the `thumbnail` of the
    /// types and in `Track::id`, `AlbumCard::id`, `ArtistCard::id`): the image embedded in the
    /// tags, else `cover`/`folder`/`front` (`.jpg`, `.jpeg`, `.png`) in the song's folder. For
    /// albums and artists, the first song that has one. `None` when there is no cover.
    ///
    /// The `thumbnail` strings already point at files (see [`file_uri`](crate::file_uri)), so
    /// the app only needs this when it wants the bytes of a cover without going through the
    /// file system path.
    pub fn cover_bytes(&self, id: &str) -> Option<Cover> {
        let catalog = self.catalog();
        match ids::kind_of(id)? {
            Kind::Track => cover_of_track(&catalog, catalog.track_index(id)?),
            Kind::Album => {
                let album = &catalog.albums[catalog.album_index(id)?];
                album.tracks.iter().find_map(|&i| cover_of_track(&catalog, i))
            }
            Kind::Artist => {
                let artist = &catalog.artists[catalog.artist_index(id)?];
                artist
                    .albums
                    .iter()
                    .flat_map(|&a| catalog.albums[a].tracks.iter())
                    .chain(artist.tracks.iter())
                    .find_map(|&i| cover_of_track(&catalog, i))
            }
            Kind::Playlist => None,
        }
    }
}

fn cover_of_track(catalog: &Catalog, i: usize) -> Option<Cover> {
    let entry = &catalog.entries[i];
    if let Some(file) = &entry.cover_file
        && let Some(cover) = read_cover_file(Path::new(file))
    {
        return Some(cover);
    }
    if entry.has_cover {
        // The extracted copy is missing: read it from the song itself.
        let probed = probe::probe_file(Path::new(&entry.path), entry.size).ok()?;
        if let Some(cover) = probed.cover {
            return Some(Cover { mime: cover.mime, bytes: cover.data });
        }
    }
    read_cover_file(catalog.folder_cover(entry)?)
}

fn read_cover_file(path: &Path) -> Option<Cover> {
    let bytes = fs::read(path).ok()?;
    let mime = match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "bmp" => "image/bmp",
        _ => "application/octet-stream",
    };
    Some(Cover { mime: mime.to_string(), bytes })
}

/// `<dir of the index>/<index file stem>-covers`.
pub(crate) fn covers_dir(index_path: &Path) -> PathBuf {
    let stem = index_path.file_stem().map_or_else(|| "library".into(), |s| s.to_string_lossy().into_owned());
    index_path.with_file_name(format!("{stem}-covers"))
}

/// Deletes extracted covers that no song uses any more. Only image files inside the covers
/// folder are touched.
fn prune_covers(dir: &Path, catalog: &Catalog) {
    let Ok(reader) = fs::read_dir(dir) else { return };
    let used: HashSet<&str> = catalog.entries.iter().filter_map(|e| e.cover_file.as_deref()).collect();
    for item in reader.flatten() {
        let path = item.path();
        let is_image = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| matches!(e, "png" | "jpg" | "webp" | "gif" | "bmp" | "img"));
        let in_use = path.to_str().is_some_and(|p| used.contains(p));
        if is_image && !in_use {
            let _ = fs::remove_file(&path);
        }
    }
}
