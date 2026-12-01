//! Skipping long silences in the middle of a track.
//!
//! [`SilenceSkipper`] watches the decoded audio (at the device rate, after resampling) in ~10 ms
//! windows and drops the middle of a silence run that lasts at least `min_ms`: it keeps about
//! 150 ms of it (faded on both ends, so the splice never clicks) and counts the rest as skipped
//! song time. The decoder attaches that skipped time to the next block it queues, so the clock
//! jumps over the silence and stays on the song (lyrics included) while the duration stays the
//! full length.
//!
//! Never touched: the first 1.5 s and the last 3 s of the song (intros, outros and crossfades),
//! silence runs shorter than `min_ms`, and tracks whose length is unknown (then the end cannot
//! be protected, so the decoder does not build one at all).

use std::collections::VecDeque;
use std::time::Duration;

/// How the detector slices the audio, in milliseconds.
const WINDOW_MS: u64 = 10;
/// The start of the track that is never skipped, in milliseconds.
const LEAD_MS: u64 = 1500;
/// The end of the track that is never skipped, in milliseconds.
const TAIL_MS: u64 = 3000;
/// How much of a dropped silence is kept, in whole windows.
const KEEP_WINDOWS: u64 = 150 / WINDOW_MS;
/// The fade on both ends of the kept rest (and on the resume after a drop), in milliseconds.
const FADE_MS: u64 = 20;

/// Turns decibels into the linear RMS the detector compares against.
fn threshold_linear(db: f32) -> f32 {
    if !db.is_finite() {
        return 10f32.powf(-50.0 / 20.0);
    }
    10f32.powf(db.clamp(-90.0, 0.0) / 20.0)
}

/// A silence skipper for one decode run, from `start_song` into a song `duration` long.
///
/// `rate`/`channels` describe the audio fed in (the device rate and channel count), `speed` the
/// playback speed (the song time of a wall frame is `speed / rate` seconds). Single-threaded: the
/// decoder feeds and takes on its own thread.
pub struct SilenceSkipper {
    rate: u32,
    channels: usize,
    speed: f64,
    threshold: f32,
    min_wall: u64,
    keep_wall: u64,
    fade_wall: usize,
    /// Wall frames from the feed start that pass through untouched (the leading guard).
    lead_left: u64,
    /// Wall frames from the feed start where the trailing guard begins.
    tail_at: u64,
    /// Past the trailing guard (or a track too short to have a middle): everything passes.
    tail: bool,
    /// Wall frames fed so far.
    consumed: u64,
    /// Wall frames moved to `emitted` so far.
    emitted_total: u64,
    /// One flag per classified window at the front of `pending`: `true` is quiet.
    classes: VecDeque<bool>,
    /// A long run was confirmed and its rest is being dropped as it arrives.
    dropping: bool,
    /// The resume after a drop still needs its fade-in.
    need_fade_in: bool,
    /// The last frame handed out (for the short crossfade into a kept rest).
    last_out: [f32; 2],
    window: usize,
    win_sum: f64,
    win_n: usize,
    pending: Vec<f32>,
    emitted: Vec<f32>,
    /// Skipped song time not yet reported by `take`.
    skipped_pending: Duration,
    skipped_total: Duration,
}

impl SilenceSkipper {
    /// A skipper for audio at `rate` Hz with `channels` channels. `threshold_db` is the RMS
    /// below which a window counts as silence, `min_ms` how long the quiet must last.
    pub fn new(
        rate: u32,
        channels: usize,
        speed: f32,
        duration: Duration,
        start_song: Duration,
        threshold_db: f32,
        min_ms: u32,
    ) -> Self {
        let rate = rate.max(1);
        let channels = channels.clamp(1, 2);
        let speed = if speed.is_finite() { speed.clamp(0.5, 2.0) as f64 } else { 1.0 };
        let window = ((rate as u64 * WINDOW_MS) / 1000).max(1) as usize;
        let wall_of_ms = |ms: u64| ((ms as f64 * rate as f64 / 1000.0 / speed).round().max(0.0)) as u64;
        let start_ms = start_song.as_millis().min(u64::MAX as u128) as u64;
        let duration_ms = duration.as_millis().min(u64::MAX as u128) as u64;
        let min_wall = wall_of_ms(min_ms.clamp(200, 2000) as u64).max(1);
        let keep_wall = (KEEP_WINDOWS * window as u64).max(1);
        // A track shorter than both guards has no middle: everything passes through.
        let tail = duration_ms.saturating_sub(start_ms) <= LEAD_MS + TAIL_MS;
        SilenceSkipper {
            rate,
            channels,
            speed,
            threshold: threshold_linear(threshold_db),
            min_wall: min_wall.max(keep_wall + window as u64),
            keep_wall,
            fade_wall: wall_of_ms(FADE_MS).max(1) as usize,
            lead_left: wall_of_ms(LEAD_MS.saturating_sub(start_ms)),
            tail_at: wall_of_ms(duration_ms.saturating_sub(TAIL_MS).saturating_sub(start_ms)),
            tail,
            consumed: 0,
            emitted_total: 0,
            classes: VecDeque::new(),
            dropping: false,
            need_fade_in: false,
            last_out: [0.0; 2],
            window,
            win_sum: 0.0,
            win_n: 0,
            pending: Vec::new(),
            emitted: Vec::new(),
            skipped_pending: Duration::ZERO,
            skipped_total: Duration::ZERO,
        }
    }

    /// The song time `wall_frames` wall frames last.
    fn song_of_wall(&self, wall_frames: u64) -> Duration {
        Duration::from_secs_f64(wall_frames as f64 * self.speed / self.rate as f64)
    }

    fn pending_frames(&self) -> u64 {
        self.pending.len() as u64 / self.channels.max(1) as u64
    }

    /// Feeds `frames` interleaved frames. Runs inline on the decoder thread.
    pub fn feed(&mut self, input: &[f32], frames: usize) {
        let channels = self.channels;
        let frames = frames.min(input.len() / channels.max(1));
        if frames == 0 {
            return;
        }
        let mut at = 0;
        // The leading guard passes through without even being classified.
        if self.lead_left > 0 {
            let take = self.lead_left.min(frames as u64) as usize;
            self.emit_raw(&input[..take * channels]);
            self.lead_left -= take as u64;
            self.win_sum = 0.0;
            self.win_n = 0;
            at = take;
        }
        if at >= frames {
            return;
        }
        if self.tail {
            self.emit_raw(&input[at * channels..frames * channels]);
            return;
        }
        let slice = &input[at * channels..frames * channels];
        self.consumed += (slice.len() / channels) as u64;
        self.pending.extend_from_slice(slice);
        // Classify the new frames into ~10 ms windows.
        for frame in slice.chunks(channels) {
            let mut mono = 0.0f64;
            for &sample in frame {
                mono += sample as f64;
            }
            mono /= channels as f64;
            self.win_sum += mono * mono;
            self.win_n += 1;
            if self.win_n >= self.window {
                let rms = (self.win_sum / self.win_n as f64).sqrt();
                self.win_sum = 0.0;
                self.win_n = 0;
                self.classes.push_back(rms < self.threshold as f64);
            }
        }
        self.drain();
    }

    /// Takes up to `max_frames` emitted frames into `out`. Returns the frames and the song time
    /// skipped right before them (the clock jumps by it when this chunk starts playing).
    pub fn take(&mut self, out: &mut Vec<f32>, max_frames: usize) -> (usize, Duration) {
        let channels = self.channels;
        let available = self.emitted.len() / channels.max(1);
        let frames = max_frames.min(available);
        if frames == 0 {
            return (0, Duration::ZERO);
        }
        out.clear();
        out.extend_from_slice(&self.emitted[..frames * channels]);
        self.emitted.drain(..frames * channels);
        let skip = self.skipped_pending;
        self.skipped_pending = Duration::ZERO;
        (frames, skip)
    }

    /// The end of the file: emit everything still buffered, uncut (the tail is protected).
    pub fn flush(&mut self) {
        if self.dropping {
            // A confirmed run reaches the end of the file: what is left of it is the tail.
            self.dropping = false;
            self.need_fade_in = true;
            let rest = self.pending_frames() as usize;
            self.emit_front(rest, true);
            self.classes.clear();
        } else {
            // The file ends the run, whatever its length: shorten it if it qualifies.
            self.win_sum = 0.0;
            self.win_n = 0;
            let run = self.front_run(usize::MAX);
            if run >= self.min_wall {
                self.emit_kept();
                self.drop_front(run - self.keep_wall);
            } else {
                self.emit_front(run as usize, false);
            }
            let rest = self.pending_frames() as usize;
            self.emit_front(rest, self.need_fade_in);
            self.need_fade_in = false;
        }
    }

    /// The quiet windows at the front of `pending`, in wall frames, scanning at most `max`
    /// windows (the caller only needs to know whether the run reached its minimum).
    fn front_run(&self, max: usize) -> u64 {
        let mut run = 0usize;
        for &quiet in self.classes.iter().take(max) {
            if !quiet {
                break;
            }
            run += 1;
        }
        run as u64 * self.window as u64
    }

    /// Every skipped song time so far.
    pub fn skipped_total(&self) -> Duration {
        self.skipped_total
    }

    /// Moves raw `samples` (not from `pending`) to `emitted`, counting them as consumed.
    fn emit_raw(&mut self, samples: &[f32]) {
        let channels = self.channels;
        let frames = samples.len() / channels.max(1);
        if frames == 0 {
            return;
        }
        let start = self.emitted.len();
        self.emitted.extend_from_slice(&samples[..frames * channels]);
        self.consumed += frames as u64;
        self.remember_tail(start, frames);
        self.emitted_total += frames as u64;
    }

    /// Moves `frames` from the front of `pending` to `emitted` (popping their windows).
    fn emit_front(&mut self, frames: usize, fade_in: bool) {
        let channels = self.channels;
        let frames = frames.min(self.pending.len() / channels.max(1));
        if frames == 0 {
            return;
        }
        let start = self.emitted.len();
        self.emitted.extend_from_slice(&self.pending[..frames * channels]);
        self.pending.drain(..frames * channels);
        if fade_in {
            let fade = self.fade_wall.min(frames).max(1);
            for (i, frame) in self.emitted[start..start + frames * channels]
                .chunks_mut(channels)
                .enumerate()
                .take(fade)
            {
                let gain = (i + 1) as f32 / (fade + 1) as f32;
                for sample in frame {
                    *sample *= gain;
                }
            }
        }
        self.remember_tail(start, frames);
        self.emitted_total += frames as u64;
        self.pop_classes(frames / self.window);
    }

    /// Remembers the last emitted frame (for the short crossfade into a kept rest).
    fn remember_tail(&mut self, start: usize, frames: usize) {
        let channels = self.channels;
        let tail = &self.emitted[start + (frames - 1) * channels..start + frames * channels];
        for (i, &sample) in tail.iter().enumerate().take(channels) {
            self.last_out[i] = sample;
        }
    }

    /// Pops `windows` windows from the front of the classified region.
    fn pop_classes(&mut self, windows: usize) {
        for _ in 0..windows {
            if self.classes.pop_front().is_none() {
                break;
            }
        }
    }

    /// Drops `frames` wall frames from the front of `pending`, counting their song time.
    fn drop_front(&mut self, frames: u64) {
        let channels = self.channels;
        let frames = (frames as usize).min(self.pending.len() / channels.max(1)) as u64;
        if frames == 0 {
            return;
        }
        self.pending.drain(..frames as usize * channels);
        let skipped = self.song_of_wall(frames);
        self.skipped_pending += skipped;
        self.skipped_total += skipped;
        self.pop_classes(frames as usize / self.window);
    }

    /// Emits the kept rest of the run front (the first 150 ms, faded on both ends).
    fn emit_kept(&mut self) {
        // Crossfade from the audio before the run, fade out at the end of the rest.
        let channels = self.channels;
        let kept = self.keep_wall as usize;
        let start = self.emitted.len();
        self.emitted.extend_from_slice(&self.pending[..kept * channels]);
        self.pending.drain(..kept * channels);
        let fade = self.fade_wall.min(kept).max(1);
        for (i, frame) in self.emitted[start..start + kept * channels]
            .chunks_mut(channels)
            .enumerate()
        {
            if i < fade {
                let hold = self.last_out;
                let t = (i + 1) as f32 / (fade + 1) as f32;
                for (channel, sample) in frame.iter_mut().enumerate().take(channels) {
                    *sample = hold[channel] * (1.0 - t) + *sample * t;
                }
            }
            if i + fade >= kept {
                let t = (kept - i) as f32 / (fade + 1) as f32;
                let gain = t.clamp(0.0, 1.0);
                for sample in frame.iter_mut() {
                    *sample *= gain;
                }
            }
        }
        self.remember_tail(start, kept);
        self.emitted_total += kept as u64;
        self.pop_classes(kept / self.window);
    }

    /// Emits the kept rest of a confirmed run: the first 150 ms of the front run.
    fn confirm_run(&mut self) {
        if self.keep_wall == 0 {
            return;
        }
        self.emit_kept();
        // Drop the rest of the run counted so far (more may still arrive: `dropping`).
        self.drop_front(self.front_run(usize::MAX));
        self.dropping = true;
    }

    /// Moves everything still buffered to `emitted`: the trailing guard starts here.
    fn enter_tail(&mut self) {
        let rest = self.pending_frames() as usize;
        self.emit_front(rest, self.need_fade_in);
        self.need_fade_in = false;
        self.classes.clear();
        self.dropping = false;
        self.tail = true;
        self.win_sum = 0.0;
        self.win_n = 0;
    }

    /// The main decision loop: emit or drop whole windows from the front of `pending`.
    /// Only whole windows move, so the front run is always exact; measuring it scans at most
    /// the windows of `min_ms` plus one, however long the silence is.
    fn drain(&mut self) {
        // Windows that prove a run without closing it.
        let scan = (self.min_wall / self.window as u64) as usize + 1;
        loop {
            if self.classes.is_empty() {
                break;
            }
            // Front of pending in consumed coordinates.
            let front = self.consumed - self.pending_frames();
            if front + self.window as u64 > self.tail_at {
                self.enter_tail();
                break;
            }
            if self.classes[0] {
                let run = self.front_run(scan);
                // A run reaching into the trailing guard is split there.
                if front + run > self.tail_at {
                    let pre = self.tail_at.saturating_sub(front) / self.window as u64
                        * self.window as u64;
                    if pre >= self.min_wall {
                        self.confirm_run_capped(pre);
                        continue;
                    }
                    self.enter_tail();
                    break;
                }
                if self.dropping {
                    self.drop_front(self.window as u64);
                    continue;
                }
                if run >= self.min_wall {
                    self.confirm_run();
                    continue;
                }
                if run as usize / self.window >= self.classes.len() {
                    // The run may still grow: wait for more audio.
                    break;
                }
                // The run is over and too short: it passes uncut.
                self.emit_front(run as usize, false);
                continue;
            }
            // A loud window: a dropped run ends here with a fade-in.
            if self.dropping {
                self.dropping = false;
                self.need_fade_in = true;
            }
            self.emit_front(self.window, self.need_fade_in);
            self.need_fade_in = false;
        }
    }

    /// Like [`confirm_run`](Self::confirm_run), but only `pre` wall frames of the run may be
    /// dropped (the run reaches into the trailing guard): keeps the first 150 ms, drops up to
    /// `pre`, and flushes everything from the guard on, uncut.
    fn confirm_run_capped(&mut self, pre: u64) {
        if pre < self.keep_wall || self.keep_wall == 0 {
            self.enter_tail();
            return;
        }
        self.emit_kept();
        self.drop_front(pre - self.keep_wall);
        self.enter_tail();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(rate: u32, freq: f64, seconds: f64) -> Vec<f32> {
        let frames = (seconds * rate as f64) as usize;
        (0..frames)
            .map(|n| (2.0 * std::f64::consts::PI * freq * n as f64 / rate as f64).sin() as f32 * 0.5)
            .collect()
    }

    fn interleave(mono: &[f32], channels: usize) -> Vec<f32> {
        let mut out = Vec::with_capacity(mono.len() * channels);
        for &sample in mono {
            for _ in 0..channels {
                out.push(sample);
            }
        }
        out
    }

    /// Runs `samples` through a skipper the way the decoder does: small feeds, prompt takes.
    #[allow(clippy::too_many_arguments)]
    fn run_through(
        samples: &[f32],
        rate: u32,
        channels: usize,
        speed: f32,
        duration: Duration,
        start: Duration,
        threshold_db: f32,
        min_ms: u32,
    ) -> (Vec<f32>, Duration) {
        let mut skipper =
            SilenceSkipper::new(rate, channels, speed, duration, start, threshold_db, min_ms);
        let mut out = Vec::new();
        let mut chunk = Vec::new();
        let mut total_skip = Duration::ZERO;
        for piece in samples.chunks(2048 * channels) {
            let frames = piece.len() / channels;
            skipper.feed(piece, frames);
            loop {
                let (got, skip) = skipper.take(&mut chunk, 1024);
                if got == 0 {
                    break;
                }
                total_skip += skip;
                out.extend_from_slice(&chunk);
            }
        }
        skipper.flush();
        loop {
            let (got, skip) = skipper.take(&mut chunk, 1024);
            if got == 0 {
                break;
            }
            total_skip += skip;
            out.extend_from_slice(&chunk);
        }
        // The pieces add up to the whole.
        assert!((skipper.skipped_total().as_secs_f64() - total_skip.as_secs_f64()).abs() < 1e-9);
        (out, total_skip)
    }

    fn max_step(samples: &[f32], channels: usize) -> f32 {
        samples
            .chunks(channels)
            .map(|frame| frame[0])
            .collect::<Vec<_>>()
            .windows(2)
            .map(|pair| (pair[1] - pair[0]).abs())
            .fold(0.0f32, f32::max)
    }

    #[test]
    fn a_long_middle_silence_is_shortened_without_clicks() {
        let rate = 44_100;
        let channels = 2;
        // The 3 s of silence sit fully in the middle (the last 3 s are protected).
        let mut song = sine(rate, 440.0, 2.0);
        song.extend(vec![0.0; rate as usize * 3]);
        song.extend(sine(rate, 660.0, 3.0));
        let duration = Duration::from_secs(8);
        let input = interleave(&song, channels);
        let (out, skipped) =
            run_through(&input, rate, channels, 1.0, duration, Duration::ZERO, -50.0, 500);
        // 3 s of silence keep ~150 ms.
        let seconds = out.len() as f64 / channels as f64 / rate as f64;
        assert!((seconds - 5.15).abs() < 0.08, "{seconds:.3} s");
        assert!((skipped.as_secs_f64() - 2.85).abs() < 0.08, "{skipped:?}");
        assert!(out.iter().all(|s| s.is_finite()));
        // No clicks: steps stay near the slew of the tones themselves.
        assert!(max_step(&out, channels) < 0.08, "max step {}", max_step(&out, channels));
        // Both tones survive, at full level near their edges (max over a window: a single
        // sample could sit on a zero crossing).
        let edge = |secs: f64| {
            let at = (secs * rate as f64) as usize * channels;
            let span = rate as usize * channels / 20;
            out[at..at + span].iter().map(|s| s.abs()).fold(0.0f32, f32::max)
        };
        assert!(edge(1.0) > 0.2, "first tone gone");
        assert!(edge(seconds - 0.5) > 0.2, "second tone gone");
    }

    #[test]
    fn a_short_silence_passes_through_untouched() {
        let rate = 44_100;
        let channels = 2;
        let mut song = sine(rate, 440.0, 1.0);
        song.extend(vec![0.0; (rate as f64 * 0.3) as usize]);
        song.extend(sine(rate, 660.0, 1.0));
        let duration = Duration::from_secs_f64(song.len() as f64 / rate as f64);
        let input = interleave(&song, channels);
        let (out, skipped) =
            run_through(&input, rate, channels, 1.0, duration, Duration::ZERO, -50.0, 500);
        assert_eq!(skipped, Duration::ZERO);
        assert_eq!(out, input);
    }

    #[test]
    fn edges_of_the_track_are_never_cut() {
        let rate = 44_100;
        let channels = 2;
        // A short track (under both guards): everything passes bit for bit.
        let mut song = vec![0.0; rate as usize];
        song.extend(sine(rate, 440.0, 2.0));
        song.extend(vec![0.0; rate as usize]);
        let duration = Duration::from_secs(4);
        let input = interleave(&song, channels);
        let (out, skipped) =
            run_through(&input, rate, channels, 1.0, duration, Duration::ZERO, -50.0, 500);
        assert_eq!(skipped, Duration::ZERO);
        assert_eq!(out, input);

        // A longer track: leading and trailing silence survive, the middle one does not.
        let mut song = vec![0.0; rate as usize];
        song.extend(sine(rate, 440.0, 2.0));
        song.extend(vec![0.0; rate as usize * 2]);
        song.extend(sine(rate, 660.0, 1.0));
        song.extend(vec![0.0; rate as usize]);
        let duration = Duration::from_secs(7);
        let input = interleave(&song, channels);
        let (out, skipped) =
            run_through(&input, rate, channels, 1.0, duration, Duration::ZERO, -50.0, 500);
        // The middle 2 s reach into the protected tail: only the second before it shrinks.
        let seconds = out.len() as f64 / channels as f64 / rate as f64;
        assert!((seconds - 6.15).abs() < 0.1, "{seconds:.3} s");
        assert!((skipped.as_secs_f64() - 0.85).abs() < 0.1, "{skipped:?}");
        // The first second is still silence and the last one too.
        assert!(out[..rate as usize * channels].iter().all(|&s| s == 0.0));
        assert!(out[out.len() - rate as usize * channels..].iter().all(|&s| s == 0.0));
    }

    #[test]
    fn loud_enough_stays() {
        // -40 dB of noise is above the -50 dB threshold: nothing is quiet here.
        let rate = 44_100;
        let channels = 1;
        let mut song = sine(rate, 440.0, 1.0);
        let noise: Vec<f32> = (0..rate as usize)
            .map(|n| (n as f32 * 0.37).sin() * 0.01)
            .collect();
        song.extend(noise);
        song.extend(sine(rate, 660.0, 1.0));
        let duration = Duration::from_secs(3);
        let (out, skipped) = run_through(&song, rate, channels, 1.0, duration, Duration::ZERO, -50.0, 500);
        assert_eq!(skipped, Duration::ZERO);
        assert_eq!(out, song);
    }

    #[test]
    fn works_at_double_speed_and_in_mono() {
        let rate = 44_100;
        let channels = 1;
        // In song time: 2 s tone, 4 s silence, 4 s tone; at 2x the wall audio is half that.
        let mut song = sine(rate, 440.0, 1.0);
        song.extend(vec![0.0; rate as usize * 2]);
        song.extend(sine(rate, 660.0, 2.0));
        let duration = Duration::from_secs(10);
        let (out, skipped) =
            run_through(&song, rate, channels, 2.0, duration, Duration::ZERO, -50.0, 500);
        // The kept rest is wall time (~150 ms); the skipped song time is doubled.
        let seconds = out.len() as f64 / rate as f64;
        assert!((seconds - 3.15).abs() < 0.1, "{seconds:.3} s");
        assert!((skipped.as_secs_f64() - 3.7).abs() < 0.15, "{skipped:?}");
        assert!(max_step(&out, channels) < 0.08);
    }
}
