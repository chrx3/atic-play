//! Where the sound goes: the output device the user chose and whether the device follows the
//! sample rate of each song.
//!
//! Asking the system for its devices can take a moment, so it happens on a background thread and
//! the views only read the last answer. The choice is kept in the settings and applied again when
//! the app opens, once the system has confirmed the device is still there: a device that was
//! unplugged for good sends the app back to the system's default, without an error.

use gpui::{AppContext as _, Context};
use play_audio::DeviceInfo;

use crate::audio::Engine;
use crate::model::Model;
use crate::settings::{self, OutputPrefs};

/// What the app knows about the output.
pub struct OutputState {
    /// What the system offered the last time it was asked.
    pub devices: Vec<DeviceInfo>,
    /// Whether the devices are being asked for.
    pub listing: bool,
    /// Whether the system has answered at least once.
    pub listed: bool,
    /// The device the user chose, by its id in the engine; `None` follows the system's default.
    pub chosen: Option<String>,
    /// Whether the device runs at the sample rate of each song, when it allows it.
    pub native_rate: bool,
    generation: u64,
}

impl OutputState {
    pub fn new() -> Self {
        let saved = settings::output();
        Self {
            devices: Vec::new(),
            listing: false,
            listed: false,
            chosen: saved.device,
            native_rate: saved.native_sample_rate,
            generation: 0,
        }
    }
}

/// What to do with the device saved from the last run, once the system says what it has.
#[derive(Debug, PartialEq, Eq)]
pub enum SavedDevice {
    /// Nothing was chosen: the system's default.
    Default,
    /// It is there: use it.
    Use(String),
    /// The system answered and it is not there: forget it and use the default.
    Gone,
    /// The system listed nothing at all (it could not answer): leave the choice as it is.
    Unknown,
}

pub fn check_saved(saved: Option<&str>, devices: &[DeviceInfo]) -> SavedDevice {
    let Some(saved) = saved else {
        return SavedDevice::Default;
    };
    if devices.is_empty() {
        SavedDevice::Unknown
    } else if devices.iter().any(|device| device.id == saved) {
        SavedDevice::Use(saved.to_string())
    } else {
        SavedDevice::Gone
    }
}

/// One option of the picker.
#[derive(Debug, PartialEq, Eq)]
pub struct DeviceRow {
    /// What `set_output_device` gets: `None` for the system's default.
    pub id: Option<String>,
    pub label: String,
    /// Under the label: which device the default is right now.
    pub description: Option<String>,
    pub selected: bool,
}

/// The options of the picker: the system's default first, then every device. A chosen device that
/// is not plugged in right now stays in the list, marked, so the choice is not lost from view.
pub fn device_rows(devices: &[DeviceInfo], chosen: Option<&str>) -> Vec<DeviceRow> {
    let mut rows = vec![DeviceRow {
        id: None,
        label: "Predeterminada del sistema".to_string(),
        description: devices
            .iter()
            .find(|device| device.is_default)
            .map(|device| device.name.clone()),
        selected: chosen.is_none(),
    }];
    rows.extend(devices.iter().map(|device| DeviceRow {
        id: Some(device.id.clone()),
        label: device.name.clone(),
        description: None,
        selected: chosen == Some(device.id.as_str()),
    }));
    if let Some(chosen) = chosen
        && !devices.iter().any(|device| device.id == chosen)
    {
        rows.push(DeviceRow {
            id: Some(chosen.to_string()),
            label: chosen.to_string(),
            description: Some("Desconectada".to_string()),
            selected: true,
        });
    }
    rows
}

impl Model {
    /// Called once, when the app opens: the engine takes the saved sample-rate choice and the
    /// saved device is applied as soon as the system confirms it exists.
    pub fn start_output(&mut self, cx: &mut Context<Self>) {
        self.audio.set_native_sample_rate(self.output.native_rate);
        self.list_output_devices(true, cx);
    }

    /// Asks the system for its devices again (the preferences were opened).
    pub fn refresh_output_devices(&mut self, cx: &mut Context<Self>) {
        self.list_output_devices(false, cx);
    }

    /// Opens the preferences with a fresh list of devices.
    pub fn open_preferences(&mut self, cx: &mut Context<Self>) {
        self.dialogs.preferences = true;
        self.refresh_output_devices(cx);
        self.refresh_scrobble_queue();
        // The account names show what the prefs keep; the secret fields always start empty.
        let listen = settings::listen();
        for (field, name) in [
            (&self.dialogs.lb_user, listen.listenbrainz_username.clone()),
            (&self.dialogs.lfm_user, listen.lastfm_username.clone()),
        ] {
            field.update(cx, |field, cx| {
                field.set_text(name, cx);
                cx.notify();
            });
        }
        cx.notify();
    }

    fn list_output_devices(&mut self, apply_saved: bool, cx: &mut Context<Self>) {
        if !self.audio.available() {
            return;
        }
        self.output.generation += 1;
        let generation = self.output.generation;
        self.output.listing = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let devices = cx
                .background_spawn(async move { Engine::output_devices() })
                .await;
            this.update(cx, |model, cx| {
                // An older list than the last one asked for is not shown, but the start still
                // gets to check the saved device against it.
                if model.output.generation == generation {
                    model.output.listing = false;
                    model.output.listed = true;
                    model.output.devices = devices.clone();
                }
                if apply_saved {
                    model.apply_saved_output(&devices);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn apply_saved_output(&mut self, devices: &[DeviceInfo]) {
        match check_saved(self.output.chosen.as_deref(), devices) {
            SavedDevice::Default | SavedDevice::Unknown => {}
            SavedDevice::Use(id) => {
                self.audio.set_output_device(Some(id));
            }
            SavedDevice::Gone => {
                log::info!("the output device chosen before is not there anymore: back to the default");
                self.output.chosen = None;
                self.save_output();
            }
        }
    }

    /// Plays on `id`, or on the system's default with `None`, from now on and in the next runs.
    /// What is playing carries on from the same position.
    pub fn choose_output_device(&mut self, id: Option<String>, cx: &mut Context<Self>) {
        if self.output.chosen == id {
            return;
        }
        self.output.chosen = id.clone();
        self.audio.set_output_device(id);
        self.save_output();
        cx.notify();
    }

    /// Whether the device runs at the sample rate of each song. It takes effect from the next
    /// song.
    pub fn set_native_rate(&mut self, on: bool, cx: &mut Context<Self>) {
        self.output.native_rate = on;
        self.audio.set_native_sample_rate(on);
        self.save_output();
        cx.notify();
    }

    fn save_output(&self) {
        settings::save_output(&OutputPrefs {
            device: self.output.chosen.clone(),
            native_sample_rate: self.output.native_rate,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(name: &str, is_default: bool) -> DeviceInfo {
        DeviceInfo { id: name.to_string(), name: name.to_string(), is_default }
    }

    fn two() -> Vec<DeviceInfo> {
        vec![device("Altavoces", true), device("Auriculares", false)]
    }

    #[test]
    fn a_saved_device_that_is_still_there_is_used() {
        assert_eq!(check_saved(None, &two()), SavedDevice::Default);
        assert_eq!(
            check_saved(Some("Auriculares"), &two()),
            SavedDevice::Use("Auriculares".to_string())
        );
    }

    #[test]
    fn a_saved_device_that_is_gone_goes_back_to_the_default_without_an_error() {
        assert_eq!(check_saved(Some("Bluetooth"), &two()), SavedDevice::Gone);
    }

    #[test]
    fn when_the_system_lists_nothing_the_choice_is_left_alone() {
        // It could not answer: that is no proof the device is gone.
        assert_eq!(check_saved(Some("Auriculares"), &[]), SavedDevice::Unknown);
        assert_eq!(check_saved(None, &[]), SavedDevice::Default);
    }

    #[test]
    fn the_picker_lists_the_default_first_and_marks_the_choice() {
        let rows = device_rows(&two(), None);
        let labels: Vec<&str> = rows.iter().map(|row| row.label.as_str()).collect();
        assert_eq!(labels, ["Predeterminada del sistema", "Altavoces", "Auriculares"]);
        assert_eq!(rows[0].id, None);
        // The default says which device it is right now.
        assert_eq!(rows[0].description.as_deref(), Some("Altavoces"));
        assert!(rows[0].selected && !rows[1].selected && !rows[2].selected);

        let rows = device_rows(&two(), Some("Auriculares"));
        assert!(!rows[0].selected && !rows[1].selected && rows[2].selected);
        assert_eq!(rows[2].id.as_deref(), Some("Auriculares"));
    }

    #[test]
    fn a_chosen_device_that_is_unplugged_stays_in_the_list_marked() {
        let rows = device_rows(&two(), Some("Bluetooth"));
        assert_eq!(rows.len(), 4);
        let last = rows.last().unwrap();
        assert_eq!(last.id.as_deref(), Some("Bluetooth"));
        assert_eq!(last.label, "Bluetooth");
        assert_eq!(last.description.as_deref(), Some("Desconectada"));
        assert!(last.selected);
        assert!(rows[..3].iter().all(|row| !row.selected));
    }

    #[test]
    fn with_no_devices_only_the_default_is_offered() {
        let rows = device_rows(&[], None);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].description, None);
        assert!(rows[0].selected);
    }
}
