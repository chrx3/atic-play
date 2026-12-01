//! A ten-band graphic equalizer: peaking biquads in cascade.
//!
//! Everything here is pure: no threads, no device, no clock. The device callback owns an
//! [`EqProcessor`] and feeds it the target settings every round (plain values, read from
//! atomics, so the callback never locks); the processor glides towards them instead of jumping,
//! so changing a gain or toggling the bypass never clicks.
//!
//! The filters follow the public "Audio EQ Cookbook" formulas for a peaking EQ (R. Bristow-Johnson):
//! with `A = 10^(dB/40)`, `w0 = 2*pi*f0/Fs` and `alpha = sin(w0)/2` (Q = 1, about one octave wide),
//! ```text
//! b0 =  1 + alpha*A     b1 = -2*cos(w0)     b2 =  1 - alpha*A
//! a0 =  1 + alpha/A     a1 = -2*cos(w0)     a2 =  1 - alpha/A
//! ```
//! normalized by `a0`. Internals are `f64`; the state is kept per band and per channel.

/// The center of each band, in Hz (one octave apart, 31.5 Hz to 16 kHz).
pub const BAND_FREQUENCIES: [f64; 10] =
    [31.5, 63.0, 125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0, 16000.0];

/// The most any band or the preamp may ask for, in dB.
pub const MAX_DB: f32 = 12.0;

/// How fast the processor glides towards new settings, in seconds. Long enough to swallow a
/// ±12 dB jump without a click, short enough to feel instant.
const GLIDE_SECONDS: f32 = 0.025;

/// What the callback wants the equalizer to do. Plain values: [`EqProcessor::process`] reads
/// one per round and glides towards it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EqSnapshot {
    pub enabled: bool,
    pub preamp_db: f32,
    pub bands: [f32; 10],
    pub auto_headroom: bool,
}

impl EqSnapshot {
    /// Clamps every gain to ±[`MAX_DB`] and turns nonsense into silence-safe values.
    pub fn sanitized(self) -> Self {
        let clean = |db: f32| {
            if db.is_nan() {
                0.0
            } else if db.is_infinite() {
                MAX_DB.copysign(db)
            } else {
                db.clamp(-MAX_DB, MAX_DB)
            }
        };
        let mut bands = self.bands;
        for band in bands.iter_mut() {
            *band = clean(*band);
        }
        EqSnapshot {
            enabled: self.enabled,
            preamp_db: clean(self.preamp_db),
            bands,
            auto_headroom: self.auto_headroom,
        }
    }
}

/// One peaking biquad, normalized (`a0 = 1`).
#[derive(Clone, Copy, Debug)]
struct Biquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
}

/// The coefficients of a peaking band with `gain_db` at `freq` Hz for a rate of `rate` Hz.
fn peaking(gain_db: f32, freq: f64, rate: f64) -> Biquad {
    let rate = rate.max(1.0);
    let a = 10f64.powf(gain_db as f64 / 40.0);
    let w0 = 2.0 * std::f64::consts::PI * freq / rate;
    let (sin, cos) = w0.sin_cos();
    let alpha = sin / 2.0;
    let a0 = 1.0 + alpha / a;
    Biquad {
        b0: (1.0 + alpha * a) / a0,
        b1: -2.0 * cos / a0,
        b2: (1.0 - alpha * a) / a0,
        a1: -2.0 * cos / a0,
        a2: (1.0 - alpha / a) / a0,
    }
}

/// The squared magnitude of `biquad` at `freq` Hz for a rate of `rate` Hz.
fn magnitude_squared(biquad: &Biquad, freq: f64, rate: f64) -> f64 {
    let w = 2.0 * std::f64::consts::PI * freq / rate.max(1.0);
    let cos = w.cos();
    let cos2 = 2.0 * cos * cos - 1.0;
    let num = biquad.b0 * biquad.b0
        + biquad.b1 * biquad.b1
        + biquad.b2 * biquad.b2
        + 2.0 * (biquad.b0 * biquad.b1 + biquad.b1 * biquad.b2) * cos
        + 2.0 * biquad.b0 * biquad.b2 * cos2;
    let den = 1.0
        + biquad.a1 * biquad.a1
        + biquad.a2 * biquad.a2
        + 2.0 * (biquad.a1 + biquad.a1 * biquad.a2) * cos
        + 2.0 * biquad.a2 * cos2;
    if den <= 0.0 || !num.is_finite() || !den.is_finite() {
        return 1.0;
    }
    (num / den).max(0.0)
}

/// The highest the cascade of `coeffs` (times `preamp`) ever gets at the band centers: the
/// compensation that keeps the equalizer from pushing peaks into the limiter.
fn composite_peak(coeffs: &[Biquad; 10], preamp_db: f32) -> f32 {
    let preamp = 10f64.powf(preamp_db as f64 / 20.0);
    let mut peak = preamp;
    // The rate cancels out of the comparison as long as every band is evaluated at the same
    // one; what matters is the shape, sampled where the bands peak.
    let rate = 48_000.0;
    for &freq in &BAND_FREQUENCIES {
        let mut magnitude = preamp;
        for coeff in coeffs {
            magnitude *= magnitude_squared(coeff, freq, rate).sqrt();
        }
        if magnitude.is_finite() {
            peak = peak.max(magnitude);
        }
    }
    peak as f32
}

/// The equalizer the device callback owns: one per stream, rebuilt when the rate or the
/// channel count changes. Holds no heap: fixed arrays only, so `process` never allocates.
///
/// New settings glide towards their target sample by sample (the coefficients themselves are
/// interpolated, so the filter states never jump), over about [`GLIDE_SECONDS`].
pub struct EqProcessor {
    rate: f64,
    channels: usize,
    current: [Biquad; 10],
    target: [Biquad; 10],
    current_preamp: f32,
    target_preamp: f32,
    current_comp: f32,
    target_comp: f32,
    mix: f32,
    target_mix: f32,
    last_target: EqSnapshot,
    /// The target is flat and the coefficients converged: the audio passes untouched.
    unity: bool,
    /// Per channel and band: `x1, x2, y1, y2` (direct form I).
    state: [[[f64; 4]; 10]; 2],
    ready: bool,
}

impl EqProcessor {
    /// A processor for `channels` (1 or 2) interleaved channels at `rate` Hz.
    pub fn new(rate: u32, channels: usize) -> Self {
        let rate = rate.max(1) as f64;
        let flat = peaking(0.0, BAND_FREQUENCIES[0], rate);
        EqProcessor {
            rate,
            channels: channels.clamp(1, 2),
            current: [flat; 10],
            target: [flat; 10],
            current_preamp: 0.0,
            target_preamp: 0.0,
            current_comp: 1.0,
            target_comp: 1.0,
            mix: 0.0,
            target_mix: 0.0,
            last_target: EqSnapshot {
                enabled: false,
                preamp_db: 0.0,
                bands: [0.0; 10],
                auto_headroom: false,
            },
            unity: true,
            state: [[[0.0; 4]; 10]; 2],
            ready: false,
        }
    }

    /// Retunes `target` into coefficients and compensation.
    fn retune(target: &EqSnapshot, rate: f64) -> ([Biquad; 10], f32) {
        let mut coeffs = [peaking(0.0, BAND_FREQUENCIES[0], rate); 10];
        for (coeff, (&gain, &freq)) in
            coeffs.iter_mut().zip(target.bands.iter().zip(BAND_FREQUENCIES.iter()))
        {
            *coeff = peaking(gain, freq, rate);
        }
        let compensation = if target.auto_headroom {
            let peak = composite_peak(&coeffs, target.preamp_db);
            if peak > 1.0 { 1.0 / peak } else { 1.0 }
        } else {
            1.0
        };
        (coeffs, compensation)
    }

    /// Applies the equalizer to `samples` (interleaved) in place, gliding from the current
    /// settings towards `target` sample by sample.
    ///
    /// With the bypass ramped down the buffer is left untouched, bit for bit.
    pub fn process(&mut self, samples: &mut [f32], target: &EqSnapshot) {
        let target = target.sanitized();
        let channels = self.channels;
        if channels == 0 || !samples.len().is_multiple_of(channels) {
            return;
        }
        let frames = samples.len() / channels;
        if frames == 0 {
            return;
        }
        if !self.ready {
            // Start from the target right away on the first block (usually silence): nothing
            // has played yet, so there is nothing to glide from.
            let (coeffs, compensation) = Self::retune(&target, self.rate);
            self.current = coeffs;
            self.target = coeffs;
            self.current_preamp = target.preamp_db;
            self.target_preamp = target.preamp_db;
            self.current_comp = compensation;
            self.target_comp = compensation;
            self.mix = if target.enabled { 1.0 } else { 0.0 };
            self.target_mix = self.mix;
            self.last_target = target;
            self.unity = target_flat(&target);
            self.ready = true;
        } else if target != self.last_target {
            let (coeffs, compensation) = Self::retune(&target, self.rate);
            self.target = coeffs;
            self.target_preamp = target.preamp_db;
            self.target_comp = compensation;
            self.target_mix = if target.enabled { 1.0 } else { 0.0 };
            self.last_target = target;
            self.unity = false;
        }
        if self.mix <= 1e-6 && self.target_mix <= 1e-6 {
            self.mix = 0.0;
            return;
        }
        // One-pole glide per sample: the states track the coefficients, so even a full swing
        // spreads over the glide time instead of clicking.
        let step = 1.0 - (-1.0 / (self.rate * GLIDE_SECONDS as f64)).exp();
        let step_f = step as f32;
        for frame in samples.chunks_mut(channels) {
            // Glide the coefficients, the preamp, the compensation and the bypass mix.
            for (current, wanted) in self.current.iter_mut().zip(self.target.iter()) {
                current.b0 += (wanted.b0 - current.b0) * step;
                current.b1 += (wanted.b1 - current.b1) * step;
                current.b2 += (wanted.b2 - current.b2) * step;
                current.a1 += (wanted.a1 - current.a1) * step;
                current.a2 += (wanted.a2 - current.a2) * step;
            }
            self.current_preamp += (self.target_preamp - self.current_preamp) * step_f;
            self.current_comp += (self.target_comp - self.current_comp) * step_f;
            self.mix += (self.target_mix - self.mix) * step_f;
            if self.unity {
                continue;
            }
            let gain = 10f32.powf(self.current_preamp / 20.0) * self.current_comp;
            let mix = self.mix;
            for (channel, sample) in frame.iter_mut().enumerate().take(channels) {
                let dry = *sample as f64;
                let mut wet = dry;
                let states = &mut self.state[channel];
                for (band, coeff) in states.iter_mut().zip(&self.current) {
                    let y = coeff.b0 * wet + coeff.b1 * band[0] + coeff.b2 * band[1]
                        - coeff.a1 * band[2]
                        - coeff.a2 * band[3];
                    band[1] = band[0];
                    band[0] = wet;
                    band[3] = band[2];
                    band[2] = y;
                    wet = y;
                }
                wet *= gain as f64;
                let out = if wet.is_finite() { dry + (wet - dry) * mix as f64 } else { dry };
                *sample = out as f32;
            }
            // A flat target with converged coefficients passes the audio untouched.
            if !self.unity && target_flat(&self.last_target) && self.converged() {
                self.unity = true;
            }
        }
    }

    /// Whether the gliding coefficients reached their target.
    fn converged(&self) -> bool {
        let mut delta = 0.0f64;
        for (current, wanted) in self.current.iter().zip(self.target.iter()) {
            delta = delta
                .max((current.b0 - wanted.b0).abs())
                .max((current.b1 - wanted.b1).abs())
                .max((current.b2 - wanted.b2).abs())
                .max((current.a1 - wanted.a1).abs())
                .max((current.a2 - wanted.a2).abs());
        }
        delta < 1e-12
            && (self.current_preamp - self.target_preamp).abs() < 1e-7
            && (self.current_comp - self.target_comp).abs() < 1e-7
            && (self.mix - self.target_mix).abs() < 1e-7
    }
}

/// Whether the snapshot asks for no shaping at all.
fn target_flat(target: &EqSnapshot) -> bool {
    target.preamp_db.abs() < 1e-9 && target.bands.iter().all(|gain| gain.abs() < 1e-9)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(bands: [f32; 10]) -> EqSnapshot {
        EqSnapshot { enabled: true, preamp_db: 0.0, bands, auto_headroom: false }
    }

    /// A sine at `freq` Hz, `seconds` long, at `rate` Hz.
    fn sine(rate: u32, freq: f64, seconds: f64) -> Vec<f32> {
        let frames = (seconds * rate as f64) as usize;
        (0..frames)
            .map(|n| (2.0 * std::f64::consts::PI * freq * n as f64 / rate as f64).sin() as f32)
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

    /// The RMS of `samples` past the first 50 ms (past the start-up transient).
    fn settled_rms(samples: &[f32], rate: u32, channels: usize) -> f32 {
        let skip = (rate as usize / 20) * channels;
        let window = &samples[skip.min(samples.len())..];
        (window.iter().map(|s| s * s).sum::<f32>() / window.len() as f32).sqrt()
    }

    #[test]
    fn flat_is_identity_within_a_millionth() {
        for enabled in [false, true] {
            let target =
                EqSnapshot { enabled, preamp_db: 0.0, bands: [0.0; 10], auto_headroom: false };
            for channels in [1, 2] {
                let mut processor = EqProcessor::new(48_000, channels);
                let tone = sine(48_000, 1000.0, 0.5);
                let mut samples = interleave(&tone, channels);
                let before = samples.clone();
                // Several blocks, like the callback would feed them.
                for chunk in samples.chunks_mut(1024 * channels) {
                    processor.process(chunk, &target);
                }
                if !enabled {
                    assert_eq!(samples, before, "channels={channels}: bypass must copy bit for bit");
                } else {
                    let worst = samples
                        .iter()
                        .zip(&before)
                        .map(|(a, b)| (a - b).abs())
                        .fold(0.0f32, f32::max);
                    assert!(worst < 1e-6, "channels={channels}: worst drift {worst}");
                }
            }
        }
    }

    #[test]
    fn a_band_boosts_its_center_by_six_db() {
        for channels in [1, 2] {
            for (band, &freq) in BAND_FREQUENCIES.iter().enumerate() {
                let mut bands = [0.0; 10];
                bands[band] = 6.0;
                let target = snapshot(bands);
                let mut processor = EqProcessor::new(48_000, channels);
                let tone = sine(48_000, freq, 1.0);
                let input_rms =
                    (tone.iter().map(|s| s * s).sum::<f32>() / tone.len() as f32).sqrt();
                let mut samples = interleave(&tone, channels);
                for chunk in samples.chunks_mut(2048 * channels) {
                    processor.process(chunk, &target);
                }
                let ratio = settled_rms(&samples, 48_000, channels) / input_rms;
                // +6 dB is x1.995.
                assert!(
                    (ratio - 1.995).abs() < 0.08,
                    "band {band} ({freq} Hz, ch={channels}): ratio {ratio:.3}"
                );
            }
        }
    }

    #[test]
    fn far_bands_stay_put() {
        // +6 dB at 1 kHz must barely move a 125 Hz tone (three octaves away).
        let mut bands = [0.0; 10];
        bands[5] = 6.0;
        let target = snapshot(bands);
        let mut processor = EqProcessor::new(48_000, 2);
        let tone = sine(48_000, 125.0, 1.0);
        let input_rms = (tone.iter().map(|s| s * s).sum::<f32>() / tone.len() as f32).sqrt();
        let mut samples = interleave(&tone, 2);
        for chunk in samples.chunks_mut(2048 * 2) {
            processor.process(chunk, &target);
        }
        let ratio = settled_rms(&samples, 48_000, 2) / input_rms;
        assert!((ratio - 1.0).abs() < 0.02, "leakage ratio {ratio:.4}");
    }

    #[test]
    fn hot_changes_glide_without_clicks() {
        // DC shows any jump: a step in the output is a click by definition. Fresh signal for
        // every stage, like the callback feeds it; only the processor keeps its history.
        let rate = 48_000;
        let mut processor = EqProcessor::new(rate, 2);
        let down = snapshot([-12.0; 10]);
        let up = snapshot([12.0; 10]);
        let mut samples = vec![0.5f32; rate as usize * 2];
        for chunk in samples.chunks_mut(1024 * 2) {
            processor.process(chunk, &down);
        }
        // Flip all bands at once, mid-stream.
        let mut worst_step = 0.0f32;
        let mut last = 0.5f32;
        samples.fill(0.5);
        for chunk in samples.chunks_mut(512 * 2) {
            processor.process(chunk, &up);
            for &sample in chunk.iter().step_by(2) {
                worst_step = worst_step.max((sample - last).abs());
                last = sample;
            }
        }
        assert!(worst_step < 0.02, "a click of {worst_step:.4}");
        // And toggling the bypass is smooth too.
        let off = EqSnapshot { enabled: false, ..up };
        worst_step = 0.0;
        samples.fill(0.5);
        for chunk in samples.chunks_mut(512 * 2) {
            processor.process(chunk, &off);
            for &sample in chunk.iter().step_by(2) {
                worst_step = worst_step.max((sample - last).abs());
                last = sample;
            }
        }
        assert!(worst_step < 0.02, "a click of {worst_step:.4} on bypass");
    }

    #[test]
    fn no_nan_with_extreme_settings() {
        let target =
            EqSnapshot { enabled: true, preamp_db: 12.0, bands: [12.0; 10], auto_headroom: true };
        for channels in [1, 2] {
            let mut processor = EqProcessor::new(44_100, channels);
            let mut samples = vec![0.99f32; 44_100 * channels / 10];
            for chunk in samples.chunks_mut(512 * channels) {
                processor.process(chunk, &target);
            }
            assert!(samples.iter().all(|s| s.is_finite()), "channels={channels}");
            assert!(samples.iter().all(|s| s.abs() <= 1.0), "over full scale");
        }
    }

    #[test]
    fn the_headroom_keeps_a_boost_under_full_scale() {
        // +12 dB on every band would clip hard without compensation.
        let target =
            EqSnapshot { enabled: true, preamp_db: 0.0, bands: [12.0; 10], auto_headroom: true };
        let mut processor = EqProcessor::new(48_000, 2);
        let tone = sine(48_000, 1000.0, 0.5);
        let mut samples = interleave(&tone, 2);
        for chunk in samples.chunks_mut(1024 * 2) {
            processor.process(chunk, &target);
        }
        // Past the start-up transient: the curve, not clipping.
        let settled = &samples[48_000 / 10 * 2..];
        assert!(!settled.is_empty());
        assert!(settled.iter().all(|s| s.abs() <= 1.0));
    }

    #[test]
    fn a_new_rate_retunes_the_bands() {
        // +6 dB at 1 kHz measures the same at 44.1 and 96 kHz.
        for rate in [44_100, 96_000] {
            let mut bands = [0.0; 10];
            bands[5] = 6.0;
            let target = snapshot(bands);
            let mut processor = EqProcessor::new(rate, 2);
            let tone = sine(rate, 1000.0, 1.0);
            let input_rms = (tone.iter().map(|s| s * s).sum::<f32>() / tone.len() as f32).sqrt();
            let mut samples = interleave(&tone, 2);
            for chunk in samples.chunks_mut(2048 * 2) {
                processor.process(chunk, &target);
            }
            let ratio = settled_rms(&samples, rate, 2) / input_rms;
            assert!((ratio - 1.995).abs() < 0.08, "rate {rate}: ratio {ratio:.3}");
        }
    }

    #[test]
    fn insane_settings_are_sanitized() {
        let target = EqSnapshot {
            enabled: true,
            preamp_db: f32::NAN,
            bands: [100.0, -100.0, f32::INFINITY, f32::NEG_INFINITY, f32::NAN, 0.0, 0.0, 0.0, 0.0, 0.0],
            auto_headroom: true,
        }
        .sanitized();
        assert_eq!(target.preamp_db, 0.0);
        assert_eq!(target.bands[0], 12.0);
        assert_eq!(target.bands[1], -12.0);
        assert_eq!(&target.bands[2..5], &[12.0, -12.0, 0.0]);
    }
}
