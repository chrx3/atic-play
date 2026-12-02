//! The decoder thread.
//!
//! Symphonia demuxes and decodes, rubato converts the sample rate when the file and the device
//! disagree, and the result goes into the queue for the device callback to pick up.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Async, FixedAsync, Resampler, SincInterpolationParameters};
use symphonia::core::audio::AudioBufferRef;
use symphonia::core::codecs::DecoderOptions;
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::codecs::{CODEC_TYPE_ALAC, CODEC_TYPE_OPUS, CodecParameters};
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo, SeekedTo};
use symphonia::core::io::{MediaSource, MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia::core::units::{Time, TimeBase};

use crate::http::{CancelHandle, HttpSource};
use crate::queue::Block;
use crate::silence::SilenceSkipper;
use crate::{PlayedFormat, Shared, Track, dsp};

/// A jump that lands more than this far before the target is not trimmed: a demuxer that is that
/// coarse is better heard from where it landed than silently skipped over.
const MAX_SEEK_TRIM_SECONDS: u64 = 30;

/// How many frames the resampler produces at a time.
const RESAMPLE_CHUNK: usize = 1024;

/// A running decoder. Dropping it does not block; call `stop` to wait for it briefly first.
pub struct DecoderHandle {
    cancel: Arc<AtomicBool>,
    /// The download of the decoder, once it has one: cancelling it wakes a thread blocked on the
    /// network instead of leaving it until the stall timeout.
    http: Arc<Mutex<Option<CancelHandle>>>,
    join: Option<JoinHandle<()>>,
    /// Set when the thread leaves. It keeps `is_finished` truthful after `stop` gave up waiting
    /// and left the thread running.
    done: Arc<AtomicBool>,
}

impl DecoderHandle {
    /// Whether the thread is gone: the file ended, it failed, or it was stopped and left. It
    /// stays `false` while a stopped thread is still leaving, so it never claims a thread is
    /// gone right after `stop`.
    pub fn is_finished(&self) -> bool {
        match &self.join {
            Some(join) => join.is_finished(),
            None => self.done.load(Ordering::Relaxed),
        }
    }

    /// Asks the decoder to stop as soon as it can, and waits a moment for it to leave (it may be
    /// blocked on the network, woken only by the cancelled download). It never blocks the engine:
    /// if the thread is still there after about 200 ms it is left running, and `is_finished`
    /// stays `false` until it really leaves.
    pub fn stop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        if let Some(http) = self.http.lock().unwrap_or_else(|err| err.into_inner()).take() {
            http.cancel();
        }
        let Some(join) = self.join.as_ref() else { return };
        let deadline = Instant::now() + Duration::from_millis(200);
        while !join.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        if join.is_finished() {
            if let Some(join) = self.join.take() {
                let _ = join.join();
            }
        } else {
            // Still blocked (a socket read outlives the cancel): leave it; `done` keeps
            // `is_finished` truthful until it leaves on its own. Taking the handle also keeps
            // `Drop` from waiting again.
            self.join.take();
        }
    }
}

impl Drop for DecoderHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Starts a decoder for `track`. It begins at `start` (zero is the beginning of the track), and
/// its audio belongs to `epoch`.
///
/// With `negotiate` set, a track whose sample rate is not the device's does not play: the decoder
/// asks the engine (see `Shared::request_rate`) to try the device at the track's rate and stops.
/// The engine then starts the track again, with or without that rate.
pub fn spawn(
    shared: Arc<Shared>,
    track: Track,
    epoch: u64,
    start: Duration,
    device_rate: u32,
    device_channels: usize,
    negotiate: bool,
) -> Result<DecoderHandle, String> {
    let generation = shared.next_decoder_generation();
    let cancel = Arc::new(AtomicBool::new(false));
    let http = Arc::new(Mutex::new(None));
    let done = Arc::new(AtomicBool::new(false));
    let thread_cancel = Arc::clone(&cancel);
    let thread_http = Arc::clone(&http);
    let thread_done = Arc::clone(&done);
    let join = std::thread::Builder::new()
        .name("atic-audio-decode".into())
        .spawn(move || {
            // Truthful even if the handle stopped waiting: the flag is set on every exit.
            let _set_done = DoneOnExit(thread_done);
            let decoder = AudioDecoder {
                shared,
                generation,
                device_rate,
                device_channels,
                negotiate,
            };
            decoder.run(track, epoch, start, thread_cancel, thread_http);
        })
        .map_err(|err| format!("no se pudo iniciar el decodificador: {err}"))?;
    Ok(DecoderHandle {
        cancel,
        http,
        join: Some(join),
        done,
    })
}

/// How much of the next track the preloader decodes ahead (wall time): enough for the longest
/// crossfade (12 s) plus a head start for the continuing decoder.
const PRELOAD_WALL_SECONDS: u64 = 15;

/// What the background preloader learned about the next track.
pub struct Preloaded {
    /// What the track is, for the format line.
    pub format: PlayedFormat,
    /// Total length, when the container knows it.
    pub duration: Option<Duration>,
    /// The start of the track, decoded ahead at the device rate and channel count (interleaved).
    pub head: Vec<f32>,
    /// Wall frames in `head`.
    pub head_frames: usize,
    /// Song time `head` covers (wall time times the speed it was decoded with, plus skipped
    /// silences).
    pub head_song: Duration,
    /// Skipped song time inside `head`: `(wall offset, skip)` pairs, so the engine can jump the
    /// clock where the silence was.
    pub head_skips: Vec<(u64, Duration)>,
    /// Whether the head holds the whole track (the worker saw the end of the file).
    pub complete: bool,
    /// The preloader probed a rate the device should switch to (native-rate mode): the engine
    /// then does a normal transition instead of a gapless one.
    pub needs_rate_switch: bool,
}

/// Opens `track` and decodes its start in the background while the current track plays.
///
/// `speed`/`preserve_pitch` are baked into `head`, so a speed change discards the preload.
/// `skip` shortens long middle silences in `head` like the main decoder does. Returns the
/// format, the duration (when known) and the first seconds of audio at the device rate; the
/// engine pushes `head` straight into the queue at the handover and carries on with a normal
/// decoder from `head_song`. A track that fails to open or decode is an `Err` (the engine
/// drops it and ends the current track normally).
#[allow(clippy::too_many_arguments)]
pub fn preload_head(
    track: &Track,
    device_rate: u32,
    device_channels: usize,
    speed: f32,
    preserve_pitch: bool,
    native: bool,
    skip: crate::SkipSilence,
    cancel: &AtomicBool,
) -> Result<Preloaded, String> {
    let speed = if speed.is_finite() { speed.clamp(0.5, 2.0) } else { 1.0 };
    // Open the input: a ranged download for a URL, the file itself for a path.
    let (stream, feed, extension) = match track {
        Track::Http { source, .. } => {
            let http = HttpSource::new(&source.url, &source.headers, source.content_length, || {})
                .map_err(|err| err.to_string())?;
            let cancel_http = http.cancel_handle();
            (Box::new(http) as Box<dyn MediaSource>, Feed(Some(cancel_http)), guess_extension(&source.url))
        }
        Track::File { path, .. } => {
            let file = std::fs::File::open(path).map_err(|err| {
                if err.kind() == std::io::ErrorKind::NotFound {
                    format!("el archivo no existe: {}", path.display())
                } else {
                    format!("no se pudo abrir {}: {err}", path.display())
                }
            })?;
            let extension = path
                .extension()
                .and_then(|extension| extension.to_str())
                .and_then(known_extension);
            (Box::new(file) as Box<dyn MediaSource>, Feed(None), extension)
        }
    };

    let mut hint = Hint::new();
    if let Some(extension) = &extension {
        hint.with_extension(extension);
    }
    let stream = MediaSourceStream::new(stream, MediaSourceStreamOptions::default());
    let probed = symphonia::default::get_probe().format(
        &hint,
        stream,
        // Gapless: drop the padding the encoder added, so albums do not click between songs.
        &FormatOptions { enable_gapless: true, ..FormatOptions::default() },
        &MetadataOptions::default(),
    );
    let mut format = match probed {
        Ok(probed) => probed.format,
        Err(err) => {
            feed.cancel();
            return Err(describe("no se pudo leer el archivo de audio", &err, feed.failure()));
        }
    };

    let (track_id, params) = {
        let track = format
            .tracks()
            .iter()
            .find(|track| track.codec_params.sample_rate.is_some())
            .or_else(|| format.default_track());
        match track {
            Some(track) => (track.id, track.codec_params.clone()),
            None => {
                feed.cancel();
                return Err("el archivo no tiene pistas de audio".into());
            }
        }
    };

    let file_rate = params.sample_rate.unwrap_or(device_rate);
    let file_channels = params.channels.map(|channels| channels.count()).unwrap_or(2).max(1);

    if native && file_rate != device_rate {
        feed.cancel();
        return Ok(Preloaded {
            format: played_format(&params, file_rate, file_channels, device_rate),
            duration: duration_of(&params),
            head: Vec::new(),
            head_frames: 0,
            head_song: Duration::ZERO,
            head_skips: Vec::new(),
            complete: false,
            needs_rate_switch: true,
        });
    }

    let duration = duration_of(&params);
    let mut decoder =
        match symphonia::default::get_codecs().make(&params, &DecoderOptions::default()) {
            Ok(decoder) => decoder,
            Err(err) => {
                feed.cancel();
                return Err(decoder_error(&params, &err));
            }
        };
    let played = played_format(&params, file_rate, file_channels, device_rate);

    let stretcher_needed = preserve_pitch && (speed - 1.0).abs() > f32::EPSILON;
    let resample_speed = if preserve_pitch { 1.0 } else { speed };
    let mut resampling: Option<Resampling> = None;
    let mut stretcher: Option<dsp::TimeStretcher> = None;
    let mut interleaved: Vec<f32> = Vec::new();
    let mut remixed: Vec<f32> = Vec::new();
    let mut stretched: Vec<f32> = Vec::new();
    let mut head: Vec<f32> = Vec::new();
    let mut head_frames = 0usize;
    let mut saw_eof = false;
    let limit = device_rate as usize * PRELOAD_WALL_SECONDS as usize;

    loop {
        if cancel.load(Ordering::Relaxed) {
            feed.cancel();
            return Err("precarga cancelada".into());
        }
        if head_frames >= limit {
            break;
        }
        let packet = match format.next_packet() {
            Ok(packet) => packet,
            Err(SymphoniaError::IoError(err)) if err.kind() == std::io::ErrorKind::UnexpectedEof => {
                saw_eof = true;
                break;
            }
            Err(err) => {
                if head_frames > 0 {
                    log::warn!("preload: {err}");
                    break;
                }
                feed.cancel();
                return Err(describe("error leyendo el archivo", &err, feed.failure()));
            }
        };
        if packet.track_id() != track_id {
            continue;
        }
        let decoded = match decoder.decode(&packet) {
            Ok(decoded) => decoded,
            Err(err) => {
                log::warn!("no se pudo decodificar un paquete: {err}");
                continue;
            }
        };
        let planes = to_planar(&decoded);
        let frames = planes.first().map_or(0, |plane| plane.len());
        if frames == 0 {
            continue;
        }
        let planes = fit_channels(planes, file_channels);
        dsp::interleave(&planes, &mut interleaved);

        if stretcher_needed {
            // Normal rate conversion first (if needed), then the stretcher.
            let mut chunks: Vec<Vec<f32>> = Vec::new();
            if file_rate != device_rate {
                if resampling.is_none() {
                    match Resampling::new(file_rate, device_rate, file_channels) {
                        Ok(created) => resampling = Some(created),
                        Err(message) => {
                            feed.cancel();
                            return Err(message);
                        }
                    }
                }
                let resampling_now = resampling.as_mut().expect("the resampler is there");
                resampling_now.feed(&interleaved, frames);
                loop {
                    match resampling_now.next_chunk(false) {
                        Ok(Some(chunk)) => chunks.push(chunk),
                        Ok(None) => break,
                        Err(message) => {
                            feed.cancel();
                            return Err(message);
                        }
                    }
                }
            } else {
                chunks.push(std::mem::take(&mut interleaved));
            }
            if stretcher.is_none() {
                stretcher = Some(dsp::TimeStretcher::new(device_channels, speed));
            }
            let stretcher_now = stretcher.as_mut().expect("the stretcher is there");
            for chunk in chunks {
                remixed.clear();
                dsp::remix(&chunk, file_channels, device_channels, &mut remixed);
                let frames = remixed.len() / device_channels.max(1);
                stretcher_now.feed(&remixed, frames);
                loop {
                    let got = stretcher_now.take(&mut stretched, 4096);
                    if got == 0 {
                        break;
                    }
                    head.extend_from_slice(&stretched);
                    head_frames += got;
                    if head_frames >= limit {
                        break;
                    }
                }
            }
            continue;
        }

        if (file_rate == device_rate) && (resample_speed - 1.0).abs() <= f32::EPSILON {
            remixed.clear();
            dsp::remix(&interleaved, file_channels, device_channels, &mut remixed);
            head.extend_from_slice(&remixed);
            head_frames += remixed.len() / device_channels.max(1);
            continue;
        }
        if resampling.is_none() {
            match Resampling::new_with_speed(file_rate, device_rate, file_channels, resample_speed) {
                Ok(created) => resampling = Some(created),
                Err(message) => {
                    feed.cancel();
                    return Err(message);
                }
            }
        }
        let resampling_now = resampling.as_mut().expect("the resampler is there");
        resampling_now.feed(&interleaved, frames);
        loop {
            match resampling_now.next_chunk(false) {
                Ok(Some(chunk)) => {
                    remixed.clear();
                    dsp::remix(&chunk, file_channels, device_channels, &mut remixed);
                    head.extend_from_slice(&remixed);
                    head_frames += remixed.len() / device_channels.max(1);
                    if head_frames >= limit {
                        break;
                    }
                }
                Ok(None) => break,
                Err(message) => {
                    feed.cancel();
                    return Err(message);
                }
            }
        }
    }

    // Flush what the converters still hold (only up to the limit).
    if head_frames < limit {
        if let Some(resampling) = resampling.as_mut() {
            loop {
                match resampling.next_chunk(true) {
                    Ok(Some(chunk)) => {
                        if stretcher_needed {
                            let stretcher_now = stretcher.as_mut().expect("the stretcher is there");
                            remixed.clear();
                            dsp::remix(&chunk, file_channels, device_channels, &mut remixed);
                            let frames = remixed.len() / device_channels.max(1);
                            stretcher_now.feed(&remixed, frames);
                            loop {
                                let got = stretcher_now.take(&mut stretched, 4096);
                                if got == 0 {
                                    break;
                                }
                                head.extend_from_slice(&stretched);
                                head_frames += got;
                                if head_frames >= limit {
                                    break;
                                }
                            }
                        } else {
                            remixed.clear();
                            dsp::remix(&chunk, file_channels, device_channels, &mut remixed);
                            head.extend_from_slice(&remixed);
                            head_frames += remixed.len() / device_channels.max(1);
                        }
                        if head_frames >= limit {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(message) => {
                        log::warn!("{message}");
                        break;
                    }
                }
            }
        }
        if stretcher_needed
            && let Some(stretcher_now) = stretcher.as_mut()
        {
            stretcher_now.flush();
            loop {
                let got = stretcher_now.take(&mut stretched, 4096);
                if got == 0 {
                    break;
                }
                head.extend_from_slice(&stretched);
                head_frames += got;
                if head_frames >= limit {
                    break;
                }
            }
        }
    }

    feed.cancel();
    if head.is_empty() {
        return Err("el archivo no tiene audio que reproducir".into());
    }
    // Shorten long middle silences, streaming so the skip marks land where they belong.
    let skip = skip.sanitized();
    let (head, head_frames, head_song, head_skips) = match (skip.enabled, duration) {
        (true, Some(total)) => {
            let mut skipper = SilenceSkipper::new(
                device_rate,
                device_channels,
                speed,
                total,
                Duration::ZERO,
                skip.threshold_db,
                skip.min_ms,
            );
        let mut kept: Vec<f32> = Vec::new();
        let mut skips: Vec<(u64, Duration)> = Vec::new();
        let mut frames_done = 0u64;
        let mut chunk: Vec<f32> = Vec::new();
        let drain = |skipper: &mut SilenceSkipper, kept: &mut Vec<f32>, skips: &mut Vec<(u64, Duration)>, frames_done: &mut u64, chunk: &mut Vec<f32>| {
            loop {
                let (got, skipped) = skipper.take(chunk, 1024);
                if got == 0 {
                    break;
                }
                if !skipped.is_zero() {
                    skips.push((*frames_done, skipped));
                }
                kept.extend_from_slice(chunk);
                *frames_done += got as u64;
            }
        };
        for piece in head.chunks(2048 * device_channels.max(1)) {
            let frames = piece.len() / device_channels.max(1);
            skipper.feed(piece, frames);
            drain(&mut skipper, &mut kept, &mut skips, &mut frames_done, &mut chunk);
        }
        skipper.flush();
        drain(&mut skipper, &mut kept, &mut skips, &mut frames_done, &mut chunk);
        let head_song = Duration::from_secs_f64(frames_done as f64 * speed as f64 / device_rate.max(1) as f64)
                + skipper.skipped_total();
            (kept, frames_done as usize, head_song, skips)
        }
        _ => {
            let head_song = Duration::from_secs_f64(
                head_frames as f64 * speed as f64 / device_rate.max(1) as f64,
            );
            let frames = head_frames;
            (head, frames, head_song, Vec::new())
        }
    };
    let complete = saw_eof || duration.is_some_and(|total| head_song >= total);
    Ok(Preloaded {
        format: played,
        duration,
        head,
        head_frames,
        head_song,
        head_skips,
        complete,
        needs_rate_switch: false,
    })
}

/// The total length the container reports, when it knows it.
fn duration_of(params: &CodecParameters) -> Option<Duration> {
    match (params.n_frames, params.sample_rate) {
        (Some(frames), Some(rate)) if rate > 0 => Some(Duration::from_secs_f64(frames as f64 / rate as f64)),
        _ => None,
    }
}

/// Sets the flag when the decoder thread leaves, however it leaves.
struct DoneOnExit(Arc<AtomicBool>);

impl Drop for DoneOnExit {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

struct AudioDecoder {
    shared: Arc<Shared>,
    /// Which decoder this is: only the newest one may publish the format or ask for a rate.
    generation: u64,
    device_rate: u32,
    device_channels: usize,
    negotiate: bool,
}

/// What a decoder reads from.
struct Input {
    stream: Box<dyn MediaSource>,
    /// Stops a download that is still running. A file has nothing to stop.
    feed: Feed,
    /// The extension of the URL or the path, which helps the probe.
    extension: Option<String>,
}

/// The download behind a stream, when there is one.
#[derive(Clone)]
struct Feed(Option<CancelHandle>);

impl Feed {
    fn cancel(&self) {
        if let Some(handle) = &self.0 {
            handle.cancel();
        }
    }

    /// Why the download failed, if it did.
    fn failure(&self) -> Option<String> {
        self.0.as_ref().and_then(|handle| handle.failure())
    }
}

impl AudioDecoder {
    /// Opens the track: a ranged download for a URL, the file itself for a path.
    fn open(
        &self,
        track: Track,
        http_slot: &Mutex<Option<CancelHandle>>,
    ) -> Result<Input, String> {
        match track {
            Track::Http { source, .. } => {
                let progress = self.shared.clone();
                let http = HttpSource::new(
                    &source.url,
                    &source.headers,
                    source.content_length,
                    move || {
                        progress.note_progress();
                    },
                )
                .map_err(|err| err.to_string())?;
                let cancel_http = http.cancel_handle();
                // The engine can stop this thread even while it is blocked on the network.
                *http_slot.lock().unwrap_or_else(|err| err.into_inner()) = Some(cancel_http.clone());
                log::debug!("decoder: source ready");
                Ok(Input {
                    stream: Box::new(http),
                    feed: Feed(Some(cancel_http)),
                    extension: guess_extension(&source.url),
                })
            }
            Track::File { path, .. } => {
                let file = std::fs::File::open(&path).map_err(|err| {
                    if err.kind() == std::io::ErrorKind::NotFound {
                        format!("el archivo no existe: {}", path.display())
                    } else {
                        format!("no se pudo abrir {}: {err}", path.display())
                    }
                })?;
                Ok(Input {
                    stream: Box::new(file),
                    feed: Feed(None),
                    extension: path
                        .extension()
                        .and_then(|extension| extension.to_str())
                        .and_then(known_extension),
                })
            }
        }
    }

    fn run(
        &self,
        track: Track,
        mut epoch: u64,
        start: Duration,
        cancel: Arc<AtomicBool>,
        http_slot: Arc<Mutex<Option<CancelHandle>>>,
    ) {
        let input = match self.open(track, &http_slot) {
            Ok(input) => input,
            Err(message) => {
                self.shared.report_error_from(self.generation, message);
                return;
            }
        };
        let feed = input.feed.clone();

        let mut hint = Hint::new();
        if let Some(extension) = &input.extension {
            hint.with_extension(extension);
        }

        let stream = MediaSourceStream::new(input.stream, MediaSourceStreamOptions::default());
        let probed = symphonia::default::get_probe().format(
            &hint,
            stream,
            // Gapless: drop the padding the encoder added at the ends of an MP3 or Ogg file, so
            // the track has its real length and albums do not click between songs.
            &FormatOptions { enable_gapless: true, ..FormatOptions::default() },
            &MetadataOptions::default(),
        );
        let mut format = match probed {
            Ok(probed) => {
                log::debug!(
                    "decoder: probed ({} track(s))",
                    probed.format.tracks().len()
                );
                probed.format
            }
            Err(err) => {
                let message = describe("no se pudo leer el archivo de audio", &err, feed.failure());
                feed.cancel();
                self.shared.report_error_from(self.generation, message);
                return;
            }
        };

        // Pick the audio track: the one that says how many samples per second it has.
        let (track_id, params) = {
            let track = format
                .tracks()
                .iter()
                .find(|track| track.codec_params.sample_rate.is_some())
                .or_else(|| format.default_track());
            match track {
                Some(track) => (track.id, track.codec_params.clone()),
                None => {
                    feed.cancel();
                    self.shared
                        .report_error_from(self.generation, "el archivo no tiene pistas de audio".into());
                    return;
                }
            }
        };

        let file_rate = params.sample_rate.unwrap_or(self.device_rate);
        let file_channels = params
            .channels
            .map(|channels| channels.count())
            .unwrap_or(2)
            .max(1);

        if self.negotiate && file_rate != self.device_rate {
            // Let the engine try the device at the rate of the file before anything is resampled.
            // It starts the track again, so nothing is published from this decoder.
            log::debug!(
                "decoder: the file runs at {file_rate} Hz, the device at {} Hz: asking for the file's rate",
                self.device_rate
            );
            feed.cancel();
            self.shared.request_rate(self.generation, file_rate);
            return;
        }

        if let (Some(frames), Some(rate)) = (params.n_frames, params.sample_rate)
            && rate > 0
        {
            let duration = Duration::from_secs_f64(frames as f64 / rate as f64);
            self.shared.set_track_duration(duration);
        }
        let track_duration = self.shared.track_duration();

        let mut decoder =
            match symphonia::default::get_codecs().make(&params, &DecoderOptions::default()) {
                Ok(decoder) => decoder,
                Err(err) => {
                    feed.cancel();
                    self.shared.report_error_from(self.generation, decoder_error(&params, &err));
                    return;
                }
            };
        self.shared.set_format(
            self.generation,
            played_format(&params, file_rate, file_channels, self.device_rate),
        );
        self.shared.set_container(
            self.generation,
            input.extension.clone().map(|extension| extension.to_ascii_uppercase()),
        );

        let speed = self.shared.speed();
        let preserve_pitch = self.shared.preserve_pitch();
        // Varispeed folds the tempo into the resampling ratio (the pitch follows, like tape);
        // with preserve_pitch the rate is converted normally and an overlap-add stretcher of
        // ours changes the tempo at the same pitch afterwards.
        let stretcher_needed = preserve_pitch && (speed - 1.0).abs() > f32::EPSILON;
        let resample_ratio_speed = if preserve_pitch { 1.0 } else { speed };
        // Long middle silences are shortened after resampling (at the device rate), from where
        // this decoder starts. Without a known length the end cannot be protected, so the
        // audio passes through untouched.
        let skip_cfg = self.shared.skip_silence();
        let mut skipper = if skip_cfg.enabled && let Some(duration) = track_duration {
            Some(SilenceSkipper::new(
                self.device_rate,
                self.device_channels,
                speed,
                duration,
                start,
                skip_cfg.threshold_db,
                skip_cfg.min_ms,
            ))
        } else {
            None
        };

        let mut resampling: Option<Resampling> = None;
        let mut stretcher: Option<dsp::TimeStretcher> = None;
        let mut interleaved: Vec<f32> = Vec::new();
        let mut remixed: Vec<f32> = Vec::new();
        let mut stretched: Vec<f32> = Vec::new();
        let mut block: Vec<f32> = Vec::new();
        let mut started = false;
        let mut failed = false;
        // Whether the file ran out of packets (as opposed to a stop, a failure or a jump to the end).
        let mut reached_the_end = false;
        // Where this decoder was asked to begin: it is applied like a jump, before the first
        // packet. A jump the app requests later takes precedence.
        let mut first_seek = (!start.is_zero()).then_some(start);
        // Frames at the start of the next packets to drop: a jump lands on the packet that holds
        // the target, which can start a little before it.
        let mut skip_frames = 0usize;
        // What the download reported last round (for the stats view).
        let mut last_downloaded = (0u64, 0u64);

        loop {
            if cancel.load(Ordering::Relaxed) {
                break;
            }

            // Did the app ask to jump somewhere?
            let first_seek = first_seek.take().map(|target| (epoch, target));
            if let Some((new_epoch, target)) = self.shared.take_seek().or(first_seek) {
                epoch = new_epoch;
                match seek(&mut format, target, track_id, params.time_base, file_rate) {
                    Ok(skip) => {
                        skip_frames = skip;
                        decoder.reset();
                        resampling = None;
                        stretcher = None;
                        // The audio jumps: the silence guards start over from the target.
                        if skipper.is_some() {
                            skipper = track_duration.map(|duration| {
                                SilenceSkipper::new(
                                    self.device_rate,
                                    self.device_channels,
                                    speed,
                                    duration,
                                    target,
                                    skip_cfg.threshold_db,
                                    skip_cfg.min_ms,
                                )
                            });
                        }
                    }
                    Err(err) if is_past_the_end(&err) => {
                        // A jump to the end (or beyond) is the end of the track, not a failure.
                        // If nothing played yet, the engine still has to leave `Loading`.
                        if !started {
                            started = true;
                            self.shared.started_audio();
                        }
                        break;
                    }
                    Err(err) => {
                        failed = true;
                        self.shared.report_error_from(self.generation, describe(
                            &format!("no se pudo saltar a {target:?}"),
                            &err,
                            feed.failure(),
                        ));
                        break;
                    }
                }
            }

            let packet = match format.next_packet() {
                Ok(packet) => packet,
                Err(SymphoniaError::IoError(err))
                    if err.kind() == std::io::ErrorKind::UnexpectedEof =>
                {
                    reached_the_end = true;
                    break;
                }
                Err(err) => {
                    if cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    failed = true;
                    self.shared.report_error_from(self.generation, describe(
                        "error leyendo el archivo",
                        &err,
                        feed.failure(),
                    ));
                    break;
                }
            };

            if packet.track_id() != track_id {
                continue;
            }

            // The track is moving forward: the engine knows it is not stuck.
            self.shared.note_progress();
            self.poll_download(&feed, &mut last_downloaded);

            let decoded = match decoder.decode(&packet) {
                Ok(decoded) => decoded,
                Err(err) => {
                    // A single broken packet is not the end of the song.
                    log::warn!("no se pudo decodificar un paquete: {err}");
                    continue;
                }
            };

            let mut planes = to_planar(&decoded);
            if skip_frames > 0 {
                let dropped = skip_frames.min(planes.first().map_or(0, |plane| plane.len()));
                for plane in planes.iter_mut() {
                    plane.drain(..dropped);
                }
                skip_frames -= dropped;
            }
            let frames = planes.first().map_or(0, |plane| plane.len());
            if frames == 0 {
                continue;
            }
            let planes = fit_channels(planes, file_channels);
            dsp::interleave(&planes, &mut interleaved);

            if stretcher_needed {
                // Normal rate conversion first (if the rates differ), then the stretcher.
                if file_rate != self.device_rate {
                    if resampling.is_none() {
                        match Resampling::new(file_rate, self.device_rate, file_channels) {
                            Ok(created) => resampling = Some(created),
                            Err(message) => {
                                failed = true;
                                self.shared.report_error_from(self.generation, message);
                                break;
                            }
                        }
                    }
                    let resampling_now = resampling.as_mut().expect("the resampler is there");
                    resampling_now.feed(&interleaved, frames);
                    loop {
                        match resampling_now.next_chunk(false) {
                            Ok(Some(chunk)) => {
                                if !self.push_stretched(epoch, &chunk, file_channels, &mut stretcher, &mut remixed, &mut stretched, &mut block, &mut skipper, &mut started) {
                                    break;
                                }
                            }
                            Ok(None) => break,
                            Err(message) => {
                                failed = true;
                                self.shared.report_error_from(self.generation, message);
                                break;
                            }
                        }
                    }
                    if failed {
                        break;
                    }
                    continue;
                }
                if !self.push_stretched(epoch, &interleaved, file_channels, &mut stretcher, &mut remixed, &mut stretched, &mut block, &mut skipper, &mut started) {
                    if cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                continue;
            }

            if (file_rate == self.device_rate) && (resample_ratio_speed - 1.0).abs() <= f32::EPSILON {
                block.clear();
                dsp::remix(
                    &interleaved,
                    file_channels,
                    self.device_channels,
                    &mut block,
                );
                let frames = block.len() / self.device_channels;
                if !self.push(epoch, std::mem::take(&mut block), frames, &mut skipper, &mut started) {
                    if cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                }
                continue;
            }

            if resampling.is_none() {
                match Resampling::new_with_speed(file_rate, self.device_rate, file_channels, resample_ratio_speed) {
                    Ok(created) => resampling = Some(created),
                    Err(message) => {
                        failed = true;
                        self.shared.report_error_from(self.generation, message);
                        break;
                    }
                }
            }

            let resampling_now = resampling.as_mut().expect("the resampler is there");
            resampling_now.feed(&interleaved, frames);

            let mut stale = false;
            loop {
                match resampling_now.next_chunk(false) {
                    Ok(Some(chunk)) => {
                        if !self.push_remixed(epoch, &chunk, file_channels, &mut block, &mut skipper, &mut started) {
                            stale = true;
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(message) => {
                        failed = true;
                        self.shared.report_error_from(self.generation, message);
                        break;
                    }
                }
            }
            if failed {
                break;
            }

            if stale {
                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        }

        // The end of the file: what the resampler still holds is part of the track.
        if reached_the_end
            && !failed
            && !cancel.load(Ordering::Relaxed)
            && let Some(resampling) = resampling.as_mut()
        {
            loop {
                match resampling.next_chunk(true) {
                    Ok(Some(chunk)) => {
                        if stretcher_needed {
                            if !self.push_stretched(epoch, &chunk, file_channels, &mut stretcher, &mut remixed, &mut stretched, &mut block, &mut skipper, &mut started) {
                                break;
                            }
                        } else if !self.push_remixed(epoch, &chunk, file_channels, &mut block, &mut skipper, &mut started) {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(message) => {
                        log::warn!("{message}");
                        break;
                    }
                }
            }
        }

        // The end of the file: what the stretcher still holds is part of the track.
        if reached_the_end && stretcher_needed && !failed && !cancel.load(Ordering::Relaxed)
            && let Some(stretcher) = stretcher.as_mut()
        {
            stretcher.flush();
            loop {
                let frames = stretcher.take(&mut stretched, 1024).min(1024);
                if frames == 0 {
                    break;
                }
                let out = std::mem::take(&mut stretched);
                if !self.push(epoch, out, frames, &mut skipper, &mut started) {
                    break;
                }
            }
        }

        // The end of the file: flush the silence skipper, so a trailing run is decided and the
        // kept rest reaches the queue with its skip mark.
        if reached_the_end
            && !failed
            && !cancel.load(Ordering::Relaxed)
            && let Some(skipper) = skipper.as_mut()
        {
            skipper.flush();
            let mut chunk = Vec::new();
            loop {
                let (got, skip) = skipper.take(&mut chunk, 1024);
                if got == 0 {
                    break;
                }
                let out = std::mem::take(&mut chunk);
                if !self.push_block(epoch, out, got, skip, &mut started) {
                    break;
                }
            }
        }

        feed.cancel();
        self.poll_download(&feed, &mut last_downloaded);
        self.shared.queue.finish(epoch);

        if !failed && !started && !cancel.load(Ordering::Relaxed) {
            // The file ended without giving a single sample of audio: the app would wait forever.
            self.shared
                .report_error_from(self.generation, "el archivo no tiene audio que reproducir".into());
        }
    }

    /// Turns audio with `channels` channels into the device's channels and hands it over. Returns
    /// false when it was too old.
    fn push_remixed(
        &self,
        epoch: u64,
        audio: &[f32],
        channels: usize,
        block: &mut Vec<f32>,
        skipper: &mut Option<SilenceSkipper>,
        started: &mut bool,
    ) -> bool {
        block.clear();
        dsp::remix(audio, channels, self.device_channels, block);
        let frames = block.len() / self.device_channels;
        self.push(epoch, std::mem::take(block), frames, skipper, started)
    }

    /// Remixes `audio` to the device channels, stretches its tempo at the same pitch and hands
    /// the stretched output over in small blocks. Returns false when it was too old.
    #[allow(clippy::too_many_arguments)]
    fn push_stretched(
        &self,
        epoch: u64,
        audio: &[f32],
        channels: usize,
        stretcher: &mut Option<dsp::TimeStretcher>,
        remixed: &mut Vec<f32>,
        stretched: &mut Vec<f32>,
        block: &mut Vec<f32>,
        skipper: &mut Option<SilenceSkipper>,
        started: &mut bool,
    ) -> bool {
        if stretcher.is_none() {
            *stretcher = Some(dsp::TimeStretcher::new(self.device_channels, self.shared.speed()));
        }
        let stretcher = stretcher.as_mut().expect("the stretcher is there");
        remixed.clear();
        dsp::remix(audio, channels, self.device_channels, remixed);
        let frames = remixed.len() / self.device_channels;
        stretcher.feed(remixed, frames);
        loop {
            let out_frames = stretcher.take(stretched, 1024);
            if out_frames == 0 {
                break;
            }
            let out = std::mem::take(stretched);
            block.clear();
            block.extend_from_slice(&out);
            if !self.push(epoch, std::mem::take(block), out_frames, skipper, started) {
                return false;
            }
        }
        true
    }

    /// Hands a block of audio to the device, shortening silences on the way when the skipper is
    /// on. Returns false when the block was too old.
    fn push(
        &self,
        epoch: u64,
        samples: Vec<f32>,
        frames: usize,
        skipper: &mut Option<SilenceSkipper>,
        started: &mut bool,
    ) -> bool {
        if frames == 0 {
            return true;
        }
        let Some(skipper) = skipper else {
            return self.push_block(epoch, samples, frames, Duration::ZERO, started);
        };
        skipper.feed(&samples, frames);
        let mut chunk = Vec::new();
        loop {
            let (got, skip) = skipper.take(&mut chunk, 1024);
            if got == 0 {
                break;
            }
            let out = std::mem::take(&mut chunk);
            if !self.push_block(epoch, out, got, skip, started) {
                return false;
            }
        }
        true
    }

    /// Hands a block of audio to the device, with `skip` of song time before it. Returns false
    /// when the block was too old.
    fn push_block(
        &self,
        epoch: u64,
        samples: Vec<f32>,
        frames: usize,
        skip: Duration,
        started: &mut bool,
    ) -> bool {
        if frames == 0 {
            return true;
        }
        let block = Block {
            samples,
            frames,
            channels: self.device_channels,
            skip,
        };
        if !self.shared.queue.push(epoch, block) {
            return false;
        }
        if !*started {
            *started = true;
            log::debug!("decoder: first audio block ready");
            // The audio is here: the engine may start (unless the user already paused it).
            self.shared.started_audio();
        }
        true
    }

    /// Copies the download counters into the shared stats (bytes for the bitrate estimate,
    /// retries, and the download kept ahead of the reader).
    fn poll_download(&self, feed: &Feed, last: &mut (u64, u64)) {
        let Some(handle) = feed.0.as_ref() else { return };
        let downloaded = handle.downloaded();
        self.shared.add_downloaded(downloaded.saturating_sub(last.0));
        last.0 = downloaded;
        let retries = handle.retries();
        self.shared.add_http_retries(retries.saturating_sub(last.1));
        last.1 = retries;
        self.shared.set_prefetch_bytes(handle.buffered());
        self.shared.set_source_size(handle.total_len().unwrap_or(0));
    }
}

/// Converts the sample rate of the decoded audio, chunk by chunk.
///
/// The filter of the resampler delays the sound by a few milliseconds, so the first
/// `output_delay` frames it produces are dropped, and at the end of the file it is fed silence
/// until the audio it held back has come out: the track keeps its exact length and the position
/// is not ahead of the sound.
struct Resampling {
    resampler: Async<f32>,
    channels: usize,
    /// Output frames per input frame.
    ratio: f64,
    /// Input that is waiting for a whole chunk.
    pending: Vec<f32>,
    pending_frames: usize,
    /// Output frames still to drop: the delay of the filter.
    delay_left: usize,
    /// Input frames received and output frames handed out (after the delay).
    frames_in: u64,
    frames_out: u64,
}

impl Resampling {
    fn new(file_rate: u32, device_rate: u32, channels: usize) -> Result<Self, String> {
        Self::new_with_speed(file_rate, device_rate, channels, 1.0)
    }

    /// A converter that also changes the tempo (varispeed): at `speed` the output holds
    /// `device_rate / (file_rate * speed)` frames per input frame, so the pitch follows the
    /// tempo like tape. `speed` is clamped to 0.5..=2.0.
    fn new_with_speed(file_rate: u32, device_rate: u32, channels: usize, speed: f32) -> Result<Self, String> {
        let speed = if speed.is_finite() { speed.clamp(0.5, 2.0) } else { 1.0 };
        let ratio = device_rate as f64 / (file_rate.max(1) as f64 * speed as f64);
        let resampler = Async::<f32>::new_sinc(
            ratio,
            1.0,
            &SincInterpolationParameters::default(),
            RESAMPLE_CHUNK,
            channels,
            FixedAsync::Output,
        )
        .map_err(|err| format!("no se pudo crear el conversor de audio: {err}"))?;
        let delay_left = resampler.output_delay();
        Ok(Resampling {
            resampler,
            channels,
            ratio,
            pending: Vec::new(),
            pending_frames: 0,
            delay_left,
            frames_in: 0,
            frames_out: 0,
        })
    }

    /// Adds `frames` frames of interleaved input.
    fn feed(&mut self, interleaved: &[f32], frames: usize) {
        self.pending.extend_from_slice(interleaved);
        self.pending_frames += frames;
        self.frames_in += frames as u64;
    }

    /// The next chunk of converted audio (interleaved), if the input holds enough for one. With
    /// `flush` the input is padded with silence instead, until all of the track has come out.
    fn next_chunk(&mut self, flush: bool) -> Result<Option<Vec<f32>>, String> {
        let needed = self.resampler.input_frames_next();
        let expected = (self.frames_in as f64 * self.ratio).round() as u64;
        if flush {
            if self.frames_out >= expected {
                return Ok(None);
            }
            if self.pending_frames < needed {
                self.pending.resize(needed * self.channels, 0.0);
                self.pending_frames = needed;
            }
        } else if self.pending_frames < needed {
            return Ok(None);
        }

        let out_frames = self.resampler.output_frames_next();
        let mut resampled = vec![0.0f32; out_frames * self.channels];
        {
            let input = InterleavedSlice::new(&self.pending, self.channels, self.pending_frames)
                .expect("the input buffer has the frames it should");
            let mut output = InterleavedSlice::new_mut(&mut resampled, self.channels, out_frames)
                .expect("the output buffer has the frames it should");
            self.resampler
                .process_into_buffer(&input, &mut output, None)
                .map_err(|err| format!("no se pudo convertir la tasa de muestreo: {err}"))?;
        }
        self.pending.drain(..needed * self.channels);
        self.pending_frames -= needed;

        let dropped = self.delay_left.min(out_frames);
        self.delay_left -= dropped;
        resampled.drain(..dropped * self.channels);
        let mut frames = out_frames - dropped;
        if flush {
            // Nothing past the end of the track.
            frames = frames.min(expected.saturating_sub(self.frames_out) as usize);
        }
        resampled.truncate(frames * self.channels);
        self.frames_out += frames as u64;
        Ok(Some(resampled))
    }
}

/// Builds the message for a failure while reading the file. `download` is what the download
/// itself said, when it failed: it is the real reason, while the demuxer's error can be vague.
/// When the cause is an expired URL the message is exactly [`crate::SOURCE_EXPIRED_MESSAGE`], so
/// the app can recognise it.
fn describe(what: &str, err: &dyn std::fmt::Display, download: Option<String>) -> String {
    let detail = download.unwrap_or_else(|| err.to_string());
    if crate::is_source_expired(&detail) {
        crate::SOURCE_EXPIRED_MESSAGE.to_string()
    } else {
        format!("{what}: {detail}")
    }
}

/// Moves the demuxer to `target`. Returns how many frames (at `rate`) the first packets hold
/// before the target and have to be dropped.
fn seek(
    format: &mut Box<dyn FormatReader>,
    target: Duration,
    track_id: u32,
    time_base: Option<TimeBase>,
    rate: u32,
) -> Result<usize, SymphoniaError> {
    let seconds = target.as_secs_f64();
    let time = Time::new(seconds as u64, seconds.fract());
    let seeked: SeekedTo = seek_with_fallback(|mode| {
        format.seek(
            mode,
            SeekTo::Time {
                time,
                track_id: Some(track_id),
            },
        )
    })?;
    Ok(frames_to_skip(seeked.required_ts, seeked.actual_ts, time_base, rate))
}

/// How many frames lie between where a jump landed (`actual`) and where it was asked to go
/// (`required`), both in the units of the track's time base (frames when it has none).
fn frames_to_skip(required: u64, actual: u64, time_base: Option<TimeBase>, rate: u32) -> usize {
    let early = required.saturating_sub(actual);
    let frames = match time_base {
        Some(base) => {
            let time = base.calc_time(early);
            (time.seconds as f64 + time.frac) * rate as f64
        }
        None => early as f64,
    };
    if frames > (MAX_SEEK_TRIM_SECONDS * rate as u64) as f64 {
        return 0;
    }
    frames.round() as usize
}

/// Why a track cannot be decoded: Opus gets its own message (Symphonia 0.5 has no Opus
/// decoder), anything else the underlying error.
fn decoder_error(params: &CodecParameters, err: &dyn std::fmt::Display) -> String {
    if params.codec == CODEC_TYPE_OPUS {
        "el audio está en Opus, un formato que el reproductor aún no soporta".to_string()
    } else {
        format!("no se pudo crear el decodificador: {err}")
    }
}

/// Describes what is being played, from what the demuxer says about the track.
fn played_format(
    params: &CodecParameters,
    file_rate: u32,
    file_channels: usize,
    device_rate: u32,
) -> PlayedFormat {
    PlayedFormat {
        codec: codec_name(params),
        sample_rate: file_rate,
        bits_per_sample: params
            .bits_per_sample
            .or(params.bits_per_coded_sample)
            .or_else(|| alac_bit_depth(params)),
        channels: file_channels as u16,
        output_rate: device_rate,
        resampled: file_rate != device_rate,
    }
}

/// MP4 does not say how many bits an ALAC track has; its codec setup (the "magic cookie") does:
/// a 32-bit frame length, a version byte and then the bit depth.
fn alac_bit_depth(params: &CodecParameters) -> Option<u32> {
    if params.codec != CODEC_TYPE_ALAC {
        return None;
    }
    params.extra_data.as_ref()?.get(5).map(|&bits| u32::from(bits))
}

/// The name of the codec as a person would write it: "FLAC", "AAC", "PCM"...
fn codec_name(params: &CodecParameters) -> String {
    let short = symphonia::default::get_codecs()
        .get_codec(params.codec)
        .map(|descriptor| descriptor.short_name)
        .unwrap_or("");
    match short {
        "flac" => "FLAC".into(),
        "alac" => "ALAC".into(),
        "aac" => "AAC".into(),
        "mp3" => "MP3".into(),
        "vorbis" => "Vorbis".into(),
        name if name.starts_with("pcm") => "PCM".into(),
        name if name.starts_with("adpcm") => "ADPCM".into(),
        "" => "desconocido".into(),
        name => name.to_ascii_uppercase(),
    }
}

/// Whether a failed seek only means the target is at or beyond the end of the track.
fn is_past_the_end(err: &SymphoniaError) -> bool {
    match err {
        SymphoniaError::IoError(err) => err.kind() == std::io::ErrorKind::UnexpectedEof,
        SymphoniaError::SeekError(kind) => {
            matches!(kind, symphonia::core::errors::SeekErrorKind::OutOfRange)
        }
        _ => false,
    }
}

/// Tries an accurate jump and, if the demuxer cannot do it, a coarse one (to the nearest point
/// it can reach) before giving up: landing a little early beats an error.
fn seek_with_fallback<T>(
    mut attempt: impl FnMut(SeekMode) -> Result<T, SymphoniaError>,
) -> Result<T, SymphoniaError> {
    match attempt(SeekMode::Accurate) {
        Ok(done) => Ok(done),
        Err(err) => {
            log::debug!("decoder: accurate seek failed ({err}), trying a coarse one");
            attempt(SeekMode::Coarse)
        }
    }
}

/// Copies a decoded buffer into plain f32 planes.
fn to_planar(buffer: &AudioBufferRef<'_>) -> Vec<Vec<f32>> {
    match buffer {
        AudioBufferRef::F32(planes) => planes
            .planes()
            .planes()
            .iter()
            .map(|plane| plane.to_vec())
            .collect(),
        other => {
            let mut converted = other.make_equivalent::<f32>();
            other.convert(&mut converted);
            converted
                .planes()
                .planes()
                .iter()
                .map(|plane| plane.to_vec())
                .collect()
        }
    }
}

/// Makes the planes have exactly `channels` channels.
///
/// It follows the same rules as [`dsp::remix`]: stereo to mono averages, mono to stereo copies.
fn fit_channels(planes: Vec<Vec<f32>>, channels: usize) -> Vec<Vec<f32>> {
    if planes.len() == channels {
        return planes;
    }
    let frames = planes.first().map_or(0, |plane| plane.len());
    let mut out = vec![vec![0.0f32; frames]; channels];
    match planes.len() {
        0 => {}
        1 => {
            for plane in out.iter_mut() {
                plane.copy_from_slice(&planes[0]);
            }
        }
        source => {
            for frame in 0..frames {
                let average: f32 =
                    planes.iter().map(|plane| plane[frame]).sum::<f32>() / source as f32;
                for channel in 0..channels {
                    out[channel][frame] = if channels == 1 {
                        average
                    } else if channel < source {
                        planes[channel][frame]
                    } else {
                        0.0
                    };
                }
            }
        }
    }
    out
}

/// The extensions that tell the probe which container to try first. Anything else is probed by
/// its content alone.
const KNOWN_EXTENSIONS: [&str; 17] = [
    "m4a", "mp4", "m4b", "m4v", "mov", "aac", "mp3", "flac", "wav", "wave", "aif", "aiff", "aifc",
    "caf", "ogg", "oga", "ogx",
];

/// The extension, in lower case, when it is one the probe knows.
fn known_extension(extension: &str) -> Option<String> {
    let extension = extension.to_ascii_lowercase();
    KNOWN_EXTENSIONS.contains(&extension.as_str()).then_some(extension)
}

/// Guesses the container from the extension of the URL.
fn guess_extension(url: &str) -> Option<String> {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let extension = path
        .rsplit('/')
        .next()?
        .rsplit_once('.')
        .map(|(_, ext)| ext)?;
    known_extension(extension)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing;
    use crate::{Source, State};
    use std::time::Instant;

    /// The extension comes from the URL.
    #[test]
    fn the_extension_comes_from_the_url() {
        assert_eq!(
            guess_extension("https://x.test/audio.m4a"),
            Some("m4a".into())
        );
        assert_eq!(
            guess_extension("https://x.test/audio.m4a?token=1"),
            Some("m4a".into())
        );
        assert_eq!(guess_extension("https://x.test/audio"), None);
        assert_eq!(guess_extension("https://x.test/audio."), None);
        assert_eq!(guess_extension("https://x.test/audio.exe"), None);
        assert_eq!(guess_extension("https://x.test/audio.flac"), Some("flac".into()));
    }

    #[test]
    fn the_extension_of_every_supported_container_is_known() {
        for extension in ["flac", "wav", "WAVE", "aif", "aiff", "aifc", "caf", "ogg", "oga", "mp3", "m4a"] {
            let url = format!("https://x.test/song.{extension}?id=1");
            assert_eq!(guess_extension(&url), Some(extension.to_ascii_lowercase()), "{url}");
        }
        // Opus is not decoded, so its extension is no hint for anything.
        assert_eq!(guess_extension("https://x.test/song.opus"), None);
        assert_eq!(known_extension("webm"), None);
    }

    /// A jump lands on the packet that holds the target: the frames before it are dropped.
    #[test]
    fn the_start_of_the_packet_before_the_target_is_skipped() {
        // In frames (no time base): 1000 early.
        assert_eq!(frames_to_skip(5000, 4000, None, 44_100), 1000);
        // Landing exactly, or after (a coarse jump): nothing to drop.
        assert_eq!(frames_to_skip(4000, 4000, None, 44_100), 0);
        assert_eq!(frames_to_skip(4000, 5000, None, 44_100), 0);
        // In the units of a time base of 1/1000 s: 100 ms is 4410 frames at 44.1 kHz.
        let millis = TimeBase::new(1, 1000);
        assert_eq!(frames_to_skip(1100, 1000, Some(millis), 44_100), 4410);
        // A demuxer that lands more than half a minute early is not trimmed: it would skip a
        // whole stretch of the song.
        assert_eq!(frames_to_skip(60 * 44_100, 0, None, 44_100), 0);
    }

    #[test]
    fn a_failed_accurate_seek_is_retried_coarse() {
        let mut modes = Vec::new();
        let result = seek_with_fallback(|mode| {
            modes.push(mode);
            match mode {
                SeekMode::Accurate => Err(SymphoniaError::SeekError(
                    symphonia::core::errors::SeekErrorKind::OutOfRange,
                )),
                SeekMode::Coarse => Ok(()),
            }
        });
        assert!(result.is_ok());
        assert_eq!(modes, vec![SeekMode::Accurate, SeekMode::Coarse]);
    }

    #[test]
    fn a_jump_beyond_the_end_is_not_a_failure() {
        let eof = SymphoniaError::IoError(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "end of stream",
        ));
        assert!(is_past_the_end(&eof));
        let out_of_range = SymphoniaError::SeekError(symphonia::core::errors::SeekErrorKind::OutOfRange);
        assert!(is_past_the_end(&out_of_range));
        let broken = SymphoniaError::IoError(std::io::Error::other("boom"));
        assert!(!is_past_the_end(&broken));
    }

    #[test]
    fn an_accurate_seek_that_works_is_not_repeated() {
        let mut calls = 0;
        assert!(
            seek_with_fallback(|_| {
                calls += 1;
                Ok(())
            })
            .is_ok()
        );
        assert_eq!(calls, 1);
    }

    #[test]
    fn if_both_seeks_fail_the_error_comes_out() {
        let result = seek_with_fallback::<()>(|_| {
            Err(SymphoniaError::SeekError(
                symphonia::core::errors::SeekErrorKind::Unseekable,
            ))
        });
        assert!(result.is_err());
    }

    /// `stop` on a thread that already left reaps it: it stays finished.
    #[test]
    fn stop_reaps_a_thread_that_already_left() {
        let done = Arc::new(AtomicBool::new(true));
        let join = std::thread::spawn(|| {});
        let mut handle = DecoderHandle {
            cancel: Arc::new(AtomicBool::new(false)),
            http: Arc::new(Mutex::new(None)),
            join: Some(join),
            done,
        };
        handle.stop();
        assert!(handle.is_finished());
    }

    /// `stop` waits only a moment for a thread that ignores the cancel (a socket read
    /// outlives it) and leaves it running without blocking: `is_finished` stays `false`
    /// until the thread really leaves instead of claiming it is gone.
    #[test]
    fn stop_does_not_wait_for_a_stuck_thread_and_stays_truthful() {
        let cancel = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicBool::new(false));
        let thread_cancel = Arc::clone(&cancel);
        let thread_done = Arc::clone(&done);
        let join = std::thread::spawn(move || {
            let _set_done = DoneOnExit(thread_done);
            while !thread_cancel.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(10));
            }
            // Keeps running past the stop, like a socket read outliving the cancel.
            std::thread::sleep(Duration::from_secs(60));
        });
        let mut handle = DecoderHandle {
            cancel,
            http: Arc::new(Mutex::new(None)),
            join: Some(join),
            done,
        };

        let started = Instant::now();
        handle.stop();
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "stop blocked for {:?}",
            started.elapsed()
        );
        assert!(!handle.is_finished());
        // A second stop (what `Drop` does) does not wait again.
        handle.stop();
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the second stop blocked for {:?}",
            started.elapsed()
        );
        assert!(!handle.is_finished());
    }

    #[test]
    fn an_expired_url_keeps_its_recognisable_message() {
        let io = SymphoniaError::IoError(std::io::Error::other(crate::SOURCE_EXPIRED_MESSAGE));
        let message = describe("error leyendo el archivo", &io, None);
        assert_eq!(message, crate::SOURCE_EXPIRED_MESSAGE);
        assert!(crate::is_source_expired(&message));

        // A demuxer that lost the reason: the download knows it.
        let vague = describe("no se pudo leer", &"no suitable format reader found", Some(crate::SOURCE_EXPIRED_MESSAGE.into()));
        assert!(crate::is_source_expired(&vague));

        let other = describe("error leyendo el archivo", &"HTTP 500", None);
        assert!(!crate::is_source_expired(&other));
        assert!(other.contains("HTTP 500"));
    }

    #[test]
    fn opus_gets_its_own_clear_error() {
        let params = CodecParameters { codec: CODEC_TYPE_OPUS, ..CodecParameters::default() };
        let message = decoder_error(&params, &"no suitable decoder");
        assert_eq!(
            message,
            "el audio está en Opus, un formato que el reproductor aún no soporta"
        );

        // Anything else keeps the underlying error.
        let params = CodecParameters {
            codec: symphonia::core::codecs::CODEC_TYPE_FLAC,
            ..CodecParameters::default()
        };
        let message = decoder_error(&params, &"HTTP 500");
        assert!(message.contains("HTTP 500"), "{message}");
        assert!(!message.contains("Opus"), "{message}");
    }

    #[test]
    fn codecs_get_their_plain_names() {
        let params = CodecParameters {
            codec: symphonia::core::codecs::CODEC_TYPE_FLAC,
            ..CodecParameters::default()
        };
        assert_eq!(codec_name(&params), "FLAC");
        let params = CodecParameters {
            codec: symphonia::core::codecs::CODEC_TYPE_MP3,
            ..CodecParameters::default()
        };
        assert_eq!(codec_name(&params), "MP3");
        assert_eq!(codec_name(&CodecParameters::default()), "desconocido");
    }

    #[test]
    fn planes_are_fitted_to_the_channel_count() {
        let mono = vec![vec![1.0, 2.0]];
        let stereo = fit_channels(mono, 2);
        assert_eq!(stereo, vec![vec![1.0, 2.0], vec![1.0, 2.0]]);

        let stereo = vec![vec![1.0, 2.0], vec![3.0, 4.0]];
        let mono = fit_channels(stereo, 1);
        assert_eq!(mono, vec![vec![2.0, 3.0]]);
    }

    /// A fragmented MP4 (the format YouTube sends) plays, and the state says so.
    ///
    /// It needs a socket, so it is ignored by default. Run it by hand with
    /// `cargo test -p play-audio -- --ignored`.
    #[test]
    #[ignore]
    fn a_fragmented_mp4_plays_over_http() {
        let server = testing::serve(testing::fixture("fragmented.m4a"));

        let shared = Arc::new(Shared::new(44_100.0));
        let epoch = shared.queue.reset();
        shared.set_state(State::Loading);

        let mut handle = spawn(
            shared.clone(),
            Source {
                url: server.url.clone(),
                headers: Vec::new(),
                content_length: None,
                gain_db: 0.0,
            }
            .into(),
            epoch,
            Duration::ZERO,
            44_100,
            2,
            false,
        )
        .expect("el decodificador arranca");

        // The audio arrives and the engine says it is playing.
        let deadline = Instant::now() + Duration::from_secs(30);
        while shared.state() != State::Playing {
            assert!(
                Instant::now() < deadline,
                "el audio nunca llegó: {:?}",
                events(&shared)
            );
            std::thread::sleep(Duration::from_millis(50));
        }

        // The audio is not silence.
        let (samples, frames) = shared.queue.take(44_100);
        assert!(frames > 0, "no llegó audio");
        assert!(
            samples.iter().any(|sample| sample.abs() > 0.01),
            "el audio llegó mudo"
        );

        // The duration of the file is known.
        let duration = events(&shared).iter().find_map(|event| match event {
            crate::Event::Duration(duration) => Some(*duration),
            _ => None,
        });
        assert_eq!(
            duration,
            Some(Duration::from_millis(2000)),
            "duración incorrecta"
        );

        // Nothing went wrong on the way.
        let errors: Vec<String> = events(&shared)
            .iter()
            .filter_map(|event| match event {
                crate::Event::Error(message) => Some(message.clone()),
                _ => None,
            })
            .collect();
        assert!(errors.is_empty(), "hubo errores: {errors:?}");

        handle.stop();
    }

    /// A jump works with a fragmented MP4 too.
    ///
    /// It needs a socket, so it is ignored by default. Run it by hand with
    /// `cargo test -p play-audio -- --ignored`.
    #[test]
    #[ignore]
    fn a_fragmented_mp4_can_be_jumped() {
        let server = testing::serve(testing::fixture("fragmented.m4a"));

        let shared = Arc::new(Shared::new(44_100.0));
        let epoch = shared.queue.reset();
        shared.set_state(State::Loading);

        let mut handle = spawn(
            shared.clone(),
            Source {
                url: server.url.clone(),
                headers: Vec::new(),
                content_length: None,
                gain_db: 0.0,
            }
            .into(),
            epoch,
            Duration::ZERO,
            44_100,
            2,
            false,
        )
        .expect("el decodificador arranca");

        // The decoder takes the jump in its first round: the audio comes from the middle.
        let epoch = shared.queue.reset();
        shared.request_seek(epoch, Duration::from_secs(1));

        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let (_, frames) = shared.queue.take(44_100);
            if frames > 0 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "el salto no trajo audio: {:?}",
                events(&shared)
            );
            std::thread::sleep(Duration::from_millis(50));
        }

        let errors: Vec<String> = events(&shared)
            .iter()
            .filter_map(|event| match event {
                crate::Event::Error(message) => Some(message.clone()),
                _ => None,
            })
            .collect();
        assert!(errors.is_empty(), "hubo errores: {errors:?}");

        handle.stop();
    }

    /// The events the engine has reported so far.
    fn events(shared: &Shared) -> Vec<crate::Event> {
        shared
            .events
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
    }
}
