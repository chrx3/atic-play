//! The output device: opening it, and keeping up with it.
//!
//! The device can go away (headphones unplugged) or change (the system default moves to another
//! one, or the user picks another). [`DeviceOutput`] notices all of that, opens the device that
//! should be in use and tells the engine, which carries on from the same position. With no device
//! at all it keeps trying every couple of seconds instead of giving up.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

use crate::engine::{DeviceChange, Format, Output};
use crate::{dsp, DeviceInfo, Shared};

/// How often the engine tries to open a device while it has none.
const RETRY_EVERY: Duration = Duration::from_secs(2);

/// How often it looks at whether the system default device is still the one in use.
const CHECK_EVERY: Duration = Duration::from_secs(2);

/// The least time between two attempts to rebuild a stream that keeps failing.
const REBUILD_GAP: Duration = Duration::from_millis(500);

/// Picks a configuration the engine can work with: f32 samples, at most two channels.
pub fn pick_config(device: &cpal::Device) -> Result<cpal::SupportedStreamConfig> {
    let default = device
        .default_output_config()
        .context("el dispositivo de audio no tiene una configuración de salida")?;
    if default.sample_format() == cpal::SampleFormat::F32 {
        return Ok(default);
    }

    let ranges = device.supported_output_configs().context("no se pudieron ver los formatos del dispositivo")?;
    pick_config_from_ranges(ranges).ok_or_else(|| {
        anyhow::anyhow!(
            "el dispositivo de audio no ofrece una salida de 32 bits en coma flotante (y el motor la necesita)"
        )
    })
}

/// Picks a configuration the engine can work with out of the ranges a device offers: f32
/// samples, stereo when possible, at 48 kHz clamped into what the device offers (a DAC whose
/// lowest rate is above 48 kHz gets its lowest rate instead of an error).
fn pick_config_from_ranges(
    ranges: impl IntoIterator<Item = cpal::SupportedStreamConfigRange>,
) -> Option<cpal::SupportedStreamConfig> {
    let mut fallback = None;
    for range in ranges {
        if range.sample_format() != cpal::SampleFormat::F32 || range.channels() > 2 {
            continue;
        }
        let clamped = 48_000u32.clamp(range.min_sample_rate().0, range.max_sample_rate().0);
        let Some(config) = range.try_with_sample_rate(cpal::SampleRate(clamped)) else { continue };
        if range.channels() == 2 {
            return Some(config);
        }
        fallback.get_or_insert(config);
    }
    fallback
}

/// The system's output devices, with the default one marked.
pub fn list_output_devices() -> Vec<DeviceInfo> {
    let host = cpal::default_host();
    let default_name = host.default_output_device().and_then(|device| device.name().ok());
    let Ok(devices) = host.output_devices() else { return Vec::new() };
    devices
        .filter_map(|device| device.name().ok())
        .map(|name| DeviceInfo {
            is_default: default_name.as_deref() == Some(name.as_str()),
            id: name.clone(),
            name,
        })
        .collect()
}

/// The configuration that runs a device at `rate`, from what it supports: f32 samples and at most
/// two channels, with as many channels as `channels` if possible and otherwise stereo.
fn config_for_rate(
    ranges: impl IntoIterator<Item = cpal::SupportedStreamConfigRange>,
    rate: u32,
    channels: u16,
) -> Option<cpal::SupportedStreamConfig> {
    let mut best: Option<cpal::SupportedStreamConfig> = None;
    for range in ranges {
        if range.sample_format() != cpal::SampleFormat::F32 || range.channels() > 2 {
            continue;
        }
        let Some(config) = range.try_with_sample_rate(cpal::SampleRate(rate)) else { continue };
        if config.channels() == channels {
            return Some(config);
        }
        let better = best.as_ref().is_none_or(|best| config.channels() == 2 && best.channels() != 2);
        if better {
            best = Some(config);
        }
    }
    best
}

/// Builds the output stream and the callback that feeds it.
fn build_stream(
    device: &cpal::Device,
    config: &cpal::SupportedStreamConfig,
    shared: &Arc<Shared>,
) -> Result<cpal::Stream> {
    let channels = config.channels() as usize;
    let rate = config.sample_rate().0 as f32;

    let data_shared = Arc::clone(shared);
    let error_shared = Arc::clone(shared);
    let mut ramp = dsp::Ramp::fixed(0.0);
    let mut eq = crate::eq::EqProcessor::new(config.sample_rate().0, channels);

    let stream = device
        .build_output_stream::<f32, _, _>(
            &config.config(),
            move |out: &mut [f32], _: &cpal::OutputCallbackInfo| {
                out.fill(0.0);

                // Take whatever the decoder has ready, straight into the device's buffer.
                // `take_into` drops the queue lock before waking the decoder, and `render`
                // below only moves the clock under its own lock: the callback never wakes
                // anyone while holding a lock.
                let (count, skip) = data_shared.queue.take_into(out, channels);
                // Skipped silence starts playing now: the position keeps counting song time.
                if !skip.is_zero() {
                    data_shared.advance_clock(skip);
                }
                // A short take is an underrun only while audio flows (not while loading or
                // right after a jump) and the decoder is still producing.
                if count * channels < out.len()
                    && data_shared.audible()
                    && !data_shared.queue.is_drained()
                    && data_shared.now().as_millis() as u64
                        > data_shared.last_reset_ms().saturating_add(500)
                {
                    data_shared.note_underrun();
                }

                // The equalizer glides towards its settings (plain atomics, no locks); the
                // bypass leaves the buffer untouched, bit for bit.
                eq.process(out, &data_shared.eq_snapshot());

                // Apply the volume with a short ramp so there are no clicks, and keep the peaks
                // under full scale with the soft limiter.
                let target = data_shared.target_gain();
                ramp.set_target(target, rate, 15.0);
                let mut limited = false;
                for sample in out.iter_mut() {
                    let amplified = *sample * ramp.next();
                    // `dsp` bends the signal above its knee (0.8): note when that happens.
                    if amplified.abs() > 0.8 {
                        limited = true;
                    }
                    *sample = dsp::soft_limit(amplified);
                }
                if limited {
                    data_shared.note_limiter();
                }

                // Only the frames with audio move the position: while the track is loading (or
                // stalled) the callback keeps running with nothing to play, and counting those
                // frames would put the clock ahead of the sound.
                data_shared.render(count as u64);
            },
            move |err| {
                error_shared.device_failed(format!("el dispositivo de audio falló: {err}"));
            },
            None,
        )
        .context("no se pudo abrir el dispositivo de audio")?;

    Ok(stream)
}

/// A device with its stream running.
struct OpenDevice {
    /// Dropping it closes the stream.
    stream: cpal::Stream,
    /// The name it had when it was opened, to tell when the device that should be in use is
    /// another one.
    name: Option<String>,
    device: cpal::Device,
    config: cpal::SupportedStreamConfig,
}

/// The real output: a cpal stream on the chosen (or default) device, rebuilt when the device
/// changes.
pub struct DeviceOutput {
    shared: Arc<Shared>,
    open: Option<OpenDevice>,
    /// The device the user chose, by name. `None` is the system default.
    selected: Option<String>,
    /// Whether the engine wants sound (the stream plays) or silence (it is paused).
    playing: bool,
    /// The earliest moment to try to open a device again.
    next_try: Instant,
    /// The next moment to compare the default device with the one in use.
    next_check: Instant,
    /// When the last stream was built.
    last_build: Instant,
    /// Whether the engine already heard that there is no device. It hears it once per outage.
    reported: bool,
}

impl DeviceOutput {
    /// Opens `device` with `config`. If that fails the output starts without a device and
    /// retries on its own; the reason comes back so the engine can report it.
    pub fn open(
        device: cpal::Device,
        config: cpal::SupportedStreamConfig,
        shared: Arc<Shared>,
    ) -> (Self, Option<String>) {
        let now = Instant::now();
        let mut output = DeviceOutput {
            shared,
            open: None,
            selected: None,
            playing: false,
            next_try: now,
            next_check: now + CHECK_EVERY,
            last_build: now,
            reported: false,
        };
        let failure = match output.open_with(&device, &config) {
            Ok(_) => None,
            Err(err) => {
                output.reported = true;
                Some(no_device_message(&err))
            }
        };
        (output, failure)
    }

    fn open_with(&mut self, device: &cpal::Device, config: &cpal::SupportedStreamConfig) -> Result<Format> {
        let stream = build_stream(device, config, &self.shared)?;
        if self.playing {
            let _ = stream.play();
        } else {
            let _ = stream.pause();
        }
        self.shared.set_device_name(device.name().ok());
        self.open = Some(OpenDevice {
            stream,
            name: device.name().ok(),
            device: device.clone(),
            config: config.clone(),
        });
        self.last_build = Instant::now();
        Ok(Format { rate: config.sample_rate().0, channels: config.channels() as usize })
    }

    /// The device that should be in use: the one the user chose, or the system default when none
    /// was chosen or the chosen one is not there.
    fn wanted_device(&self) -> Result<cpal::Device> {
        let host = cpal::default_host();
        if let Some(id) = &self.selected {
            let chosen = host
                .output_devices()
                .ok()
                .and_then(|mut devices| devices.find(|device| device.name().ok().as_deref() == Some(id)));
            match chosen {
                Some(device) => return Ok(device),
                None => log::warn!("the chosen output device \"{id}\" is not there: using the default"),
            }
        }
        host.default_output_device().context("no hay un dispositivo de salida de audio")
    }

    /// Opens the device that should be in use right now.
    fn open_wanted(&mut self) -> Result<Format> {
        let device = self.wanted_device()?;
        let config = pick_config(&device)?;
        self.open_with(&device, &config)
    }

    /// Whether the device that should be in use is no longer the one that is.
    fn wanted_changed(&self) -> bool {
        let Some(open) = &self.open else { return false };
        match self.wanted_device() {
            Err(_) => true,
            Ok(device) => match (device.name().ok(), &open.name) {
                (Some(now), Some(before)) => now != *before,
                _ => false,
            },
        }
    }
}

fn no_device_message(err: &anyhow::Error) -> String {
    format!("no hay salida de audio disponible ({err:#}); se vuelve a intentar cada 2 s")
}

impl Output for DeviceOutput {
    fn play(&mut self) {
        self.playing = true;
        if let Some(open) = &self.open {
            let _ = open.stream.play();
        }
    }

    fn pause(&mut self) {
        self.playing = false;
        if let Some(open) = &self.open {
            let _ = open.stream.pause();
        }
    }

    fn select_device(&mut self, id: Option<String>) {
        if self.selected == id {
            return;
        }
        self.selected = id;
        // Close the stream now; the next `poll` opens the new device without waiting.
        self.open = None;
        self.next_try = Instant::now();
    }

    fn negotiate_rate(&mut self, rate: u32) -> Option<Format> {
        let previous = self.open.take()?;
        let wanted = previous
            .device
            .supported_output_configs()
            .ok()
            .and_then(|ranges| config_for_rate(ranges, rate, previous.config.channels()));
        let device = previous.device.clone();
        let old_config = previous.config.clone();
        let Some(config) = wanted else {
            self.open = Some(previous);
            return None;
        };
        if config.sample_rate() == old_config.sample_rate() && config.channels() == old_config.channels() {
            self.open = Some(previous);
            return None;
        }
        // Close the old stream before opening the new one: some drivers allow one at a time.
        drop(previous);
        match self.open_with(&device, &config) {
            Ok(format) => Some(format),
            Err(err) => {
                log::warn!("the device would not run at {rate} Hz ({err:#}): going back to its old rate");
                if let Err(err) = self.open_with(&device, &old_config) {
                    // Without a stream the next `poll` opens the device again.
                    log::warn!("could not reopen the device: {err:#}");
                    self.next_try = Instant::now();
                }
                None
            }
        }
    }

    fn poll(&mut self) -> Option<DeviceChange> {
        let now = Instant::now();

        if let Some(message) = self.shared.take_device_error() {
            log::warn!("{message}");
            if self.open.take().is_some() {
                // Do not rebuild in a tight loop if the new stream fails right away too.
                self.next_try = now.max(self.last_build + REBUILD_GAP);
            }
        } else if self.open.is_some() && now >= self.next_check {
            self.next_check = now + CHECK_EVERY;
            if self.wanted_changed() {
                log::info!("the output device that should be in use changed: opening the new one");
                self.open = None;
                self.next_try = now.max(self.last_build + REBUILD_GAP);
            }
        }

        if self.open.is_some() || now < self.next_try {
            return None;
        }
        match self.open_wanted() {
            Ok(format) => {
                self.reported = false;
                self.next_check = now + CHECK_EVERY;
                Some(DeviceChange::Rebuilt(format))
            }
            Err(err) => {
                self.next_try = now + RETRY_EVERY;
                if self.reported {
                    return None;
                }
                self.reported = true;
                self.shared.set_device_name(None);
                Some(DeviceChange::Lost(no_device_message(&err)))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpal::{SampleFormat, SampleRate, SupportedBufferSize, SupportedStreamConfigRange};

    fn range(channels: u16, min: u32, max: u32, format: SampleFormat) -> SupportedStreamConfigRange {
        SupportedStreamConfigRange::new(
            channels,
            SampleRate(min),
            SampleRate(max),
            SupportedBufferSize::Unknown,
            format,
        )
    }

    #[test]
    fn a_rate_the_device_offers_is_picked() {
        let ranges = vec![range(2, 44_100, 96_000, SampleFormat::F32)];
        let config = config_for_rate(ranges, 88_200, 2).expect("88.2 kHz is in range");
        assert_eq!((config.sample_rate().0, config.channels()), (88_200, 2));
    }

    #[test]
    fn a_rate_outside_every_range_is_refused() {
        let ranges = vec![range(2, 44_100, 48_000, SampleFormat::F32)];
        assert!(config_for_rate(ranges, 192_000, 2).is_none());
    }

    #[test]
    fn only_f32_with_at_most_two_channels_will_do() {
        let ranges = vec![
            range(2, 44_100, 96_000, SampleFormat::I16),
            range(6, 44_100, 96_000, SampleFormat::F32),
        ];
        assert!(config_for_rate(ranges, 44_100, 2).is_none());
    }

    #[test]
    fn the_channel_count_in_use_is_kept_when_the_device_offers_it() {
        let ranges = vec![
            range(2, 44_100, 96_000, SampleFormat::F32),
            range(1, 44_100, 96_000, SampleFormat::F32),
        ];
        assert_eq!(config_for_rate(ranges, 44_100, 1).expect("a config").channels(), 1);
    }

    #[test]
    fn stereo_is_the_second_choice() {
        let ranges = vec![range(1, 44_100, 48_000, SampleFormat::F32), range(2, 44_100, 48_000, SampleFormat::F32)];
        // Mono is in use but this device only has these two: the same count wins, and with
        // none left, stereo does.
        assert_eq!(config_for_rate(ranges, 44_100, 2).expect("a config").channels(), 2);
        let mono_and_stereo_only = vec![range(1, 44_100, 48_000, SampleFormat::F32), range(2, 44_100, 48_000, SampleFormat::F32)];
        assert_eq!(config_for_rate(mono_and_stereo_only, 48_000, 1).expect("a config").channels(), 1);
    }

    #[test]
    fn a_dac_that_starts_above_48_khz_uses_its_lowest_rate() {
        let ranges = vec![range(2, 88_200, 192_000, SampleFormat::F32)];
        let config = pick_config_from_ranges(ranges).expect("the lowest rate");
        assert_eq!((config.sample_rate().0, config.channels()), (88_200, 2));
    }

    #[test]
    fn a_high_rate_dac_with_only_mono_still_plays() {
        let ranges = vec![range(1, 96_000, 192_000, SampleFormat::F32)];
        let config = pick_config_from_ranges(ranges).expect("the mono fallback");
        assert_eq!((config.sample_rate().0, config.channels()), (96_000, 1));
    }

    #[test]
    fn lower_rates_still_prefer_48_khz() {
        let ranges = vec![range(2, 44_100, 96_000, SampleFormat::F32)];
        let config = pick_config_from_ranges(ranges).expect("a config");
        assert_eq!((config.sample_rate().0, config.channels()), (48_000, 2));
        // Stereo wins over a mono range even when mono comes first.
        let ranges = vec![
            range(1, 44_100, 96_000, SampleFormat::F32),
            range(2, 88_200, 192_000, SampleFormat::F32),
        ];
        let config = pick_config_from_ranges(ranges).expect("stereo");
        assert_eq!((config.sample_rate().0, config.channels()), (88_200, 2));
    }

    #[test]
    fn without_f32_nothing_plays() {
        let ranges = vec![
            range(2, 44_100, 192_000, SampleFormat::I16),
            range(6, 44_100, 192_000, SampleFormat::F32),
        ];
        assert!(pick_config_from_ranges(ranges).is_none());
        let empty: Vec<SupportedStreamConfigRange> = Vec::new();
        assert!(pick_config_from_ranges(empty).is_none());
    }
}
