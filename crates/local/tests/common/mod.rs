//! Helpers shared by the integration tests: temporary folders and small generated songs.
//!
//! Songs are WAV files with an ID3v2.4 tag in front (symphonia reads that), so tests can set
//! any tag without external tools. They are silent and a few hundred bytes long.

#![allow(dead_code)]

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, SystemTime};

use play_local::{LocalConfig, LocalLibrary, ScanReport};

static COUNTER: AtomicU32 = AtomicU32::new(0);

/// A folder under the system temp dir, removed on drop.
pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new() -> TempDir {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("play-local-test-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        // Resolve links (macOS /var -> /private/var) so paths compare equal to what the scanner sees.
        TempDir(fs::canonicalize(&path).unwrap())
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    pub fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Clone, Default)]
pub struct Song {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album_artist: Option<String>,
    pub album: Option<String>,
    pub year: Option<u32>,
    pub track: Option<u32>,
    pub disc: Option<u32>,
    pub isrc: Option<String>,
    pub gain_track: Option<f32>,
    pub gain_album: Option<f32>,
    pub lyrics: Option<String>,
    pub millis: u32,
}

impl Song {
    pub fn new(title: &str) -> Song {
        Song { title: Some(title.into()), millis: 100, ..Song::default() }
    }

    pub fn artist(mut self, value: &str) -> Song {
        self.artist = Some(value.into());
        self
    }

    pub fn album_artist(mut self, value: &str) -> Song {
        self.album_artist = Some(value.into());
        self
    }

    pub fn album(mut self, value: &str) -> Song {
        self.album = Some(value.into());
        self
    }

    pub fn year(mut self, value: u32) -> Song {
        self.year = Some(value);
        self
    }

    pub fn track(mut self, value: u32) -> Song {
        self.track = Some(value);
        self
    }

    pub fn disc(mut self, value: u32) -> Song {
        self.disc = Some(value);
        self
    }

    pub fn isrc(mut self, value: &str) -> Song {
        self.isrc = Some(value.into());
        self
    }

    pub fn gain(mut self, track: f32, album: f32) -> Song {
        self.gain_track = Some(track);
        self.gain_album = Some(album);
        self
    }

    pub fn lyrics(mut self, value: &str) -> Song {
        self.lyrics = Some(value.into());
        self
    }

    pub fn untitled(mut self) -> Song {
        self.title = None;
        self
    }
}

fn syncsafe(n: usize) -> [u8; 4] {
    [(n >> 21) as u8 & 0x7f, (n >> 14) as u8 & 0x7f, (n >> 7) as u8 & 0x7f, n as u8 & 0x7f]
}

fn frame(id: &str, body: &[u8]) -> Vec<u8> {
    let mut out = id.as_bytes().to_vec();
    out.extend(syncsafe(body.len()));
    out.extend([0, 0]);
    out.extend(body);
    out
}

fn text_frame(id: &str, text: &str) -> Vec<u8> {
    let mut body = vec![3]; // UTF-8
    body.extend(text.as_bytes());
    frame(id, &body)
}

fn user_text_frame(description: &str, value: &str) -> Vec<u8> {
    let mut body = vec![3];
    body.extend(description.as_bytes());
    body.push(0);
    body.extend(value.as_bytes());
    frame("TXXX", &body)
}

fn id3v2(song: &Song) -> Vec<u8> {
    let mut frames = Vec::new();
    let mut text = |id: &str, value: &Option<String>| {
        if let Some(value) = value {
            frames.extend(text_frame(id, value));
        }
    };
    text("TIT2", &song.title);
    text("TPE1", &song.artist);
    text("TPE2", &song.album_artist);
    text("TALB", &song.album);
    text("TSRC", &song.isrc);
    if let Some(year) = song.year {
        frames.extend(text_frame("TDRC", &year.to_string()));
    }
    if let Some(track) = song.track {
        frames.extend(text_frame("TRCK", &track.to_string()));
    }
    if let Some(disc) = song.disc {
        frames.extend(text_frame("TPOS", &disc.to_string()));
    }
    if let Some(gain) = song.gain_track {
        frames.extend(user_text_frame("REPLAYGAIN_TRACK_GAIN", &format!("{gain:.2} dB")));
    }
    if let Some(gain) = song.gain_album {
        frames.extend(user_text_frame("REPLAYGAIN_ALBUM_GAIN", &format!("{gain:.2} dB")));
    }
    if let Some(lyrics) = &song.lyrics {
        // USLT: encoding, language, empty content descriptor (with terminator), text.
        let mut body = vec![3];
        body.extend(b"eng");
        body.push(0);
        body.extend(lyrics.as_bytes());
        frames.extend(frame("USLT", &body));
    }
    if frames.is_empty() {
        return Vec::new();
    }
    let mut out = b"ID3".to_vec();
    out.extend([4, 0, 0]);
    out.extend(syncsafe(frames.len()));
    out.extend(frames);
    out
}

/// 8 kHz, 16-bit, mono silence.
fn wav(millis: u32) -> Vec<u8> {
    let samples = 8 * millis;
    let data_len = samples * 2;
    let mut out = b"RIFF".to_vec();
    out.extend((36 + data_len).to_le_bytes());
    out.extend(b"WAVEfmt ");
    out.extend(16u32.to_le_bytes());
    out.extend(1u16.to_le_bytes()); // PCM
    out.extend(1u16.to_le_bytes()); // mono
    out.extend(8000u32.to_le_bytes());
    out.extend(16_000u32.to_le_bytes());
    out.extend(2u16.to_le_bytes());
    out.extend(16u16.to_le_bytes());
    out.extend(b"data");
    out.extend(data_len.to_le_bytes());
    out.extend(vec![0u8; data_len as usize]);
    out
}

/// Writes a tagged WAV at `path`, creating folders.
pub fn write_song(path: &Path, song: &Song) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut bytes = id3v2(song);
    bytes.extend(wav(song.millis.max(10)));
    fs::write(path, bytes).unwrap();
}

/// Copies one of `tests/fixtures` to `dest`.
pub fn copy_fixture(name: &str, dest: &Path) {
    fs::create_dir_all(dest.parent().unwrap()).unwrap();
    fs::copy(fixture(name), dest).unwrap();
}

pub fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)
}

/// Moves the modification time forward so a rewrite is noticed even on coarse clocks.
pub fn bump_mtime(path: &Path) {
    let file = File::options().write(true).open(path).unwrap();
    let later = fs::metadata(path).unwrap().modified().unwrap() + Duration::from_secs(60);
    file.set_modified(later).unwrap();
}

pub fn set_mtime(path: &Path, when: SystemTime) {
    File::options().write(true).open(path).unwrap().set_modified(when).unwrap();
}

/// A library over `root` with its index in a separate folder.
pub fn open(root: &Path, state: &TempDir) -> LocalLibrary {
    LocalLibrary::open(LocalConfig::new(vec![root.to_path_buf()], state.join("index.json")))
}

pub fn scan(library: &LocalLibrary) -> ScanReport {
    library.rescan(&AtomicBool::new(false), &mut |_| {}).unwrap()
}

/// An untagged PCM WAV with the given format (for hi-res cases).
pub fn write_pcm_wav(path: &Path, sample_rate: u32, bits: u16, millis: u32) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let bytes_per_sample = u32::from(bits / 8);
    let data_len = sample_rate / 1000 * millis * bytes_per_sample;
    let mut out = b"RIFF".to_vec();
    out.extend((36 + data_len).to_le_bytes());
    out.extend(b"WAVEfmt ");
    out.extend(16u32.to_le_bytes());
    out.extend(1u16.to_le_bytes());
    out.extend(1u16.to_le_bytes());
    out.extend(sample_rate.to_le_bytes());
    out.extend((sample_rate * bytes_per_sample).to_le_bytes());
    out.extend((bits / 8).to_le_bytes());
    out.extend(bits.to_le_bytes());
    out.extend(b"data");
    out.extend(data_len.to_le_bytes());
    out.extend(vec![0u8; data_len as usize]);
    fs::write(path, out).unwrap();
}
