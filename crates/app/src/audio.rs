//! The audio engine, wrapped so that a missing, broken or unfinished engine never takes the app
//! down: the UI keeps working and says what happened.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;
use std::time::Duration;

use play_audio::{DeviceInfo, Event, PlayedFormat, Player, Source, TrackOptions};
use play_provider::{StreamInfo, StreamLocation};

pub struct Engine {
    player: Option<Rc<Player>>,
    error: Option<String>,
}

impl Engine {
    pub fn new() -> Self {
        match catch_unwind(Player::new) {
            Ok(Ok(player)) => {
                log::info!("audio engine ready");
                Self {
                    player: Some(Rc::new(player)),
                    error: None,
                }
            }
            Ok(Err(err)) => {
                log::error!("audio engine could not start: {err}");
                Self {
                    player: None,
                    error: Some(format!("{err}")),
                }
            }
            Err(_) => {
                log::error!("audio engine panicked while starting");
                Self {
                    player: None,
                    error: Some("el motor de audio todavía no está disponible".into()),
                }
            }
        }
    }

    pub fn available(&self) -> bool {
        self.player.is_some()
    }

    /// Why there is no sound, in words the UI can show.
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    fn with(&self, f: impl FnOnce(&Player)) -> bool {
        match &self.player {
            Some(player) => catch_unwind(AssertUnwindSafe(|| f(player))).is_ok(),
            None => false,
        }
    }

    /// Loads `stream` and starts it `start` into the song (zero for the beginning): from the
    /// network for a remote stream, straight from the disk for a file.
    pub fn load_at(&self, stream: &StreamInfo, start: Duration) -> bool {
        match &stream.location {
            StreamLocation::Http { url, headers, len } => {
                let source = Source {
                    url: url.clone(),
                    headers: headers.clone(),
                    content_length: *len,
                    gain_db: stream.gain_db,
                };
                self.with(|player| player.load_at_with_peak(source, start, stream.peak))
            }
            StreamLocation::File(path) => {
                let options = TrackOptions { gain_db: stream.gain_db, peak: stream.peak };
                self.with(|player| player.load_file_at(path.clone(), start, options))
            }
        }
    }

    pub fn play(&self) -> bool {
        self.with(|player| player.play())
    }

    pub fn pause(&self) -> bool {
        self.with(|player| player.pause())
    }

    pub fn stop(&self) -> bool {
        self.with(|player| player.stop())
    }

    pub fn seek(&self, position: Duration) -> bool {
        self.with(|player| player.seek(position))
    }

    pub fn set_volume(&self, volume: f32) -> bool {
        self.with(|player| player.set_volume(volume.clamp(0., 1.)))
    }

    /// What is really playing (codec, the file's rate and depth, the rate of the output), once
    /// the engine has read the start of the file.
    pub fn current_format(&self) -> Option<PlayedFormat> {
        match &self.player {
            Some(player) => catch_unwind(AssertUnwindSafe(|| player.current_format()))
                .ok()
                .flatten(),
            None => None,
        }
    }

    /// The output devices of the system. It asks the system, so it belongs on a background thread.
    pub fn output_devices() -> Vec<DeviceInfo> {
        catch_unwind(Player::output_devices).unwrap_or_default()
    }

    /// Plays on the device with this id, or on the system's default with `None`.
    pub fn set_output_device(&self, id: Option<String>) -> bool {
        self.with(|player| player.set_output_device(id))
    }

    /// Runs the output at the sample rate of each song, when the device allows it.
    pub fn set_native_sample_rate(&self, enabled: bool) -> bool {
        self.with(|player| player.set_native_sample_rate(enabled))
    }

    /// Where the last error interrupted the song, to carry on from there with a new stream.
    pub fn resume_position(&self) -> Option<Duration> {
        match &self.player {
            Some(player) => catch_unwind(AssertUnwindSafe(|| player.resume_position()))
                .ok()
                .flatten(),
            None => None,
        }
    }

    pub fn position(&self) -> Duration {
        match &self.player {
            Some(player) => {
                catch_unwind(AssertUnwindSafe(|| player.position())).unwrap_or(Duration::ZERO)
            }
            None => Duration::ZERO,
        }
    }

    /// Drains what the engine reported since the last call. Never panics.
    pub fn poll_events(&self) -> Vec<Event> {
        match &self.player {
            Some(player) => {
                catch_unwind(AssertUnwindSafe(|| player.poll_events())).unwrap_or_default()
            }
            None => Vec::new(),
        }
    }
}
