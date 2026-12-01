//! Two small in-memory caches that save repeated work during playback.
//!
//! * [`MatchCache`] remembers which song of another provider is "the same as" a given one, and
//!   also that nothing was found (for a week, since catalogs grow). It can be saved to disk.
//! * [`StreamCache`] keeps resolved streams until they expire.
//!
//! Neither does any I/O. Time is passed in, so tests need no sleeping.

use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::quality::Quality;
use crate::stream::StreamInfo;

/// How long "not found" is believed.
pub const NEGATIVE_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// A stream is dropped this long before its expiry so the player never starts one that dies
/// while loading.
pub const EXPIRY_MARGIN: Duration = Duration::from_secs(60);

/// How the match was found.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchKind {
    /// The track already belongs to this provider.
    Native,
    /// Same ISRC.
    Isrc,
    /// Same title, artists and length.
    Metadata,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum MatchEntry {
    Found {
        native_id: String,
        how: MatchKind,
        /// Chosen by the user: it never expires and nothing automatic replaces it.
        #[serde(default)]
        manual: bool,
    },
    /// Looked for and not there. `since` is seconds since the Unix epoch.
    Missing { since: u64 },
}

/// What the cache knows about a (song, provider) pair.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Lookup {
    Found { native_id: String, how: MatchKind },
    /// Not found recently: do not search again yet.
    Missing,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Row {
    source: String,
    target: String,
    entry: MatchEntry,
}

#[derive(Serialize, Deserialize)]
struct Repr {
    entries: Vec<Row>,
}

impl From<Repr> for MatchCache {
    fn from(repr: Repr) -> Self {
        let mut cache = MatchCache::default();
        for row in repr.entries {
            cache.entries.insert((row.source, row.target), row.entry);
        }
        cache
    }
}

impl From<MatchCache> for Repr {
    fn from(cache: MatchCache) -> Self {
        let mut entries: Vec<Row> = cache
            .entries
            .into_iter()
            .map(|((source, target), entry)| Row { source, target, entry })
            .collect();
        // Stable output keeps the saved file from churning.
        entries.sort_by(|a, b| (&a.source, &a.target).cmp(&(&b.source, &b.target)));
        Repr { entries }
    }
}

/// Matches keyed by (composite id of the original song, id of the provider looked in).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "Repr", into = "Repr")]
pub struct MatchCache {
    entries: HashMap<(String, String), MatchEntry>,
}

fn unix_secs(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

impl MatchCache {
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn lookup(&self, source: &str, target: &str, now: SystemTime) -> Lookup {
        match self.entries.get(&(source.to_string(), target.to_string())) {
            Some(MatchEntry::Found { native_id, how, .. }) => {
                Lookup::Found { native_id: native_id.clone(), how: *how }
            }
            Some(MatchEntry::Missing { since }) => {
                let age = unix_secs(now).saturating_sub(*since);
                if age < NEGATIVE_TTL.as_secs() { Lookup::Missing } else { Lookup::Unknown }
            }
            None => Lookup::Unknown,
        }
    }

    /// An automatic match. It never replaces a manual choice.
    pub fn put_found(&mut self, source: &str, target: &str, native_id: &str, how: MatchKind) {
        if self.is_manual(source, target) {
            return;
        }
        self.entries.insert(
            (source.to_string(), target.to_string()),
            MatchEntry::Found { native_id: native_id.to_string(), how, manual: false },
        );
    }

    /// The user's own choice: replaces anything, never expires.
    pub fn put_manual(&mut self, source: &str, target: &str, native_id: &str) {
        self.entries.insert(
            (source.to_string(), target.to_string()),
            MatchEntry::Found {
                native_id: native_id.to_string(),
                how: MatchKind::Metadata,
                manual: true,
            },
        );
    }

    /// "Looked and did not find it". It does not replace a match, manual or not: a song that
    /// was found once is still known, even if a later search missed it.
    pub fn put_missing(&mut self, source: &str, target: &str, now: SystemTime) {
        let key = (source.to_string(), target.to_string());
        if matches!(self.entries.get(&key), Some(MatchEntry::Found { .. })) {
            return;
        }
        self.entries.insert(key, MatchEntry::Missing { since: unix_secs(now) });
    }

    /// Forgets an automatic entry (a match that turned out stale). Manual choices stay.
    pub fn forget(&mut self, source: &str, target: &str) {
        if !self.is_manual(source, target) {
            self.entries.remove(&(source.to_string(), target.to_string()));
        }
    }

    /// Forgets a manual choice too, for "undo my choice".
    pub fn forget_manual(&mut self, source: &str, target: &str) {
        self.entries.remove(&(source.to_string(), target.to_string()));
    }

    /// Drops expired "not found" entries. Call it before saving.
    pub fn prune(&mut self, now: SystemTime) {
        let now = unix_secs(now);
        self.entries.retain(|_, entry| match entry {
            MatchEntry::Missing { since } => now.saturating_sub(*since) < NEGATIVE_TTL.as_secs(),
            MatchEntry::Found { .. } => true,
        });
    }

    fn is_manual(&self, source: &str, target: &str) -> bool {
        matches!(
            self.entries.get(&(source.to_string(), target.to_string())),
            Some(MatchEntry::Found { manual: true, .. })
        )
    }

    /// Reads a saved cache, skipping rows that no longer make sense instead of losing the file.
    pub fn from_value_lossy(value: &Value) -> Self {
        let mut cache = Self::default();
        let rows = value.get("entries").and_then(Value::as_array);
        for row in rows.into_iter().flatten() {
            if let Ok(row) = serde_json::from_value::<Row>(row.clone()) {
                cache.entries.insert((row.source, row.target), row.entry);
            }
        }
        cache
    }
}

/// What identifies a stream request: the same song asked at a different cap is a different
/// stream.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct StreamKey {
    pub provider: String,
    pub native_id: String,
    pub max: Quality,
}

/// Streams until they expire. A stream that does not say when it expires is never kept: reusing
/// it blindly could hand the player a dead url.
#[derive(Clone, Debug, Default)]
pub struct StreamCache {
    entries: HashMap<StreamKey, StreamInfo>,
}

/// Keeps memory bounded on a long session.
const MAX_STREAMS: usize = 256;

impl StreamCache {
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn fresh(info: &StreamInfo, now: SystemTime) -> bool {
        info.expires_at.is_some_and(|expires| expires > now + EXPIRY_MARGIN)
    }

    /// The cached stream, if it is still good. An expired one is dropped.
    pub fn get(&mut self, key: &StreamKey, now: SystemTime) -> Option<StreamInfo> {
        match self.entries.get(key) {
            Some(info) if Self::fresh(info, now) => Some(info.clone()),
            Some(_) => {
                self.entries.remove(key);
                None
            }
            None => None,
        }
    }

    /// Keeps `info`; answers whether it did (not when it has no usable expiry).
    pub fn put(&mut self, key: StreamKey, info: StreamInfo, now: SystemTime) -> bool {
        if !Self::fresh(&info, now) {
            return false;
        }
        self.entries.retain(|_, kept| Self::fresh(kept, now));
        if self.entries.len() >= MAX_STREAMS {
            let soonest = self
                .entries
                .iter()
                .min_by_key(|(_, kept)| kept.expires_at)
                .map(|(key, _)| key.clone());
            if let Some(soonest) = soonest {
                self.entries.remove(&soonest);
            }
        }
        self.entries.insert(key, info);
        true
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// Drops every cached stream of one song, whatever quality it was asked at. The player calls
    /// it when a url that was still "fresh" turned out dead, so the next resolve asks again.
    /// Answers how many were dropped.
    pub fn forget(&mut self, provider: &str, native_id: &str) -> usize {
        let before = self.entries.len();
        self.entries.retain(|key, _| !(key.provider == provider && key.native_id == native_id));
        before - self.entries.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    const T0: u64 = 1_800_000_000;
    const WEEK: u64 = 7 * 24 * 60 * 60;

    // ------------------------------------------------------------ matches

    #[test]
    fn a_found_match_is_remembered() {
        let mut cache = MatchCache::default();
        assert_eq!(cache.lookup("ytm:1", "casa", at(T0)), Lookup::Unknown);
        cache.put_found("ytm:1", "casa", "s9", MatchKind::Isrc);
        assert_eq!(
            cache.lookup("ytm:1", "casa", at(T0 + 10 * WEEK)),
            Lookup::Found { native_id: "s9".into(), how: MatchKind::Isrc }
        );
        // Other targets and sources are separate.
        assert_eq!(cache.lookup("ytm:1", "otro", at(T0)), Lookup::Unknown);
        assert_eq!(cache.lookup("ytm:2", "casa", at(T0)), Lookup::Unknown);
    }

    #[test]
    fn not_found_is_believed_for_a_week() {
        let mut cache = MatchCache::default();
        cache.put_missing("ytm:1", "casa", at(T0));
        assert_eq!(cache.lookup("ytm:1", "casa", at(T0)), Lookup::Missing);
        assert_eq!(cache.lookup("ytm:1", "casa", at(T0 + WEEK - 1)), Lookup::Missing);
        assert_eq!(cache.lookup("ytm:1", "casa", at(T0 + WEEK)), Lookup::Unknown);
        assert_eq!(cache.lookup("ytm:1", "casa", at(T0 + 30 * WEEK)), Lookup::Unknown);
    }

    #[test]
    fn a_clock_that_went_back_does_not_expire_anything() {
        let mut cache = MatchCache::default();
        cache.put_missing("a", "b", at(T0));
        assert_eq!(cache.lookup("a", "b", at(T0 - 500)), Lookup::Missing);
    }

    #[test]
    fn a_later_find_replaces_a_miss_but_a_miss_does_not_replace_a_find() {
        let mut cache = MatchCache::default();
        cache.put_missing("a", "b", at(T0));
        cache.put_found("a", "b", "n1", MatchKind::Metadata);
        assert!(matches!(cache.lookup("a", "b", at(T0)), Lookup::Found { .. }));
        cache.put_missing("a", "b", at(T0));
        assert!(matches!(cache.lookup("a", "b", at(T0)), Lookup::Found { .. }));
    }

    #[test]
    fn manual_choices_never_expire_and_are_not_overwritten() {
        let mut cache = MatchCache::default();
        cache.put_manual("a", "b", "mine");
        cache.put_found("a", "b", "automatic", MatchKind::Isrc);
        cache.put_missing("a", "b", at(T0));
        cache.forget("a", "b");
        assert_eq!(
            cache.lookup("a", "b", at(T0 + 100 * WEEK)),
            Lookup::Found { native_id: "mine".into(), how: MatchKind::Metadata }
        );
        cache.prune(at(T0 + 100 * WEEK));
        assert_eq!(cache.len(), 1);
        // The user can still change their mind.
        cache.put_manual("a", "b", "other");
        assert_eq!(
            cache.lookup("a", "b", at(T0)),
            Lookup::Found { native_id: "other".into(), how: MatchKind::Metadata }
        );
        cache.forget_manual("a", "b");
        assert_eq!(cache.lookup("a", "b", at(T0)), Lookup::Unknown);
    }

    #[test]
    fn forget_drops_automatic_entries() {
        let mut cache = MatchCache::default();
        cache.put_found("a", "b", "n", MatchKind::Isrc);
        cache.forget("a", "b");
        assert!(cache.is_empty());
    }

    #[test]
    fn prune_drops_only_expired_misses() {
        let mut cache = MatchCache::default();
        cache.put_missing("old", "b", at(T0));
        cache.put_missing("new", "b", at(T0 + WEEK));
        cache.put_found("found", "b", "n", MatchKind::Isrc);
        cache.prune(at(T0 + WEEK + 10));
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.lookup("old", "b", at(T0 + WEEK + 10)), Lookup::Unknown);
        assert_eq!(cache.lookup("new", "b", at(T0 + WEEK + 10)), Lookup::Missing);
    }

    #[test]
    fn the_cache_survives_a_round_trip_through_json() {
        let mut cache = MatchCache::default();
        cache.put_found("ytm:1", "casa", "s9", MatchKind::Isrc);
        cache.put_manual("ytm:2", "casa", "s10");
        cache.put_missing("ytm:3", "casa", at(T0));
        let json = serde_json::to_string(&cache).unwrap();
        let back: MatchCache = serde_json::from_str(&json).unwrap();
        assert_eq!(back, cache);
        // The manual flag came back too.
        let mut back = back;
        back.put_found("ytm:2", "casa", "auto", MatchKind::Isrc);
        assert_eq!(
            back.lookup("ytm:2", "casa", at(T0)),
            Lookup::Found { native_id: "s10".into(), how: MatchKind::Metadata }
        );
        // Writing twice gives the same text.
        assert_eq!(serde_json::to_string(&cache).unwrap(), json);
    }

    #[test]
    fn a_damaged_saved_cache_keeps_the_good_rows() {
        let value = json!({
            "entries": [
                { "source": "a", "target": "b", "entry": { "state": "found", "native_id": "n", "how": "isrc" } },
                { "source": "c", "target": "d", "entry": { "state": "who knows" } },
                "junk",
                { "source": "e", "target": "f", "entry": { "state": "missing", "since": 5 } }
            ]
        });
        let cache = MatchCache::from_value_lossy(&value);
        assert_eq!(cache.len(), 2);
        assert_eq!(MatchCache::from_value_lossy(&json!(null)).len(), 0);
        assert_eq!(MatchCache::from_value_lossy(&json!({ "entries": 3 })).len(), 0);
    }

    // ------------------------------------------------------------ streams

    fn key(native: &str) -> StreamKey {
        StreamKey { provider: "ytm".into(), native_id: native.into(), max: Quality::High }
    }

    fn stream_expiring(secs: u64) -> StreamInfo {
        let mut info = StreamInfo::http("https://x/y");
        info.expires_at = Some(at(secs));
        info
    }

    #[test]
    fn a_stream_is_served_until_it_expires() {
        let mut cache = StreamCache::default();
        assert!(cache.put(key("a"), stream_expiring(T0 + 3600), at(T0)));
        assert!(cache.get(&key("a"), at(T0 + 10)).is_some());
        assert!(cache.get(&key("a"), at(T0 + 3000)).is_some());
        // Inside the safety margin it is already too late.
        assert!(cache.get(&key("a"), at(T0 + 3600 - 30)).is_none());
        // And it was dropped, not just skipped.
        assert!(cache.is_empty());
    }

    #[test]
    fn a_stream_with_no_expiry_is_not_kept() {
        let mut cache = StreamCache::default();
        assert!(!cache.put(key("a"), StreamInfo::http("https://x/y"), at(T0)));
        assert!(cache.is_empty());
        assert!(!cache.put(key("a"), stream_expiring(T0 + 10), at(T0)));
        assert!(!cache.put(key("a"), stream_expiring(T0 - 10), at(T0)));
    }

    #[test]
    fn the_cap_is_part_of_the_key() {
        let mut cache = StreamCache::default();
        cache.put(key("a"), stream_expiring(T0 + 3600), at(T0));
        let other = StreamKey { max: Quality::Low, ..key("a") };
        assert!(cache.get(&other, at(T0)).is_none());
        assert!(cache.get(&key("a"), at(T0)).is_some());
    }

    #[test]
    fn forgetting_a_song_drops_it_at_every_quality_and_only_it() {
        let mut cache = StreamCache::default();
        cache.put(key("a"), stream_expiring(T0 + 3600), at(T0));
        cache.put(StreamKey { max: Quality::Low, ..key("a") }, stream_expiring(T0 + 3600), at(T0));
        cache.put(key("b"), stream_expiring(T0 + 3600), at(T0));
        cache.put(StreamKey { provider: "casa".into(), ..key("a") }, stream_expiring(T0 + 3600), at(T0));
        assert_eq!(cache.forget("ytm", "a"), 2);
        assert!(cache.get(&key("a"), at(T0)).is_none());
        assert!(cache.get(&key("b"), at(T0)).is_some());
        assert!(cache.get(&StreamKey { provider: "casa".into(), ..key("a") }, at(T0)).is_some());
        assert_eq!(cache.forget("ytm", "a"), 0);
    }

    #[test]
    fn the_cache_stays_bounded() {
        let mut cache = StreamCache::default();
        for i in 0..(MAX_STREAMS as u64 + 50) {
            cache.put(key(&i.to_string()), stream_expiring(T0 + 3600 + i), at(T0));
        }
        assert_eq!(cache.len(), MAX_STREAMS);
        // The ones that expire last stay.
        let last = MAX_STREAMS as u64 + 49;
        assert!(cache.get(&key(&last.to_string()), at(T0)).is_some());
        assert!(cache.get(&key("0"), at(T0)).is_none());
    }
}
