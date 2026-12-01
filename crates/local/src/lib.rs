//! A local music library for `play-provider`: folders of FLAC, ALAC/M4A, AAC/M4A, MP3, WAV, OGG
//! (Vorbis and Opus) and AIFF files, behind the [`Provider`](play_provider::Provider) trait.
//!
//! # How it works
//!
//! * [`LocalLibrary::open`] loads a JSON index and serves from it at once.
//!   [`LocalLibrary::rescan`] (on a background thread) lists the folders, reads tags and audio
//!   parameters only for files whose size or modification time changed, forgets the files that
//!   are gone, and saves the index. A corrupt index is not an error: the library starts empty
//!   and the next scan rebuilds it. Hidden files and folders (`.name`, and the hidden attribute
//!   on Windows) and files that are not audio are ignored; a file that cannot be read is listed
//!   in the [`ScanReport`] and skipped.
//! * Tags, duration, codec, sample rate, bit depth and channels come from symphonia's metadata
//!   readers and demuxers (nothing is decoded). What symphonia 0.5.5 does not give us:
//!   AIFF tags (its AIFF reader skips every metadata chunk, so AIFF files show their file name
//!   and no artist), the MusicBrainz recording id in ID3 (`UFID` frames are skipped; Vorbis and
//!   MP4 are fine), ID3 `RVA2`/`RVAD` volume adjustments (only `REPLAYGAIN_*` text tags are
//!   used) and ID3v1 tags at the end of a file. ADTS `.aac` and Matroska files are not indexed.
//!   Bit depth and channels of MP4 files are read from the ALAC and AAC configuration bytes,
//!   since the demuxer leaves them empty.
//! * Songs, albums and artists are grouped as described in the `catalog` module docs: albums by
//!   (album artist, album, year), ignoring case and diacritics.
//!
//! # Ids
//!
//! Native ids are `t…` (track), `a…` (album), `r…` (artist), `p…` (playlist) followed by a hash.
//! A track id is the hash of its root folder (as configured, made absolute) and its path
//! relative to that root. So an id survives restarts, rescans, and renaming the file's tags, but
//! NOT moving or renaming the file, or the root folder: the song then appears under a new id
//! and anything that saved the old id (queues, likes, play counts) no longer finds it. Album and
//! artist ids come from the folded names, so they survive moves but change when tags do.
//!
//! # Covers
//!
//! `thumbnail` strings are `file:///` URIs (see [`file_uri`] and [`path_from_file_uri`]), not
//! http URLs: the app has to load them from disk. Covers embedded in the tags are extracted once
//! to `<index file stem>-covers/` next to the index, so every cover is a plain file. Otherwise a
//! `cover`, `folder` or `front` image (`.jpg`, `.jpeg`, `.png`) in the song's folder is used.
//! [`LocalLibrary::cover_bytes`] returns the image bytes for a track, album or artist id.
//!
//! # Watching the folders
//!
//! [`LocalLibrary::watch`] is optional: without it the app decides when to call `rescan`. With it,
//! a background thread (using the `notify` crate: FSEvents on macOS, inotify on Linux,
//! `ReadDirectoryChangesW` on Windows) notices audio files, playlists and folders that appear,
//! go, are renamed or change, waits for the folders to be quiet (1.5 s by default, so copying an
//! album is one rescan) and runs the incremental `rescan`. The returned [`LibraryWatcher`] owns
//! the thread: dropping it stops the watcher and cancels a rescan in progress. Results arrive as
//! [`WatchEvent`]s on that thread.
//!
//! * A root that vanishes (an unplugged drive) is unwatched and keeps its songs; when it is
//!   back it is watched again and rescanned. Roots changed with `set_roots` are picked up within
//!   a few seconds, but the caller rescans them.
//! * If the system cannot watch more folders (inotify limits, the FSEvents stream limit) the
//!   watcher ends with [`WatchEvent::Stopped`] and a message for the user; nothing else breaks.
//! * Limits: a root that is a link is watched through its target, but folders linked from inside
//!   a root are not (scans follow them; the OS watchers do not), so changes there wait for a
//!   manual rescan. Network shares (NFS, SMB) and some virtual or FUSE file systems may send
//!   no events at all: use manual rescans there. On FSEvents, a few events from just before the
//!   watcher started can arrive; they only cause one harmless rescan. A deleted folder with a dot and
//!   letters at the end of its name (`Live.mix`) is taken for a file and ignored: its songs'
//!   own removal events normally arrive, otherwise the next manual rescan fixes it.

mod catalog;
mod config;
mod entry;
mod error;
mod ids;
mod index;
mod library;
mod playlist;
mod probe;
mod scan;
mod service;
mod text;
mod uri;
mod watch;

pub use config::{GainMode, LocalConfig};
pub use entry::{AudioInfo, FileEntry, PlaylistFile, Tags};
pub use error::LocalError;
pub use index::INDEX_VERSION;
pub use library::{Cover, LibraryStats, LocalLibrary};
pub use scan::{ScanFailure, ScanPhase, ScanProgress, ScanReport};
pub use uri::{file_uri, path_from_file_uri};
pub use watch::{LibraryWatcher, WatchEvent, WatchOptions};
