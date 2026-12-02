//! The audio engine: streams a remote file in byte ranges (or opens a local one), decodes it and
//! plays it.
//!
//! It knows nothing about YouTube or any music service: it gets a URL, its request headers and
//! (optionally) its size, or the path of a file. The public API below is the contract the app
//! codes against; keep the names.
//!
//! # Formats
//!
//! Containers: MP4/M4A, FLAC, WAV, AIFF, CAF, Ogg and MP3 (with ID3v2 tags). Codecs: AAC, ALAC,
//! FLAC, MP3, Vorbis, PCM (integer and float, up to 32 bits) and ADPCM. **Not supported**: Opus
//! and WebM/Matroska (Symphonia 0.5 has no Opus decoder; WebM/Opus gets a clear error). Lossy
//! and lossless audio are decoded to `f32`: 24 and 32 bit sources keep all their precision.
//!
//! # How it works
//!
//! * A **fetch thread** downloads the file in 1 MiB ranges and keeps several megabytes ready ahead
//!   of the reader (enough for hi-res FLAC outside the LAN). Seeking jumps straight to the byte it
//!   needs. A server that ignores `Range` is read in order instead; see the `http` module. A local
//!   file needs no fetch thread: the decoder reads it directly.
//! * A **decoder thread** demuxes and decodes the file with Symphonia, resamples it when the file
//!   and the device disagree, and pushes the audio into a queue. With
//!   [`Player::set_native_sample_rate`] the engine first tries to run the device at the file's own
//!   rate, so nothing is resampled when the device allows it.
//! * The **device callback** takes the audio out of the queue, applies the volume with a short
//!   ramp so there are no clicks, and hands it to the sound card.
//!
//! * **Gapless**: with [`Player::preload_next`] (or `preload_next_file`) the engine decodes the
//!   start of the next track in a background thread while the current one plays; when the
//!   current one runs out, the preloaded audio is already queued and the clock, duration,
//!   format ([`Player::current_format`]) and gain flip to the new track with no `Ended` in
//!   between. The handover is announced through [`Player::take_track_change`], which the app
//!   polls next to [`Player::poll_events`]. A preload that fails to open is quietly dropped.
//! * **Crossfade**: with [`Player::set_crossfade`] the queued tail of the current track is mixed
//!   with the preloaded head (equal-power cosine curves) instead of spliced; the clock and the
//!   track change flip when the fade ends.
//! * **Speed**: with [`Player::set_speed`] (0.5..=2.0, varispeed by default, or pitch-preserving
//!   with [`Player::set_preserve_pitch`]) the tempo changes and the clock counts song time.
//!
//! * **Equalizer**: with [`Player::set_eq`] a ten-band graphic equalizer (peaking biquads in
//!   cascade, 31.5 Hz to 16 kHz) shapes the sound in the device callback, gliding towards new
//!   settings instead of clicking. [`EqSettings::preset`] offers the usual curves.
//! * **Silence skipping**: with [`Player::set_skip_silence`] long silences in the middle of a
//!   track (never the first 1.5 s nor the last 3 s) are shortened in the decoder: about 150 ms
//!   are kept with short fades and the rest is dropped. The clock jumps over the dropped audio,
//!   so it keeps counting song time (lyrics included) while the duration stays the full length.
//! * **Statistics**: [`Player::stats`] snapshots what is playing and how the engine is doing
//!   (format, device, buffer, underruns, estimated bitrate), without blocking the callback.
//!
//! None of the public methods block: the work happens on those threads and the results come back
//! as [`Event`]s.
//!
//! # When things go wrong
//!
//! * An error is reported as [`Event::Error`] **followed by** the [`Event::State`] it causes
//!   (`Idle`), in that order, so the app can tell why the state changed. The engine keeps the
//!   track: [`Player::play`] or [`Player::seek`] start it again from where it stopped (or from the
//!   requested position), and [`Player::resume_position`] says where that was.
//! * When the signed URL of the stream stops working (HTTP 401, 403 or 410) the error text is
//!   [`SOURCE_EXPIRED_MESSAGE`]; [`is_source_expired`] recognises it. The app can then resolve a
//!   new URL and call [`Player::load_at`] with [`Player::resume_position`].
//! * If the output device goes away (headphones unplugged) or the system default changes, the
//!   engine opens the new default device and carries on from the same position. With no device at
//!   all it reports an error and tries again every couple of seconds.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use cpal::traits::{DeviceTrait, HostTrait};

mod decode;
mod device;
mod dsp;
mod engine;
mod eq;
mod http;
mod position;
mod queue;
mod silence;
mod state;

/// The center of each equalizer band, in Hz (one octave apart).
pub use eq::BAND_FREQUENCIES as EQ_BAND_FREQUENCIES;

#[cfg(test)]
mod formats_tests;
#[cfg(test)]
mod testing;

use queue::Queue;

/// How long the engine waits for the first audio of a track before it gives up.
const LOAD_TIMEOUT: Duration = Duration::from_secs(15);

/// The text of the [`Event::Error`] sent when the URL of the stream is no longer valid (it
/// expired or was revoked). The app answers by asking for a fresh URL.
pub const SOURCE_EXPIRED_MESSAGE: &str =
    "el enlace de la canción expiró o ya no es válido (HTTP 401, 403 o 410)";

/// Whether an [`Event::Error`] message says the URL of the stream expired.
pub fn is_source_expired(message: &str) -> bool {
    message.contains(SOURCE_EXPIRED_MESSAGE)
}

/// What to play. Mirrors the fields of `play_ytmusic::Stream` that matter here.
#[derive(Clone, Debug)]
pub struct Source {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub content_length: Option<u64>,
    /// Extra gain in dB (volume normalization). 0 = none. The engine never amplifies: anything
    /// above `dsp::MAX_NORMALIZATION_GAIN_DB` (0 dB) is treated as 0 dB.
    pub gain_db: f32,
}

/// Extra settings for a track: its ReplayGain-style normalization. The default plays the track
/// as it is.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TrackOptions {
    /// Gain in dB (volume normalization). 0 = none. The engine never amplifies: anything above
    /// `dsp::MAX_NORMALIZATION_GAIN_DB` (0 dB) is treated as 0 dB.
    pub gain_db: f32,
    /// The highest sample of the track, 1.0 being full scale (the ReplayGain "peak" tag). With it
    /// the gain is never more than `1 / peak`, so a master that goes over full scale is turned
    /// down instead of clipping. `None` counts as 1.0.
    pub peak: Option<f32>,
}

/// What the engine keeps of the track that is loaded, so it can start it again (after it ended,
/// after an error, when the device changes).
#[derive(Clone, Debug)]
enum Track {
    Http { source: Source, peak: Option<f32> },
    File { path: PathBuf, options: TrackOptions },
}

/// A ten-band graphic equalizer setting: peaking bands in cascade, 31.5 Hz to 16 kHz (see
/// [`EQ_BAND_FREQUENCIES`]).
///
/// Applied in the device callback, so it follows device and rate changes on its own. New
/// settings glide in over about 25 ms: no clicks when toggling or moving sliders.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EqSettings {
    /// Whether the equalizer shapes the sound. Off passes the audio bit for bit.
    pub enabled: bool,
    /// Overall gain in dB (±12), applied with the bands.
    pub preamp_db: f32,
    /// Gain of each band in dB (±12), from 31.5 Hz to 16 kHz.
    pub bands: [f32; 10],
    /// When on, the peak of the equalized curve (plus preamp) is compensated, so a boost never
    /// pushes the audio into the limiter: what you hear is the curve, not clipping.
    pub auto_headroom: bool,
}

impl Default for EqSettings {
    fn default() -> Self {
        EqSettings { enabled: false, preamp_db: 0.0, bands: [0.0; 10], auto_headroom: true }
    }
}

/// The usual equalizer curves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EqPreset {
    /// Everything flat (still enabled, so the app can show it as on).
    Flat,
    /// Lows up.
    Bass,
    /// Highs up.
    Treble,
    /// Presence for speech and sung voice.
    Vocal,
    /// The smile of rock: lows and highs up, mids back.
    Rock,
    /// Lows and highs up with the upper mids held.
    Electronic,
    /// A gentle smile, restrained.
    Classical,
    /// A soft lift across the mids.
    Acoustic,
}

impl EqSettings {
    /// The settings of a preset (enabled, with headroom compensation). Gains in dB per band,
    /// from 31.5 Hz to 16 kHz:
    ///
    /// * Flat: everything 0.
    /// * Bass: `[5, 6, 5, 3, 1, 0, 0, 0, 0, 0]`.
    /// * Treble: `[0, 0, 0, 0, 0, 0, 2, 4, 5, 6]`.
    /// * Vocal: `[-2, -1, 0, 2, 4, 4, 3, 1, 0, -1]`.
    /// * Rock: `[5, 4, 3, 1, 0, 0, 2, 4, 5, 5]`.
    /// * Electronic: `[6, 5, 2, 0, 0, 0, 0, 2, 4, 6]`.
    /// * Classical: `[3, 2, 0, 0, 0, 0, 0, 1, 3, 4]`.
    /// * Acoustic: `[0, 1, 2, 3, 2, 2, 3, 2, 1, 0]`.
    pub fn preset(preset: EqPreset) -> Self {
        let bands = match preset {
            EqPreset::Flat => [0.0; 10],
            EqPreset::Bass => [5.0, 6.0, 5.0, 3.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            EqPreset::Treble => [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 2.0, 4.0, 5.0, 6.0],
            EqPreset::Vocal => [-2.0, -1.0, 0.0, 2.0, 4.0, 4.0, 3.0, 1.0, 0.0, -1.0],
            EqPreset::Rock => [5.0, 4.0, 3.0, 1.0, 0.0, 0.0, 2.0, 4.0, 5.0, 5.0],
            EqPreset::Electronic => [6.0, 5.0, 2.0, 0.0, 0.0, 0.0, 0.0, 2.0, 4.0, 6.0],
            EqPreset::Classical => [3.0, 2.0, 0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 3.0, 4.0],
            EqPreset::Acoustic => [0.0, 1.0, 2.0, 3.0, 2.0, 2.0, 3.0, 2.0, 1.0, 0.0],
        };
        EqSettings { enabled: true, preamp_db: 0.0, bands, auto_headroom: true }
    }

    /// Clamps the preamp and every band to ±12 dB and turns nonsense into silence-safe values.
    /// [`Player::set_eq`] stores the sanitized copy.
    pub fn sanitized(self) -> Self {
        let clean = |db: f32| {
            if db.is_nan() {
                0.0
            } else if db.is_infinite() {
                eq::MAX_DB.copysign(db)
            } else {
                db.clamp(-eq::MAX_DB, eq::MAX_DB)
            }
        };
        let mut bands = self.bands;
        for band in bands.iter_mut() {
            *band = clean(*band);
        }
        EqSettings {
            enabled: self.enabled,
            preamp_db: clean(self.preamp_db),
            bands,
            auto_headroom: self.auto_headroom,
        }
    }
}

/// Skipping long silences in the middle of a track.
///
/// The decoder watches the audio in ~10 ms windows and shortens a quiet run (RMS below
/// `threshold_db` for at least `min_ms`) that lies fully between the first 1.5 s and the last
/// 3 s of the song: about 150 ms are kept with 20 ms fades and the rest is dropped. The position
/// keeps counting song time (lyrics stay aligned) while the duration stays the full length.
/// Needs a known duration (most containers report it); without one everything passes through.
/// Takes effect from the next track (or seek): the running decoder keeps its setup.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SkipSilence {
    /// Whether silences are shortened. Off passes the audio untouched.
    pub enabled: bool,
    /// What counts as silence, in dB (-60..=-30). Quieter than this for `min_ms` is dropped.
    pub threshold_db: f32,
    /// How long the quiet must last to be shortened, in ms (200..=2000).
    pub min_ms: u32,
}

impl Default for SkipSilence {
    fn default() -> Self {
        SkipSilence { enabled: false, threshold_db: -50.0, min_ms: 500 }
    }
}

impl SkipSilence {
    /// Clamps the threshold to -60..=-30 dB and the length to 200..=2000 ms (nonsense becomes
    /// the defaults). [`Player::set_skip_silence`] stores the sanitized copy.
    pub fn sanitized(self) -> Self {
        let threshold_db = if !self.threshold_db.is_finite() {
            -50.0
        } else {
            self.threshold_db.clamp(-60.0, -30.0)
        };
        SkipSilence {
            enabled: self.enabled,
            threshold_db,
            min_ms: self.min_ms.clamp(200, 2000),
        }
    }
}

/// What the engine is doing, for the "stats for nerds" view. A cheap copy: [`Player::stats`]
/// never blocks the callback.
///
/// Some fields are estimates, marked below: the bitrate is bytes downloaded over song seconds
/// played (it wobbles after seeks and ignores preloaded bytes), the buffered-ahead time assumes
/// a constant bitrate, and the limiter flag only says the limiter bent a peak since the track
/// started. The output latency is `None`: cpal does not expose it.
#[derive(Clone, Debug, PartialEq)]
pub struct AudioStats {
    /// The codec as a person writes it ("FLAC", "AAC", ...). `None` before the first decode.
    pub codec: Option<String>,
    /// The container from the file extension ("flac", "m4a", ...). `None` when unknown.
    pub container: Option<String>,
    /// Sample rate of the file, in Hz.
    pub source_rate: Option<u32>,
    /// Bits per sample of the file. `None` for lossy codecs and silent containers.
    pub source_bits: Option<u32>,
    /// Channels of the file.
    pub source_channels: Option<u16>,
    /// Sample rate the output device runs at, in Hz.
    pub output_rate: u32,
    /// Channels the output device runs with.
    pub output_channels: u32,
    /// Whether the engine converts the sample rate (`source_rate != output_rate`).
    pub resampled: bool,
    /// The name of the output device in use, when known.
    pub device_name: Option<String>,
    /// Playback speed (1.0 is normal).
    pub speed: f32,
    /// Crossfade between preloaded tracks (zero = gapless only).
    pub crossfade: Duration,
    /// Whether the equalizer shapes the sound.
    pub eq_enabled: bool,
    /// The normalization gain of the track, in dB (never above 0).
    pub normalization_db: f32,
    /// Whether the soft limiter bent a peak since the track started.
    pub limiter_engaged: bool,
    /// Estimate: mean bitrate of a streamed track, in kbps. `None` for local files and before
    /// any audio played.
    pub bitrate_kbps: Option<f64>,
    /// Audio waiting in the output queue, in ms.
    pub queue_ms: u64,
    /// Estimate: download kept ahead of the reader, in ms of audio. `None` for local files and
    /// when the size or the length is unknown.
    pub buffered_ahead_ms: Option<u64>,
    /// How many times the callback could not fill the device buffer (the decoder starved).
    pub underruns: u64,
    /// How many times a download hiccup was retried.
    pub http_retries: u64,
    /// The output latency, in ms. Always `None`: cpal does not expose it.
    pub output_latency_ms: Option<u64>,
}

/// A preloaded track taking over: what the app reads with [`Player::take_track_change`].
///
/// The engine cannot add [`Event`] variants (the app matches them exhaustively), so the handover
/// travels here instead: when the current track ends (or its crossfade ends) the clock, the
/// position, the duration and [`Player::current_format`] become the new track's without a gap,
/// and one `TrackChange` with its `tag` waits in [`Player::take_track_change`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TrackChange {
    /// The `tag` the app gave to the `preload_next*` call.
    pub tag: u64,
    /// Where the clock is right after the switch: zero for a clean splice, the overlap length
    /// once a crossfade melted into the new track.
    pub position: Duration,
}

impl Track {
    fn gain_db(&self) -> f32 {
        match self {
            Track::Http { source, .. } => source.gain_db,
            Track::File { options, .. } => options.gain_db,
        }
    }

    fn peak(&self) -> Option<f32> {
        match self {
            Track::Http { peak, .. } => *peak,
            Track::File { options, .. } => options.peak,
        }
    }
}

impl From<Source> for Track {
    fn from(source: Source) -> Self {
        Track::Http { source, peak: None }
    }
}

/// What is really being played: what the file holds and what the device gets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlayedFormat {
    /// The codec as a person writes it: "FLAC", "ALAC", "AAC", "MP3", "Vorbis", "PCM", "ADPCM".
    pub codec: String,
    /// Sample rate of the file, in Hz.
    pub sample_rate: u32,
    /// Bits per sample of the file, when the format says (FLAC, ALAC, PCM). `None` for lossy
    /// codecs and when the container does not tell.
    pub bits_per_sample: Option<u32>,
    /// Channels of the file.
    pub channels: u16,
    /// Sample rate the output device runs at, in Hz.
    pub output_rate: u32,
    /// Whether the engine converts the sample rate (`sample_rate != output_rate`).
    pub resampled: bool,
}

impl PlayedFormat {
    /// Whether the codec keeps every bit of the source (FLAC, ALAC, PCM).
    pub fn is_lossless(&self) -> bool {
        matches!(self.codec.as_str(), "FLAC" | "ALAC" | "PCM")
    }
}

/// An audio output device the app can choose.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceInfo {
    /// What to give to [`Player::set_output_device`]. Treat it as opaque: today it is the name the
    /// system gives the device, so two devices with the same name cannot be told apart.
    pub id: String,
    /// The name to show.
    pub name: String,
    /// Whether it is the system default output.
    pub is_default: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Idle,
    Loading,
    Playing,
    Paused,
    /// The track played to the end.
    Ended,
}

/// What the engine reports. `Player::poll_events` drains them; the app polls on each frame.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    State(State),
    /// The total length, as soon as the decoder knows it.
    Duration(Duration),
    /// Something went wrong and playback stopped. The `State` change it causes comes right after
    /// it. See [`is_source_expired`] for the one failure the app can fix by itself.
    Error(String),
}

/// Handle to the engine. Its methods never block on the network or the device: the work runs on
/// the engine's own threads.
pub struct Player {
    shared: Arc<Shared>,
    commands: mpsc::Sender<Command>,
}

/// What the app asks the engine to do.
enum Command {
    /// A new track from the network, starting at the given position.
    Load(Source, Duration),
    /// A new track of any kind, starting at the given position.
    LoadTrack(Track, Duration),
    Play,
    Pause,
    Stop,
    Seek(Duration),
    /// Another output device (`None`: the system default).
    SetDevice(Option<String>),
    /// Decode the next track in the background (gapless handover with `tag`).
    Preload(Track, u64),
    /// Forget the preloaded track, if any.
    ClearPreload,
    /// Restart the current track where it is (a speed change): unlike `Seek` it does not cancel
    /// the preload nor suppress the next crossfade.
    ApplySpeed,
}

/// The most crossfade the app can ask for.
pub const MAX_CROSSFADE: Duration = Duration::from_secs(12);

/// Everything the engine's threads share.
struct Shared {
    /// The state the app sees.
    state: Mutex<State>,
    /// Events waiting for `poll_events`.
    events: Mutex<Vec<Event>>,
    /// Decoded audio waiting for the device.
    queue: Arc<Queue>,
    /// Where we are in the track.
    clock: Mutex<position::Clock>,
    /// The moment the clock counts from.
    clock_zero: Instant,
    /// The volume the app asked for, as f32 bits.
    volume: AtomicU32,
    /// The extra gain of the current track in dB, as f32 bits.
    gain_db: AtomicU32,
    /// The peak of the current track, as f32 bits. NaN when it is not known.
    peak: AtomicU32,
    /// Volume times normalization, as f32 bits. The callback ramps towards this.
    gain: AtomicU32,
    /// A seek the decoder still has to apply.
    seek: Mutex<Option<(u64, Duration)>>,
    /// Where the last error interrupted the track, for a later restart.
    resume_at: Mutex<Option<Duration>>,
    /// What the output stream said when it failed. The engine rebuilds the stream.
    device_error: Mutex<Option<String>>,
    /// Milliseconds since the engine started when the last data arrived.
    progress: AtomicU32,
    /// What the current track is, once its decoder knows.
    format: Mutex<Option<PlayedFormat>>,
    /// The number of the newest decoder. Only that one may publish the format or ask for a rate.
    decoder_generation: AtomicU64,
    /// A decoder asking for the device to run at this rate, with its generation.
    rate_request: Mutex<Option<(u64, u32)>>,
    /// Whether the engine should try the device at the rate of each track.
    native_rate: AtomicBool,
    /// Total length of the current track, once its decoder knows it.
    track_duration: Mutex<Option<Duration>>,
    /// Handovers waiting for `take_track_change`.
    track_changes: Mutex<std::collections::VecDeque<TrackChange>>,
    /// Playback speed (0.5..=2.0), as f32 bits. 1.0 is normal.
    speed: AtomicU32,
    /// Whether tempo changes keep the pitch (own overlap-add stretcher in `dsp`).
    preserve_pitch: AtomicBool,
    /// Crossfade between preloaded tracks, in milliseconds (0 = gapless only).
    crossfade_ms: AtomicU32,
    /// Whether the equalizer shapes the sound.
    eq_enabled: AtomicBool,
    /// The preamp of the equalizer, in dB, as f32 bits.
    eq_preamp: AtomicU32,
    /// The gain of each equalizer band, in dB, as f32 bits.
    eq_bands: [AtomicU32; 10],
    /// Whether the equalizer compensates its own positive peak.
    eq_auto_headroom: AtomicBool,
    /// Whether long silences are shortened.
    skip_enabled: AtomicBool,
    /// What counts as silence, in dB, as f32 bits.
    skip_threshold: AtomicU32,
    /// How long the quiet must last, in ms.
    skip_min_ms: AtomicU32,
    /// The container of the current track ("flac", "m4a", ...), when known.
    container: Mutex<Option<String>>,
    /// The name of the output device in use, when known.
    device_name: Mutex<Option<String>>,
    /// Channels the output device runs with.
    output_channels: AtomicU32,
    /// Sample rate the output device runs at, in Hz.
    output_rate: AtomicU32,
    /// Whether the current track streams over HTTP (local files have no download to meter).
    is_stream: AtomicBool,
    /// Bytes downloaded for the current track.
    downloaded_bytes: AtomicU64,
    /// Bytes of the streamed file, when known.
    source_bytes: AtomicU64,
    /// Bytes of download kept ahead of the reader.
    prefetch_bytes: AtomicU64,
    /// How many times the callback could not fill the device buffer.
    underruns: AtomicU64,
    /// How many times a download hiccup was retried.
    http_retries: AtomicU64,
    /// Whether the soft limiter bent a peak since the track started.
    limiter_engaged: AtomicBool,
    /// Whether audio is flowing (the first block arrived and nothing paused, stopped or failed
    /// since): the callback only counts an underrun while this holds.
    audible: AtomicBool,
    /// Milliseconds of song time skipped so far by silence skipping, ever increasing: the app
    /// diffs it per play, so what was heard counts even though the clock jumped over it.
    skipped_ms: AtomicU64,
    /// Milliseconds since the engine started when the queue was last reset (load, seek,
    /// handover): the callback ignores short takes before half a second after it.
    last_reset_ms: AtomicU64,
}

impl Shared {
    fn new(rate: f64) -> Self {
        Shared {
            state: Mutex::new(State::Idle),
            events: Mutex::new(Vec::new()),
            queue: Arc::new(Queue::new(rate as usize * 10)),
            clock: Mutex::new(position::Clock::new(rate)),
            clock_zero: Instant::now(),
            volume: AtomicU32::new(1.0f32.to_bits()),
            gain_db: AtomicU32::new(0.0f32.to_bits()),
            peak: AtomicU32::new(f32::NAN.to_bits()),
            gain: AtomicU32::new(1.0f32.to_bits()),
            seek: Mutex::new(None),
            resume_at: Mutex::new(None),
            device_error: Mutex::new(None),
            progress: AtomicU32::new(0),
            format: Mutex::new(None),
            decoder_generation: AtomicU64::new(0),
            rate_request: Mutex::new(None),
            native_rate: AtomicBool::new(false),
            track_duration: Mutex::new(None),
            track_changes: Mutex::new(std::collections::VecDeque::new()),
            speed: AtomicU32::new(1.0f32.to_bits()),
            preserve_pitch: AtomicBool::new(false),
            crossfade_ms: AtomicU32::new(0),
            eq_enabled: AtomicBool::new(false),
            eq_preamp: AtomicU32::new(0.0f32.to_bits()),
            eq_bands: std::array::from_fn(|_| AtomicU32::new(0.0f32.to_bits())),
            eq_auto_headroom: AtomicBool::new(true),
            skip_enabled: AtomicBool::new(false),
            skip_threshold: AtomicU32::new((-50.0f32).to_bits()),
            skip_min_ms: AtomicU32::new(500),
            container: Mutex::new(None),
            device_name: Mutex::new(None),
            output_channels: AtomicU32::new(2),
            output_rate: AtomicU32::new(rate as u32),
            is_stream: AtomicBool::new(false),
            downloaded_bytes: AtomicU64::new(0),
            source_bytes: AtomicU64::new(0),
            prefetch_bytes: AtomicU64::new(0),
            underruns: AtomicU64::new(0),
            http_retries: AtomicU64::new(0),
            limiter_engaged: AtomicBool::new(false),
            audible: AtomicBool::new(false),
            skipped_ms: AtomicU64::new(0),
            last_reset_ms: AtomicU64::new(0),
        }
    }

    /// The time the clock counts from.
    fn now(&self) -> Duration {
        self.clock_zero.elapsed()
    }

    /// The first audio of the track is here. Only moves the engine out of `Loading`: if the app
    /// paused it before the network caught up, the track stays paused.
    fn started_audio(&self) {
        let mut current = self.state.lock().unwrap_or_else(|err| err.into_inner());
        if *current != State::Loading {
            return;
        }
        self.audible.store(true, Ordering::Relaxed);
        let next = state::next(*current, state::Change::AudioStarted);
        *current = next;
        // The event goes out while the state is locked, so events and states keep their order.
        self.push_event(Event::State(next));
    }

    /// Notes that the track is coming along: the download or the decoding moved forward.
    fn note_progress(&self) {
        let millis = self.now().as_millis() as u32;
        self.progress.store(millis, Ordering::Relaxed);
    }

    /// How long ago the track last moved forward.
    fn since_progress(&self) -> Duration {
        let last = self.progress.load(Ordering::Relaxed);
        let now = self.now().as_millis() as u32;
        Duration::from_millis(now.wrapping_sub(last) as u64)
    }

    fn state(&self) -> State {
        *self.state.lock().unwrap_or_else(|err| err.into_inner())
    }

    /// Moves to `state` and tells the app about it.
    fn set_state(&self, state: State) {
        let mut current = self.state.lock().unwrap_or_else(|err| err.into_inner());
        if *current == state {
            return;
        }
        *current = state;
        self.push_event(Event::State(state));
    }

    fn push_event(&self, event: Event) {
        self.events.lock().unwrap_or_else(|err| err.into_inner()).push(event);
    }

    /// Like [`Shared::report_error`], for the decoder numbered `generation`. A decoder that was
    /// replaced (the user went to another song, or the engine stopped) can still fail while it
    /// winds down: cancelling its download reads as an error. That is not a failure of the song
    /// that plays now: stopping it, emptying its queue and having the app skip it was the bug of
    /// «changing songs cuts the new one». The stale failure is only logged.
    fn report_error_from(&self, generation: u64, message: String) {
        if self.decoder_generation.load(Ordering::SeqCst) != generation {
            log::debug!("motor de audio: se ignora el fallo de un decodificador reemplazado: {message}");
            return;
        }
        self.report_error(message);
    }

    /// Reports a failure and stops playing.
    ///
    /// The app gets `Event::Error` first and the `Event::State` it causes right after. Both are
    /// queued while the state is locked, so no other thread can slip an event in between.
    fn report_error(&self, message: String) {
        log::warn!("motor de audio: {message}");
        // Where the track was interrupted, so it can be started again from there.
        *self.resume_at.lock().unwrap_or_else(|err| err.into_inner()) = Some(self.position());
        // Whatever was decoded belongs to a track that will not play: drop it, and stop the
        // clock where it is. Otherwise the queue would keep sounding and then report `Ended`,
        // which the app would read as "the song is over" and start the next one.
        self.queue.reset();
        self.seek_clock(Duration::ZERO);
        self.set_clock_running(false);
        self.audible.store(false, Ordering::Relaxed);
        let mut current = self.state.lock().unwrap_or_else(|err| err.into_inner());
        self.push_event(Event::Error(message));
        let next = state::next(*current, state::Change::Failed);
        if *current != next {
            *current = next;
            self.push_event(Event::State(next));
        }
    }

    /// Where the last error interrupted the track.
    fn resume_at(&self) -> Option<Duration> {
        *self.resume_at.lock().unwrap_or_else(|err| err.into_inner())
    }

    fn clear_resume_at(&self) {
        *self.resume_at.lock().unwrap_or_else(|err| err.into_inner()) = None;
    }

    /// The output stream failed (the device was unplugged, say). Called from cpal's thread.
    fn device_failed(&self, message: String) {
        *self.device_error.lock().unwrap_or_else(|err| err.into_inner()) = Some(message);
    }

    fn take_device_error(&self) -> Option<String> {
        self.device_error.lock().unwrap_or_else(|err| err.into_inner()).take()
    }

    /// The output device runs at `rate` now: the queue and the clock follow it.
    fn set_rate(&self, rate: u32) {
        self.output_rate.store(rate, Ordering::Relaxed);
        self.queue.set_capacity(rate as usize * 10);
        let now = self.now();
        self.clock.lock().unwrap_or_else(|err| err.into_inner()).set_rate(rate as f64, now);
    }

    /// The output device runs with `channels` channels now.
    fn set_output_channels(&self, channels: usize) {
        self.output_channels.store(channels as u32, Ordering::Relaxed);
    }

    fn output_channels(&self) -> usize {
        self.output_channels.load(Ordering::Relaxed) as usize
    }

    /// The gain the callback should ramp towards.
    fn target_gain(&self) -> f32 {
        f32::from_bits(self.gain.load(Ordering::Relaxed))
    }

    fn set_volume(&self, volume: f32) {
        self.volume.store(volume.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
        self.refresh_gain();
    }

    /// The normalization of the track that is about to play.
    fn set_normalization(&self, gain_db: f32, peak: Option<f32>) {
        self.gain_db.store(gain_db.to_bits(), Ordering::Relaxed);
        self.peak.store(peak.unwrap_or(f32::NAN).to_bits(), Ordering::Relaxed);
        self.refresh_gain();
    }

    fn refresh_gain(&self) {
        let volume = f32::from_bits(self.volume.load(Ordering::Relaxed));
        let gain_db = f32::from_bits(self.gain_db.load(Ordering::Relaxed));
        let peak = f32::from_bits(self.peak.load(Ordering::Relaxed));
        let peak = (!peak.is_nan()).then_some(peak);
        let gain = volume * dsp::track_gain(gain_db, peak);
        self.gain.store(gain.to_bits(), Ordering::Relaxed);
    }

    /// A decoder is about to start: its number, which makes every older decoder stale.
    fn next_decoder_generation(&self) -> u64 {
        self.decoder_generation.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// The format of the track, from the decoder numbered `generation` (ignored if a newer
    /// decoder exists).
    fn set_format(&self, generation: u64, format: PlayedFormat) {
        let mut slot = self.format.lock().unwrap_or_else(|err| err.into_inner());
        if self.decoder_generation.load(Ordering::SeqCst) == generation {
            *slot = Some(format);
        }
    }

    /// Forgets the format and makes the decoders that exist stale: the track is gone.
    fn clear_format(&self) {
        let mut slot = self.format.lock().unwrap_or_else(|err| err.into_inner());
        self.decoder_generation.fetch_add(1, Ordering::SeqCst);
        *slot = None;
        *self.container.lock().unwrap_or_else(|err| err.into_inner()) = None;
    }

    fn format(&self) -> Option<PlayedFormat> {
        self.format.lock().unwrap_or_else(|err| err.into_inner()).clone()
    }

    /// The decoder numbered `generation` wants the device to run at `rate`.
    fn request_rate(&self, generation: u64, rate: u32) {
        let mut slot = self.rate_request.lock().unwrap_or_else(|err| err.into_inner());
        if self.decoder_generation.load(Ordering::SeqCst) == generation {
            *slot = Some((generation, rate));
        }
    }

    /// The rate a decoder asked for, if it is still the newest decoder.
    fn take_rate_request(&self) -> Option<u32> {
        let request = self.rate_request.lock().unwrap_or_else(|err| err.into_inner()).take();
        request
            .filter(|(generation, _)| self.decoder_generation.load(Ordering::SeqCst) == *generation)
            .map(|(_, rate)| rate)
    }

    fn native_rate(&self) -> bool {
        self.native_rate.load(Ordering::Relaxed)
    }

    /// The device took `frames` frames.
    fn render(&self, frames: u64) {
        let now = self.now();
        self.clock.lock().unwrap_or_else(|err| err.into_inner()).render(frames, now);
    }

    /// The app jumped to `to`.
    fn seek_clock(&self, to: Duration) {
        let now = self.now();
        self.clock.lock().unwrap_or_else(|err| err.into_inner()).seek(to, now);
    }

    fn set_clock_running(&self, running: bool) {
        let now = self.now();
        self.clock.lock().unwrap_or_else(|err| err.into_inner()).set_running(running, now);
    }

    fn position(&self) -> Duration {
        let now = self.now();
        self.clock.lock().unwrap_or_else(|err| err.into_inner()).position(now)
    }

    /// Throws away whatever is queued and starts a new epoch, stamping the moment: the
    /// callback only counts an underrun half a second after a reset (refills are normal).
    /// Returns the new epoch.
    fn reset_queue(&self) -> u64 {
        let epoch = self.queue.reset();
        self.last_reset_ms.store(self.now().as_millis() as u64, Ordering::Relaxed);
        epoch
    }

    /// Milliseconds since the engine started when the queue was last reset.
    fn last_reset_ms(&self) -> u64 {
        self.last_reset_ms.load(Ordering::Relaxed)
    }

    /// Asks the decoder to jump to `to`. The epoch tells it which jump this is.
    fn request_seek(&self, epoch: u64, to: Duration) {
        *self.seek.lock().unwrap_or_else(|err| err.into_inner()) = Some((epoch, to));
    }

    /// The jump the decoder has to apply, if any.
    fn take_seek(&self) -> Option<(u64, Duration)> {
        self.seek.lock().unwrap_or_else(|err| err.into_inner()).take()
    }

    /// The total length the decoder reported for the current track, if known.
    fn track_duration(&self) -> Option<Duration> {
        *self.track_duration.lock().unwrap_or_else(|err| err.into_inner())
    }

    /// Remembers the total length and tells the app about it.
    fn set_track_duration(&self, duration: Duration) {
        *self.track_duration.lock().unwrap_or_else(|err| err.into_inner()) = Some(duration);
        self.push_event(Event::Duration(duration));
    }

    fn clear_track_duration(&self) {
        *self.track_duration.lock().unwrap_or_else(|err| err.into_inner()) = None;
    }

    fn push_track_change(&self, change: TrackChange) {
        self.track_changes.lock().unwrap_or_else(|err| err.into_inner()).push_back(change);
    }

    fn take_track_change(&self) -> Option<TrackChange> {
        self.track_changes.lock().unwrap_or_else(|err| err.into_inner()).pop_front()
    }

    /// Forgets handovers waiting to be picked up: a new track (or no track) makes them stale.
    /// Only the app's tag filter saved it from applying one to the wrong song.
    fn clear_track_changes(&self) {
        self.track_changes.lock().unwrap_or_else(|err| err.into_inner()).clear();
    }

    /// Playback speed: 0.5..=2.0, 1.0 is normal. Out-of-range values are clamped.
    fn speed(&self) -> f32 {
        f32::from_bits(self.speed.load(Ordering::Relaxed))
    }

    /// Sets the playback speed and retunes the song clock from now on.
    fn set_speed(&self, speed: f32) {
        let speed = if speed.is_finite() { speed.clamp(0.5, 2.0) } else { 1.0 };
        self.speed.store(speed.to_bits(), Ordering::Relaxed);
        let now = self.now();
        self.clock.lock().unwrap_or_else(|err| err.into_inner()).set_speed(speed as f64, now);
    }

    fn preserve_pitch(&self) -> bool {
        self.preserve_pitch.load(Ordering::Relaxed)
    }

    fn set_preserve_pitch(&self, preserve: bool) {
        self.preserve_pitch.store(preserve, Ordering::Relaxed);
    }

    /// Crossfade between preloaded tracks (zero = gapless only, capped at 12 s).
    fn crossfade(&self) -> Duration {
        Duration::from_millis(self.crossfade_ms.load(Ordering::Relaxed) as u64)
    }

    fn set_crossfade(&self, crossfade: Duration) {
        let capped = crossfade.min(MAX_CROSSFADE);
        self.crossfade_ms.store(capped.as_millis() as u32, Ordering::Relaxed);
    }

    /// The equalizer the callback should apply. Plain values, no locks: the callback owns its
    /// processor and glides towards these.
    fn eq_snapshot(&self) -> eq::EqSnapshot {
        let mut bands = [0.0f32; 10];
        for (slot, band) in bands.iter_mut().zip(&self.eq_bands) {
            *slot = f32::from_bits(band.load(Ordering::Relaxed));
        }
        eq::EqSnapshot {
            enabled: self.eq_enabled.load(Ordering::Relaxed),
            preamp_db: f32::from_bits(self.eq_preamp.load(Ordering::Relaxed)),
            bands,
            auto_headroom: self.eq_auto_headroom.load(Ordering::Relaxed),
        }
    }

    fn set_eq(&self, eq: EqSettings) {
        let eq = eq.sanitized();
        for (band, &gain) in self.eq_bands.iter().zip(eq.bands.iter()) {
            band.store(gain.to_bits(), Ordering::Relaxed);
        }
        self.eq_preamp.store(eq.preamp_db.to_bits(), Ordering::Relaxed);
        self.eq_auto_headroom.store(eq.auto_headroom, Ordering::Relaxed);
        self.eq_enabled.store(eq.enabled, Ordering::Relaxed);
    }

    fn eq_settings(&self) -> EqSettings {
        let mut bands = [0.0f32; 10];
        for (slot, band) in bands.iter_mut().zip(&self.eq_bands) {
            *slot = f32::from_bits(band.load(Ordering::Relaxed));
        }
        EqSettings {
            enabled: self.eq_enabled.load(Ordering::Relaxed),
            preamp_db: f32::from_bits(self.eq_preamp.load(Ordering::Relaxed)),
            bands,
            auto_headroom: self.eq_auto_headroom.load(Ordering::Relaxed),
        }
    }

    /// What counts as skippable silence. Takes effect from the next decode run.
    fn set_skip_silence(&self, skip: SkipSilence) {
        let skip = skip.sanitized();
        self.skip_threshold.store(skip.threshold_db.to_bits(), Ordering::Relaxed);
        self.skip_min_ms.store(skip.min_ms, Ordering::Relaxed);
        self.skip_enabled.store(skip.enabled, Ordering::Relaxed);
    }

    fn skip_silence(&self) -> SkipSilence {
        SkipSilence {
            enabled: self.skip_enabled.load(Ordering::Relaxed),
            threshold_db: f32::from_bits(self.skip_threshold.load(Ordering::Relaxed)),
            min_ms: self.skip_min_ms.load(Ordering::Relaxed),
        }
    }

    /// The container of the track the decoder numbered `generation` opened (ignored if a newer
    /// decoder exists).
    fn set_container(&self, generation: u64, container: Option<String>) {
        let mut slot = self.container.lock().unwrap_or_else(|err| err.into_inner());
        if self.decoder_generation.load(Ordering::SeqCst) == generation {
            *slot = container;
        }
    }

    fn container(&self) -> Option<String> {
        self.container.lock().unwrap_or_else(|err| err.into_inner()).clone()
    }

    fn set_device_name(&self, name: Option<String>) {
        *self.device_name.lock().unwrap_or_else(|err| err.into_inner()) = name;
    }

    fn device_name(&self) -> Option<String> {
        self.device_name.lock().unwrap_or_else(|err| err.into_inner()).clone()
    }

    /// Forgets the per-track meters: a new track starts counting from zero.
    fn reset_track_meters(&self) {
        self.downloaded_bytes.store(0, Ordering::Relaxed);
        self.source_bytes.store(0, Ordering::Relaxed);
        self.prefetch_bytes.store(0, Ordering::Relaxed);
        self.limiter_engaged.store(false, Ordering::Relaxed);
    }

    fn add_downloaded(&self, bytes: u64) {
        self.downloaded_bytes.fetch_add(bytes, Ordering::Relaxed);
    }

    fn set_source_size(&self, bytes: u64) {
        self.source_bytes.store(bytes, Ordering::Relaxed);
    }

    fn set_prefetch_bytes(&self, bytes: u64) {
        self.prefetch_bytes.store(bytes, Ordering::Relaxed);
    }

    /// The callback starved: the queue had less than the device asked for while audio flows.
    /// Only the callback calls this; it is one atomic add, no locks.
    fn note_underrun(&self) {
        self.underruns.fetch_add(1, Ordering::Relaxed);
    }

    fn add_http_retries(&self, retries: u64) {
        if retries > 0 {
            self.http_retries.fetch_add(retries, Ordering::Relaxed);
        }
    }

    /// The soft limiter bent a peak. Only the callback calls this.
    fn note_limiter(&self) {
        self.limiter_engaged.store(true, Ordering::Relaxed);
    }

    fn set_audible(&self, audible: bool) {
        self.audible.store(audible, Ordering::Relaxed);
    }

    fn audible(&self) -> bool {
        self.audible.load(Ordering::Relaxed)
    }

    /// Jumps the clock forward by `skip` (skipped silence starts playing): the position keeps
    /// counting song time while the duration stays the full length. Every skipped stretch is
    /// also added to the monotonic counter the app diffs per play (see [`Shared::skipped_secs`]).
    fn advance_clock(&self, skip: Duration) {
        if skip.is_zero() {
            return;
        }
        self.skipped_ms.fetch_add(skip.as_millis() as u64, Ordering::Relaxed);
        let now = self.now();
        self.clock.lock().unwrap_or_else(|err| err.into_inner()).advance(skip, now);
    }

    /// Song time skipped so far by silence skipping, ever increasing. The app snapshots it when
    /// a play starts and adds the delta while the song sounds, so skipped silence counts as heard
    /// instead of looking like a seek. Monotonic on purpose: plays come and go, the counter does
    /// not need a reset.
    fn skipped_secs(&self) -> Duration {
        Duration::from_millis(self.skipped_ms.load(Ordering::Relaxed))
    }

    fn set_is_stream(&self, is_stream: bool) {
        self.is_stream.store(is_stream, Ordering::Relaxed);
    }

    /// What the engine is doing. A cheap copy; `stats` may lock (only the callback may not).
    fn stats(&self) -> AudioStats {
        let format = self.format();
        let duration = self.track_duration();
        let position = self.position();
        let output_rate = self.output_rate.load(Ordering::Relaxed);
        let queue_frames = self.queue.buffered_frames();
        let is_stream = self.is_stream.load(Ordering::Relaxed);
        let downloaded = self.downloaded_bytes.load(Ordering::Relaxed);
        let source_bytes = self.source_bytes.load(Ordering::Relaxed);
        let prefetch = self.prefetch_bytes.load(Ordering::Relaxed);
        // Bytes over song seconds played. Seeks restart the position but not the counter, so
        // treat it as the rough estimate it is.
        let bitrate_kbps = if is_stream && downloaded > 0 && position > Duration::from_millis(500) {
            Some(8.0 * downloaded as f64 / position.as_secs_f64() / 1000.0)
        } else {
            None
        };
        // Ahead bytes over the nominal bitrate (the whole file over its length).
        let buffered_ahead_ms = if is_stream
            && source_bytes > 0
            && let Some(total) = duration
            && !total.is_zero()
        {
            Some(prefetch * total.as_millis() as u64 / source_bytes)
        } else {
            None
        };
        AudioStats {
            codec: format.as_ref().map(|format| format.codec.clone()),
            container: self.container(),
            source_rate: format.as_ref().map(|format| format.sample_rate),
            source_bits: format.as_ref().and_then(|format| format.bits_per_sample),
            source_channels: format.as_ref().map(|format| format.channels),
            output_rate,
            output_channels: self.output_channels() as u32,
            resampled: format.as_ref().is_some_and(|format| format.resampled),
            device_name: self.device_name(),
            speed: self.speed(),
            crossfade: self.crossfade(),
            eq_enabled: self.eq_enabled.load(Ordering::Relaxed),
            normalization_db: f32::from_bits(self.gain_db.load(Ordering::Relaxed)),
            limiter_engaged: self.limiter_engaged.load(Ordering::Relaxed),
            bitrate_kbps,
            queue_ms: queue_frames * 1000 / output_rate.max(1) as u64,
            buffered_ahead_ms,
            underruns: self.underruns.load(Ordering::Relaxed),
            http_retries: self.http_retries.load(Ordering::Relaxed),
            output_latency_ms: None,
        }
    }
}

impl Player {
    /// Opens the default output device.
    pub fn new() -> Result<Self> {
        let host = cpal::default_host();
        let device = host.default_output_device().context("no hay un dispositivo de salida de audio")?;
        let config = device::pick_config(&device)?;
        let format = engine::Format { rate: config.sample_rate().0, channels: config.channels() as usize };

        let shared = Arc::new(Shared::new(format.rate as f64));
        shared.set_output_channels(format.channels);
        shared.set_device_name(device.name().ok());
        let (commands, receiver) = mpsc::channel();
        let engine_shared = Arc::clone(&shared);

        std::thread::Builder::new()
            .name("atic-audio-engine".into())
            .spawn(move || {
                // The stream lives on this thread: some platforms do not let it move.
                let (output, failure) = device::DeviceOutput::open(device, config, Arc::clone(&engine_shared));
                let engine = engine::Engine::new(engine_shared, output, format, failure);
                engine::run(engine, receiver);
            })
            .context("no se pudo iniciar el motor de audio")?;

        Ok(Player { shared, commands })
    }

    /// Stops what is playing and starts `source`.
    pub fn load(&self, source: Source) {
        self.load_at(source, Duration::ZERO);
    }

    /// Like [`Player::load`], but starts `start` into the track. It is how the app carries on
    /// after an expired URL: ask for a new one, then load it at [`Player::resume_position`].
    pub fn load_at(&self, source: Source, start: Duration) {
        let _ = self.commands.send(Command::Load(source, start));
    }

    /// Like [`Player::load_at`], with the `peak` of the track (see [`TrackOptions::peak`]): it
    /// limits the normalization gain so the loudest sample does not go over full scale.
    pub fn load_at_with_peak(&self, source: Source, start: Duration, peak: Option<f32>) {
        let _ = self.commands.send(Command::LoadTrack(Track::Http { source, peak }, start));
    }

    /// Stops what is playing and starts the audio file at `path` (any format listed in the
    /// crate docs). The file is read directly: seeking is instant and the length is known.
    ///
    /// A missing or unreadable file is reported as an [`Event::Error`], like any other failure.
    pub fn load_file(&self, path: impl Into<PathBuf>, options: TrackOptions) {
        self.load_file_at(path, Duration::ZERO, options);
    }

    /// Like [`Player::load_file`], but starts `start` into the track.
    pub fn load_file_at(&self, path: impl Into<PathBuf>, start: Duration, options: TrackOptions) {
        let track = Track::File { path: path.into(), options };
        let _ = self.commands.send(Command::LoadTrack(track, start));
    }

    pub fn play(&self) {
        let _ = self.commands.send(Command::Play);
    }

    pub fn pause(&self) {
        let _ = self.commands.send(Command::Pause);
    }

    pub fn stop(&self) {
        let _ = self.commands.send(Command::Stop);
    }

    pub fn seek(&self, position: Duration) {
        let _ = self.commands.send(Command::Seek(position));
    }

    /// What is being played: the codec, the file's sample rate and bit depth, and the rate the
    /// device runs at. It is there as soon as the decoder has read the start of the file (before
    /// the first sound) and stays until the next `load` or `stop`; `None` before that. The format
    /// of a track that failed to start is not available.
    pub fn current_format(&self) -> Option<PlayedFormat> {
        self.shared.format()
    }

    /// The audio output devices of the system. It asks the system every time, so it can be called
    /// when the user opens a device picker.
    pub fn output_devices() -> Vec<DeviceInfo> {
        device::list_output_devices()
    }

    /// Plays on the device with this `id` (from [`Player::output_devices`]), or on the system
    /// default with `None`. What is playing carries on from the same position, and the choice
    /// stays for the next tracks. If the chosen device is gone the engine uses the default one
    /// meanwhile and goes back to the chosen one when it returns.
    pub fn set_output_device(&self, id: Option<String>) {
        let _ = self.commands.send(Command::SetDevice(id));
    }

    /// When on, the engine tries to run the output device at the sample rate of each track
    /// (when the device offers that rate) so the audio is not resampled; the rate of the device
    /// changes between tracks of different rates. If the device cannot do it, the track is
    /// resampled as usual. Off by default; it takes effect from the next track (or seek restart).
    pub fn set_native_sample_rate(&self, enabled: bool) {
        self.shared.native_rate.store(enabled, Ordering::Relaxed);
    }

    /// Decodes `source` in the background while the current track plays: when the current track
    /// ends, the preloaded one takes over with no gap (no `Ended` in between, no device restart,
    /// the queue keeps what it holds) and one [`TrackChange`] with `tag` waits in
    /// [`Player::take_track_change`].
    ///
    /// Call it once the current track starts (right after `load*`), with the song that comes
    /// next in the queue. Calling it again replaces the pending track. A preload that fails to
    /// open is quietly dropped: the current track then ends normally. `Load*`, `Stop` and `Seek`
    /// cancel the pending track; a manual `Load` cuts cleanly (no crossfade into it).
    pub fn preload_next(&self, source: Source, tag: u64) {
        self.preload_next_with_peak(source, tag, None);
    }

    /// Like [`Player::preload_next`], with the `peak` of the next track (see
    /// [`TrackOptions::peak`]): it limits the normalization gain so its loudest sample does not
    /// go over full scale. The gain changes at the splice point (with the usual short ramp, so
    /// there is no click); during a crossfade the old gain holds until the fade ends.
    pub fn preload_next_with_peak(&self, source: Source, tag: u64, peak: Option<f32>) {
        let _ = self.commands.send(Command::Preload(Track::Http { source, peak }, tag));
    }

    /// Like [`Player::preload_next`], for a local file. The file is probed and its start decoded
    /// ahead; a missing file is dropped like any preload that fails to open.
    pub fn preload_next_file(&self, path: impl Into<PathBuf>, options: TrackOptions, tag: u64) {
        let track = Track::File { path: path.into(), options };
        let _ = self.commands.send(Command::Preload(track, tag));
    }

    /// Forgets the preloaded track, if any. The current track plays on to a normal end.
    pub fn clear_preload(&self) {
        let _ = self.commands.send(Command::ClearPreload);
    }

    /// The handover of a preloaded track, if one happened since the last call. The app should
    /// poll it on each frame (next to [`Player::poll_events`]) and move its queue, artwork and
    /// lyrics to the next song. The position, duration and [`Player::current_format`] already
    /// belong to the new track; `TrackChange::position` says where its clock is (zero for a
    /// clean splice, the overlap length after a crossfade).
    pub fn take_track_change(&self) -> Option<TrackChange> {
        self.shared.take_track_change()
    }

    /// Total length of the current track, once its decoder knows it (same value as the last
    /// `Event::Duration`). Needed to know when a crossfade starts; `None` before that.
    pub fn current_duration(&self) -> Option<Duration> {
        self.shared.track_duration()
    }

    /// Melts the end of the current track into the start of the preloaded one with equal-power
    /// (cosine) curves. `0` (the default) means gapless only; the maximum is 12 s.
    ///
    /// Policy: with a preloaded track and a known duration, the fade starts that long before the
    /// end of the current track; the queued tail is mixed with the preloaded head and the queue
    /// receives the mix. The clock and [`Player::take_track_change`] still flip at the end of
    /// the fade (the new track then reads the overlap length), and the total wall time is the
    /// sum minus the overlap. No crossfade without a preload, without a known duration, after a
    /// manual seek/`Load` (that jump cuts cleanly), while paused mid-fade the mix waits, or at a
    /// speed other than 1.0 (then the handover stays gapless).
    pub fn set_crossfade(&self, crossfade: Duration) {
        self.shared.set_crossfade(crossfade);
    }

    /// The crossfade between preloaded tracks (zero = gapless only).
    pub fn crossfade(&self) -> Duration {
        self.shared.crossfade()
    }

    /// Playback speed, 0.5..=2.0 (1.0 is normal). Out-of-range values are clamped.
    ///
    /// This is varispeed by default: the pitch follows the tempo (like tape). With
    /// [`Player::set_preserve_pitch`] the tempo changes at the same pitch instead, through an
    /// overlap-add stretcher of ours (no new dependencies). The position counts song time, so at
    /// 1.5x it moves a second and a half per wall second; the duration does not change. A speed
    /// change restarts the current track at the same song position (a clean cut, no crossfade);
    /// with a speed other than 1.0 crossfades are skipped (gapless handovers stay).
    pub fn set_speed(&self, speed: f32) {
        self.shared.set_speed(speed);
        let _ = self.commands.send(Command::ApplySpeed);
    }

    /// The playback speed (1.0 is normal).
    pub fn speed(&self) -> f32 {
        self.shared.speed()
    }

    /// Whether speed changes keep the pitch (default off = varispeed). Takes effect like
    /// [`Player::set_speed`]: the current track restarts at the same song position.
    pub fn set_preserve_pitch(&self, preserve: bool) {
        self.shared.set_preserve_pitch(preserve);
        let _ = self.commands.send(Command::ApplySpeed);
    }

    /// Whether tempo changes keep the pitch.
    pub fn preserve_pitch(&self) -> bool {
        self.shared.preserve_pitch()
    }

    /// A ten-band graphic equalizer (peaking bands, 31.5 Hz to 16 kHz). The callback applies it,
    /// gliding towards new settings over about 25 ms, so toggling or moving sliders never
    /// clicks. Off passes the audio bit for bit. Persist the settings in the app and restore
    /// them with this on every start (and keep them across tracks: they belong to the output,
    /// not to the song). The device or rate may change underneath: the engine retunes the
    /// filters on its own.
    pub fn set_eq(&self, eq: EqSettings) {
        self.shared.set_eq(eq);
    }

    /// The equalizer settings (what [`Player::set_eq`] stored, sanitized).
    pub fn eq_settings(&self) -> EqSettings {
        self.shared.eq_settings()
    }

    /// Shortens long silences in the middle of a track, from the next decode run on (the next
    /// track, a seek or a speed change): the running decoder keeps its setup. The position keeps
    /// counting song time over the dropped audio, so the app needs no clock of its own and the
    /// duration (and the lyrics) stay on the song.
    pub fn set_skip_silence(&self, skip: SkipSilence) {
        self.shared.set_skip_silence(skip);
    }

    /// The silence skipping (what [`Player::set_skip_silence`] stored, sanitized).
    pub fn skip_silence(&self) -> SkipSilence {
        self.shared.skip_silence()
    }

    /// What the engine is doing (see [`AudioStats`]). A cheap copy; some fields are documented
    /// estimates. Poll it with the frame, next to [`Player::poll_events`].
    pub fn stats(&self) -> AudioStats {
        self.shared.stats()
    }

    /// 0.0 ..= 1.0.
    pub fn set_volume(&self, volume: f32) {
        self.shared.set_volume(volume);
    }

    /// Song time skipped so far by silence skipping, ever increasing (see
    /// [`Shared::skipped_secs`]). The app diffs it per play.
    pub fn skipped_secs(&self) -> Duration {
        self.shared.skipped_secs()
    }

    /// Current position, interpolated so it moves smoothly between audio callbacks.
    pub fn position(&self) -> Duration {
        self.shared.position()
    }

    pub fn state(&self) -> State {
        self.shared.state()
    }

    /// Where the last error interrupted the track (the position is reset to zero when it
    /// happens). `None` when nothing failed since the last `load` or `stop`.
    pub fn resume_position(&self) -> Option<Duration> {
        self.shared.resume_at()
    }

    pub fn poll_events(&self) -> Vec<Event> {
        let mut events = self.shared.events.lock().unwrap_or_else(|err| err.into_inner());
        std::mem::take(&mut *events)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Silence (loading, or a stalled track) must not move the position: it would run ahead of
    /// the sound and the lyrics and the bar would follow the wrong place.
    #[test]
    fn silence_does_not_move_the_clock() {
        let shared = Shared::new(48_000.0);
        shared.set_clock_running(true);
        let mut last = Duration::ZERO;
        for step in 0..200u64 {
            let now = Duration::from_millis(step * 10);
            shared.clock.lock().unwrap().render(0, now);
            let position = shared.clock.lock().unwrap().position(now);
            assert!(position < Duration::from_millis(5), "{position:?}");
            assert!(position >= last);
            last = position;
        }
    }

    #[test]
    fn an_error_empties_the_queue_and_stops_the_clock() {
        let shared = Shared::new(48_000.0);
        shared.set_state(State::Loading);
        shared.report_error("boom".into());
        assert_eq!(shared.state(), State::Idle);
        // Nothing already decoded may play on; the queue is empty (its `drained` flag is only
        // for a decoder that finished, and this one failed).
        assert_eq!(shared.queue.take(1024).1, 0);
    }

    #[test]
    fn pausing_before_the_first_audio_keeps_it_paused() {
        let shared = Shared::new(48_000.0);
        shared.set_state(State::Loading);
        shared.set_state(state::next(State::Loading, state::Change::Pause));
        shared.started_audio();
        assert_eq!(shared.state(), State::Paused);
    }

    /// The engine has to know when the track stops moving forward, to give up on it.
    #[test]
    fn the_engine_sees_the_track_moving_forward() {
        let shared = Shared::new(44_100.0);
        shared.note_progress();

        std::thread::sleep(Duration::from_millis(30));
        assert!(shared.since_progress() >= Duration::from_millis(30));

        shared.note_progress();
        assert!(shared.since_progress() < Duration::from_millis(30));
    }

    fn format_of(rate: u32) -> PlayedFormat {
        PlayedFormat {
            codec: "FLAC".into(),
            sample_rate: rate,
            bits_per_sample: Some(24),
            channels: 2,
            output_rate: rate,
            resampled: false,
        }
    }

    /// A decoder that was replaced fails when its download is cancelled: that must not stop the
    /// song that plays now.
    #[test]
    fn a_stale_decoder_cannot_fail_the_track_that_plays_now() {
        let shared = Shared::new(48_000.0);
        let old = shared.next_decoder_generation();
        let new = shared.next_decoder_generation();

        shared.report_error_from(old, "descarga cancelada".into());
        assert!(shared.events.lock().unwrap().is_empty(), "a stale failure sends no event");

        shared.report_error_from(new, "el servidor cortó".into());
        let events = shared.events.lock().unwrap();
        assert!(matches!(events.first(), Some(Event::Error(message)) if message == "el servidor cortó"));
    }

    /// Only the newest decoder may say what the track is or ask for a rate: a decoder that was
    /// replaced can still be running for a moment.
    #[test]
    fn a_stale_decoder_cannot_publish_a_format_or_ask_for_a_rate() {
        let shared = Shared::new(48_000.0);
        let old = shared.next_decoder_generation();
        let new = shared.next_decoder_generation();

        shared.set_format(old, format_of(44_100));
        assert_eq!(shared.format(), None);
        shared.request_rate(old, 44_100);
        assert_eq!(shared.take_rate_request(), None);

        shared.set_format(new, format_of(96_000));
        assert_eq!(shared.format().map(|format| format.sample_rate), Some(96_000));
        shared.request_rate(new, 96_000);
        assert_eq!(shared.take_rate_request(), Some(96_000));
        // A request is taken once.
        assert_eq!(shared.take_rate_request(), None);
    }

    #[test]
    fn clearing_the_format_silences_the_decoders_that_exist() {
        let shared = Shared::new(48_000.0);
        let generation = shared.next_decoder_generation();
        shared.set_format(generation, format_of(96_000));
        shared.clear_format();
        assert_eq!(shared.format(), None);
        // The decoder of the track that is gone cannot bring it back, nor ask for a rate.
        shared.set_format(generation, format_of(96_000));
        shared.request_rate(generation, 96_000);
        assert_eq!(shared.format(), None);
        assert_eq!(shared.take_rate_request(), None);
    }

    #[test]
    fn a_request_that_a_newer_decoder_outdated_is_dropped() {
        let shared = Shared::new(48_000.0);
        let generation = shared.next_decoder_generation();
        shared.request_rate(generation, 96_000);
        let _newer = shared.next_decoder_generation();
        assert_eq!(shared.take_rate_request(), None);
    }

    #[test]
    fn the_peak_of_a_track_limits_the_gain_the_device_applies() {
        let shared = Shared::new(48_000.0);
        shared.set_normalization(0.0, Some(2.0));
        assert!((shared.target_gain() - 0.5).abs() < 1e-6);
        shared.set_volume(0.5);
        assert!((shared.target_gain() - 0.25).abs() < 1e-6);
        shared.set_normalization(-6.0, None);
        assert!((shared.target_gain() - 0.5 * 0.501_187).abs() < 1e-5);
    }

    #[test]
    fn played_format_knows_what_is_lossless() {
        let mut format = format_of(96_000);
        assert!(format.is_lossless());
        format.codec = "AAC".into();
        assert!(!format.is_lossless());
        format.codec = "PCM".into();
        assert!(format.is_lossless());
    }

    #[test]
    fn eq_presets_are_enabled_sane_and_bounded() {
        for preset in [
            EqPreset::Flat,
            EqPreset::Bass,
            EqPreset::Treble,
            EqPreset::Vocal,
            EqPreset::Rock,
            EqPreset::Electronic,
            EqPreset::Classical,
            EqPreset::Acoustic,
        ] {
            let eq = EqSettings::preset(preset);
            assert!(eq.enabled, "{preset:?}");
            assert_eq!(eq.sanitized(), eq, "{preset:?}: a preset must already be sane");
            assert!(eq.bands.iter().all(|gain| gain.abs() <= 12.0), "{preset:?}");
        }
        assert_eq!(EqSettings::preset(EqPreset::Flat).bands, [0.0; 10]);
        assert_eq!(EqSettings::default(), EqSettings {
            enabled: false,
            preamp_db: 0.0,
            bands: [0.0; 10],
            auto_headroom: true,
        });
        // Nonsense is sanitized, and `set_eq` stores the sanitized copy.
        let shared = Shared::new(48_000.0);
        shared.set_eq(EqSettings {
            enabled: true,
            preamp_db: f32::INFINITY,
            bands: [100.0, -100.0, f32::NAN, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
            auto_headroom: true,
        });
        let stored = shared.eq_settings();
        assert_eq!(stored.preamp_db, 12.0);
        assert_eq!(stored.bands[0], 12.0);
        assert_eq!(stored.bands[1], -12.0);
        assert_eq!(stored.bands[2], 0.0);
        // The band centers are the octave series from 31.5 Hz to 16 kHz.
        assert_eq!(EQ_BAND_FREQUENCIES.len(), 10);
        assert!((EQ_BAND_FREQUENCIES[0] - 31.5).abs() < 0.01);
        assert!((EQ_BAND_FREQUENCIES[9] - 16_000.0).abs() < 0.01);
    }

    #[test]
    fn skip_silence_settings_are_sanitized() {
        assert_eq!(SkipSilence::default(), SkipSilence { enabled: false, threshold_db: -50.0, min_ms: 500 });
        assert_eq!(
            SkipSilence { enabled: true, threshold_db: -10.0, min_ms: 10 }.sanitized(),
            SkipSilence { enabled: true, threshold_db: -30.0, min_ms: 200 }
        );
        assert_eq!(
            SkipSilence { enabled: true, threshold_db: -90.0, min_ms: 99_999 }.sanitized(),
            SkipSilence { enabled: true, threshold_db: -60.0, min_ms: 2000 }
        );
        assert_eq!(
            SkipSilence { enabled: true, threshold_db: f32::NAN, min_ms: 500 }.sanitized().threshold_db,
            -50.0
        );
        let shared = Shared::new(48_000.0);
        shared.set_skip_silence(SkipSilence { enabled: true, threshold_db: -10.0, min_ms: 10 });
        assert_eq!(shared.skip_silence().threshold_db, -30.0);
        assert_eq!(shared.skip_silence().min_ms, 200);
    }

    #[test]
    fn skipped_silence_moves_the_clock_but_not_the_duration() {
        let shared = Shared::new(48_000.0);
        shared.set_clock_running(true);
        shared.render(48_000);
        shared.advance_clock(Duration::from_secs(2));
        // One second of audio plus two skipped: the lyrics stay on the song.
        let position = shared.position().as_secs_f64();
        assert!((position - 3.0).abs() < 0.05, "{position}");
    }

    #[test]
    fn skipped_silence_is_counted_for_the_listeners() {
        let shared = Shared::new(48_000.0);
        assert_eq!(shared.skipped_secs(), Duration::ZERO);
        shared.set_clock_running(true);
        shared.render(48_000);
        shared.advance_clock(Duration::from_secs(2));
        shared.advance_clock(Duration::from_millis(500));
        assert_eq!(shared.skipped_secs(), Duration::from_millis(2500));
        // A zero skip counts nothing and never moves anything.
        shared.advance_clock(Duration::ZERO);
        assert_eq!(shared.skipped_secs(), Duration::from_millis(2500));
    }

    #[test]
    fn stats_snapshot_reports_the_engine() {
        let shared = Arc::new(Shared::new(48_000.0));
        shared.set_output_channels(2);
        shared.set_device_name(Some("altavoces".into()));
        shared.set_is_stream(true);
        shared.set_speed(1.5);
        shared.set_crossfade(Duration::from_secs(2));
        shared.set_eq(EqSettings { enabled: true, ..EqSettings::default() });
        shared.set_normalization(-3.0, None);
        let generation = shared.next_decoder_generation();
        shared.set_container(generation, Some("FLAC".into()));
        shared.set_format(
            generation,
            PlayedFormat {
                codec: "FLAC".into(),
                sample_rate: 96_000,
                bits_per_sample: Some(24),
                channels: 2,
                output_rate: 48_000,
                resampled: true,
            },
        );
        shared.set_track_duration(Duration::from_secs(200));
        // Two song seconds playing (at 1.5x the clock counts song time).
        shared.set_clock_running(true);
        shared.render(64_000);
        // 64 kbit of download for 2 s of song: 256 kbps.
        shared.add_downloaded(64_000);
        shared.set_source_size(4_000_000);
        shared.set_prefetch_bytes(400_000);
        shared.add_http_retries(3);
        shared.note_underrun();
        shared.note_underrun();
        shared.note_limiter();
        // A block of audio waiting in the queue: 48 000 frames = 1 s at 48 kHz.
        let epoch = shared.queue.reset();
        assert!(shared.queue.push(
            epoch,
            crate::queue::Block {
                samples: vec![0.0; 48_000 * 2],
                frames: 48_000,
                channels: 2,
                skip: Duration::ZERO,
            }
        ));

        let stats = shared.stats();
        assert_eq!(stats.codec.as_deref(), Some("FLAC"));
        assert_eq!(stats.container.as_deref(), Some("FLAC"));
        assert_eq!(stats.source_rate, Some(96_000));
        assert_eq!(stats.source_bits, Some(24));
        assert_eq!(stats.source_channels, Some(2));
        assert_eq!(stats.output_rate, 48_000);
        assert_eq!(stats.output_channels, 2);
        assert!(stats.resampled);
        assert_eq!(stats.device_name.as_deref(), Some("altavoces"));
        assert_eq!(stats.speed, 1.5);
        assert_eq!(stats.crossfade, Duration::from_secs(2));
        assert!(stats.eq_enabled);
        assert!((stats.normalization_db - -3.0).abs() < 1e-6);
        assert!(stats.limiter_engaged);
        assert!(stats.bitrate_kbps.is_some_and(|kbps| (kbps - 256.0).abs() < 1.0), "{:?}", stats.bitrate_kbps);
        assert_eq!(stats.queue_ms, 1000);
        // A tenth of the file ahead of a 200 s track: 20 s.
        assert_eq!(stats.buffered_ahead_ms, Some(20_000));
        assert_eq!(stats.underruns, 2);
        assert_eq!(stats.http_retries, 3);
        assert_eq!(stats.output_latency_ms, None);

        // A new track zeroes the per-track meters (but not the engine-wide counters).
        shared.reset_track_meters();
        let stats = shared.stats();
        assert!(!stats.limiter_engaged);
        assert_eq!(stats.bitrate_kbps, None);
    }

    // ---- with the real output device (muted) ----

    fn wait_for(player: &Player, what: &str, done: impl Fn(&Player) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(15);
        while !done(player) {
            assert!(Instant::now() < deadline, "se acabó el tiempo esperando: {what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn fixture_file(name: &str) -> PathBuf {
        format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR")).into()
    }

    /// Plays a file, switches device and rate on the real hardware, all with the volume at 0.
    #[test]
    #[ignore = "opens the real output device (muted): run it with --ignored"]
    fn a_local_file_plays_on_the_real_device_with_the_volume_at_zero() {
        let devices = Player::output_devices();
        assert!(!devices.is_empty(), "no hay dispositivos de salida");
        assert!(devices.iter().filter(|device| device.is_default).count() <= 1, "{devices:?}");
        eprintln!("dispositivos: {devices:?}");

        let player = Player::new().expect("a real output device");
        player.set_volume(0.0);
        player.set_native_sample_rate(true);
        player.load_file(fixture_file("chirp_16_44.flac"), TrackOptions { gain_db: -3.0, peak: Some(0.9) });
        wait_for(&player, "sonando", |player| player.state() == State::Playing);
        let format = player.current_format().expect("a format");
        eprintln!("formato: {format:?}");
        assert_eq!((format.codec.as_str(), format.sample_rate, format.bits_per_sample), ("FLAC", 44_100, Some(16)));

        // Choose the default device explicitly: the track carries on.
        let position = player.position();
        player.set_output_device(devices.iter().find(|device| device.is_default).map(|device| device.id.clone()));
        wait_for(&player, "sigue sonando", |player| player.position() > position);

        wait_for(&player, "el fin", |player| player.state() == State::Ended);
        let errors: Vec<Event> =
            player.poll_events().into_iter().filter(|event| matches!(event, Event::Error(_))).collect();
        assert!(errors.is_empty(), "{errors:?}");
    }
}
