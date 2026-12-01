//! The sleep timer: pause after a while or when the song ends, with a short fade first.
//!
//! Pure state machine (no audio, no clock): the model feeds wall seconds to it while the
//! "Reproduciendo" sheet is open and the timer tells it how loud to play and when to pause.

/// Seconds of fade before pausing: the volume glides from the user's level to silence.
pub const FADE_SECS: f32 = 10.0;

/// What the timer waits for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SleepKind {
    /// Pause after this many wall minutes.
    Minutes(u32),
    /// Pause when the song with this id ends naturally (without starting the next one).
    EndOfTrack { track_id: String },
}

/// The timer. `remaining` counts wall seconds down (minutes mode); `fading` counts the fade down
/// once it started. In end-of-track mode both stay zero until the song ends.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SleepTimer {
    pub kind: Option<SleepKind>,
    pub remaining: f32,
    pub fading: f32,
}

impl SleepTimer {
    pub fn is_active(&self) -> bool {
        self.kind.is_some()
    }

    /// Whether the timer pauses when `track_id` ends (and the preload must stay cleared).
    pub fn is_end_of_track(&self) -> bool {
        matches!(self.kind, Some(SleepKind::EndOfTrack { .. }))
    }

    /// The id the end-of-track timer waits for, if any.
    pub fn waited_track(&self) -> Option<&str> {
        match &self.kind {
            Some(SleepKind::EndOfTrack { track_id }) => Some(track_id),
            _ => None,
        }
    }

    pub fn set_minutes(&mut self, minutes: u32) {
        let minutes = minutes.clamp(1, 480);
        self.kind = Some(SleepKind::Minutes(minutes));
        self.remaining = minutes as f32 * 60.0;
        self.fading = 0.0;
    }

    pub fn set_end_of_track(&mut self, track_id: String) {
        self.kind = Some(SleepKind::EndOfTrack { track_id });
        self.remaining = 0.0;
        self.fading = 0.0;
    }

    pub fn cancel(&mut self) {
        self.kind = None;
        self.remaining = 0.0;
        self.fading = 0.0;
    }

    /// "14:32" while counting down, "Fundido…" while fading, "Al terminar" for end-of-track.
    pub fn remaining_text(&self) -> String {
        if self.fading > 0.0 {
            return "Fundido…".to_string();
        }
        match &self.kind {
            None => String::new(),
            Some(SleepKind::EndOfTrack { .. }) => "Al terminar".to_string(),
            Some(SleepKind::Minutes(_)) => {
                let secs = self.remaining.max(0.0) as u32;
                format!("{}:{:02}", secs / 60, secs % 60)
            }
        }
    }

    /// Volume scale while fading (1 = user's level, 0 = silence). `None` when not fading.
    pub fn fade_scale(now_fading: f32) -> f32 {
        (now_fading / FADE_SECS).clamp(0.0, 1.0)
    }

    /// Advances `dt` wall seconds. Returns the volume scale to apply (`Some` while fading) and
    /// whether the timer just finished and the app must pause now.
    ///
    /// In minutes mode the countdown runs even while paused (it is wall time); when `FADE_SECS`
    /// are left the fade starts. In end-of-track mode only `track_ended` for the waited song
    /// finishes it; a manual song change cancels it (the waited song is gone).
    pub fn tick(
        &mut self,
        dt: f32,
        current_track_id: Option<&str>,
        track_ended: bool,
    ) -> SleepTick {
        let Some(kind) = self.kind.clone() else {
            return SleepTick::default();
        };
        match kind {
            SleepKind::Minutes(_) => {
                if self.fading > 0.0 {
                    self.fading = (self.fading - dt).max(0.0);
                    let scale = Self::fade_scale(self.fading.max(0.0));
                    if self.fading <= 0.0 {
                        self.cancel();
                        return SleepTick { volume_scale: Some(0.0), finished: true };
                    }
                    return SleepTick { volume_scale: Some(scale), finished: false };
                }
                self.remaining = (self.remaining - dt).max(0.0);
                if self.remaining <= FADE_SECS {
                    self.fading = self.remaining.max(0.0);
                    let scale = Self::fade_scale(self.fading);
                    if self.remaining <= 0.0 {
                        self.cancel();
                        return SleepTick { volume_scale: Some(0.0), finished: true };
                    }
                    return SleepTick { volume_scale: Some(scale), finished: false };
                }
                SleepTick::default()
            }
            SleepKind::EndOfTrack { track_id } => {
                let current = current_track_id.unwrap_or_default();
                if current != track_id {
                    // The user moved on by hand: the waited song is gone.
                    self.cancel();
                    return SleepTick::default();
                }
                if track_ended {
                    self.cancel();
                    return SleepTick { volume_scale: None, finished: true };
                }
                SleepTick::default()
            }
        }
    }
}

/// What a `tick` asks the model to do.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SleepTick {
    /// While fading: multiply the user's volume by this (0..=1) on the engine only.
    pub volume_scale: Option<f32>,
    /// The timer finished: pause now (and restore the user's volume).
    pub finished: bool,
}

/// Whether stopping playback cancels the sleep timer: always. Nothing will pause later, so
/// a minutes timer left running would fade silence and announce a pause over a stopped list.
pub fn stop_cancels_sleep() -> bool {
    true
}

/// Whether the sleep fade may touch the engine volume: only with a song loaded. Fading while
/// `audio_ready` is false moves no audible sound.
pub fn may_touch_volume(audio_ready: bool) -> bool {
    audio_ready
}

/// What the model does when a preloaded handover lands while the end-of-track timer is active.
///
/// A crossfade that already melted into the next track cannot be undone (the mixed audio is
/// queued): the handover must be applied and the pause lands on the new song, so the model
/// matches what the engine already plays. Discarding it would leave the engine on song B while
/// the model still shows song A.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SleepHandover {
    /// Apply the handover, then pause on the new song with the timer toast.
    AdvanceThenPause,
}

/// How a track change is treated while the sleep timer is active: handovers of the waited song
/// pause on the new track; anything else is applied normally.
pub fn sleep_handover_action(end_of_track: bool) -> Option<SleepHandover> {
    end_of_track.then_some(SleepHandover::AdvanceThenPause)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minutes_count_down_then_fade_then_finish() {
        let mut timer = SleepTimer::default();
        timer.set_minutes(15);
        assert_eq!(timer.remaining, 900.0);
        assert_eq!(timer.remaining_text(), "15:00");
        // Most of the wait: nothing to do.
        let tick = timer.tick(60.0, Some("ytm:a"), false);
        assert_eq!(tick, SleepTick::default());
        assert_eq!(timer.remaining_text(), "14:00");
        // Ten seconds left: the fade starts at full volume and glides down.
        timer.remaining = 10.0;
        let tick = timer.tick(0.0, Some("ytm:a"), false);
        assert!((tick.volume_scale.unwrap() - 1.0).abs() < 1e-6);
        assert!(!tick.finished);
        assert_eq!(timer.remaining_text(), "Fundido…");
        let tick = timer.tick(5.0, Some("ytm:a"), false);
        assert!((tick.volume_scale.unwrap() - 0.5).abs() < 1e-6);
        assert!(!tick.finished);
        let tick = timer.tick(5.0, Some("ytm:a"), false);
        assert!(tick.finished);
        assert!(!timer.is_active());
    }

    #[test]
    fn the_fade_curve_is_linear_and_bounded() {
        assert!((SleepTimer::fade_scale(10.0) - 1.0).abs() < 1e-6);
        assert!((SleepTimer::fade_scale(5.0) - 0.5).abs() < 1e-6);
        assert_eq!(SleepTimer::fade_scale(0.0), 0.0);
        assert_eq!(SleepTimer::fade_scale(99.0), 1.0);
    }

    #[test]
    fn end_of_track_finishes_only_for_the_waited_song() {
        let mut timer = SleepTimer::default();
        timer.set_end_of_track("ytm:a".to_string());
        assert_eq!(timer.remaining_text(), "Al terminar");
        assert!(timer.is_end_of_track());
        // Another song ending does nothing (and cancels: the user moved on).
        let tick = timer.tick(1.0, Some("ytm:b"), true);
        assert!(!tick.finished);
        assert!(!timer.is_active());
        // The waited song ending finishes it.
        timer.set_end_of_track("ytm:a".to_string());
        let tick = timer.tick(1.0, Some("ytm:a"), true);
        assert!(tick.finished);
        assert!(!timer.is_active());
    }

    #[test]
    fn cancel_clears_everything() {
        let mut timer = SleepTimer::default();
        timer.set_minutes(30);
        timer.tick(870.0, Some("ytm:a"), false);
        timer.cancel();
        assert!(!timer.is_active());
        assert_eq!(timer.remaining_text(), "");
    }

    #[test]
    fn a_handover_during_end_of_track_pauses_on_the_new_song() {
        // The waited song already melted into the next one: apply the handover, then pause.
        assert_eq!(
            sleep_handover_action(true),
            Some(SleepHandover::AdvanceThenPause)
        );
        assert_eq!(sleep_handover_action(false), None);
    }

    #[test]
    fn stopping_cancels_the_timer_and_silence_gets_no_fade() {
        assert!(stop_cancels_sleep());
        assert!(may_touch_volume(true));
        assert!(!may_touch_volume(false));
    }
}
