//! Volume math and channel juggling.
//!
//! Everything here is pure: no threads, no device, no clock. That keeps the fiddly parts
//! (decibels, mono/stereo conversions) easy to test.

/// The most gain volume normalization may add, in dB. Normalization only ever turns a loud track
/// down: boosting a quiet one would clip it, so the cap is 0 dB. Raise it to allow a boost.
pub const MAX_NORMALIZATION_GAIN_DB: f32 = 0.0;

/// Where the soft limiter starts to bend the signal. Everything below passes through untouched.
const LIMITER_KNEE: f32 = 0.8;

/// Turns decibels into a linear gain. 0 dB is 1.0, -6 dB is about 0.5.
pub fn db_to_gain(db: f32) -> f32 {
    if !db.is_finite() {
        return 1.0;
    }
    if db <= -60.0 {
        // Below this it is inaudible anyway and the power keeps the numbers tidy.
        return 0.0;
    }
    10f32.powf(db / 20.0)
}

/// The linear gain volume normalization applies for a track that asks for `db`, never above
/// [`MAX_NORMALIZATION_GAIN_DB`].
pub fn normalization_gain(db: f32) -> f32 {
    normalization_gain_capped(db, MAX_NORMALIZATION_GAIN_DB)
}

fn normalization_gain_capped(db: f32, max_db: f32) -> f32 {
    if !db.is_finite() {
        return 1.0;
    }
    db_to_gain(db.min(max_db))
}

/// The linear gain of a track, from its ReplayGain-style values: `db` is the gain the tags ask
/// for and `peak` the highest sample of the track (1.0 is full scale).
///
/// The gain is [`normalization_gain`] (so never above 0 dB), limited so that `peak * gain` stays
/// at or under full scale: the gain is never more than `1 / peak`. A missing peak counts as 1.0
/// (no limit beyond the cap); a peak that makes no sense (zero, negative, NaN, infinite) counts as
/// missing. Masters whose peak is above 1.0 (inter-sample overs) are turned down to fit.
pub fn track_gain(db: f32, peak: Option<f32>) -> f32 {
    limit_by_peak(normalization_gain(db), peak)
}

/// Keeps `gain` from pushing `peak` past full scale. With a peak under 1.0 the limit is above 1.0
/// and only matters when a boost is allowed.
fn limit_by_peak(gain: f32, peak: Option<f32>) -> f32 {
    let peak = peak.filter(|peak| peak.is_finite() && *peak > 0.0).unwrap_or(1.0);
    gain.min(1.0 / peak)
}

/// [`track_gain`] with the cap given, so the boost case can be tested whatever the constant says.
#[cfg(test)]
fn track_gain_capped(db: f32, peak: Option<f32>, max_db: f32) -> f32 {
    limit_by_peak(normalization_gain_capped(db, max_db), peak)
}

/// A soft limiter for one sample: it leaves the signal alone up to [`LIMITER_KNEE`] and then bends
/// it smoothly towards 1.0 (never reaching it), so a peak sounds rounded instead of clipped.
pub fn soft_limit(sample: f32) -> f32 {
    if sample.is_nan() {
        return 0.0;
    }
    let level = sample.abs();
    if level <= LIMITER_KNEE {
        return sample;
    }
    let room = 1.0 - LIMITER_KNEE;
    let limited = LIMITER_KNEE + room * ((level - LIMITER_KNEE) / room).tanh();
    limited.copysign(sample)
}

/// Lays planar channels out one after the other (interleaved).
pub fn interleave(planes: &[Vec<f32>], out: &mut Vec<f32>) {
    let channels = planes.len();
    let frames = planes.first().map_or(0, |plane| plane.len());
    out.clear();
    out.reserve(frames * channels);
    for frame in 0..frames {
        for plane in planes {
            out.push(plane[frame]);
        }
    }
}

/// Turns interleaved audio into `dst_channels` channels.
///
/// * stereo to mono averages both sides,
/// * mono to stereo copies the channel,
/// * anything else keeps the first channels and pads with silence.
pub fn remix(src: &[f32], src_channels: usize, dst_channels: usize, out: &mut Vec<f32>) {
    out.clear();
    if src_channels == 0 || dst_channels == 0 {
        return;
    }
    let frames = src.len() / src_channels;
    out.reserve(frames * dst_channels);
    match (src_channels, dst_channels) {
        (1, 1) => out.extend_from_slice(&src[..frames]),
        (1, target) => {
            for &value in &src[..frames] {
                for _ in 0..target {
                    out.push(value);
                }
            }
        }
        (source, 1) => {
            for frame in 0..frames {
                let base = frame * source;
                let sum: f32 = src[base..base + source].iter().sum();
                out.push(sum / source as f32);
            }
        }
        (source, target) => {
            for frame in 0..frames {
                let base = frame * source;
                for channel in 0..target {
                    out.push(if channel < source { src[base + channel] } else { 0.0 });
                }
            }
        }
    }
}

/// Walks the gain from one value to another over `frames` samples, so the volume never jumps.
///
/// `step` is how much the gain moves per frame; the caller keeps the running value.
#[derive(Clone, Copy, Debug)]
pub struct Ramp {
    current: f32,
    target: f32,
    step: f32,
}

impl Ramp {
    /// A ramp that jumps to `value` right away (used when nothing is playing yet).
    pub fn fixed(value: f32) -> Self {
        Ramp { current: value, target: value, step: 0.0 }
    }

    /// The gain to apply to the next sample.
    pub fn next(&mut self) -> f32 {
        if (self.current - self.target).abs() < f32::EPSILON {
            self.current = self.target;
            return self.current;
        }
        if self.step > 0.0 {
            self.current = (self.current + self.step).min(self.target);
        } else {
            self.current = (self.current + self.step).max(self.target);
        }
        self.current
    }

    /// Sets a new target, keeping the current value so the move stays smooth.
    pub fn set_target(&mut self, target: f32, rate: f32, millis: f32) {
        if (self.target - target).abs() < f32::EPSILON {
            return;
        }
        let frames = (millis * 0.001 * rate).max(1.0);
        self.step = (target - self.current) / frames;
        self.target = target;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_db_is_unity() {
        assert!((db_to_gain(0.0) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn minus_six_db_is_half() {
        assert!((db_to_gain(-6.0) - 0.501_187).abs() < 1e-5);
    }

    #[test]
    fn very_quiet_is_silence() {
        assert_eq!(db_to_gain(-80.0), 0.0);
    }

    #[test]
    fn nan_does_not_break_the_gain() {
        assert_eq!(db_to_gain(f32::NAN), 1.0);
    }

    #[test]
    fn interleave_lays_channels_side_by_side() {
        let planes = vec![vec![1.0, 2.0], vec![3.0, 4.0]];
        let mut out = Vec::new();
        interleave(&planes, &mut out);
        assert_eq!(out, vec![1.0, 3.0, 2.0, 4.0]);
    }

    #[test]
    fn stereo_to_mono_averages() {
        let mut out = Vec::new();
        remix(&[1.0, 3.0, 2.0, 4.0], 2, 1, &mut out);
        assert_eq!(out, vec![2.0, 3.0]);
    }

    #[test]
    fn mono_to_stereo_copies() {
        let mut out = Vec::new();
        remix(&[1.0, 2.0], 1, 2, &mut out);
        assert_eq!(out, vec![1.0, 1.0, 2.0, 2.0]);
    }

    #[test]
    fn ramp_reaches_the_target_without_overshooting() {
        let mut ramp = Ramp::fixed(1.0);
        ramp.set_target(0.0, 1000.0, 10.0);
        let mut last = 1.0;
        for _ in 0..1000 {
            last = ramp.next();
            assert!((0.0..=1.0).contains(&last));
        }
        assert_eq!(last, 0.0);
    }

    #[test]
    fn normalization_never_amplifies() {
        // A track that asks for a boost gets none; one that asks for a cut gets it.
        assert_eq!(normalization_gain(6.0), 1.0);
        assert_eq!(normalization_gain(0.0), 1.0);
        assert!((normalization_gain(-6.0) - 0.501_187).abs() < 1e-5);
        assert_eq!(normalization_gain(f32::INFINITY), 1.0);
        assert_eq!(normalization_gain(f32::NAN), 1.0);
        assert_eq!(normalization_gain(f32::NEG_INFINITY), 1.0);
        assert_eq!(normalization_gain(-80.0), 0.0);
    }

    #[test]
    fn the_peak_limits_the_gain() {
        // No peak: the same as plain normalization.
        assert_eq!(track_gain(0.0, None), 1.0);
        assert!((track_gain(-6.0, None) - 0.501_187).abs() < 1e-5);
        // A peak at or under full scale does not touch an attenuation.
        assert!((track_gain(-6.0, Some(0.9)) - 0.501_187).abs() < 1e-5);
        assert_eq!(track_gain(0.0, Some(1.0)), 1.0);
        // A peak above full scale (inter-sample overs) is turned down to fit.
        assert!((track_gain(0.0, Some(2.0)) - 0.5).abs() < 1e-6);
        assert!((track_gain(0.0, Some(1.25)) - 0.8).abs() < 1e-6);
        // Where the tags already turn it down enough, the tags win.
        assert!((track_gain(-12.0, Some(2.0)) - db_to_gain(-12.0)).abs() < 1e-6);
        // The cap still holds: no boost, even with a small peak.
        assert_eq!(track_gain(6.0, Some(0.25)), 1.0);
    }

    #[test]
    fn nonsense_peaks_count_as_missing() {
        for peak in [0.0, -1.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert_eq!(track_gain(0.0, Some(peak)), 1.0, "{peak}");
            assert!((track_gain(-6.0, Some(peak)) - 0.501_187).abs() < 1e-5, "{peak}");
        }
        assert_eq!(track_gain(f32::NAN, Some(2.0)), 0.5);
    }

    /// If the cap is ever raised, a boost may not clip the loudest sample of the track.
    #[test]
    fn a_boost_never_pushes_the_peak_past_full_scale() {
        // +6 dB is x1.995; the peak 0.5 leaves room for x2, so the whole boost goes through.
        let boosted = track_gain_capped(6.0, Some(0.5), 12.0);
        assert!((boosted - db_to_gain(6.0)).abs() < 1e-6);
        // The peak 0.8 only leaves room for x1.25.
        let limited = track_gain_capped(6.0, Some(0.8), 12.0);
        assert!((limited - 1.25).abs() < 1e-6);
        assert!(limited * 0.8 <= 1.0 + 1e-6);
        // Without a peak the boost is limited by the assumed full scale.
        assert_eq!(track_gain_capped(6.0, None, 12.0), 1.0);
        // And the cap applies first.
        assert!((track_gain_capped(6.0, Some(0.1), 3.0) - db_to_gain(3.0)).abs() < 1e-6);
    }

    #[test]
    fn the_limiter_silences_nan() {
        assert_eq!(soft_limit(f32::NAN), 0.0);
    }

    #[test]
    fn the_limiter_leaves_normal_levels_alone() {
        for sample in [0.0, 0.1, -0.5, 0.8, -0.8] {
            assert_eq!(soft_limit(sample), sample);
        }
    }

    #[test]
    fn the_limiter_keeps_peaks_under_full_scale() {
        for sample in [0.9, 1.0, 1.5, 4.0, 100.0] {
            let limited = soft_limit(sample);
            assert!(limited > LIMITER_KNEE && limited <= 1.0, "{sample} -> {limited}");
            assert_eq!(soft_limit(-sample), -limited);
        }
    }

    #[test]
    fn the_limiter_is_smooth_and_never_turns_a_louder_sample_into_a_quieter_one() {
        let mut last = 0.0;
        for step in 0..=2000 {
            let limited = soft_limit(step as f32 * 0.002);
            assert!(limited >= last, "went down at step {step}");
            // No jumps: the output moves less than the input does.
            assert!(limited - last <= 0.002 + 1e-6, "jump at step {step}");
            last = limited;
        }
    }
}
