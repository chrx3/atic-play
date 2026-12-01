//! The formats the engine can decode, checked with the short fixtures of `tests/fixtures` (see the
//! README there for how they were made). The decoder runs on its own, with no output device and no
//! network: a local file is all it needs.
//!
//! Most fixtures hold a chirp: a sine that sweeps up (left channel: 300 Hz plus 400 Hz per second)
//! while the right one sweeps down (900 Hz minus 400 Hz per second). Its pitch says where in the
//! track the audio comes from, which is how the seek tests tell a jump to the right place from a
//! jump that is off by a fraction of a second.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::{Event, PlayedFormat, Shared, SkipSilence, State, Track, TrackOptions, decode, testing};

/// The rate of the (fake) device. Every fixture that is not 44.1 kHz gets resampled to it.
const DEVICE_RATE: u32 = 44_100;

fn fixture_path(name: &str) -> PathBuf {
    PathBuf::from(format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR")))
}

fn file_track(name: &str) -> Track {
    Track::File { path: fixture_path(name), options: TrackOptions::default() }
}

/// Everything a decoder produced for a file.
struct Decoded {
    /// Interleaved stereo samples at the device rate.
    samples: Vec<f32>,
    events: Vec<Event>,
    format: Option<PlayedFormat>,
}

impl Decoded {
    fn frames(&self) -> usize {
        self.samples.len() / 2
    }

    fn seconds(&self, rate: u32) -> f64 {
        self.frames() as f64 / rate as f64
    }

    fn errors(&self) -> Vec<&String> {
        self.events
            .iter()
            .filter_map(|event| match event {
                Event::Error(message) => Some(message),
                _ => None,
            })
            .collect()
    }

    fn duration(&self) -> Option<Duration> {
        self.events.iter().find_map(|event| match event {
            Event::Duration(duration) => Some(*duration),
            _ => None,
        })
    }

    /// The pitch of one channel, in Hz, over `length` of audio from `from` on.
    fn pitch(&self, channel: usize, from: Duration, length: Duration, rate: u32) -> f64 {
        let first = (from.as_secs_f64() * rate as f64) as usize;
        let count = (length.as_secs_f64() * rate as f64) as usize;
        let window: Vec<f32> = (first..(first + count).min(self.frames()))
            .map(|frame| self.samples[frame * 2 + channel])
            .collect();
        let rising = window.windows(2).filter(|pair| pair[0] < 0.0 && pair[1] >= 0.0).count();
        rising as f64 / (window.len() as f64 / rate as f64)
    }
}

/// Runs a decoder over a fixture, from `start`, until it has nothing left.
fn decode_fixture(name: &str, start: Duration, device_rate: u32) -> Decoded {
    decode_fixture_at(name, start, device_rate, 1.0, false)
}

/// Runs a decoder over a fixture at `speed` (with or without pitch preservation).
fn decode_fixture_at(name: &str, start: Duration, device_rate: u32, speed: f32, preserve_pitch: bool) -> Decoded {
    decode_track_at(file_track(name), start, device_rate, speed, preserve_pitch, crate::SkipSilence::default())
}

/// Runs a decoder over any track, with silence skipping as asked.
fn decode_track_at(track: Track, start: Duration, device_rate: u32, speed: f32, preserve_pitch: bool, skip: crate::SkipSilence) -> Decoded {
    let shared = Arc::new(Shared::new(device_rate as f64));
    shared.set_speed(speed);
    shared.set_preserve_pitch(preserve_pitch);
    shared.set_skip_silence(skip);
    let epoch = shared.queue.reset();
    shared.set_state(State::Loading);
    let mut handle = decode::spawn(shared.clone(), track, epoch, start, device_rate, 2, false)
        .expect("the decoder starts");

    let mut samples = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !shared.queue.is_drained() {
        assert!(Instant::now() < deadline, "the decoder never finished");
        let mut taken = vec![0.0; 4096 * 2];
        let (frames, skip) = shared.queue.take_into(&mut taken, 2);
        // The clock jumps over the skipped silence, like the device callback does.
        if !skip.is_zero() {
            shared.advance_clock(skip);
        }
        samples.extend_from_slice(&taken[..frames * 2]);
        let failed = shared.events.lock().unwrap().iter().any(|event| matches!(event, Event::Error(_)));
        if failed {
            break;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    handle.stop();
    let events = shared.events.lock().unwrap().clone();
    let format = shared.format();
    Decoded { samples, events, format }
}

fn near(value: f64, expected: f64, tolerance: f64) -> bool {
    (value - expected).abs() <= tolerance
}

/// What a fixture holds.
struct Fixture {
    name: &'static str,
    codec: &'static str,
    sample_rate: u32,
    bits: Option<u32>,
    channels: u16,
    /// Whether its container says how long it is (MP3 and Ogg do not always).
    knows_length: bool,
}

const fn fixture(
    name: &'static str,
    codec: &'static str,
    sample_rate: u32,
    bits: Option<u32>,
    channels: u16,
    knows_length: bool,
) -> Fixture {
    Fixture { name, codec, sample_rate, bits, channels, knows_length }
}

const FIXTURES: [Fixture; 8] = [
    fixture("chirp_16_44.flac", "FLAC", 44_100, Some(16), 2, true),
    fixture("tone_24_96.flac", "FLAC", 96_000, Some(24), 2, true),
    fixture("chirp_16_8k.wav", "PCM", 8_000, Some(16), 1, true),
    fixture("chirp_24_8k.wav", "PCM", 8_000, Some(24), 1, true),
    fixture("chirp_16_8k.aiff", "PCM", 8_000, Some(16), 1, true),
    fixture("chirp_16_44_alac.m4a", "ALAC", 44_100, Some(16), 2, true),
    fixture("chirp_44.mp3", "MP3", 44_100, None, 2, false),
    fixture("chirp_44.ogg", "Vorbis", 44_100, None, 2, false),
];

fn chirps() -> impl Iterator<Item = &'static Fixture> {
    FIXTURES.iter().filter(|fixture| fixture.name.starts_with("chirp"))
}

#[test]
fn every_format_reports_what_it_is() {
    for Fixture { name, codec, sample_rate: rate, bits, channels, knows_length } in FIXTURES {
        let played = decode_fixture(name, Duration::ZERO, DEVICE_RATE);
        assert!(played.errors().is_empty(), "{name}: {:?}", played.errors());

        let format = played.format.clone().unwrap_or_else(|| panic!("{name}: no format was published"));
        assert_eq!(format.codec, codec, "{name}");
        assert_eq!(format.sample_rate, rate, "{name}");
        assert_eq!(format.bits_per_sample, bits, "{name}");
        assert_eq!(format.channels, channels, "{name}");
        assert_eq!(format.output_rate, DEVICE_RATE, "{name}");
        assert_eq!(format.resampled, rate != DEVICE_RATE, "{name}");
        assert_eq!(format.is_lossless(), matches!(codec, "FLAC" | "ALAC" | "PCM"), "{name}");

        // The length, when the container knows it.
        match played.duration() {
            Some(duration) => assert!(near(duration.as_secs_f64(), 1.0, 0.01), "{name}: {duration:?}"),
            None => assert!(!knows_length, "{name}: no duration event"),
        }
    }
}

#[test]
fn every_format_plays_all_its_audio() {
    for Fixture { name, .. } in FIXTURES {
        let played = decode_fixture(name, Duration::ZERO, DEVICE_RATE);
        assert!(played.errors().is_empty(), "{name}: {:?}", played.errors());
        // A second of audio: gapless (no encoder padding) and with the resampler's tail flushed.
        let seconds = played.seconds(DEVICE_RATE);
        assert!(near(seconds, 1.0, 0.005), "{name}: {seconds:.4} s");
        // And it is sound, not silence.
        assert!(played.samples.iter().any(|sample| sample.abs() > 0.001), "{name}: silent");
    }
}

/// The chirp sweeps 300 to 700 Hz on the left over the second the fixtures last: the pitch of
/// the audio says where it comes from.
fn left_pitch_at(seconds: f64) -> f64 {
    300.0 + 400.0 * seconds
}

#[test]
fn the_chirp_fixtures_start_at_the_start() {
    let window = Duration::from_millis(100);
    for Fixture { name, .. } in chirps() {
        let played = decode_fixture(name, Duration::ZERO, DEVICE_RATE);
        let pitch = played.pitch(0, Duration::from_millis(10), window, DEVICE_RATE);
        assert!(near(pitch, left_pitch_at(0.06), 60.0), "{name}: {pitch:.0} Hz");
    }
}

#[test]
fn a_jump_lands_where_it_was_asked() {
    let window = Duration::from_millis(100);
    for Fixture { name, .. } in chirps() {
        let played = decode_fixture(name, Duration::from_millis(500), DEVICE_RATE);
        assert!(played.errors().is_empty(), "{name}: {:?}", played.errors());

        // Half a second is left.
        // (Ogg jumps to the start of a page, a few tens of milliseconds early.)
        let seconds = played.seconds(DEVICE_RATE);
        assert!(near(seconds, 0.5, 0.04), "{name}: {seconds:.3} s are left");

        // And it is the half that comes after 0.5 s: the pitch is where the chirp is by then.
        let pitch = played.pitch(0, Duration::from_millis(10), window, DEVICE_RATE);
        assert!(near(pitch, left_pitch_at(0.56), 60.0), "{name}: {pitch:.0} Hz after the jump");
        // The other channel sweeps the other way: 900 Hz minus 400 Hz per second.
        if name.contains("_44") {
            let right = played.pitch(1, Duration::from_millis(10), window, DEVICE_RATE);
            assert!(near(right, 900.0 - 400.0 * 0.56, 60.0), "{name}: {right:.0} Hz on the right");
        }
    }
}

/// A lossless jump is exact: the trimmed packet start leaves no audio from before the target.
#[test]
fn a_jump_in_a_lossless_file_is_sample_exact() {
    for name in ["chirp_16_44.flac", "chirp_16_44_alac.m4a"] {
        for target_ms in [250, 500, 733] {
            let played = decode_fixture(name, Duration::from_millis(target_ms), DEVICE_RATE);
            let left = 1.0 - target_ms as f64 / 1000.0;
            assert!(
                near(played.seconds(DEVICE_RATE), left, 0.002),
                "{name} at {target_ms} ms: {:.4} s left, expected {left:.4}",
                played.seconds(DEVICE_RATE)
            );
        }
    }
}

#[test]
fn a_jump_past_the_end_is_the_end_not_a_failure() {
    for Fixture { name, .. } in FIXTURES {
        let played = decode_fixture(name, Duration::from_secs(5), DEVICE_RATE);
        assert!(played.errors().is_empty(), "{name}: {:?}", played.errors());
        assert_eq!(played.frames(), 0, "{name}");
    }
}

/// Varispeed at 1.5x takes a third less audio and moves the 440 Hz tone up: the clock would
/// count the whole song in that shorter wall time (covered in the engine tests).
#[test]
fn varispeed_shortens_and_shifts_the_pitch() {
    let played = decode_fixture_at("tone_24_96.flac", Duration::ZERO, DEVICE_RATE, 1.5, false);
    assert!(played.errors().is_empty(), "{:?}", played.errors());
    assert!(near(played.seconds(DEVICE_RATE), 1.0 / 1.5, 0.01), "{:.4} s", played.seconds(DEVICE_RATE));
    let window = Duration::from_millis(400);
    let left = played.pitch(0, Duration::from_millis(50), window, DEVICE_RATE);
    assert!(near(left, 660.0, 30.0), "left {left:.1} Hz");
}

/// Preserve-pitch at 1.5x takes the same shorter audio but keeps the 440 Hz tone.
#[test]
fn preserve_pitch_shortens_without_shifting() {
    let played = decode_fixture_at("tone_24_96.flac", Duration::ZERO, DEVICE_RATE, 1.5, true);
    assert!(played.errors().is_empty(), "{:?}", played.errors());
    assert!(near(played.seconds(DEVICE_RATE), 1.0 / 1.5, 0.02), "{:.4} s", played.seconds(DEVICE_RATE));
    let window = Duration::from_millis(400);
    let left = played.pitch(0, Duration::from_millis(50), window, DEVICE_RATE);
    assert!(near(left, 440.0, 30.0), "left {left:.1} Hz");
}

/// 24 bits at 96 kHz come through whole: both tones are where they should be, with the device at
/// the file's rate (nothing resampled) and at half of it (resampled).
#[test]
fn hi_res_flac_keeps_its_tones() {
    for device_rate in [96_000, 48_000] {
        let played = decode_fixture("tone_24_96.flac", Duration::ZERO, device_rate);
        assert!(played.errors().is_empty(), "{:?}", played.errors());
        let format = played.format.clone().expect("a format");
        assert_eq!(format.resampled, device_rate != 96_000);

        let seconds = played.seconds(device_rate);
        assert!(near(seconds, 1.0, 0.005), "{seconds:.4} s at {device_rate} Hz");
        let window = Duration::from_millis(500);
        let left = played.pitch(0, Duration::from_millis(100), window, device_rate);
        let right = played.pitch(1, Duration::from_millis(100), window, device_rate);
        assert!(near(left, 440.0, 8.0), "left {left:.1} Hz at {device_rate} Hz");
        assert!(near(right, 660.0, 8.0), "right {right:.1} Hz at {device_rate} Hz");
    }
}

#[test]
fn a_missing_file_is_a_clear_error() {
    let shared = Arc::new(Shared::new(44_100.0));
    let epoch = shared.queue.reset();
    let track = Track::File { path: fixture_path("no_such_file.flac"), options: TrackOptions::default() };
    let mut handle = decode::spawn(shared.clone(), track, epoch, Duration::ZERO, 44_100, 2, false).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while shared.events.lock().unwrap().is_empty() {
        assert!(Instant::now() < deadline, "no error was reported");
        std::thread::sleep(Duration::from_millis(5));
    }
    handle.stop();
    let events = shared.events.lock().unwrap().clone();
    assert!(
        matches!(events.as_slice(), [Event::Error(message), ..] if message.contains("no existe")),
        "{events:?}"
    );
}

#[test]
fn something_that_is_not_audio_is_an_error() {
    // The README is text: no container claims it.
    let shared = Arc::new(Shared::new(44_100.0));
    let epoch = shared.queue.reset();
    let track = Track::File { path: fixture_path("README.md"), options: TrackOptions::default() };
    let mut handle = decode::spawn(shared.clone(), track, epoch, Duration::ZERO, 44_100, 2, false).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while shared.events.lock().unwrap().is_empty() {
        assert!(Instant::now() < deadline, "no error was reported");
        std::thread::sleep(Duration::from_millis(5));
    }
    handle.stop();
    let events = shared.events.lock().unwrap().clone();
    assert!(matches!(events.as_slice(), [Event::Error(_), ..]), "{events:?}");
}

/// An 8 s stereo song at 44.1 kHz: 2 s of 440 Hz, 3 s of silence, 3 s of 660 Hz.
fn silence_song() -> PathBuf {
    let rate = 44_100;
    let mut mono = Vec::new();
    let tone = |freq: f64, seconds: f64| {
        let frames = (seconds * rate as f64) as usize;
        (0..frames)
            .map(|n| (2.0 * std::f64::consts::PI * freq * n as f64 / rate as f64).sin() as f32 * 0.5)
            .collect::<Vec<_>>()
    };
    mono.extend(tone(440.0, 2.0));
    mono.extend(vec![0.0; rate as usize * 3]);
    mono.extend(tone(660.0, 3.0));
    let mut stereo = Vec::with_capacity(mono.len() * 2);
    for &sample in &mono {
        stereo.push(sample);
        stereo.push(sample);
    }
    testing::write_wav("silence_song.wav", &stereo, 2, rate)
}

fn skip_on() -> SkipSilence {
    SkipSilence { enabled: true, ..SkipSilence::default() }
}

#[test]
fn skip_silence_shortens_a_long_middle_silence() {
    let path = silence_song();
    let track = Track::File { path: path.clone(), options: TrackOptions::default() };
    let played = decode_track_at(track, Duration::ZERO, DEVICE_RATE, 1.0, false, skip_on());
    let _ = std::fs::remove_file(&path);
    assert!(played.errors().is_empty(), "{:?}", played.errors());
    // 8 s of song with 3 s of silence shortened to ~150 ms of kept rest.
    assert!(near(played.seconds(DEVICE_RATE), 5.15, 0.1), "{:.3} s", played.seconds(DEVICE_RATE));
    // The container knows the length: the duration stays the full 8 s.
    assert_eq!(played.duration(), Some(Duration::from_secs(8)));
    let format = played.format.clone().expect("a format");
    assert_eq!((format.codec.as_str(), format.sample_rate), ("PCM", 44_100));
    assert!(played.samples.iter().any(|sample| sample.abs() > 0.2), "silent");
}

#[test]
fn skip_silence_off_is_identity() {
    let path = silence_song();
    let track = Track::File { path: path.clone(), options: TrackOptions::default() };
    let played = decode_track_at(track, Duration::ZERO, DEVICE_RATE, 1.0, false, SkipSilence::default());
    let _ = std::fs::remove_file(&path);
    assert!(played.errors().is_empty(), "{:?}", played.errors());
    assert!(near(played.seconds(DEVICE_RATE), 8.0, 0.01), "{:.3} s", played.seconds(DEVICE_RATE));
}

#[test]
fn skip_silence_seek_into_silence() {
    // From 3 s in (a second into the silence): the rest of the run still qualifies, so about
    // 150 ms of it are kept and the 3 s tone follows untouched.
    let path = silence_song();
    let track = Track::File { path: path.clone(), options: TrackOptions::default() };
    let played = decode_track_at(track, Duration::from_secs(3), DEVICE_RATE, 1.0, false, skip_on());
    let _ = std::fs::remove_file(&path);
    assert!(played.errors().is_empty(), "{:?}", played.errors());
    assert!(near(played.seconds(DEVICE_RATE), 3.15, 0.1), "{:.3} s", played.seconds(DEVICE_RATE));
}
