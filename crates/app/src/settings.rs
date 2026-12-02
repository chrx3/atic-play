//! What the app remembers between runs: the theme, the volume, where the window was and what was
//! being listened to (the current song, the queue, the position, shuffle and repeat), and what was
//! chosen about the music providers (`music`). The play history is not kept here: the account has
//! its own.
//!
//! It is a small JSON file under the user's data directory — `%LOCALAPPDATA%\atic-play` on
//! Windows, `~/Library/Application Support/atic-play` on macOS — and never holds the account:
//! the session is a secret and lives in the keyring or, on macOS, in its own private file.
//!
//! The file is read once, on start, and written whenever something changes. A damaged file is
//! not a crash: it is logged and replaced, and a damaged section only loses itself, not the rest.
//!
//! The songs that were found in another provider ([`MatchCache`]) are a cache, not a choice, so
//! they live apart in `matches.json` next to this file: losing it costs a few searches.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use play_provider::{MatchCache, Prefs, Track, ids};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};

use crate::lyrics_view;
use crate::listen::ListenPrefs;
use crate::sources::{self, GainChoice, SourceConfig};

/// The provider every id saved before the app had providers belongs to.
const LEGACY_PROVIDER: &str = "ytm";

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
    /// Lets another provider find the same song when the one it came from cannot play it.
    pub isrc: Option<String>,
}

impl SavedTrack {
    /// Gives the ids that were saved before the app had providers (a bare video id, a bare
    /// browse id) the prefix of YouTube Music, which is where they all came from. Composite ids
    /// are left alone.
    fn migrated(mut self) -> Self {
        self.id = migrate_id(&self.id);
        self.album_id = self.album_id.map(|id| migrate_id(&id));
        self
    }
}

/// `abc` is `ytm:abc`; `casa:abc` stays as it is, and so does an empty id (it is dropped later).
fn migrate_id(id: &str) -> String {
    if id.trim().is_empty() || ids::split(id).is_some() {
        id.to_string()
    } else {
        ids::compose(LEGACY_PROVIDER, id)
    }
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
            thumbnail: sanitize_thumbnail(track.thumbnail.as_deref()),
            isrc: track.isrc.clone(),
        }
    }
}

/// What of a cover URL may be written to `settings.json`. A Subsonic cover is a signed
/// `getCoverArt` URL (`/rest/…` with `t=`/`s=`/`apiKey=`): a bearer token in plain text on
/// disk. A local cover (`file://…` or an absolute path) is personal data the file does not
/// need. Both are dropped here; the app fetches covers again when the song plays.
fn sanitize_thumbnail(thumbnail: Option<&str>) -> Option<String> {
    let url = thumbnail?;
    let lower = url.to_ascii_lowercase();
    if lower.contains("/rest/") && (lower.contains("t=") || lower.contains("apikey=")) {
        return None;
    }
    if lower.starts_with("file://") {
        return None;
    }
    if looks_like_absolute_path(url) {
        return None;
    }
    Some(url.to_string())
}

/// An absolute file path, which a saved cover must never be: `/Music/a.jpg`, `C:\Music\a.jpg`,
/// `C:/Music/a.jpg` or a UNC path (`\\server\…`).
fn looks_like_absolute_path(url: &str) -> bool {
    if url.starts_with('/') || url.starts_with("\\\\") {
        return true;
    }
    let mut chars = url.chars();
    matches!((chars.next(), chars.next()), (Some(drive), Some(':')) if drive.is_ascii_alphabetic())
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
            isrc: saved.isrc.clone(),
            format: None,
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
    /// Drops what makes no sense (a song without id, a position that is not a number), caps the
    /// queue and gives the old ids their provider.
    fn sanitized(mut self) -> Self {
        self.current = self.current.take().map(SavedTrack::migrated);
        self.queue = self.queue.into_iter().map(SavedTrack::migrated).collect();
        // Sessions saved before the covers were sanitized may hold signed URLs or file paths:
        // clean them on the way in.
        if let Some(current) = self.current.as_mut() {
            current.thumbnail = sanitize_thumbnail(current.thumbnail.as_deref());
        }
        for track in &mut self.queue {
            track.thumbnail = sanitize_thumbnail(track.thumbnail.as_deref());
        }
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

/// The list of sources, where the entries that do not read are skipped.
fn tolerant_sources<'de, D>(deserializer: D) -> Result<Vec<SourceConfig>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(sources::parse_list(&value))
}

/// Where the sound goes. Read field by field, like [`Prefs`]: a damaged field only loses itself.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OutputPrefs {
    /// The output device the user chose (its id in the audio engine); `None` follows the
    /// system's default output.
    pub device: Option<String>,
    /// Run the output at the sample rate of each song, when the device allows it.
    pub native_sample_rate: bool,
}

impl OutputPrefs {
    pub fn from_value(value: &serde_json::Value) -> Self {
        let Some(object) = value.as_object() else {
            return Self::default();
        };
        Self {
            device: object
                .get("device")
                .and_then(|device| device.as_str())
                .map(str::trim)
                .filter(|device| !device.is_empty())
                .map(str::to_string),
            native_sample_rate: object
                .get("native_sample_rate")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
        }
    }
}

/// What the Biblioteca and the search remember about which source they look at. Read field by
/// field, like [`OutputPrefs`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BrowsePrefs {
    /// The source whose library the Biblioteca shows; `None` is the first one that has a library.
    pub library_source: Option<String>,
    /// The source the search asks; `None` is all of them.
    pub search_scope: Option<String>,
}

impl BrowsePrefs {
    pub fn from_value(value: &serde_json::Value) -> Self {
        let Some(object) = value.as_object() else {
            return Self::default();
        };
        let id = |key: &str| {
            object
                .get(key)
                .and_then(|id| id.as_str())
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_string)
        };
        Self { library_source: id("library_source"), search_scope: id("search_scope") }
    }
}

/// How the app lives in the macOS menu bar. Read field by field, like [`OutputPrefs`]: a
/// missing or damaged field keeps its default (both on).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MenuBarPrefs {
    /// Show the status item with the quick controls.
    pub show_icon: bool,
    /// Closing the window hides it and the music keeps playing; off, closing the window quits.
    pub keep_playing_on_close: bool,
}

impl Default for MenuBarPrefs {
    fn default() -> Self {
        Self { show_icon: true, keep_playing_on_close: true }
    }
}

impl MenuBarPrefs {
    pub fn from_value(value: &serde_json::Value) -> Self {
        let Some(object) = value.as_object() else {
            return Self::default();
        };
        let flag = |key: &str| object.get(key).and_then(serde_json::Value::as_bool);
        let defaults = Self::default();
        Self {
            show_icon: flag("show_icon").unwrap_or(defaults.show_icon),
            keep_playing_on_close: flag("keep_playing_on_close")
                .unwrap_or(defaults.keep_playing_on_close),
        }
    }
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
    /// The providers the user has and how sound is chosen.
    pub music: Prefs,
    /// The servers and folders the user added (name and per-kind fields; never a secret).
    #[serde(deserialize_with = "tolerant_sources")]
    pub sources: Vec<SourceConfig>,
    /// Which ReplayGain value evens out the volume, when normalization is on.
    pub replay_gain: GainChoice,
    /// The output device and the sample rate.
    pub output: OutputPrefs,
    /// Which source the Biblioteca and the search look at.
    pub browse: BrowsePrefs,
    /// The listening accounts (ListenBrainz, Last.fm) and the server reports. Field by field,
    /// like [`OutputPrefs`]: a damaged field only loses itself. Never a secret: tokens, API keys
    /// and session keys live in the keyring.
    pub listen: ListenPrefs,
    /// The status item in the macOS menu bar and what closing the window does.
    pub menu_bar: MenuBarPrefs,
    /// Whether the user turned the macOS Seatbelt sandbox of third-party adapters off
    /// (`true` runs them unconfined). Off by default: `false` means "sandbox when available".
    pub external_sandbox_off: bool,
    /// How far ahead of the clock the lyrics run, in milliseconds; `None` is the default.
    pub lyrics_offset_ms: Option<i32>,
    /// The songs played here, newest first, for the «Vuelve a escucharlo» shelf of the home
    /// page (the server only learns of a play that its own player reports).
    #[serde(default)]
    pub recent_plays: Vec<SavedTrack>,
    /// How songs follow each other and sound: gapless, crossfade, equalizer and silence
    /// skipping. Read field by field, like [`OutputPrefs`]: a damaged field only loses itself.
    #[serde(default)]
    pub playback: PlaybackPrefs,
}

/// How songs follow each other and sound. Every field is tolerant: a damaged value falls back
/// to its default without losing the rest.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PlaybackPrefs {
    /// Whether the next song is decoded ahead so there is no pause between songs. On by default.
    pub gapless: bool,
    /// Seconds melted between songs (0 = gapless only, up to 12). Off by default.
    pub crossfade_secs: u8,
    /// Whether speed changes keep the pitch. On by default.
    pub preserve_pitch: bool,
    /// The graphic equalizer.
    pub eq: EqPrefs,
    /// Skipping long silences in the middle of a song.
    pub skip: SkipPrefs,
}

impl Default for PlaybackPrefs {
    fn default() -> Self {
        Self {
            gapless: true,
            crossfade_secs: 0,
            preserve_pitch: true,
            eq: EqPrefs::default(),
            skip: SkipPrefs::default(),
        }
    }
}

impl PlaybackPrefs {
    /// Reads the section field by field: a damaged field only loses itself.
    pub fn from_value(value: &serde_json::Value) -> Self {
        let Some(object) = value.as_object() else {
            return Self::default();
        };
        let mut prefs = Self::default();
        if let Some(gapless) = object.get("gapless").and_then(serde_json::Value::as_bool) {
            prefs.gapless = gapless;
        }
        if let Some(secs) = object.get("crossfade_secs").and_then(serde_json::Value::as_u64) {
            prefs.crossfade_secs = secs.min(12) as u8;
        }
        if let Some(keep) = object.get("preserve_pitch").and_then(serde_json::Value::as_bool) {
            prefs.preserve_pitch = keep;
        }
        if let Some(eq) = object.get("eq") {
            prefs.eq = EqPrefs::from_value(eq);
        }
        if let Some(skip) = object.get("skip") {
            prefs.skip = SkipPrefs::from_value(skip);
        }
        prefs.sanitized()
    }

    /// Clamps what a hand-edited file could get wrong.
    pub fn sanitized(mut self) -> Self {
        self.crossfade_secs = self.crossfade_secs.min(12);
        self.eq = self.eq.sanitized();
        self.skip = self.skip.sanitized();
        self
    }

}

/// The graphic equalizer as the settings file keeps it. Gains in dB (±12).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EqPrefs {
    pub enabled: bool,
    pub preamp_db: f32,
    pub bands: [f32; 10],
    pub auto_headroom: bool,
}

impl Default for EqPrefs {
    fn default() -> Self {
        Self {
            enabled: false,
            preamp_db: 0.0,
            bands: [0.0; 10],
            auto_headroom: true,
        }
    }
}

impl EqPrefs {
    fn clean_db(value: f32) -> f32 {
        if !value.is_finite() {
            0.0
        } else {
            value.clamp(-12.0, 12.0)
        }
    }

    pub fn sanitized(mut self) -> Self {
        self.preamp_db = Self::clean_db(self.preamp_db);
        for band in self.bands.iter_mut() {
            *band = Self::clean_db(*band);
        }
        self
    }

    /// Reads the section field by field: a damaged field only loses itself.
    pub fn from_value(value: &serde_json::Value) -> Self {
        let Some(object) = value.as_object() else {
            return Self::default();
        };
        let mut prefs = Self::default();
        if let Some(enabled) = object.get("enabled").and_then(serde_json::Value::as_bool) {
            prefs.enabled = enabled;
        }
        if let Some(preamp) = object.get("preamp_db").and_then(serde_json::Value::as_f64) {
            prefs.preamp_db = preamp as f32;
        }
        if let Some(headroom) = object.get("auto_headroom").and_then(serde_json::Value::as_bool) {
            prefs.auto_headroom = headroom;
        }
        if let Some(bands) = object.get("bands").and_then(|bands| bands.as_array()) {
            for (slot, value) in prefs.bands.iter_mut().zip(bands.iter()) {
                if let Some(gain) = value.as_f64() {
                    *slot = gain as f32;
                }
            }
        }
        prefs.sanitized()
    }
}

/// Skipping long silences in the middle of a song, as the settings file keeps it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SkipPrefs {
    pub enabled: bool,
    pub threshold_db: f32,
    pub min_ms: u32,
}

impl Default for SkipPrefs {
    fn default() -> Self {
        Self {
            enabled: false,
            threshold_db: -50.0,
            min_ms: 500,
        }
    }
}

impl SkipPrefs {
    pub fn sanitized(mut self) -> Self {
        if !self.threshold_db.is_finite() {
            self.threshold_db = -50.0;
        } else {
            self.threshold_db = self.threshold_db.clamp(-60.0, -30.0);
        }
        self.min_ms = self.min_ms.clamp(200, 2000);
        self
    }

    /// Reads the section field by field: a damaged field only loses itself.
    pub fn from_value(value: &serde_json::Value) -> Self {
        let Some(object) = value.as_object() else {
            return Self::default();
        };
        let mut prefs = Self::default();
        if let Some(enabled) = object.get("enabled").and_then(serde_json::Value::as_bool) {
            prefs.enabled = enabled;
        }
        if let Some(threshold) = object.get("threshold_db").and_then(serde_json::Value::as_f64) {
            prefs.threshold_db = threshold as f32;
        }
        if let Some(min_ms) = object.get("min_ms").and_then(serde_json::Value::as_u64) {
            prefs.min_ms = min_ms.min(100_000) as u32;
        }
        prefs.sanitized()
    }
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
        self.sources = sources::clean(self.sources);
        self.lyrics_offset_ms = self
            .lyrics_offset_ms
            .map(|ms| lyrics_view::sanitize_offset_ms(f64::from(ms)));
        self.playback = self.playback.clone().sanitized();
        self.recent_plays = self
            .recent_plays
            .into_iter()
            .map(SavedTrack::migrated)
            .take(crate::playback::RECENT_PLAYS)
            .collect();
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
            // `Prefs` reads itself field by field: a bad field falls back to its default.
            music: map.get("music").map_or_else(Prefs::default, |value| {
                if !value.is_object() && !value.is_null() {
                    log::warn!("settings: the «music» section is damaged; ignoring it");
                }
                Prefs::from_value(value)
            }),
            // Each source reads on its own: a damaged one only loses itself.
            sources: map.get("sources").map_or_else(Vec::new, sources::parse_list),
            replay_gain: section(&map, "replay_gain").unwrap_or_default(),
            output: map.get("output").map_or_else(OutputPrefs::default, OutputPrefs::from_value),
            browse: map.get("browse").map_or_else(BrowsePrefs::default, BrowsePrefs::from_value),
            listen: map.get("listen").map_or_else(ListenPrefs::default, ListenPrefs::from_value),
            menu_bar: map
                .get("menu_bar")
                .map_or_else(MenuBarPrefs::default, MenuBarPrefs::from_value),
            // On by default (sandbox when available): only an explicit `true` turns it off.
            external_sandbox_off: map.get("external_sandbox_off").and_then(serde_json::Value::as_bool).unwrap_or(false),
            // Any number is read and made valid; anything else is the default.
            lyrics_offset_ms: map
                .get("lyrics_offset_ms")
                .and_then(serde_json::Value::as_f64)
                .map(lyrics_view::sanitize_offset_ms),
            playback: map.get("playback").map_or_else(PlaybackPrefs::default, PlaybackPrefs::from_value),
            recent_plays: section(&map, "recent_plays").unwrap_or_default(),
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

/// The base directory the app keeps its data in (`%LOCALAPPDATA%`, `~/Library/Application
/// Support` or `~/.config`): the `atic-play` folder with the settings lives inside it.
pub fn data_dir() -> PathBuf {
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
    let json = serde_json::to_vec_pretty(settings).map_err(std::io::Error::other)?;
    write_atomically(&path(), &json)
}

fn write_atomically(path: &Path, json: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Write next to the file and rename: a crash mid-write never leaves half a settings file.
    let temporary = path.with_extension("json.tmp");
    std::fs::write(&temporary, json)?;
    std::fs::rename(&temporary, path)
}

/// What the user chose about the listening accounts and the server reports.
pub fn listen() -> ListenPrefs {
    get().listen
}

pub fn save_listen(listen: &ListenPrefs) {
    if get().listen == *listen {
        return;
    }
    update(|settings| settings.listen = listen.clone());
}

/// The directory the app keeps its queue and the imported library in: the app's own data
/// directory, next to the settings (`scrobble-queue.json` and `imported.json` inside it).
pub fn scrobble_dir() -> PathBuf {
    data_dir().join("atic-play")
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

/// What the user chose about the music providers and the sound (the defaults when nothing).
pub fn music() -> Prefs {
    get().music
}

/// Saves what the user chose about providers and sound.
pub fn save_music(prefs: &Prefs) {
    if get().music == *prefs {
        return;
    }
    update(|settings| settings.music = prefs.clone());
}

/// The servers and folders the user added.
pub fn sources() -> Vec<SourceConfig> {
    get().sources
}

pub fn save_sources(list: &[SourceConfig]) {
    if get().sources == list {
        return;
    }
    update(|settings| settings.sources = list.to_vec());
}

/// Which ReplayGain value is used when normalization is on.
pub fn replay_gain() -> GainChoice {
    get().replay_gain
}

pub fn save_replay_gain(choice: GainChoice) {
    update(|settings| settings.replay_gain = choice);
}

/// The output device and the sample rate the user chose.
pub fn output() -> OutputPrefs {
    get().output
}

pub fn save_output(output: &OutputPrefs) {
    if get().output == *output {
        return;
    }
    update(|settings| settings.output = output.clone());
}

/// How far ahead of the clock the lyrics run, in milliseconds (the default when nothing was chosen).
pub fn lyrics_offset_ms() -> i32 {
    get().lyrics_offset_ms.unwrap_or(lyrics_view::DEFAULT_OFFSET_MS)
}

/// `None` goes back to the default.
/// The songs played here, newest first.
pub fn recent_plays() -> Vec<SavedTrack> {
    get().recent_plays
}

/// Keeps the songs played here (see [`Settings::recent_plays`]).
pub fn save_recent_plays(plays: Vec<SavedTrack>) {
    update(|settings| settings.recent_plays = plays);
}

pub fn save_lyrics_offset_ms(offset_ms: Option<i32>) {
    if get().lyrics_offset_ms == offset_ms {
        return;
    }
    update(|settings| settings.lyrics_offset_ms = offset_ms);
}

/// How songs follow each other and sound (gapless, crossfade, equalizer, silence skipping).
pub fn playback() -> PlaybackPrefs {
    get().playback
}

pub fn save_playback(playback: &PlaybackPrefs) {
    let playback = playback.clone().sanitized();
    if get().playback == playback {
        return;
    }
    update(|settings| settings.playback = playback.clone());
}

/// The source the Biblioteca and the search were left on.
pub fn browse() -> BrowsePrefs {
    get().browse
}

pub fn save_browse(browse: &BrowsePrefs) {
    if get().browse == *browse {
        return;
    }
    update(|settings| settings.browse = browse.clone());
}

/// The menu bar preferences. Read on every tick, so it only copies this small section.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn menu_bar() -> MenuBarPrefs {
    let mut cache = cache().lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    cache.get_or_insert_with(read).menu_bar
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn save_menu_bar(prefs: MenuBarPrefs) {
    if menu_bar() == prefs {
        return;
    }
    update(|settings| settings.menu_bar = prefs);
}

/// Where a local library keeps the index of its last scan: `<data dir>/atic-play/local-<id>.json`
/// next to the settings (its extracted covers go in a `local-<id>-covers` folder beside it).
pub fn local_index_path(provider_id: &str) -> PathBuf {
    path().with_file_name(format!("local-{provider_id}.json"))
}

/// Whether the user turned the macOS Seatbelt sandbox of third-party adapters off.
pub fn sandbox_off() -> bool {
    get().external_sandbox_off
}

/// Remembers whether the adapters run with the sandbox (`false`, the default) or without it.
pub fn save_sandbox_off(off: bool) {
    if get().external_sandbox_off == off {
        return;
    }
    update(|settings| settings.external_sandbox_off = off);
}

/// Where the external adapters live: `<data dir>/atic-play/providers/<adapter-id>/provider.json`,
/// next to the settings. It is created on demand, so discovering without adapters is an empty list.
pub fn external_adapters_dir() -> PathBuf {
    path().with_file_name("providers")
}

/// Where each approved adapter keeps its own data (`ATIC_DATA_DIR`): `<data dir>/atic-play/adapter-data`.
pub fn external_data_dir() -> PathBuf {
    path().with_file_name("adapter-data")
}

/// Where the user's approvals of external adapters live: `<data dir>/atic-play/external-consent.json`,
/// handled by `play_external::ConsentStore`. It holds hashes and permissions, never secrets.
pub fn external_consent_path() -> PathBuf {
    path().with_file_name("external-consent.json")
}

// ---------------------------------------------------------------- matched songs

/// `<data dir>/atic-play/matches.json`, next to the settings.
fn matches_path() -> PathBuf {
    path().with_file_name("matches.json")
}

/// The songs found in other providers on earlier runs. A missing or damaged file is an empty
/// cache, and a damaged row only loses itself.
pub fn load_matches() -> MatchCache {
    read_matches(&matches_path())
}

fn read_matches(path: &Path) -> MatchCache {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return MatchCache::default();
    };
    match serde_json::from_str::<serde_json::Value>(&raw) {
        Ok(value) => MatchCache::from_value_lossy(&value),
        Err(err) => {
            log::warn!("matches at {} are damaged ({err}); starting empty", path.display());
            MatchCache::default()
        }
    }
}

/// Writes the matches, without the "not found" ones that already expired.
pub fn save_matches(matches: &MatchCache) {
    // Two saves (a play and the app closing) must not share the temporary file.
    static WRITING: Mutex<()> = Mutex::new(());
    let _writing = WRITING.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Err(err) = write_matches(&matches_path(), matches, SystemTime::now()) {
        log::warn!("could not save the matched songs: {err}");
    }
}

fn write_matches(path: &Path, matches: &MatchCache, now: SystemTime) -> std::io::Result<()> {
    let mut matches = matches.clone();
    matches.prune(now);
    // Nothing to remember and nothing remembered: do not create the file.
    if matches.is_empty() && !path.exists() {
        return Ok(());
    }
    let json = serde_json::to_vec_pretty(&matches).map_err(std::io::Error::other)?;
    write_atomically(path, &json)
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
    fn the_lyrics_offset_is_read_tolerantly_and_made_valid() {
        let offset = |json: &str| Settings::parse(json).unwrap().sanitized().lyrics_offset_ms;
        assert_eq!(offset(r#"{}"#), None, "nothing chosen is the default");
        assert_eq!(offset(r#"{"lyrics_offset_ms": 200}"#), Some(200));
        assert_eq!(offset(r#"{"lyrics_offset_ms": 213.4}"#), Some(200), "to the nearest step");
        assert_eq!(offset(r#"{"lyrics_offset_ms": 99999}"#), Some(lyrics_view::OFFSET_MAX_MS));
        assert_eq!(offset(r#"{"lyrics_offset_ms": -99999}"#), Some(lyrics_view::OFFSET_MIN_MS));
        assert_eq!(offset(r#"{"lyrics_offset_ms": "fast"}"#), None, "not a number");
        assert_eq!(offset(r#"{"lyrics_offset_ms": null}"#), None);
        // A damaged value does not take the rest of the file with it.
        let parsed = Settings::parse(r#"{"volume": 40, "lyrics_offset_ms": [1]}"#).unwrap();
        assert_eq!(parsed.volume, Some(40.));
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
    fn the_adapter_sandbox_is_on_unless_turned_off() {
        let off = |json: &str| Settings::parse(json).unwrap().external_sandbox_off;
        assert!(!off(r#"{}"#), "missing is the sandbox when available");
        assert!(off(r#"{"external_sandbox_off": true}"#));
        assert!(!off(r#"{"external_sandbox_off": false}"#));
        assert!(!off(r#"{"external_sandbox_off": "sí"}"#), "damaged is the default");
        assert!(!Settings::default().external_sandbox_off);
        // The manual read and the derived one agree.
        let derived: Settings = serde_json::from_str(r#"{"external_sandbox_off": true}"#).unwrap();
        assert!(derived.external_sandbox_off);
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
            ..Settings::default()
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
            id: format!("ytm:{id}"),
            title: format!("Song {id}"),
            artist: "Artist".into(),
            duration_ms: Some(215_000),
            ..SavedTrack::default()
        }
    }

    #[test]
    fn the_recent_plays_survive_a_round_trip_and_a_damaged_section_loses_only_itself() {
        let settings = Settings {
            recent_plays: vec![saved("a"), saved("b")],
            dark: Some(true),
            ..Settings::default()
        };
        let json = serde_json::to_string(&settings).unwrap();
        let read = Settings::parse(&json).unwrap().sanitized();
        assert_eq!(read.recent_plays.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["ytm:a", "ytm:b"]);
        // A damaged list is dropped, and the rest of the file stays.
        let damaged = Settings::parse(r#"{"dark": true, "recent_plays": "oops"}"#).unwrap().sanitized();
        assert!(damaged.recent_plays.is_empty());
        assert_eq!(damaged.dark, Some(true));
        // The list is capped when the file has too many.
        let many: Vec<SavedTrack> = (0..100).map(|i| saved(&format!("t{i}"))).collect();
        let capped = Settings { recent_plays: many, ..Settings::default() }.sanitized();
        assert_eq!(capped.recent_plays.len(), crate::playback::RECENT_PLAYS);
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
        assert_eq!(settings.session.unwrap().current.unwrap().id, "ytm:a");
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
        assert_eq!(ids, ["ytm:b", "ytm:c"]);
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
    fn signed_and_local_covers_are_not_saved_but_plain_ones_are() {
        // A signed Subsonic cover: a bearer token that must never reach the disk.
        for signed in [
            "https://musica.example.org/rest/getCoverArt.view?id=1&t=abc123&s=def456",
            "http://casa:4533/rest/getCoverArt?id=9&apiKey=secreto",
            "https://m.example/rest/getCoverArt.view?u=ana&t=1&s=2",
        ] {
            assert_eq!(sanitize_thumbnail(Some(signed)), None, "{signed}");
        }
        // A local cover: personal data the file does not need.
        for local in [
            "file:///Users/ana/M%C3%BAsica/portada.jpg",
            "/Music/portada.jpg",
            "C:\\Music\\portada.jpg",
            "C:/Music/portada.jpg",
            "\\\\servidor\\musica\\portada.jpg",
        ] {
            assert_eq!(sanitize_thumbnail(Some(local)), None, "{local}");
        }
        // Plain remote covers (YouTube) are kept, and no cover stays no cover.
        assert_eq!(
            sanitize_thumbnail(Some("https://lh3.googleusercontent.com/a=w544")),
            Some("https://lh3.googleusercontent.com/a=w544".to_string())
        );
        assert_eq!(sanitize_thumbnail(None), None);
        // A relative path is not absolute: kept as it was.
        assert_eq!(
            sanitize_thumbnail(Some("covers/a.jpg")),
            Some("covers/a.jpg".to_string())
        );
    }

    #[test]
    fn sessions_saved_before_the_covers_were_cleaned_are_cleaned_on_load() {
        let raw = r#"{"session": {
            "current": {"id": "ytm:a", "thumbnail": "https://casa/rest/getCoverArt?id=1&t=1&s=2"},
            "queue": [
                {"id": "ytm:b", "thumbnail": "file:///Music/b.jpg"},
                {"id": "ytm:c", "thumbnail": "https://lh3.googleusercontent.com/c=w544"}
            ]
        }}"#;
        let session = Settings::parse(raw).unwrap().sanitized().session.unwrap();
        assert_eq!(session.current.as_ref().unwrap().thumbnail, None);
        assert_eq!(session.queue[0].thumbnail, None);
        assert_eq!(
            session.queue[1].thumbnail.as_deref(),
            Some("https://lh3.googleusercontent.com/c=w544")
        );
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
            isrc: Some("GBAYE0000001".into()),
            format: None,
        };
        assert_eq!(Track::from(&SavedTrack::from(&track)), track);
    }

    // ------------------------------------------------------------ ids saved before providers

    const OLD_SESSION: &str = r#"{
        "session": {
            "current": {"id": "dQw4w9WgXcQ", "title": "Never", "artist": "Rick", "album_id": "MPREb_abc"},
            "position_secs": 42.5,
            "queue": [{"id": "9bZkp7q19f0"}, {"id": "casa:s9"}, {"id": ""}, {"id": "C:\\Music\\a.flac"}],
            "shuffle": true,
            "repeat": "all"
        }
    }"#;

    #[test]
    fn a_session_saved_before_providers_gets_the_ytm_prefix() {
        let session = Settings::parse(OLD_SESSION).unwrap().sanitized().session.unwrap();
        let current = session.current.as_ref().unwrap();
        assert_eq!(current.id, "ytm:dQw4w9WgXcQ");
        assert_eq!(current.album_id.as_deref(), Some("ytm:MPREb_abc"));
        assert_eq!(session.position_secs, 42.5);
        assert!(session.shuffle);
        assert_eq!(session.repeat, "all");
        let ids: Vec<&str> = session.queue.iter().map(|track| track.id.as_str()).collect();
        // A composite id is kept, an empty one is dropped, and a path that only looks like it
        // has a prefix (`C:`) is an old bare id too.
        assert_eq!(ids, ["ytm:9bZkp7q19f0", "casa:s9", "ytm:C:\\Music\\a.flac"]);
    }

    #[test]
    fn what_was_restored_from_old_ids_routes_to_ytm_and_saving_it_again_changes_nothing() {
        let session = Settings::parse(OLD_SESSION).unwrap().sanitized().session.unwrap();
        // What the model restores...
        let current = Track::from(session.current.as_ref().unwrap());
        assert_eq!(ids::split(&current.id), Some(("ytm", "dQw4w9WgXcQ")));
        // ...is written back as it is, and reading that gives the same session.
        let written = serde_json::to_string(&Settings { session: Some(session.clone()), ..Settings::default() }).unwrap();
        let again = Settings::parse(&written).unwrap().sanitized().session.unwrap();
        assert_eq!(again, session);
    }

    #[test]
    fn ids_are_migrated_one_by_one() {
        assert_eq!(migrate_id("abc"), "ytm:abc");
        assert_eq!(migrate_id("ytm:abc"), "ytm:abc");
        assert_eq!(migrate_id("local:/Music/a:b.mp3"), "local:/Music/a:b.mp3");
        assert_eq!(migrate_id("YTM:abc"), "ytm:YTM:abc");
        assert_eq!(migrate_id(""), "");
    }

    // ------------------------------------------------------------ the music section

    #[test]
    fn the_music_section_round_trips() {
        use play_provider::{ProviderConfig, Quality, SelectionMode};
        let mut music = Prefs::default();
        music.providers.push(ProviderConfig {
            id: "casa".into(),
            kind: "subsonic".into(),
            enabled: false,
            max_quality: Quality::Lossless,
        });
        music.audio.order = vec!["casa".into(), "ytm".into()];
        music.audio.mode = SelectionMode::BestQuality;
        music.audio.data_saver = true;
        let settings = Settings { dark: Some(true), music: music.clone(), ..Settings::default() };
        let json = serde_json::to_string_pretty(&settings).unwrap();
        assert!(json.contains("\"music\""));
        assert_eq!(Settings::parse(&json).unwrap().sanitized().music, music);
        // A file from before the section existed gives the defaults.
        assert_eq!(Settings::parse(r#"{"dark": false}"#).unwrap().music, Prefs::default());
    }

    #[test]
    fn a_damaged_music_section_does_not_take_the_rest_with_it() {
        let raw = r#"{"dark": true, "volume": 40, "window": {"x": 1, "y": 2, "width": 1280, "height": 800},
                      "session": {"current": {"id": "ytm:a"}}, "music": "broken"}"#;
        let settings = Settings::parse(raw).unwrap().sanitized();
        assert_eq!(settings.music, Prefs::default());
        assert_eq!(settings.dark, Some(true));
        assert_eq!(settings.volume, Some(40.));
        assert!(settings.window.is_some());
        assert_eq!(settings.session.unwrap().current.unwrap().id, "ytm:a");
    }

    #[test]
    fn a_damaged_field_or_provider_of_the_music_section_only_loses_itself() {
        let raw = r#"{"music": {
            "audio": {"max_quality": "enormous", "fallback": false, "order": ["casa", 7, "Mal Id"]},
            "providers": [{"id": "casa", "kind": "subsonic", "enabled": false}, 7, {"kind": "no id"}]
        }}"#;
        let music = Settings::parse(raw).unwrap().sanitized().music;
        assert_eq!(music.audio.max_quality, Prefs::default().audio.max_quality);
        assert!(!music.audio.fallback);
        assert_eq!(music.audio.order, ["casa"]);
        assert_eq!(music.providers.len(), 1);
        assert!(!music.providers[0].enabled);
    }

    #[test]
    fn a_damaged_session_does_not_take_the_music_section_with_it() {
        let raw = r#"{"session": 5, "music": {"audio": {"fallback": false}}}"#;
        let settings = Settings::parse(raw).unwrap().sanitized();
        assert_eq!(settings.session, None);
        assert!(!settings.music.audio.fallback);
    }

    #[test]
    fn the_output_and_browse_sections_read_field_by_field() {
        let raw = r#"{"output": {"device": "  Auriculares  ", "native_sample_rate": "yes"},
                      "browse": {"library_source": "casa", "search_scope": 7}}"#;
        let settings = Settings::parse(raw).unwrap().sanitized();
        // The damaged field falls back alone; what was fine is kept (and trimmed).
        assert_eq!(settings.output.device.as_deref(), Some("Auriculares"));
        assert!(!settings.output.native_sample_rate);
        assert_eq!(settings.browse.library_source.as_deref(), Some("casa"));
        assert_eq!(settings.browse.search_scope, None);
        // An empty id is no choice; a section that is not an object is the default.
        let raw = r#"{"output": {"device": "", "native_sample_rate": true}, "browse": "broken"}"#;
        let settings = Settings::parse(raw).unwrap().sanitized();
        assert_eq!(settings.output, OutputPrefs { device: None, native_sample_rate: true });
        assert_eq!(settings.browse, BrowsePrefs::default());
        // Files from before these sections still read.
        let old = Settings::parse(r#"{"dark": true}"#).unwrap();
        assert_eq!((old.output, old.browse), (OutputPrefs::default(), BrowsePrefs::default()));
    }

    // ------------------------------------------------------------ sources

    fn casa() -> SourceConfig {
        SourceConfig {
            id: "casa".into(),
            name: "Casa".into(),
            settings: sources::SourceSettings::Subsonic(sources::SubsonicSettings {
                base_url: "https://musica.example.org".into(),
                username: "ana".into(),
                auth: sources::AuthKind::ApiKey,
                allow_invalid_certs: true,
                replay_gain: GainChoice::Album,
            }),
        }
    }

    #[test]
    fn music_and_sources_round_trip_together() {
        let mut music = Prefs::default();
        sources::set_enabled(&mut music, "casa", "subsonic", false);
        sources::set_max_quality(&mut music, "casa", "subsonic", play_provider::Quality::High);
        music.audio.order = vec!["casa".into(), "ytm".into()];
        let settings = Settings {
            music,
            sources: vec![
                casa(),
                SourceConfig {
                    id: "local".into(),
                    name: "Biblioteca local".into(),
                    settings: sources::SourceSettings::Local(sources::LocalSettings { folders: vec!["/Music".into()] }),
                },
            ],
            replay_gain: GainChoice::Album,
            ..Settings::default()
        };
        let json = serde_json::to_string_pretty(&settings).unwrap();
        assert_eq!(Settings::parse(&json).unwrap().sanitized(), settings);
        let strict: Settings = serde_json::from_str(&json).unwrap();
        assert_eq!(strict.sources, settings.sources);
        // A file from before the sections existed has no sources and tracks by default.
        let old = Settings::parse(r#"{"dark": true}"#).unwrap();
        assert!(old.sources.is_empty());
        assert_eq!(old.replay_gain, GainChoice::Track);
    }

    #[test]
    fn a_damaged_source_does_not_take_the_rest_of_the_file_with_it() {
        let raw = r#"{"dark": true, "volume": 40,
            "music": {"audio": {"fallback": false}},
            "sources": [
                {"id": "casa", "kind": "subsonic", "name": "Casa", "base_url": "https://m.example", "username": "ana"},
                {"id": "roto", "kind": "subsonic", "allow_invalid_certs": "quizás"},
                {"id": "ytm", "kind": "local"},
                "basura"
            ], "replay_gain": "nada"}"#;
        let settings = Settings::parse(raw).unwrap().sanitized();
        assert_eq!(settings.sources.len(), 1);
        assert_eq!(settings.sources[0].id, "casa");
        assert_eq!(settings.dark, Some(true));
        assert!(!settings.music.audio.fallback);
        assert_eq!(settings.replay_gain, GainChoice::Track);
        // The same through plain serde, which the tests of the other sections use.
        let strict: Settings = serde_json::from_str(raw).unwrap_or_default();
        assert!(strict.sources.len() <= 1);
        // `sources` that is not a list is just empty.
        assert!(Settings::parse(r#"{"sources": 5}"#).unwrap().sources.is_empty());
    }

    #[test]
    fn the_file_never_holds_a_secret() {
        let settings = Settings { sources: vec![casa()], ..Settings::default() };
        let json = serde_json::to_value(&settings).unwrap();
        let mut keys: Vec<&str> = json["sources"][0].as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort_unstable();
        // Only what the sheet shows: the secret has no field to be written to.
        assert_eq!(
            keys,
            ["allow_invalid_certs", "auth", "base_url", "id", "kind", "name", "replay_gain", "username"]
        );
    }

    #[test]
    fn a_local_library_keeps_its_index_next_to_the_settings() {
        let index = local_index_path("mi-disco");
        assert_eq!(index.file_name().unwrap(), "local-mi-disco.json");
        assert_eq!(index.parent(), path().parent());
    }

    #[test]
    fn external_paths_live_next_to_the_settings() {
        let parent = path().parent().unwrap().to_path_buf();
        assert_eq!(external_adapters_dir(), parent.join("providers"));
        assert_eq!(external_data_dir(), parent.join("adapter-data"));
        assert_eq!(external_consent_path(), parent.join("external-consent.json"));
    }

    // ------------------------------------------------------------ matches.json

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("atic-play-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn the_matches_live_in_their_own_file_next_to_the_settings() {
        assert_eq!(matches_path().file_name().unwrap(), "matches.json");
        assert_eq!(matches_path().parent(), path().parent());
    }

    #[test]
    fn matches_round_trip_and_expired_misses_are_pruned_before_saving() {
        use play_provider::{MatchKind, cache::Lookup};
        let dir = temp_dir("matches");
        let file = dir.join("matches.json");
        let now = SystemTime::now();
        let long_ago = now - Duration::from_secs(30 * 24 * 3600);
        let mut cache = MatchCache::default();
        cache.put_found("ytm:a", "casa", "s1", MatchKind::Isrc);
        cache.put_manual("ytm:b", "casa", "s2");
        cache.put_missing("ytm:old", "casa", long_ago);
        cache.put_missing("ytm:new", "casa", now);
        write_matches(&file, &cache, now).unwrap();
        assert!(!file.with_extension("json.tmp").exists(), "the temporary file is renamed away");

        let back = read_matches(&file);
        assert_eq!(back.len(), 3, "the expired miss was pruned");
        assert_eq!(back.lookup("ytm:a", "casa", now), Lookup::Found { native_id: "s1".into(), how: MatchKind::Isrc });
        assert_eq!(back.lookup("ytm:new", "casa", now), Lookup::Missing);
        assert_eq!(back.lookup("ytm:old", "casa", now), Lookup::Unknown);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_or_damaged_matches_file_is_an_empty_cache_and_a_damaged_row_only_loses_itself() {
        let dir = temp_dir("matches-damaged");
        let file = dir.join("matches.json");
        assert!(read_matches(&file).is_empty());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&file, "{ nope").unwrap();
        assert!(read_matches(&file).is_empty());
        std::fs::write(
            &file,
            r#"{"entries": [
                {"source": "ytm:a", "target": "casa", "entry": {"state": "found", "native_id": "s1", "how": "isrc"}},
                {"source": "ytm:b", "target": "casa", "entry": {"state": "who knows"}},
                "junk"
            ]}"#,
        )
        .unwrap();
        assert_eq!(read_matches(&file).len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn nothing_is_written_when_there_is_nothing_to_remember() {
        let dir = temp_dir("matches-empty");
        let file = dir.join("matches.json");
        write_matches(&file, &MatchCache::default(), SystemTime::now()).unwrap();
        assert!(!file.exists());
        assert!(!dir.exists());
    }

    // ------------------------------------------------------------ listening accounts

    #[test]
    fn the_listen_section_round_trips_and_survives_damage() {
        let settings = Settings {
            listen: crate::listen::ListenPrefs {
                listenbrainz_enabled: true,
                listenbrainz_username: "ana".into(),
                lastfm_enabled: true,
                lastfm_username: "ana_fm".into(),
                report_server: false,
                report_ytmusic: false,
            },
            ..Settings::default()
        };
        let json = serde_json::to_string_pretty(&settings).unwrap();
        let back = Settings::parse(&json).unwrap().sanitized();
        assert_eq!(back.listen, settings.listen);
        // A damaged value loses only its field; an old file keeps the default.
        let damaged = Settings::parse(
            r#"{"listen": {"listenbrainz_enabled": "sí", "lastfm_username": "ana", "report_server": "quizás"}}"#,
        )
        .unwrap();
        assert!(!damaged.listen.listenbrainz_enabled);
        assert_eq!(damaged.listen.lastfm_username, "ana");
        assert!(damaged.listen.report_server, "the default when damaged");
        assert_eq!(Settings::parse(r#"{"dark": true}"#).unwrap().listen, crate::listen::ListenPrefs::default());
    }

    #[test]
    fn the_listen_section_never_holds_a_secret() {
        let settings = Settings {
            listen: crate::listen::ListenPrefs {
                listenbrainz_enabled: true,
                listenbrainz_username: "ana".into(),
                ..crate::listen::ListenPrefs::default()
            },
            ..Settings::default()
        };
        let text = serde_json::to_string(&settings).unwrap().to_lowercase();
        // `session` is the listening session (song, queue, position): kept, but it holds no
        // credential. The rest must not appear as fields.
        for key in ["secret", "token", "password", "passwd", "api_key", "apikey"] {
            assert!(!text.contains(&format!("\"{key}\"")), "{text}");
        }
    }

    #[test]
    fn the_playback_section_round_trips_and_survives_damage() {
        let settings = Settings {
            playback: PlaybackPrefs {
                gapless: false,
                crossfade_secs: 5,
                preserve_pitch: false,
                eq: EqPrefs {
                    enabled: true,
                    preamp_db: 2.5,
                    bands: [1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, -1.0],
                    auto_headroom: false,
                },
                skip: SkipPrefs {
                    enabled: true,
                    threshold_db: -45.0,
                    min_ms: 800,
                },
            },
            ..Settings::default()
        };
        let json = serde_json::to_string_pretty(&settings).unwrap();
        let back = Settings::parse(&json).unwrap().sanitized();
        assert_eq!(back.playback, settings.playback);
        // Damaged fields fall back alone; the rest (and the defaults) survive.
        let damaged = Settings::parse(
            r#"{"playback": {"gapless": "sí", "crossfade_secs": 99, "preserve_pitch": true,
                "eq": {"enabled": true, "preamp_db": "mucho", "bands": [1, "x", null]},
                "skip": {"enabled": "sí", "threshold_db": -10, "min_ms": 99999}}}"#,
        )
        .unwrap()
        .sanitized()
        .playback;
        assert!(damaged.gapless, "the default when damaged");
        assert_eq!(damaged.crossfade_secs, 12);
        assert!(damaged.preserve_pitch);
        assert!(damaged.eq.enabled);
        assert_eq!(damaged.eq.preamp_db, 0.0);
        assert_eq!(damaged.eq.bands[0], 1.0);
        assert_eq!(damaged.eq.bands[1], 0.0);
        assert!(!damaged.skip.enabled);
        assert_eq!(damaged.skip.threshold_db, -30.0);
        assert_eq!(damaged.skip.min_ms, 2000);
        // Old files without the section still read.
        assert_eq!(
            Settings::parse(r#"{"dark": true}"#).unwrap().playback,
            PlaybackPrefs::default()
        );
        assert!(PlaybackPrefs::default().gapless);
        assert!(PlaybackPrefs::default().preserve_pitch);
    }

    #[test]
    fn the_queue_and_the_imported_library_live_next_to_the_settings() {
        let parent = path().parent().unwrap().to_path_buf();
        assert_eq!(scrobble_dir(), parent);
        assert_eq!(scrobble_dir().file_name().unwrap(), "atic-play");
    }
}
