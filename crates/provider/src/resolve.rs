//! From "play this song" to a stream: which provider, which version of the song, which quality.

use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::SystemTime;

use crate::cache::{Lookup, MatchCache, MatchKind, StreamCache, StreamKey};
use crate::error::ProviderError;
use crate::hub::{Hub, ProviderEntry};
use crate::ids;
use crate::matching;
use crate::prefs::{AudioPrefs, Prefs, ProviderConfig, SelectionMode};
use crate::provider::Provider;
use crate::quality::{Quality, StreamRequest};
use crate::stream::StreamInfo;
use crate::types::Track;

/// A provider worth trying for a song.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub provider: String,
    /// The song already belongs to this provider, so its id needs no matching.
    pub owner: bool,
    /// The most this provider will be asked for: its own cap, the global cap and the data saver.
    pub max_quality: Quality,
}

/// The cap that applies to one provider: the lowest of its own, the global one and, with the
/// data saver on, the saver's.
pub fn effective_quality(provider: Option<&ProviderConfig>, audio: &AudioPrefs) -> Quality {
    let mut cap = audio.max_quality;
    if let Some(config) = provider {
        cap = cap.min(config.max_quality);
    }
    if audio.data_saver {
        cap = cap.min(audio.data_saver_max_quality);
    }
    cap
}

/// Providers to try for `track`, best first. Pure.
///
/// A provider qualifies when it is enabled (no entry in the prefs counts as enabled), connected
/// and able to stream, and either owns the song or can look songs up (by ISRC or by search).
/// They are sorted by `audio.order`; providers the order does not mention follow in the
/// hub's order. With [`SelectionMode::BestQuality`] they are then sorted by the cap each one
/// would be asked for, highest first, keeping that order among equals.
///
/// The caps are what the user allows, not what the provider will deliver: the real quality is
/// only known once a stream comes back.
pub fn plan(track: &Track, entries: &[ProviderEntry], prefs: &Prefs) -> Vec<Candidate> {
    let owner = ids::provider_of(&track.id);
    let mut candidates: Vec<Candidate> = entries
        .iter()
        .filter(|entry| {
            let caps = entry.info.capabilities;
            let config = prefs.config(&entry.info.id);
            let owns = Some(entry.info.id.as_str()) == owner;
            config.is_none_or(|config| config.enabled)
                && entry.status.is_connected()
                && caps.stream
                && (owns || caps.isrc_lookup || caps.catalog)
        })
        .map(|entry| Candidate {
            provider: entry.info.id.clone(),
            owner: Some(entry.info.id.as_str()) == owner,
            max_quality: effective_quality(prefs.config(&entry.info.id), &prefs.audio),
        })
        .collect();

    let rank = |id: &str| prefs.audio.order.iter().position(|listed| listed == id).unwrap_or(usize::MAX);
    candidates.sort_by_key(|candidate| rank(&candidate.provider));
    if prefs.audio.mode == SelectionMode::BestQuality {
        candidates.sort_by_key(|candidate| std::cmp::Reverse(candidate.max_quality));
    }
    candidates
}

/// What the app keeps between plays so the same work is not repeated. Share it (`Arc`) between
/// threads; the locks are never held while a provider is being called.
#[derive(Default)]
pub struct ResolveCache {
    pub matches: Mutex<MatchCache>,
    pub streams: Mutex<StreamCache>,
}

impl ResolveCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Starts with the matches saved on a previous run.
    pub fn with_matches(matches: MatchCache) -> Self {
        Self { matches: Mutex::new(matches), streams: Mutex::default() }
    }

    /// Forgets the cached streams of one song (see [`StreamCache::forget`]).
    pub fn forget_stream(&self, provider: &str, native_id: &str) -> usize {
        self.streams().forget(provider, native_id)
    }

    /// A copy of the matches, to save them.
    pub fn matches_snapshot(&self) -> MatchCache {
        self.matches().clone()
    }

    fn matches(&self) -> MutexGuard<'_, MatchCache> {
        self.matches.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn streams(&self) -> MutexGuard<'_, StreamCache> {
        self.streams.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A stream ready to play and where it came from.
#[derive(Clone, Debug, PartialEq)]
pub struct Resolved {
    pub stream: StreamInfo,
    pub provider: String,
    /// The song's id inside `provider`.
    pub native_id: String,
    pub matched: MatchKind,
}

/// Finds a stream for `track` now. See [`resolve_at`].
pub fn resolve(
    hub: &Hub,
    track: &Track,
    prefs: &Prefs,
    cache: &ResolveCache,
) -> Result<Resolved, ProviderError> {
    resolve_at(hub, track, prefs, cache, SystemTime::now())
}

/// Tries the candidates of [`plan`] in order until one gives a stream.
///
/// * The owner of the song uses its native id. Any other provider first looks the song up by
///   ISRC (when both sides have one) and then by title, artists and length, accepting only an
///   automatic match ([`matching::best_auto`]): better no match than the wrong song.
/// * The stream is asked with `max` = the candidate's cap (see [`effective_quality`]).
/// * When a candidate fails, the next one is tried, unless `audio.fallback` is off. If all fail,
///   the error of the first one is returned, since it is the provider the user wanted.
/// * "Not found" answers are remembered for a week so the song is not searched again on every
///   play; transient errors are never remembered.
///
/// `now` is a parameter so the caches can be tested without waiting.
pub fn resolve_at(
    hub: &Hub,
    track: &Track,
    prefs: &Prefs,
    cache: &ResolveCache,
    now: SystemTime,
) -> Result<Resolved, ProviderError> {
    let mut candidates = plan(track, &hub.entries(), prefs);
    if !prefs.audio.fallback {
        candidates.truncate(1);
    }

    let mut first_error: Option<ProviderError> = None;
    for candidate in &candidates {
        match try_candidate(hub, track, candidate, prefs, cache, now) {
            Ok(resolved) => return Ok(resolved),
            Err(error) => {
                // The composite id can be a local file path: log the provider and the
                // outcome, never the song.
                log::debug!("provider {} could not play the song: {error}", candidate.provider);
                first_error.get_or_insert(error);
            }
        }
    }
    Err(first_error.unwrap_or_else(|| {
        ProviderError::Unavailable("ningún servicio activo puede reproducir esta canción".into())
    }))
}

fn try_candidate(
    hub: &Hub,
    track: &Track,
    candidate: &Candidate,
    prefs: &Prefs,
    cache: &ResolveCache,
    now: SystemTime,
) -> Result<Resolved, ProviderError> {
    let provider = hub
        .by_id(&candidate.provider)
        .ok_or_else(|| ProviderError::Unavailable("el servicio ya no está disponible".into()))?;

    let (native_id, matched) = if candidate.owner {
        let (_, native) = ids::split(&track.id).ok_or(ProviderError::NotFound)?;
        (native.to_string(), MatchKind::Native)
    } else {
        find_in(provider.as_ref(), track, cache, now)?
    };

    let key = StreamKey {
        provider: candidate.provider.clone(),
        native_id: native_id.clone(),
        max: candidate.max_quality,
    };
    let cached = cache.streams().get(&key, now);
    let mut stream = match cached {
        Some(stream) => stream,
        None => {
            let request = StreamRequest::new(candidate.max_quality);
            match provider.stream(&native_id, &request) {
                Ok(stream) => {
                    cache.streams().put(key, stream.clone(), now);
                    stream
                }
                Err(error) => {
                    // The match pointed at something that is not there any more.
                    if error == ProviderError::NotFound && matched != MatchKind::Native {
                        cache.matches().forget(&track.id, &candidate.provider);
                    }
                    return Err(error);
                }
            }
        }
    };
    if !prefs.audio.normalize {
        stream.gain_db = 0.;
        stream.peak = None;
    }
    Ok(Resolved { stream, provider: candidate.provider.clone(), native_id, matched })
}

/// The code the providers compare, whatever shape it arrived in: uppercased, without
/// whitespace or hyphens (`"us-rc1-23-00001"` and `"USRC12300001"` are the same code).
pub(crate) fn normalize_isrc(raw: &str) -> String {
    raw.chars()
        .filter(|c| *c != '-' && !c.is_whitespace())
        .flat_map(|c| c.to_uppercase())
        .collect()
}

/// The native id of `track` inside a provider that does not own it.
fn find_in(
    provider: &dyn Provider,
    track: &Track,
    cache: &ResolveCache,
    now: SystemTime,
) -> Result<(String, MatchKind), ProviderError> {
    let info = provider.info();
    let target = info.id.as_str();

    match cache.matches().lookup(&track.id, target, now) {
        Lookup::Found { native_id, how } => return Ok((native_id, how)),
        Lookup::Missing => return Err(ProviderError::NotFound),
        Lookup::Unknown => {}
    }

    let caps = info.capabilities;
    // "Missing" is only worth remembering when the provider really answered and said no.
    let mut answered = false;
    let mut first_error: Option<ProviderError> = None;
    // `Unsupported` means "this provider cannot", not "something went wrong".
    let note = |error: ProviderError, first_error: &mut Option<ProviderError>| {
        if error != ProviderError::Unsupported {
            first_error.get_or_insert(error);
        }
    };

    let isrc = track.isrc.as_deref().map(normalize_isrc).unwrap_or_default();
    if !isrc.is_empty() && caps.isrc_lookup {
        match provider.find_by_isrc(&isrc) {
            Ok(Some(found)) if !found.id.is_empty() => {
                // The same code does not always mean the same recording (a reissue or a
                // remaster may reuse it): only an automatic match counts.
                if matching::score(track, &found).verdict == matching::Verdict::Auto {
                    cache.matches().put_found(&track.id, target, &found.id, MatchKind::Isrc);
                    return Ok((found.id, MatchKind::Isrc));
                }
                answered = true;
            }
            Ok(_) => answered = true,
            Err(error) => note(error, &mut first_error),
        }
    }

    if caps.catalog {
        match provider.search(&matching::search_query(track)) {
            Ok(results) => {
                answered = true;
                if let Some(best) = matching::best_auto(track, &results.songs) {
                    let found = &results.songs[best.index];
                    if !found.id.is_empty() {
                        cache.matches().put_found(&track.id, target, &found.id, MatchKind::Metadata);
                        return Ok((found.id.clone(), MatchKind::Metadata));
                    }
                }
            }
            Err(error) => note(error, &mut first_error),
        }
    }

    match first_error {
        Some(error) => Err(error),
        None => {
            if answered {
                cache.matches().put_missing(&track.id, target, now);
            }
            Err(ProviderError::NotFound)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{Capabilities, ProviderStatus};
    use crate::testing::{FakeProvider, catalog_caps, full_caps, track, with_isrc};
    use std::sync::Arc;
    use std::time::Duration;

    // ------------------------------------------------------------ helpers

    struct Setup {
        hub: Hub,
        providers: Vec<Arc<FakeProvider>>,
    }

    impl Setup {
        fn new(providers: Vec<FakeProvider>) -> Self {
            let providers: Vec<Arc<FakeProvider>> = providers.into_iter().map(Arc::new).collect();
            let hub = Hub::new(providers.iter().map(|p| p.clone() as Arc<dyn Provider>).collect());
            Self { hub, providers }
        }

        fn get(&self, id: &str) -> &FakeProvider {
            self.providers.iter().find(|p| p.info().id == id).unwrap()
        }

        fn resolve(&self, track: &Track, prefs: &Prefs, cache: &ResolveCache) -> Result<Resolved, ProviderError> {
            resolve(&self.hub, track, prefs, cache)
        }
    }

    fn yellow(id: &str) -> Track {
        track(id, "Yellow", "Coldplay", 266)
    }

    /// The song as ytm knows it, with ISRC.
    fn source_track() -> Track {
        with_isrc(yellow("ytm:v1"), "GBAYE0000001")
    }

    fn order(ids: &[&str]) -> Prefs {
        let mut prefs = Prefs::default();
        prefs.audio.order = ids.iter().map(|id| id.to_string()).collect();
        prefs
    }

    fn provider_ids(candidates: &[Candidate]) -> Vec<&str> {
        candidates.iter().map(|c| c.provider.as_str()).collect()
    }

    fn two_providers() -> Setup {
        Setup::new(vec![
            FakeProvider::new("ytm", full_caps()).with_tracks(vec![with_isrc(yellow("v1"), "GBAYE0000001")]),
            FakeProvider::new("casa", full_caps()).with_tracks(vec![with_isrc(yellow("s1"), "GBAYE0000001")]),
        ])
    }

    // ------------------------------------------------------------ plan

    #[test]
    fn plan_follows_the_order_of_the_prefs() {
        let setup = two_providers();
        let entries = setup.hub.entries();
        let track = source_track();
        assert_eq!(provider_ids(&plan(&track, &entries, &order(&["casa", "ytm"]))), ["casa", "ytm"]);
        assert_eq!(provider_ids(&plan(&track, &entries, &order(&["ytm", "casa"]))), ["ytm", "casa"]);
    }

    #[test]
    fn plan_puts_unlisted_providers_last_in_hub_order() {
        let setup = Setup::new(vec![
            FakeProvider::new("a", full_caps()),
            FakeProvider::new("b", full_caps()),
            FakeProvider::new("c", full_caps()),
        ]);
        let entries = setup.hub.entries();
        let track = source_track();
        assert_eq!(provider_ids(&plan(&track, &entries, &Prefs::default())), ["a", "b", "c"]);
        assert_eq!(provider_ids(&plan(&track, &entries, &order(&["c", "zzz"]))), ["c", "a", "b"]);
    }

    #[test]
    fn plan_marks_the_owner() {
        let setup = two_providers();
        let candidates = plan(&source_track(), &setup.hub.entries(), &order(&["casa", "ytm"]));
        assert!(!candidates[0].owner);
        assert!(candidates[1].owner);
    }

    #[test]
    fn plan_skips_disabled_signed_out_and_unable_providers() {
        let setup = Setup::new(vec![
            FakeProvider::new("ytm", full_caps()),
            FakeProvider::new("off", full_caps()),
            FakeProvider::new("out", full_caps()),
            FakeProvider::new("rej", full_caps()),
            FakeProvider::new("down", full_caps()),
            FakeProvider::new("mute", Capabilities { catalog: true, ..Default::default() }),
        ]);
        setup.get("out").set_status(ProviderStatus::SignedOut);
        setup.get("rej").set_status(ProviderStatus::Rejected);
        setup.get("down").set_status(ProviderStatus::Unavailable);
        let mut prefs = Prefs::default();
        prefs.providers.push(ProviderConfig { id: "off".into(), kind: "fake".into(), enabled: false, ..Default::default() });
        let candidates = plan(&source_track(), &setup.hub.entries(), &prefs);
        assert_eq!(provider_ids(&candidates), ["ytm"]);
    }

    #[test]
    fn plan_skips_providers_that_could_never_find_the_song() {
        // Can stream, but can neither search nor look up by ISRC, and does not own the song.
        let setup = Setup::new(vec![
            FakeProvider::new("ytm", full_caps()),
            FakeProvider::new("blind", Capabilities { stream: true, ..Default::default() }),
        ]);
        let from_blind = track("blind:9", "Yellow", "Coldplay", 266);
        let for_ytm = plan(&source_track(), &setup.hub.entries(), &Prefs::default());
        assert_eq!(provider_ids(&for_ytm), ["ytm"]);
        // It does qualify for its own songs.
        let for_blind = plan(&from_blind, &setup.hub.entries(), &Prefs::default());
        assert_eq!(provider_ids(&for_blind), ["ytm", "blind"]);
    }

    #[test]
    fn plan_for_a_song_without_prefix_has_no_owner() {
        let setup = two_providers();
        let legacy = yellow("dQw4w9WgXcQ");
        let candidates = plan(&legacy, &setup.hub.entries(), &Prefs::default());
        assert!(candidates.iter().all(|c| !c.owner));
        assert_eq!(candidates.len(), 2);
    }

    #[test]
    fn plan_caps_quality_by_provider_global_and_data_saver() {
        let setup = two_providers();
        let entries = setup.hub.entries();
        let track = source_track();

        let mut prefs = Prefs::default();
        prefs.providers.push(ProviderConfig { id: "ytm".into(), kind: "ytmusic".into(), enabled: true, max_quality: Quality::High });
        let caps = |prefs: &Prefs| -> Vec<(String, Quality)> {
            plan(&track, &entries, prefs).into_iter().map(|c| (c.provider, c.max_quality)).collect()
        };
        assert_eq!(caps(&prefs), [("ytm".into(), Quality::High), ("casa".into(), Quality::HiRes)]);

        prefs.audio.max_quality = Quality::Lossless;
        assert_eq!(caps(&prefs), [("ytm".into(), Quality::High), ("casa".into(), Quality::Lossless)]);

        prefs.audio.data_saver = true;
        assert_eq!(caps(&prefs), [("ytm".into(), Quality::Normal), ("casa".into(), Quality::Normal)]);

        // The saver never raises a cap that is already lower.
        prefs.audio.data_saver_max_quality = Quality::High;
        prefs.audio.max_quality = Quality::Low;
        assert_eq!(caps(&prefs), [("ytm".into(), Quality::Low), ("casa".into(), Quality::Low)]);
    }

    #[test]
    fn best_quality_mode_sorts_by_cap_and_keeps_the_order_on_ties() {
        let setup = Setup::new(vec![
            FakeProvider::new("a", full_caps()),
            FakeProvider::new("b", full_caps()),
            FakeProvider::new("c", full_caps()),
        ]);
        let mut prefs = order(&["a", "b", "c"]);
        prefs.audio.mode = SelectionMode::BestQuality;
        prefs.providers.push(ProviderConfig { id: "a".into(), kind: "fake".into(), enabled: true, max_quality: Quality::Normal });
        prefs.providers.push(ProviderConfig { id: "b".into(), kind: "fake".into(), enabled: true, max_quality: Quality::Lossless });
        prefs.providers.push(ProviderConfig { id: "c".into(), kind: "fake".into(), enabled: true, max_quality: Quality::Lossless });
        let candidates = plan(&yellow("x:1"), &setup.hub.entries(), &prefs);
        assert_eq!(provider_ids(&candidates), ["b", "c", "a"]);

        prefs.audio.mode = SelectionMode::Order;
        assert_eq!(provider_ids(&plan(&yellow("x:1"), &setup.hub.entries(), &prefs)), ["a", "b", "c"]);
    }

    // ------------------------------------------------------------ resolve: order and fallback

    #[test]
    fn the_owner_plays_with_its_native_id_and_no_matching() {
        let setup = two_providers();
        let cache = ResolveCache::new();
        let resolved = setup.resolve(&source_track(), &order(&["ytm", "casa"]), &cache).unwrap();
        assert_eq!(resolved.provider, "ytm");
        assert_eq!(resolved.native_id, "v1");
        assert_eq!(resolved.matched, MatchKind::Native);
        assert!(setup.get("ytm").calls_starting_with("search").is_empty());
        assert!(setup.get("ytm").calls_starting_with("isrc").is_empty());
        assert!(setup.get("casa").calls().is_empty());
    }

    #[test]
    fn the_order_of_the_prefs_beats_being_the_owner() {
        let setup = two_providers();
        let cache = ResolveCache::new();
        let resolved = setup.resolve(&source_track(), &order(&["casa", "ytm"]), &cache).unwrap();
        assert_eq!(resolved.provider, "casa");
        assert_eq!(resolved.native_id, "s1");
        assert_eq!(resolved.matched, MatchKind::Isrc);
    }

    #[test]
    fn falls_back_to_the_next_provider_on_error() {
        let setup = two_providers();
        setup.get("casa").fail("stream", ProviderError::Network("tiempo agotado".into()));
        let cache = ResolveCache::new();
        let resolved = setup.resolve(&source_track(), &order(&["casa", "ytm"]), &cache).unwrap();
        assert_eq!(resolved.provider, "ytm");
        assert_eq!(resolved.matched, MatchKind::Native);
        assert_eq!(setup.get("casa").calls_starting_with("stream").len(), 1);
    }

    #[test]
    fn does_not_fall_back_when_the_user_turned_it_off() {
        let setup = two_providers();
        setup.get("casa").fail("stream", ProviderError::Network("tiempo agotado".into()));
        let mut prefs = order(&["casa", "ytm"]);
        prefs.audio.fallback = false;
        let result = setup.resolve(&source_track(), &prefs, &ResolveCache::new());
        assert_eq!(result.unwrap_err(), ProviderError::Network("tiempo agotado".into()));
        assert!(setup.get("ytm").calls().is_empty());
    }

    #[test]
    fn when_everything_fails_the_first_error_wins() {
        let setup = two_providers();
        setup.get("casa").fail("stream", ProviderError::Unavailable("mantención".into()));
        setup.get("ytm").fail("stream", ProviderError::SignedOut);
        let result = setup.resolve(&source_track(), &order(&["casa", "ytm"]), &ResolveCache::new());
        assert_eq!(result.unwrap_err(), ProviderError::Unavailable("mantención".into()));
    }

    #[test]
    fn no_candidates_is_a_clear_error() {
        let setup = Setup::new(vec![FakeProvider::new("ytm", full_caps())]);
        setup.get("ytm").set_status(ProviderStatus::SignedOut);
        let error = resolve(&setup.hub, &source_track(), &Prefs::default(), &ResolveCache::new()).unwrap_err();
        assert!(matches!(error, ProviderError::Unavailable(_)));
        let empty = Hub::new(Vec::new());
        assert!(resolve(&empty, &source_track(), &Prefs::default(), &ResolveCache::new()).is_err());
    }

    #[test]
    fn a_failed_match_falls_through_to_a_provider_that_has_the_song() {
        // casa is preferred but does not have the song; ytm owns it.
        let setup = Setup::new(vec![
            FakeProvider::new("ytm", full_caps()).with_tracks(vec![yellow("v1")]),
            FakeProvider::new("casa", full_caps()).with_tracks(vec![track("s2", "Clocks", "Coldplay", 307)]),
        ]);
        let resolved = setup.resolve(&yellow("ytm:v1"), &order(&["casa", "ytm"]), &ResolveCache::new()).unwrap();
        assert_eq!(resolved.provider, "ytm");
        assert!(setup.get("casa").calls_starting_with("stream").is_empty());
    }

    // ------------------------------------------------------------ resolve: quality

    #[test]
    fn asks_for_the_lowest_of_the_three_caps() {
        let setup = two_providers();
        let mut prefs = order(&["casa", "ytm"]);
        prefs.providers.push(ProviderConfig { id: "casa".into(), kind: "fake".into(), enabled: true, max_quality: Quality::Lossless });
        let cache = ResolveCache::new();

        let resolved = setup.resolve(&source_track(), &prefs, &cache).unwrap();
        assert_eq!(setup.get("casa").calls_starting_with("stream"), ["stream:s1:Lossless"]);
        assert_eq!(resolved.stream.format.as_ref().unwrap().badge(), "FLAC 16/44.1");

        prefs.audio.max_quality = Quality::High;
        let resolved = setup.resolve(&source_track(), &prefs, &cache).unwrap();
        assert_eq!(setup.get("casa").calls_starting_with("stream").last().unwrap(), "stream:s1:High");
        assert_eq!(resolved.stream.format.as_ref().unwrap().badge(), "AAC 256");
    }

    #[test]
    fn the_data_saver_lowers_the_request() {
        let setup = two_providers();
        let mut prefs = order(&["ytm"]);
        prefs.audio.data_saver = true;
        let resolved = setup.resolve(&source_track(), &prefs, &ResolveCache::new()).unwrap();
        assert_eq!(setup.get("ytm").calls_starting_with("stream"), ["stream:v1:Normal"]);
        assert_eq!(resolved.stream.format.unwrap().badge(), "AAC 128");

        prefs.audio.data_saver_max_quality = Quality::Low;
        setup.resolve(&source_track(), &prefs, &ResolveCache::new()).unwrap();
        assert_eq!(setup.get("ytm").calls_starting_with("stream").last().unwrap(), "stream:v1:Low");
    }

    #[test]
    fn normalization_can_be_turned_off() {
        let setup = Setup::new(vec![FakeProvider::new("ytm", full_caps()).with_tracks(vec![yellow("v1")])]);
        let mut loud = StreamInfo::http("https://fake/loud");
        loud.gain_db = -6.5;
        loud.peak = Some(1.1);
        setup.get("ytm").queue_stream("v1", Ok(loud.clone()));
        setup.get("ytm").queue_stream("v1", Ok(loud));
        let mut prefs = Prefs::default();
        let with_gain = setup.resolve(&yellow("ytm:v1"), &prefs, &ResolveCache::new()).unwrap();
        assert_eq!((with_gain.stream.gain_db, with_gain.stream.peak), (-6.5, Some(1.1)));
        prefs.audio.normalize = false;
        let flat = setup.resolve(&yellow("ytm:v1"), &prefs, &ResolveCache::new()).unwrap();
        assert_eq!((flat.stream.gain_db, flat.stream.peak), (0., None));
    }

    // ------------------------------------------------------------ resolve: ISRC vs metadata

    #[test]
    fn isrc_is_tried_before_searching() {
        let setup = two_providers();
        let resolved = setup.resolve(&source_track(), &order(&["casa"]), &ResolveCache::new()).unwrap();
        assert_eq!(resolved.matched, MatchKind::Isrc);
        assert_eq!(setup.get("casa").calls_starting_with("isrc"), ["isrc:GBAYE0000001"]);
        assert!(setup.get("casa").calls_starting_with("search").is_empty());
    }

    #[test]
    fn without_an_isrc_the_match_is_by_metadata() {
        let setup = two_providers();
        let no_isrc = yellow("ytm:v1");
        let resolved = setup.resolve(&no_isrc, &order(&["casa"]), &ResolveCache::new()).unwrap();
        assert_eq!(resolved.matched, MatchKind::Metadata);
        assert_eq!(resolved.native_id, "s1");
        assert!(setup.get("casa").calls_starting_with("isrc").is_empty());
        assert_eq!(setup.get("casa").calls_starting_with("search"), ["search:yellow coldplay"]);
    }

    #[test]
    fn when_the_isrc_is_not_there_it_searches_by_metadata() {
        // casa has the song under another ISRC (a reissue): the search still finds it.
        let setup = Setup::new(vec![
            FakeProvider::new("ytm", full_caps()),
            FakeProvider::new("casa", full_caps()).with_tracks(vec![with_isrc(yellow("s1"), "OTHER")]),
        ]);
        let resolved = setup.resolve(&source_track(), &order(&["casa"]), &ResolveCache::new()).unwrap();
        assert_eq!(resolved.matched, MatchKind::Metadata);
        assert_eq!(setup.get("casa").calls().len(), 3);
    }

    #[test]
    fn a_provider_without_isrc_lookup_goes_straight_to_search() {
        let setup = Setup::new(vec![
            FakeProvider::new("ytm", full_caps()),
            FakeProvider::new("local", catalog_caps()).with_tracks(vec![yellow("f1")]),
        ]);
        let resolved = setup.resolve(&source_track(), &order(&["local"]), &ResolveCache::new()).unwrap();
        assert_eq!(resolved.matched, MatchKind::Metadata);
        assert!(setup.get("local").calls_starting_with("isrc").is_empty());
    }

    #[test]
    fn an_isrc_error_still_allows_the_search() {
        let setup = two_providers();
        setup.get("casa").fail("isrc", ProviderError::Network("x".into()));
        let resolved = setup.resolve(&source_track(), &order(&["casa"]), &ResolveCache::new()).unwrap();
        assert_eq!(resolved.matched, MatchKind::Metadata);
    }

    #[test]
    fn an_isrc_with_another_recording_behind_it_is_not_accepted() {
        // The same code on another recording (a reissue that reused it): the match must not
        // point at the wrong song, and the metadata search still runs.
        let setup = Setup::new(vec![
            FakeProvider::new("ytm", full_caps()),
            FakeProvider::new("casa", full_caps())
                .with_tracks(vec![with_isrc(track("s9", "Clocks", "Coldplay", 307), "GBAYE0000001")]),
        ]);
        let error = setup.resolve(&source_track(), &order(&["casa"]), &ResolveCache::new()).unwrap_err();
        assert_eq!(error, ProviderError::NotFound);
        assert_eq!(setup.get("casa").calls_starting_with("isrc"), ["isrc:GBAYE0000001"]);
        assert!(setup.get("casa").calls_starting_with("stream").is_empty());
    }

    #[test]
    fn an_isrc_in_another_shape_still_matches() {
        let setup = two_providers();
        let mut lower = source_track();
        lower.isrc = Some("gbaye-0000001".into());
        let resolved = setup.resolve(&lower, &order(&["casa"]), &ResolveCache::new()).unwrap();
        assert_eq!(resolved.matched, MatchKind::Isrc);
        assert_eq!(resolved.native_id, "s1");
        assert_eq!(setup.get("casa").calls_starting_with("isrc"), ["isrc:GBAYE0000001"]);
    }

    #[test]
    fn isrcs_are_compared_uppercased_without_separators() {
        assert_eq!(normalize_isrc("GBAYE0000001"), "GBAYE0000001");
        assert_eq!(normalize_isrc("gbaye-0000001"), "GBAYE0000001");
        assert_eq!(normalize_isrc("  us-rc1-23-00001 "), "USRC12300001");
        assert_eq!(normalize_isrc(""), "");
        assert_eq!(normalize_isrc("  - "), "");
    }

    // ------------------------------------------------------------ resolve: versions

    fn only_wrong_version(title: &str, secs: u64) -> Setup {
        Setup::new(vec![
            FakeProvider::new("ytm", full_caps()),
            FakeProvider::new("casa", full_caps()).with_tracks(vec![track("x1", title, "Coldplay", secs)]),
        ])
    }

    #[test]
    fn a_live_version_is_not_the_studio_song() {
        let setup = only_wrong_version("Yellow (Live)", 301);
        let error = setup.resolve(&yellow("ytm:v1"), &order(&["casa"]), &ResolveCache::new()).unwrap_err();
        assert_eq!(error, ProviderError::NotFound);
        assert!(setup.get("casa").calls_starting_with("stream").is_empty());
    }

    #[test]
    fn a_remix_is_not_the_original() {
        let setup = only_wrong_version("Yellow (Remix)", 266);
        let error = setup.resolve(&yellow("ytm:v1"), &order(&["casa"]), &ResolveCache::new()).unwrap_err();
        assert_eq!(error, ProviderError::NotFound);
        assert!(setup.get("casa").calls_starting_with("stream").is_empty());
    }

    #[test]
    fn a_live_song_does_match_the_live_version() {
        let setup = only_wrong_version("Yellow - Live", 301);
        let live = track("ytm:v9", "Yellow (Live)", "Coldplay", 300);
        let resolved = setup.resolve(&live, &order(&["casa"]), &ResolveCache::new()).unwrap();
        assert_eq!(resolved.native_id, "x1");
    }

    #[test]
    fn the_wrong_version_loses_to_the_right_one_in_the_same_results() {
        let setup = Setup::new(vec![
            FakeProvider::new("ytm", full_caps()),
            FakeProvider::new("casa", full_caps()).with_tracks(vec![
                track("live", "Yellow (Live)", "Coldplay", 301),
                track("remix", "Yellow (Remix)", "Coldplay", 266),
                track("studio", "Yellow", "Coldplay", 267),
            ]),
        ]);
        let resolved = setup.resolve(&yellow("ytm:v1"), &order(&["casa"]), &ResolveCache::new()).unwrap();
        assert_eq!(resolved.native_id, "studio");
    }

    // ------------------------------------------------------------ resolve: match cache

    #[test]
    fn a_found_match_is_not_searched_again() {
        let setup = two_providers();
        let cache = ResolveCache::new();
        let prefs = order(&["casa"]);
        setup.resolve(&yellow("ytm:v1"), &prefs, &cache).unwrap();
        let searches = setup.get("casa").calls_starting_with("search").len();
        let again = setup.resolve(&yellow("ytm:v1"), &prefs, &cache).unwrap();
        assert_eq!(again.native_id, "s1");
        assert_eq!(again.matched, MatchKind::Metadata);
        assert_eq!(setup.get("casa").calls_starting_with("search").len(), searches);
    }

    #[test]
    fn not_found_is_remembered_for_a_week_and_then_searched_again() {
        let setup = only_wrong_version("Yellow (Live)", 301);
        let cache = ResolveCache::new();
        let prefs = order(&["casa"]);
        let now = SystemTime::now();
        let song = yellow("ytm:v1");

        assert!(resolve_at(&setup.hub, &song, &prefs, &cache, now).is_err());
        assert_eq!(setup.get("casa").calls_starting_with("search").len(), 1);

        // The next days: no new search.
        let later = now + Duration::from_secs(3 * 24 * 3600);
        assert_eq!(resolve_at(&setup.hub, &song, &prefs, &cache, later).unwrap_err(), ProviderError::NotFound);
        assert_eq!(setup.get("casa").calls_starting_with("search").len(), 1);

        // After the TTL it looks again, and now the catalog has it.
        let week_later = now + Duration::from_secs(8 * 24 * 3600);
        assert!(resolve_at(&setup.hub, &song, &prefs, &cache, week_later).is_err());
        assert_eq!(setup.get("casa").calls_starting_with("search").len(), 2);
    }

    #[test]
    fn transient_errors_are_not_remembered_as_not_found() {
        let setup = two_providers();
        setup.get("casa").fail("search", ProviderError::Network("x".into()));
        setup.get("casa").fail("isrc", ProviderError::Network("x".into()));
        let cache = ResolveCache::new();
        let song = yellow("ytm:v1");
        let mut prefs = order(&["casa"]);
        prefs.audio.fallback = false;
        let error = setup.resolve(&song, &prefs, &cache).unwrap_err();
        assert_eq!(error, ProviderError::Network("x".into()));
        assert!(cache.matches_snapshot().is_empty());

        // Once the network is back it finds the song straight away.
        setup.get("casa").heal("search");
        setup.get("casa").heal("isrc");
        assert!(setup.resolve(&song, &prefs, &cache).is_ok());
    }

    #[test]
    fn a_forgotten_stream_is_asked_for_again() {
        let setup = Setup::new(vec![
            FakeProvider::new("ytm", full_caps())
                .with_tracks(vec![yellow("v1")])
                .with_stream_ttl(Duration::from_secs(3600)),
        ]);
        let cache = ResolveCache::new();
        let song = yellow("ytm:v1");
        setup.resolve(&song, &Prefs::default(), &cache).unwrap();
        setup.resolve(&song, &Prefs::default(), &cache).unwrap();
        assert_eq!(setup.get("ytm").calls_starting_with("stream").len(), 1);

        // The player found the url dead although it had not expired yet.
        assert_eq!(cache.forget_stream("ytm", "v1"), 1);
        setup.resolve(&song, &Prefs::default(), &cache).unwrap();
        assert_eq!(setup.get("ytm").calls_starting_with("stream").len(), 2);
    }

    #[test]
    fn a_manual_choice_is_used_and_not_overwritten() {
        let setup = Setup::new(vec![
            FakeProvider::new("ytm", full_caps()),
            FakeProvider::new("casa", full_caps()).with_tracks(vec![
                track("auto", "Yellow", "Coldplay", 266),
                track("mine", "Yellow (Live)", "Coldplay", 301),
            ]),
        ]);
        let cache = ResolveCache::new();
        cache.matches.lock().unwrap().put_manual("ytm:v1", "casa", "mine");
        let prefs = order(&["casa"]);
        let resolved = setup.resolve(&yellow("ytm:v1"), &prefs, &cache).unwrap();
        assert_eq!(resolved.native_id, "mine");
        assert!(setup.get("casa").calls_starting_with("search").is_empty());

        // Even a failure on it does not erase the user's choice.
        let mut strict = prefs.clone();
        strict.audio.fallback = false;
        setup.get("casa").queue_stream("mine", Err(ProviderError::NotFound));
        assert!(setup.resolve(&yellow("ytm:v1"), &strict, &cache).is_err());
        let again = setup.resolve(&yellow("ytm:v1"), &prefs, &cache).unwrap();
        assert_eq!(again.native_id, "mine");
    }

    #[test]
    fn an_automatic_match_that_went_stale_is_forgotten() {
        let setup = two_providers();
        let cache = ResolveCache::new();
        let mut prefs = order(&["casa"]);
        setup.resolve(&yellow("ytm:v1"), &prefs, &cache).unwrap();
        assert_eq!(cache.matches_snapshot().len(), 1);
        // No fallback, so the failure is visible instead of being covered by ytm.
        prefs.audio.fallback = false;
        setup.get("casa").queue_stream("s1", Err(ProviderError::NotFound));
        assert!(setup.resolve(&yellow("ytm:v1"), &prefs, &cache).is_err());
        assert!(cache.matches_snapshot().is_empty());
    }

    #[test]
    fn saved_matches_can_seed_a_new_session() {
        let setup = two_providers();
        let cache = ResolveCache::new();
        let prefs = order(&["casa"]);
        setup.resolve(&yellow("ytm:v1"), &prefs, &cache).unwrap();
        let saved = serde_json::to_value(cache.matches_snapshot()).unwrap();

        let fresh = ResolveCache::with_matches(MatchCache::from_value_lossy(&saved));
        let searches = setup.get("casa").calls_starting_with("search").len();
        setup.resolve(&yellow("ytm:v1"), &prefs, &fresh).unwrap();
        assert_eq!(setup.get("casa").calls_starting_with("search").len(), searches);
    }

    // ------------------------------------------------------------ resolve: stream cache

    #[test]
    fn streams_are_reused_until_they_expire() {
        let setup = Setup::new(vec![FakeProvider::new("ytm", full_caps())
            .with_tracks(vec![yellow("v1")])
            .with_stream_ttl(Duration::from_secs(3600))]);
        let cache = ResolveCache::new();
        let prefs = Prefs::default();
        let song = yellow("ytm:v1");
        let now = SystemTime::now();

        resolve_at(&setup.hub, &song, &prefs, &cache, now).unwrap();
        resolve_at(&setup.hub, &song, &prefs, &cache, now + Duration::from_secs(600)).unwrap();
        assert_eq!(setup.get("ytm").calls_starting_with("stream").len(), 1);

        // Past the expiry (and its margin) the url is not trusted.
        resolve_at(&setup.hub, &song, &prefs, &cache, now + Duration::from_secs(3590)).unwrap();
        assert_eq!(setup.get("ytm").calls_starting_with("stream").len(), 2);
    }

    #[test]
    fn streams_without_an_expiry_are_always_asked_again() {
        let setup = Setup::new(vec![FakeProvider::new("ytm", full_caps()).with_tracks(vec![yellow("v1")])]);
        let cache = ResolveCache::new();
        let song = yellow("ytm:v1");
        resolve(&setup.hub, &song, &Prefs::default(), &cache).unwrap();
        resolve(&setup.hub, &song, &Prefs::default(), &cache).unwrap();
        assert_eq!(setup.get("ytm").calls_starting_with("stream").len(), 2);
    }

    #[test]
    fn a_cached_stream_is_not_reused_for_a_different_cap() {
        let setup = Setup::new(vec![FakeProvider::new("ytm", full_caps())
            .with_tracks(vec![yellow("v1")])
            .with_stream_ttl(Duration::from_secs(3600))]);
        let cache = ResolveCache::new();
        let song = yellow("ytm:v1");
        let mut prefs = Prefs::default();
        resolve(&setup.hub, &song, &prefs, &cache).unwrap();
        prefs.audio.data_saver = true;
        let saver = resolve(&setup.hub, &song, &prefs, &cache).unwrap();
        assert_eq!(setup.get("ytm").calls_starting_with("stream").len(), 2);
        assert_eq!(saver.stream.format.unwrap().badge(), "AAC 128");
    }

    #[test]
    fn local_files_resolve_to_a_file_location() {
        let setup = Setup::new(vec![FakeProvider::new("local", catalog_caps()).with_tracks(vec![yellow("f1")])]);
        setup.get("local").queue_stream("f1", Ok(StreamInfo::file("/Music/yellow.flac")));
        let resolved = setup.resolve(&yellow("local:f1"), &Prefs::default(), &ResolveCache::new()).unwrap();
        assert_eq!(resolved.stream.location, crate::stream::StreamLocation::File("/Music/yellow.flac".into()));
    }
}
