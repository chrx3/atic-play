//! Reads one audio file: tags, audio parameters and the embedded cover.
//!
//! Everything comes from symphonia's demuxers and metadata readers. No audio is decoded.

use std::fs::File;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;

use symphonia::core::codecs::{
    CODEC_TYPE_AAC, CODEC_TYPE_ALAC, CODEC_TYPE_FLAC, CODEC_TYPE_MP3, CODEC_TYPE_OPUS,
    CODEC_TYPE_PCM_F32BE, CODEC_TYPE_PCM_F32LE, CODEC_TYPE_PCM_F64BE, CODEC_TYPE_PCM_F64LE,
    CODEC_TYPE_PCM_S16BE, CODEC_TYPE_PCM_S16LE, CODEC_TYPE_PCM_S24BE, CODEC_TYPE_PCM_S24LE,
    CODEC_TYPE_PCM_S32BE, CODEC_TYPE_PCM_S32LE, CODEC_TYPE_PCM_S8, CODEC_TYPE_PCM_U8,
    CODEC_TYPE_VORBIS, CodecType,
};
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::{MetadataOptions, MetadataRevision, StandardTagKey, StandardVisualKey, Tag, Value};
use symphonia::core::probe::Hint;

use crate::entry::{AudioInfo, Tags};
use crate::text;

/// Extensions the scanner indexes (lowercase). ADTS `.aac` and Matroska are left out: the
/// demuxers enabled in this crate do not read them.
pub(crate) const AUDIO_EXTENSIONS: &[&str] =
    &["flac", "m4a", "mp3", "wav", "wave", "ogg", "oga", "opus", "aif", "aiff"];

pub(crate) fn is_audio_extension(extension: &str) -> bool {
    let lower = extension.to_ascii_lowercase();
    AUDIO_EXTENSIONS.contains(&lower.as_str())
}

pub(crate) struct EmbeddedCover {
    /// Media type as the tag declares it, e.g. `image/jpeg`.
    pub mime: String,
    pub data: Vec<u8>,
}

pub(crate) struct Probed {
    pub tags: Tags,
    pub audio: AudioInfo,
    pub cover: Option<EmbeddedCover>,
    /// Unsynchronized lyrics from the tags (usually plain text, sometimes LRC).
    pub lyrics: Option<String>,
}

/// Reads `path`. The error text is for the logs and the scan report.
///
/// Symphonia can panic on some corrupt files, and one bad file must not stop a scan, so a panic
/// is turned into an error here.
pub(crate) fn probe_file(path: &Path, size: u64) -> Result<Probed, String> {
    match catch_unwind(AssertUnwindSafe(|| probe_inner(path, size))) {
        Ok(result) => result,
        Err(_) => Err("el lector de etiquetas falló con este archivo".into()),
    }
}

fn probe_inner(path: &Path, size: u64) -> Result<Probed, String> {
    let file = File::open(path).map_err(|e| format!("no se pudo abrir: {e}"))?;
    let stream = MediaSourceStream::new(Box::new(file), Default::default());

    let mut hint = Hint::new();
    let extension = path.extension().and_then(|e| e.to_str()).unwrap_or_default().to_ascii_lowercase();
    if !extension.is_empty() {
        hint.with_extension(&extension);
    }

    let mut probed = symphonia::default::get_probe()
        .format(&hint, stream, &FormatOptions::default(), &MetadataOptions::default())
        .map_err(|e| format!("formato no reconocido: {e}"))?;

    let mut acc = TagAccumulator::default();
    // Container-native tags first (Vorbis comments, MP4 atoms), then the ones found before the
    // container (ID3v2 on MP3/WAV/FLAC): the first value of each field wins.
    if let Some(rev) = probed.format.metadata().current() {
        acc.absorb(rev);
    }
    if let Some(rev) = probed.metadata.get().as_ref().and_then(|m| m.current()) {
        acc.absorb(rev);
    }

    let track = probed.format.default_track().ok_or("el archivo no tiene pistas de audio")?;
    let params = &track.codec_params;
    let sample_rate = params.sample_rate;
    let duration_ms = params.n_frames.and_then(|frames| match params.time_base {
        Some(base) => {
            let time = base.calc_time(frames);
            Some(time.seconds * 1000 + (time.frac * 1000.).round() as u64)
        }
        None => sample_rate.filter(|&rate| rate > 0).map(|rate| frames * 1000 / u64::from(rate)),
    });
    let mut audio = AudioInfo {
        codec: codec_name(params.codec),
        container: if matches!(extension.as_str(), "wav" | "wave") {
            "wav".into()
        } else if matches!(extension.as_str(), "aif" | "aiff") {
            "aiff".into()
        } else {
            String::new()
        },
        sample_rate,
        bits_per_sample: params.bits_per_sample.or(params.bits_per_coded_sample),
        channels: params.channels.map(|c| c.count() as u32),
        bitrate_kbps: None,
        duration_ms,
    };

    // MP4 does not report bit depth or channels in the usual fields: they live in the codec's
    // own configuration.
    if let Some(extra) = params.extra_data.as_deref() {
        if params.codec == CODEC_TYPE_ALAC {
            fill_from_alac_config(extra, &mut audio);
        } else if params.codec == CODEC_TYPE_AAC {
            fill_from_aac_config(extra, &mut audio);
        }
    }

    // MP3 without a Xing/Info header has no frame count: estimate from the first frame, which is
    // exact for constant bitrate files.
    if audio.duration_ms.is_none() && params.codec == CODEC_TYPE_MP3 {
        let track_id = track.id;
        if let Some(rate) = sample_rate.filter(|&rate| rate > 0)
            && let Ok(packet) = probed.format.next_packet()
            && packet.track_id() == track_id
        {
            let bits = (packet.data.len() as u64 * 8 * u64::from(rate)).checked_div(packet.dur);
            audio.duration_ms = bits.filter(|&bits_per_sec| bits_per_sec > 0).map(|bits_per_sec| size * 8 * 1000 / bits_per_sec);
        }
    }

    let cover = acc.cover.take();
    let cover_bytes = cover.as_ref().map_or(0, |c| c.data.len() as u64);
    if let Some(ms) = audio.duration_ms.filter(|&ms| ms > 0) {
        let audio_bytes = size.saturating_sub(cover_bytes);
        audio.bitrate_kbps = Some((audio_bytes * 8 / ms) as u32);
    }

    let lyrics = acc.lyrics.take();
    Ok(Probed { tags: acc.finish(), audio, cover, lyrics })
}

/// ALAC "magic cookie": frame length (4 bytes), compatible version, bit depth, three tuning
/// bytes, channel count, then more fields we do not need.
fn fill_from_alac_config(extra: &[u8], audio: &mut AudioInfo) {
    if extra.len() < 10 {
        return;
    }
    audio.bits_per_sample.get_or_insert(u32::from(extra[5]));
    audio.channels.get_or_insert(u32::from(extra[9]));
}

/// AAC AudioSpecificConfig: object type (5 bits), sampling frequency index (4 bits, or 24 more
/// bits when it is 15), channel configuration (4 bits).
fn fill_from_aac_config(extra: &[u8], audio: &mut AudioInfo) {
    let mut bits = BitReader { data: extra, pos: 0 };
    let Some(object_type) = bits.read(5) else { return };
    if object_type == 31 && bits.read(6).is_none() {
        return;
    }
    let Some(rate_index) = bits.read(4) else { return };
    if rate_index == 15 && bits.read(24).is_none() {
        return;
    }
    // Configurations 1 to 6 are 1 to 6 channels; 7 is 7.1 (8 channels); 0 means "in the stream".
    match bits.read(4) {
        Some(config @ 1..=6) => audio.channels = audio.channels.or(Some(config)),
        Some(7) => audio.channels = audio.channels.or(Some(8)),
        _ => {}
    }
}

struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl BitReader<'_> {
    fn read(&mut self, count: usize) -> Option<u32> {
        let mut value = 0;
        for _ in 0..count {
            let byte = *self.data.get(self.pos / 8)?;
            value = (value << 1) | u32::from((byte >> (7 - self.pos % 8)) & 1);
            self.pos += 1;
        }
        Some(value)
    }
}

fn codec_name(codec: CodecType) -> String {
    match codec {
        CODEC_TYPE_FLAC => "flac".into(),
        CODEC_TYPE_ALAC => "alac".into(),
        CODEC_TYPE_AAC => "aac".into(),
        CODEC_TYPE_MP3 => "mp3".into(),
        CODEC_TYPE_VORBIS => "vorbis".into(),
        CODEC_TYPE_OPUS => "opus".into(),
        other if PCM_CODECS.contains(&other) => "pcm".into(),
        other => format!("other:{other:?}"),
    }
}

const PCM_CODECS: &[CodecType] = &[
    CODEC_TYPE_PCM_S8,
    CODEC_TYPE_PCM_U8,
    CODEC_TYPE_PCM_S16LE,
    CODEC_TYPE_PCM_S16BE,
    CODEC_TYPE_PCM_S24LE,
    CODEC_TYPE_PCM_S24BE,
    CODEC_TYPE_PCM_S32LE,
    CODEC_TYPE_PCM_S32BE,
    CODEC_TYPE_PCM_F32LE,
    CODEC_TYPE_PCM_F32BE,
    CODEC_TYPE_PCM_F64LE,
    CODEC_TYPE_PCM_F64BE,
];

/// Collects the first value of each field across metadata revisions.
#[derive(Default)]
struct TagAccumulator {
    tags: Tags,
    date: Option<u32>,
    release_date: Option<u32>,
    original_date: Option<u32>,
    /// Vorbis and MP4 call the MusicBrainz recording id "track id".
    musicbrainz_track_id: Option<String>,
    lyrics: Option<String>,
    cover: Option<EmbeddedCover>,
    cover_is_front: bool,
}

impl TagAccumulator {
    fn absorb(&mut self, rev: &MetadataRevision) {
        for tag in rev.tags() {
            self.absorb_tag(tag);
        }
        for visual in rev.visuals() {
            if visual.data.is_empty() {
                continue;
            }
            let is_front = visual.usage == Some(StandardVisualKey::FrontCover);
            // Keep the first picture, but let a declared front cover replace a non-front one.
            if self.cover.is_none() || (is_front && !self.cover_is_front) {
                self.cover_is_front = is_front;
                self.cover = Some(EmbeddedCover { mime: visual.media_type.clone(), data: visual.data.to_vec() });
            }
        }
    }

    fn absorb_tag(&mut self, tag: &Tag) {
        let Some(field) = field_of(tag) else { return };
        let Some(text) = value_text(&tag.value) else { return };
        let tags = &mut self.tags;
        match field {
            Field::Title => set_text(&mut tags.title, &text),
            Field::Artist => set_text(&mut tags.artist, &text),
            Field::AlbumArtist => set_text(&mut tags.album_artist, &text),
            Field::Album => set_text(&mut tags.album, &text),
            Field::Genre => set_text(&mut tags.genre, &text),
            Field::TrackNumber => {
                set_number(&mut tags.track_number, text::leading_number(&text));
                set_number(&mut tags.track_total, text::number_after_slash(&text));
            }
            Field::TrackTotal => set_number(&mut tags.track_total, text::leading_number(&text)),
            Field::DiscNumber => {
                set_number(&mut tags.disc_number, text::leading_number(&text));
                set_number(&mut tags.disc_total, text::number_after_slash(&text));
            }
            Field::DiscTotal => set_number(&mut tags.disc_total, text::leading_number(&text)),
            Field::Date => set_number(&mut self.date, text::parse_year(&text)),
            Field::ReleaseDate => set_number(&mut self.release_date, text::parse_year(&text)),
            Field::OriginalDate => set_number(&mut self.original_date, text::parse_year(&text)),
            Field::Isrc => {
                let isrc = text::normalize_isrc(&text);
                if tags.isrc.is_none() && !isrc.is_empty() {
                    tags.isrc = Some(isrc);
                }
            }
            Field::MusicBrainzRecordingId => set_text(&mut tags.musicbrainz_recording_id, &text),
            Field::MusicBrainzTrackId => set_text(&mut self.musicbrainz_track_id, &text),
            Field::ReplayGainTrackGain => set_gain(&mut tags.replaygain_track_gain, &text),
            Field::ReplayGainTrackPeak => set_gain(&mut tags.replaygain_track_peak, &text),
            Field::ReplayGainAlbumGain => set_gain(&mut tags.replaygain_album_gain, &text),
            Field::ReplayGainAlbumPeak => set_gain(&mut tags.replaygain_album_peak, &text),
            Field::Lyrics => {
                if self.lyrics.is_none() && !text.trim().is_empty() {
                    self.lyrics = Some(text);
                }
            }
        }
    }

    fn finish(mut self) -> Tags {
        self.tags.year = self.date.or(self.release_date).or(self.original_date);
        if self.tags.musicbrainz_recording_id.is_none() {
            self.tags.musicbrainz_recording_id = self.musicbrainz_track_id;
        }
        self.tags
    }
}

fn set_text(slot: &mut Option<String>, text: &str) {
    if slot.is_none() {
        *slot = text::clean(text);
    }
}

fn set_number(slot: &mut Option<u32>, value: Option<u32>) {
    if slot.is_none() {
        *slot = value;
    }
}

fn set_gain(slot: &mut Option<f32>, text: &str) {
    if slot.is_none() {
        *slot = text::parse_replaygain(text);
    }
}

fn value_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::UnsignedInt(n) => Some(n.to_string()),
        Value::SignedInt(n) => Some(n.to_string()),
        Value::Float(n) => Some(n.to_string()),
        Value::Binary(_) | Value::Boolean(_) | Value::Flag => None,
    }
}

#[derive(Clone, Copy)]
enum Field {
    Title,
    Artist,
    AlbumArtist,
    Album,
    Genre,
    TrackNumber,
    TrackTotal,
    DiscNumber,
    DiscTotal,
    Date,
    ReleaseDate,
    OriginalDate,
    Isrc,
    MusicBrainzRecordingId,
    MusicBrainzTrackId,
    ReplayGainTrackGain,
    ReplayGainTrackPeak,
    ReplayGainAlbumGain,
    ReplayGainAlbumPeak,
    Lyrics,
}

/// Which field a tag is, by symphonia's standard key or, failing that, by the raw key. The raw
/// key catches ReplayGain and MusicBrainz tags that some formats store as free-form text (MP4
/// `----:com.apple.iTunes:replaygain_track_gain`, ID3 `TXXX` with lowercase descriptions).
fn field_of(tag: &Tag) -> Option<Field> {
    if let Some(key) = tag.std_key {
        let field = match key {
            StandardTagKey::TrackTitle => Field::Title,
            StandardTagKey::Artist => Field::Artist,
            StandardTagKey::AlbumArtist => Field::AlbumArtist,
            StandardTagKey::Album => Field::Album,
            StandardTagKey::Genre => Field::Genre,
            StandardTagKey::TrackNumber => Field::TrackNumber,
            StandardTagKey::TrackTotal => Field::TrackTotal,
            StandardTagKey::DiscNumber => Field::DiscNumber,
            StandardTagKey::DiscTotal => Field::DiscTotal,
            StandardTagKey::Date => Field::Date,
            StandardTagKey::ReleaseDate => Field::ReleaseDate,
            StandardTagKey::OriginalDate => Field::OriginalDate,
            StandardTagKey::IdentIsrc => Field::Isrc,
            StandardTagKey::MusicBrainzRecordingId => Field::MusicBrainzRecordingId,
            StandardTagKey::MusicBrainzTrackId => Field::MusicBrainzTrackId,
            StandardTagKey::ReplayGainTrackGain => Field::ReplayGainTrackGain,
            StandardTagKey::ReplayGainTrackPeak => Field::ReplayGainTrackPeak,
            StandardTagKey::ReplayGainAlbumGain => Field::ReplayGainAlbumGain,
            StandardTagKey::ReplayGainAlbumPeak => Field::ReplayGainAlbumPeak,
            StandardTagKey::Lyrics => Field::Lyrics,
            _ => return None,
        };
        return Some(field);
    }
    // Last segment of keys like "TXXX:replaygain_track_gain".
    let key = tag.key.to_ascii_lowercase();
    match key.rsplit(':').next().unwrap_or_default().trim() {
        "replaygain_track_gain" => Some(Field::ReplayGainTrackGain),
        "replaygain_track_peak" => Some(Field::ReplayGainTrackPeak),
        "replaygain_album_gain" => Some(Field::ReplayGainAlbumGain),
        "replaygain_album_peak" => Some(Field::ReplayGainAlbumPeak),
        // Some taggers write the ISRC as a user text frame instead of TSRC.
        "isrc" => Some(Field::Isrc),
        _ => None,
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)
    }

    fn read(name: &str) -> Result<Probed, String> {
        let path = fixture(name);
        probe_file(&path, std::fs::metadata(&path).unwrap().len())
    }

    fn assert_common_tags(tags: &Tags) {
        assert_eq!(tags.title.as_deref(), Some("Canción de Prueba"));
        assert_eq!(tags.artist.as_deref(), Some("Ñandú Ensemble"));
        assert_eq!(tags.album_artist.as_deref(), Some("Ñandú Ensemble"));
        assert_eq!(tags.album.as_deref(), Some("Álbum Uno"));
        assert_eq!((tags.track_number, tags.track_total), (Some(3), Some(10)));
        assert_eq!((tags.disc_number, tags.disc_total), (Some(1), Some(2)));
        assert_eq!(tags.year, Some(2021));
        assert_eq!(tags.genre.as_deref(), Some("Jazz"));
    }

    fn assert_replaygain(tags: &Tags) {
        assert_eq!(tags.replaygain_track_gain, Some(-6.5));
        assert_eq!(tags.replaygain_track_peak, Some(0.977));
        assert_eq!(tags.replaygain_album_gain, Some(-7.2));
        assert_eq!(tags.replaygain_album_peak, Some(0.99));
    }

    fn assert_about(actual: Option<u64>, expected: u64, tolerance: u64) {
        let actual = actual.expect("duration");
        assert!(actual.abs_diff(expected) <= tolerance, "{actual} is not within {tolerance} of {expected}");
    }

    #[test]
    fn flac_with_vorbis_comments_cover_and_lyrics() {
        let probed = read("tagged.flac").unwrap();
        assert_common_tags(&probed.tags);
        assert_replaygain(&probed.tags);
        assert_eq!(probed.tags.isrc.as_deref(), Some("ESABC2100001"));
        // Vorbis `MUSICBRAINZ_TRACKID` is the recording id in the MusicBrainz convention.
        assert_eq!(
            probed.tags.musicbrainz_recording_id.as_deref(),
            Some("11111111-2222-3333-4444-555555555555")
        );
        let audio = &probed.audio;
        assert_eq!(
            (audio.codec.as_str(), audio.sample_rate, audio.bits_per_sample, audio.channels),
            ("flac", Some(8000), Some(16), Some(1))
        );
        assert_about(audio.duration_ms, 250, 5);
        assert!(audio.bitrate_kbps.is_some_and(|kbps| kbps > 0));
        let cover = probed.cover.expect("embedded cover");
        assert_eq!(cover.mime, "image/png");
        assert_eq!(cover.data, std::fs::read(fixture("cover.png")).unwrap());
        assert_eq!(probed.lyrics.as_deref(), Some("[00:00.50]hola"));
    }

    #[test]
    fn mp3_with_id3v2_reads_replaygain_from_txxx_and_the_cover() {
        let probed = read("tagged.mp3").unwrap();
        assert_common_tags(&probed.tags);
        assert_replaygain(&probed.tags);
        // This file was tagged by a tool that writes the ISRC as TXXX:isrc instead of TSRC.
        assert_eq!(probed.tags.isrc.as_deref(), Some("ESABC2100001"));
        assert_eq!(probed.audio.codec, "mp3");
        assert_eq!((probed.audio.sample_rate, probed.audio.channels), (Some(8000), Some(1)));
        assert_eq!(probed.audio.bits_per_sample, None);
        assert!(probed.cover.is_some());
    }

    #[test]
    fn mp3_without_a_xing_header_gets_an_estimated_duration() {
        let probed = read("cbr-noxing.mp3").unwrap();
        assert_eq!(probed.audio.codec, "mp3");
        // One second of 32 kbit/s audio; the estimate is exact for constant bitrate.
        assert_about(probed.audio.duration_ms, 1000, 100);
        assert_about(probed.audio.bitrate_kbps.map(u64::from), 32, 3);
    }

    #[test]
    fn alac_in_m4a_gets_bit_depth_and_channels_from_its_config() {
        let probed = read("tagged.m4a").unwrap();
        assert_common_tags(&probed.tags);
        let audio = &probed.audio;
        assert_eq!(
            (audio.codec.as_str(), audio.sample_rate, audio.bits_per_sample, audio.channels),
            ("alac", Some(8000), Some(16), Some(1))
        );
        assert_about(audio.duration_ms, 250, 5);
        assert_eq!(probed.lyrics.as_deref(), Some("[00:00.50]hola"));
    }

    #[test]
    fn aac_in_m4a_gets_channels_from_its_config() {
        let probed = read("tagged-aac.m4a").unwrap();
        assert_common_tags(&probed.tags);
        assert_eq!(probed.audio.codec, "aac");
        assert_eq!((probed.audio.sample_rate, probed.audio.channels), (Some(8000), Some(1)));
        assert_eq!(probed.audio.bits_per_sample, None);
    }

    #[test]
    fn ogg_vorbis_and_opus_read_vorbis_comments() {
        for (name, codec, rate) in [("tagged.ogg", "vorbis", 8000), ("tagged.opus", "opus", 48_000)] {
            let probed = read(name).unwrap();
            assert_common_tags(&probed.tags);
            assert_replaygain(&probed.tags);
            assert_eq!(probed.tags.isrc.as_deref(), Some("ESABC2100001"), "{name}");
            assert_eq!(probed.audio.codec, codec, "{name}");
            assert_eq!(probed.audio.sample_rate, Some(rate), "{name}");
            assert_about(probed.audio.duration_ms, 250, 30);
        }
    }

    #[test]
    fn wav_reads_riff_info_tags() {
        let probed = read("tagged.wav").unwrap();
        let tags = &probed.tags;
        assert_eq!(tags.title.as_deref(), Some("Canción de Prueba"));
        assert_eq!(tags.artist.as_deref(), Some("Ñandú Ensemble"));
        assert_eq!(tags.album.as_deref(), Some("Álbum Uno"));
        assert_eq!(tags.year, Some(2021));
        assert_eq!(probed.audio.codec, "pcm");
        assert_eq!(probed.audio.container, "wav");
        assert_eq!((probed.audio.bits_per_sample, probed.audio.channels), (Some(16), Some(1)));
    }

    #[test]
    fn aiff_gives_its_parameters_but_symphonia_reads_no_tags() {
        let probed = read("tagged.aiff").unwrap();
        assert_eq!(probed.tags, Tags::default());
        assert_eq!((probed.audio.codec.as_str(), probed.audio.container.as_str()), ("pcm", "aiff"));
        assert_eq!((probed.audio.sample_rate, probed.audio.bits_per_sample), (Some(8000), Some(16)));
        assert_about(probed.audio.duration_ms, 250, 5);
    }

    #[test]
    fn a_file_without_tags_has_empty_tags() {
        let probed = read("untagged.flac").unwrap();
        assert_eq!(probed.tags, Tags::default());
        assert!(probed.cover.is_none() && probed.lyrics.is_none());
        assert_eq!(probed.audio.codec, "flac");
    }

    #[test]
    fn broken_files_are_errors_not_panics() {
        let dir = std::env::temp_dir().join(format!("play-local-probe-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let garbage = dir.join("garbage.flac");
        std::fs::write(&garbage, b"this is not audio at all, just some text").unwrap();
        assert!(probe_file(&garbage, 40).is_err());
        let empty = dir.join("empty.mp3");
        std::fs::write(&empty, b"").unwrap();
        assert!(probe_file(&empty, 0).is_err());
        assert!(probe_file(&dir.join("missing.ogg"), 0).is_err());
        // A real file cut in half must not panic; whether it still reads is up to symphonia.
        let bytes = std::fs::read(fixture("tagged.flac")).unwrap();
        let cut = dir.join("cut.flac");
        std::fs::write(&cut, &bytes[..bytes.len() / 2]).unwrap();
        let _ = probe_file(&cut, (bytes.len() / 2) as u64);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extensions_are_matched_without_case() {
        assert!(is_audio_extension("FLAC"));
        assert!(is_audio_extension("m4a"));
        assert!(!is_audio_extension("txt"));
        assert!(!is_audio_extension("aac"));
    }
}
