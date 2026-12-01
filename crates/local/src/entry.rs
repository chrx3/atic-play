//! What the index remembers about each file. These types are the on-disk format: adding a field
//! needs `#[serde(default)]`, and removing or changing one needs a bump of
//! [`INDEX_VERSION`](crate::index::INDEX_VERSION).

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Tags {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album_artist: Option<String>,
    pub album: Option<String>,
    pub track_number: Option<u32>,
    pub track_total: Option<u32>,
    pub disc_number: Option<u32>,
    pub disc_total: Option<u32>,
    pub year: Option<u32>,
    pub genre: Option<String>,
    /// Normalized: uppercase, no hyphens.
    pub isrc: Option<String>,
    pub musicbrainz_recording_id: Option<String>,
    /// ReplayGain values in dB (gain) and linear amplitude (peak).
    pub replaygain_track_gain: Option<f32>,
    pub replaygain_track_peak: Option<f32>,
    pub replaygain_album_gain: Option<f32>,
    pub replaygain_album_peak: Option<f32>,
}

/// The audio parameters as the container reports them.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioInfo {
    /// `flac`, `alac`, `aac`, `mp3`, `vorbis`, `opus`, `pcm` (WAV and AIFF), or
    /// `other:<symphonia codec id>`.
    pub codec: String,
    /// `wav` or `aiff` for PCM files (from the extension), so the real container is not lost.
    pub container: String,
    pub sample_rate: Option<u32>,
    pub bits_per_sample: Option<u32>,
    pub channels: Option<u32>,
    /// Average bitrate of the file in kbit/s (size and duration; the embedded cover is not
    /// counted). Close to nominal for CBR, an average for VBR and lossless.
    pub bitrate_kbps: Option<u32>,
    pub duration_ms: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct FileEntry {
    /// Absolute path of the file.
    pub path: String,
    /// The root folder it was found under, as configured.
    pub root: String,
    /// Path relative to `root`, with `/` separators.
    pub rel: String,
    pub size: u64,
    pub mtime_secs: i64,
    pub mtime_nanos: u32,
    pub tags: Tags,
    pub audio: AudioInfo,
    /// The file has an embedded cover.
    pub has_cover: bool,
    /// Where that cover was extracted to (see [`LocalConfig::index_path`](crate::LocalConfig)),
    /// when extracting worked.
    pub cover_file: Option<String>,
}

/// A `.m3u` / `.m3u8` file found inside a root.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PlaylistFile {
    pub path: String,
    pub root: String,
    pub rel: String,
}
