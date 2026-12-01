//! What the app remembers between runs: the theme, the volume, where the window was and what was
//! being listened to (the current song, the queue, the position, shuffle and repeat). The play
//! history is not kept here: the account has its own.
//!
//! It is a small JSON file under the user's data directory — `%LOCALAPPDATA%\atic-play` on
//! Windows, `~/Library/Application Support/atic-play` on macOS — and never holds the account:
//! the session is a secret and lives in the keyring or, on macOS, in its own private file.
//!
//! The file is read once, on start, and written whenever something changes. A damaged file is
//! not a crash: it is logged and replaced, and a damaged section only loses itself, not the rest.

use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};

use crate::source::Track;

/// The smallest side a saved window may have, in logical pixels: below it the rail and the page
/// stop making sense.
const MIN_SIDE: f32 = 360.;

/// Where the window was, and how big.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct WindowPrefs {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    #[serde(default)]
    pub maximized: bool,
}

impl WindowPrefs {
    /// A saved position is only useful when it is big enough to be true.
    pub fn sane(&self) -> bool {
        self.width.is_finite()
            && self.height.is_finite()
            && self.x.is_finite()
            && self.y.is_finite()
            && self.width >= MIN_SIDE
            && self.height >= MIN_SIDE
    }
}

/// The most songs of the queue that are saved: a radio can be long and the file must stay small.
const MAX_SAVED_QUEUE: usize = 300;

/// A song as the settings file keeps it. The length is in milliseconds so the file is plain data.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SavedTrack {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub album: Option<String>,
    pub album_id: Option<String>,
    pub duration_ms: Option<u64>,
    pub thumbnail: Option<String>,
}

impl From<&Track> for SavedTrack {
    fn from(track: &Track) -> Self {
        Self {
            id: track.id.clone(),
            title: track.title.clone(),
            artist: track.artist.clone(),
            album: track.album.clone(),
            album_id: track.album_id.clone(),
            duration_ms: track.duration.map(|d| d.as_millis() as u64),
            thumbnail: track.thumbnail.clone(),
        }
    }
}

impl From<&SavedTrack> for Track {
    fn from(saved: &SavedTrack) -> Self {
        Self {
            id: saved.id.clone(),
            title: saved.title.clone(),
            artist: saved.artist.clone(),
            album: saved.album.clone(),
            album_id: saved.album_id.clone(),
            duration: saved.duration_ms.map(Duration::from_millis),
            thumbnail: saved.thumbnail.clone(),
        }
    }
}

/// What was being listened to when the app closed. It restores paused: opening the app never
/// starts sound by itself.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Listening {
    pub current: Option<SavedTrack>,
    /// Seconds into the current song.
    pub position_secs: f32,
    /// What plays after the current song, in order.
    #[serde(deserialize_with = "tolerant_list")]
    pub queue: Vec<SavedTrack>,
    pub shuffle: bool,
    /// `off`, `all` or `one`; anything else reads as `off`.
    pub repeat: String,
}

impl Listening {
    /// Drops what makes no sense (a song without id, a position that is not a number) and caps
    /// the queue.
    fn sanitized(mut self) -> Self {
        if self.current.as_ref().is_some_and(|track| track.id.trim().is_empty()) {
            self.current = None;
        }
        if !self.position_secs.is_finite() || self.position_secs < 0. || self.current.is_none() {
            self.position_secs = 0.;
        }
        self.queue.retain(|track| !track.id.trim().is_empty());
        self.queue.truncate(MAX_SAVED_QUEUE);
        self
    }

    /// Nothing to restore: no song and no queue.
    pub fn is_empty(&self) -> bool {
        self.current.is_none() && self.queue.is_empty()
    }
}

/// A list where the entries that do not read are skipped instead of losing the whole list.
fn tolerant_list<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    let values = Vec::<serde_json::Value>::deserialize(deserializer)?;
    Ok(values
        .into_iter()
        .filter_map(|value| serde_json::from_value(value).ok())
        .collect())
}

/// Everything the file holds. Every field is optional so an old file still reads.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// `None` means "follow the system appearance".
    pub dark: Option<bool>,
    /// 0..=100, like the volume slider.
    pub volume: Option<f32>,
    /// `None` follows the system's "reduce motion"; `Some` is the user's choice.
    pub reduce_motion: Option<bool>,
    pub window: Option<WindowPrefs>,
    /// The listening session, to pick it up where it was left.
    pub session: Option<Listening>,
}

impl Settings {
    /// Clamps what a hand-edited file could get wrong.
    fn sanitized(mut self) -> Self {
        if let Some(volume) = self.volume {
            self.volume = if volume.is_finite() {
                Some(volume.clamp(0., 100.))
            } else {
                None
            };
        }
        if self.window.is_some_and(|window| !window.sane()) {
            self.window = None;
        }
        self.session = self
            .session
            .take()
            .map(Listening::sanitized)
            .filter(|session| !session.is_empty());
        self
    }

    /// Reads the file's JSON one section at a time: a section that does not read is logged and
    /// left out, and the others survive. `None` when the text is not a JSON object at all.
    fn parse(raw: &str) -> Option<Self> {
        let serde_json::Value::Object(map) = serde_json::from_str(raw).ok()? else {
            return None;
        };
        fn section<T: DeserializeOwned>(
            map: &serde_json::Map<String, serde_json::Value>,
            key: &str,
        ) -> Option<T> {
            let value = map.get(key).filter(|value| !value.is_null())?;
            match serde_json::from_value(value.clone()) {
                Ok(parsed) => Some(parsed),
                Err(err) => {
                    log::warn!("settings: the «{key}» section is damaged ({err}); ignoring it");
                    None
                }
            }
        }
        Some(Self {
            dark: section(&map, "dark"),
            volume: section(&map, "volume"),
            reduce_motion: section(&map, "reduce_motion"),
            window: section(&map, "window"),
            session: section(&map, "session"),
        })
    }
}

/// The file, loaded once; `None` until the first read.
fn cache() -> &'static Mutex<Option<Settings>> {
    static SETTINGS: OnceLock<Mutex<Option<Settings>>> = OnceLock::new();
    SETTINGS.get_or_init(|| Mutex::new(None))
}

/// `<data dir>/atic-play/settings.json`.
pub fn path() -> PathBuf {
    data_dir().join("atic-play").join("settings.json")
}

fn data_dir() -> PathBuf {
    let base = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
    } else if cfg!(target_os = "macos") {
        std::env::var_os("HOME").map(|home| {
            PathBuf::from(home)
                .join("Library")
                .join("Application Support")
        })
    } else {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config"))
            })
    };
    base.unwrap_or_else(std::env::temp_dir)
}

/// The settings on disk, read the first time and kept from then on.
pub fn get() -> Settings {
    let mut cache = cache().lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if cache.is_none() {
        *cache = Some(read());
    }
    cache.clone().unwrap_or_default()
}

fn read() -> Settings {
    let path = path();
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return Settings::default();
    };
    match Settings::parse(&raw) {
        Some(settings) => settings.sanitized(),
        None => {
            log::warn!("settings at {} are damaged; starting fresh", path.display());
            Settings::default()
        }
    }
}

/// Changes the settings in memory and writes the file.
pub fn update(f: impl FnOnce(&mut Settings)) {
    let mut cache = cache().lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut settings = cache.clone().unwrap_or_else(read);
    f(&mut settings);
    let settings = settings.sanitized();
    *cache = Some(settings.clone());
    if let Err(err) = write(&settings) {
        log::warn!("could not save the settings: {err}");
    }
}

fn write(settings: &Settings) -> std::io::Result<()> {
    let path = path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_vec_pretty(settings).map_err(std::io::Error::other)?;
    // Write next to the file and rename: a crash mid-write never leaves half a settings file.
    let temporary = path.with_extension("json.tmp");
    std::fs::write(&temporary, json)?;
    std::fs::rename(&temporary, &path)
}

/// The theme the user picked, if they picked one.
pub fn dark() -> Option<bool> {
    get().dark
}

pub fn save_theme(dark: bool) {
    update(|settings| settings.dark = Some(dark));
}

/// `None` goes back to following the system appearance.
pub fn save_theme_option(dark: Option<bool>) {
    update(|settings| settings.dark = dark);
}

/// `None` goes back to following the system's accessibility setting.
pub fn save_reduce_motion(reduce: Option<bool>) {
    update(|settings| settings.reduce_motion = reduce);
}

/// The saved volume, 0..=100.
pub fn volume() -> Option<f32> {
    get().volume
}

pub fn save_volume(volume: f32) {
    let volume = volume.clamp(0., 100.);
    // The slider sends a value per drag pixel: skip the writes that change nothing.
    if get().volume.is_some_and(|saved| (saved - volume).abs() < 0.5) {
        return;
    }
    update(|settings| settings.volume = Some(volume));
}

/// Where the window was the last time it closed.
pub fn window() -> Option<WindowPrefs> {
    get().window.filter(WindowPrefs::sane)
}

pub fn save_window(window: WindowPrefs) {
    if !window.sane() {
        return;
    }
    if get().window == Some(window) {
        return;
    }
    update(|settings| settings.window = Some(window));
}

/// What was being listened to the last time, if anything.
pub fn listening() -> Option<Listening> {
    get().session
}

pub fn save_listening(session: Listening) {
    let session = Some(session.sanitized()).filter(|session| !session.is_empty());
    if get().session == session {
        return;
    }
    update(|settings| settings.session = session);
}

// ---------------------------------------------------------------- system preferences

/// Whether Windows is set to animate windows and controls. `SPI_GETCLIENTAREAANIMATION` is the
/// switch behind Settings ▸ Accessibility ▸ Visual effects ▸ Animation effects.
#[cfg(target_os = "windows")]
pub fn system_animations() -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        SPI_GETCLIENTAREAANIMATION, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
    };

    // `pvParam` is a `BOOL *`: non-zero when the animations are on.
    let mut enabled: i32 = 1;
    let result = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some(&mut enabled as *mut i32 as *mut core::ffi::c_void),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    match result {
        Ok(()) => enabled != 0,
        Err(_) => true,
    }
}

/// macOS and the others: no reading of the preference yet, so the app animates.
/// macOS says whether the user asked the system to move less.
#[cfg(target_os = "macos")]
pub fn system_animations() -> bool {
    use objc2_app_kit::NSWorkspace;

    !NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceMotion()
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
pub fn system_animations() -> bool {
    true
}

/// Whether the app should move as little as possible: `M3_REDUCED=1` wins over the system.
pub fn reduced_motion() -> bool {
    if std::env::var("M3_REDUCED").is_ok_and(|value| value == "1") {
        return true;
    }
    if let Some(reduce) = get().reduce_motion {
        return reduce;
    }
    !system_animations()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_file_lives_in_the_app_directory() {
        let path = path();
        assert_eq!(path.file_name().unwrap(), "settings.json");
        assert_eq!(path.parent().unwrap().file_name().unwrap(), "atic-play");
    }

    #[test]
    fn a_file_without_fields_is_valid() {
        let settings: Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(settings, Settings::default());
        let partial: Settings = serde_json::from_str(r#"{"dark": true}"#).unwrap();
        assert_eq!(partial.dark, Some(true));
        assert_eq!(partial.volume, None);
    }

    #[test]
    fn nonsense_values_are_dropped() {
        let settings: Settings =
            serde_json::from_str::<Settings>(r#"{"volume": 300, "window": {"x": 0, "y": 0, "width": 10, "height": 10}}"#)
                .unwrap()
                .sanitized();
        assert_eq!(settings.volume, Some(100.));
        assert_eq!(settings.window, None);
    }

    #[test]
    fn a_window_round_trips() {
        let prefs = WindowPrefs {
            x: 40.,
            y: 60.,
            width: 1280.,
            height: 800.,
            maximized: false,
        };
        let json = serde_json::to_string(&Settings {
            dark: Some(true),
            volume: Some(42.),
            reduce_motion: None,
            window: Some(prefs),
            session: None,
        })
        .unwrap();
        let back: Settings = serde_json::from_str(&json).unwrap();
        assert_eq!(back.window, Some(prefs));
        assert!(prefs.sane());
        assert!(!WindowPrefs { width: 100., ..prefs }.sane());
        assert!(!WindowPrefs { x: f32::NAN, ..prefs }.sane());
    }

    fn saved(id: &str) -> SavedTrack {
        SavedTrack {
            id: id.into(),
            title: format!("Song {id}"),
            artist: "Artist".into(),
            duration_ms: Some(215_000),
            ..SavedTrack::default()
        }
    }

    #[test]
    fn a_listening_session_round_trips() {
        let session = Listening {
            current: Some(saved("a")),
            position_secs: 61.5,
            queue: vec![saved("b"), saved("c")],
            shuffle: true,
            repeat: "all".into(),
        };
        let json = serde_json::to_string(&Settings {
            session: Some(session.clone()),
            ..Settings::default()
        })
        .unwrap();
        let back = Settings::parse(&json).unwrap().sanitized();
        assert_eq!(back.session, Some(session));
    }

    #[test]
    fn a_damaged_section_does_not_take_the_rest_with_it() {
        let raw = r#"{"dark": true, "volume": 40, "session": {"queue": 7, "position_secs": "x"}}"#;
        let settings = Settings::parse(raw).unwrap().sanitized();
        assert_eq!(settings.dark, Some(true));
        assert_eq!(settings.volume, Some(40.));
        assert_eq!(settings.session, None);

        let raw = r#"{"volume": "loud", "window": {"x": 1}, "session": {"current": {"id": "a"}}}"#;
        let settings = Settings::parse(raw).unwrap().sanitized();
        assert_eq!(settings.volume, None);
        assert_eq!(settings.window, None);
        assert_eq!(settings.session.unwrap().current.unwrap().id, "a");
    }

    #[test]
    fn text_that_is_not_an_object_is_a_damaged_file() {
        assert!(Settings::parse("{ nope").is_none());
        assert!(Settings::parse("[1, 2]").is_none());
        assert_eq!(Settings::parse("{}").unwrap(), Settings::default());
    }

    #[test]
    fn a_queue_skips_the_entries_that_do_not_read() {
        let raw = r#"{"session": {"current": {"id": "a"}, "queue": [{"id": "b"}, 5, {"title": "no id"}, {"id": "c"}]}}"#;
        let session = Settings::parse(raw).unwrap().sanitized().session.unwrap();
        let ids: Vec<&str> = session.queue.iter().map(|track| track.id.as_str()).collect();
        assert_eq!(ids, ["b", "c"]);
    }

    #[test]
    fn a_session_is_cleaned_before_it_is_used() {
        let queue: Vec<SavedTrack> = (0..400).map(|n| saved(&n.to_string())).collect();
        let session = Listening {
            current: Some(saved("a")),
            position_secs: f32::NAN,
            queue,
            ..Listening::default()
        }
        .sanitized();
        assert_eq!(session.position_secs, 0.);
        assert_eq!(session.queue.len(), MAX_SAVED_QUEUE);
        // Nothing to restore is not saved at all.
        let empty = Settings {
            session: Some(Listening::default()),
            ..Settings::default()
        }
        .sanitized();
        assert_eq!(empty.session, None);
    }

    #[test]
    fn a_track_survives_the_trip_through_the_file() {
        let track = Track {
            id: "x".into(),
            title: "Title".into(),
            artist: "Artist".into(),
            album: Some("Album".into()),
            album_id: Some("MPREb".into()),
            duration: Some(Duration::from_millis(183_400)),
            thumbnail: Some("https://example.test/c.jpg".into()),
        };
        assert_eq!(Track::from(&SavedTrack::from(&track)), track);
    }
}
