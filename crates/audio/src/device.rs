//! The output device: opening it, and keeping up with it.
//!
//! The device can go away (headphones unplugged) or change (the system default moves to another
//! one). [`DeviceOutput`] notices both, opens the new default device and tells the engine, which
//! carries on from the same position. With no device at all it keeps trying every couple of
//! seconds instead of giving up.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

use crate::engine::{DeviceChange, Format, Output};
use crate::{dsp, Shared};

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

    let mut fallback = None;
    let ranges = device.supported_output_configs().context("no se pudieron ver los formatos del dispositivo")?;
    for range in ranges {
        if range.sample_format() != cpal::SampleFormat::F32 || range.channels() > 2 {
            continue;
        }
        let rate = range.max_sample_rate().min(cpal::SampleRate(48_000));
        let Some(config) = range.try_with_sample_rate(rate) else { continue };
        if range.channels() == 2 {
            return Ok(config);
        }
        fallback.get_or_insert(config);
    }
    fallback.ok_or_else(|| {
        anyhow::anyhow!(
            "el dispositivo de audio no ofrece una salida de 32 bits en coma flotante (y el motor la necesita)"
        )
    })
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

    let stream = device
        .build_output_stream::<f32, _, _>(
            &config.config(),
            move |out: &mut [f32], _: &cpal::OutputCallbackInfo| {
                out.fill(0.0);

                // Take whatever the decoder has ready, straight into the device's buffer.
                let count = data_shared.queue.take_into(out, channels);

                // Apply the volume with a short ramp so there are no clicks, and keep the peaks
                // under full scale with the soft limiter.
                let target = data_shared.target_gain();
                ramp.set_target(target, rate, 15.0);
                for sample in out.iter_mut() {
                    *sample = dsp::soft_limit(*sample * ramp.next());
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
    /// The name it had when it was opened, to tell when the system default is another one.
    name: Option<String>,
}

/// The real output: a cpal stream on the default device, rebuilt when the device changes.
pub struct DeviceOutput {
    shared: Arc<Shared>,
    open: Option<OpenDevice>,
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
        self.open = Some(OpenDevice { stream, name: device.name().ok() });
        self.last_build = Instant::now();
        Ok(Format { rate: config.sample_rate().0, channels: config.channels() as usize })
    }

    /// Opens whatever the system default output is right now.
    fn open_default(&mut self) -> Result<Format> {
        let device = cpal::default_host()
            .default_output_device()
            .context("no hay un dispositivo de salida de audio")?;
        let config = pick_config(&device)?;
        self.open_with(&device, &config)
    }

    /// Whether the system default output is no longer the device in use.
    fn default_changed(&self) -> bool {
        let Some(open) = &self.open else { return false };
        match cpal::default_host().default_output_device() {
            None => true,
            Some(device) => match (device.name().ok(), &open.name) {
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
            if self.default_changed() {
                log::info!("the default output device changed: opening the new one");
                self.open = None;
                self.next_try = now.max(self.last_build + REBUILD_GAP);
            }
        }

        if self.open.is_some() || now < self.next_try {
            return None;
        }
        match self.open_default() {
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
                Some(DeviceChange::Lost(no_device_message(&err)))
            }
        }
    }
}
