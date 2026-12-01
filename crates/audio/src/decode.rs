//! The decoder thread.
//!
//! Symphonia demuxes and decodes, rubato converts the sample rate when the file and the device
//! disagree, and the result goes into the queue for the device callback to pick up.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Async, FixedAsync, Resampler, SincInterpolationParameters};
use symphonia::core::audio::AudioBufferRef;
use symphonia::core::codecs::DecoderOptions;
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::{MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia::core::units::Time;

use crate::http::HttpSource;
use crate::queue::Block;
use crate::{Shared, Source, dsp};

/// How many frames the resampler produces at a time.
const RESAMPLE_CHUNK: usize = 1024;

/// A running decoder. Dropping it does not stop the thread; call `stop`.
pub struct DecoderHandle {
    cancel: Arc<AtomicBool>,
    /// The download of the decoder, once it has one: cancelling it wakes a thread blocked on the
    /// network instead of leaving it until the stall timeout.
    http: Arc<Mutex<Option<crate::http::CancelHandle>>>,
    join: Option<JoinHandle<()>>,
}

impl DecoderHandle {
    /// Whether the thread is gone: the file ended, it failed, or it was stopped. The audio it
    /// already queued may still be playing, but nothing will read a seek request any more.
    pub fn is_finished(&self) -> bool {
        self.join.as_ref().is_none_or(|join| join.is_finished())
    }

    /// Asks the decoder to stop as soon as it can.
    pub fn stop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        if let Some(http) = self.http.lock().unwrap_or_else(|err| err.into_inner()).take() {
            http.cancel();
        }
        self.join.take();
    }
}

impl Drop for DecoderHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Starts a decoder for `source`. It begins at `start` (zero is the beginning of the track), and
/// its audio belongs to `epoch`.
pub fn spawn(
    shared: Arc<Shared>,
    source: Source,
    epoch: u64,
    start: Duration,
    device_rate: u32,
    device_channels: usize,
) -> Result<DecoderHandle, String> {
    let cancel = Arc::new(AtomicBool::new(false));
    let http = Arc::new(Mutex::new(None));
    let thread_cancel = Arc::clone(&cancel);
    let thread_http = Arc::clone(&http);
    let join = std::thread::Builder::new()
        .name("atic-audio-decode".into())
        .spawn(move || {
            let decoder = AudioDecoder {
                shared,
                device_rate,
                device_channels,
            };
            decoder.run(source, epoch, start, thread_cancel, thread_http);
        })
        .map_err(|err| format!("no se pudo iniciar el decodificador: {err}"))?;
    Ok(DecoderHandle {
        cancel,
        http,
        join: Some(join),
    })
}

struct AudioDecoder {
    shared: Arc<Shared>,
    device_rate: u32,
    device_channels: usize,
}

impl AudioDecoder {
    fn run(
        &self,
        source: Source,
        mut epoch: u64,
        start: Duration,
        cancel: Arc<AtomicBool>,
        http_slot: Arc<Mutex<Option<crate::http::CancelHandle>>>,
    ) {
        let progress = self.shared.clone();
        let http = match HttpSource::new(
            &source.url,
            &source.headers,
            source.content_length,
            move || {
                progress.note_progress();
            },
        ) {
            Ok(http) => http,
            Err(err) => {
                self.shared.report_error(err.to_string());
                return;
            }
        };
        let cancel_http = http.cancel_handle();
        // The engine can stop this thread even while it is blocked on the network.
        *http_slot.lock().unwrap_or_else(|err| err.into_inner()) = Some(cancel_http.clone());
        log::debug!("decoder: source ready");

        let mut hint = Hint::new();
        if let Some(extension) = guess_extension(&source.url) {
            hint.with_extension(&extension);
        }

        let stream = MediaSourceStream::new(Box::new(http), MediaSourceStreamOptions::default());
        let probed = symphonia::default::get_probe().format(
            &hint,
            stream,
            &FormatOptions::default(),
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
                let message = describe("no se pudo leer el archivo de audio", &err, cancel_http.failure());
                cancel_http.cancel();
                self.shared.report_error(message);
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
                    cancel_http.cancel();
                    self.shared
                        .report_error("el archivo no tiene pistas de audio".into());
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

        if let (Some(frames), Some(rate)) = (params.n_frames, params.sample_rate)
            && rate > 0
        {
            let duration = Duration::from_secs_f64(frames as f64 / rate as f64);
            self.shared.push_event(crate::Event::Duration(duration));
        }

        let mut decoder =
            match symphonia::default::get_codecs().make(&params, &DecoderOptions::default()) {
                Ok(decoder) => decoder,
                Err(err) => {
                    cancel_http.cancel();
                    self.shared
                        .report_error(format!("no se pudo crear el decodificador: {err}"));
                    return;
                }
            };

        let mut resampler: Option<Async<f32>> = None;
        let mut pending: Vec<f32> = Vec::new();
        let mut pending_frames = 0usize;
        let mut interleaved: Vec<f32> = Vec::new();
        let mut block: Vec<f32> = Vec::new();
        let mut started = false;
        let mut failed = false;
        // Where this decoder was asked to begin: it is applied like a jump, before the first
        // packet. A jump the app requests later takes precedence.
        let mut first_seek = (!start.is_zero()).then_some(start);

        loop {
            if cancel.load(Ordering::Relaxed) {
                break;
            }

            // Did the app ask to jump somewhere?
            let first_seek = first_seek.take().map(|target| (epoch, target));
            if let Some((new_epoch, target)) = self.shared.take_seek().or(first_seek) {
                epoch = new_epoch;
                match seek(&mut format, target) {
                    Ok(()) => {
                        decoder.reset();
                        resampler = None;
                        pending.clear();
                        pending_frames = 0;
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
                        self.shared.report_error(describe(
                            &format!("no se pudo saltar a {target:?}"),
                            &err,
                            cancel_http.failure(),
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
                    break;
                }
                Err(err) => {
                    if cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    failed = true;
                    self.shared.report_error(describe(
                        "error leyendo el archivo",
                        &err,
                        cancel_http.failure(),
                    ));
                    break;
                }
            };

            if packet.track_id() != track_id {
                continue;
            }

            // The track is moving forward: the engine knows it is not stuck.
            self.shared.note_progress();

            let decoded = match decoder.decode(&packet) {
                Ok(decoded) => decoded,
                Err(err) => {
                    // A single broken packet is not the end of the song.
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

            if file_rate == self.device_rate {
                block.clear();
                dsp::remix(
                    &interleaved,
                    file_channels,
                    self.device_channels,
                    &mut block,
                );
                let frames = block.len() / self.device_channels;
                if !self.push(epoch, std::mem::take(&mut block), frames, &mut started) {
                    if cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                }
                continue;
            }

            if resampler.is_none() {
                match Async::<f32>::new_sinc(
                    self.device_rate as f64 / file_rate as f64,
                    1.0,
                    &SincInterpolationParameters::default(),
                    RESAMPLE_CHUNK,
                    file_channels,
                    FixedAsync::Output,
                ) {
                    Ok(created) => resampler = Some(created),
                    Err(err) => {
                        self.shared
                            .report_error(format!("no se pudo crear el conversor de audio: {err}"));
                        break;
                    }
                }
            }

            let resampler = resampler.as_mut().expect("the resampler is there");
            pending.extend_from_slice(&interleaved);
            pending_frames += frames;

            let mut stale = false;
            loop {
                let needed = resampler.input_frames_next();
                if pending_frames < needed {
                    break;
                }
                let out_frames = resampler.output_frames_next();
                let mut resampled = vec![0.0f32; out_frames * file_channels];
                {
                    let input = InterleavedSlice::new(&pending, file_channels, pending_frames)
                        .expect("the input buffer has the frames it should");
                    let mut output =
                        InterleavedSlice::new_mut(&mut resampled, file_channels, out_frames)
                            .expect("the output buffer has the frames it should");
                    if let Err(err) = resampler.process_into_buffer(&input, &mut output, None) {
                        self.shared.report_error(format!(
                            "no se pudo convertir la tasa de muestreo: {err}"
                        ));
                        stale = true;
                        break;
                    }
                }
                pending.drain(..needed * file_channels);
                pending_frames -= needed;

                block.clear();
                dsp::remix(&resampled, file_channels, self.device_channels, &mut block);
                let frames = block.len() / self.device_channels;
                if !self.push(epoch, std::mem::take(&mut block), frames, &mut started) {
                    stale = true;
                    break;
                }
            }

            if stale {
                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        }

        cancel_http.cancel();
        self.shared.queue.finish(epoch);

        if !failed && !started && !cancel.load(Ordering::Relaxed) {
            // The file ended without giving a single sample of audio: the app would wait forever.
            self.shared
                .report_error("el archivo no tiene audio que reproducir".into());
        }
    }

    /// Hands a block of audio to the device. Returns false when the block was too old.
    fn push(&self, epoch: u64, samples: Vec<f32>, frames: usize, started: &mut bool) -> bool {
        if frames == 0 {
            return true;
        }
        let block = Block {
            samples,
            frames,
            channels: self.device_channels,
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

/// Moves the demuxer to `target`.
fn seek(format: &mut Box<dyn FormatReader>, target: Duration) -> Result<(), SymphoniaError> {
    let seconds = target.as_secs_f64();
    let time = Time::new(seconds as u64, seconds.fract());
    seek_with_fallback(|mode| {
        format
            .seek(
                mode,
                SeekTo::Time {
                    time,
                    track_id: None,
                },
            )
            .map(|_| ())
    })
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
fn seek_with_fallback(
    mut attempt: impl FnMut(SeekMode) -> Result<(), SymphoniaError>,
) -> Result<(), SymphoniaError> {
    match attempt(SeekMode::Accurate) {
        Ok(()) => Ok(()),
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

/// Guesses the container from the extension of the URL.
fn guess_extension(url: &str) -> Option<String> {
    const KNOWN: [&str; 7] = ["m4a", "mp4", "m4b", "m4v", "mov", "aac", "mp3"];
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let extension = path
        .rsplit('/')
        .next()?
        .rsplit_once('.')
        .map(|(_, ext)| ext)?;
    let extension = extension.to_ascii_lowercase();
    if KNOWN.contains(&extension.as_str()) {
        Some(extension)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::State;
    use crate::testing;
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
        let result = seek_with_fallback(|_| {
            Err(SymphoniaError::SeekError(
                symphonia::core::errors::SeekErrorKind::Unseekable,
            ))
        });
        assert!(result.is_err());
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
            },
            epoch,
            Duration::ZERO,
            44_100,
            2,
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
            },
            epoch,
            Duration::ZERO,
            44_100,
            2,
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
