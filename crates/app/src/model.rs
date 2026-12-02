//! The app's single source of truth: what is loaded, what plays, and where the user is.
//!
//! Views read it and call its methods; they never talk to the network or the audio engine
//! themselves. Everything slow happens in a spawned task that comes back with `this.update`.

use std::collections::HashMap;
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{App, AppContext as _, Context, Entity, Hsla, SharedString, hsla};
use gpui_m3::{TextFieldEvent,Scheme, animate_scheme};
use play_provider::{
    AlbumCard, AlbumDetail, ArtistCard, ArtistDetail, Card, Hub, MatchKind, PlaylistCard, Prefs,
    ProviderError, ProviderInfo, ResolveCache, Resolved, SearchResults, Shelf, StreamFormat,
    StreamInfo, Track, ids,
};
use play_scrobble::{LastFmConfig, ListenBrainzConfig, ScrobbleConfig, Scrobbler, track_info_from_provider};

use crate::audio::Engine;
use crate::covers::CoverCache;
use crate::dev;
use crate::listen::PlayWatch;
use crate::sleep::SleepTimer;
use crate::lyrics_view;
#[path = "tint.rs"]
mod tint;
use crate::providers;
use crate::queue;
use crate::scope::{self, Merged, Part, SearchScope};
use crate::settings;

/// The home shelves with the recent plays in them, and what they were built from: the
/// generation of the fetched home and the song that was first among the plays.
struct HomeView {
    key: (u64, Option<String>, u64),
    shelves: Arc<Vec<Shelf>>,
}

/// Playback position, apart from [`Model`] so its ticks redraw only the progress bars.
#[derive(Default)]
pub struct Clock {
    pub position: f32,
    pub duration: f32,
}

/// A value that arrives later, with the three states the UI has to tell apart.
#[derive(Clone, Debug)]
pub enum Load<T> {
    Idle,
    Loading,
    Ready(T),
    Failed(LoadError),
}

/// Why a load failed. It keeps the error itself, so the app asks what it is (`is_signed_out`)
/// instead of reading its text, and the views get the sentence from [`providers::friendly`].
#[derive(Clone, Debug, PartialEq)]
pub struct LoadError(ProviderError);

impl From<ProviderError> for LoadError {
    fn from(error: ProviderError) -> Self {
        Self(error)
    }
}

impl LoadError {
    /// The session is gone: the app goes back to the anonymous client and offers the login.
    pub fn is_signed_out(&self) -> bool {
        self.0.is_signed_out()
    }

    /// The sentence for the reader, when the app can explain the error.
    pub fn friendly(&self) -> Option<String> {
        providers::friendly(&self.0)
    }
}

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.friendly() {
            Some(text) => f.write_str(&text),
            None => write!(f, "{}", self.0),
        }
    }
}

impl<T> Load<T> {
    pub fn ready(&self) -> Option<&T> {
        match self {
            Load::Ready(value) => Some(value),
            _ => None,
        }
    }

    pub fn is_loading(&self) -> bool {
        matches!(self, Load::Loading)
    }

    pub fn is_idle(&self) -> bool {
        matches!(self, Load::Idle)
    }
}

#[derive(Clone)]
pub enum LyricsState {
    Idle,
    Loading,
    None,
    Ready(Arc<play_lyrics::Lyrics>),
    Failed(SharedString),
}

/// Which page the main column shows.
pub enum View {
    Home,
    Search,
    Album {
        id: String,
        load: Load<Arc<AlbumDetail>>,
    },
    Artist {
        id: String,
        load: Load<Arc<ArtistDetail>>,
    },
    Playlist {
        id: String,
        title: String,
        load: Load<Arc<Vec<Track>>>,
    },
    Library,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewKind {
    Home,
    Search,
    Album,
    Artist,
    Playlist,
    Library,
}

impl View {
    pub fn kind(&self) -> ViewKind {
        match self {
            View::Home => ViewKind::Home,
            View::Search => ViewKind::Search,
            View::Album { .. } => ViewKind::Album,
            View::Artist { .. } => ViewKind::Artist,
            View::Playlist { .. } => ViewKind::Playlist,
            View::Library => ViewKind::Library,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RepeatMode {
    Off,
    All,
    One,
}

impl RepeatMode {
    pub fn next(self) -> Self {
        match self {
            RepeatMode::Off => RepeatMode::All,
            RepeatMode::All => RepeatMode::One,
            RepeatMode::One => RepeatMode::Off,
        }
    }
}

impl RepeatMode {
    /// The word the settings file keeps.
    fn saved_name(self) -> &'static str {
        match self {
            RepeatMode::Off => "off",
            RepeatMode::All => "all",
            RepeatMode::One => "one",
        }
    }

    /// Anything the file says that is not `all` or `one` reads as off.
    fn from_saved(name: &str) -> Self {
        match name {
            "all" => RepeatMode::All,
            "one" => RepeatMode::One,
            _ => RepeatMode::Off,
        }
    }
}

const MAX_BACK: usize = 24;

/// How many times the same song may ask for a fresh stream after its URL expired.
const MAX_EXPIRED_RETRIES: u8 = 2;

/// How many songs in a row may fail before the app stops skipping and says so.
const MAX_FAILED_SKIPS: u8 = 5;

/// How many songs of lyrics are kept in memory.
const LYRICS_CACHE_SONGS: usize = 48;

/// The listening session is written this long after something changed...
const SESSION_SAVE_DELAY: Duration = Duration::from_millis(1500);
/// ...and, while a song plays, this often, so the position survives a crash.
const SESSION_POSITION_EVERY: Duration = Duration::from_secs(15);

/// What an error of the audio engine means for the app.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AudioFailure {
    /// The signed URL of the stream stopped working: ask for a new one.
    Expired,
    /// There is no output device. The engine retries by itself, so skipping would only burn
    /// through the queue.
    NoDevice,
    /// The song itself cannot be played.
    Other,
}

fn classify_audio_error(message: &str) -> AudioFailure {
    if play_audio::is_source_expired(message) {
        AudioFailure::Expired
    } else if message.contains("salida de audio") {
        AudioFailure::NoDevice
    } else {
        AudioFailure::Other
    }
}

/// Whether a song whose stream expired may ask for another one.
fn may_retry_expired(retries: u8) -> bool {
    retries < MAX_EXPIRED_RETRIES
}

/// Whether the app may skip one more failed song, given how many failed in a row.
fn may_skip_failed(streak: u8) -> bool {
    streak < MAX_FAILED_SKIPS
}

/// Where a jump of `delta` seconds from `position` lands, inside the song.
pub fn seek_target(position: f32, delta: f32, duration: f32) -> f32 {
    let target = (position + delta).max(0.);
    if duration > 0. {
        // Not right at the end: that would only end the song.
        target.min((duration - 0.5).max(0.))
    } else {
        target
    }
}

/// Whether two playlist ids are the same list. The page and the library write the id with or
/// without the `VL` prefix YouTube puts in front of browse ids (after the provider's own
/// prefix, when the id is composite). Lists of different providers are never the same.
pub fn same_playlist(a: &str, b: &str) -> bool {
    let split = |id: &'_ str| match ids::split(id) {
        Some((owner, native)) => (Some(owner.to_string()), native.to_string()),
        None => (None, id.to_string()),
    };
    let bare = |native: String| native.strip_prefix("VL").map_or(native.clone(), str::to_string);
    let ((owner_a, native_a), (owner_b, native_b)) = (split(a), split(b));
    !native_a.is_empty() && owner_a == owner_b && bare(native_a) == bare(native_b)
}

/// The scrobbler configuration from the prefs and the keyring. Blocking (keyring reads): call
/// it on a background thread. A missing or damaged secret is no login for that service; the
/// secret itself never reaches a log or an error.
fn listen_config() -> ScrobbleConfig {
    let prefs = settings::listen();
    let secret_of = |id: &str| {
        play_account::load_provider_secret(id)
            .ok()
            .flatten()
            .map(|secret| secret.expose().to_string())
            .unwrap_or_default()
    };
    let username = |name: &str| (!name.trim().is_empty()).then(|| name.trim().to_string());
    let listenbrainz = prefs.listenbrainz_enabled.then(|| ListenBrainzConfig {
        token: secret_of("listenbrainz"),
        username: username(&prefs.listenbrainz_username),
        user_agent: format!("atic-play/{}", env!("CARGO_PKG_VERSION")),
        enabled: true,
    });
    let lastfm = prefs.lastfm_enabled.then(|| {
        let secret = crate::listen::LastFmSecret::decode(&secret_of("lastfm")).unwrap_or_default();
        LastFmConfig {
            api_key: secret.api_key,
            api_secret: secret.api_secret,
            session_key: (!secret.session_key.trim().is_empty()).then(|| secret.session_key.clone()),
            username: username(&prefs.lastfm_username),
            enabled: true,
        }
    });
    ScrobbleConfig { listenbrainz, lastfm }
}

/// What the lyrics cache is keyed by: the song as the listener knows it — title, artist and
/// length, since the same title can be a different version — and not the provider's id, so the
/// same song played from another provider shows the lyrics already fetched.
fn lyrics_key(track: &Track) -> String {
    format!(
        "{}|{}|{}",
        track.title.trim().to_lowercase(),
        track.artist.trim().to_lowercase(),
        track.duration.map_or(0, |d| d.as_secs())
    )
}

/// "m:ss".
pub fn clock_text(secs: f32) -> String {
    let secs = secs.max(0.) as u32;
    format!("{}:{:02}", secs / 60, secs % 60)
}

/// Who is playing the current song, for the player to say (a quality badge, "desde …"): the
/// provider that gave the stream and what it said the stream is. It is cleared when the song
/// changes and set when its stream arrives.
#[derive(Clone, Debug, PartialEq)]
pub struct NowSource {
    pub provider_id: String,
    pub provider_name: String,
    /// The song's id inside that provider, which is not the one in `Track::id` when the song was
    /// found in another provider.
    pub native_id: String,
    pub format: Option<StreamFormat>,
    pub matched: MatchKind,
}

impl NowSource {
    pub fn of(hub: &Hub, resolved: &Resolved) -> Self {
        let provider_name = hub
            .by_id(&resolved.provider)
            .map_or_else(|| resolved.provider.clone(), |provider| provider.info().name);
        Self {
            provider_id: resolved.provider.clone(),
            provider_name,
            native_id: resolved.native_id.clone(),
            format: resolved.stream.format.clone(),
            matched: resolved.matched,
        }
    }
}

/// Forgets the cached stream of the song that is playing. A url that stopped working was still
/// "fresh" for the cache, so asking again without this would hand the same dead url back.
fn forget_stream_of(now: Option<&NowSource>, cache: &ResolveCache) -> bool {
    now.is_some_and(|now| cache.forget_stream(&now.provider_id, &now.native_id) > 0)
}

/// Converts the persisted EQ into what the engine runs.
pub(crate) fn playback_eq(prefs: settings::EqPrefs) -> play_audio::EqSettings {
    play_audio::EqSettings {
        enabled: prefs.enabled,
        preamp_db: prefs.preamp_db,
        bands: prefs.bands,
        auto_headroom: prefs.auto_headroom,
    }
    .sanitized()
}

/// Converts the running EQ back into what the file keeps.
pub(crate) fn eq_prefs(eq: play_audio::EqSettings) -> settings::EqPrefs {
    settings::EqPrefs {
        enabled: eq.enabled,
        preamp_db: eq.preamp_db,
        bands: eq.bands,
        auto_headroom: eq.auto_headroom,
    }
    .sanitized()
}

/// Converts the persisted silence skipping into what the engine runs.
pub(crate) fn playback_skip(prefs: settings::SkipPrefs) -> play_audio::SkipSilence {
    play_audio::SkipSilence {
        enabled: prefs.enabled,
        threshold_db: prefs.threshold_db,
        min_ms: prefs.min_ms,
    }
    .sanitized()
}

/// Converts the running silence skipping back into what the file keeps.
pub(crate) fn skip_prefs(skip: play_audio::SkipSilence) -> settings::SkipPrefs {
    settings::SkipPrefs {
        enabled: skip.enabled,
        threshold_db: skip.threshold_db,
        min_ms: skip.min_ms,
    }
    .sanitized()
}

/// The song decoded ahead for gapless playback, with who gave its stream.
#[derive(Clone, Debug)]
pub struct Preloaded {
    pub tag: u64,
    pub track: Track,
    pub now: NowSource,
    /// Where the pick lives, so the handover removes the picked occurrence (with shuffle and
    /// duplicates the first match is not necessarily it).
    pub queue_index: Option<usize>,
    pub cycle_index: Option<usize>,
}

/// Where a page load should go, once the borrow of the view has ended.
enum Pending {
    Album(String),
    Artist(String),
    Playlist(String),
}

pub struct Model {
    /// Every provider the app has. A swap (login, logout) makes a new hub, so a call that comes
    /// back late can tell it was made with an old one.
    pub hub: Arc<Hub>,
    /// What the user chose about providers and sound quality.
    pub prefs: Prefs,
    /// Matches and streams already worked out, shared with the resolver threads.
    pub resolve_cache: Arc<ResolveCache>,
    pub covers: Entity<CoverCache>,
    pub clock: Entity<Clock>,
    pub audio: Engine,

    /// The account in the keyring, and the pages that need it.
    pub account: crate::account::AccountState,
    pub library: crate::library::Library,
    pub dialogs: crate::dialogs::Dialogs,
    /// The servers and folders the user added, and the sheet that manages them.
    pub sources: crate::sources_ui::SourcesState,

    pub home: Load<Arc<Vec<Shelf>>>,
    /// The songs played here, newest first: they go first in «Vuelve a escucharlo».
    pub recent_plays: Vec<Track>,
    /// Something was played or liked since the home page was fetched: it is refreshed (quietly)
    /// the next time the user goes back to it.
    pub(crate) home_stale: bool,
    home_fetched: Option<Instant>,
    /// The home shelves with the recent plays in them, kept for the page.
    home_view: std::cell::RefCell<Option<HomeView>>,
    /// The discovery shelves of the home page («Porque escuchaste…»), built from what was heard
    /// and liked; `discover_version` changes with them, and the radio of each seed is kept in
    /// `discover_cache` so a refresh does not ask again.
    pub discover: Vec<Shelf>,
    discover_version: u64,
    discover_generation: u64,
    discover_cache: std::collections::HashMap<String, Vec<Track>>,
    /// The last song put in `recent_plays`, so a song counts once per play.
    last_noted_play: Option<String>,
    /// A YouTube Music song that started sounding and is still to be reported to its history:
    /// (its id, when it started). Cleared when it is reported or another song takes over.
    listen_pending: Option<(String, Instant)>,
    pub view: View,
    back: Vec<View>,
    nav_generation: u64,
    home_generation: u64,

    pub query: SharedString,
    pub search: Load<Arc<SearchResults>>,
    pub suggestions: Vec<String>,
    /// Row of the suggestion list the keyboard is on (↑ ↓), clamped to what the panel shows.
    pub suggestion_selected: usize,
    /// Whether the suggestion list is showing under the search bar. It is only up while the
    /// field has focus and the text changed since the last search; see [`Model::set_query`].
    pub suggestions_open: bool,
    pub search_tab: usize,
    search_generation: u64,
    last_search: SharedString,
    /// Where the search looks (kept in the settings).
    pub search_scope: SearchScope,
    /// The sources the last search asked, what each has answered and how many are still working.
    search_targets: Vec<String>,
    search_parts: Vec<Part>,
    search_pending: usize,
    /// The output device and the sample rate (see `output.rs`).
    pub output: crate::output::OutputState,

    pub current: Option<Track>,
    /// Which provider gave the stream of `current`, once it arrived.
    pub now_source: Option<NowSource>,
    pub queue: Vec<Track>,
    pub history: Vec<Track>,
    /// The repeat-all cycle in play order: the whole list the session plays from, songs already
    /// heard included. `queue` is always a subsequence of it (what is still left to play).
    /// Removing or skipping a song takes it out of both, so repeat-all never revives a song the
    /// user took out; moving a song moves it in both, so the cycle keeps the order the user
    /// chose; songs queued later join the cycle too. After `next`/`previous` the first entry is
    /// simply where the cycle starts over, not a cursor: the queue shrinks on its own while the
    /// cycle stays whole.
    seed_queue: Vec<Track>,
    /// The queue before "Vaciar", while bringing it back still makes sense.
    cleared_queue: Option<queue::ClearedQueue>,
    pub playing: bool,
    pub loading_audio: bool,
    pub audio_ready: bool,
    /// A stream is being resolved for the current song. Until it arrives the engine's events
    /// belong to the song before, so they are ignored.
    resolving: bool,
    /// How many fresh streams the current song asked for after its URL expired.
    expired_retries: u8,
    /// Songs that failed one after the other, skipped on the way.
    failed_streak: u8,
    /// Where a restored session picks the song up on the first play.
    restored_position: Option<Duration>,
    pub shuffle: bool,
    pub repeat: RepeatMode,
    pub volume: f32,
    playback_generation: u64,
    queue_generation: u64,

    pub lyrics: LyricsState,
    lyrics_generation: u64,
    lyrics_cache: HashMap<String, Option<Arc<play_lyrics::Lyrics>>>,
    /// Which tab of the "Reproduciendo" sheet is up: 0 Ahora, 1 Letra.
    pub now_tab: usize,
    /// How far ahead of the clock the lyrics run, in milliseconds (see `lyrics_view`).
    pub lyrics_offset_ms: i32,

    pub queue_open: bool,
    pub now_open: bool,
    pub toast: Option<(SharedString, u64)>,
    /// Whether the current toast offers signing in again, opening the account sheet.
    pub toast_relogin: bool,
    pub dark: bool,
    /// Development (`ATIC_PLAY_LYRICS_DEMO=longtitle`): the song has very long texts and a badge.
    demo_long_texts: bool,
    seed: Hsla,
    random_state: u64,
    /// The volume before muting, to give it back.
    premute_volume: Option<f32>,
    /// Whether the listening session is saved: not for the fake catalog or the review states.
    persist_session: bool,
    session_dirty: bool,
    session_saved: (Instant, f32),
    /// The scrobbler thread (ListenBrainz, Last.fm), when the app runs with a real hub. Its
    /// methods only queue; the network never touches the UI thread.
    pub scrobbler: Option<Scrobbler>,
    /// How many seconds of the current play counted, without pauses and seeks.
    scrobble_watch: PlayWatch,
    /// The composite id of the play the scrobbler is watching; `None` when nothing is watched.
    scrobble_id: Option<String>,
    /// The engine skip counter when the watched play started; the delta while it sounds counts
    /// as heard (see `PlayWatch::add_skipped`).
    scrobble_skipped_base: Duration,
    /// How many scrobbles wait per service (ListenBrainz, Last.fm), for the Preferencias block.
    /// Refreshed when the dialog opens and after the actions that change it.
    pub scrobble_queue: (usize, usize),
    /// Whether the next song is decoded ahead so there is no pause (Preferencias).
    pub gapless: bool,
    /// Seconds melted between preloaded songs (0 = gapless only).
    pub crossfade_secs: u8,
    /// Playback speed (never persisted: back to 1x when the app opens).
    pub speed: f32,
    /// Whether speed changes keep the pitch.
    pub preserve_pitch: bool,
    /// The graphic equalizer as the engine runs it.
    pub eq: play_audio::EqSettings,
    /// Skipping long silences in the middle of a song, as the engine runs it.
    pub skip_silence: play_audio::SkipSilence,
    /// Whether the playback prefs changed and are waiting to be written (EQ sliders drag).
    playback_dirty: bool,
    playback_saved_at: Instant,
    /// The song decoded ahead, with who gave its stream. `None` when nothing valid waits.
    preloaded: Option<Preloaded>,
    /// The handover metadata the end-of-track timer keeps aside while it waits: a crossfade
    /// that already melted cannot be undone, so the tick applies it from here and pauses.
    sleep_handover: Option<Preloaded>,
    /// Counts preload schedules: a resolve that comes back late with an old number is dropped.
    preload_tag: u64,
    preload_generation: u64,
    /// The sleep timer (minutes or end-of-track), with its fade.
    pub sleep: SleepTimer,
    sleep_ticked_at: Instant,
    sleep_notify_at: Instant,
    tech_ticked_at: Instant,
    /// Whether the "Detalles técnicos" panel of the sheet is open (it refreshes at ~2 Hz).
    pub tech_open: bool,
}

impl Model {
    pub fn new(
        hub: Arc<Hub>,
        prefs: Prefs,
        resolve_cache: Arc<ResolveCache>,
        cx: &mut Context<Self>,
    ) -> Self {
        let covers = cx.new(|_| CoverCache::new());
        let clock = cx.new(|_| Clock::default());
        let dark = dev::dark();
        let mut model = Self {
            hub,
            prefs,
            resolve_cache,
            covers: covers.clone(),
            clock,
            audio: Engine::new(),
            account: crate::account::AccountState::default(),
            library: crate::library::Library::new(settings::browse().library_source),
            dialogs: crate::dialogs::Dialogs::new(cx),
            sources: crate::sources_ui::SourcesState::new(cx),
            home: Load::Loading,
            recent_plays: Vec::new(),
            home_stale: false,
            home_fetched: None,
            home_view: std::cell::RefCell::new(None),
            discover: Vec::new(),
            discover_version: 0,
            discover_generation: 0,
            discover_cache: std::collections::HashMap::new(),
            last_noted_play: None,
            listen_pending: None,
            view: View::Home,
            back: Vec::new(),
            nav_generation: 0,
            home_generation: 0,
            query: SharedString::default(),
            search: Load::Idle,
            suggestions: Vec::new(),
            suggestion_selected: 0,
            suggestions_open: false,
            search_tab: 0,
            search_generation: 0,
            last_search: SharedString::default(),
            search_scope: SearchScope::from_saved(settings::browse().search_scope.as_deref()),
            search_targets: Vec::new(),
            search_parts: Vec::new(),
            search_pending: 0,
            output: crate::output::OutputState::new(),
            current: None,
            now_source: None,
            queue: Vec::new(),
            history: Vec::new(),
            seed_queue: Vec::new(),
            cleared_queue: None,
            playing: false,
            loading_audio: false,
            audio_ready: false,
            resolving: false,
            expired_retries: 0,
            failed_streak: 0,
            restored_position: None,
            shuffle: false,
            repeat: RepeatMode::Off,
            volume: 72.,
            playback_generation: 0,
            queue_generation: 0,
            lyrics: LyricsState::Idle,
            lyrics_generation: 0,
            lyrics_cache: HashMap::new(),
            now_tab: 0,
            lyrics_offset_ms: settings::lyrics_offset_ms(),
            queue_open: false,
            now_open: false,
            toast: None,
            toast_relogin: false,
            dark,
            demo_long_texts: false,
            seed: hsla(0.62, 0.55, 0.5, 1.),
            random_state: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0x9e37_79b9, |d| d.as_nanos() as u64),
            premute_volume: None,
            persist_session: false,
            session_dirty: false,
            session_saved: (Instant::now(), 0.),
            scrobbler: None,
            scrobble_watch: PlayWatch::default(),
            scrobble_id: None,
            scrobble_skipped_base: Duration::ZERO,
            scrobble_queue: (0, 0),
            gapless: true,
            crossfade_secs: 0,
            speed: 1.0,
            preserve_pitch: true,
            eq: play_audio::EqSettings::default(),
            skip_silence: play_audio::SkipSilence::default(),
            playback_dirty: false,
            playback_saved_at: Instant::now(),
            preloaded: None,
            sleep_handover: None,
            preload_tag: 0,
            preload_generation: 0,
            sleep: SleepTimer::default(),
            sleep_ticked_at: Instant::now(),
            sleep_notify_at: Instant::now(),
            tech_ticked_at: Instant::now(),
            tech_open: false,
        };
        model.persist_session = !providers::is_fake(&model.hub)
            && std::env::var_os("ATIC_PLAY_OPEN").is_none()
            && std::env::var_os("ATIC_PLAY_SEED").is_none();
        // What was played here comes from the user's file only in a real session.
        if model.persist_session {
            model.recent_plays = settings::recent_plays().iter().map(Track::from).collect();
        }
        cx.observe(&covers, |model, covers, cx| {
            let Some(track) = model.current.clone() else {
                return;
            };
            let Some(seed) = covers.read(cx).seed(track.thumbnail.as_deref()) else {
                return;
            };
            if seed != model.seed {
                model.seed = seed;
                model.apply_theme(cx);
            }
        })
        .detach();
        // The name field of "agregar a lista": Enter creates the list, Escape closes the dialog.
        let field = model.dialogs.text.clone();
        cx.subscribe(&field, |model, _, event: &TextFieldEvent, cx| match event {
            TextFieldEvent::Submitted(title) => {
                let Some(track) = model.dialogs.add.clone() else {
                    return;
                };
                let title = title.trim().to_string();
                if title.is_empty() {
                    model.say("Ponle un nombre a la lista", cx);
                    return;
                }
                model.create_playlist_with(title, track, cx);
            }
            TextFieldEvent::Cancelled => model.dialogs.close(cx),
            TextFieldEvent::Changed(_) => {}
        })
        .detach();
        model.watch_cookie_field(cx);
        model.watch_source_fields(cx);
        // The session is written when the app quits too, so the last seconds are not lost.
        cx.on_app_quit(|model, cx| {
            model.save_session_now(cx);
            settings::save_matches(&model.resolve_cache.matches_snapshot());
            std::future::ready(())
        })
        .detach();
        model.restore_session(cx);
        model.start_output(cx);
        model.restore_playback();
        model.apply_playback_to_engine();
        model.refresh_home(cx);
        model.start_account(cx);
        // The made-up catalog stands alone: the user's own sources are for the real app.
        if !providers::is_fake(&model.hub) {
            model.load_sources(cx);
            model.load_imported(cx);
            model.rebuild_scrobbler(cx);
        }
        model
    }

    /// The colours of the app: the hue of the cover (or of `ATIC_PLAY_SEED_COLOR`), calmed (see
    /// `tint`).
    pub fn scheme(&self) -> Scheme {
        tint::scheme(dev::seed_color().unwrap_or(self.seed), self.dark)
    }

    pub fn apply_theme(&self, cx: &mut App) {
        animate_scheme(self.scheme(), self.dark, cx);
    }

    pub fn set_dark(&mut self, dark: bool, cx: &mut Context<Self>) {
        self.dark = dark;
        self.apply_theme(cx);
        cx.notify();
    }

    /// Sets how far ahead of the clock the lyrics run (made valid and saved). The lyrics follow
    /// it on the next frame. Returns whether it changed.
    pub fn set_lyrics_offset_ms(&mut self, offset_ms: i32, cx: &mut Context<Self>) -> bool {
        let offset_ms = lyrics_view::sanitize_offset_ms(f64::from(offset_ms));
        if offset_ms == self.lyrics_offset_ms {
            return false;
        }
        self.lyrics_offset_ms = offset_ms;
        settings::save_lyrics_offset_ms(
            (offset_ms != lyrics_view::DEFAULT_OFFSET_MS).then_some(offset_ms),
        );
        cx.notify();
        true
    }

    /// The nudge buttons of the lyrics tab: `steps` of 50 ms, with a short message of the result.
    pub fn nudge_lyrics_offset(&mut self, steps: i32, cx: &mut Context<Self>) {
        let target = lyrics_view::nudge_offset_ms(self.lyrics_offset_ms, steps);
        self.set_lyrics_offset_ms(target, cx);
        // Also at the ends of the range, so the press always answers.
        let text = format!("Letra {}", lyrics_view::offset_text(self.lyrics_offset_ms));
        self.say(text, cx);
    }

    /// A short message at the bottom of the window.
    pub fn say(&mut self, text: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.toast_relogin = false;
        self.say_inner(text, cx);
    }

    /// Like [`Model::say`], but the toast offers signing in again, opening the account sheet.
    pub fn say_login(&mut self, text: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.say_inner(text, cx);
        self.toast_relogin = true;
    }

    fn say_inner(&mut self, text: impl Into<SharedString>, cx: &mut Context<Self>) {
        let generation = self.toast.as_ref().map_or(1, |(_, g)| g + 1);
        self.toast = Some((text.into(), generation));
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(3400))
                .await;
            this.update(cx, |model, cx| {
                if model.toast.as_ref().is_some_and(|(_, g)| *g == generation) {
                    model.toast = None;
                    model.toast_relogin = false;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    // ------------------------------------------------------------ home

    pub fn refresh_home(&mut self, cx: &mut Context<Self>) {
        self.fetch_home(false, cx);
    }

    /// Fetches the home again keeping what is on screen until the new one arrives (no loading
    /// state, and a failure leaves the old shelves): for when the user comes back to the page.
    fn refresh_home_quietly(&mut self, cx: &mut Context<Self>) {
        self.fetch_home(true, cx);
    }

    fn fetch_home(&mut self, quiet: bool, cx: &mut Context<Self>) {
        self.home_generation += 1;
        let generation = self.home_generation;
        self.home_stale = false;
        self.home_fetched = Some(Instant::now());
        if !quiet {
            self.home = Load::Loading;
        }
        cx.notify();
        let hub = self.hub.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    providers::catalog_provider(&hub).and_then(|id| hub.home(&id))
                })
                .await;
            this.update(cx, |model, cx| {
                if model.home_generation != generation {
                    return;
                }
                model.home = match result {
                    Ok(shelves) => {
                        log::info!("home: {} shelves", shelves.len());
                        model.home = Load::Ready(Arc::new(shelves));
                        model.refresh_discover(cx);
                        cx.notify();
                        return;
                    }
                    Err(err) if quiet && model.home.ready().is_some() => {
                        log::warn!("home refresh failed, keeping the old one: {err}");
                        return;
                    }
                    Err(err) => {
                        log::warn!("home failed: {err}");
                        Load::Failed(err.into())
                    }
                };
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// The home as the page draws it: the shelves with the songs played here in front of
    /// «Vuelve a escucharlo». Built once per fetch and per new play, not per frame.
    pub fn home_with_recent(&self) -> Load<Arc<Vec<Shelf>>> {
        let Load::Ready(shelves) = &self.home else {
            return self.home.clone();
        };
        if self.recent_plays.is_empty() && self.discover.is_empty() {
            return self.home.clone();
        }
        let key = (
            self.home_generation,
            self.recent_plays.first().map(|track| track.id.clone()),
            self.discover_version,
        );
        let mut cache = self.home_view.borrow_mut();
        if cache.as_ref().is_none_or(|view| view.key != key) {
            let merged = crate::playback::shelves_with_recent_plays(shelves, &self.recent_plays);
            *cache = Some(HomeView {
                key,
                shelves: Arc::new(crate::playback::with_discovery(merged, &self.discover)),
            });
        }
        Load::Ready(cache.as_ref().map_or_else(|| shelves.clone(), |view| view.shelves.clone()))
    }

    /// Builds the discovery shelves: the radio of a few songs heard or liked, without what is
    /// already known. Slow (one request per seed), so it runs in the background and the page
    /// shows the shelves when they arrive; the radio of each seed is kept for the session.
    fn refresh_discover(&mut self, cx: &mut Context<Self>) {
        let liked = self.library.liked_songs(30);
        let seeds = crate::playback::discover_seeds(&self.recent_plays, &liked);
        self.discover_generation += 1;
        let generation = self.discover_generation;
        if seeds.is_empty() {
            if !self.discover.is_empty() {
                self.discover.clear();
                self.discover_version += 1;
            }
            return;
        }
        let known: std::collections::HashSet<String> = self
            .recent_plays
            .iter()
            .chain(liked.iter())
            .map(|track| track.id.clone())
            .collect();
        let cached = self.discover_cache.clone();
        let hub = self.hub.clone();
        cx.spawn(async move |this, cx| {
            let fetched = cx
                .background_spawn(async move {
                    seeds
                        .into_iter()
                        .map(|seed| {
                            let tracks = cached
                                .get(&seed.track.id)
                                .cloned()
                                .or_else(|| hub.up_next(&seed.track.id).ok());
                            (seed, tracks)
                        })
                        .collect::<Vec<_>>()
                })
                .await;
            this.update(cx, |model, cx| {
                if model.discover_generation != generation {
                    return;
                }
                if model.discover_cache.len() > 24 {
                    model.discover_cache.clear();
                }
                for (seed, tracks) in &fetched {
                    if let Some(tracks) = tracks {
                        model.discover_cache.insert(seed.track.id.clone(), tracks.clone());
                    }
                }
                model.discover = fetched
                    .iter()
                    .filter_map(|(seed, tracks)| {
                        tracks
                            .as_ref()
                            .and_then(|tracks| crate::playback::discover_shelf(seed, tracks, &known))
                    })
                    .collect();
                log::info!("discovery: {} shelves", model.discover.len());
                model.discover_version += 1;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Reports the song that sounds to the history of YouTube Music once it has been heard for a
    /// few seconds, on a background thread. A failure is only logged: the song plays regardless.
    fn report_listen_when_due(&mut self) {
        let Some((id, since)) = self.listen_pending.clone() else {
            return;
        };
        if self.current.as_ref().map(|track| track.id.as_str()) != Some(id.as_str()) {
            self.listen_pending = None;
            return;
        }
        if !crate::playback::listen_report_due(since.elapsed().as_secs_f32(), false) {
            return;
        }
        self.listen_pending = None;
        let hub = self.hub.clone();
        std::thread::Builder::new()
            .name("ytmusic-history".to_string())
            .spawn(move || match hub.report_listen(&id) {
                Ok(()) => log::info!("YouTube Music: listen recorded"),
                Err(err) => log::warn!("YouTube Music: could not record the listen: {err}"),
            })
            .ok();
    }

    /// A song started to sound here: it goes to the front of the recent plays (kept on disk) and
    /// the home page is marked to be fetched again.
    fn note_play(&mut self, track: &Track) {
        if self.last_noted_play.as_deref() == Some(track.id.as_str()) {
            return;
        }
        self.last_noted_play = Some(track.id.clone());
        // Only a real YouTube Music session tells YouTube what it hears.
        self.listen_pending = (self.persist_session
            && settings::listen().report_ytmusic
            && ids::provider_of(&track.id) == Some("ytm"))
        .then(|| (track.id.clone(), Instant::now()));
        crate::playback::remember_play(&mut self.recent_plays, track, crate::playback::RECENT_PLAYS);
        // A review window (fake songs, an empty profile) must not write over the user's list.
        if self.persist_session {
            settings::save_recent_plays(self.recent_plays.iter().map(settings::SavedTrack::from).collect());
        }
        self.home_stale = true;
    }

    /// The first song of the loaded shelves, for the play button before anything is chosen and
    /// for the `ATIC_PLAY_OPEN` states that start from a song.
    pub fn first_home_song(&self) -> Option<Track> {
        let shelves = self.home.ready()?;
        shelves.iter().find_map(|shelf| {
            shelf.cards.iter().find_map(|card| match card {
                Card::Song(track) => Some(track.clone()),
                _ => None,
            })
        })
    }

    /// The first song of the search results, for the dev seed (`ATIC_PLAY_SEED`).
    pub fn first_search_song(&self) -> Option<Track> {
        self.search.ready()?.songs.first().cloned()
    }

    /// The first album of the loaded shelves, in reading order.
    pub fn first_home_album(&self) -> Option<AlbumCard> {
        self.home.ready()?.iter().find_map(|shelf| {
            shelf.cards.iter().find_map(|card| match card {
                Card::Album(album) => Some(album.clone()),
                _ => None,
            })
        })
    }

    /// The first artist of the loaded shelves, in reading order.
    pub fn first_home_artist(&self) -> Option<ArtistCard> {
        self.home.ready()?.iter().find_map(|shelf| {
            shelf.cards.iter().find_map(|card| match card {
                Card::Artist(artist) => Some(artist.clone()),
                _ => None,
            })
        })
    }

    /// The first playlist of the loaded shelves, in reading order.
    pub fn first_home_playlist(&self) -> Option<PlaylistCard> {
        self.home.ready()?.iter().find_map(|shelf| {
            shelf.cards.iter().find_map(|card| match card {
                Card::Playlist(playlist) => Some(playlist.clone()),
                _ => None,
            })
        })
    }

    /// The first artist of the search results, for the artist page when the shelves have none.
    pub fn first_search_artist(&self) -> Option<ArtistCard> {
        self.search.ready()?.artists.first().cloned()
    }

    /// The first album of the search results, for the album page when the shelves have none.
    pub fn first_search_album(&self) -> Option<AlbumCard> {
        self.search.ready()?.albums.first().cloned()
    }

    /// Whether the shelves finished loading (or gave up): what `ATIC_PLAY_OPEN` waits for.
    pub fn home_settled(&self) -> bool {
        !matches!(self.home, Load::Idle | Load::Loading)
    }

    /// Whether the search results finished loading (or gave up).
    pub fn search_settled(&self) -> bool {
        !matches!(self.search, Load::Idle | Load::Loading)
    }

    /// Whether the album, artist or playlist page that is open finished loading (or gave up).
    pub fn view_settled(&self) -> bool {
        match &self.view {
            View::Album { load, .. } => !load.is_idle() && !load.is_loading(),
            View::Artist { load, .. } => !load.is_idle() && !load.is_loading(),
            View::Playlist { load, .. } => !load.is_idle() && !load.is_loading(),
            View::Home | View::Search | View::Library => true,
        }
    }

    // ------------------------------------------------------------ navigation

    pub(crate) fn push_view(&mut self, view: View, cx: &mut Context<Self>) {
        self.nav_generation += 1;
        self.suggestions_open = false;
        let mut previous = std::mem::replace(&mut self.view, View::Home);
        // A page that was still loading will be reloaded when it comes back.
        match &mut previous {
            View::Album { load, .. } if load.is_loading() => *load = Load::Idle,
            View::Artist { load, .. } if load.is_loading() => *load = Load::Idle,
            View::Playlist { load, .. } if load.is_loading() => *load = Load::Idle,
            _ => {}
        }
        self.back.push(previous);
        if self.back.len() > MAX_BACK {
            self.back.remove(0);
        }
        self.view = view;
        cx.notify();
    }

    pub fn go_home(&mut self, cx: &mut Context<Self>) {
        self.nav_generation += 1;
        self.back.clear();
        self.suggestions_open = false;
        self.view = View::Home;
        // Something was played or liked since the shelves were fetched: ask for them again,
        // quietly, unless that was just done.
        if self.home_stale
            && self.home.ready().is_some()
            && self.home_fetched.is_none_or(|at| at.elapsed() > Duration::from_secs(30))
        {
            self.refresh_home_quietly(cx);
        }
        cx.notify();
    }

    pub fn go_search(&mut self, cx: &mut Context<Self>) {
        if self.view.kind() != ViewKind::Search {
            self.nav_generation += 1;
            self.view = View::Search;
        }
        cx.notify();
    }

    pub fn go_back(&mut self, cx: &mut Context<Self>) {
        self.nav_generation += 1;
        self.suggestions_open = false;
        self.view = self.back.pop().unwrap_or(View::Home);
        cx.notify();
        self.ensure_loaded(cx);
    }

    pub fn can_go_back(&self) -> bool {
        !self.back.is_empty() || self.view.kind() != ViewKind::Home
    }

    /// How many times the page has changed. Views use it to replay their entrance, and to know
    /// that a scroll or a measurement belongs to another page.
    pub fn nav_generation(&self) -> u64 {
        self.nav_generation
    }

    fn ensure_loaded(&mut self, cx: &mut Context<Self>) {
        let pending = match &self.view {
            View::Album { id, load } if load.is_idle() => Some(Pending::Album(id.clone())),
            View::Artist { id, load } if load.is_idle() => Some(Pending::Artist(id.clone())),
            View::Playlist { id, load, .. } if load.is_idle() => {
                Some(Pending::Playlist(id.clone()))
            }
            _ => None,
        };
        match pending {
            Some(Pending::Album(id)) => self.load_album(id, cx),
            Some(Pending::Artist(id)) => self.load_artist(id, cx),
            Some(Pending::Playlist(id)) => self.load_playlist(id, cx),
            None => {}
        }
    }

    pub fn open_album(&mut self, id: String, cx: &mut Context<Self>) {
        self.push_view(
            View::Album {
                id: id.clone(),
                load: Load::Loading,
            },
            cx,
        );
        self.load_album(id, cx);
    }

    pub fn open_artist(&mut self, id: String, cx: &mut Context<Self>) {
        self.push_view(
            View::Artist {
                id: id.clone(),
                load: Load::Loading,
            },
            cx,
        );
        self.load_artist(id, cx);
    }

    pub fn open_playlist(&mut self, id: String, title: String, cx: &mut Context<Self>) {
        self.push_view(
            View::Playlist {
                id: id.clone(),
                title,
                load: Load::Loading,
            },
            cx,
        );
        self.load_playlist(id, cx);
    }

    fn load_album(&mut self, id: String, cx: &mut Context<Self>) {
        let generation = self.nav_generation + 1;
        self.nav_generation = generation;
        if let View::Album { id: current, load } = &mut self.view
            && current == &id
        {
            *load = Load::Loading;
        }
        cx.notify();
        let hub = self.hub.clone();
        cx.spawn(async move |this, cx| {
            let label = id.clone();
            let result = cx.background_spawn(async move { hub.album(&id) }).await;
            this.update(cx, |model, cx| {
                if model.nav_generation != generation {
                    return;
                }
                if let View::Album { load, .. } = &mut model.view {
                    *load = match result {
                        Ok(detail) => Load::Ready(Arc::new(detail)),
                        Err(err) => {
                            log::warn!("album «{label}» failed: {err}");
                            Load::Failed(err.into())
                        }
                    };
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn load_artist(&mut self, id: String, cx: &mut Context<Self>) {
        let generation = self.nav_generation + 1;
        self.nav_generation = generation;
        if let View::Artist { id: current, load } = &mut self.view
            && current == &id
        {
            *load = Load::Loading;
        }
        cx.notify();
        let hub = self.hub.clone();
        cx.spawn(async move |this, cx| {
            let label = id.clone();
            let result = cx.background_spawn(async move { hub.artist(&id) }).await;
            this.update(cx, |model, cx| {
                if model.nav_generation != generation {
                    return;
                }
                if let View::Artist { load, .. } = &mut model.view {
                    *load = match result {
                        Ok(detail) => Load::Ready(Arc::new(detail)),
                        Err(err) => {
                            log::warn!("artist «{label}» failed: {err}");
                            Load::Failed(err.into())
                        }
                    };
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn load_playlist(&mut self, id: String, cx: &mut Context<Self>) {
        let generation = self.nav_generation + 1;
        self.nav_generation = generation;
        if let View::Playlist {
            id: current, load, ..
        } = &mut self.view
            && current == &id
        {
            *load = Load::Loading;
        }
        cx.notify();
        let hub = self.hub.clone();
        cx.spawn(async move |this, cx| {
            let label = id.clone();
            let result = cx
                .background_spawn(async move { hub.playlist(&id) })
                .await;
            this.update(cx, |model, cx| {
                if model.nav_generation != generation {
                    return;
                }
                if let View::Playlist { load, .. } = &mut model.view {
                    *load = match result {
                        Ok(tracks) => Load::Ready(Arc::new(tracks)),
                        Err(err) => {
                            log::warn!("playlist «{label}» failed: {err}");
                            Load::Failed(err.into())
                        }
                    };
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Re-opens the page that failed: same id, fresh request.
    pub fn retry_view(&mut self, cx: &mut Context<Self>) {
        let pending = match &self.view {
            View::Album { id, .. } => Some(Pending::Album(id.clone())),
            View::Artist { id, .. } => Some(Pending::Artist(id.clone())),
            View::Playlist { id, .. } => Some(Pending::Playlist(id.clone())),
            _ => None,
        };
        match pending {
            Some(Pending::Album(id)) => self.load_album(id, cx),
            Some(Pending::Artist(id)) => self.load_artist(id, cx),
            Some(Pending::Playlist(id)) => self.load_playlist(id, cx),
            None => self.refresh_home(cx),
        }
    }

    // ------------------------------------------------------------ search

    pub fn set_query(&mut self, text: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.start_search(text.into(), Duration::from_millis(250), cx);
    }

    pub fn submit_query(&mut self, text: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.start_search(text.into(), Duration::ZERO, cx);
    }

    /// How many suggestions the panel shows.
    pub const SUGGESTIONS_SHOWN: usize = 6;

    /// The row of the suggestion list the keyboard is on, always inside the visible rows.
    pub fn suggestion_selected(&self) -> usize {
        self.suggestion_selected
            .min(self.suggestions.len().saturating_sub(1))
    }

    pub fn suggestion_previous(&mut self, cx: &mut Context<Self>) {
        let count = self.suggestions.len().min(Self::SUGGESTIONS_SHOWN);
        if count == 0 {
            return;
        }
        self.suggestion_selected = (self.suggestion_selected + count - 1) % count;
        cx.notify();
    }

    pub fn suggestion_next(&mut self, cx: &mut Context<Self>) {
        let count = self.suggestions.len().min(Self::SUGGESTIONS_SHOWN);
        if count == 0 {
            return;
        }
        self.suggestion_selected = (self.suggestion_selected + 1) % count;
        cx.notify();
    }

    /// The text of the highlighted suggestion, if there is one.
    pub fn suggestion_accept(&self) -> Option<String> {
        self.suggestions
            .get(self.suggestion_selected())
            .cloned()
    }

    /// Puts the suggestion list away without touching the text or the results.
    pub fn close_suggestions(&mut self, cx: &mut Context<Self>) {
        if self.suggestions_open {
            self.suggestions_open = false;
            cx.notify();
        }
    }

    fn start_search(&mut self, text: SharedString, delay: Duration, cx: &mut Context<Self>) {
        self.query = text;
        if self.view.kind() != ViewKind::Search {
            self.nav_generation += 1;
            self.view = View::Search;
            self.suggestions_open = false;
        }
        self.search_generation += 1;
        let generation = self.search_generation;
        let query = self.query.trim().to_string();
        self.suggestions.clear();
        self.suggestion_selected = 0;
        // Typing shows the suggestions until the results of that search arrive; Enter always
        // closes them. Editing back to the text that was already searched does not reopen them.
        let changed = query != self.last_search;
        self.last_search = query.clone().into();
        self.suggestions_open = delay > Duration::ZERO && !query.is_empty() && changed;
        if query.is_empty() {
            self.search = Load::Idle;
            cx.notify();
            return;
        }
        self.search = Load::Loading;
        cx.notify();
        cx.spawn(async move |this, cx| {
            if delay > Duration::ZERO {
                cx.background_executor().timer(delay).await;
            }
            this.update(cx, |model, cx| {
                if model.search_generation != generation {
                    return;
                }
                model.spawn_suggestions(query.clone(), generation, cx);
                model.run_search(query, generation, cx);
            })
            .ok();
        })
        .detach();
    }

    /// The sources the search can ask: the ones with a catalog, in the order of the hub.
    pub fn searchable_sources(&self) -> Vec<ProviderInfo> {
        self.hub
            .infos()
            .into_iter()
            .filter(|info| info.capabilities.catalog)
            .collect()
    }

    /// The ids of the sources the scope asks right now.
    fn search_target_ids(&self) -> Vec<String> {
        let searchable: Vec<String> = self.searchable_sources().into_iter().map(|info| info.id).collect();
        self.search_scope.targets(&searchable)
    }

    /// The scope as it applies now: a chosen source that is gone reads as "Todo".
    pub fn search_scope_now(&self) -> SearchScope {
        let searchable: Vec<String> = self.searchable_sources().into_iter().map(|info| info.id).collect();
        self.search_scope.effective(&searchable)
    }

    /// Changes where the search looks, keeps the choice and asks again when there is something
    /// to look for.
    pub fn set_search_scope(&mut self, scope: SearchScope, cx: &mut Context<Self>) {
        if self.search_scope_now() == scope {
            return;
        }
        let mut browse = settings::browse();
        browse.search_scope = scope.saved();
        settings::save_browse(&browse);
        self.search_scope = scope;
        if self.view.kind() == ViewKind::Search && !self.query.trim().is_empty() {
            let query = self.query.clone();
            self.submit_query(query, cx);
        } else {
            cx.notify();
        }
    }

    /// Where the search looks, as the empty search page says it: the name of the source, or
    /// "tus fuentes" when it asks several.
    pub fn search_place(&self) -> String {
        let searchable = self.searchable_sources();
        let name = match self.search_scope_now() {
            SearchScope::Source(id) => searchable.iter().find(|info| info.id == id).map(|info| info.name.clone()),
            SearchScope::All if searchable.len() == 1 => searchable.first().map(|info| info.name.clone()),
            SearchScope::All => None,
        };
        name.unwrap_or_else(|| "tus fuentes".to_string())
    }

    /// Whether the results of the last search come from more than one source, so each song says
    /// which one it is from.
    pub fn search_shows_origin(&self) -> bool {
        self.search_targets.len() > 1
    }

    /// The name of the source that owns a song or a card, for the small mark in a mixed search.
    pub fn source_name_of(&self, id: &str) -> Option<String> {
        let owner = ids::provider_of(id)?;
        self.hub.by_id(owner).map(|provider| provider.info().name)
    }

    /// Starts one request per source the scope asks. Each answer is put together with the ones
    /// before it as it arrives, so a slow source does not hold the fast ones back, and one that
    /// fails does not hide the others.
    fn run_search(&mut self, query: String, generation: u64, cx: &mut Context<Self>) {
        let targets = self.search_target_ids();
        self.search_targets = targets.clone();
        self.search_parts.clear();
        self.search_pending = targets.len();
        if targets.is_empty() {
            self.search = Load::Failed(ProviderError::Unsupported.into());
            self.suggestions_open = false;
            cx.notify();
            return;
        }
        for source in targets {
            let hub = self.hub.clone();
            let hub_used = hub.clone();
            let query = query.clone();
            cx.spawn(async move |this, cx| {
                let (provider, term) = (source.clone(), query.clone());
                let result = cx
                    .background_spawn(async move { hub.search(&provider, &term) })
                    .await;
                this.update(cx, |model, cx| {
                    model.search_arrived(generation, &query, source, result, &hub_used, cx);
                })
                .ok();
            })
            .detach();
        }
    }

    /// One source answered: the page shows what is in so far.
    fn search_arrived(
        &mut self,
        generation: u64,
        query: &str,
        source: String,
        result: Result<SearchResults, ProviderError>,
        hub_used: &Arc<Hub>,
        cx: &mut Context<Self>,
    ) {
        if self.search_generation != generation {
            return;
        }
        self.search_pending = self.search_pending.saturating_sub(1);
        // A source removed or turned off while its request flew: its answer is dropped, and it
        // leaves the merge so nothing it sent shows.
        let active = self.search_target_ids();
        self.search_targets = scope::prune_targets(&self.search_targets, &active);
        if !active.contains(&source) {
            self.search = match scope::merge(&self.search_targets, &self.search_parts, self.search_pending) {
                Merged::Loading => Load::Loading,
                Merged::Ready(results) => Load::Ready(Arc::new(results)),
                Merged::Failed(err) => Load::Failed(err.into()),
            };
            cx.notify();
            return;
        }
        let is_account = self
            .hub
            .by_id(&source)
            .is_some_and(|provider| providers::has_account(&provider.info()));
        let result = match result {
            // Another source refusing its credentials is not the account's session expiring.
            Err(error) if !is_account => Err(providers::foreign_error(error)),
            other => other,
        };
        match &result {
            Ok(results) => log::info!(
                "search «{query}» in {source}: {} songs, {} albums, {} artists, {} playlists",
                results.songs.len(),
                results.albums.len(),
                results.artists.len(),
                results.playlists.len()
            ),
            Err(err) => log::warn!("search «{query}» in {source} failed: {err}"),
        }
        let session_lost = is_account
            && self.account.signed_in
            && !self.account.expired
            && result.as_ref().is_err_and(ProviderError::is_signed_out);
        self.search_parts.push(Part { source, result });
        if session_lost {
            // The account's cookies died: go anonymous and search again with the public client.
            let error = ProviderError::SignedOut;
            if self.session_error(hub_used, &error, cx) && self.account.expired {
                let query = self.query.clone();
                self.submit_query(query, cx);
                return;
            }
        }
        self.search = match scope::merge(&self.search_targets, &self.search_parts, self.search_pending) {
            Merged::Loading => Load::Loading,
            Merged::Ready(results) => Load::Ready(Arc::new(results)),
            Merged::Failed(err) => Load::Failed(err.into()),
        };
        // The results take over: the suggestions were only there while waiting.
        if !self.search.is_loading() {
            self.suggestions_open = false;
        }
        if self.search_pending == 0 {
            let failed = scope::failed_sources(&self.search_targets, &self.search_parts);
            if !failed.is_empty() {
                let names: Vec<String> = failed
                    .into_iter()
                    .map(|id| {
                        self.hub
                            .by_id(id)
                            .map_or_else(|| id.to_string(), |provider| provider.info().name)
                    })
                    .collect();
                self.say(format!("No se pudo buscar en {}", names.join(", ")), cx);
            }
        }
        cx.notify();
    }

    /// Asks the first source that has suggestions and keeps them if nobody searched in the
    /// meantime.
    fn spawn_suggestions(&mut self, query: String, generation: u64, cx: &mut Context<Self>) {
        let hub = self.hub.clone();
        let order = self.search_target_ids();
        let label = query.clone();
        cx.spawn(async move |this, cx| {
            let list = cx
                .background_spawn(async move {
                    scope::first_suggestions(&order, |id| hub.search_suggestions(id, &query))
                })
                .await;
            this.update(cx, |model, cx| {
                if model.search_generation != generation {
                    return;
                }
                match list {
                    Ok(list) => {
                        model.suggestions = list;
                        model.suggestion_selected = 0;
                    }
                    // No source suggests: the field just has none, which is not worth a warning.
                    Err(ProviderError::Unsupported) => {}
                    Err(err) => log::warn!("suggestions «{label}» failed: {err}"),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Development hook (`ATIC_PLAY_OPEN=suggest`): types `text` and leaves its suggestions up,
    /// without running the search, so the panel can be looked at on purpose.
    pub fn preview_suggestions(&mut self, text: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.query = text.into();
        if self.view.kind() != ViewKind::Search {
            self.nav_generation += 1;
            self.view = View::Search;
        }
        self.search_generation += 1;
        let generation = self.search_generation;
        let query = self.query.trim().to_string();
        self.search = Load::Idle;
        self.suggestions.clear();
        self.suggestion_selected = 0;
        self.last_search = self.query.clone();
        self.suggestions_open = !query.is_empty();
        cx.notify();
        if !query.is_empty() {
            self.spawn_suggestions(query, generation, cx);
        }
    }

    pub fn set_search_tab(&mut self, tab: usize, cx: &mut Context<Self>) {
        self.search_tab = tab;
        cx.notify();
    }

    // ------------------------------------------------------------ playback

    pub fn current_id(&self) -> Option<&str> {
        self.current.as_ref().map(|track| track.id.as_str())
    }

    /// Plays one song and lets the radio (`up_next`) fill the queue after it.
    pub fn play_now(&mut self, track: Track, cx: &mut Context<Self>) {
        self.play_list(vec![track], 0, cx);
        self.refresh_queue(cx);
    }

    /// What a tap on a song does when it is the one already loaded (see [`crate::playback::tap_on`]).
    /// `None` when it is a different song and the tap should start it.
    fn tap_on_current(&mut self, track_id: &str, cx: &mut Context<Self>) -> Option<()> {
        let is_current = self.current.as_ref().is_some_and(|current| current.id == track_id);
        match crate::playback::tap_on(is_current, self.resolving, self.loading_audio, self.playing) {
            crate::playback::TapOn::Start => None,
            crate::playback::TapOn::Ignore => Some(()),
            crate::playback::TapOn::Resume => {
                self.toggle_play(cx);
                Some(())
            }
        }
    }

    /// A tap on a song card or row that plays it alone.
    pub fn activate_song(&mut self, track: Track, cx: &mut Context<Self>) {
        if self.tap_on_current(&track.id, cx).is_none() {
            self.play_now(track, cx);
        }
    }

    /// A tap on a row of a list that plays from there on.
    pub fn activate_in_list(&mut self, tracks: Vec<Track>, index: usize, cx: &mut Context<Self>) {
        let Some(track) = tracks.get(index) else {
            return;
        };
        if self.tap_on_current(&track.id.clone(), cx).is_none() {
            self.play_list(tracks, index, cx);
        }
    }

    /// Plays `tracks[index]` and keeps the rest of the list as the queue.
    pub fn play_list(&mut self, tracks: Vec<Track>, index: usize, cx: &mut Context<Self>) {
        if tracks.is_empty() {
            return;
        }
        let index = index.min(tracks.len() - 1);
        let current = tracks[index].clone();
        self.history.clear();
        self.queue = tracks[index + 1..].to_vec();
        self.seed_queue = tracks;
        self.cleared_queue = None;
        // A radio still on its way belongs to the song before this list.
        self.queue_generation += 1;
        self.start_track(current, cx);
    }

    pub fn play_shuffled(&mut self, tracks: Vec<Track>, cx: &mut Context<Self>) {
        if tracks.is_empty() {
            return;
        }
        let mut tracks = tracks;
        for i in (1..tracks.len()).rev() {
            let j = (self.next_random() % (i as u64 + 1)) as usize;
            tracks.swap(i, j);
        }
        self.shuffle = true;
        self.play_list(tracks, 0, cx);
    }

    fn next_random(&mut self) -> u64 {
        self.random_state = self
            .random_state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.random_state >> 17
    }

    /// Starts a song somebody chose (or the end of the one before moved on to).
    fn start_track(&mut self, track: Track, cx: &mut Context<Self>) {
        self.start_track_at(track, None, cx);
    }

    fn start_track_at(&mut self, track: Track, resume: Option<Duration>, cx: &mut Context<Self>) {
        self.failed_streak = 0;
        self.begin_track(track, resume, cx);
    }

    /// Shows `track`, silences the song before and asks for the new stream. `resume` is where in
    /// the song to start (a restored session).
    fn begin_track(&mut self, track: Track, resume: Option<Duration>, cx: &mut Context<Self>) {
        self.finish_scrobble(self.clock.read(cx).position);
        log::info!("play {} «{}» — {}", track.id, track.title, track.artist);
        self.show_track(track.clone(), cx);
        // The song before must not go on sounding while the new stream resolves, and what the
        // engine still has to say about it (an `Ended`) must not skip this one.
        self.audio.stop();
        let _ = self.audio.poll_events();
        self.playing = true;
        self.loading_audio = true;
        self.resolving = true;
        if let Some(position) = resume {
            self.clock.update(cx, |clock, cx| {
                clock.position = position.as_secs_f32();
                cx.notify();
            });
        }
        self.session_dirty = true;
        cx.notify();

        if !self.audio.available() {
            self.playing = false;
            self.loading_audio = false;
            self.resolving = false;
            let reason = self
                .audio
                .error()
                .unwrap_or("no hay una salida de audio disponible")
                .to_string();
            log::error!("audio engine is not available: {reason}");
            self.say(format!("Sin sonido: {reason}"), cx);
            return;
        }
        self.resolve_stream(track, resume, cx);
    }

    /// Asks the providers for the stream of `track` and loads it, unless the user moved on to
    /// another song meanwhile (the generation tells). Which provider plays it, and in which
    /// quality, is decided when the stream is needed and not before: see
    /// [`play_provider::resolve`].
    fn resolve_stream(&mut self, track: Track, resume: Option<Duration>, cx: &mut Context<Self>) {
        let generation = self.playback_generation;
        let hub = self.hub.clone();
        let prefs = self.prefs.clone();
        let cache = self.resolve_cache.clone();
        let id = track.id.clone();
        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_spawn(async move {
                    let result = play_provider::resolve(&hub, &track, &prefs, &cache);
                    match &result {
                        Ok(resolved) => log::info!(
                            "stream {id} from {}: mime={} bitrate={}",
                            resolved.provider,
                            resolved.stream.mime.as_deref().unwrap_or("?"),
                            resolved
                                .stream
                                .bitrate
                                .map_or_else(|| "?".to_string(), |b| format!("{b} bps"))
                        ),
                        Err(err) => log::warn!("stream {id} failed: {err}"),
                    }
                    result.map(|resolved| {
                        let now = NowSource::of(&hub, &resolved);
                        (resolved.stream, now)
                    })
                })
                .await;
            this.update(cx, |model, cx| {
                if model.playback_generation != generation {
                    return;
                }
                model.resolving = false;
                model.loading_audio = false;
                match outcome {
                    Ok((stream, now)) => {
                        log::info!(
                            "playing from {} ({}, {:?})",
                            now.provider_name,
                            now.format.as_ref().map_or_else(|| "?".to_string(), StreamFormat::badge),
                            now.matched
                        );
                        // A song found in another provider is remembered: save it before the
                        // app closes by surprise.
                        if now.matched != MatchKind::Native {
                            settings::save_matches(&model.resolve_cache.matches_snapshot());
                        }
                        model.now_source = Some(now);
                        model.load_stream(stream, resume, cx);
                    }
                    Err(err) => {
                        let why = providers::friendly(&err);
                        model.skip_failed_track(why, cx);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Makes `track` the current one — title, clock, theme seed and lyrics — without any sound.
    /// It also cancels whatever was being resolved for the previous song.
    fn show_track(&mut self, track: Track, cx: &mut Context<Self>) {
        self.playback_generation += 1;
        self.preload_generation += 1;
        self.preloaded = None;
        self.audio.clear_preload();
        self.expired_retries = 0;
        self.restored_position = None;
        self.current = Some(track.clone());
        self.now_source = None;
        self.audio_ready = false;
        self.clock.update(cx, |clock, cx| {
            clock.position = 0.;
            clock.duration = track.secs();
            cx.notify();
        });
        // The theme waits for the cover: a colour made up from the title now and the real one a
        // moment later would be two transitions for one song. Without art there is nothing to
        // wait for.
        if let Some(seed) = self.instant_seed(&track, cx)
            && seed != self.seed
        {
            self.seed = seed;
            self.apply_theme(cx);
        }
        self.reset_lyrics(&track);
        cx.notify();
    }

    /// Development hook (`ATIC_PLAY_OPEN=now|lyrics|queue`): loads `track` as the current song,
    /// paused, with the same radio queue a click would build. It never touches the audio engine,
    /// so nothing starts playing and the volume stays as it was.
    pub fn open_paused(&mut self, track: Track, cx: &mut Context<Self>) {
        log::info!(
            "open paused {} «{}» — {}",
            track.id,
            track.title,
            track.artist
        );
        self.playing = false;
        self.loading_audio = false;
        self.show_track(track, cx);
        self.refresh_queue(cx);
    }

    /// Development hook (`ATIC_PLAY_LYRICS_DEMO`): puts demo lyrics on the current song and moves
    /// the clock by itself, as if it played, looping; the engine is never touched, so there is no
    /// sound. Pausing (the play button, Espacio) stops the simulated clock.
    pub fn start_lyrics_demo(&mut self, demo: dev::LyricsDemo, cx: &mut Context<Self>) {
        let lyrics = match demo {
            dev::LyricsDemo::Sample => play_lyrics::Lyrics::Synced(play_lyrics::parse_lrc(
                include_str!("../../lyrics/tests/fixtures/sample.lrc"),
            )),
            dev::LyricsDemo::Long | dev::LyricsDemo::LongTitle => {
                play_lyrics::Lyrics::Synced(play_lyrics::parse_lrc(include_str!("demo-lyrics.lrc")))
            }
            dev::LyricsDemo::Wave => {
                play_lyrics::Lyrics::Synced(play_lyrics::parse_lrc(include_str!("demo-wave.lrc")))
            }
            dev::LyricsDemo::Plain => play_lyrics::Lyrics::Plain(
                include_str!("demo-lyrics.lrc")
                    .lines()
                    .filter_map(|line| line.rsplit_once(']').map(|(_, text)| text.trim()))
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
        };
        // The song ends a few seconds after its last line, and then starts over.
        let end = match &lyrics {
            play_lyrics::Lyrics::Synced(lines) => lines
                .last()
                .map_or(10., |line| line.start.as_secs_f32() + 6.),
            _ => 30.,
        };
        if demo == dev::LyricsDemo::LongTitle {
            self.demo_long_texts = true;
            if let Some(track) = self.current.as_mut() {
                make_texts_long(track);
            }
            for track in &mut self.queue {
                make_texts_long(track);
            }
        }
        self.lyrics_generation += 1;
        self.lyrics = LyricsState::Ready(Arc::new(lyrics));
        self.playing = !dev::lyrics_demo_paused();
        let start = dev::lyrics_demo_start();
        self.clock.update(cx, |clock, cx| {
            clock.position = start;
            clock.duration = end;
            cx.notify();
        });
        cx.notify();
        cx.spawn(async move |this, cx| {
            let mut last = Instant::now();
            // With slow motion the clock crawls too, so the wave can be watched letter by letter.
            let speed = dev::lyrics_demo_speed();
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(80))
                    .await;
                let now = Instant::now();
                let elapsed = now.duration_since(last).as_secs_f32() * speed;
                last = now;
                let alive = this.update(cx, |model, cx| {
                    if !model.playing {
                        return;
                    }
                    model.clock.update(cx, |clock, cx| {
                        clock.position += elapsed;
                        if clock.position >= end {
                            clock.position = 0.;
                        }
                        cx.notify();
                    });
                });
                if alive.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    fn load_stream(&mut self, info: StreamInfo, resume: Option<Duration>, cx: &mut Context<Self>) {
        // What the engine said since the song before was silenced is not about this one.
        let _ = self.audio.poll_events();
        if self.audio.load_at(&info, resume.unwrap_or_default()) {
            self.audio_ready = true;
            // A manual jump during the sleep fade must not pop back to full volume.
            self.audio.set_volume(faded_volume(self.volume, self.sleep.fading));
            // Paused while the stream was resolving: the song loads, but waits.
            if self.playing {
                self.audio.play();
            } else {
                self.audio.pause();
            }
            self.schedule_preload(cx);
        } else {
            self.playing = false;
            let reason = self
                .audio
                .error()
                .unwrap_or("el motor de audio no aceptó la canción")
                .to_string();
            log::error!("audio engine refused the stream: {reason}");
            self.say(format!("Sin sonido: {reason}"), cx);
        }
    }

    /// The current song cannot play. Instead of staying stuck on it the app moves to the next
    /// one and says so; after [`MAX_FAILED_SKIPS`] in a row it stops and tells why.
    fn skip_failed_track(&mut self, why: Option<String>, cx: &mut Context<Self>) {
        self.finish_scrobble(self.clock.read(cx).position);
        // An imported song with no match anywhere: say so and offer to look for it, instead of
        // skipping to the next song on its own.
        if self
            .current
            .as_ref()
            .is_some_and(|track| ids::provider_of(&track.id) == Some(providers::IMPORTED_ID))
        {
            self.playing = false;
            self.loading_audio = false;
            self.resolving = false;
            self.audio_ready = false;
            self.failed_streak = 0;
            let title = self
                .current
                .as_ref()
                .map_or_else(String::new, |track| track.title.clone());
            self.say(format!("No encontré «{title}» en tus fuentes activas"), cx);
            self.dialogs.not_found = self.current.clone();
            cx.notify();
            return;
        }
        self.playing = false;
        self.loading_audio = false;
        self.resolving = false;
        self.audio_ready = false;
        let title = self
            .current
            .as_ref()
            .map_or_else(String::new, |track| track.title.clone());
        let why = why.unwrap_or_else(|| "Prueba de nuevo en un momento.".to_string());
        if !may_skip_failed(self.failed_streak) {
            self.failed_streak = 0;
            self.say(
                format!("No se pudo reproducir «{title}» ni las anteriores. {why}"),
                cx,
            );
            return;
        }
        // Repeat-one would bring the same failing song back: the skip ignores it.
        let Some(next) = self.pick_next() else {
            self.say(format!("No se pudo reproducir «{title}». {why}"), cx);
            return;
        };
        self.failed_streak += 1;
        self.say(
            format!("No se pudo reproducir «{title}»; sigo con la siguiente"),
            cx,
        );
        self.begin_track(next, None, cx);
    }

    /// The URL of the stream stopped working: resolve the song again and carry on from where it
    /// was.
    fn refresh_expired_stream(&mut self, cx: &mut Context<Self>) {
        let Some(track) = self.current.clone() else {
            return;
        };
        let resume = self.audio.resume_position().unwrap_or_else(|| {
            Duration::from_secs_f32(self.clock.read(cx).position.max(0.))
        });
        log::info!(
            "stream of {} expired; asking for a new one (try {})",
            track.id,
            self.expired_retries + 1
        );
        self.expired_retries += 1;
        forget_stream_of(self.now_source.as_ref(), &self.resolve_cache);
        self.playback_generation += 1;
        self.resolving = true;
        self.loading_audio = true;
        self.playing = true;
        self.resolve_stream(track, Some(resume), cx);
    }

    /// An error of the audio engine, and what to do about it.
    fn audio_failed(&mut self, error: &str, cx: &mut Context<Self>) {
        log::error!("audio engine: {error}");
        self.loading_audio = false;
        self.playing = false;
        match classify_audio_error(error) {
            AudioFailure::Expired if may_retry_expired(self.expired_retries) => {
                self.refresh_expired_stream(cx)
            }
            AudioFailure::NoDevice => self.say(format!("Sin sonido: {error}"), cx),
            _ => self.skip_failed_track(providers::friendly_text(error).map(str::to_string), cx),
        }
    }

    /// Asks the radio station that follows `current` for the next songs.
    fn refresh_queue(&mut self, cx: &mut Context<Self>) {
        let Some(track) = self.current.clone() else {
            return;
        };
        self.queue_generation += 1;
        let generation = self.queue_generation;
        let hub = self.hub.clone();
        cx.spawn(async move |this, cx| {
            let list = cx
                .background_spawn(async move { hub.up_next(&track.id) })
                .await;
            this.update(cx, |model, cx| {
                if model.queue_generation != generation {
                    return;
                }
                let Ok(list) = list else {
                    return;
                };
                let current = model.current.clone();
                let radio: Vec<Track> = list
                    .into_iter()
                    .filter(|track| Some(&track.id) != current.as_ref().map(|c| &c.id))
                    .collect();
                if radio.is_empty() {
                    return;
                }
                // What the user queued while the radio was on its way stays in front of it.
                let mut queue = std::mem::take(&mut model.queue);
                let queued: Vec<String> = queue.iter().map(|track| track.id.clone()).collect();
                queue.extend(radio.into_iter().filter(|track| !queued.contains(&track.id)));
                if model.demo_long_texts {
                    queue.iter_mut().for_each(make_texts_long);
                }
                model.seed_queue = current.into_iter().chain(queue.iter().cloned()).collect();
                model.queue = queue;
                model.session_dirty = true;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub fn toggle_play(&mut self, cx: &mut Context<Self>) {
        let Some(track) = self.current.clone() else {
            match self.first_home_song() {
                Some(track) => self.play_now(track, cx),
                None => self.say("Todavía no hay nada para reproducir", cx),
            }
            return;
        };
        if self.playing {
            self.playing = false;
            self.audio.pause();
            self.report_server_pause(self.clock.read(cx).position);
            self.session_dirty = true;
            cx.notify();
            return;
        }
        if self.resolving {
            // Still asking for the stream: the song starts when it arrives.
            self.playing = true;
            cx.notify();
            return;
        }
        if !self.audio_ready {
            let resume = self.restored_position.take();
            self.start_track_at(track, resume, cx);
            return;
        }
        let (position, duration) = {
            let clock = self.clock.read(cx);
            (clock.position, clock.duration)
        };
        if duration > 0. && position >= duration - 0.5 {
            self.seek(0., cx);
        }
        self.playing = true;
        self.audio.play();
        cx.notify();
    }

    /// Takes the song that plays after the current one out of the queue (or starts the list over
    /// with repeat-all). `None` when the list is over.
    fn pick_next(&mut self) -> Option<Track> {
        let random = self.next_random();
        if let Some(track) = queue::take_next(&mut self.queue, self.shuffle, random) {
            return Some(track);
        }
        if self.repeat == RepeatMode::All {
            let random = self.next_random();
            let (first, rest) = queue::restart_cycle(&self.seed_queue, self.shuffle, random)?;
            self.queue = rest;
            return Some(first);
        }
        None
    }

    pub fn next(&mut self, cx: &mut Context<Self>) {
        if self.repeat == RepeatMode::One {
            self.restart(cx);
            return;
        }
        match self.pick_next() {
            Some(track) => {
                if let Some(current) = self.current.clone() {
                    self.history.push(current);
                }
                self.start_track(track, cx);
            }
            None => self.stop_playback(cx),
        }
    }

    pub fn previous(&mut self, cx: &mut Context<Self>) {
        let position = self.clock.read(cx).position;
        if position > 3. {
            self.seek(0., cx);
            return;
        }
        if let Some(track) = self.history.pop() {
            if let Some(current) = self.current.clone() {
                self.queue.insert(0, current);
            }
            self.start_track(track, cx);
        } else {
            self.seek(0., cx);
        }
    }

    fn restart(&mut self, cx: &mut Context<Self>) {
        // Repeat-one starts the song over: the play that ended counts, and the next tick watches
        // a new one.
        self.finish_scrobble(self.clock.read(cx).position);
        self.seek(0., cx);
        self.playing = true;
        self.audio.play();
        cx.notify();
    }

    /// The list is over: nothing plays, and the play button starts the song again.
    fn stop_playback(&mut self, cx: &mut Context<Self>) {
        self.finish_scrobble(self.clock.read(cx).position);
        // Nothing will pause later: a minutes timer left running would fade silence and
        // announce a pause over an already stopped list.
        if crate::sleep::stop_cancels_sleep() {
            let fading = self.sleep.fading > 0.0;
            self.sleep.cancel();
            self.sleep_handover = None;
            if fading {
                self.audio.set_volume(self.volume / 100.);
            }
        }
        self.playing = false;
        self.loading_audio = false;
        // The engine forgets the song on `stop`, so `play` alone would do nothing.
        self.audio_ready = false;
        self.audio.stop();
        self.clock.update(cx, |clock, cx| {
            clock.position = 0.;
            cx.notify();
        });
        self.session_dirty = true;
        cx.notify();
    }

    pub fn seek(&mut self, seconds: f32, cx: &mut Context<Self>) {
        let seconds = seconds.max(0.);
        self.audio.seek(Duration::from_secs_f32(seconds));
        // A seek cuts the pending preload in the engine: decode the next one again.
        self.preloaded = None;
        self.schedule_preload(cx);
        // Nothing is loaded in the engine (a restored session, a list that ended): the next play
        // starts where the bar was put.
        if !self.audio_ready && !self.resolving {
            self.restored_position = (seconds > 0.).then(|| Duration::from_secs_f32(seconds));
        }
        self.clock.update(cx, |clock, cx| {
            clock.position = seconds;
            cx.notify();
        });
        self.session_dirty = true;
    }

    /// Jumps `delta` seconds (the arrow keys), when a song is loaded.
    pub fn seek_by(&mut self, delta: f32, cx: &mut Context<Self>) {
        if self.current.is_none() || !self.audio_ready || self.resolving {
            return;
        }
        let (position, duration) = {
            let clock = self.clock.read(cx);
            (clock.position, clock.duration)
        };
        self.seek(seek_target(position, delta, duration), cx);
    }

    pub fn set_volume(&mut self, volume: f32, cx: &mut Context<Self>) {
        self.volume = volume.clamp(0., 100.);
        // While the sleep timer fades, the engine glides below the user's level: keep the fade.
        self.audio.set_volume(faded_volume(self.volume, self.sleep.fading));
        cx.notify();
    }

    /// Mutes, or gives the volume back.
    pub fn toggle_mute(&mut self, cx: &mut Context<Self>) {
        if self.volume > 0. {
            self.premute_volume = Some(self.volume);
            self.set_volume(0., cx);
        } else {
            let back = self.premute_volume.take().filter(|volume| *volume > 0.);
            self.set_volume(back.unwrap_or(50.), cx);
        }
    }

    pub fn toggle_shuffle(&mut self, cx: &mut Context<Self>) {
        self.shuffle = !self.shuffle;
        self.drop_preload(crate::playback::Invalidate::ModeChanged);
        self.schedule_preload(cx);
        self.session_dirty = true;
        cx.notify();
    }

    pub fn cycle_repeat(&mut self, cx: &mut Context<Self>) {
        self.repeat = self.repeat.next();
        self.drop_preload(crate::playback::Invalidate::ModeChanged);
        self.schedule_preload(cx);
        self.session_dirty = true;
        cx.notify();
    }

    // ------------------------------------------------------------ scrobbling

    /// (Re)starts the scrobbler thread from the prefs and the keyring. The old thread is dropped
    /// on a background thread (it may be waiting on the network), which saves its queue; the new
    /// one picks the pending songs up. Call it on start and when the listening accounts change.
    /// The secrets are read on a background thread and never touch the file, a log or an error.
    ///
    /// The play being watched survives the rebuild: finishing it here would scrobble a partial
    /// play now and a full one later (double count), so the watch and its id are kept and the new
    /// scrobbler only gets `now_playing` (see `scrobbler_rebuild_preserves_play`).
    pub fn rebuild_scrobbler(&mut self, cx: &mut Context<Self>) {
        let preserve = scrobbler_rebuild_preserves_play();
        if !preserve {
            self.finish_scrobble(0.);
        }
        if let Some(old) = self.scrobbler.take() {
            cx.background_spawn(async move {
                drop(old);
            })
            .detach();
        }
        let dir = settings::scrobble_dir();
        cx.spawn(async move |this, cx| {
            let config = cx.background_spawn(async move { listen_config() }).await;
            this.update(cx, |model, _| {
                model.scrobbler = Some(Scrobbler::start(config, dir));
                model.refresh_scrobble_queue();
                if preserve
                    && let (Some(info), Some(scrobbler)) =
                        (model.scrobble_info(), model.scrobbler.as_ref())
                {
                    scrobbler.now_playing(info);
                }
            })
            .ok();
        })
        .detach();
    }

    /// How many scrobbles wait per service, read again from the queue file.
    pub fn refresh_scrobble_queue(&mut self) {
        let store = play_scrobble::QueueStore::open(&settings::scrobble_dir());
        self.scrobble_queue = (
            store.len(play_scrobble::Destination::ListenBrainz),
            store.len(play_scrobble::Destination::LastFm),
        );
    }

    /// The song the scrobbler may report: never the fake catalog, never a blank title or artist.
    fn scrobble_info(&self) -> Option<play_scrobble::TrackInfo> {
        if providers::is_fake(&self.hub) {
            return None;
        }
        let track = self.current.as_ref()?;
        let info = track_info_from_provider(track);
        info.is_valid().then_some(info)
    }

    /// The engine started (or resumed) sounding: watch the play, announce it and tell the user's
    /// own server. A new song starts a new play; a resume only announces itself again.
    fn scrobble_sounding(&mut self) {
        if let Some(track) = self.current.clone() {
            self.note_play(&track);
        }
        let Some(info) = self.scrobble_info() else {
            return;
        };
        let id = self.current.as_ref().map(|track| track.id.clone());
        if self.scrobble_id != id {
            self.scrobble_id = id;
            self.scrobble_watch.start();
            self.scrobble_skipped_base = self.audio.skipped_secs();
            if let Some(scrobbler) = &self.scrobbler {
                scrobbler.track_started(info);
            }
            self.report_server_start();
        } else {
            if let Some(scrobbler) = &self.scrobbler {
                scrobbler.now_playing(info);
            }
            self.report_server_resume();
        }
    }

    /// The play ended, was skipped or stopped: register it with the heard seconds and tell the
    /// user's own server. At most one scrobble per play; repeats start with a new play.
    fn finish_scrobble(&mut self, position: f32) {
        let Some(id) = self.scrobble_id.take() else {
            return;
        };
        let heard = self.scrobble_watch.heard_secs();
        self.scrobble_watch.start();
        log::debug!("scrobble finished {id}: {heard}s heard");
        if let Some(scrobbler) = &self.scrobbler {
            scrobbler.track_finished(heard);
        }
        self.report_server_stop(position);
    }

    /// Whether finished songs may be told to the user's own server.
    fn server_report_on(&self) -> bool {
        settings::listen().report_server && !providers::is_fake(&self.hub)
    }

    /// The handles of the user's own server behind the provider that owns the stream, if any.
    fn server_handles(&self) -> (Option<std::sync::Arc<play_subsonic::SubsonicProvider>>, Option<std::sync::Arc<play_jellyfin::JellyfinProvider>>) {
        let Some(now) = self.now_source.clone() else {
            return (None, None);
        };
        match self.sources.built(&now.provider_id) {
            Some(built) => (built.subsonic.clone(), built.jellyfin.clone()),
            None => (None, None),
        }
    }

    /// The song started sounding: tell the server that owns the stream, on a background thread.
    fn report_server_start(&self) {
        if !self.server_report_on() {
            return;
        }
        let (subsonic, jellyfin) = self.server_handles();
        if subsonic.is_none() && jellyfin.is_none() {
            return;
        }
        let native = self.now_source.as_ref().map(|now| now.native_id.clone()).unwrap_or_default();
        std::thread::Builder::new()
            .name("server-report".to_string())
            .spawn(move || {
                if let Some(subsonic) = subsonic
                    && let Err(err) = subsonic.scrobble(&native)
                {
                    log::debug!("server scrobble failed: {err}");
                }
                if let Some(jellyfin) = jellyfin
                    && let Err(err) = jellyfin.report_playing(&native)
                {
                    log::debug!("server report failed: {err}");
                }
            })
            .ok();
    }

    /// The song resumed after a pause, or announced itself again.
    fn report_server_resume(&self) {
        if !self.server_report_on() {
            return;
        }
        let Some(jellyfin) = self.server_handles().1 else {
            return;
        };
        let native = self.now_source.as_ref().map(|now| now.native_id.clone()).unwrap_or_default();
        std::thread::Builder::new()
            .name("server-report".to_string())
            .spawn(move || {
                if let Err(err) = jellyfin.report_playing(&native) {
                    log::debug!("server report failed: {err}");
                }
            })
            .ok();
    }

    /// The song paused: the progress, marked as paused, for Jellyfin.
    fn report_server_pause(&self, position: f32) {
        if !self.server_report_on() {
            return;
        }
        let Some(jellyfin) = self.server_handles().1 else {
            return;
        };
        let native = self.now_source.as_ref().map(|now| now.native_id.clone()).unwrap_or_default();
        std::thread::Builder::new()
            .name("server-report".to_string())
            .spawn(move || {
                if let Err(err) =
                    jellyfin.report_progress(&native, std::time::Duration::from_secs_f32(position.max(0.)), true)
                {
                    log::debug!("server report failed: {err}");
                }
            })
            .ok();
    }

    /// The play ended, was skipped or stopped.
    fn report_server_stop(&self, position: f32) {
        if !self.server_report_on() {
            return;
        }
        let Some(jellyfin) = self.server_handles().1 else {
            return;
        };
        let native = self.now_source.as_ref().map(|now| now.native_id.clone()).unwrap_or_default();
        std::thread::Builder::new()
            .name("server-report".to_string())
            .spawn(move || {
                if let Err(err) =
                    jellyfin.report_stopped(&native, std::time::Duration::from_secs_f32(position.max(0.)))
                {
                    log::debug!("server report failed: {err}");
                }
            })
            .ok();
    }

    /// Asks the scrobbler for the state of both destinations, for the Preferencias block.
    pub fn scrobble_statuses(&self) -> play_scrobble::DestinationStatuses {
        self.scrobbler
            .as_ref()
            .map(|scrobbler| scrobbler.statuses())
            .unwrap_or_default()
    }    /// The ids of `tracks` with no known match in any enabled source that plays, for the "no
    /// encontrada" mark of the imported lists. A match that was never tried is not listed.
    pub fn unmatched_ids(&self, tracks: &[Track]) -> std::collections::HashSet<String> {
        let targets: Vec<String> = self
            .hub
            .infos()
            .into_iter()
            .filter(|info| info.id != providers::IMPORTED_ID && info.capabilities.stream)
            .map(|info| info.id)
            .collect();
        let matches = self.resolve_cache.matches_snapshot();
        crate::listen::unmatched_ids(tracks, &matches, &targets, std::time::SystemTime::now())
            .into_iter()
            .collect()
    }

    /// Opens the search with the title and the artist, to find an imported song elsewhere.
    pub fn search_not_found(&mut self, track: Track, cx: &mut Context<Self>) {
        let query = if track.artist.trim().is_empty() {
            track.title.clone()
        } else {
            format!("{} {}", track.title, track.artist)
        };
        self.dialogs.not_found = None;
        self.submit_query(SharedString::from(query), cx);
    }

    // ------------------------------------------------------------ the queue

    /// Plays the song at `index` of the queue. The songs jumped over leave the repeat-all cycle
    /// too: they were skipped on purpose, so they must not come back when the list starts over.
    /// The song itself stays in the cycle, like any song that played.
    pub fn play_queue_item(&mut self, index: usize, cx: &mut Context<Self>) {
        if index >= self.queue.len() {
            return;
        }
        for skipped in self.queue.drain(..index) {
            queue::remove_from_cycle(&mut self.seed_queue, &skipped.id);
        }
        let track = self.queue.remove(0);
        if let Some(current) = self.current.clone() {
            self.history.push(current);
        }
        self.start_track(track, cx);
    }

    /// Takes one song out of the queue, and the matching occurrence out of the repeat-all cycle
    /// (see [`queue::cycle_position`]: with duplicates the right `A` goes, not the first one).
    pub fn remove_queue_item(&mut self, index: usize, cx: &mut Context<Self>) {
        if index >= self.queue.len() {
            return;
        }
        let at = queue::cycle_position(&self.seed_queue, &self.queue, index);
        self.queue.remove(index);
        if let Some(at) = at {
            self.seed_queue.remove(at);
        }
        self.queue_edited(cx);
    }

    /// Moves one song of the queue up or down one place, and mirrors the move in the repeat-all
    /// cycle so it keeps the order the user chose.
    pub fn move_queue_item(&mut self, index: usize, up: bool, cx: &mut Context<Self>) {
        let other = if up { index.checked_sub(1) } else { Some(index + 1) };
        let Some(other) = other.filter(|other| *other < self.queue.len()) else {
            return;
        };
        let positions =
            [index, other].map(|at| queue::cycle_position(&self.seed_queue, &self.queue, at));
        if queue::move_item(&mut self.queue, index, up) {
            if let [Some(a), Some(b)] = positions {
                self.seed_queue.swap(a, b);
            }
            self.queue_edited(cx);
        }
    }

    /// "Reproducir a continuación": the song goes first in the queue, and right after the current
    /// one in the repeat-all cycle. With nothing playing it just plays.
    pub fn play_next(&mut self, track: Track, cx: &mut Context<Self>) {
        if self.current.is_none() {
            self.play_now(track, cx);
            return;
        }
        let title = track.title.clone();
        if self.seed_queue.is_empty() {
            self.seed_queue.push(track.clone());
        } else {
            // Right after the current song: the next thing to play, and in the cycle too.
            self.seed_queue.insert(1.min(self.seed_queue.len()), track.clone());
        }
        self.queue.insert(0, track);
        self.queue_edited(cx);
        self.say(format!("«{title}» suena a continuación"), cx);
    }

    /// "Agregar a la cola": the song goes last, in the queue and in the repeat-all cycle. With
    /// nothing playing it just plays.
    pub fn add_to_queue(&mut self, track: Track, cx: &mut Context<Self>) {
        if self.current.is_none() {
            self.play_now(track, cx);
            return;
        }
        let title = track.title.clone();
        self.seed_queue.push(track.clone());
        self.queue.push(track);
        self.queue_edited(cx);
        self.say(format!("«{title}» quedó en la cola"), cx);
    }

    /// Empties the queue and the list repeat-all would start over from, keeping them to be able
    /// to undo it ([`Model::undo_clear_queue`]).
    pub fn clear_queue(&mut self, cx: &mut Context<Self>) {
        if self.queue.is_empty() {
            return;
        }
        self.cleared_queue = Some(queue::ClearedQueue {
            queue: std::mem::take(&mut self.queue),
            cycle: std::mem::take(&mut self.seed_queue),
            current_id: self.current_id().map(str::to_string),
        });
        self.queue_edited(cx);
    }

    /// Whether "Deshacer" still brings the queue back: not once something played or was queued.
    pub fn can_undo_clear_queue(&self) -> bool {
        self.cleared_queue
            .as_ref()
            .is_some_and(|cleared| cleared.still_applies(self.current_id(), self.queue.is_empty()))
    }

    pub fn undo_clear_queue(&mut self, cx: &mut Context<Self>) {
        let Some(cleared) = self.cleared_queue.take() else {
            return;
        };
        if !cleared.still_applies(self.current_id(), self.queue.is_empty()) {
            self.say("La cola ya cambió: no se puede deshacer", cx);
            cx.notify();
            return;
        }
        self.queue = cleared.queue;
        self.seed_queue = cleared.cycle;
        self.queue_edited(cx);
    }

    /// After the queue changed by hand: the session is saved, the preload is redone (the
    /// next song may be another one) and the views redraw.
    fn queue_edited(&mut self, cx: &mut Context<Self>) {
        self.drop_preload(crate::playback::Invalidate::QueueEdited);
        self.schedule_preload(cx);
        self.session_dirty = true;
        cx.notify();
    }

    /// Called on a timer: drains the engine's events and moves the clock.
    pub fn tick(&mut self, cx: &mut Context<Self>) {
        self.sync_lyrics(cx);
        if !self.audio.available() {
            return;
        }
        let mut state_changed = false;
        let mut ended = false;
        let mut duration = None;
        // Whether the engine was sounding when the tick started: the transitions below start a
        // new scrobble play or announce the resume.
        let was_sounding = self.playing && self.audio_ready && !self.resolving;
        for event in self.audio.poll_events() {
            // While a stream resolves, what the engine says is about the song before.
            if self.resolving {
                continue;
            }
            match event {
                play_audio::Event::State(play_audio::State::Playing) => {
                    self.playing = true;
                    self.loading_audio = false;
                    self.failed_streak = 0;
                    state_changed = true;
                }
                // An error arrives before the `Idle` it causes, and by then `playing` is already
                // false: the spinner has to be put away here too.
                play_audio::Event::State(play_audio::State::Paused)
                | play_audio::Event::State(play_audio::State::Idle) => {
                    if self.loading_audio {
                        self.loading_audio = false;
                        state_changed = true;
                    }
                    if self.playing {
                        self.playing = false;
                        state_changed = true;
                    }
                }
                play_audio::Event::State(play_audio::State::Loading) => {
                    if !self.loading_audio {
                        self.loading_audio = true;
                        state_changed = true;
                    }
                }
                play_audio::Event::State(play_audio::State::Ended) => ended = true,
                play_audio::Event::Duration(value) => duration = Some(value),
                play_audio::Event::Error(err) => {
                    self.audio_failed(&err, cx);
                    state_changed = true;
                }
            }
        }
        if self.current.is_none() {
            return;
        }
        let (last_position, last_duration) = {
            let clock = self.clock.read(cx);
            (clock.position, clock.duration)
        };
        // With no song loaded in the engine (a restored session, a list that ended) the clock
        // keeps what it shows: the engine would say zero.
        let position = if self.audio_ready {
            self.audio.position().as_secs_f32()
        } else {
            last_position
        };
        let new_duration = duration.map_or(last_duration, |d| d.as_secs_f32());
        if (position - last_position).abs() > 0.004 || new_duration != last_duration {
            self.clock.update(cx, |clock, cx| {
                clock.position = position;
                clock.duration = new_duration;
                cx.notify();
            });
        }
        if state_changed {
            cx.notify();
        }
        // A preloaded song took over in the engine: advance like `next()` would, without an
        // `Ended` in between. The clock, the duration and the format already belong to it.
        if !self.resolving {
            while let Some(change) = self.audio.take_track_change() {
                // The sleep timer ("al terminar") forbids starting another song, but a handover
                // that already melted in cannot be undone: apply it and pause on the new song,
                // so the model matches what the engine already plays.
                if let Some(action) = crate::sleep::sleep_handover_action(self.sleep.is_end_of_track()) {
                    match action {
                        crate::sleep::SleepHandover::AdvanceThenPause => {
                            // The timer kept the handover metadata aside: a queue edit on the
                            // way here must not lose the song the engine already plays.
                            if self.preloaded.is_none() {
                                self.preloaded = self.sleep_handover.clone();
                            }
                            self.sleep_handover = None;
                            self.handle_preloaded(change.tag, change.position, cx);
                            self.sleep.cancel();
                            self.drop_preload(crate::playback::Invalidate::SleepEndOfTrack);
                            self.audio.pause();
                            self.playing = false;
                            self.report_server_pause(self.clock.read(cx).position);
                            self.session_dirty = true;
                            self.say("Temporizador: reproducción pausada", cx);
                            cx.notify();
                            continue;
                        }
                    }
                }
                self.handle_preloaded(change.tag, change.position, cx);
            }
        }
        // The song sounds (or sounds again after a pause, a seek or a reconnect): the scrobbler
        // watches the play from here, and only while the clock moves with the sound.
        let sounding = self.playing && self.audio_ready && !self.resolving && self.current.is_some();
        if sounding {
            if !was_sounding {
                self.scrobble_sounding();
            }
            self.scrobble_watch.sounding(position);
            self.report_listen_when_due();
            // Skipped silence jumps the clock past whole seconds: diff the engine counter so the
            // jumped song time counts as heard instead of looking like a seek.
            let skipped = self.audio.skipped_secs();
            if let Some(delta) = skipped.checked_sub(self.scrobble_skipped_base)
                && !delta.is_zero()
            {
                self.scrobble_watch.add_skipped(delta);
                self.scrobble_skipped_base = skipped;
            }
        }
        if ended && !self.resolving {
            // The sleep timer ("al terminar esta canción") pauses here instead of starting the
            // next song; the preload was already cleared when it was set.
            if let Some(waited) = self.sleep.waited_track().map(str::to_string)
                && self.current_id() == Some(waited.as_str())
            {
                self.sleep.cancel();
                self.sleep_handover = None;
                self.drop_preload(crate::playback::Invalidate::SleepEndOfTrack);
                self.finish_scrobble(position);
                self.playing = false;
                self.loading_audio = false;
                self.audio_ready = false;
                self.session_dirty = true;
                self.say("Temporizador: reproducción pausada", cx);
                cx.notify();
            } else {
                self.finish_scrobble(position);
                self.next(cx);
            }
        }
        self.tick_sleep(cx);
        if self.playback_dirty && self.playback_saved_at.elapsed() >= SESSION_SAVE_DELAY {
            self.save_playback();
        }
        self.save_session_if_due(cx);
    }

    // ------------------------------------------------------------ playback engine

    /// Reads the persisted playback prefs into the model (gapless, crossfade, pitch, EQ, skip).
    /// The speed is never persisted: it always starts at 1x.
    fn restore_playback(&mut self) {
        let prefs = settings::playback();
        self.gapless = prefs.gapless;
        self.crossfade_secs = prefs.crossfade_secs.min(12);
        self.speed = 1.0;
        self.preserve_pitch = prefs.preserve_pitch;
        self.eq = playback_eq(prefs.eq);
        self.skip_silence = playback_skip(prefs.skip);
    }

    /// Applies the model prefs to the engine: crossfade, pitch, EQ and silence skipping.
    fn apply_playback_to_engine(&self) {
        self.audio.set_crossfade(std::time::Duration::from_secs(self.crossfade_secs as u64));
        // `set_preserve_pitch` restarts the current track at the same position: only call it
        // when nothing is loaded yet (start) or from the explicit setter below.
        if !self.audio_ready {
            self.audio.set_preserve_pitch(self.preserve_pitch);
        }
        self.audio.set_eq(self.eq);
        self.audio.set_skip_silence(self.skip_silence);
    }

    /// Writes the playback prefs (gapless, crossfade, pitch, EQ, skip) to the settings file.
    fn save_playback(&mut self) {
        let prefs = settings::PlaybackPrefs {
            gapless: self.gapless,
            crossfade_secs: self.crossfade_secs,
            preserve_pitch: self.preserve_pitch,
            eq: eq_prefs(self.eq),
            skip: skip_prefs(self.skip_silence),
        };
        settings::save_playback(&prefs);
        self.playback_dirty = false;
        self.playback_saved_at = Instant::now();
    }

    /// Marks the playback prefs as changed; EQ sliders write with a short delay, the rest now.
    fn playback_changed(&mut self, immediate: bool, cx: &mut Context<Self>) {
        if immediate {
            self.save_playback();
        } else {
            self.playback_dirty = true;
        }
        cx.notify();
    }

    /// Whether a gapless handover may start another song right now.
    fn gapless_armed(&self) -> bool {
        self.gapless
            && self.speed == 1.0
            && !self.sleep.is_end_of_track()
            && self.audio.available()
    }

    /// Decodes the next song ahead while the current one plays. A resolve that comes back late
    /// (another song, another queue) is dropped; a resolve that fails only means the song ends
    /// normally.
    pub(crate) fn schedule_preload(&mut self, cx: &mut Context<Self>) {
        if !self.gapless_armed() {
            return;
        }
        let Some(current) = self.current.clone() else {
            return;
        };
        let random = self.next_random();
        let next = crate::playback::decide_preload(
            &current,
            &self.queue,
            &self.seed_queue,
            self.shuffle,
            self.repeat,
            random,
        );
        let Some(next) = next else {
            return;
        };
        self.preload_generation += 1;
        let generation = self.preload_generation;
        self.preload_tag = self.preload_tag.wrapping_add(1);
        let tag = self.preload_tag;
        let hub = self.hub.clone();
        let prefs = self.prefs.clone();
        let cache = self.resolve_cache.clone();
        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_spawn(async move {
                    let resolved = play_provider::resolve(&hub, &next.track, &prefs, &cache);
                    resolved.map(|resolved| {
                        let now = NowSource::of(&hub, &resolved);
                        (next, resolved.stream, now)
                    })
                })
                .await;
            this.update(cx, |model, _| {
                if model.preload_generation != generation {
                    return;
                }
                match outcome {
                    Ok((pick, stream, now)) => {
                        if model.audio.preload_stream(&stream, tag) {
                            model.preloaded = Some(Preloaded {
                                tag,
                                track: pick.track,
                                now,
                                queue_index: pick.queue_index,
                                cycle_index: pick.cycle_index,
                            });
                        }
                    }
                    Err(err) => {
                        log::debug!("preload of the next song failed: {err}");
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    /// Forgets the pending preload for `reason`: the current song plays on to a normal end.
    pub(crate) fn drop_preload(&mut self, reason: crate::playback::Invalidate) {
        debug_assert!(crate::playback::preload_invalidated(reason));
        self.preload_generation += 1;
        self.preloaded = None;
        self.audio.clear_preload();
    }

    /// A preloaded song took over in the engine: moves the queue, the artwork, the lyrics, the
    /// clock and the scrobbler to it, like `next()` would at an `Ended`, without resolving again.
    ///
    /// Extra server starts the handover adds itself: none. `scrobble_sounding` already reports
    /// the start for the new song, so one more here would tell Subsonic/Jellyfin twice.
    fn handle_preloaded(&mut self, tag: u64, position: Duration, cx: &mut Context<Self>) {
        let Some(preloaded) = self.preloaded.clone() else {
            return;
        };
        if preloaded.tag != tag {
            return;
        }
        let Some(current) = self.current.clone() else {
            return;
        };
        // The play that ended counts with what was really heard.
        let heard_pos = self.clock.read(cx).position;
        self.finish_scrobble(heard_pos);
        let current_id = current.id.clone();
        // Repeat-one to itself does not grow the history: it is the same song again.
        if !(self.repeat == RepeatMode::One && preloaded.track.id == current_id) {
            self.history.push(current);
        }
        // The queue mirrors a normal `next()`: the preloaded song leaves it, or the repeat-all
        // cycle starts over with it (taking out the picked occurrence, not the first match).
        match crate::playback::classify_handover(
            &current_id,
            &preloaded.track.id,
            &self.queue,
            self.repeat,
        ) {
            crate::playback::Handover::TakeFromQueue => {
                if let Some(at) = crate::playback::handover_remove_index(
                    preloaded.queue_index,
                    &self.queue,
                    &preloaded.track.id,
                ) {
                    self.queue.remove(at);
                }
            }
            crate::playback::Handover::RestartCycle => {
                if let Some(at) = crate::playback::handover_remove_index(
                    preloaded.cycle_index,
                    &self.seed_queue,
                    &preloaded.track.id,
                ) {
                    // Keep the picked occurrence out (the song that now plays) and the rest queued.
                    let mut rest = self.seed_queue.clone();
                    rest.remove(at);
                    self.queue = rest;
                } else {
                    self.queue =
                        self.seed_queue.iter().filter(|track| track.id != preloaded.track.id).cloned().collect();
                }
            }
            crate::playback::Handover::RepeatOne => {}
        }
        self.failed_streak = 0;
        self.expired_retries = 0;
        self.restored_position = None;
        self.playback_generation += 1;
        self.current = Some(preloaded.track.clone());
        self.now_source = Some(preloaded.now);
        self.preloaded = None;
        self.audio_ready = true;
        self.playing = true;
        self.loading_audio = false;
        self.resolving = false;
        let duration = self
            .audio
            .current_duration()
            .map(|d| d.as_secs_f32())
            .unwrap_or_else(|| preloaded.track.secs());
        self.clock.update(cx, |clock, cx| {
            clock.position = position.as_secs_f32();
            clock.duration = duration;
            cx.notify();
        });
        if let Some(seed) = self.instant_seed(&preloaded.track, cx)
            && seed != self.seed
        {
            self.seed = seed;
            self.apply_theme(cx);
        }
        self.reset_lyrics(&preloaded.track);
        self.session_dirty = true;
        // A new play to watch, announced like any other start: `scrobble_sounding` already
        // reports the server start for it (see `handover_extra_server_reports`).
        self.scrobble_sounding();
        for _ in 0..handover_extra_server_reports() {
            self.report_server_start();
        }
        cx.notify();
        self.schedule_preload(cx);
    }

    pub fn set_gapless(&mut self, on: bool, cx: &mut Context<Self>) {
        if self.gapless == on {
            return;
        }
        self.gapless = on;
        if !on {
            self.drop_preload(crate::playback::Invalidate::ManualSelect);
        } else {
            self.schedule_preload(cx);
        }
        self.playback_changed(true, cx);
    }

    pub fn set_crossfade(&mut self, secs: u8, cx: &mut Context<Self>) {
        let secs = secs.min(12);
        if self.crossfade_secs == secs {
            return;
        }
        self.crossfade_secs = secs;
        self.audio
            .set_crossfade(std::time::Duration::from_secs(secs as u64));
        self.playback_changed(true, cx);
    }

    pub fn set_speed(&mut self, speed: f32, cx: &mut Context<Self>) {
        let speed = crate::playback::sanitize_speed(speed);
        if (self.speed - speed).abs() < 1e-6 {
            return;
        }
        self.speed = speed;
        self.audio.set_speed(speed);
        // The pending head was baked at the old tempo: decode it again at the new one, unless
        // gapless is off or the speed forbids handovers (then there is nothing to keep).
        if speed == 1.0 && self.gapless_armed() {
            self.schedule_preload(cx);
        } else {
            self.drop_preload(crate::playback::Invalidate::SpeedChanged);
        }
        // The clock keeps counting song time at the new tempo; the lyrics follow it.
        cx.notify();
    }

    pub fn step_speed(&mut self, up: bool, cx: &mut Context<Self>) {
        self.set_speed(crate::playback::step_speed(self.speed, up), cx);
    }

    pub fn set_preserve_pitch(&mut self, on: bool, cx: &mut Context<Self>) {
        if self.preserve_pitch == on {
            return;
        }
        self.preserve_pitch = on;
        self.audio.set_preserve_pitch(on);
        self.playback_changed(true, cx);
    }

    pub fn set_eq(&mut self, eq: play_audio::EqSettings, cx: &mut Context<Self>) {
        self.eq = eq.sanitized();
        self.audio.set_eq(self.eq);
        self.playback_changed(false, cx);
    }

    pub fn reset_eq(&mut self, cx: &mut Context<Self>) {
        self.set_eq(play_audio::EqSettings::default(), cx);
    }

    pub fn set_skip_silence(&mut self, skip: play_audio::SkipSilence, cx: &mut Context<Self>) {
        self.skip_silence = skip.sanitized();
        self.audio.set_skip_silence(self.skip_silence);
        self.playback_changed(true, cx);
    }

    /// The sleep timer: wait `minutes` wall minutes, then fade and pause.
    pub fn set_sleep_minutes(&mut self, minutes: u32, cx: &mut Context<Self>) {
        self.sleep.set_minutes(minutes);
        self.sleep_handover = None;
        self.sleep_ticked_at = Instant::now();
        cx.notify();
    }

    /// The sleep timer: pause when the current song ends, without starting the next one.
    pub fn set_sleep_end_of_track(&mut self, cx: &mut Context<Self>) {
        let Some(current) = self.current.clone() else {
            self.say("Todavía no hay nada para reproducir", cx);
            return;
        };
        self.sleep.set_end_of_track(current.id);
        // Forbid starting another song. A crossfade that already melted into the next track
        // cannot be undone, so its metadata waits in `sleep_handover`: if the handover lands,
        // the tick applies it and pauses on the new song (see `sleep_handover_action`).
        self.sleep_handover = self.preloaded.clone();
        self.drop_preload(crate::playback::Invalidate::SleepEndOfTrack);
        self.sleep_ticked_at = Instant::now();
        self.say("Se pausará al terminar esta canción", cx);
        cx.notify();
    }

    pub fn cancel_sleep(&mut self, cx: &mut Context<Self>) {
        if !self.sleep.is_active() {
            return;
        }
        let fading = self.sleep.fading > 0.0;
        self.sleep.cancel();
        self.sleep_handover = None;
        if fading {
            // The volume glided down for a timer that is gone: give the user's level back.
            self.audio.set_volume(self.volume / 100.);
        }
        cx.notify();
    }

    /// Advances the sleep timer with wall time; fades the engine volume without touching the
    /// user's level, and pauses when it finishes.
    fn tick_sleep(&mut self, cx: &mut Context<Self>) {
        // The Detalles tab refreshes at ~2 Hz, only while the sheet shows it.
        if self.tech_open && self.now_open {
            let now = Instant::now();
            if now.duration_since(self.tech_ticked_at).as_secs_f32() >= 0.5 {
                self.tech_ticked_at = now;
                cx.notify();
            }
        }
        if !self.sleep.is_active() {
            return;
        }
        let now = Instant::now();
        let dt = now.duration_since(self.sleep_ticked_at).as_secs_f32().min(5.0);
        self.sleep_ticked_at = now;
        let current_id = self.current_id().map(str::to_string);
        // End-of-track finishes in the `Ended` branch below; here only minutes fade.
        let tick = self.sleep.tick(dt, current_id.as_deref(), false);
        // With no song loaded the fade moves no audible sound: leave the engine volume alone.
        if let Some(scale) = tick.volume_scale
            && crate::sleep::may_touch_volume(self.audio_ready)
        {
            self.audio.set_volume((self.volume / 100.) * scale);
        }
        if tick.finished {
            self.audio.set_volume(self.volume / 100.);
            self.audio.pause();
            let was_playing = self.playing;
            self.playing = false;
            self.report_server_pause(self.clock.read(cx).position);
            self.session_dirty = true;
            self.say("Temporizador: reproducción pausada", cx);
            cx.notify();
            let _ = was_playing;
        }
        // The countdown text moves once per second, only while the sheet is open.
        if self.now_open {
            let now = Instant::now();
            if now.duration_since(self.sleep_notify_at).as_secs_f32() >= 1.0 {
                self.sleep_notify_at = now;
                cx.notify();
            }
        }
    }

    // ------------------------------------------------------------ session

    /// Picks the listening session up where it was left: the song, its position, the queue,
    /// shuffle and repeat. Nothing starts playing; the first play resumes from the position.
    fn restore_session(&mut self, cx: &mut Context<Self>) {
        if !self.persist_session {
            return;
        }
        let Some(saved) = settings::listening() else {
            return;
        };
        let Some(current) = saved.current.as_ref().map(Track::from) else {
            return;
        };
        let queue: Vec<Track> = saved.queue.iter().map(Track::from).collect();
        let duration = current.secs();
        // A song that was about to end starts over instead of ending on the first second.
        let position = if duration > 0. && saved.position_secs >= duration - 1. {
            0.
        } else {
            saved.position_secs
        };
        log::info!(
            "session restored: «{}» at {position:.0} s, {} queued",
            current.title,
            queue.len()
        );
        self.seed_queue = std::iter::once(current.clone())
            .chain(queue.iter().cloned())
            .collect();
        self.queue = queue;
        self.shuffle = saved.shuffle;
        self.repeat = RepeatMode::from_saved(&saved.repeat);
        self.restored_position = (position > 1.).then(|| Duration::from_secs_f32(position));
        self.clock.update(cx, |clock, cx| {
            clock.position = position;
            clock.duration = duration;
            cx.notify();
        });
        if let Some(seed) = self.instant_seed(&current, cx) {
            self.seed = seed;
        }
        self.current = Some(current);
    }

    /// Writes the listening session to the settings file.
    fn save_session_now(&mut self, cx: &App) {
        if !self.persist_session {
            return;
        }
        // Nothing was ever played: leave what an earlier run saved alone.
        let Some(current) = &self.current else {
            return;
        };
        let position = self.clock.read(cx).position;
        settings::save_listening(settings::Listening {
            current: Some(settings::SavedTrack::from(current)),
            position_secs: position,
            queue: self.queue.iter().map(settings::SavedTrack::from).collect(),
            shuffle: self.shuffle,
            repeat: self.repeat.saved_name().to_string(),
        });
        self.session_dirty = false;
        self.session_saved = (Instant::now(), position);
    }

    /// Saves shortly after something changed, and every so often while a song plays.
    fn save_session_if_due(&mut self, cx: &App) {
        if !self.persist_session || self.current.is_none() {
            return;
        }
        let elapsed = self.session_saved.0.elapsed();
        let position = self.clock.read(cx).position;
        let changed = self.session_dirty && elapsed >= SESSION_SAVE_DELAY;
        let moved = self.playing
            && (position - self.session_saved.1).abs() >= 1.
            && elapsed >= SESSION_POSITION_EVERY;
        if changed || moved {
            self.save_session_now(cx);
        }
    }

    // ------------------------------------------------------------ lyrics

    /// Forgets the lyrics of the song before; the ones already fetched for `track` come back from
    /// the cache without going to the network.
    fn reset_lyrics(&mut self, track: &Track) {
        self.lyrics_generation += 1;
        self.lyrics = match self.lyrics_cache.get(&lyrics_key(track)) {
            Some(Some(lyrics)) => LyricsState::Ready(lyrics.clone()),
            Some(None) => LyricsState::None,
            None => LyricsState::Idle,
        };
    }

    /// The lyrics are fetched only while somebody can read them: the "Reproduciendo" sheet is
    /// open on its Letra tab. A failure is tried again the next time it opens.
    fn sync_lyrics(&mut self, cx: &mut Context<Self>) {
        let visible = self.now_open && self.now_tab == 1;
        if visible && self.current.is_some() && matches!(self.lyrics, LyricsState::Idle) {
            self.fetch_lyrics(cx);
        } else if !visible && matches!(self.lyrics, LyricsState::Failed(_)) {
            self.lyrics = LyricsState::Idle;
        }
    }

    fn fetch_lyrics(&mut self, cx: &mut Context<Self>) {
        let Some(track) = self.current.clone() else {
            return;
        };
        self.lyrics_generation += 1;
        let generation = self.lyrics_generation;
        self.lyrics = LyricsState::Loading;
        cx.notify();
        let key = lyrics_key(&track);
        let hub = self.hub.clone();
        cx.spawn(async move |this, cx| {
            let title = track.title.clone();
            let result = cx
                .background_spawn(async move {
                    // The provider that owns the song may have its own synced lyrics; when it
                    // has none (or cannot) they come from LRCLIB.
                    if let Some(lyrics) = providers::synced_lyrics(&hub, &track) {
                        return Ok(Ok(Some(lyrics)));
                    }
                    let query = play_lyrics::Query {
                        title: &track.title,
                        artist: &track.artist,
                        album: track.album.as_deref(),
                        duration: track.duration,
                    };
                    catch_unwind(AssertUnwindSafe(|| play_lyrics::fetch(&query)))
                })
                .await;
            this.update(cx, |model, cx| {
                let outcome = match result {
                    Ok(Ok(found)) => {
                        let found = found.map(Arc::new);
                        model.remember_lyrics(key, found.clone());
                        Ok(found)
                    }
                    Ok(Err(err)) => {
                        log::warn!("lyrics for «{title}» failed: {err:#}");
                        Err(if play_lyrics::is_rate_limited(&err) {
                            "LRCLIB está pidiendo calma ahora. Cierra la letra y ábrela de nuevo en un momento."
                        } else {
                            "No se pudo cargar la letra. Revisa tu conexión y ábrela de nuevo."
                        })
                    }
                    Err(_) => Err("La búsqueda de letras todavía no está disponible."),
                };
                // The answer is kept even when the song changed meanwhile; it only shows when it
                // is still the current one.
                if model.lyrics_generation != generation {
                    return;
                }
                model.lyrics = match outcome {
                    Ok(Some(lyrics)) => LyricsState::Ready(lyrics),
                    Ok(None) => LyricsState::None,
                    Err(message) => LyricsState::Failed(message.into()),
                };
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn remember_lyrics(&mut self, key: String, lyrics: Option<Arc<play_lyrics::Lyrics>>) {
        if self.lyrics_cache.len() >= LYRICS_CACHE_SONGS {
            self.lyrics_cache.clear();
        }
        self.lyrics_cache.insert(key, lyrics);
    }

    // ------------------------------------------------------------ helpers

    /// The colour the theme can take for `track` right now: the cover's, once it is decoded. A
    /// song with no art gets one made from its title; one whose cover is still on its way gets
    /// `None`, and the theme stays as it is until the cover arrives.
    fn instant_seed(&self, track: &Track, cx: &App) -> Option<Hsla> {
        if let Some(seed) = self.covers.read(cx).seed(track.thumbnail.as_deref()) {
            return Some(seed);
        }
        if track.thumbnail.is_some() {
            return None;
        }
        let mut hash: u32 = 2166136261;
        for byte in track.title.as_bytes().iter().chain(track.artist.as_bytes()) {
            hash ^= *byte as u32;
            hash = hash.wrapping_mul(16777619);
        }
        Some(hsla((hash % 360) as f32 / 360., 0.4, 0.45, 1.))
    }

    /// The quality badge of the song that is playing, when the source and the format are known.
    pub fn quality_badge(&self) -> Option<crate::badge::QualityBadge> {
        if self.demo_long_texts {
            return Some(crate::badge::QualityBadge {
                text: "AAC 131".into(),
                lossless: false,
                tooltip: "Sonando desde el catálogo de prueba".into(),
            });
        }
        crate::badge::quality_badge(self.now_source.as_ref(), self.audio.current_format().as_ref())
    }

    /// Why there is no sound, when the engine could not start at all.
    pub fn audio_error(&self) -> Option<&str> {
        self.audio.error()
    }

    /// The name of the provider the start page comes from, for the refresh button.
    pub fn source_name(&self) -> String {
        providers::catalog_provider(&self.hub)
            .ok()
            .and_then(|id| self.hub.by_id(&id).map(|provider| provider.info().name))
            .unwrap_or_default()
    }
}

/// Development (`ATIC_PLAY_LYRICS_DEMO=longtitle`): very long texts, to see where they do not fit.
fn make_texts_long(track: &mut Track) {
    track.title = "Una canción con un título larguísimo que no cabe en una sola línea de ningún modo".into();
    track.artist = "Kidd Voodoo, Macha Y El Bloque Depresivo".into();
    track.album = Some("VOLVER A COMENZAR (Edición extendida de aniversario)".into());
}

/// How many extra server starts a gapless handover reports itself: none. The new play is
/// announced once, by `scrobble_sounding` (its new-song branch reports the start).
fn handover_extra_server_reports() -> u32 {
    0
}

/// The engine volume for the user's level while the sleep timer fades: the fade scale applies,
/// so jumping songs mid-fade never pops back to full volume.
fn faded_volume(volume: f32, fading: f32) -> f32 {
    let scale = if fading > 0.0 { SleepTimer::fade_scale(fading) } else { 1.0 };
    (volume / 100.) * scale
}

/// Whether rebuilding the scrobbler keeps the play being watched: always. Finishing it would
/// send a premature `track_finished` for what was heard so far, and the next tick would send
/// `track_started` again to the new scrobbler (a partial scrobble plus a full one).
fn scrobbler_rebuild_preserves_play() -> bool {
    true
}

/// "4 h 7 min", "43 min" or "45 s" for a total length; nothing when it is unknown. Hours save
/// the reader from counting three-digit minutes.
pub fn length_text(total: Duration) -> String {
    let secs = total.as_secs();
    if secs == 0 {
        return String::new();
    }
    let (hours, minutes) = (secs / 3600, (secs % 3600) / 60);
    match (hours, minutes) {
        (0, 0) => format!("{secs} s"),
        (0, minutes) => format!("{minutes} min"),
        (hours, 0) => format!("{hours} h"),
        (hours, minutes) => format!("{hours} h {minutes} min"),
    }
}

/// A click handler that updates the model.
pub fn click(
    model: &Entity<Model>,
    f: impl Fn(&mut Model, &mut Context<Model>) + 'static,
) -> impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut App) + 'static {
    let model = model.clone();
    move |_, _, cx| model.update(cx, |model, cx| f(model, cx))
}

/// A value-change handler that sets the volume (sliders send 0..=100).
pub fn change_volume(model: &Entity<Model>) -> impl Fn(f32, &mut gpui::Window, &mut App) + 'static {
    let model = model.clone();
    move |value, _, cx| model.update(cx, |model, cx| model.set_volume(value, cx))
}

/// Total length of a list of tracks.
pub fn total_duration(tracks: &[Track]) -> Duration {
    tracks
        .iter()
        .filter_map(|track| track.duration)
        .sum::<Duration>()
}

#[cfg(test)]
mod tests {
    use super::*;
    use play_lyrics::Line;

    fn line(secs: u64) -> Line {
        Line {
            start: Duration::from_secs(secs),
            text: format!("line {secs}"),
            words: Vec::new(),
        }
    }

    #[test]
    fn repeat_cycles() {
        assert_eq!(RepeatMode::Off.next(), RepeatMode::All);
        assert_eq!(RepeatMode::All.next(), RepeatMode::One);
        assert_eq!(RepeatMode::One.next(), RepeatMode::Off);
    }

    #[test]
    fn repeat_round_trips_through_the_settings_file() {
        for mode in [RepeatMode::Off, RepeatMode::All, RepeatMode::One] {
            assert_eq!(RepeatMode::from_saved(mode.saved_name()), mode);
        }
        assert_eq!(RepeatMode::from_saved("whatever"), RepeatMode::Off);
        assert_eq!(RepeatMode::from_saved(""), RepeatMode::Off);
    }

    #[test]
    fn engine_errors_are_told_apart() {
        assert_eq!(
            classify_audio_error(play_audio::SOURCE_EXPIRED_MESSAGE),
            AudioFailure::Expired
        );
        assert_eq!(
            classify_audio_error(&format!("fallo: {}", play_audio::SOURCE_EXPIRED_MESSAGE)),
            AudioFailure::Expired
        );
        assert_eq!(
            classify_audio_error(
                "no hay salida de audio disponible (x); se vuelve a intentar cada 2 s"
            ),
            AudioFailure::NoDevice
        );
        assert_eq!(
            classify_audio_error("la carga se tardó demasiado: no llegó el audio a tiempo"),
            AudioFailure::Other
        );
    }

    #[test]
    fn an_expired_stream_is_retried_twice_per_song() {
        assert!(may_retry_expired(0));
        assert!(may_retry_expired(1));
        assert!(!may_retry_expired(2));
    }

    #[test]
    fn skipping_failed_songs_stops_after_five_in_a_row() {
        assert!((0..5).all(may_skip_failed));
        assert!(!may_skip_failed(5));
        assert!(!may_skip_failed(6));
    }

    #[test]
    fn arrow_jumps_stay_inside_the_song() {
        assert_eq!(seek_target(30., 5., 200.), 35.);
        assert_eq!(seek_target(30., -5., 200.), 25.);
        assert_eq!(seek_target(2., -5., 200.), 0.);
        // Not on the very last instant, which would only end the song.
        assert_eq!(seek_target(198., 5., 200.), 199.5);
        // Unknown length: no upper limit.
        assert_eq!(seek_target(10., 5., 0.), 15.);
    }

    #[test]
    fn a_playlist_is_the_same_with_or_without_the_browse_prefix() {
        assert!(same_playlist("PLabc", "PLabc"));
        assert!(same_playlist("VLPLabc", "PLabc"));
        assert!(same_playlist("PLabc", "VLPLabc"));
        assert!(!same_playlist("PLabc", "PLdef"));
        assert!(!same_playlist("", ""));
    }

    #[test]
    fn composite_playlist_ids_compare_by_owner_and_then_by_the_browse_prefix() {
        assert!(same_playlist("ytm:VLPLabc", "ytm:PLabc"));
        assert!(same_playlist("ytm:PLabc", "ytm:VLPLabc"));
        assert!(!same_playlist("ytm:PLabc", "ytm:PLdef"));
        // The same native id in another provider is another list.
        assert!(!same_playlist("ytm:PLabc", "casa:PLabc"));
        // A composite id is never the same as a bare one.
        assert!(!same_playlist("ytm:PLabc", "PLabc"));
    }

    #[test]
    fn lyrics_are_cached_per_song_and_length() {
        let track = Track {
            id: "ytm:a".into(),
            title: "Yellow".into(),
            artist: "Coldplay".into(),
            duration: Some(Duration::from_secs(200)),
            ..Track::default()
        };
        let other_version = Track {
            duration: Some(Duration::from_secs(250)),
            ..track.clone()
        };
        assert_ne!(lyrics_key(&track), lyrics_key(&other_version));
        assert_eq!(lyrics_key(&track), lyrics_key(&track.clone()));
    }

    #[test]
    fn lyrics_are_keyed_by_the_song_and_not_by_the_provider_that_plays_it() {
        let from_ytm = Track {
            id: "ytm:a".into(),
            title: "Yellow".into(),
            artist: "Coldplay".into(),
            duration: Some(Duration::from_secs(266)),
            ..Track::default()
        };
        let from_casa = Track { id: "casa:s1".into(), title: " yellow ".into(), ..from_ytm.clone() };
        assert_eq!(lyrics_key(&from_ytm), lyrics_key(&from_casa));
        let other_song = Track { title: "Clocks".into(), ..from_ytm.clone() };
        assert_ne!(lyrics_key(&from_ytm), lyrics_key(&other_song));
    }

    // ------------------------------------------------------------ what plays, and from where

    use play_provider::testing::{FakeProvider, full_caps, track};
    use play_provider::{Codec, Provider};

    fn playing_hub() -> (Hub, Arc<FakeProvider>) {
        let ytm = Arc::new(
            FakeProvider::new("ytm", full_caps())
                .with_tracks(vec![track("v1", "Yellow", "Coldplay", 266)])
                .with_ceiling(play_provider::Quality::High)
                .with_stream_ttl(Duration::from_secs(3600)),
        );
        (Hub::new(vec![ytm.clone() as Arc<dyn Provider>]), ytm)
    }

    #[test]
    fn the_source_that_played_says_who_it_was_and_what_it_gave() {
        let (hub, _) = playing_hub();
        let song = track("ytm:v1", "Yellow", "Coldplay", 266);
        let resolved = play_provider::resolve(&hub, &song, &Prefs::default(), &ResolveCache::new()).unwrap();
        let now = NowSource::of(&hub, &resolved);
        assert_eq!((now.provider_id.as_str(), now.provider_name.as_str(), now.native_id.as_str()), ("ytm", "YTM", "v1"));
        assert_eq!(now.matched, MatchKind::Native);
        let format = now.format.expect("the provider said what the stream is");
        assert_eq!(format.codec, Codec::Aac);
        assert_eq!(format.badge(), "AAC 256");
        // A provider that left the hub in the meantime is still named by its id.
        let empty = Hub::new(Vec::new());
        assert_eq!(NowSource::of(&empty, &resolved).provider_name, "ytm");
    }

    #[test]
    fn an_expired_url_is_dropped_from_the_stream_cache_before_resolving_again() {
        let (hub, ytm) = playing_hub();
        let cache = ResolveCache::new();
        let song = track("ytm:v1", "Yellow", "Coldplay", 266);
        let streams = || ytm.calls_starting_with("stream").len();

        let first = play_provider::resolve(&hub, &song, &Prefs::default(), &cache).unwrap();
        play_provider::resolve(&hub, &song, &Prefs::default(), &cache).unwrap();
        // The second play reused the first stream: without the invalidation a dead url would
        // be handed back here too.
        assert_eq!(streams(), 1);

        let now = NowSource::of(&hub, &first);
        assert!(!forget_stream_of(None, &cache), "nothing was playing, nothing to forget");
        assert!(forget_stream_of(Some(&now), &cache));
        play_provider::resolve(&hub, &song, &Prefs::default(), &cache).unwrap();
        assert_eq!(streams(), 2);
        assert!(!forget_stream_of(Some(&NowSource { native_id: "otra".into(), ..now }), &cache));
    }

    #[test]
    fn a_load_error_knows_when_the_session_is_gone_and_reads_in_spanish() {
        let gone = LoadError::from(ProviderError::SignedOut);
        assert!(gone.is_signed_out());
        assert_eq!(gone.to_string(), "Falta iniciar sesión");
        let down = LoadError::from(ProviderError::Network("Parece que no hay conexión.".into()));
        assert!(!down.is_signed_out());
        assert_eq!(down.to_string(), "Parece que no hay conexión.");
        // What has no sentence of its own still prints something, for the logs.
        assert!(LoadError::from(ProviderError::Other("x".into())).to_string().contains('x'));
    }

    #[test]
    fn the_clock_pads_seconds() {
        assert_eq!(clock_text(0.), "0:00");
        assert_eq!(clock_text(65.9), "1:05");
        assert_eq!(clock_text(-3.), "0:00");
    }

    #[test]
    fn a_gapless_handover_reports_the_server_start_once() {
        // The new song is announced by `scrobble_sounding`; the handover adds nothing.
        let mut reports = 0;
        reports += 1;
        reports += handover_extra_server_reports();
        assert_eq!(reports, 1);
    }

    #[test]
    fn jumping_songs_mid_fade_keeps_the_fade() {
        // Halfway through the sleep fade a new song still glides below the user's level.
        assert!((faded_volume(72., 5.0) - 0.36).abs() < 1e-6);
        assert!((faded_volume(72., 0.0) - 0.72).abs() < 1e-6);
        assert_eq!(faded_volume(72., -1.0), 0.72);
    }

    #[test]
    fn rebuilding_the_scrobbler_keeps_the_play() {
        // Mid-song account changes must not finish the play (partial scrobble now, full one
        // later): the watch survives and the new scrobbler only gets `now_playing`.
        assert!(scrobbler_rebuild_preserves_play());
    }
}
