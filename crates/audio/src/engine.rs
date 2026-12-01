//! The engine's brain: it owns the decoder and reacts to what the app asks for and to what the
//! output device does.
//!
//! The device itself sits behind the [`Output`] trait, so the whole thing runs in the tests with
//! no sound card.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use crate::{decode, dsp, state, Command, Shared, State, Track, TrackChange, LOAD_TIMEOUT};

/// How the device wants its audio.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Format {
    pub rate: u32,
    pub channels: usize,
}

/// What happened to the output device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeviceChange {
    /// There is a (new) device now, in this format.
    Rebuilt(Format),
    /// There is no device. The message says why, in words the app can show.
    Lost(String),
}

/// The sound card, as far as the engine is concerned.
pub trait Output {
    /// Start (or resume) sending audio to the device.
    fn play(&mut self);
    /// Stop sending audio, keeping the device open.
    fn pause(&mut self);
    /// Called on every round of the engine. Says if the device changed since the last time.
    fn poll(&mut self) -> Option<DeviceChange>;
    /// Use another device (`None`: the system default). The change is announced by a later
    /// `poll`, like any other change of device.
    fn select_device(&mut self, id: Option<String>);
    /// Try to run the device at `rate`. When it can, the stream is rebuilt and the new format
    /// comes back (the audio queued for the old one is no good any more). `None` leaves the
    /// device as it was.
    fn negotiate_rate(&mut self, rate: u32) -> Option<Format>;
}

/// What to do when the device comes back after it was lost.
struct Parked {
    /// Where the track was.
    at: Duration,
    /// Whether it was playing (otherwise it was paused).
    play: bool,
}

pub struct Engine<O: Output> {
    shared: Arc<Shared>,
    output: O,
    format: Format,
    decoder: Option<decode::DecoderHandle>,
    /// The track that is loaded, kept after it ended or failed so it can be started again.
    track: Option<Track>,
    /// Whether the device was already asked to run at the rate of this track (it either did or
    /// it could not): asking again would only start the track over.
    rate_tried: bool,
    /// Whether the clock runs: the track is playing, or about to.
    running: bool,
    /// Whether there is an output device to play on.
    device_ok: bool,
    /// What to resume when the device returns.
    parked: Option<Parked>,
    /// The epoch the queue is on: new decoders with another epoch are stale.
    epoch: u64,
    /// The next track, decoded ahead while the current one plays.
    pending: Option<Pending>,
    /// A crossfade melting into the preloaded track.
    fading: Option<Fading>,
    /// Preloaded head not yet in the queue (the queue was full): pumped a block at a time so
    /// the engine loop never blocks on a full queue.
    carry: Vec<f32>,
    /// Skipped song time inside `carry`: `(wall offset from the carry start, skip)` pairs.
    carry_skips: VecDeque<(u64, Duration)>,
    /// Whether `carry` plus what is queued is the whole next track (no continuing decoder).
    carry_complete: bool,
    /// When the queue drained while a preload was still decoding: the end waits this long for
    /// it before giving up and reporting `Ended`.
    takeover_wait: Option<std::time::Instant>,
}

/// The next track, as far as the handover knows it.
struct Pending {
    track: Track,
    tag: u64,
    state: PendingState,
}

enum PendingState {
    /// A worker decodes the start; its outcome lands in the slot.
    Waiting(Arc<Mutex<Option<PreloadOutcome>>>, Arc<AtomicBool>),
    /// The start is decoded and ready to splice in.
    Ready(ReadyTrack),
    /// Probing it failed: at the end of the current track it is quietly dropped and the track
    /// ends normally.
    Failed,
    /// Remembered while there is no device: a worker starts when one returns.
    Parked,
}

/// What the background worker reports.
type PreloadOutcome = Result<decode::Preloaded, String>;

/// The start of the next track, decoded ahead at the device rate and channel count.
struct ReadyTrack {
    format: crate::PlayedFormat,
    duration: Option<Duration>,
    /// First seconds of the track (interleaved, device channels).
    head: Vec<f32>,
    /// Wall frames in `head`.
    head_frames: usize,
    /// Song time `head` covers (where the continuing decoder starts).
    head_song: Duration,
    /// Skipped song time inside `head`: `(wall offset, skip)` pairs, rebased as the engine
    /// queues the head in blocks.
    head_skips: Vec<(u64, Duration)>,
    /// Whether `head` is the whole track (no continuing decoder needed).
    complete: bool,
    /// The preloader wants another device rate (native-rate mode): no gapless splice.
    needs_rate_switch: bool,
}

/// A crossfade in progress: the tail of the old track was mixed with the head of the new one
/// and queued; the clock still shows the old track until it reaches its end.
struct Fading {
    track: Track,
    tag: u64,
    format: crate::PlayedFormat,
    duration: Option<Duration>,
    /// Total length of the old track: the switch happens when the clock reaches it.
    old_duration: Duration,
    /// Where the new track's clock starts when the fade ends (the overlap length).
    overlap_song: Duration,
    /// Where the continuing decoder of the new track starts (`head_song` of the preload).
    resume_song: Duration,
    /// Whether the preload held the whole new track (no continuing decoder).
    complete: bool,
}

/// Runs the engine until the app drops the player.
pub fn run<O: Output>(mut engine: Engine<O>, commands: mpsc::Receiver<Command>) {
    loop {
        engine.tick();
        match commands.recv_timeout(Duration::from_millis(50)) {
            Ok(command) => engine.handle(command),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    engine.stop_decoder();
    engine.cancel_preload();
}

impl<O: Output> Engine<O> {
    /// `failure` is why there is no device to start with, if that is the case.
    pub fn new(shared: Arc<Shared>, output: O, format: Format, failure: Option<String>) -> Self {
        let engine = Engine {
            shared,
            output,
            format,
            decoder: None,
            track: None,
            rate_tried: false,
            running: false,
            device_ok: failure.is_none(),
            parked: None,
            epoch: 0,
            pending: None,
            fading: None,
            carry: Vec::new(),
            carry_skips: VecDeque::new(),
            carry_complete: false,
            takeover_wait: None,
        };
        engine.shared.set_output_channels(format.channels);
        if let Some(message) = failure {
            engine.shared.report_error(message);
        }
        engine
    }

    /// One round of upkeep: the device, the end of the track, a stuck load, a lost seek.
    pub fn tick(&mut self) {
        if let Some(change) = self.output.poll() {
            self.device_changed(change);
        }

        // The decoder found a file whose rate is not the device's and asks to try that rate.
        if let Some(rate) = self.shared.take_rate_request() {
            self.switch_rate(rate);
        }

        // A preloader finished probing the next track: keep it or drop its failure quietly.
        self.poll_preload();
        // Keep pushing preloaded audio that did not fit the queue at once.
        self.pump_carry();

        // A crossfade melting: the old clock reached its end, so the new track takes over.
        self.poll_fade_end();
        // About to run out: melt into the preloaded track instead of ending.
        self.maybe_start_crossfade();

        // Did the song finish? Only a track that was playing can end: an error also empties the
        // queue, and that must not start the next song. A preloaded track takes over instead.
        if self.running
            && self.shared.state() == State::Playing
            && self.shared.queue.is_drained()
            && self.fading.is_none()
            && !self.take_over_gapless()
        {
            self.shared.set_state(state::next(self.shared.state(), state::Change::Ended));
            self.shared.set_clock_running(false);
            self.running = false;
        }

        // Is the load stuck? The engine must never stay in `Loading` silently.
        if self.shared.state() == State::Loading && self.shared.since_progress() > LOAD_TIMEOUT {
            self.stop_decoder();
            self.shared.report_error("la carga se tardó demasiado: no llegó el audio a tiempo".into());
        }

        // A seek that arrived just as the decoder was leaving would never be read: start over
        // at that position.
        if self.decoder.as_ref().is_some_and(|decoder| decoder.is_finished())
            && let Some((_, to)) = self.shared.take_seek()
        {
            let loading = self.is_stopped();
            self.restart(to, loading);
        }
    }

    pub fn handle(&mut self, command: Command) {
        // The choice of device is for the output to take, with a device or without one.
        if let Command::SetDevice(id) = command {
            self.output.select_device(id);
            return;
        }
        if !self.device_ok {
            self.handle_without_device(command);
            return;
        }
        match command {
            Command::Load(source, start) => self.load(Track::from(source), start),
            Command::LoadTrack(track, start) => self.load(track, start),
            Command::SetDevice(_) => {}
            Command::Preload(track, tag) => self.preload(track, tag),
            Command::ClearPreload => self.clear_preload(),
            Command::ApplySpeed => self.apply_speed(),
            Command::Play => self.play(),
            Command::Pause => {
                // There is nothing to pause once the track ended or failed.
                if self.is_stopped() {
                    return;
                }
                self.output.pause();
                self.shared.set_clock_running(false);
                self.shared.set_audible(false);
                self.shared.set_state(state::next(self.shared.state(), state::Change::Pause));
                self.running = false;
            }
            Command::Stop => self.stop(),
            Command::Seek(to) => self.seek(to),
        }
    }

    /// Starts a new track, from `start`.
    fn load(&mut self, track: Track, start: Duration) {
        self.stop_decoder();
        self.cancel_preload();
        self.shared.clear_track_changes();
        self.fading = None;
        self.carry.clear();
        self.carry_skips.clear();
        self.carry_complete = false;
        self.shared.clear_format();
        self.shared.clear_track_duration();
        self.shared.set_normalization(track.gain_db(), track.peak());
        self.shared.reset_track_meters();
        self.shared.set_is_stream(matches!(track, Track::Http { .. }));
        self.shared.clear_resume_at();
        self.track = Some(track);
        self.rate_tried = false;
        self.restart(start, true);
    }

    /// The track ended, or failed and went back to idle: nothing is playing and nothing is
    /// queued.
    fn is_stopped(&self) -> bool {
        matches!(self.shared.state(), State::Ended | State::Idle)
    }

    fn stop_decoder(&mut self) {
        if let Some(mut handle) = self.decoder.take() {
            handle.stop();
        }
    }

    fn stop(&mut self) {
        self.stop_decoder();
        self.cancel_preload();
        self.shared.clear_track_changes();
        self.fading = None;
        self.carry.clear();
        self.carry_skips.clear();
        self.carry_complete = false;
        self.shared.clear_format();
        self.shared.clear_track_duration();
        self.track = None;
        self.parked = None;
        self.shared.clear_resume_at();
        self.shared.reset_queue();
        self.shared.set_clock_running(false);
        self.shared.seek_clock(Duration::ZERO);
        self.shared.set_state(State::Idle);
        self.running = false;
        self.shared.set_audible(false);
        self.output.pause();
    }

    /// Plays. After the end it starts over; after an error it tries again from where it stopped.
    fn play(&mut self) {
        if self.track.is_none() {
            return;
        }
        match self.shared.state() {
            State::Ended => {
                self.restart(Duration::ZERO, true);
            }
            State::Idle => {
                let at = self.shared.resume_at().unwrap_or(Duration::ZERO);
                self.restart(at, true);
            }
            _ if self.decoder.is_some() => {
                self.output.play();
                self.shared.set_clock_running(true);
                self.running = true;
                // While the track is loading the decoder says when the audio arrives.
                self.shared.set_state(state::next(self.shared.state(), state::Change::Play));
                if self.shared.state() == State::Playing {
                    self.shared.set_audible(true);
                }
            }
            _ => {}
        }
    }

    /// Jumps to `to`. If the decoder is gone (the file ended and only the last seconds were still
    /// queued, or it failed) or the track ended, it starts again at `to`; a track that had ended
    /// plays on from there.
    ///
    /// A manual jump cuts clean: it cancels the preloaded track and any crossfade melting, so
    /// the next natural end will not melt into it.
    fn seek(&mut self, to: Duration) {
        if self.track.is_none() {
            return;
        }
        // A manual jump cuts clean.
        self.cancel_preload();
        self.fading = None;
        self.carry.clear();
        self.carry_skips.clear();
        self.carry_complete = false;
        let decoder_gone = self.decoder.as_ref().is_none_or(|decoder| decoder.is_finished());
        if decoder_gone || self.is_stopped() {
            let loading = self.is_stopped();
            self.restart(to, loading);
            return;
        }
        let epoch = self.shared.reset_queue();
        self.shared.request_seek(epoch, to);
        self.shared.seek_clock(to);
    }

    /// Starts the current track with a new decoder, `start` into it. With `loading` the state goes
    /// through `Loading` and playback starts; otherwise the state stays as it is (a paused track
    /// stays paused). Returns whether the decoder started.
    fn restart(&mut self, start: Duration, loading: bool) -> bool {
        let Some(track) = self.track.clone() else { return false };
        self.stop_decoder();
        if !self.device_ok {
            self.parked = Some(Parked { at: start, play: true });
            return false;
        }
        self.shared.take_seek();
        let epoch = self.shared.reset_queue();
        self.epoch = epoch;
        self.shared.seek_clock(start);
        self.shared.set_clock_running(false);
        if loading {
            self.shared.set_state(State::Loading);
        }
        self.shared.note_progress();

        let negotiate = self.shared.native_rate() && !self.rate_tried;
        match decode::spawn(
            self.shared.clone(),
            track,
            epoch,
            start,
            self.format.rate,
            self.format.channels,
            negotiate,
        ) {
            Ok(handle) => self.decoder = Some(handle),
            Err(err) => {
                self.running = false;
                self.shared.report_error(err);
                return false;
            }
        }

        if self.shared.state() == State::Paused {
            self.output.pause();
            self.running = false;
        } else {
            self.output.play();
            self.shared.set_clock_running(true);
            self.running = true;
        }
        true
    }

    /// A decoder wants the device to run at `rate`, the rate of the track. Asks the output and
    /// starts the track again from where it is: at the new rate when the device took it, or
    /// resampled as before when it did not.
    fn switch_rate(&mut self, rate: u32) {
        self.rate_tried = true;
        // A seek that arrived while the rate was being negotiated is newer than the clock
        // reading: the clock kept running from the seek target, so the position has drifted
        // past it. (`restart` drops a pending seek, which is right for a new track but not
        // here, where it belongs to this one.)
        let at = self
            .shared
            .take_seek()
            .map(|(_, to)| to)
            .unwrap_or_else(|| self.shared.position());
        if let Some(format) = self.output.negotiate_rate(rate) {
            log::debug!("engine: the device now runs at {} Hz", format.rate);
            self.format = format;
            self.shared.set_rate(format.rate);
            self.shared.set_output_channels(format.channels);
        }
        self.restart(at, false);
    }

    /// The output device went away or changed.
    fn device_changed(&mut self, change: DeviceChange) {
        match change {
            DeviceChange::Lost(message) => {
                let state = self.shared.state();
                let at = self.shared.position();
                self.stop_decoder();
                // A melting mix belongs to the old device: drop it, the preload survives.
                self.fading = None;
                self.carry.clear();
                self.carry_skips.clear();
                self.carry_complete = false;
                self.running = false;
                self.device_ok = false;
                let had_track = matches!(state, State::Loading | State::Playing | State::Paused);
                self.parked = (self.track.is_some() && had_track)
                    .then_some(Parked { at, play: state != State::Paused });
                self.shared.report_error(message);
                if state == State::Ended {
                    // The track had already ended: there is nothing to resume from. Forgetting
                    // the end position lets a later `Play` start over instead of seeking back
                    // to the end.
                    self.shared.clear_resume_at();
                }
            }
            DeviceChange::Rebuilt(format) => {
                let state = self.shared.state();
                // Read the position before the clock changes its rate.
                let at = self.shared.position();
                self.format = format;
                self.shared.set_rate(format.rate);
                self.shared.set_output_channels(format.channels);
                let was_ok = self.device_ok;
                self.device_ok = true;
                // Another device may take the rate of the track.
                self.rate_tried = false;
                // A melting mix and anything preloaded belong to the old device: drop the mix
                // and decode the next track ahead again at the new rate.
                self.fading = None;
                self.carry.clear();
                self.carry_skips.clear();
                self.carry_complete = false;
                self.respawn_preload();
                // A preload remembered while there was no device starts now.
                if let Some(pending) = self.pending.take() {
                    match pending.state {
                        PendingState::Parked => self.preload(pending.track, pending.tag),
                        _ => self.pending = Some(pending),
                    }
                }

                if let Some(parked) = self.parked.take() {
                    if !parked.play {
                        self.shared.set_state(State::Paused);
                    }
                    self.restart(parked.at, parked.play);
                } else if was_ok
                    && self.track.is_some()
                    && matches!(state, State::Loading | State::Playing | State::Paused)
                {
                    // Switched to another device while a track was on: whatever was decoded is for
                    // the old format, so decode again from the same place.
                    self.restart(at, false);
                }
            }
        }
    }

    /// Starts decoding the next track in the background while the current one plays.
    ///
    /// Calling it again replaces the pending track. A preload that fails to open is quietly
    /// dropped: the current track then ends normally.
    fn preload(&mut self, track: Track, tag: u64) {
        self.cancel_preload();
        let slot: Arc<Mutex<Option<PreloadOutcome>>> = Arc::new(Mutex::new(None));
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let worker_slot = Arc::clone(&slot);
        let worker_track = track.clone();
        let device_rate = self.format.rate;
        let device_channels = self.format.channels;
        let shared = Arc::clone(&self.shared);
        let spawned = std::thread::Builder::new()
            .name("atic-audio-preload".into())
            .spawn(move || {
                let speed = shared.speed();
                let preserve = shared.preserve_pitch();
                let native = shared.native_rate();
                let skip = shared.skip_silence();
                let outcome = decode::preload_head(
                    &worker_track,
                    device_rate,
                    device_channels,
                    speed,
                    preserve,
                    native,
                    skip,
                    &worker_cancel,
                );
                // Each preload owns its slot: an older worker writes to one nobody reads.
                if let Ok(mut slot) = worker_slot.lock() {
                    *slot = Some(outcome);
                }
            });
        match spawned {
            Ok(_join) => {
                // The thread ends on its own (or on cancel); the handle is dropped: nothing
                // here may block the engine loop waiting for it.
            }
            Err(err) => {
                log::warn!("preload: no se pudo iniciar: {err}");
                self.pending = Some(Pending { track, tag, state: PendingState::Failed });
                return;
            }
        }
        self.pending = Some(Pending { track, tag, state: PendingState::Waiting(slot, cancel) });
    }

    /// Forgets the preloaded track, if any. The current track plays on to a normal end.
    fn clear_preload(&mut self) {
        self.cancel_preload();
    }

    /// Cancels the pending preload: its worker is asked to stop and its outcome is dropped.
    /// A manual `Load`, `Stop` or `Seek` calls this, so the jump cuts clean.
    fn cancel_preload(&mut self) {
        if let Some(pending) = self.pending.take()
            && let PendingState::Waiting(_, cancel) = pending.state
        {
            cancel.store(true, Ordering::Relaxed);
        }
        self.takeover_wait = None;
    }

    /// Decodes the pending track ahead again (same song, new device rate or speed): drops the
    /// head baked for the old setup and starts a fresh worker. A failed or parked preload is
    /// left alone.
    fn respawn_preload(&mut self) {
        let next = self.pending.take().and_then(|pending| match pending.state {
            PendingState::Waiting(_, cancel) => {
                cancel.store(true, Ordering::Relaxed);
                Some((pending.track, pending.tag))
            }
            PendingState::Ready(_) => Some((pending.track, pending.tag)),
            PendingState::Failed | PendingState::Parked => {
                self.pending = Some(pending);
                None
            }
        });
        if let Some((track, tag)) = next {
            self.preload(track, tag);
        }
    }

    /// A speed (or pitch-preservation) change: the current track restarts where it is with the
    /// new setup. Unlike `Seek` it keeps the pending song, decoded again at the new speed.
    fn apply_speed(&mut self) {
        if self.track.is_none() {
            return;
        }
        let at = self.shared.position();
        self.fading = None;
        self.carry.clear();
        self.carry_skips.clear();
        self.carry_complete = false;
        // The head was baked at the old speed: decode it again.
        if let Some(pending) = self.pending.take() {
            match pending.state {
                PendingState::Waiting(_, cancel) => {
                    cancel.store(true, Ordering::Relaxed);
                    self.preload(pending.track, pending.tag);
                }
                PendingState::Ready(_) => {
                    self.preload(pending.track, pending.tag);
                }
                PendingState::Failed | PendingState::Parked => {
                    self.pending = Some(pending);
                }
            }
        }
        let loading = self.is_stopped();
        self.restart(at, loading);
    }

    /// Takes a finished preloader outcome into the pending track, or drops its failure quietly:
    /// a preload that failed to open only means the current track ends normally.
    fn poll_preload(&mut self) {
        let outcome = match &self.pending {
            Some(Pending { state: PendingState::Waiting(slot, _), .. }) => {
                let Ok(mut slot) = slot.try_lock() else { return };
                slot.take()
            }
            _ => return,
        };
        let Some(outcome) = outcome else { return };
        let Some(pending) = self.pending.take() else { return };
        let (track, tag) = (pending.track, pending.tag);
        match outcome {
            Ok(pre) => {
                self.pending = Some(Pending {
                    track,
                    tag,
                    state: PendingState::Ready(ReadyTrack {
                        format: pre.format,
                        duration: pre.duration,
                        head: pre.head,
                        head_frames: pre.head_frames,
                        head_song: pre.head_song,
                        head_skips: pre.head_skips,
                        complete: pre.complete,
                        needs_rate_switch: pre.needs_rate_switch,
                    }),
                });
            }
            Err(message) => {
                // A cancelled worker is not a failure of the track; a fresh preload is on its
                // way (or the jump that cancelled it made it stale).
                if message != "precarga cancelada" {
                    log::warn!("preload: {message}");
                }
                self.pending = Some(Pending { track, tag, state: PendingState::Failed });
            }
        }
    }

    /// Pushes preloaded audio that did not fit the queue at the handover, a block at a time, so
    /// the engine loop never blocks on a full queue. Finishes the track once a complete head is
    /// fully queued.
    fn pump_carry(&mut self) {
        while !self.carry.is_empty() {
            let channels = self.format.channels.max(1);
            let frames = (self.carry.len() / channels).min(2048);
            if frames == 0 {
                self.carry.clear();
                self.carry_skips.clear();
                break;
            }
            // The skips inside this block: only a queued block owns its skip.
            let mut block_skip = Duration::ZERO;
            let mut taken = 0usize;
            for (i, &(offset, amount)) in self.carry_skips.iter().enumerate() {
                if offset >= frames as u64 {
                    break;
                }
                block_skip += amount;
                taken = i + 1;
            }
            let block = crate::queue::Block {
                samples: self.carry[..frames * channels].to_vec(),
                frames,
                channels,
                skip: block_skip,
            };
            if !self.shared.queue.try_push(self.epoch, block) {
                break;
            }
            self.carry.drain(..frames * channels);
            self.carry_skips.drain(..taken);
            for entry in self.carry_skips.iter_mut() {
                entry.0 -= frames as u64;
            }
        }
        if self.carry.is_empty() && self.carry_complete {
            self.carry_complete = false;
            self.shared.queue.finish(self.epoch);
        }
    }

    /// Pushes `head` (interleaved, device channels) into the queue without blocking, attaching
    /// the skipped song time in `skips` (`(wall offset, skip)` pairs) to the blocks where the
    /// silences were. What does not fit waits in `carry` (with its skips rebased to it).
    fn push_head_skipped(&mut self, head: &[f32], skips: &[(u64, Duration)]) {
        let channels = self.format.channels.max(1);
        let frames_total = head.len() / channels;
        let base = self.carry.len() / channels;
        let mut at = 0usize;
        let mut pending: VecDeque<(u64, Duration)> = skips.iter().copied().collect();
        while at < frames_total {
            let frames = (frames_total - at).min(2048);
            let mut block_skip = Duration::ZERO;
            while let Some(&(offset, _)) = pending.front() {
                if offset >= (at + frames) as u64 {
                    break;
                }
                let (offset, amount) = pending.pop_front().expect("the skip was there");
                if offset >= at as u64 {
                    block_skip += amount;
                }
            }
            let block = crate::queue::Block {
                samples: head[at * channels..(at + frames) * channels].to_vec(),
                frames,
                channels,
                skip: block_skip,
            };
            if !self.shared.queue.try_push(self.epoch, block) {
                break;
            }
            at += frames;
        }
        self.carry.extend_from_slice(&head[at * channels..]);
        self.carry_skips.extend(
            pending.into_iter().map(|(offset, amount)| (offset - at as u64 + base as u64, amount)),
        );
    }

    /// The current track drained while a preload was ready: splice it in with no gap and no
    /// device restart. Returns whether the end was handled (otherwise the caller reports
    /// `Ended`). A stale preload failure is dropped and the track ends normally.
    fn take_over_gapless(&mut self) -> bool {
        let pending = match self.pending.take() {
            Some(pending) => pending,
            None => return false,
        };
        match pending.state {
            PendingState::Waiting(slot, cancel) => {
                // Still decoding: hold the end briefly (the device plays silence meanwhile)
                // instead of cutting to `Ended` before the head arrives.
                let waiting = self.takeover_wait.get_or_insert_with(std::time::Instant::now);
                if waiting.elapsed() < Duration::from_secs(2) {
                    self.pending = Some(Pending { track: pending.track, tag: pending.tag, state: PendingState::Waiting(slot, cancel) });
                    return true;
                }
                self.takeover_wait = None;
                false
            }
            PendingState::Failed => false,
            PendingState::Parked => {
                self.pending = Some(Pending { track: pending.track, tag: pending.tag, state: PendingState::Parked });
                false
            }
            PendingState::Ready(ready) => {
                self.takeover_wait = None;
                if ready.needs_rate_switch {
                    // Native-rate mode and another file rate: a normal transition (the queue is
                    // already empty, so only the decoder startup shows).
                    self.shared.push_track_change(TrackChange { tag: pending.tag, position: Duration::ZERO });
                    self.track = Some(pending.track);
                    self.rate_tried = false;
                    self.shared.clear_format();
                    self.shared.clear_track_duration();
                    let track = self.track.clone().expect("the track is there");
                    self.shared.set_normalization(track.gain_db(), track.peak());
                    self.shared.reset_track_meters();
                    self.shared.set_is_stream(matches!(track, Track::Http { .. }));
                    self.restart(Duration::ZERO, true);
                    true
                } else {
                    self.splice_ready(pending.track, pending.tag, ready, Duration::ZERO);
                    true
                }
            }
        }
    }

    /// Splices a ready preload in at `start_song` (zero for a clean splice, the overlap length
    /// after a crossfade): the queue keeps what it holds, the device is untouched, and the
    /// clock, duration, format and gain become the new track's.
    fn splice_ready(&mut self, track: Track, tag: u64, ready: ReadyTrack, start_song: Duration) {
        self.stop_decoder();
        let epoch = self.shared.reset_queue();
        self.epoch = epoch;
        let generation = self.shared.next_decoder_generation();
        self.shared.set_format(generation, ready.format.clone());
        match ready.duration {
            Some(duration) => self.shared.set_track_duration(duration),
            None => self.shared.clear_track_duration(),
        }
        self.shared.set_normalization(track.gain_db(), track.peak());
        self.shared.reset_track_meters();
        self.shared.set_is_stream(matches!(track, Track::Http { .. }));
        self.shared.seek_clock(start_song);
        self.shared.set_clock_running(true);
        self.shared.push_track_change(TrackChange { tag, position: start_song });
        self.track = Some(track.clone());
        self.rate_tried = true;
        self.running = true;
        self.output.play();
        self.shared.note_progress();
        self.push_head_skipped(&ready.head, &ready.head_skips);
        if ready.complete {
            // The head is the whole track: finish it once it is fully queued.
            self.carry_complete = true;
            self.pump_carry();
        } else {
            self.spawn_continuing(track, ready.head_song);
        }
    }

    /// Starts the decoder that carries on where the preloaded head ends.
    fn spawn_continuing(&mut self, track: Track, from: Duration) {
        match decode::spawn(
            self.shared.clone(),
            track,
            self.epoch,
            from,
            self.format.rate,
            self.format.channels,
            false,
        ) {
            Ok(handle) => self.decoder = Some(handle),
            Err(err) => {
                self.running = false;
                self.shared.report_error(err);
            }
        }
    }

    /// About to run out with a preloaded track and a crossfade set: mix the queued tail with
    /// the preloaded head. Only on a natural end (playing, decoder done, known duration, speed
    /// 1.0); a manual jump cancels the preload first, so it always cuts clean.
    fn maybe_start_crossfade(&mut self) {
        if self.fading.is_some() || !self.running || !self.device_ok {
            return;
        }
        if self.shared.state() != State::Playing {
            return;
        }
        // A stretched tempo would need the overlap in song time, not wall time: keep it
        // gapless instead (documented in `set_crossfade`).
        if (self.shared.speed() - 1.0).abs() > f32::EPSILON {
            return;
        }
        let crossfade = self.shared.crossfade();
        if crossfade.is_zero() {
            return;
        }
        let Some(old_duration) = self.shared.track_duration() else { return };
        let position = self.shared.position();
        let remaining = old_duration.saturating_sub(position);
        if remaining.is_zero() || remaining > crossfade {
            return;
        }
        if !self.decoder.as_ref().is_some_and(|decoder| decoder.is_finished()) {
            return;
        }
        let (head, head_frames, head_song, head_skips, format, duration, tag, track, complete) = match &self.pending {
            Some(Pending { track, tag, state: PendingState::Ready(ready) }) if !ready.needs_rate_switch => (
                ready.head.clone(),
                ready.head_frames,
                ready.head_song,
                ready.head_skips.clone(),
                ready.format.clone(),
                ready.duration,
                *tag,
                track.clone(),
                ready.complete,
            ),
            _ => return,
        };
        if head_frames == 0 {
            return;
        }
        let channels = self.format.channels.max(1);
        let rate = self.format.rate.max(1);
        let (tail, tail_frames, tail_skip) = self.shared.queue.drain_all(channels);
        if tail_frames == 0 {
            return;
        }
        let xfade_frames = (crossfade.as_secs_f64() * rate as f64).round() as usize;
        let overlap = tail_frames.min(head_frames).min(xfade_frames).max(1);
        // The tail beyond the overlap (a short head) plays first, unmixed.
        let tail_extra = tail_frames.saturating_sub(overlap);
        let mut mixed = Vec::new();
        dsp::mix_crossfade(&tail, &head, overlap, channels, &mut mixed);
        let mut queued: Vec<f32> = Vec::with_capacity((tail_extra + overlap) * channels + head.len().saturating_sub(overlap * channels));
        queued.extend_from_slice(&tail[..tail_extra * channels]);
        queued.extend_from_slice(&mixed);
        queued.extend_from_slice(&head[overlap * channels..]);
        // Skips inside what is mixed play out at the fade start (the clock would otherwise lag
        // the song by them); skips past the overlap travel with the queued head, whose tail
        // starts `tail_extra` frames after the overlap.
        let mut head_advance = tail_skip;
        let mut queued_skips = Vec::new();
        for (offset, amount) in head_skips {
            if offset < overlap as u64 {
                head_advance += amount;
            } else {
                queued_skips.push((offset + tail_extra as u64, amount));
            }
        }
        self.shared.advance_clock(head_advance);
        self.push_head_skipped(&queued, &queued_skips);
        let overlap_song = Duration::from_secs_f64(overlap as f64 / rate as f64);
        self.fading = Some(Fading {
            track,
            tag,
            format,
            duration,
            old_duration,
            overlap_song,
            resume_song: head_song,
            complete,
        });
        self.pending = None;
        self.shared.note_progress();
    }

    /// The mixed fade played out (the old clock reached its end): the new track takes over.
    fn poll_fade_end(&mut self) {
        let Some(fading) = self.fading.take() else { return };
        if self.shared.position() < fading.old_duration {
            self.fading = Some(fading);
            return;
        }
        // The new track starts `overlap` in: switch the clock, format, duration and gain.
        let epoch = self.shared.queue.next_epoch_keep();
        self.epoch = epoch;
        self.stop_decoder();
        let generation = self.shared.next_decoder_generation();
        self.shared.set_format(generation, fading.format);
        match fading.duration {
            Some(duration) => self.shared.set_track_duration(duration),
            None => self.shared.clear_track_duration(),
        }
        self.shared.set_normalization(fading.track.gain_db(), fading.track.peak());
        self.shared.reset_track_meters();
        self.shared.set_is_stream(matches!(fading.track, Track::Http { .. }));
        self.shared.seek_clock(fading.overlap_song);
        self.shared.set_clock_running(true);
        self.shared.push_track_change(TrackChange { tag: fading.tag, position: fading.overlap_song });
        self.track = Some(fading.track.clone());
        self.rate_tried = true;
        self.running = true;
        self.output.play();
        self.shared.note_progress();
        if fading.complete {
            self.carry_complete = true;
            self.pump_carry();
        } else {
            self.spawn_continuing(fading.track, fading.resume_song);
        }
    }

    fn load_without_device(&mut self, track: Track, start: Duration) {
        self.stop_decoder();
        self.cancel_preload();
        self.shared.clear_track_changes();
        self.fading = None;
        self.carry.clear();
        self.carry_skips.clear();
        self.carry_complete = false;
        self.shared.clear_format();
        self.shared.clear_track_duration();
        self.shared.set_normalization(track.gain_db(), track.peak());
        self.track = Some(track);
        self.parked = Some(Parked { at: start, play: true });
        self.shared.seek_clock(start);
        self.shared.report_error("no hay salida de audio disponible; se vuelve a intentar cada 2 s".into());
    }

    /// What the app asks for while there is no output device: the engine remembers it and does
    /// it when a device comes back.
    fn handle_without_device(&mut self, command: Command) {
        match command {
            Command::Load(source, start) => self.load_without_device(Track::from(source), start),
            Command::LoadTrack(track, start) => self.load_without_device(track, start),
            Command::SetDevice(_) => {}
            Command::Preload(track, tag) => {
                // No rate to decode at yet: remember the song, decode it when one returns.
                self.cancel_preload();
                self.pending = Some(Pending { track, tag, state: PendingState::Parked });
            }
            Command::ClearPreload => self.cancel_preload(),
            Command::ApplySpeed => {}
            Command::Play => {
                if let Some(parked) = &mut self.parked {
                    parked.play = true;
                } else if self.track.is_some() {
                    // After `Ended` (or with no device from the start) there is nothing
                    // parked: remember to play from where the track stopped, or from the
                    // start, when a device comes back.
                    let at = self.shared.resume_at().unwrap_or(Duration::ZERO);
                    self.parked = Some(Parked { at, play: true });
                }
            }
            Command::Pause => {
                if let Some(parked) = &mut self.parked {
                    parked.play = false;
                }
            }
            Command::Seek(to) => {
                if self.track.is_some() {
                    // A manual jump cuts clean, even without a device.
                    self.cancel_preload();
                    self.shared.seek_clock(to);
                    match &mut self.parked {
                        Some(parked) => parked.at = to,
                        None => self.parked = Some(Parked { at: to, play: true }),
                    }
                }
            }
            Command::Stop => self.stop(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{testing, Event, Source, TrackOptions};
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::rc::Rc;
    use std::time::Instant;

    /// A fake sound card: it records what the engine asks of it, and the tests make it change.
    struct FakeState {
        playing: bool,
        changes: VecDeque<DeviceChange>,
        /// The format the fake device runs at.
        format: Format,
        /// The rates the fake device can be asked for.
        rates: Vec<u32>,
        /// Every device the engine chose.
        selected: Vec<Option<String>>,
        /// Every rate the engine asked for.
        asked: Vec<u32>,
    }

    struct FakeOutput(Rc<RefCell<FakeState>>);

    impl Output for FakeOutput {
        fn play(&mut self) {
            self.0.borrow_mut().playing = true;
        }
        fn pause(&mut self) {
            self.0.borrow_mut().playing = false;
        }
        fn poll(&mut self) -> Option<DeviceChange> {
            self.0.borrow_mut().changes.pop_front()
        }
        fn select_device(&mut self, id: Option<String>) {
            let mut state = self.0.borrow_mut();
            state.selected.push(id);
            // The real output closes the stream and opens the new device on the next poll.
            let format = state.format;
            state.changes.push_back(DeviceChange::Rebuilt(format));
        }
        fn negotiate_rate(&mut self, rate: u32) -> Option<Format> {
            let mut state = self.0.borrow_mut();
            state.asked.push(rate);
            if !state.rates.contains(&rate) {
                return None;
            }
            state.format.rate = rate;
            Some(state.format)
        }
    }

    const RATE: u32 = 44_100;
    /// How many frames the fake device takes per round. A round lasts 5 ms, so this is five
    /// times faster than real time: the 2 s fixture plays in under half a second.
    const FRAMES_PER_ROUND: usize = 1100;

    struct Harness {
        engine: Engine<FakeOutput>,
        shared: Arc<Shared>,
        device: Rc<RefCell<FakeState>>,
        channels: usize,
        /// Every frame the fake device has taken from the queue.
        heard: u64,
        /// The audio itself, for energy and pitch checks.
        samples: Vec<f32>,
        /// Frames taken per round, to spot gaps between tracks.
        rounds: Vec<usize>,
        events: Vec<Event>,
    }

    impl Harness {
        fn new() -> Self {
            Self::with_format(Format { rate: RATE, channels: 2 })
        }

        fn with_format(format: Format) -> Self {
            let shared = Arc::new(Shared::new(format.rate as f64));
            let device = Rc::new(RefCell::new(FakeState {
                playing: false,
                changes: VecDeque::new(),
                format,
                rates: Vec::new(),
                selected: Vec::new(),
                asked: Vec::new(),
            }));
            let engine = Engine::new(shared.clone(), FakeOutput(device.clone()), format, None);
            Harness { engine, shared, device, channels: format.channels, heard: 0, samples: Vec::new(), rounds: Vec::new(), events: Vec::new() }
        }

        fn source(server: &testing::Server) -> Source {
            Source { url: server.url.clone(), headers: Vec::new(), content_length: None, gain_db: 0.0 }
        }

        /// One round: the engine does its upkeep and, if the device is playing, takes audio.
        fn round(&mut self) {
            self.engine.tick();
            if self.device.borrow().playing {
                let mut out = vec![0.0f32; FRAMES_PER_ROUND * self.channels];
                let (frames, skip) = self.shared.queue.take_into(&mut out, self.channels);
                if !skip.is_zero() {
                    self.shared.advance_clock(skip);
                }
                self.shared.render(frames as u64);
                self.heard += frames as u64;
                self.rounds.push(frames);
                self.samples.extend_from_slice(&out[..frames * self.channels]);
            } else {
                self.rounds.push(0);
            }
            self.events.extend(self.shared.events.lock().unwrap().drain(..));
            std::thread::sleep(Duration::from_millis(5));
        }

        fn run_until(&mut self, what: &str, done: impl Fn(&Harness) -> bool) {
            let deadline = Instant::now() + Duration::from_secs(20);
            while !done(self) {
                assert!(Instant::now() < deadline, "se acabó el tiempo esperando: {what}\n{:?}", self.events);
                self.round();
            }
        }

        fn state(&self) -> State {
            self.shared.state()
        }

        fn errors(&self) -> Vec<String> {
            self.events
                .iter()
                .filter_map(|event| match event {
                    Event::Error(message) => Some(message.clone()),
                    _ => None,
                })
                .collect()
        }

        /// Plays until the track ends.
        fn play_to_the_end(&mut self) {
            self.run_until("el fin de la pista", |h| h.state() == State::Ended);
        }

        fn seconds_heard(&self) -> f64 {
            self.heard as f64 / RATE as f64
        }
    }

    /// The fixture is 2 s long.
    const TRACK: f64 = 2.0;

    fn assert_close(value: f64, expected: f64) {
        assert!((value - expected).abs() < 0.35, "{value:.2} s, se esperaba cerca de {expected:.2} s");
    }

    #[test]
    #[ignore = "needs a local socket: run it with --ignored"]
    fn a_track_plays_to_the_end() {
        let server = testing::serve(testing::fixture("fragmented.m4a"));
        let mut h = Harness::new();
        h.engine.handle(Command::Load(Harness::source(&server), Duration::ZERO));
        h.play_to_the_end();
        assert_close(h.seconds_heard(), TRACK);
        assert!(h.errors().is_empty(), "{:?}", h.errors());
    }

    /// The bug: after `Ended` the decoder was gone but the engine kept its handle, so `Play`
    /// left it `Playing` and silent for ever.
    #[test]
    #[ignore = "needs a local socket: run it with --ignored"]
    fn play_after_the_end_starts_over() {
        let server = testing::serve(testing::fixture("fragmented.m4a"));
        let mut h = Harness::new();
        h.engine.handle(Command::Load(Harness::source(&server), Duration::ZERO));
        h.play_to_the_end();
        let before = h.heard;

        h.engine.handle(Command::Play);
        h.run_until("audio otra vez", |h| h.heard > before);
        h.play_to_the_end();
        assert_close(h.seconds_heard(), 2.0 * TRACK);
        assert!(h.errors().is_empty(), "{:?}", h.errors());
    }

    /// "Repeat one" is a seek to the start followed by play, right after the end.
    #[test]
    #[ignore = "needs a local socket: run it with --ignored"]
    fn repeat_one_after_the_end_plays_the_track_again() {
        let server = testing::serve(testing::fixture("fragmented.m4a"));
        let mut h = Harness::new();
        h.engine.handle(Command::Load(Harness::source(&server), Duration::ZERO));
        h.play_to_the_end();

        h.engine.handle(Command::Seek(Duration::ZERO));
        h.engine.handle(Command::Play);
        h.play_to_the_end();
        assert_close(h.seconds_heard(), 2.0 * TRACK);
        assert!(h.errors().is_empty(), "{:?}", h.errors());
    }

    #[test]
    #[ignore = "needs a local socket: run it with --ignored"]
    fn seeking_after_the_end_plays_from_there() {
        let server = testing::serve(testing::fixture("fragmented.m4a"));
        let mut h = Harness::new();
        h.engine.handle(Command::Load(Harness::source(&server), Duration::ZERO));
        h.play_to_the_end();
        let before = h.seconds_heard();

        h.engine.handle(Command::Seek(Duration::from_millis(1000)));
        h.play_to_the_end();
        assert_close(h.seconds_heard() - before, 1.0);
        assert!(h.errors().is_empty(), "{:?}", h.errors());
    }

    /// Dragging the bar back in the last seconds: the whole rest of the file is already in the
    /// queue and the decoder has left, so nobody would read the seek.
    #[test]
    #[ignore = "needs a local socket: run it with --ignored"]
    fn seeking_back_after_the_decoder_finished_still_works() {
        let server = testing::serve(testing::fixture("fragmented.m4a"));
        let mut h = Harness::new();
        h.engine.handle(Command::Load(Harness::source(&server), Duration::ZERO));
        // Wait until the decoder is done but a good part of the track still waits in the queue.
        h.run_until("la pista sonando", |h| h.state() == State::Playing && h.heard > 4000);
        let decoder = h.engine.decoder.as_ref().expect("a decoder");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !decoder.is_finished() {
            assert!(Instant::now() < deadline, "el decodificador no terminó");
            std::thread::sleep(Duration::from_millis(2));
        }
        let before = h.seconds_heard();

        h.engine.handle(Command::Seek(Duration::from_millis(500)));
        assert_eq!(h.state(), State::Playing, "a seek while playing must not change the state");
        h.play_to_the_end();
        // From 0.5 s on: about 1.5 s of audio comes after the seek.
        assert_close(h.seconds_heard() - before, 1.5);
        assert!(h.errors().is_empty(), "{:?}", h.errors());
    }

    #[test]
    #[ignore = "needs a local socket: run it with --ignored"]
    fn a_seek_that_loses_the_race_with_the_decoder_is_picked_up() {
        let server = testing::serve(testing::fixture("fragmented.m4a"));
        let mut h = Harness::new();
        h.engine.handle(Command::Load(Harness::source(&server), Duration::ZERO));
        h.run_until("la pista sonando", |h| h.state() == State::Playing);
        // The seek lands in the slot after the decoder is gone: the next round must start over.
        let decoder = h.engine.decoder.as_ref().expect("a decoder");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !decoder.is_finished() {
            assert!(Instant::now() < deadline, "el decodificador no terminó");
            std::thread::sleep(Duration::from_millis(2));
        }
        let epoch = h.shared.queue.reset();
        h.shared.request_seek(epoch, Duration::from_millis(1000));
        h.shared.seek_clock(Duration::from_millis(1000));
        let before = h.heard;

        h.play_to_the_end();
        assert!(h.heard > before);
        assert!(h.errors().is_empty(), "{:?}", h.errors());
    }

    #[test]
    #[ignore = "needs a local socket: run it with --ignored"]
    fn pausing_then_seeking_keeps_it_paused() {
        let server = testing::serve(testing::fixture("fragmented.m4a"));
        let mut h = Harness::new();
        h.engine.handle(Command::Load(Harness::source(&server), Duration::ZERO));
        h.run_until("la pista sonando", |h| h.state() == State::Playing && h.heard > 4000);
        h.engine.handle(Command::Pause);
        h.engine.handle(Command::Seek(Duration::from_millis(500)));
        for _ in 0..40 {
            h.round();
        }
        assert_eq!(h.state(), State::Paused);
        assert!(!h.device.borrow().playing);

        let before = h.heard;
        h.engine.handle(Command::Play);
        h.play_to_the_end();
        assert!(h.heard > before);
    }

    /// An error empties the queue and the decoder is gone: `Play` has to try again from where it
    /// stopped, not leave the engine "playing" in silence.
    #[test]
    #[ignore = "needs a local socket: run it with --ignored"]
    fn play_after_an_error_tries_again() {
        let server = testing::serve(testing::fixture("fragmented.m4a"));
        server.set_status(404);
        let mut h = Harness::new();
        h.engine.handle(Command::Load(Harness::source(&server), Duration::from_millis(500)));
        h.run_until("el error", |h| h.state() == State::Idle && !h.errors().is_empty());
        let resume = h.shared.resume_at().expect("the position of the failure");
        assert!(resume.abs_diff(Duration::from_millis(500)) < Duration::from_millis(100), "{resume:?}");

        server.set_status(0);
        h.engine.handle(Command::Play);
        h.play_to_the_end();
        // It resumed at 0.5 s.
        assert_close(h.seconds_heard(), 1.5);
    }

    #[test]
    #[ignore = "needs a local socket: run it with --ignored"]
    fn seek_after_an_error_starts_at_the_requested_position() {
        let server = testing::serve(testing::fixture("fragmented.m4a"));
        server.set_status(404);
        let mut h = Harness::new();
        h.engine.handle(Command::Load(Harness::source(&server), Duration::ZERO));
        h.run_until("el error", |h| h.state() == State::Idle && !h.errors().is_empty());

        server.set_status(0);
        h.engine.handle(Command::Seek(Duration::from_millis(1000)));
        h.play_to_the_end();
        assert_close(h.seconds_heard(), 1.0);
    }

    /// The timeline can land on the very end (or past it): that ends the track.
    #[test]
    #[ignore = "needs a local socket: run it with --ignored"]
    fn seeking_past_the_end_ends_the_track() {
        let server = testing::serve(testing::fixture("fragmented.m4a"));
        let mut h = Harness::new();
        h.engine.handle(Command::Load(Harness::source(&server), Duration::ZERO));
        h.run_until("la pista sonando", |h| h.state() == State::Playing && h.heard > 4000);
        h.engine.handle(Command::Seek(Duration::from_secs(10)));
        h.play_to_the_end();
        assert!(h.errors().is_empty(), "{:?}", h.errors());

        // And from the end: it does not hang in `Loading`.
        h.engine.handle(Command::Seek(Duration::from_secs(10)));
        h.run_until("el fin otra vez", |h| {
            h.events.iter().filter(|e| matches!(e, Event::State(State::Ended))).count() == 2
        });
        assert!(h.errors().is_empty(), "{:?}", h.errors());
    }

    #[test]
    #[ignore = "needs a local socket: run it with --ignored"]
    fn stop_forgets_the_track() {
        let server = testing::serve(testing::fixture("fragmented.m4a"));
        let mut h = Harness::new();
        h.engine.handle(Command::Load(Harness::source(&server), Duration::ZERO));
        h.run_until("la pista sonando", |h| h.state() == State::Playing);
        h.engine.handle(Command::Stop);
        h.engine.handle(Command::Play);
        h.engine.handle(Command::Seek(Duration::from_secs(1)));
        for _ in 0..20 {
            h.round();
        }
        assert_eq!(h.state(), State::Idle);
        assert!(h.engine.decoder.is_none());
    }

    #[test]
    #[ignore = "needs a local socket: run it with --ignored"]
    fn load_at_starts_in_the_middle() {
        let server = testing::serve(testing::fixture("fragmented.m4a"));
        let mut h = Harness::new();
        h.engine.handle(Command::Load(Harness::source(&server), Duration::from_millis(1000)));
        h.play_to_the_end();
        assert_close(h.seconds_heard(), 1.0);
        assert!(h.errors().is_empty(), "{:?}", h.errors());
    }

    #[test]
    fn stop_and_load_forget_pending_handovers() {
        use crate::TrackChange;
        let mut h = Harness::new();
        // A handover waiting to be picked up must not survive a stop: it belongs to the old song.
        h.shared.push_track_change(TrackChange { tag: 7, position: Duration::ZERO });
        h.engine.handle(Command::Stop);
        assert!(h.shared.take_track_change().is_none());
        // Nor a load: the incoming track starts clean (here the file does not even exist, but
        // the stale handover is already gone before the error below).
        h.shared.push_track_change(TrackChange { tag: 9, position: Duration::ZERO });
        h.engine.handle(Command::LoadTrack(
            Track::File { path: "no-existe.flac".into(), options: TrackOptions::default() },
            Duration::ZERO,
        ));
        assert!(h.shared.take_track_change().is_none());
    }

    // ---- the expired URL ----

    /// The URL stops working before the first byte: the error is the recognisable one.
    #[test]
    #[ignore = "needs a local socket: run it with --ignored"]
    fn an_expired_url_at_the_start_is_recognisable() {
        let server = testing::serve(testing::fixture("fragmented.m4a"));
        server.set_status(403);
        let mut h = Harness::new();
        h.engine.handle(Command::Load(Harness::source(&server), Duration::ZERO));
        h.run_until("el error", |h| !h.errors().is_empty());
        let errors = h.errors();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(crate::is_source_expired(&errors[0]), "{}", errors[0]);
    }

    /// The URL is refused while the file is being read. The app can then take `resume_position`,
    /// resolve a new URL and `load_at` it. (The expiry in the middle of a long download is
    /// tested in `http.rs`: the fixture is too small to need a second request.)
    #[test]
    #[ignore = "needs a local socket: run it with --ignored"]
    fn an_expired_url_mid_song_can_be_resumed_with_load_at() {
        let bytes = testing::fixture("fragmented.m4a");
        let length = bytes.len() as u64;
        let server = testing::serve(bytes);
        let mut h = Harness::new();
        // With the length known no request is made until the file is read, so the 403 lands in
        // the middle of the track's download.
        server.set_status(403);
        let mut source = Harness::source(&server);
        source.content_length = Some(length);
        h.engine.handle(Command::Load(source, Duration::from_millis(700)));
        h.run_until("el error", |h| !h.errors().is_empty());
        assert!(crate::is_source_expired(&h.errors()[0]), "{:?}", h.errors());
        assert_eq!(h.state(), State::Idle);
        let resume = h.shared.resume_at().expect("the position of the failure");
        assert!(resume.abs_diff(Duration::from_millis(700)) < Duration::from_millis(100), "{resume:?}");

        // The app resolves a new URL (here: the server works again) and carries on.
        server.set_status(0);
        h.engine.handle(Command::Load(Harness::source(&server), resume));
        assert_eq!(h.shared.resume_at(), None);
        h.play_to_the_end();
        assert_close(h.seconds_heard(), TRACK - 0.7);
    }

    // ---- the order of the events ----

    #[test]
    #[ignore = "needs a local socket: run it with --ignored"]
    fn an_error_is_reported_before_the_state_it_causes() {
        let server = testing::serve(testing::fixture("fragmented.m4a"));
        server.set_status(404);
        let mut h = Harness::new();
        h.engine.handle(Command::Load(Harness::source(&server), Duration::ZERO));
        h.run_until("el error", |h| h.state() == State::Idle && !h.errors().is_empty());
        let relevant: Vec<&Event> = h.events.iter().filter(|event| !matches!(event, Event::Duration(_))).collect();
        assert!(
            matches!(relevant.as_slice(), [Event::State(State::Loading), Event::Error(_), Event::State(State::Idle)]),
            "{relevant:?}"
        );
    }

    // ---- the device ----

    #[test]
    #[ignore = "needs a local socket: run it with --ignored"]
    fn a_new_device_carries_on_from_the_same_position() {
        let server = testing::serve(testing::fixture("fragmented.m4a"));
        let mut h = Harness::new();
        h.engine.handle(Command::Load(Harness::source(&server), Duration::ZERO));
        h.run_until("medio segundo", |h| h.state() == State::Playing && h.heard > (RATE as u64) / 2);
        let heard_before = h.seconds_heard();

        // The headphones are plugged in: another device, at another rate and with one channel.
        let format = Format { rate: 48_000, channels: 1 };
        h.device.borrow_mut().changes.push_back(DeviceChange::Rebuilt(format));
        h.channels = 1;
        h.run_until("el cambio", |h| h.engine.format == format);
        assert!(h.errors().is_empty(), "{:?}", h.errors());
        // The queue and the clock follow the new rate.
        let position = h.shared.position().as_secs_f64();
        assert!((position - heard_before).abs() < 0.4, "{position:.2} s vs {heard_before:.2} s");

        h.play_to_the_end();
        // What is left (about 1.5 s) plays at the new rate: 48 000 frames per second.
        let new_frames = h.heard as f64 - heard_before * RATE as f64;
        assert!((new_frames / 48_000.0 - (TRACK - heard_before)).abs() < 0.4, "{new_frames}");
        assert!(h.errors().is_empty(), "{:?}", h.errors());
    }

    #[test]
    #[ignore = "needs a local socket: run it with --ignored"]
    fn no_device_reports_an_error_and_resumes_when_one_returns() {
        let server = testing::serve(testing::fixture("fragmented.m4a"));
        let mut h = Harness::new();
        h.engine.handle(Command::Load(Harness::source(&server), Duration::ZERO));
        h.run_until("la pista sonando", |h| h.state() == State::Playing && h.heard > 4000);

        h.device.borrow_mut().changes.push_back(DeviceChange::Lost("sin dispositivo".into()));
        h.run_until("el error", |h| h.errors() == ["sin dispositivo".to_string()]);
        assert_eq!(h.state(), State::Idle);
        assert!(h.engine.decoder.is_none());

        // Commands are remembered, not lost.
        h.engine.handle(Command::Seek(Duration::from_millis(1000)));
        h.engine.handle(Command::Play);
        for _ in 0..10 {
            h.round();
        }
        assert_eq!(h.state(), State::Idle);

        let before = h.heard;
        h.device.borrow_mut().changes.push_back(DeviceChange::Rebuilt(Format { rate: RATE, channels: 2 }));
        h.play_to_the_end();
        assert_close((h.heard - before) as f64 / RATE as f64, 1.0);
    }

    #[test]
    #[ignore = "needs a local socket: run it with --ignored"]
    fn a_paused_track_stays_paused_when_the_device_comes_back() {
        let server = testing::serve(testing::fixture("fragmented.m4a"));
        let mut h = Harness::new();
        h.engine.handle(Command::Load(Harness::source(&server), Duration::ZERO));
        h.run_until("la pista sonando", |h| h.state() == State::Playing && h.heard > 4000);
        h.engine.handle(Command::Pause);

        h.device.borrow_mut().changes.push_back(DeviceChange::Lost("sin dispositivo".into()));
        h.run_until("el error", |h| !h.errors().is_empty());
        h.device.borrow_mut().changes.push_back(DeviceChange::Rebuilt(Format { rate: RATE, channels: 2 }));
        h.run_until("el dispositivo", |h| h.engine.device_ok);
        for _ in 0..20 {
            h.round();
        }
        assert_eq!(h.state(), State::Paused);
        assert!(!h.device.borrow().playing);
    }

    #[test]
    fn a_device_failure_with_nothing_loaded_is_only_reported() {
        let mut h = Harness::new();
        h.device.borrow_mut().changes.push_back(DeviceChange::Lost("sin dispositivo".into()));
        h.run_until("el error", |h| !h.errors().is_empty());
        h.device.borrow_mut().changes.push_back(DeviceChange::Rebuilt(Format { rate: RATE, channels: 2 }));
        h.run_until("el dispositivo", |h| h.engine.device_ok);
        assert_eq!(h.state(), State::Idle);
        assert!(h.engine.decoder.is_none());
    }

    // ---- local files ----

    fn file(name: &str) -> Track {
        let path = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
        Track::File { path: path.into(), options: TrackOptions::default() }
    }

    fn load_file(h: &mut Harness, name: &str, start: Duration) {
        h.engine.handle(Command::LoadTrack(file(name), start));
    }

    /// The fixture is one second long.
    const FILE_SECONDS: f64 = 1.0;

    fn assert_near(value: f64, expected: f64) {
        assert!((value - expected).abs() < 0.05, "{value:.3} s, se esperaba cerca de {expected:.3} s");
    }

    #[test]
    fn a_local_file_plays_to_the_end() {
        let mut h = Harness::new();
        load_file(&mut h, "chirp_16_44.flac", Duration::ZERO);
        h.play_to_the_end();
        assert_near(h.seconds_heard(), FILE_SECONDS);
        assert!(h.errors().is_empty(), "{:?}", h.errors());
        let format = h.shared.format().expect("the format of the track");
        assert_eq!((format.codec.as_str(), format.sample_rate, format.bits_per_sample), ("FLAC", 44_100, Some(16)));
        assert!(!format.resampled);
    }

    #[test]
    fn a_local_file_plays_again_after_the_end() {
        let mut h = Harness::new();
        load_file(&mut h, "chirp_16_44.flac", Duration::ZERO);
        h.play_to_the_end();
        let before = h.heard;
        h.engine.handle(Command::Play);
        h.run_until("audio otra vez", |h| h.heard > before);
        h.play_to_the_end();
        assert_near(h.seconds_heard(), 2.0 * FILE_SECONDS);
        assert!(h.errors().is_empty(), "{:?}", h.errors());
    }

    #[test]
    fn seeking_a_local_file_after_the_end_plays_from_there() {
        let mut h = Harness::new();
        load_file(&mut h, "chirp_16_44.flac", Duration::ZERO);
        h.play_to_the_end();
        let before = h.seconds_heard();
        h.engine.handle(Command::Seek(Duration::from_millis(600)));
        h.play_to_the_end();
        assert_near(h.seconds_heard() - before, 0.4);
        assert!(h.errors().is_empty(), "{:?}", h.errors());
    }

    #[test]
    fn seeking_a_local_file_while_it_plays_jumps() {
        let mut h = Harness::new();
        load_file(&mut h, "chirp_16_44.flac", Duration::ZERO);
        h.run_until("la pista sonando", |h| h.state() == State::Playing && h.heard > 2000);
        h.engine.handle(Command::Seek(Duration::from_millis(800)));
        let before = h.seconds_heard();
        h.play_to_the_end();
        assert_near(h.seconds_heard() - before, 0.2);
        assert!(h.errors().is_empty(), "{:?}", h.errors());
    }

    #[test]
    fn a_local_file_can_start_in_the_middle() {
        let mut h = Harness::new();
        load_file(&mut h, "chirp_16_44_alac.m4a", Duration::from_millis(500));
        h.play_to_the_end();
        assert_near(h.seconds_heard(), 0.5);
        assert!(h.errors().is_empty(), "{:?}", h.errors());
    }

    #[test]
    fn a_missing_file_is_an_error_and_play_tries_again() {
        let mut h = Harness::new();
        load_file(&mut h, "no_such_file.flac", Duration::ZERO);
        h.run_until("el error", |h| h.state() == State::Idle && !h.errors().is_empty());
        assert!(h.errors()[0].contains("no existe"), "{:?}", h.errors());
        h.engine.handle(Command::Play);
        h.run_until("otro error", |h| h.errors().len() == 2);
        assert_eq!(h.state(), State::Idle);
    }

    #[test]
    fn a_local_file_carries_on_after_a_device_change() {
        let mut h = Harness::new();
        load_file(&mut h, "chirp_16_44.flac", Duration::ZERO);
        h.run_until("un cuarto de segundo", |h| h.state() == State::Playing && h.heard > (RATE as u64) / 4);
        let heard_before = h.seconds_heard();

        let format = Format { rate: 48_000, channels: 1 };
        h.device.borrow_mut().changes.push_back(DeviceChange::Rebuilt(format));
        h.channels = 1;
        h.run_until("el cambio", |h| h.engine.format == format);
        h.play_to_the_end();
        // The rest of the second plays at the new rate.
        let new_frames = h.heard as f64 - heard_before * RATE as f64;
        assert!((new_frames / 48_000.0 - (FILE_SECONDS - heard_before)).abs() < 0.15, "{new_frames}");
        assert!(h.errors().is_empty(), "{:?}", h.errors());
        assert!(h.shared.format().expect("a format").resampled);
    }

    // ---- choosing the device ----

    #[test]
    fn choosing_a_device_carries_on_from_the_same_position() {
        let mut h = Harness::new();
        load_file(&mut h, "chirp_16_44.flac", Duration::ZERO);
        h.run_until("un cuarto de segundo", |h| h.state() == State::Playing && h.heard > (RATE as u64) / 4);
        let heard_before = h.seconds_heard();

        h.engine.handle(Command::SetDevice(Some("usb dac".into())));
        assert_eq!(h.device.borrow().selected, [Some("usb dac".to_string())]);
        h.play_to_the_end();
        // It did not start over (that would add what was heard before) and it did not skip: what
        // was heard before plus what is left is the whole track.
        assert!(heard_before > 0.2);
        assert_near(h.seconds_heard(), FILE_SECONDS);
        assert!(h.errors().is_empty(), "{:?}", h.errors());

        // Back to the system default.
        h.engine.handle(Command::SetDevice(None));
        assert_eq!(h.device.borrow().selected.last(), Some(&None));
    }

    #[test]
    fn choosing_a_device_while_paused_keeps_it_paused() {
        let mut h = Harness::new();
        load_file(&mut h, "chirp_16_44.flac", Duration::ZERO);
        h.run_until("la pista sonando", |h| h.state() == State::Playing && h.heard > 2000);
        h.engine.handle(Command::Pause);
        h.engine.handle(Command::SetDevice(Some("usb dac".into())));
        for _ in 0..30 {
            h.round();
        }
        assert_eq!(h.state(), State::Paused);
        assert!(!h.device.borrow().playing);
    }

    #[test]
    fn a_device_can_be_chosen_when_there_is_none() {
        let mut h = Harness::new();
        load_file(&mut h, "chirp_16_44.flac", Duration::ZERO);
        h.run_until("la pista sonando", |h| h.state() == State::Playing && h.heard > 2000);
        h.device.borrow_mut().changes.push_back(DeviceChange::Lost("sin dispositivo".into()));
        h.run_until("el error", |h| !h.errors().is_empty());
        h.engine.handle(Command::SetDevice(Some("usb dac".into())));
        assert_eq!(h.device.borrow().selected, [Some("usb dac".to_string())]);
        h.play_to_the_end();
        assert_eq!(h.state(), State::Ended);
    }

    // ---- the rate of the track ----

    /// A 48 kHz device with a 44.1 kHz file and the engine asked to match rates.
    fn native_rate_harness(rates: Vec<u32>, native: bool) -> Harness {
        let h = Harness::with_format(Format { rate: 48_000, channels: 2 });
        h.device.borrow_mut().rates = rates;
        h.shared.native_rate.store(native, std::sync::atomic::Ordering::Relaxed);
        h
    }

    #[test]
    fn the_device_is_asked_for_the_rate_of_the_track() {
        let mut h = native_rate_harness(vec![44_100], true);
        load_file(&mut h, "chirp_16_44.flac", Duration::ZERO);
        h.play_to_the_end();
        assert_eq!(h.device.borrow().asked, [44_100]);
        assert_eq!(h.engine.format.rate, 44_100);
        // Nothing was resampled: one second of the file is one second of the device.
        assert_near(h.heard as f64 / 44_100.0, FILE_SECONDS);
        let format = h.shared.format().expect("a format");
        assert_eq!((format.sample_rate, format.output_rate, format.resampled), (44_100, 44_100, false));
        assert!(h.errors().is_empty(), "{:?}", h.errors());
    }

    #[test]
    fn a_device_that_cannot_take_the_rate_gets_resampled_audio() {
        let mut h = native_rate_harness(Vec::new(), true);
        load_file(&mut h, "chirp_16_44.flac", Duration::ZERO);
        h.play_to_the_end();
        // It asked once and gave up: no loop of restarts.
        assert_eq!(h.device.borrow().asked, [44_100]);
        assert_eq!(h.engine.format.rate, 48_000);
        assert_near(h.heard as f64 / 48_000.0, FILE_SECONDS);
        let format = h.shared.format().expect("a format");
        assert_eq!((format.sample_rate, format.output_rate, format.resampled), (44_100, 48_000, true));
        assert!(h.errors().is_empty(), "{:?}", h.errors());
    }

    #[test]
    fn the_rate_of_the_device_is_left_alone_unless_asked() {
        let mut h = native_rate_harness(vec![44_100], false);
        load_file(&mut h, "chirp_16_44.flac", Duration::ZERO);
        h.play_to_the_end();
        assert!(h.device.borrow().asked.is_empty());
        assert_eq!(h.engine.format.rate, 48_000);
        assert!(h.shared.format().expect("a format").resampled);
    }

    #[test]
    fn a_track_at_the_rate_of_the_device_does_not_ask() {
        let mut h = native_rate_harness(vec![44_100], true);
        h.engine.format = Format { rate: 44_100, channels: 2 };
        h.shared.set_rate(44_100);
        load_file(&mut h, "chirp_16_44.flac", Duration::ZERO);
        h.play_to_the_end();
        assert!(h.device.borrow().asked.is_empty());
    }

    /// The position after the switch is the position before it: a jump (or `load_at`) made while
    /// the rate is being negotiated is not lost.
    #[test]
    fn a_start_position_survives_the_change_of_rate() {
        let mut h = native_rate_harness(vec![44_100], true);
        load_file(&mut h, "chirp_16_44.flac", Duration::from_millis(500));
        h.play_to_the_end();
        assert_eq!(h.engine.format.rate, 44_100);
        assert_near(h.heard as f64 / 44_100.0, 0.5);
        assert!(h.errors().is_empty(), "{:?}", h.errors());
    }

    /// A seek that arrives while the rate is being negotiated wins over the clock reading: the
    /// clock kept running from the seek target, so the position has drifted past it.
    #[test]
    fn a_seek_during_rate_negotiation_is_not_lost() {
        let mut h = native_rate_harness(vec![44_100], true);
        load_file(&mut h, "chirp_16_44.flac", Duration::ZERO);
        // The first decoder is still asking for the rate; the user seeks meanwhile.
        h.engine.handle(Command::Seek(Duration::from_millis(500)));
        // Let the clock drift past the seek target before the engine switches rates.
        std::thread::sleep(Duration::from_millis(300));
        h.play_to_the_end();
        assert_eq!(h.device.borrow().asked, [44_100]);
        // From the seek target, not from where the clock drifted to.
        assert_near(h.heard as f64 / 44_100.0, 0.5);
        assert!(h.errors().is_empty(), "{:?}", h.errors());
    }

    /// After `Ended` with the device gone, `Play` parks a restart from the beginning: when the
    /// device comes back the track plays again instead of doing nothing.
    #[test]
    fn play_after_the_end_without_a_device_replays_when_it_returns() {
        let mut h = Harness::new();
        load_file(&mut h, "chirp_16_44.flac", Duration::ZERO);
        h.play_to_the_end();
        let before = h.heard;

        h.device.borrow_mut().changes.push_back(DeviceChange::Lost("sin dispositivo".into()));
        h.run_until("el error", |h| !h.errors().is_empty());
        assert_eq!(h.state(), State::Idle);
        assert!(h.engine.decoder.is_none());

        // Nothing parked, but the track is still there: `Play` remembers to replay it.
        h.engine.handle(Command::Play);
        for _ in 0..10 {
            h.round();
        }
        assert_eq!(h.state(), State::Idle);

        h.device.borrow_mut().changes.push_back(DeviceChange::Rebuilt(Format { rate: RATE, channels: 2 }));
        h.play_to_the_end();
        assert_near((h.heard - before) as f64 / RATE as f64, FILE_SECONDS);
        // The only error is the lost device itself.
        assert_eq!(h.errors(), ["sin dispositivo".to_string()]);
    }

    #[test]
    fn the_next_track_asks_for_its_own_rate() {
        let mut h = native_rate_harness(vec![44_100, 96_000], true);
        load_file(&mut h, "chirp_16_44.flac", Duration::ZERO);
        h.play_to_the_end();
        assert_eq!(h.engine.format.rate, 44_100);

        load_file(&mut h, "tone_24_96.flac", Duration::ZERO);
        h.play_to_the_end();
        assert_eq!(h.device.borrow().asked, [44_100, 96_000]);
        assert_eq!(h.engine.format.rate, 96_000);
        assert!(!h.shared.format().expect("a format").resampled);
        assert!(h.errors().is_empty(), "{:?}", h.errors());
    }

    // ---- normalization and format ----

    #[test]
    fn the_options_of_a_track_set_its_gain() {
        let mut h = Harness::new();
        let options = TrackOptions { gain_db: -6.0, peak: Some(0.9) };
        let path = format!("{}/tests/fixtures/chirp_16_44.flac", env!("CARGO_MANIFEST_DIR"));
        h.engine.handle(Command::LoadTrack(Track::File { path: path.into(), options }, Duration::ZERO));
        assert!((h.shared.target_gain() - 0.501_187).abs() < 1e-4);

        // A peak above full scale turns a track with no gain down.
        let options = TrackOptions { gain_db: 0.0, peak: Some(2.0) };
        let path = format!("{}/tests/fixtures/chirp_16_44.flac", env!("CARGO_MANIFEST_DIR"));
        h.engine.handle(Command::LoadTrack(Track::File { path: path.into(), options }, Duration::ZERO));
        assert!((h.shared.target_gain() - 0.5).abs() < 1e-6);

        // The next track does not inherit the peak of the last one.
        h.engine.handle(Command::LoadTrack(file("chirp_16_44.flac"), Duration::ZERO));
        assert_eq!(h.shared.target_gain(), 1.0);
    }

    #[test]
    fn stopping_forgets_the_format() {
        let mut h = Harness::new();
        load_file(&mut h, "chirp_16_44.flac", Duration::ZERO);
        h.run_until("la pista sonando", |h| h.state() == State::Playing);
        assert!(h.shared.format().is_some());
        h.engine.handle(Command::Stop);
        assert!(h.shared.format().is_none());
    }

    #[test]
    fn loading_a_new_track_forgets_the_old_format() {
        let mut h = Harness::new();
        load_file(&mut h, "chirp_16_44.flac", Duration::ZERO);
        h.run_until("la pista sonando", |h| h.state() == State::Playing);
        load_file(&mut h, "no_such_file.flac", Duration::ZERO);
        h.run_until("el error", |h| !h.errors().is_empty());
        assert!(h.shared.format().is_none());
    }

    // ---- lossless over HTTP ----

    #[test]
    #[ignore = "needs a local socket: run it with --ignored"]
    fn flac_plays_over_http_and_reports_its_format() {
        let server = testing::serve_as(testing::fixture("tone_24_96.flac"), "track.flac", true);
        let mut h = Harness::with_format(Format { rate: 48_000, channels: 2 });
        h.engine.handle(Command::Load(Harness::source(&server), Duration::ZERO));
        h.run_until("la pista sonando", |h| h.state() == State::Playing);
        let format = h.shared.format().expect("the format of the track");
        assert_eq!(
            (format.codec.as_str(), format.sample_rate, format.bits_per_sample, format.output_rate, format.resampled),
            ("FLAC", 96_000, Some(24), 48_000, true)
        );
        h.play_to_the_end();
        assert_near(h.heard as f64 / 48_000.0, 1.0);
        assert!(h.errors().is_empty(), "{:?}", h.errors());
    }

    #[test]
    #[ignore = "needs a local socket: run it with --ignored"]
    fn flac_over_http_can_be_jumped() {
        let server = testing::serve_as(testing::fixture("chirp_16_44.flac"), "track.flac", true);
        let mut h = Harness::new();
        h.engine.handle(Command::Load(Harness::source(&server), Duration::from_millis(400)));
        h.play_to_the_end();
        assert_near(h.seconds_heard(), 0.6);
        let before = h.seconds_heard();
        h.engine.handle(Command::Seek(Duration::from_millis(100)));
        h.play_to_the_end();
        assert_near(h.seconds_heard() - before, 0.9);
        assert!(h.errors().is_empty(), "{:?}", h.errors());
    }

    /// A server that ignores `Range` plays and can be jumped, forwards and backwards.
    #[test]
    #[ignore = "needs a local socket: run it with --ignored"]
    fn a_server_without_ranges_plays_and_jumps() {
        for (name, bytes) in [
            ("track.flac", testing::fixture("chirp_16_44.flac")),
            ("track.m4a", testing::fixture("fragmented.m4a")),
        ] {
            let seconds = if name.ends_with("flac") { 1.0 } else { TRACK };
            let server = testing::serve_as(bytes, name, false);
            let mut h = Harness::new();
            h.engine.handle(Command::Load(Harness::source(&server), Duration::ZERO));
            h.play_to_the_end();
            assert_near(h.seconds_heard(), seconds);
            let before = h.seconds_heard();

            h.engine.handle(Command::Seek(Duration::from_millis(500)));
            h.play_to_the_end();
            assert_near(h.seconds_heard() - before, seconds - 0.5);
            assert!(h.errors().is_empty(), "{name}: {:?}", h.errors());
        }
    }

    // ---- gapless preload ----

    fn preload_file(h: &mut Harness, name: &str, tag: u64) {
        let path = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
        h.engine.handle(Command::Preload(
            Track::File { path: path.into(), options: TrackOptions::default() },
            tag,
        ));
    }

    fn preload_ready(h: &Harness) -> bool {
        matches!(h.engine.pending.as_ref().map(|pending| &pending.state), Some(PendingState::Ready(_)))
    }

    fn take_change(h: &mut Harness) -> Option<TrackChange> {
        h.shared.take_track_change()
    }

    /// Two local tracks with the next one preloaded: no `Ended` between them, the clock and the
    /// format flip to the new track, and the audio never stalls.
    #[test]
    fn a_preloaded_track_takes_over_without_a_gap() {
        let mut h = Harness::new();
        load_file(&mut h, "chirp_16_44.flac", Duration::ZERO);
        h.run_until("la pista sonando", |h| h.state() == State::Playing && h.heard > 2000);
        preload_file(&mut h, "chirp_16_44_alac.m4a", 7);
        h.run_until("la precarga lista", preload_ready);

        // Two seconds of fixtures, back to back.
        h.play_to_the_end();
        let first_audio = h.rounds.iter().position(|frames| *frames > 0).expect("audio");
        let last_audio = h.rounds.iter().rposition(|frames| *frames > 0).expect("audio");
        assert_near(h.seconds_heard(), 2.0 * FILE_SECONDS);
        // From the first audio to the last, every round carries sound: no gap between tracks
        // (the round that reports `Ended` itself takes nothing, after all the audio played).
        let stalled = h.rounds[first_audio..=last_audio].iter().filter(|frames| **frames == 0).count();
        assert_eq!(stalled, 0, "the device starved {} round(s) between tracks", stalled);
        // No end in the middle: a single `Ended` for both tracks.
        let ends = h.events.iter().filter(|event| matches!(event, Event::State(State::Ended))).count();
        assert_eq!(ends, 1, "{:?}", h.events);
        assert!(h.errors().is_empty(), "{:?}", h.errors());

        let change = take_change(&mut h).expect("the handover");
        assert_eq!((change.tag, change.position), (7, Duration::ZERO));
        assert!(take_change(&mut h).is_none());
        // Clock, duration and format belong to the new track: no flicker.
        assert_near(h.shared.position().as_secs_f64(), 1.0);
        let format = h.shared.format().expect("the format of the next track");
        assert_eq!(format.codec.as_str(), "ALAC");
    }

    /// A preload that fails to open is quietly dropped: the current track ends normally.
    #[test]
    fn a_preload_that_fails_is_dropped_and_the_track_ends_normally() {
        let mut h = Harness::new();
        load_file(&mut h, "chirp_16_44.flac", Duration::ZERO);
        h.run_until("la pista sonando", |h| h.state() == State::Playing && h.heard > 2000);
        preload_file(&mut h, "no_such_file.flac", 9);
        h.run_until("la precarga cae", |h| {
            matches!(h.engine.pending.as_ref().map(|pending| &pending.state), Some(PendingState::Failed))
        });

        h.play_to_the_end();
        assert_near(h.seconds_heard(), FILE_SECONDS);
        assert!(take_change(&mut h).is_none());
        assert!(h.errors().is_empty(), "{:?}", h.errors());
    }

    /// `Load`, `Stop` and `Seek` cancel the pending preload: the jump cuts clean.
    #[test]
    fn load_stop_and_seek_cancel_the_preload() {
        for action in ["load", "stop", "seek"] {
            let mut h = Harness::new();
            load_file(&mut h, "chirp_16_44.flac", Duration::ZERO);
            h.run_until("la pista sonando", |h| h.state() == State::Playing && h.heard > 2000);
            preload_file(&mut h, "chirp_16_44_alac.m4a", 3);
            h.run_until("la precarga lista", preload_ready);

            match action {
                "load" => load_file(&mut h, "tone_24_96.flac", Duration::ZERO),
                "stop" => h.engine.handle(Command::Stop),
                _ => h.engine.handle(Command::Seek(Duration::from_millis(100))),
            }
            assert!(h.engine.pending.is_none(), "{action}: the preload survived");
            for _ in 0..10 {
                h.round();
            }
            assert!(h.engine.pending.is_none(), "{action}: a worker came back");
            assert!(take_change(&mut h).is_none());
        }
    }

    /// Pausing with a preload pending does not lose it: resuming melts into the next track.
    #[test]
    fn pausing_with_a_preload_pending_keeps_it() {
        let mut h = Harness::new();
        load_file(&mut h, "chirp_16_44.flac", Duration::ZERO);
        h.run_until("la pista sonando", |h| h.state() == State::Playing && h.heard > 2000);
        preload_file(&mut h, "chirp_16_44_alac.m4a", 11);
        h.run_until("la precarga lista", preload_ready);

        h.engine.handle(Command::Pause);
        for _ in 0..10 {
            h.round();
        }
        assert_eq!(h.state(), State::Paused);
        assert!(preload_ready(&h));
        let before = h.heard;
        h.engine.handle(Command::Play);
        h.run_until("audio otra vez", |h| h.heard > before);
        h.play_to_the_end();
        assert_near(h.seconds_heard(), 2.0 * FILE_SECONDS);
        let change = take_change(&mut h).expect("the handover");
        assert_eq!(change.tag, 11);
        assert!(h.errors().is_empty(), "{:?}", h.errors());
    }

    /// The normalization changes at the splice point (with the usual ramp, so no click).
    #[test]
    fn replay_gain_changes_at_the_splice_point() {
        let mut h = Harness::new();
        load_file(&mut h, "chirp_16_44.flac", Duration::ZERO);
        h.run_until("la pista sonando", |h| h.state() == State::Playing && h.heard > 2000);
        assert!((h.shared.target_gain() - 1.0).abs() < 1e-4);

        let path = format!("{}/tests/fixtures/chirp_16_44_alac.m4a", env!("CARGO_MANIFEST_DIR"));
        let options = TrackOptions { gain_db: -6.0, peak: None };
        h.engine.handle(Command::Preload(Track::File { path: path.into(), options }, 5));
        h.run_until("la precarga lista", preload_ready);
        // Still the old track: the gain holds until the splice.
        assert!((h.shared.target_gain() - 1.0).abs() < 1e-4);

        h.play_to_the_end();
        let change = take_change(&mut h).expect("the handover");
        assert_eq!(change.tag, 5);
        assert!((h.shared.target_gain() - 0.501_187).abs() < 1e-4);
        assert!(h.errors().is_empty(), "{:?}", h.errors());
    }

    /// A device change with a preload pending decodes it again at the new rate and still
    /// hands over without an error.
    #[test]
    fn a_device_change_with_a_preload_reloads_it() {
        let mut h = Harness::new();
        load_file(&mut h, "chirp_16_44.flac", Duration::ZERO);
        h.run_until("la pista sonando", |h| h.state() == State::Playing && h.heard > 2000);
        preload_file(&mut h, "chirp_16_44_alac.m4a", 13);
        h.run_until("la precarga lista", preload_ready);

        let format = Format { rate: 48_000, channels: 1 };
        h.device.borrow_mut().changes.push_back(DeviceChange::Rebuilt(format));
        h.channels = 1;
        h.run_until("el cambio", |h| h.engine.format == format);
        h.play_to_the_end();
        let change = take_change(&mut h).expect("the handover");
        assert_eq!(change.tag, 13);
        assert!(h.errors().is_empty(), "{:?}", h.errors());
    }

    // ---- crossfade ----

    /// The root mean square of each window of the heard audio.
    fn window_rms(samples: &[f32], window: usize) -> Vec<f32> {
        samples
            .chunks(window.max(1))
            .map(|chunk| (chunk.iter().map(|sample| sample * sample).sum::<f32>() / chunk.len() as f32).sqrt())
            .collect()
    }

    /// With half a second of crossfade, two one-second tracks melt into 1.5 s of continuous
    /// audio: no silence, no peaks, and the clock flips at the end of the fade.
    #[test]
    fn crossfade_melts_two_tracks_into_the_sum_minus_the_overlap() {
        let mut h = Harness::new();
        h.shared.set_crossfade(Duration::from_millis(500));
        load_file(&mut h, "chirp_16_44.flac", Duration::ZERO);
        h.run_until("la pista sonando", |h| h.state() == State::Playing && h.heard > 2000);
        preload_file(&mut h, "chirp_16_44_alac.m4a", 21);
        h.run_until("la precarga lista", preload_ready);

        h.play_to_the_end();
        // 1 s + 1 s - 0.5 s of overlap.
        assert_near(h.seconds_heard(), 1.5);
        let ends = h.events.iter().filter(|event| matches!(event, Event::State(State::Ended))).count();
        assert_eq!(ends, 1, "{:?}", h.events);
        assert!(h.errors().is_empty(), "{:?}", h.errors());

        // The new track started when the fade ended: half a second in.
        let change = take_change(&mut h).expect("the handover");
        assert_eq!(change.tag, 21);
        assert!((change.position.as_secs_f64() - 0.5).abs() < 0.15, "{:?}", change.position);

        // Continuous energy: no silence and no peaks anywhere in the mix.
        let rms = window_rms(&h.samples, RATE as usize / 20);
        assert!(rms.len() > 20, "too few windows: {}", rms.len());
        for (i, level) in rms.iter().enumerate() {
            assert!(*level > 0.02, "silence in window {i}: {level}");
        }
        assert!(h.samples.iter().all(|sample| sample.abs() <= 1.0), "a peak over full scale");
    }

    /// Without a preload (or without a known duration) a crossfade setting does nothing: the
    /// track ends normally.
    #[test]
    fn crossfade_without_a_preload_is_a_normal_end() {
        let mut h = Harness::new();
        h.shared.set_crossfade(Duration::from_millis(500));
        load_file(&mut h, "chirp_16_44.flac", Duration::ZERO);
        h.play_to_the_end();
        assert_near(h.seconds_heard(), FILE_SECONDS);
        assert!(take_change(&mut h).is_none());
        assert!(h.errors().is_empty(), "{:?}", h.errors());
    }

    /// The crossfade is capped at 12 s.
    #[test]
    fn crossfade_is_capped_at_twelve_seconds() {
        let h = Harness::new();
        h.shared.set_crossfade(Duration::from_secs(60));
        assert_eq!(h.shared.crossfade(), Duration::from_secs(12));
        h.shared.set_crossfade(Duration::ZERO);
        assert_eq!(h.shared.crossfade(), Duration::ZERO);
    }

    // ---- speed ----

    /// At 1.5x the same song takes a third less wall time: the clock still counts song time.
    #[test]
    fn speed_changes_the_wall_time_not_the_song() {
        let mut h = Harness::new();
        h.shared.set_speed(1.5);
        load_file(&mut h, "chirp_16_44.flac", Duration::ZERO);
        h.play_to_the_end();
        assert_near(h.seconds_heard(), FILE_SECONDS / 1.5);
        // The position counted the whole song, not the shorter wall time.
        assert_near(h.shared.position().as_secs_f64(), FILE_SECONDS);
        assert!(h.errors().is_empty(), "{:?}", h.errors());
    }

    /// A seek at another speed lands in song time: what is left plays at that speed.
    #[test]
    fn seek_at_another_speed_starts_from_song_time() {
        let mut h = Harness::new();
        h.shared.set_speed(1.5);
        load_file(&mut h, "chirp_16_44.flac", Duration::from_millis(500));
        h.play_to_the_end();
        assert_near(h.seconds_heard(), 0.5 / 1.5);
        assert_near(h.shared.position().as_secs_f64(), FILE_SECONDS);
        assert!(h.errors().is_empty(), "{:?}", h.errors());
    }

    /// The pitch of a tone follows varispeed and holds with preserve-pitch.
    fn tone_pitch(samples: &[f32], channel: usize, channels: usize, rate: u32) -> f64 {
        let mono: Vec<f32> = samples.chunks(channels).map(|frame| frame[channel]).collect();
        let rising = mono.windows(2).filter(|pair| pair[0] < 0.0 && pair[1] >= 0.0).count();
        rising as f64 / (mono.len() as f64 / rate as f64)
    }

    #[test]
    fn varispeed_moves_the_pitch_and_preserve_pitch_keeps_it() {
        // Varispeed at 1.5x: the 440 Hz tone plays a fifth and a bit higher.
        let mut h = Harness::new();
        h.shared.set_speed(1.5);
        load_file(&mut h, "tone_24_96.flac", Duration::ZERO);
        h.play_to_the_end();
        assert_near(h.seconds_heard(), FILE_SECONDS / 1.5);
        let pitch = tone_pitch(&h.samples, 0, 2, RATE);
        assert!((pitch - 660.0).abs() < 40.0, "{pitch:.1} Hz");

        // Preserve-pitch at 1.5x: same length, same tone.
        let mut h = Harness::new();
        h.shared.set_speed(1.5);
        h.shared.set_preserve_pitch(true);
        load_file(&mut h, "tone_24_96.flac", Duration::ZERO);
        h.play_to_the_end();
        assert_near(h.seconds_heard(), FILE_SECONDS / 1.5);
        let pitch = tone_pitch(&h.samples, 0, 2, RATE);
        assert!((pitch - 440.0).abs() < 40.0, "{pitch:.1} Hz");
        assert!(h.errors().is_empty(), "{:?}", h.errors());
    }

    /// With a speed other than 1.0 the handover stays gapless (no crossfade melting).
    #[test]
    fn no_crossfade_at_another_speed() {
        let mut h = Harness::new();
        h.shared.set_speed(1.5);
        h.shared.set_crossfade(Duration::from_millis(500));
        load_file(&mut h, "chirp_16_44.flac", Duration::ZERO);
        h.run_until("la pista sonando", |h| h.state() == State::Playing && h.heard > 2000);
        preload_file(&mut h, "chirp_16_44_alac.m4a", 31);
        h.run_until("la precarga lista", preload_ready);

        h.play_to_the_end();
        // Both seconds at 1.5x, with no overlap taken off.
        assert_near(h.seconds_heard(), 2.0 * FILE_SECONDS / 1.5);
        let change = take_change(&mut h).expect("the handover");
        assert_eq!((change.tag, change.position), (31, Duration::ZERO));
        assert!(h.errors().is_empty(), "{:?}", h.errors());
    }

    /// The speed clamps to 0.5..=2.0.
    #[test]
    fn speed_clamps_to_its_range() {
        let h = Harness::new();
        h.shared.set_speed(10.0);
        assert_eq!(h.shared.speed(), 2.0);
        h.shared.set_speed(0.01);
        assert_eq!(h.shared.speed(), 0.5);
        h.shared.set_speed(f32::NAN);
        assert_eq!(h.shared.speed(), 1.0);
    }

    // ---- skipping silence ----

    /// An 8 s stereo song at 44.1 kHz: 2 s of 440 Hz, 3 s of silence, 3 s of 660 Hz.
    fn silence_song() -> std::path::PathBuf {
        let rate = RATE;
        let tone = |freq: f64, seconds: f64| {
            let frames = (seconds * rate as f64) as usize;
            (0..frames)
                .map(|n| (2.0 * std::f64::consts::PI * freq * n as f64 / rate as f64).sin() as f32 * 0.5)
                .collect::<Vec<_>>()
        };
        let mut mono = tone(440.0, 2.0);
        mono.extend(vec![0.0; rate as usize * 3]);
        mono.extend(tone(660.0, 3.0));
        let mut stereo = Vec::with_capacity(mono.len() * 2);
        for &sample in &mono {
            stereo.push(sample);
            stereo.push(sample);
        }
        testing::write_wav("silence_song_engine.wav", &stereo, 2, rate)
    }

    fn skip_on(h: &Harness) {
        h.shared.set_skip_silence(crate::SkipSilence { enabled: true, ..Default::default() });
    }

    fn silence_track(path: std::path::PathBuf) -> Track {
        Track::File { path, options: TrackOptions::default() }
    }

    /// With skipping on, the wall audio shrinks by the dropped silence while the clock still
    /// counts the whole song (lyrics stay aligned) and the duration stays full length.
    #[test]
    fn skip_silence_shortens_the_track_and_the_clock_stays_on_the_song() {
        let path = silence_song();
        let mut h = Harness::new();
        skip_on(&h);
        h.engine.handle(Command::LoadTrack(silence_track(path.clone()), Duration::ZERO));
        h.play_to_the_end();
        let _ = std::fs::remove_file(&path);
        // 8 s of song with 3 s of silence shortened to ~150 ms of kept rest.
        assert_near(h.seconds_heard(), 5.15);
        // The position counted the song, not the shorter wall time.
        assert_near(h.shared.position().as_secs_f64(), 8.0);
        assert_eq!(h.shared.track_duration(), Some(Duration::from_secs(8)));
        assert!(h.errors().is_empty(), "{:?}", h.errors());
    }

    /// A preloaded track with silences still hands over without a gap: the skips travel with
    /// the head and the clock jumps where the silences were.
    #[test]
    fn a_preloaded_track_with_silences_takes_over_without_a_gap() {
        let path = silence_song();
        let mut h = Harness::new();
        skip_on(&h);
        load_file(&mut h, "chirp_16_44.flac", Duration::ZERO);
        h.run_until("la pista sonando", |h| h.state() == State::Playing && h.heard > 2000);
        h.engine.handle(Command::Preload(silence_track(path.clone()), 41));
        h.run_until("la precarga lista", preload_ready);

        h.play_to_the_end();
        let _ = std::fs::remove_file(&path);
        // 1 s of chirp plus 5.15 s of shortened song.
        assert_near(h.seconds_heard(), 1.0 + 5.15);
        let change = take_change(&mut h).expect("the handover");
        assert_eq!(change.tag, 41);
        assert_near(h.shared.position().as_secs_f64(), 8.0);
        assert!(h.errors().is_empty(), "{:?}", h.errors());
    }
}
