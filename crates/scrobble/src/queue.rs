//! The persistent queue: scrobbles that could not be sent yet.
//!
//! Each destination (ListenBrainz, Last.fm) has its own queue, stored together in
//! `scrobble-queue.json` inside the directory the app hands over. Writes are atomic (a
//! temporary file renamed over the old one) and a damaged file is read as an empty queue, so a
//! crash can never lose more than the write that was in flight.
//!
//! The file only holds song metadata and timestamps: tokens, secrets and session keys never
//! reach it.

use std::path::{Path, PathBuf};

use crate::types::{ImportedTrack, MAX_QUEUE_AGE_SECS, MAX_QUEUE_PER_SERVICE, TrackInfo};

/// The name of the queue file inside the data directory.
pub const QUEUE_FILE_NAME: &str = "scrobble-queue.json";
/// Written by a queue the current code understands.
const QUEUE_VERSION: u32 = 1;

/// One finished play waiting to be sent.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct QueuedScrobble {
    /// The song title.
    pub title: String,
    /// The artist name.
    pub artist: String,
    /// The album title, when it was known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album: Option<String>,
    /// The length of the song, when it was known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// The International Standard Recording Code, when it was known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isrc: Option<String>,
    /// The MusicBrainz recording id, when it was known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mbid: Option<String>,
    /// When the play ended (Unix seconds): the `listened_at` the services get.
    pub listened_at: i64,
}

impl QueuedScrobble {
    /// A queue entry for a finished play.
    pub fn new(track: TrackInfo, listened_at: i64) -> Self {
        Self {
            title: track.title,
            artist: track.artist,
            album: track.album,
            duration_ms: track.duration_ms,
            isrc: track.isrc,
            mbid: track.mbid,
            listened_at,
        }
    }

    /// Whether the services would accept this entry.
    pub fn is_valid(&self) -> bool {
        !self.title.trim().is_empty() && !self.artist.trim().is_empty()
    }

    /// The same song as plain track metadata.
    pub fn as_track_info(&self) -> TrackInfo {
        TrackInfo {
            title: self.title.clone(),
            artist: self.artist.clone(),
            album: self.album.clone(),
            duration_ms: self.duration_ms,
            isrc: self.isrc.clone(),
            mbid: self.mbid.clone(),
        }
    }

    /// The same song as an imported loved track (the timestamp becomes `loved_at`).
    pub fn as_imported(&self) -> ImportedTrack {
        ImportedTrack {
            title: self.title.clone(),
            artist: self.artist.clone(),
            album: self.album.clone(),
            duration_ms: self.duration_ms,
            isrc: self.isrc.clone(),
            mbid: self.mbid.clone(),
            loved_at: Some(self.listened_at),
        }
    }
}

/// Which destination a queue belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Destination {
    /// ListenBrainz.
    ListenBrainz,
    /// Last.fm.
    LastFm,
}

/// Both queues, as stored on disk.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct QueueFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    listenbrainz: Vec<QueuedScrobble>,
    #[serde(default)]
    lastfm: Vec<QueuedScrobble>,
}

/// The persistent queue of pending scrobbles, one list per destination.
#[derive(Clone, Debug, Default)]
pub struct QueueStore {
    listenbrainz: Vec<QueuedScrobble>,
    lastfm: Vec<QueuedScrobble>,
    dir: PathBuf,
}

impl QueueStore {
    /// Opens the queue in `dir`, creating the directory when needed.
    ///
    /// A missing or damaged file means an empty queue (a warning is logged); nothing is
    /// thrown away on purpose.
    pub fn open(dir: &Path) -> Self {
        let mut store = Self { listenbrainz: Vec::new(), lastfm: Vec::new(), dir: dir.to_path_buf() };
        if let Err(error) = std::fs::create_dir_all(dir) {
            log::warn!("no se pudo crear la carpeta de scrobbles: {error}");
            return store;
        }
        let path = dir.join(QUEUE_FILE_NAME);
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return store,
            Err(error) => {
                log::warn!("no se pudo leer la cola de scrobbles: {error}");
                return store;
            }
        };
        match serde_json::from_str::<QueueFile>(&text) {
            Ok(file) => {
                store.listenbrainz = file.listenbrainz;
                store.lastfm = file.lastfm;
            }
            Err(error) => {
                log::warn!("la cola de scrobbles está dañada y se parte vacía: {error}");
            }
        }
        store
    }

    /// The pending scrobbles of one destination, oldest first.
    pub fn pending(&self, destination: Destination) -> &[QueuedScrobble] {
        match destination {
            Destination::ListenBrainz => &self.listenbrainz,
            Destination::LastFm => &self.lastfm,
        }
    }

    /// How many scrobbles wait for one destination.
    pub fn len(&self, destination: Destination) -> usize {
        self.pending(destination).len()
    }

    /// Whether both queues are empty.
    pub fn is_empty(&self) -> bool {
        self.listenbrainz.is_empty() && self.lastfm.is_empty()
    }

    /// Adds a finished play to one queue and saves.
    pub fn push(&mut self, destination: Destination, entry: QueuedScrobble, now_secs: i64) {
        let queue = match destination {
            Destination::ListenBrainz => &mut self.listenbrainz,
            Destination::LastFm => &mut self.lastfm,
        };
        queue.push(entry);
        prune(queue, now_secs);
        enforce_cap(queue);
        self.save();
    }

    /// Drops the first `count` entries of one queue (the ones just sent) and saves.
    pub fn remove_sent(&mut self, destination: Destination, count: usize) {
        if count == 0 {
            return;
        }
        let queue = match destination {
            Destination::ListenBrainz => &mut self.listenbrainz,
            Destination::LastFm => &mut self.lastfm,
        };
        let count = count.min(queue.len());
        queue.drain(..count);
        self.save();
    }

    /// Discards expired and over-cap entries of both queues and saves when something changed.
    ///
    /// Returns how many entries were discarded for being older than 14 days.
    pub fn prune_all(&mut self, now_secs: i64) -> usize {
        let mut expired = 0;
        for queue in [&mut self.listenbrainz, &mut self.lastfm] {
            expired += prune(queue, now_secs);
            enforce_cap(queue);
        }
        if expired > 0 {
            log::warn!("se descartaron {expired} scrobbles de más de 14 días sin enviar");
            self.save();
        }
        expired
    }

    /// Writes both queues to disk, atomically: a temporary file renamed over the old one.
    pub fn save(&self) {
        let file = QueueFile {
            version: QUEUE_VERSION,
            listenbrainz: self.listenbrainz.clone(),
            lastfm: self.lastfm.clone(),
        };
        let text = match serde_json::to_string(&file) {
            Ok(text) => text,
            Err(error) => {
                log::warn!("no se pudo guardar la cola de scrobbles: {error}");
                return;
            }
        };
        let path = self.dir.join(QUEUE_FILE_NAME);
        let tmp = self.dir.join(format!("{QUEUE_FILE_NAME}.tmp"));
        if let Err(error) = std::fs::write(&tmp, text.as_bytes()) {
            log::warn!("no se pudo guardar la cola de scrobbles: {error}");
            return;
        }
        if let Err(error) = std::fs::rename(&tmp, &path) {
            log::warn!("no se pudo guardar la cola de scrobbles: {error}");
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

/// Drops entries older than 14 days. Returns how many were dropped.
fn prune(queue: &mut Vec<QueuedScrobble>, now_secs: i64) -> usize {
    let before = queue.len();
    queue.retain(|entry| now_secs.saturating_sub(entry.listened_at) <= MAX_QUEUE_AGE_SECS);
    // Very old clocks or dates far in the future are kept: only age discards.
    before - queue.len()
}

/// Keeps at most [`MAX_QUEUE_PER_SERVICE`] entries, dropping the oldest first.
fn enforce_cap(queue: &mut Vec<QueuedScrobble>) {
    if queue.len() > MAX_QUEUE_PER_SERVICE {
        let excess = queue.len() - MAX_QUEUE_PER_SERVICE;
        queue.drain(..excess);
        log::warn!("la cola de scrobbles está llena; se descartaron {excess} pendientes antiguos");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "atic-scrobble-queue-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn entry(title: &str, listened_at: i64) -> QueuedScrobble {
        QueuedScrobble::new(TrackInfo::new(title, "Artista"), listened_at)
    }

    #[test]
    fn the_queue_survives_a_restart() {
        let dir = temp_dir("restart");
        let mut store = QueueStore::open(&dir);
        store.push(Destination::ListenBrainz, entry("Una", 1_700_000_000), 1_700_000_100);
        store.push(Destination::LastFm, entry("Dos", 1_700_000_100), 1_700_000_100);
        assert_eq!(store.len(Destination::ListenBrainz), 1);

        // A restart reads the same file.
        let store = QueueStore::open(&dir);
        assert_eq!(store.len(Destination::ListenBrainz), 1);
        assert_eq!(store.len(Destination::LastFm), 1);
        assert_eq!(store.pending(Destination::ListenBrainz)[0].title, "Una");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_damaged_file_means_an_empty_queue() {
        let dir = temp_dir("damaged");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(QUEUE_FILE_NAME), "not json{{{").unwrap();
        let store = QueueStore::open(&dir);
        assert!(store.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn old_scrobbles_are_discarded_with_a_notice() {
        let dir = temp_dir("age");
        let mut store = QueueStore::open(&dir);
        let now = 1_800_000_000;
        store.push(Destination::ListenBrainz, entry("Vieja", now - MAX_QUEUE_AGE_SECS - 1), now);
        store.push(Destination::ListenBrainz, entry("Nueva", now - 10), now);
        // The old one never reached the disk: `push` already prunes.
        assert_eq!(store.len(Destination::ListenBrainz), 1);
        assert_eq!(store.pending(Destination::ListenBrainz)[0].title, "Nueva");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_queue_has_a_size_limit() {
        let dir = temp_dir("cap");
        let mut store = QueueStore::open(&dir);
        for index in 0..(MAX_QUEUE_PER_SERVICE + 10) {
            store.push(
                Destination::LastFm,
                entry(&format!("Canción {index}"), 1_700_000_000 + index as i64),
                1_700_000_000 + index as i64,
            );
        }
        assert_eq!(store.len(Destination::LastFm), MAX_QUEUE_PER_SERVICE);
        assert_eq!(store.pending(Destination::LastFm)[0].title, "Canción 10");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn removing_sent_entries_keeps_the_rest() {
        let dir = temp_dir("sent");
        let mut store = QueueStore::open(&dir);
        store.push(Destination::ListenBrainz, entry("Una", 1_700_000_000), 1_700_000_000);
        store.push(Destination::ListenBrainz, entry("Dos", 1_700_000_100), 1_700_000_100);
        store.remove_sent(Destination::ListenBrainz, 1);
        assert_eq!(store.len(Destination::ListenBrainz), 1);
        assert_eq!(store.pending(Destination::ListenBrainz)[0].title, "Dos");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn no_secrets_reach_the_queue_file() {
        let dir = temp_dir("secrets");
        let mut store = QueueStore::open(&dir);
        store.push(
            Destination::LastFm,
            QueuedScrobble::new(TrackInfo::new("T", "A"), 1_700_000_000),
            1_700_000_000,
        );
        drop(store);
        let text = std::fs::read_to_string(dir.join(QUEUE_FILE_NAME)).unwrap();
        assert!(!text.contains("hunter2"), "{text}");
        assert!(!text.contains("Token"), "{text}");
        assert!(text.contains("\"title\":\"T\""), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
