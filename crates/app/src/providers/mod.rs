//! The music providers the app is built with, and the words it uses to talk about them.
//!
//! The app holds one [`Hub`] of [`Provider`]s and only ever sees composite ids (`ytm:<id>`); see
//! [`play_provider::ids`]. Today the hub has one provider: [`YtMusicSource`] (id `ytm`), or
//! [`FakeSource`] (id `fake`) under `ATIC_PLAY_SOURCE=fake`.
//!
//! Every call is blocking, and every call is made on a background thread: never from `render`.

mod fake;
mod ytmusic;

use std::sync::Arc;

use play_provider::{Capabilities, Hub, Provider, ProviderError, Track};

pub use fake::FakeSource;
#[cfg(test)]
pub(crate) use ytmusic::map_error;
pub use ytmusic::YtMusicSource;

/// Id, kind and name of the YouTube Music provider.
pub const YTM_ID: &str = "ytm";
pub const YTM_KIND: &str = "ytmusic";

pub const FAKE_ID: &str = "fake";
pub const FAKE_KIND: &str = "fake";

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

// ---------------------------------------------------------------- choosing a provider

/// The provider that the pages with no composite id behind them (home, search, library) use:
/// the first of the hub, in its order, that can do `wants`. Choosing another one is a job for
/// the UI that comes with more than one provider.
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

pub fn library_provider(hub: &Hub) -> Result<String, ProviderError> {
    first_with(hub, |caps| caps.library)
}

pub fn history_provider(hub: &Hub) -> Result<String, ProviderError> {
    first_with(hub, |caps| caps.history)
}

/// The provider that has the account the rail and the account sheet show: YouTube Music, or the
/// fake catalog that stands in for it.
pub fn account_provider(hub: &Hub) -> Option<Arc<dyn Provider>> {
    hub.providers()
        .iter()
        .find(|provider| {
            let kind = provider.info().kind;
            kind == YTM_KIND || kind == FAKE_KIND
        })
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
        assert_eq!(library_provider(&hub).unwrap(), "ytm");
        let no_library = Hub::new(vec![
            Arc::new(FakeProvider::new("ytm", play_provider::testing::catalog_caps())),
            Arc::new(FakeProvider::new("casa", full_caps())),
        ]);
        assert_eq!(catalog_provider(&no_library).unwrap(), "ytm");
        assert_eq!(library_provider(&no_library).unwrap(), "casa");
        assert_eq!(history_provider(&no_library).unwrap(), "casa");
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
}
