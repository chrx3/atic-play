//! Pure playback rules for gapless, crossfade and speed: which song to preload, when the
//! preload stops being valid and how a handover advances the state without an `Ended`.
//!
//! Everything here is pure (no threads, no audio engine): the model wires the clock, the queue
//! and the scrobbler to it, and the tests pin the rules down.

use play_provider::{Card, Shelf, Track};

use crate::model::RepeatMode;

/// The speeds the "Reproduciendo" sheet offers, from slowest to fastest.
pub const SPEED_STEPS: [f32; 6] = [0.5, 0.75, 1.0, 1.25, 1.5, 2.0];

/// Keeps a speed inside what the engine accepts (0.5..=2.0); nonsense means normal speed.
pub fn sanitize_speed(speed: f32) -> f32 {
    if !speed.is_finite() {
        1.0
    } else {
        speed.clamp(0.5, 2.0)
    }
}

/// The closest offered speed to `speed` (for the `[` and `]` keys and for damaged values).
pub fn snap_speed(speed: f32) -> f32 {
    let speed = sanitize_speed(speed);
    let mut best = SPEED_STEPS[0];
    let mut best_dist = f32::MAX;
    for step in SPEED_STEPS {
        let dist = (step - speed).abs();
        if dist < best_dist {
            best_dist = dist;
            best = step;
        }
    }
    best
}

/// One step up (`up`) or down in the offered speeds, from `speed`.
pub fn step_speed(speed: f32, up: bool) -> f32 {
    let speed = snap_speed(speed);
    let at = SPEED_STEPS
        .iter()
        .position(|step| (*step - speed).abs() < 1e-6)
        .unwrap_or(2);
    if up {
        SPEED_STEPS[(at + 1).min(SPEED_STEPS.len() - 1)]
    } else {
        SPEED_STEPS[at.saturating_sub(1)]
    }
}

/// "1×", "1,5×": the decimal comma of the reader, without trailing zeros.
pub fn speed_label(speed: f32) -> String {
    let speed = sanitize_speed(speed);
    let mut text = format!("{speed:.2}");
    while text.contains('.') && text.ends_with('0') {
        text.pop();
    }
    if text.ends_with('.') {
        text.pop();
    }
    format!("{}×", text.replace('.', ","))
}

/// "Apagado" or "3 s" for the crossfade slider.
pub fn crossfade_label(secs: u8) -> String {
    if secs == 0 {
        "Apagado".to_string()
    } else if secs == 1 {
        "1 s".to_string()
    } else {
        format!("{secs} s")
    }
}

/// Index of the song to preload from `queue` without taking it out: the first one, or a random
/// one with shuffle on. `None` when there is nothing to preload.
pub fn peek_queue_index(queue: &[Track], shuffle: bool, random: u64) -> Option<usize> {
    if queue.is_empty() {
        return None;
    }
    Some(if shuffle { random as usize % queue.len() } else { 0 })
}

/// What `decide_preload` chose, with where the pick lives so the handover removes exactly the
/// picked occurrence (with shuffle and duplicates the first match is not necessarily it).
pub struct PreloadPick {
    pub track: Track,
    /// Index in `queue` when the pick came from it.
    pub queue_index: Option<usize>,
    /// Index in `seed_queue` when the pick restarted the repeat-all cycle.
    pub cycle_index: Option<usize>,
}

/// Which song to decode ahead while `current` plays: the next one in the queue, the start of the
/// repeat-all cycle when the queue ran out, or the same song with repeat-one. `None` when the
/// list is over. It never changes the queue: the handover takes the song out.
pub fn decide_preload(
    current: &Track,
    queue: &[Track],
    seed_queue: &[Track],
    shuffle: bool,
    repeat: RepeatMode,
    random: u64,
) -> Option<PreloadPick> {
    if repeat == RepeatMode::One {
        return Some(PreloadPick { track: current.clone(), queue_index: None, cycle_index: None });
    }
    if let Some(at) = peek_queue_index(queue, shuffle, random) {
        return queue.get(at).cloned().map(|track| PreloadPick {
            track,
            queue_index: Some(at),
            cycle_index: None,
        });
    }
    if repeat == RepeatMode::All && !seed_queue.is_empty() {
        let at = if shuffle { random as usize % seed_queue.len() } else { 0 };
        return seed_queue.get(at).cloned().map(|track| PreloadPick {
            track,
            queue_index: None,
            cycle_index: Some(at),
        });
    }
    None
}

/// Why the pending preload stopped being the next song.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Invalidate {
    /// The user chose another song, or the song changed by hand.
    ManualSelect,
    /// The queue was edited (add, remove, move, clear, undo): the next song may be another one.
    QueueEdited,
    /// Shuffle or repeat changed: the next song is computed differently.
    ModeChanged,
    /// The sources or the hub changed: the streams are resolved again.
    SourceChanged,
    /// The speed changed: the pending head was baked at the old tempo.
    SpeedChanged,
    /// The sleep timer ("al terminar esta canción") forbids starting another song.
    SleepEndOfTrack,
}

/// Whether the preload must be forgotten for `reason`. Every reason here invalidates: there is
/// no queue edit that keeps the next song guaranteed, and re-resolving is cheap next to playing
/// the wrong song. Seeks inside the same song do not reach this function (they keep the song).
pub fn preload_invalidated(_reason: Invalidate) -> bool {
    true
}

/// How a gapless handover advances the queue, for the model to apply with the scrobbler and the
/// session. It mirrors `Model::pick_next`/`next`, but the song is already known (the preloaded
/// one) instead of being picked now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Handover {
    /// The preloaded song was the next one in the queue: take it out (first occurrence).
    TakeFromQueue,
    /// The queue was empty and repeat-all started the cycle over with this song.
    RestartCycle,
    /// Repeat-one preloaded the same song: the queue stays as it is.
    RepeatOne,
}

/// Tells how `preloaded` relates to the queue and the cycle, so the model updates them like a
/// normal `next()`. Repeat-one to itself wins over the queue (the same song may also be queued).
pub fn classify_handover(
    current_id: &str,
    preloaded_id: &str,
    queue: &[Track],
    repeat: RepeatMode,
) -> Handover {
    if repeat == RepeatMode::One && preloaded_id == current_id {
        return Handover::RepeatOne;
    }
    if queue.iter().any(|track| track.id == preloaded_id) {
        Handover::TakeFromQueue
    } else {
        Handover::RestartCycle
    }
}

/// Which occurrence the handover removes: the one the preload picked, while it is still there.
/// Otherwise the first occurrence, for a queue that changed without invalidating the preload
/// (which should not happen: every edit drops it).
pub fn handover_remove_index(stored: Option<usize>, items: &[Track], id: &str) -> Option<usize> {
    if let Some(at) = stored
        && items.get(at).is_some_and(|track| track.id == id)
    {
        return Some(at);
    }
    items.iter().position(|track| track.id == id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song(id: &str) -> Track {
        Track {
            id: id.to_string(),
            title: format!("song {id}"),
            ..Track::default()
        }
    }

    fn ids(tracks: &[Track]) -> Vec<&str> {
        tracks.iter().map(|track| track.id.as_str()).collect()
    }

    #[test]
    fn speeds_are_sanitized_snapped_and_stepped() {
        assert_eq!(sanitize_speed(1.5), 1.5);
        assert_eq!(sanitize_speed(99.0), 2.0);
        assert_eq!(sanitize_speed(0.1), 0.5);
        assert_eq!(sanitize_speed(f32::NAN), 1.0);
        assert_eq!(snap_speed(1.3), 1.25);
        assert_eq!(snap_speed(1.4), 1.5);
        assert_eq!(step_speed(1.0, true), 1.25);
        assert_eq!(step_speed(1.0, false), 0.75);
        assert_eq!(step_speed(2.0, true), 2.0);
        assert_eq!(step_speed(0.5, false), 0.5);
        assert_eq!(speed_label(1.0), "1×");
        assert_eq!(speed_label(1.5), "1,5×");
        assert_eq!(speed_label(1.25), "1,25×");
        assert_eq!(crossfade_label(0), "Apagado");
        assert_eq!(crossfade_label(1), "1 s");
        assert_eq!(crossfade_label(4), "4 s");
    }

    #[test]
    fn the_preload_is_the_next_song_in_each_mode() {
        let current = song("ytm:a");
        let queue = vec![song("ytm:b"), song("ytm:c")];
        let cycle = vec![song("ytm:a"), song("ytm:b"), song("ytm:c")];
        // No shuffle, no repeat: the first of the queue.
        let pick = decide_preload(&current, &queue, &cycle, false, RepeatMode::Off, 0).unwrap();
        assert_eq!(pick.track.id, "ytm:b");
        assert_eq!(pick.queue_index, Some(0));
        assert_eq!(pick.cycle_index, None);
        // Shuffle picks by the random number.
        let picked = decide_preload(&current, &queue, &cycle, true, RepeatMode::Off, 1).unwrap();
        assert_eq!(picked.track.id, queue[1 % queue.len()].id);
        assert_eq!(picked.queue_index, Some(1 % queue.len()));
        // Repeat-one preloads the same song, even with a queue behind.
        let pick = decide_preload(&current, &queue, &cycle, false, RepeatMode::One, 0).unwrap();
        assert_eq!(pick.track.id, "ytm:a");
        assert_eq!((pick.queue_index, pick.cycle_index), (None, None));
        // No queue and repeat-all starts the cycle over.
        let empty: Vec<Track> = Vec::new();
        let pick = decide_preload(&current, &empty, &cycle, false, RepeatMode::All, 0).unwrap();
        assert_eq!(pick.track.id, "ytm:a");
        assert_eq!(pick.cycle_index, Some(0));
        // No queue and no repeat: nothing to preload.
        assert!(decide_preload(&current, &empty, &cycle, false, RepeatMode::Off, 0).is_none());
        assert!(decide_preload(&current, &empty, &[], false, RepeatMode::All, 0).is_none());
    }

    #[test]
    fn every_invalidation_reason_forgets_the_preload() {
        for reason in [
            Invalidate::ManualSelect,
            Invalidate::QueueEdited,
            Invalidate::ModeChanged,
            Invalidate::SourceChanged,
            Invalidate::SpeedChanged,
            Invalidate::SleepEndOfTrack,
        ] {
            assert!(preload_invalidated(reason), "{reason:?}");
        }
    }

    #[test]
    fn the_handover_mirrors_a_normal_next() {
        let queue = vec![song("ytm:b"), song("ytm:c")];
        assert_eq!(
            classify_handover("ytm:a", "ytm:b", &queue, RepeatMode::Off),
            Handover::TakeFromQueue
        );
        assert_eq!(
            classify_handover("ytm:a", "ytm:a", &queue, RepeatMode::One),
            Handover::RepeatOne
        );
        // Not in the queue: the cycle started over (or shuffle picked outside it).
        assert_eq!(
            classify_handover("ytm:c", "ytm:a", &[], RepeatMode::All),
            Handover::RestartCycle
        );
        assert_eq!(ids(&queue), ["ytm:b", "ytm:c"]);
    }

    #[test]
    fn the_handover_removes_the_picked_occurrence_not_the_first() {
        // `[A, B, A]` with shuffle: the preload drew the second `A` (index 2), so the handover
        // takes that one out, like `pick_next` would, instead of the first occurrence.
        let cycle = vec![song("a"), song("b"), song("a")];
        let pick = decide_preload(&song("x"), &[], &cycle, true, RepeatMode::All, 2).unwrap();
        assert_eq!(pick.track.id, "a");
        assert_eq!(pick.cycle_index, Some(2));
        assert_eq!(handover_remove_index(pick.cycle_index, &cycle, "a"), Some(2));
        // Same for a pick straight from the queue.
        let queue = vec![song("a"), song("b"), song("a")];
        let pick = decide_preload(&song("x"), &queue, &[], true, RepeatMode::Off, 2).unwrap();
        assert_eq!(pick.queue_index, Some(2));
        assert_eq!(handover_remove_index(pick.queue_index, &queue, "a"), Some(2));
        // A stored index that no longer matches falls back to the first occurrence.
        let moved = vec![song("b"), song("a")];
        assert_eq!(handover_remove_index(Some(2), &moved, "a"), Some(1));
        assert_eq!(handover_remove_index(Some(0), &moved, "a"), Some(1));
        assert_eq!(handover_remove_index(None, &moved, "a"), Some(1));
        assert_eq!(handover_remove_index(Some(9), &queue, "a"), Some(0));
        assert_eq!(handover_remove_index(Some(0), &queue, "z"), None);
    }
}

/// What a tap on a song does, given what is loaded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TapOn {
    /// A different song: start it.
    Start,
    /// The one already sounding or on its way: a second tap must not start it over.
    Ignore,
    /// The one already loaded but paused: pick it up where it was.
    Resume,
}

/// The tap on a song, from whether it is the loaded one and where playback is.
pub fn tap_on(is_current: bool, resolving: bool, loading_audio: bool, playing: bool) -> TapOn {
    match (is_current, resolving || loading_audio || playing) {
        (false, _) => TapOn::Start,
        (true, true) => TapOn::Ignore,
        (true, false) => TapOn::Resume,
    }
}

#[cfg(test)]
mod tap_tests {
    use super::*;

    #[test]
    fn a_second_tap_on_the_song_that_plays_does_not_restart_it() {
        assert_eq!(tap_on(true, false, false, true), TapOn::Ignore, "sounding");
        assert_eq!(tap_on(true, true, false, true), TapOn::Ignore, "resolving its stream");
        assert_eq!(tap_on(true, false, true, true), TapOn::Ignore, "loading its audio");
        assert_eq!(tap_on(true, false, false, false), TapOn::Resume, "paused");
        assert_eq!(tap_on(false, false, false, true), TapOn::Start, "another song");
        assert_eq!(tap_on(false, true, true, false), TapOn::Start);
    }
}

/// How many songs the home page remembers having played.
pub const RECENT_PLAYS: usize = 40;

/// Puts `track` first in the list of recent plays: a song heard again moves up instead of
/// repeating, and the list never grows past `cap`.
pub fn remember_play(plays: &mut Vec<Track>, track: &Track, cap: usize) {
    plays.retain(|known| known.id != track.id);
    plays.insert(0, track.clone());
    plays.truncate(cap);
}

/// The home shelves with what was played here put in front. The server decides
/// «Vuelve a escucharlo» from its own history and the app never reported a play to it, so a
/// song heard a minute ago did not show up: the recent plays go first in that shelf (or make it
/// when it is not there), and what the server listed follows without repeating them.
pub fn shelves_with_recent_plays(shelves: &[Shelf], recent: &[Track]) -> Vec<Shelf> {
    const SHOWN: usize = 12;
    const KEPT: usize = 18;
    let mut result = shelves.to_vec();
    if recent.is_empty() {
        return result;
    }
    let again = |shelf: &Shelf| {
        let title = shelf.title.to_lowercase();
        title.contains("escucharlo") || title.contains("listen again") || title.contains("volver a escuchar")
    };
    let mut cards: Vec<Card> = recent.iter().take(SHOWN).cloned().map(Card::Song).collect();
    match result.iter().position(again) {
        Some(index) => {
            let heard: std::collections::HashSet<&str> =
                recent.iter().take(SHOWN).map(|track| track.id.as_str()).collect();
            cards.extend(
                result[index]
                    .cards
                    .iter()
                    .filter(|card| !matches!(card, Card::Song(track) if heard.contains(track.id.as_str())))
                    .cloned(),
            );
            cards.truncate(KEPT);
            result[index].cards = cards;
        }
        None => result.insert(
            0,
            Shelf {
                title: "Vuelve a escucharlo".to_string(),
                cards,
            },
        ),
    }
    result
}

#[cfg(test)]
mod recent_plays_tests {
    use super::*;

    fn track(id: &str) -> Track {
        Track { id: id.to_string(), title: id.to_string(), ..Track::default() }
    }

    fn ids(shelf: &Shelf) -> Vec<String> {
        shelf
            .cards
            .iter()
            .map(|card| match card {
                Card::Song(track) => track.id.clone(),
                other => format!("other:{}", other.title()),
            })
            .collect()
    }

    #[test]
    fn a_song_heard_again_moves_up_and_the_list_is_capped() {
        let mut plays = vec![track("a"), track("b"), track("c")];
        remember_play(&mut plays, &track("c"), 3);
        assert_eq!(plays.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["c", "a", "b"]);
        remember_play(&mut plays, &track("d"), 3);
        assert_eq!(plays.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["d", "c", "a"]);
    }

    #[test]
    fn what_was_played_goes_first_in_listen_again_without_repeating() {
        let shelves = vec![
            Shelf { title: "Hecho para ti".into(), cards: vec![Card::Song(track("x"))] },
            Shelf {
                title: "Vuelve a escucharlo".into(),
                cards: vec![Card::Song(track("old1")), Card::Song(track("new1")), Card::Song(track("old2"))],
            },
        ];
        let recent = vec![track("new1"), track("new2")];
        let merged = shelves_with_recent_plays(&shelves, &recent);
        assert_eq!(merged.len(), 2);
        assert_eq!(ids(&merged[1]), ["new1", "new2", "old1", "old2"]);
        // The other shelves stay as they were.
        assert_eq!(merged[0], shelves[0]);
    }

    #[test]
    fn without_the_shelf_the_plays_make_it_at_the_top() {
        let shelves = vec![Shelf { title: "Hecho para ti".into(), cards: vec![] }];
        let merged = shelves_with_recent_plays(&shelves, &[track("a")]);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].title, "Vuelve a escucharlo");
        assert_eq!(ids(&merged[0]), ["a"]);
    }

    #[test]
    fn nothing_played_changes_nothing_and_the_english_title_matches() {
        let shelves = vec![Shelf { title: "Listen again".into(), cards: vec![Card::Song(track("s"))] }];
        assert_eq!(shelves_with_recent_plays(&shelves, &[]), shelves);
        let merged = shelves_with_recent_plays(&shelves, &[track("p")]);
        assert_eq!(merged.len(), 1);
        assert_eq!(ids(&merged[0]), ["p", "s"]);
    }
}

/// The home shelves with the discovery shelves after «Vuelve a escucharlo» (or first, when there
/// is none): the page opens with what was heard, then with what could be next.
pub fn with_discovery(mut shelves: Vec<Shelf>, discover: &[Shelf]) -> Vec<Shelf> {
    if discover.is_empty() {
        return shelves;
    }
    let again = |shelf: &Shelf| {
        let title = shelf.title.to_lowercase();
        title.contains("escucharlo") || title.contains("listen again") || title.contains("volver a escuchar")
    };
    let at = shelves.iter().position(again).map_or(0, |index| index + 1);
    for (offset, shelf) in discover.iter().enumerate() {
        shelves.insert(at + offset, shelf.clone());
    }
    shelves
}

/// A song the discovery shelves start from, and why: heard here or liked.
#[derive(Clone, Debug, PartialEq)]
pub struct DiscoverSeed {
    pub track: Track,
    pub liked: bool,
}

/// How many discovery shelves the home page shows at most.
pub const DISCOVER_SHELVES: usize = 3;

/// The songs to ask «what comes next» of: the latest heard, one per artist so the shelves do not
/// repeat each other, and a liked song from yet another artist. Two plays and a like at most (a
/// third play when nothing is liked).
pub fn discover_seeds(recent: &[Track], liked: &[Track]) -> Vec<DiscoverSeed> {
    let mut seeds: Vec<DiscoverSeed> = Vec::new();
    let taken = |seeds: &[DiscoverSeed], artist: &str| seeds.iter().any(|seed| seed.track.artist == artist);
    let like = liked.iter().find(|track| !recent.iter().take(DISCOVER_SHELVES).any(|r| r.artist == track.artist));
    let plays = if like.is_some() { DISCOVER_SHELVES - 1 } else { DISCOVER_SHELVES };
    for track in recent {
        if seeds.len() >= plays {
            break;
        }
        if !track.artist.is_empty() && !taken(&seeds, &track.artist) {
            seeds.push(DiscoverSeed { track: track.clone(), liked: false });
        }
    }
    if let Some(track) = like
        && !taken(&seeds, &track.artist)
    {
        seeds.push(DiscoverSeed { track: track.clone(), liked: true });
    }
    seeds
}

/// The shelf for one seed: what the radio of the song offers, without what is already known
/// (played or liked), the song itself, repeats or the same artist's own songs more than a few
/// times. `None` when too little is left to make a shelf of.
pub fn discover_shelf(seed: &DiscoverSeed, candidates: &[Track], known: &std::collections::HashSet<String>) -> Option<Shelf> {
    const MIN: usize = 4;
    const MAX: usize = 12;
    const SAME_ARTIST: usize = 3;
    let mut seen = std::collections::HashSet::new();
    let mut same_artist = 0;
    let mut cards = Vec::new();
    for track in candidates {
        if track.id == seed.track.id || known.contains(&track.id) || !seen.insert(track.id.clone()) {
            continue;
        }
        if track.artist == seed.track.artist {
            same_artist += 1;
            if same_artist > SAME_ARTIST {
                continue;
            }
        }
        cards.push(Card::Song(track.clone()));
        if cards.len() >= MAX {
            break;
        }
    }
    (cards.len() >= MIN).then(|| Shelf {
        title: if seed.liked {
            format!("Porque te gustó «{}»", seed.track.title)
        } else {
            format!("Porque escuchaste «{}»", seed.track.title)
        },
        cards,
    })
}

#[cfg(test)]
mod discover_tests {
    use super::*;
    use std::collections::HashSet;

    fn song(id: &str, artist: &str) -> Track {
        Track { id: id.into(), title: format!("t-{id}"), artist: artist.into(), ..Track::default() }
    }

    #[test]
    fn seeds_are_one_per_artist_and_a_like_from_another() {
        let recent = vec![song("1", "A"), song("2", "A"), song("3", "B"), song("4", "C")];
        let liked = vec![song("l1", "A"), song("l2", "D")];
        let seeds = discover_seeds(&recent, &liked);
        let ids: Vec<&str> = seeds.iter().map(|s| s.track.id.as_str()).collect();
        // Two plays (A, B) and the first liked song of an artist not in the latest plays.
        assert_eq!(ids, ["1", "3", "l2"]);
        assert_eq!(seeds.iter().map(|s| s.liked).collect::<Vec<_>>(), [false, false, true]);
        // With nothing liked, three plays.
        let only_plays = discover_seeds(&recent, &[]);
        assert_eq!(only_plays.len(), 3);
        // With nothing at all, no seeds.
        assert!(discover_seeds(&[], &[]).is_empty());
    }

    #[test]
    fn the_shelf_leaves_out_what_is_known_and_repeats() {
        let seed = DiscoverSeed { track: song("s", "A"), liked: false };
        let candidates = vec![
            song("s", "A"),          // the seed itself
            song("known", "B"),      // already played
            song("n1", "B"),
            song("n1", "B"),         // repeated
            song("n2", "C"),
            song("n3", "D"),
            song("n4", "E"),
        ];
        let known: HashSet<String> = ["known".to_string()].into();
        let shelf = discover_shelf(&seed, &candidates, &known).expect("enough new songs");
        let ids: Vec<String> = shelf.cards.iter().map(|c| match c { Card::Song(t) => t.id.clone(), _ => String::new() }).collect();
        assert_eq!(ids, ["n1", "n2", "n3", "n4"]);
        assert_eq!(shelf.title, "Porque escuchaste «t-s»");
        let liked = DiscoverSeed { track: song("s", "A"), liked: true };
        assert_eq!(discover_shelf(&liked, &candidates, &known).unwrap().title, "Porque te gustó «t-s»");
    }

    #[test]
    fn too_few_new_songs_make_no_shelf_and_one_artist_does_not_fill_it() {
        let seed = DiscoverSeed { track: song("s", "A"), liked: false };
        let few = vec![song("a", "B"), song("b", "C")];
        assert!(discover_shelf(&seed, &few, &HashSet::new()).is_none());
        let same: Vec<Track> = (0..10).map(|i| song(&format!("x{i}"), "A")).collect();
        // Only three of the seed's own artist, so the shelf stays below the minimum.
        assert!(discover_shelf(&seed, &same, &HashSet::new()).is_none());
    }
}

/// How long a song must have sounded before it is reported to YouTube Music: a song skipped in
/// the first seconds is not a listen, and must not teach the recommendations.
pub const LISTEN_REPORT_AFTER_SECS: f32 = 8.;

/// Whether the song that started sounding `heard` seconds ago is to be reported now.
pub fn listen_report_due(heard: f32, already_reported: bool) -> bool {
    !already_reported && heard >= LISTEN_REPORT_AFTER_SECS
}

#[cfg(test)]
mod listen_report_tests {
    use super::*;

    #[test]
    fn a_song_is_reported_once_after_the_first_seconds() {
        assert!(!listen_report_due(2., false), "skipped at once: not a listen");
        assert!(!listen_report_due(LISTEN_REPORT_AFTER_SECS - 0.1, false));
        assert!(listen_report_due(LISTEN_REPORT_AFTER_SECS, false));
        assert!(!listen_report_due(60., true), "only once per play");
    }
}
