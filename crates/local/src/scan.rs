//! Walks the roots and keeps the index up to date.
//!
//! A file is re-read only when its size or modification time differ from the index. Folders
//! that cannot be listed and files that cannot be read are reported and skipped; they never
//! abort the scan.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::UNIX_EPOCH;

use crate::entry::{FileEntry, PlaylistFile};
use crate::ids;
use crate::index::Index;
use crate::probe::{self, EmbeddedCover};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScanPhase {
    /// Listing folders. `total` is not known yet and is 0.
    Discovering,
    /// Reading the files that changed (and skipping the ones that did not).
    Reading,
}

/// Sent to the progress callback of [`LocalLibrary::rescan`](crate::LocalLibrary::rescan).
#[derive(Clone, Debug)]
pub struct ScanProgress {
    pub phase: ScanPhase,
    /// Files seen so far (discovering) or processed so far (reading).
    pub done: usize,
    pub total: usize,
    /// The folder or file being looked at.
    pub current: Option<PathBuf>,
}

#[derive(Clone, Debug)]
pub struct ScanFailure {
    pub path: PathBuf,
    /// Spanish text, fit for a "these files could not be read" list.
    pub reason: String,
}

#[derive(Clone, Debug, Default)]
pub struct ScanReport {
    pub added: usize,
    pub updated: usize,
    pub unchanged: usize,
    /// Files that were in the index and are gone (or no longer under a configured root).
    pub removed: usize,
    pub failed: Vec<ScanFailure>,
    /// Roots that could not be listed. Their songs were kept as they were.
    pub unreadable_roots: Vec<PathBuf>,
    /// The scan was cancelled. Whatever was read before is kept; the rest stays as it was.
    pub cancelled: bool,
    /// The index could not be saved; the library works from memory until the next scan.
    pub index_error: Option<String>,
}

pub(crate) struct ScanOutput {
    pub index: Index,
    pub report: ScanReport,
}

struct Found {
    path: PathBuf,
    path_text: String,
    root: String,
    rel: String,
    size: u64,
    mtime_secs: i64,
    mtime_nanos: u32,
}

#[derive(Default)]
struct Discovery {
    files: Vec<Found>,
    playlists: Vec<PlaylistFile>,
    failed: Vec<ScanFailure>,
    unreadable_roots: Vec<String>,
    cancelled: bool,
}

/// A root as the rest of the crate sees it: absolute, without `.` parts or a trailing separator.
pub(crate) fn clean_root(root: &Path) -> PathBuf {
    std::path::absolute(root).unwrap_or_else(|_| root.to_path_buf()).components().collect()
}

pub(crate) fn scan(
    roots: &[PathBuf],
    old_entries: &[FileEntry],
    old_playlists: &[PlaylistFile],
    covers_dir: Option<&Path>,
    cancel: &AtomicBool,
    on_progress: &mut dyn FnMut(&ScanProgress),
) -> ScanOutput {
    let mut report = ScanReport::default();
    let discovery = discover(roots, cancel, on_progress);
    report.failed = discovery.failed;
    report.unreadable_roots = discovery.unreadable_roots.iter().map(PathBuf::from).collect();
    if discovery.cancelled {
        // Not even the folder listing finished, so nothing can be said about what is gone.
        report.cancelled = true;
        let index = Index { entries: old_entries.to_vec(), playlists: old_playlists.to_vec() };
        return ScanOutput { index, report };
    }

    let old_by_path: HashMap<&str, &FileEntry> =
        old_entries.iter().map(|entry| (entry.path.as_str(), entry)).collect();
    let total = discovery.files.len();
    let mut entries: Vec<FileEntry> = Vec::with_capacity(total);

    for (position, found) in discovery.files.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            report.cancelled = true;
            // Keep what the index knew about the files not reached yet.
            for rest in &discovery.files[position..] {
                if let Some(entry) = old_by_path.get(rest.path_text.as_str()) {
                    entries.push(reroot(entry, rest));
                }
            }
            break;
        }
        on_progress(&ScanProgress {
            phase: ScanPhase::Reading,
            done: position,
            total,
            current: Some(found.path.clone()),
        });
        let previous = old_by_path.get(found.path_text.as_str()).copied();
        if let Some(entry) = previous.filter(|entry| is_current(entry, found, covers_dir)) {
            entries.push(reroot(entry, found));
            report.unchanged += 1;
            continue;
        }
        match read_entry(found, covers_dir) {
            Ok(entry) => {
                entries.push(entry);
                if previous.is_some() {
                    report.updated += 1;
                } else {
                    report.added += 1;
                }
            }
            Err(reason) => {
                log::debug!("local scan: {} skipped: {reason}", found.path.display());
                report.failed.push(ScanFailure { path: found.path.clone(), reason });
            }
        }
    }

    // A root that could not be listed (an unplugged drive) keeps its songs.
    let unreadable: HashSet<&str> = discovery.unreadable_roots.iter().map(String::as_str).collect();
    let mut playlists = discovery.playlists;
    if !unreadable.is_empty() {
        entries.extend(old_entries.iter().filter(|entry| unreadable.contains(entry.root.as_str())).cloned());
        playlists.extend(old_playlists.iter().filter(|list| unreadable.contains(list.root.as_str())).cloned());
    }

    let kept: HashSet<&str> = entries.iter().map(|entry| entry.path.as_str()).collect();
    report.removed = old_entries.iter().filter(|entry| !kept.contains(entry.path.as_str())).count();

    entries.sort_by(|a, b| a.path.cmp(&b.path));
    playlists.sort_by(|a, b| a.path.cmp(&b.path));
    ScanOutput { index: Index { entries, playlists }, report }
}

/// The entry for the same file seen under another root (nested roots, a root that changed).
fn reroot(entry: &FileEntry, found: &Found) -> FileEntry {
    let mut entry = entry.clone();
    entry.root.clone_from(&found.root);
    entry.rel.clone_from(&found.rel);
    entry
}

fn is_current(entry: &FileEntry, found: &Found, covers_dir: Option<&Path>) -> bool {
    let same_file = entry.size == found.size
        && entry.mtime_secs == found.mtime_secs
        && entry.mtime_nanos == found.mtime_nanos;
    // If the extracted cover was deleted from the cache, read the file again to extract it.
    let cover_present = covers_dir.is_none()
        || entry.cover_file.as_ref().is_none_or(|file| Path::new(file).is_file());
    same_file && cover_present
}

fn read_entry(found: &Found, covers_dir: Option<&Path>) -> Result<FileEntry, String> {
    let probed = probe::probe_file(&found.path, found.size)?;
    let cover_file = probed
        .cover
        .as_ref()
        .zip(covers_dir)
        .and_then(|(cover, dir)| match extract_cover(dir, cover) {
            Ok(path) => Some(path),
            Err(error) => {
                log::warn!("local scan: cannot save the cover of {}: {error}", found.path.display());
                None
            }
        });
    Ok(FileEntry {
        path: found.path_text.clone(),
        root: found.root.clone(),
        rel: found.rel.clone(),
        size: found.size,
        mtime_secs: found.mtime_secs,
        mtime_nanos: found.mtime_nanos,
        tags: probed.tags,
        audio: probed.audio,
        has_cover: probed.cover.is_some(),
        cover_file,
    })
}

/// Saves an embedded cover under a name derived from its content and answers its path.
fn extract_cover(dir: &Path, cover: &EmbeddedCover) -> std::io::Result<String> {
    let extension = match cover.mime.to_ascii_lowercase().as_str() {
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "image/bmp" => "bmp",
        _ => "img",
    };
    let path = dir.join(format!("{}.{extension}", ids::content_hash(&cover.data)));
    if !path.is_file() {
        fs::create_dir_all(dir)?;
        fs::write(&path, &cover.data)?;
    }
    Ok(path.to_string_lossy().into_owned())
}

fn discover(roots: &[PathBuf], cancel: &AtomicBool, on_progress: &mut dyn FnMut(&ScanProgress)) -> Discovery {
    let mut found = Discovery::default();
    let mut seen_files: HashSet<String> = HashSet::new();
    let mut visited_dirs: HashSet<PathBuf> = HashSet::new();
    let mut seen_roots: HashSet<PathBuf> = HashSet::new();

    for root in roots {
        let root = clean_root(root);
        if !seen_roots.insert(root.clone()) {
            continue;
        }
        let Some(root_text) = root.to_str().map(str::to_string) else {
            log::warn!("local scan: root {} is not valid UTF-8; skipped", root.display());
            continue;
        };
        if fs::read_dir(&root).is_err() {
            found.unreadable_roots.push(root_text);
            continue;
        }

        let mut stack = vec![root.clone()];
        while let Some(dir) = stack.pop() {
            if cancel.load(Ordering::Relaxed) {
                found.cancelled = true;
                return found;
            }
            // Symlinked folders are followed, but each real folder is visited once so a link
            // pointing upwards cannot loop.
            let real = fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
            if !visited_dirs.insert(real) {
                continue;
            }
            let reader = match fs::read_dir(&dir) {
                Ok(reader) => reader,
                Err(error) => {
                    found.failed.push(ScanFailure {
                        path: dir.clone(),
                        reason: format!("no se pudo leer la carpeta: {error}"),
                    });
                    continue;
                }
            };
            for item in reader.flatten() {
                let Some(name) = item.file_name().to_str().map(str::to_string) else {
                    log::debug!("local scan: {} has a name that is not UTF-8; skipped", item.path().display());
                    continue;
                };
                if name.starts_with('.') {
                    continue;
                }
                let path = item.path();
                // `fs::metadata` follows links; a broken link is just skipped.
                let Ok(metadata) = fs::metadata(&path) else { continue };
                if is_hidden(&metadata) {
                    continue;
                }
                if metadata.is_dir() {
                    stack.push(path);
                    continue;
                }
                if !metadata.is_file() {
                    continue;
                }
                let extension = path.extension().and_then(|e| e.to_str()).unwrap_or_default();
                let is_playlist = matches!(extension.to_ascii_lowercase().as_str(), "m3u" | "m3u8");
                if !is_playlist && !probe::is_audio_extension(extension) {
                    continue;
                }
                let Some(path_text) = path.to_str().map(str::to_string) else { continue };
                if !seen_files.insert(path_text.clone()) {
                    continue;
                }
                let rel = relative_text(&root, &path);
                if is_playlist {
                    found.playlists.push(PlaylistFile { path: path_text, root: root_text.clone(), rel });
                    continue;
                }
                let (mtime_secs, mtime_nanos) = mtime_of(&metadata);
                found.files.push(Found {
                    path,
                    path_text,
                    root: root_text.clone(),
                    rel,
                    size: metadata.len(),
                    mtime_secs,
                    mtime_nanos,
                });
                if found.files.len() % 256 == 0 {
                    on_progress(&ScanProgress {
                        phase: ScanPhase::Discovering,
                        done: found.files.len(),
                        total: 0,
                        current: Some(dir.clone()),
                    });
                }
            }
        }
    }
    found.files.sort_by(|a, b| a.path_text.cmp(&b.path_text));
    on_progress(&ScanProgress {
        phase: ScanPhase::Discovering,
        done: found.files.len(),
        total: 0,
        current: None,
    });
    found
}

/// `path` relative to `root`, with `/` separators on every platform.
pub(crate) fn relative_text(root: &Path, path: &Path) -> String {
    let rel = path.strip_prefix(root).unwrap_or(path);
    rel.components().map(|c| c.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/")
}

fn mtime_of(metadata: &fs::Metadata) -> (i64, u32) {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or((0, 0), |d| (d.as_secs() as i64, d.subsec_nanos()))
}

#[cfg(windows)]
fn is_hidden(metadata: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
    metadata.file_attributes() & FILE_ATTRIBUTE_HIDDEN != 0
}

#[cfg(not(windows))]
fn is_hidden(_metadata: &fs::Metadata) -> bool {
    false
}
