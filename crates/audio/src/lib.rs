//! The audio engine: streams a remote file in byte ranges, decodes it and plays it.
//!
//! It knows nothing about YouTube: it gets a URL, its request headers and (optionally) its size.
//! The public API below is the contract the app codes against; keep the names.
//!
//! # How it works
//!
//! * A **fetch thread** downloads the file in 512 KiB ranges and keeps a megabyte ready ahead of
//!   the reader. Seeking jumps straight to the byte it needs.
//! * A **decoder thread** demuxes and decodes the file with Symphonia, resamples it when the file
//!   and the device disagree, and pushes the audio into a queue.
//! * The **device callback** takes the audio out of the queue, applies the volume with a short
//!   ramp so there are no clicks, and hands it to the sound card.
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

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use cpal::traits::HostTrait;

mod decode;
mod device;
mod dsp;
mod engine;
mod http;
mod position;
mod queue;
mod state;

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
    /// A new track, starting at the given position.
    Load(Source, Duration),
    Play,
    Pause,
    Stop,
    Seek(Duration),
}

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
            gain: AtomicU32::new(1.0f32.to_bits()),
            seek: Mutex::new(None),
            resume_at: Mutex::new(None),
            device_error: Mutex::new(None),
            progress: AtomicU32::new(0),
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
        self.queue.set_capacity(rate as usize * 10);
        let now = self.now();
        self.clock.lock().unwrap_or_else(|err| err.into_inner()).set_rate(rate as f64, now);
    }

    /// The gain the callback should ramp towards.
    fn target_gain(&self) -> f32 {
        f32::from_bits(self.gain.load(Ordering::Relaxed))
    }

    fn set_volume(&self, volume: f32) {
        self.volume.store(volume.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
        self.refresh_gain();
    }

    fn set_gain_db(&self, gain_db: f32) {
        self.gain_db.store(gain_db.to_bits(), Ordering::Relaxed);
        self.refresh_gain();
    }

    fn refresh_gain(&self) {
        let volume = f32::from_bits(self.volume.load(Ordering::Relaxed));
        let gain_db = f32::from_bits(self.gain_db.load(Ordering::Relaxed));
        let gain = volume * dsp::normalization_gain(gain_db);
        self.gain.store(gain.to_bits(), Ordering::Relaxed);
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

    /// Asks the decoder to jump to `to`. The epoch tells it which jump this is.
    fn request_seek(&self, epoch: u64, to: Duration) {
        *self.seek.lock().unwrap_or_else(|err| err.into_inner()) = Some((epoch, to));
    }

    /// The jump the decoder has to apply, if any.
    fn take_seek(&self) -> Option<(u64, Duration)> {
        self.seek.lock().unwrap_or_else(|err| err.into_inner()).take()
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

    /// 0.0 ..= 1.0.
    pub fn set_volume(&self, volume: f32) {
        self.shared.set_volume(volume);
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
}
