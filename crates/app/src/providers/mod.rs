//! The music providers the app is built with, and the words it uses to talk about them.
//!
//! The app holds one [`Hub`] of [`Provider`]s and only ever sees composite ids (`ytm:<id>`); see
//! [`play_provider::ids`]. The hub starts with [`YtMusicSource`] (id `ytm`), or [`FakeSource`]
//! (id `fake`) under `ATIC_PLAY_SOURCE=fake`; the servers and folders the user added are built by
//! [`build_source`] on a background thread and put in by the model, in the order of preference.
//!
//! Every call is blocking, and every call is made on a background thread: never from `render`.

mod fake;
mod ytmusic;

use std::sync::{Arc, OnceLock};

use play_external::ExternalHost;
use play_jellyfin::JellyfinProvider;
use play_local::{LocalConfig, LocalLibrary};
use play_provider::{
    Capabilities, Hub, Prefs, Provider, ProviderError, ProviderInfo, ProviderStatus, Track,
};
use play_subsonic::SubsonicProvider;

use crate::sources::{
    self, GainChoice, KIND_EXTERNAL, KIND_JELLYFIN, KIND_LOCAL, KIND_SUBSONIC, SourceConfig, SourceSettings,
};

pub use fake::FakeSource;
#[cfg(test)]
pub(crate) use ytmusic::map_error;
pub use ytmusic::YtMusicSource;

/// Id, kind and name of the YouTube Music provider.
pub const YTM_ID: &str = "ytm";
pub const YTM_KIND: &str = "ytmusic";

pub const FAKE_ID: &str = "fake";
pub const FAKE_KIND: &str = "fake";

/// Id and name of the read-only provider of the user's own imports. It has no settings entry:
/// it is built in, like YouTube Music, and its library lives in `imported.json`.
pub const IMPORTED_ID: &str = "imported";
pub const IMPORTED_NAME: &str = "Importadas";

// What the user reads when YouTube Music cannot answer. The adapter puts one of these in the
// error, so it never has to show the client's technical text.
const RATE_LIMITED_TEXT: &str =
    "YouTube Music está limitando las peticiones. Espera un momento y vuelve a intentarlo.";
const BLOCKED_TEXT: &str = "YouTube Music rechazó la conexión desde tu red; puede estar bloqueada o pidiendo una verificación. Prueba con otra red o más tarde.";
const TIMED_OUT_TEXT: &str = "YouTube Music tardó demasiado en responder. Prueba de nuevo en un momento.";
const OFFLINE_TEXT: &str = "Parece que no hay conexión. Revisa tu red y vuelve a intentarlo.";
const NO_ANSWER_TEXT: &str = "YouTube Music no respondió. Prueba de nuevo en un momento.";

/// `ATIC_PLAY_SOURCE=fake|yt`; `yt` when it is not set.
///
/// The real provider starts signed in when the keyring has a session. The app never sees the
/// cookies: they are read here, once, and only the client keeps them.
///
/// `ATIC_PLAY_ANONYMOUS=1` starts the real client without the session, for looking at the
/// signed-out UI without touching the account.
pub fn hub_from_env() -> Arc<Hub> {
    let provider: Arc<dyn Provider> = match std::env::var("ATIC_PLAY_SOURCE").as_deref() {
        Ok("fake") => Arc::new(FakeSource::new()),
        _ if std::env::var("ATIC_PLAY_ANONYMOUS").is_ok_and(|value| value == "1") => {
            log::info!("account: starting anonymous on purpose (ATIC_PLAY_ANONYMOUS)");
            Arc::new(YtMusicSource::new("es", "CL"))
        }
        _ => Arc::new(YtMusicSource::with_session("es", "CL")),
    };
    Arc::new(Hub::new(vec![provider]))
}

/// A fresh YouTube Music provider with whatever session the keyring has right now. Used after a
/// login, so the app can swap it into the hub without restarting.
pub fn signed_ytm(language: &str, region: &str) -> Arc<dyn Provider> {
    Arc::new(YtMusicSource::with_session(language, region))
}

/// A fresh YouTube Music provider with no session: after a logout, or when the session died.
pub fn anonymous_ytm(language: &str, region: &str) -> Arc<dyn Provider> {
    Arc::new(YtMusicSource::new(language, region))
}

// ---------------------------------------------------------------- the sources the user added

/// A source the user added, built: the provider the hub uses and, by kind, the handle the app
/// keeps to change it while it runs.
pub struct Built {
    pub provider: Arc<dyn Provider>,
    pub subsonic: Option<Arc<SubsonicProvider>>,
    pub jellyfin: Option<Arc<JellyfinProvider>>,
    pub external: Option<Arc<play_external::ExternalProvider>>,
    pub local: Option<Arc<LocalLibrary>>,
}

impl Built {
    fn plain(provider: Arc<dyn Provider>) -> Self {
        Self { provider, subsonic: None, jellyfin: None, external: None, local: None }
    }
}

/// A source that exists but cannot be used yet (no secret saved, the keyring could not be read):
/// it sits in the hub with no capabilities, so no page picks it and no song is asked of it, and
/// the sources sheet says why.
pub struct UnusableSource {
    info: ProviderInfo,
    status: ProviderStatus,
}

impl UnusableSource {
    pub fn new(id: &str, kind: &str, name: &str, status: ProviderStatus) -> Self {
        Self {
            info: ProviderInfo {
                id: id.to_string(),
                kind: kind.to_string(),
                name: name.to_string(),
                capabilities: Capabilities::default(),
            },
            status,
        }
    }
}

impl Provider for UnusableSource {
    fn info(&self) -> ProviderInfo {
        self.info.clone()
    }

    fn status(&self) -> ProviderStatus {
        self.status
    }
}

/// The host of the external adapters, owned once per run. The adapters folder, their private
/// data and the consent file all live next to the settings (see [`crate::settings`]). It starts
/// with the sandbox the user chose in the settings: sandbox when available, unless turned off.
pub fn external_host() -> &'static ExternalHost {
    static HOST: OnceLock<ExternalHost> = OnceLock::new();
    HOST.get_or_init(|| {
        let host = ExternalHost::new(
            &crate::settings::external_adapters_dir(),
            &crate::settings::external_data_dir(),
            &crate::settings::external_consent_path(),
        );
        if crate::settings::sandbox_off() {
            host.set_sandbox_mode(play_external::SandboxMode::Off);
        }
        host
    })
}

/// Makes the read-only provider of the user's own imports from `dir/imported.json`. A missing
/// or damaged file is an empty library, never an error: the import writes it again. Blocking
/// (a file read): call it on a background thread, never from `render`.
pub fn build_imported(dir: &std::path::Path) -> std::sync::Arc<play_import::ImportedProvider> {
    let library = play_import::load(dir).unwrap_or_else(|error| {
        log::warn!("imported library: {error}; starting empty");
        play_import::ImportedLibrary::empty(play_import::ImportSource::Unknown)
    });
    std::sync::Arc::new(
        play_import::ImportedProvider::new(IMPORTED_ID, IMPORTED_NAME, library)
            .expect("the built-in import id is valid"),
    )
}

/// Makes the provider of a source from what is kept. Blocking: it reads the keyring (Subsonic,
/// Jellyfin) or the index file (local), or shakes hands with an adapter (external), so it runs on
/// a background thread. A missing secret is a signed-out source, not an error; neither the secret
/// nor the error text of the keyring is logged.
pub fn build_source(config: &SourceConfig, gain: GainChoice) -> Built {
    match &config.settings {
        SourceSettings::Subsonic(kept) => {
            let secret = match play_account::load_provider_secret(&config.id) {
                Ok(Some(secret)) => secret,
                Ok(None) => {
                    log::info!("source {}: no secret saved yet", config.id);
                    return unusable(config, KIND_SUBSONIC, ProviderStatus::SignedOut);
                }
                Err(_) => {
                    log::warn!("source {}: the keyring could not be read", config.id);
                    return unusable(config, KIND_SUBSONIC, ProviderStatus::Unavailable);
                }
            };
            let subsonic_config = sources::subsonic_config(kept, secret.expose());
            match SubsonicProvider::new(&config.id, &config.name, subsonic_config) {
                Ok(provider) => {
                    let provider = Arc::new(provider);
                    Built {
                        provider: provider.clone(),
                        subsonic: Some(provider),
                        jellyfin: None,
                        external: None,
                        local: None,
                    }
                }
                Err(error) => {
                    log::warn!("source {}: could not start ({error})", config.id);
                    unusable(config, KIND_SUBSONIC, ProviderStatus::Unavailable)
                }
            }
        }
        SourceSettings::Jellyfin(kept) => {
            // An empty password is a real login on home servers without one; the keyring refuses
            // empty secrets, so "nothing saved" also means "try without a password" and the
            // server itself says whether that works.
            let secret = match play_account::load_provider_secret(&config.id) {
                Ok(secret) => secret.map(|secret| secret.expose().to_string()).unwrap_or_default(),
                Err(_) => {
                    log::warn!("source {}: the keyring could not be read", config.id);
                    return unusable(config, KIND_JELLYFIN, ProviderStatus::Unavailable);
                }
            };
            let jellyfin_config = sources::jellyfin_config(&config.id, kept, &secret);
            match JellyfinProvider::new(&config.id, &config.name, jellyfin_config) {
                Ok(provider) => {
                    let provider = Arc::new(provider);
                    Built {
                        provider: provider.clone(),
                        subsonic: None,
                        jellyfin: Some(provider),
                        external: None,
                        local: None,
                    }
                }
                Err(error) => {
                    log::warn!("source {}: could not start ({error})", config.id);
                    unusable(config, KIND_JELLYFIN, ProviderStatus::Unavailable)
                }
            }
        }
        SourceSettings::External(_) => build_external_source(config, external_host()),
        SourceSettings::Local(kept) => {
            let mut local = LocalConfig::new(kept.paths(), crate::settings::local_index_path(&config.id));
            local.provider_id = config.id.clone();
            local.name = config.name.clone();
            local.gain_mode = gain.local();
            let library = Arc::new(LocalLibrary::open(local));
            Built { provider: library.clone(), subsonic: None, jellyfin: None, external: None, local: Some(library) }
        }
    }
}

/// Makes the provider of an approved external adapter. Anything but an approval that covers the
/// manifest and hash of right now is a source that cannot be used yet — never a start: the rule
/// lives in [`sources::may_start_adapter`] and is tested there.
pub fn build_external_source(config: &SourceConfig, host: &ExternalHost) -> Built {
    let summary = external_summary_of(host, &config.id);
    if !sources::may_start_adapter(&summary) {
        if summary.hash_changed {
            log::info!("source {}: the adapter changed since the approval", config.id);
        }
        let status = match sources::ExternalState::of(&summary) {
            sources::ExternalState::Invalid(_) => ProviderStatus::Unavailable,
            _ => ProviderStatus::SignedOut,
        };
        return unusable(config, KIND_EXTERNAL, status);
    }
    match host.activate(&config.id) {
        Ok(provider) => Built {
            provider: provider.clone(),
            subsonic: None,
            jellyfin: None,
            external: Some(provider),
            local: None,
        },
        Err(error) => {
            // `activate` only runs an approved adapter; a stale approval is revoked there.
            log::warn!("source {}: the adapter could not start ({})", config.id, error.log_detail());
            let status = match error {
                play_external::ExternalError::ConsentRequired | play_external::ExternalError::HashChanged => {
                    ProviderStatus::SignedOut
                }
                _ => ProviderStatus::Unavailable,
            };
            unusable(config, KIND_EXTERNAL, status)
        }
    }
}

/// What the sheet knows about one adapter of the host, for [`sources::ExternalState`].
pub fn external_summary_of(host: &ExternalHost, id: &str) -> sources::ExternalSummary {
    let discovered = host.discover().into_iter().find(|adapter| adapter.manifest.provider_id == id);
    let Some(discovered) = discovered else {
        return sources::ExternalSummary {
            id: id.to_string(),
            problem: Some("el adaptador ya no está en la carpeta".to_string()),
            ..sources::ExternalSummary::default()
        };
    };
    let active = host.is_active(id);
    let (running, disabled, crashed) = host
        .active_provider(id)
        .map(|provider| {
            use play_external::SupervisorState;
            match provider.supervisor_state() {
                SupervisorState::Running => (true, false, false),
                SupervisorState::Disabled => (false, true, false),
                SupervisorState::Crashed => (false, false, true),
                SupervisorState::Idle => (false, false, false),
            }
        })
        .unwrap_or((false, false, false));
    sources::ExternalSummary {
        id: id.to_string(),
        name: discovered.manifest.name.clone(),
        version: discovered.manifest.version.clone(),
        approved: discovered.approved,
        active,
        running,
        disabled,
        crashed,
        hash_changed: discovered.hash_changed,
        problem: discovered.problem,
    }
}

fn unusable(config: &SourceConfig, kind: &str, status: ProviderStatus) -> Built {
    Built::plain(Arc::new(UnusableSource::new(&config.id, kind, &config.name, status)))
}

/// A hub with `providers` in the order of preference of `prefs`.
pub fn hub_in_order(mut providers: Vec<Arc<dyn Provider>>, prefs: &Prefs) -> Hub {
    let known: Vec<String> = providers.iter().map(|provider| provider.info().id).collect();
    let order = sources::effective_order(prefs, &known);
    providers.sort_by_key(|provider| {
        let id = provider.info().id;
        order.iter().position(|listed| *listed == id).unwrap_or(usize::MAX)
    });
    Hub::new(providers)
}

/// Whether the provider is one of the two that carry the account.
pub fn has_account(info: &ProviderInfo) -> bool {
    info.kind == YTM_KIND || info.kind == FAKE_KIND
}

/// What a source that carries no account says when it refuses its credentials. The error stays
/// about that source: only the account's own `SignedOut` means that the session expired, and the
/// app answers that one by signing the account out.
pub fn foreign_error(error: ProviderError) -> ProviderError {
    match error {
        ProviderError::SignedOut => ProviderError::Unavailable(
            "esta fuente no aceptó tus datos de acceso. Revísalos en «Fuentes de música»".to_string(),
        ),
        other => other,
    }
}

/// Whether this kind of provider is a folder of files (its songs are not "liked", they are all
/// the songs).
pub fn is_local(info: &ProviderInfo) -> bool {
    info.kind == KIND_LOCAL
}

// ---------------------------------------------------------------- choosing a provider

/// The first provider of the hub, in its order, that can do `wants`: the one the pages with no
/// composite id behind them (home) use. The library and the search choose their sources by
/// themselves.
pub fn first_with(hub: &Hub, wants: impl Fn(&Capabilities) -> bool) -> Result<String, ProviderError> {
    hub.infos()
        .into_iter()
        .find(|info| wants(&info.capabilities))
        .map(|info| info.id)
        .ok_or(ProviderError::Unsupported)
}

pub fn catalog_provider(hub: &Hub) -> Result<String, ProviderError> {
    first_with(hub, |caps| caps.catalog)
}

/// The provider that has the account the rail and the account sheet show: YouTube Music, or the
/// fake catalog that stands in for it.
pub fn account_provider(hub: &Hub) -> Option<Arc<dyn Provider>> {
    hub.providers()
        .iter()
        .find(|provider| has_account(&provider.info()))
        .cloned()
}

/// Whether the hub is the made-up catalog: nothing of it is worth remembering between runs.
pub fn is_fake(hub: &Hub) -> bool {
    hub.by_id(FAKE_ID).is_some()
}

// ---------------------------------------------------------------- words

/// A sentence for the reader out of an error, when it is one the app can explain. `None` for
/// what carries no sentence of its own (`Other`), so each place picks its own generic one.
pub fn friendly(error: &ProviderError) -> Option<String> {
    match error {
        ProviderError::SignedOut | ProviderError::Unsupported | ProviderError::NotFound => {
            Some(error.to_string())
        }
        ProviderError::Network(detail) | ProviderError::Unavailable(detail) => Some(sentence(detail)),
        ProviderError::Other(_) => None,
    }
}

/// The detail of an error as a sentence: capitalized, with a full stop. The details that the
/// YouTube Music adapter writes already are.
fn sentence(detail: &str) -> String {
    let detail = detail.trim();
    let mut chars = detail.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    let mut text: String = first.to_uppercase().chain(chars).collect();
    if !text.ends_with(['.', '!', '?']) {
        text.push('.');
    }
    text
}

/// The same for a message that is only text, like the ones of the audio engine.
pub fn friendly_text(error: &str) -> Option<&'static str> {
    let detail = error.to_lowercase();
    let offline = [
        "connect",
        "dns",
        "network",
        "timed out",
        "timeout",
        "offline",
        "unreachable",
        "reset",
        "eof",
    ];
    if offline.iter().any(|needle| detail.contains(needle)) {
        Some(OFFLINE_TEXT)
    } else if detail.contains("http") || detail.contains("status") {
        Some(NO_ANSWER_TEXT)
    } else {
        None
    }
}

// ---------------------------------------------------------------- lyrics

/// Synced lyrics from the provider that owns `track`, when it has them. Anything else — it
/// cannot, it has none, it failed — is `None`, and the caller goes to LRCLIB.
pub fn synced_lyrics(hub: &Hub, track: &Track) -> Option<play_lyrics::Lyrics> {
    match hub.lyrics_lrc(&track.id) {
        Ok(lrc) => {
            let lines = play_lyrics::parse_lrc(&lrc);
            (!lines.is_empty()).then_some(play_lyrics::Lyrics::Synced(lines))
        }
        Err(ProviderError::Unsupported | ProviderError::NotFound) => None,
        Err(error) => {
            log::debug!("lyrics of {} from its provider failed: {error}", track.id);
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use play_provider::testing::{FakeProvider, full_caps, track};
    use play_provider::{ProviderInfo, StreamRequest, ids};
    use std::sync::Mutex;

    #[test]
    fn errors_have_a_sentence_in_spanish() {
        let rate = friendly(&ProviderError::Unavailable(RATE_LIMITED_TEXT.into()));
        let blocked = friendly(&ProviderError::Unavailable(BLOCKED_TEXT.into()));
        let slow = friendly(&ProviderError::Network(TIMED_OUT_TEXT.into()));
        let offline = friendly(&ProviderError::Network(OFFLINE_TEXT.into()));
        // The sentences the adapter writes come out as they are.
        assert_eq!(rate.as_deref(), Some(RATE_LIMITED_TEXT));
        assert_eq!(blocked.as_deref(), Some(BLOCKED_TEXT));
        assert_eq!(slow.as_deref(), Some(TIMED_OUT_TEXT));
        assert_eq!(offline.as_deref(), Some(OFFLINE_TEXT));
        // ...and they are told apart.
        let all = [rate, blocked, slow, offline];
        for (a, i) in all.iter().zip(0..) {
            for b in all.iter().skip(i + 1) {
                assert_ne!(a, b);
            }
        }
        assert!(all[0].as_deref().unwrap().contains("limitando"));
        assert!(all[1].as_deref().unwrap().contains("rechazó"));
        assert!(all[2].as_deref().unwrap().contains("tardó"));
        assert!(all[3].as_deref().unwrap().contains("conexión"));

        assert_eq!(friendly(&ProviderError::SignedOut).as_deref(), Some("Falta iniciar sesión"));
        assert_eq!(friendly(&ProviderError::NotFound).as_deref(), Some("No se encontró"));
        assert_eq!(
            friendly(&ProviderError::Unsupported).as_deref(),
            Some("Este servicio no permite esto")
        );
        // What the app does not know how to explain stays `None`.
        assert_eq!(friendly(&ProviderError::Other("algo raro".into())), None);
    }

    #[test]
    fn a_detail_from_another_provider_reads_as_a_sentence() {
        assert_eq!(
            friendly(&ProviderError::Unavailable("el servidor respondió con un error (500)".into())).as_deref(),
            Some("El servidor respondió con un error (500).")
        );
        assert_eq!(sentence("  ya es una frase. "), "Ya es una frase.");
        assert_eq!(sentence(""), "");
        assert_eq!(sentence("¿Seguro?"), "¿Seguro?");
    }

    #[test]
    fn another_source_refusing_its_credentials_is_not_a_session_that_expired() {
        let refused = foreign_error(ProviderError::SignedOut);
        assert!(!refused.is_signed_out());
        assert!(friendly(&refused).unwrap().starts_with("Esta fuente no aceptó tus datos"));
        // Anything else goes through as it came.
        assert_eq!(foreign_error(ProviderError::NotFound), ProviderError::NotFound);
        assert_eq!(foreign_error(ProviderError::Network("x".into())), ProviderError::Network("x".into()));
    }

    #[test]
    fn engine_messages_get_a_sentence_only_when_they_are_about_the_connection() {
        assert_eq!(friendly_text("network error: dns lookup failed"), Some(OFFLINE_TEXT));
        assert_eq!(friendly_text("HTTP 500"), Some(NO_ANSWER_TEXT));
        assert_eq!(friendly_text("something odd happened"), None);
    }

    // ------------------------------------------------------------ the hub of the app

    /// Remembers the native ids it is asked about, as a provider that is not the fake one.
    struct Recorder {
        id: &'static str,
        calls: Mutex<Vec<String>>,
    }

    impl Recorder {
        fn new(id: &'static str) -> Arc<Self> {
            Arc::new(Self { id, calls: Mutex::default() })
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }

        fn note(&self, call: String) {
            self.calls.lock().unwrap().push(call);
        }
    }

    impl Provider for Recorder {
        fn info(&self) -> ProviderInfo {
            ProviderInfo {
                id: self.id.into(),
                kind: "recorder".into(),
                name: self.id.to_uppercase(),
                capabilities: full_caps(),
            }
        }

        fn home(&self) -> Result<Vec<play_provider::Shelf>, ProviderError> {
            Ok(vec![play_provider::Shelf {
                title: "Hoy".into(),
                cards: vec![
                    play_provider::Card::Song(track("t1", "Yellow", "Coldplay", 266)),
                    play_provider::Card::Playlist(play_provider::PlaylistCard {
                        id: "VLpl1".into(),
                        title: "Mix".into(),
                        ..Default::default()
                    }),
                ],
            }])
        }

        fn up_next(&self, track_id: &str) -> Result<Vec<Track>, ProviderError> {
            self.note(format!("up_next:{track_id}"));
            Ok(vec![track(track_id, "Yellow", "Coldplay", 266), track("t2", "Clocks", "Coldplay", 307)])
        }

        fn stream(&self, native_id: &str, _: &StreamRequest) -> Result<play_provider::StreamInfo, ProviderError> {
            self.note(format!("stream:{native_id}"));
            Ok(play_provider::StreamInfo::http(format!("https://{}/{native_id}", self.id)))
        }

        fn lyrics_lrc(&self, native_id: &str) -> Result<String, ProviderError> {
            self.note(format!("lyrics:{native_id}"));
            match native_id {
                "t1" => Ok("[00:01.00]Look at the stars\n[00:05.50]Look how they shine".into()),
                "empty" => Ok("no hay marcas de tiempo".into()),
                "broken" => Err(ProviderError::Network("x".into())),
                _ => Err(ProviderError::NotFound),
            }
        }

        fn set_liked(&self, native_id: &str, liked: bool) -> Result<(), ProviderError> {
            self.note(format!("like:{native_id}:{liked}"));
            Ok(())
        }

        fn add_to_playlist(&self, playlist_id: &str, native_id: &str) -> Result<(), ProviderError> {
            self.note(format!("add:{playlist_id}:{native_id}"));
            Ok(())
        }

        fn create_playlist(&self, title: &str, native_id: &str) -> Result<String, ProviderError> {
            self.note(format!("create:{title}:{native_id}"));
            Ok("PLnew".into())
        }
    }

    fn two() -> (Arc<Recorder>, Arc<Recorder>, Hub) {
        let (ytm, casa) = (Recorder::new("ytm"), Recorder::new("casa"));
        let hub = Hub::new(vec![ytm.clone(), casa.clone()]);
        (ytm, casa, hub)
    }

    #[test]
    fn pages_without_an_id_use_the_first_provider_with_the_capability() {
        let (_, _, hub) = two();
        assert_eq!(catalog_provider(&hub).unwrap(), "ytm");
        assert_eq!(first_with(&hub, |caps| caps.library).unwrap(), "ytm");
        let no_library = Hub::new(vec![
            Arc::new(FakeProvider::new("ytm", play_provider::testing::catalog_caps())),
            Arc::new(FakeProvider::new("casa", full_caps())),
        ]);
        assert_eq!(catalog_provider(&no_library).unwrap(), "ytm");
        assert_eq!(first_with(&no_library, |caps| caps.library).unwrap(), "casa");
        assert_eq!(first_with(&no_library, |caps| caps.history).unwrap(), "casa");
        let none = Hub::new(Vec::new());
        assert_eq!(catalog_provider(&none), Err(ProviderError::Unsupported));
    }

    #[test]
    fn the_account_belongs_to_ytm_or_the_fake_catalog_and_to_nothing_else() {
        let (_, _, hub) = two();
        assert!(account_provider(&hub).is_none());
        assert!(!is_fake(&hub));
        let fake = Hub::new(vec![Arc::new(FakeSource::new())]);
        assert_eq!(account_provider(&fake).unwrap().info().id, FAKE_ID);
        assert!(is_fake(&fake));
        let real = Hub::new(vec![Arc::new(ytmusic_without_client())]);
        assert_eq!(account_provider(&real).unwrap().info().kind, YTM_KIND);
    }

    fn ytmusic_without_client() -> YtMusicSource {
        YtMusicSource::unavailable_for_tests()
    }

    #[test]
    fn what_comes_from_a_page_plays_likes_and_saves_with_the_right_native_id() {
        let (ytm, casa, hub) = two();
        // The ids the pages hold are the composite ones the hub gave them.
        let shelves = hub.home(&catalog_provider(&hub).unwrap()).unwrap();
        let song = match &shelves[0].cards[0] {
            play_provider::Card::Song(song) => song.clone(),
            other => panic!("{other:?}"),
        };
        let list = match &shelves[0].cards[1] {
            play_provider::Card::Playlist(list) => list.clone(),
            other => panic!("{other:?}"),
        };
        assert_eq!((song.id.as_str(), list.id.as_str()), ("ytm:t1", "ytm:VLpl1"));

        // Play: the radio and the stream.
        let radio = hub.up_next(&song.id).unwrap();
        assert_eq!(radio[1].id, "ytm:t2");
        let resolved = play_provider::resolve(
            &hub,
            &song,
            &play_provider::Prefs::default(),
            &play_provider::ResolveCache::new(),
        )
        .unwrap();
        assert_eq!((resolved.provider.as_str(), resolved.native_id.as_str()), ("ytm", "t1"));
        assert_eq!(resolved.stream.url(), Some("https://ytm/t1"));

        // Like, add to a playlist, create one.
        hub.set_liked(&song.id, true).unwrap();
        hub.add_to_playlist(&list.id, &song.id).unwrap();
        assert_eq!(hub.create_playlist("Nueva", &song.id).unwrap(), "ytm:PLnew");

        assert_eq!(
            ytm.calls(),
            ["up_next:t1", "stream:t1", "like:t1:true", "add:VLpl1:t1", "create:Nueva:t1"]
        );
        assert!(casa.calls().is_empty(), "the other provider must not hear about it");
    }

    #[test]
    fn a_song_of_another_provider_goes_to_its_owner() {
        let (ytm, casa, hub) = two();
        hub.set_liked("casa:s9", false).unwrap();
        assert_eq!(casa.calls(), ["like:s9:false"]);
        assert!(ytm.calls().is_empty());
        // Mixing owners in a playlist is refused, not sent to the wrong service.
        assert_eq!(hub.add_to_playlist("ytm:pl", "casa:s9"), Err(ProviderError::Unsupported));
        // An old id with no prefix cannot be routed: the session restore adds it first.
        assert_eq!(hub.set_liked("dQw4w9WgXcQ", true), Err(ProviderError::NotFound));
    }

    #[test]
    fn playback_falls_back_to_the_next_provider_when_the_owner_fails() {
        let ytm = Arc::new(FakeProvider::new("ytm", full_caps()));
        let casa = Arc::new(
            FakeProvider::new("casa", full_caps())
                .with_tracks(vec![play_provider::testing::track("s1", "Yellow", "Coldplay", 266)]),
        );
        ytm.fail("stream", ProviderError::Unavailable("sin servicio".into()));
        let hub = Hub::new(vec![ytm.clone(), casa.clone()]);
        let song = play_provider::testing::track("ytm:v1", "Yellow", "Coldplay", 266);
        let resolved = play_provider::resolve(
            &hub,
            &song,
            &play_provider::Prefs::default(),
            &play_provider::ResolveCache::new(),
        )
        .unwrap();
        assert_eq!(resolved.provider, "casa");
        assert_eq!(resolved.native_id, "s1");
        assert_eq!(resolved.matched, play_provider::MatchKind::Metadata);
        assert_eq!(ids::provider_of(&song.id), Some("ytm"));

        // With the fallback off the user hears about the owner's failure instead.
        let mut prefs = play_provider::Prefs::default();
        prefs.audio.fallback = false;
        let error = play_provider::resolve(&hub, &song, &prefs, &play_provider::ResolveCache::new()).unwrap_err();
        assert_eq!(error, ProviderError::Unavailable("sin servicio".into()));
        assert_eq!(friendly(&error).as_deref(), Some("Sin servicio."));
    }

    #[test]
    fn lyrics_come_from_the_owner_first_and_any_failure_means_lrclib() {
        let (_, casa, hub) = two();
        let song = |id: &str| play_provider::testing::track(id, "Yellow", "Coldplay", 266);
        match synced_lyrics(&hub, &song("ytm:t1")) {
            Some(play_lyrics::Lyrics::Synced(lines)) => {
                assert_eq!(lines.len(), 2);
                assert_eq!(lines[1].text, "Look how they shine");
            }
            other => panic!("{other:?}"),
        }
        assert!(synced_lyrics(&hub, &song("ytm:nope")).is_none(), "NotFound");
        assert!(synced_lyrics(&hub, &song("ytm:broken")).is_none(), "a failure");
        assert!(synced_lyrics(&hub, &song("ytm:empty")).is_none(), "text that is not LRC");
        assert!(synced_lyrics(&hub, &song("sin-prefijo")).is_none(), "an id that cannot be routed");
        let unsupported = Hub::new(vec![Arc::new(FakeSource::new())]);
        assert!(synced_lyrics(&unsupported, &song("fake:fake-track-0")).is_none(), "Unsupported");
        assert!(casa.calls().is_empty());
    }

    #[test]
    fn replacing_ytm_after_a_login_keeps_the_rest_of_the_hub() {
        let (_, casa, hub) = two();
        let hub = Arc::new(hub);
        let in_flight = hub.clone();
        let newer = Recorder::new("ytm");
        let swapped = Arc::new(hub.replacing(newer.clone()));
        assert!(Arc::ptr_eq(swapped.by_id("ytm").unwrap(), &(newer.clone() as Arc<dyn Provider>)));
        assert!(Arc::ptr_eq(swapped.by_id("casa").unwrap(), &(casa as Arc<dyn Provider>)));
        // The call that was already running finishes on the provider it started with.
        assert!(!Arc::ptr_eq(in_flight.by_id("ytm").unwrap(), swapped.by_id("ytm").unwrap()));
        swapped.set_liked("ytm:t1", true).unwrap();
        assert_eq!(newer.calls(), ["like:t1:true"]);
    }

    // ------------------------------------------------------------ the sources the user added

    #[test]
    fn the_hub_follows_the_order_of_preference() {
        let make = |ids: &[&str]| -> Vec<Arc<dyn Provider>> {
            ids.iter().map(|id| Arc::new(FakeProvider::new(id, full_caps())) as Arc<dyn Provider>).collect()
        };
        let ids = |hub: &Hub| hub.infos().into_iter().map(|info| info.id).collect::<Vec<_>>();
        let mut prefs = Prefs::default();
        assert_eq!(ids(&hub_in_order(make(&["ytm", "casa", "disco"]), &prefs)), ["ytm", "casa", "disco"]);
        prefs.audio.order = vec!["disco".into(), "ytm".into()];
        assert_eq!(ids(&hub_in_order(make(&["ytm", "casa", "disco"]), &prefs)), ["disco", "ytm", "casa"]);
        // A disabled source is simply not in the list it is given.
        assert_eq!(ids(&hub_in_order(make(&["ytm", "disco"]), &prefs)), ["disco", "ytm"]);
    }

    #[test]
    fn installing_a_folder_never_approves_nor_starts_it() {
        let root = std::env::temp_dir().join(format!("atic-play-install-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let src = root.join("src");
        let adapters = root.join("adapters");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("run.sh"), "#!/bin/sh\nexit 0\n").unwrap();
        let hash = play_external::sha256_of(&src.join("run.sh")).unwrap();
        let manifest = serde_json::json!({
            "providerId": "demo",
            "name": "Demo",
            "version": "1.0",
            "apiVersion": "1.0",
            "entry": {"command": "run.sh"},
            "capabilities": [],
            "sha256": hash,
        });
        std::fs::write(src.join("provider.json"), serde_json::to_string(&manifest).unwrap()).unwrap();
        let host = ExternalHost::new(&adapters, &root.join("data"), &root.join("consent.json"));
        let installed = host.install(&src, false).unwrap();
        assert_eq!(installed.provider_id, "demo");
        // The install copied the folder, but approved nothing and started nothing: the card
        // asks for consent first and the hub rule refuses to start it.
        let summary = external_summary_of(&host, "demo");
        assert!(!summary.approved);
        assert!(!sources::may_start_adapter(&summary));
        assert_eq!(sources::ExternalState::of(&summary), sources::ExternalState::Unverified);
        assert!(!host.is_active("demo"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_source_that_cannot_be_used_yet_is_in_the_hub_but_no_page_picks_it() {        let casa = UnusableSource::new("casa", KIND_SUBSONIC, "Casa", ProviderStatus::SignedOut);
        let hub = Hub::new(vec![Arc::new(casa)]);
        let entry = &hub.entries()[0];
        assert_eq!(entry.status, ProviderStatus::SignedOut);
        assert_eq!(entry.info.kind, KIND_SUBSONIC);
        assert_eq!(catalog_provider(&hub), Err(ProviderError::Unsupported));
        assert_eq!(first_with(&hub, |caps| caps.library), Err(ProviderError::Unsupported));
        assert!(account_provider(&hub).is_none());
        assert_eq!(hub.home("casa"), Err(ProviderError::Unsupported));
    }

    #[test]
    fn a_jellyfin_source_builds_without_a_secret_as_signed_out() {
        let config = SourceConfig {
            id: "jelly-prueba".into(),
            name: "Jelly".into(),
            settings: SourceSettings::Jellyfin(sources::JellyfinSettings {
                base_url: "https://jelly.example.org".into(),
                username: "ana".into(),
                ..sources::JellyfinSettings::default()
            }),
        };
        // The keyring has no secret for this id in the tests: the source still builds, with an
        // empty password, and the server itself says whether that works.
        let built = build_source(&config, GainChoice::Track);
        let info = built.provider.info();
        assert_eq!((info.id.as_str(), info.kind.as_str()), ("jelly-prueba", KIND_JELLYFIN));
        assert!(info.capabilities.catalog);
        assert!(built.jellyfin.is_some() && built.subsonic.is_none());
    }

    #[test]
    fn a_local_source_opens_without_scanning_and_keeps_its_id_and_name() {
        let config = SourceConfig {
            id: "prueba-no-existe".into(),
            name: "Mi música".into(),
            settings: SourceSettings::Local(sources::LocalSettings { folders: vec!["/no/existe".into()] }),
        };
        let built = build_source(&config, GainChoice::Track);
        let info = built.provider.info();
        assert_eq!((info.id.as_str(), info.kind.as_str(), info.name.as_str()), ("prueba-no-existe", "local", "Mi música"));
        assert!(info.capabilities.catalog && info.capabilities.stream);
        let library = built.local.expect("the handle to rescan it");
        assert_eq!(library.roots().len(), 1);
        assert!(built.subsonic.is_none());
        assert!(is_local(&info) && !has_account(&info));
    }

    #[test]
    fn the_imported_library_loads_from_disk_and_reads_without_playing() {
        let dir = std::env::temp_dir().join(format!("atic-play-imported-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // No file yet: an empty library, never an error.
        let empty = build_imported(&dir);
        let info = empty.info();
        assert_eq!((info.id.as_str(), info.kind.as_str(), info.name.as_str()), (IMPORTED_ID, play_import::KIND, IMPORTED_NAME));
        assert!(info.capabilities.library && !info.capabilities.stream && !info.capabilities.write);
        assert!(!has_account(&info) && !is_local(&info));
        assert!(empty.library_playlists().unwrap().is_empty());

        // A saved import loads and serves read-only.
        let mut library = play_import::ImportedLibrary::empty(play_import::ImportSource::SpotifyApi);
        library.playlists.push(play_import::ImportedPlaylist {
            id: "spotifyplaylistid000001".into(),
            name: "Mix".into(),
            snapshot_id: None,
            metadata_only: false,
            tracks: vec![play_import::ImportedTrack {
                title: "Yellow".into(),
                artists: vec!["Coldplay".into()],
                album: None,
                duration_ms: Some(266_000),
                isrc: Some("GBAYE0000001".into()),
                mbid: None,
                source_uri: Some("spotify:track:abc".into()),
            }],
        });
        play_import::save(&dir, &library).unwrap();
        let provider = build_imported(&dir);
        assert_eq!(provider.track_count(), 1);
        let playlists = provider.library_playlists().unwrap();
        assert_eq!(playlists.len(), 1);
        let songs = provider.playlist(&playlists[0].id).unwrap();
        assert_eq!(songs[0].isrc.as_deref(), Some("GBAYE0000001"));
        assert_eq!(
            provider.stream("x", &play_provider::StreamRequest::default()),
            Err(play_provider::ProviderError::Unsupported),
            "imports never play: the resolver matches them with the sources that do"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
