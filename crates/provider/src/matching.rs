//! Deciding whether two catalog entries are the same recording. Pure: no network.
//!
//! The rule is strict on purpose: a missed match costs a fallback or a "not available", a wrong
//! one plays the wrong song. A version label (live, remix, acoustic…) is part of what a song is,
//! so it is kept apart from the title and compared, never thrown away with the other noise.

use std::collections::{BTreeSet, HashMap};
use std::time::Duration;

use crate::types::Track;

/// From this score up, a candidate is accepted without asking.
pub const AUTO_THRESHOLD: f32 = 85.;
/// From this score up (and below [`AUTO_THRESHOLD`]), a human should look.
pub const REVIEW_THRESHOLD: f32 = 60.;

/// Titles that are less alike than this never match, whatever the rest says.
const MIN_TITLE_SIMILARITY: f32 = 0.75;
/// An automatic match needs a title this close; below it the best answer is "review".
const AUTO_TITLE_SIMILARITY: f32 = 0.9;

const TITLE_POINTS: f32 = 40.;
const ARTIST_POINTS: f32 = 30.;
const DURATION_BONUS: f32 = 30.;
const DURATION_NEUTRAL: f32 = 15.;
const DURATION_PENALTY: f32 = -30.;
const CLOSE: Duration = Duration::from_secs(3);
const NEAR: Duration = Duration::from_secs(5);

/// A label that says which version of a song this is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum VersionTag {
    Live,
    Remix,
    Acoustic,
    Remaster,
    RadioEdit,
    Instrumental,
    Explicit,
    Clean,
}

impl VersionTag {
    /// How much it hurts when only one of the two songs has this label.
    fn mismatch_penalty(self) -> f32 {
        match self {
            // A different recording or arrangement.
            VersionTag::Live
            | VersionTag::Remix
            | VersionTag::Acoustic
            | VersionTag::Instrumental
            | VersionTag::RadioEdit => 45.,
            // Same performance, different master.
            VersionTag::Remaster => 10.,
            // Often the same audio, and many sources do not say.
            VersionTag::Explicit | VersionTag::Clean => 5.,
        }
    }
}

/// A title split into what the song is called and which version it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NormalizedTitle {
    /// Lowercase, no diacritics, no punctuation, no `feat.` and no noise such as "(Official
    /// Video)". Brackets that are not recognised stay in: "(Taylor's Version)" is not noise.
    pub base: String,
    pub tags: BTreeSet<VersionTag>,
}

// ---------------------------------------------------------------- normalization

/// Lowercase and strip accents, without pulling in a Unicode crate. Covers Latin scripts; other
/// scripts are only lowercased.
fn fold(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for original in text.chars() {
        for c in original.to_lowercase() {
            match c {
                'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' => out.push('a'),
                'æ' => out.push_str("ae"),
                'ç' | 'ć' | 'č' => out.push('c'),
                'ď' | 'đ' => out.push('d'),
                'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ė' | 'ę' | 'ě' => out.push('e'),
                'ğ' => out.push('g'),
                'ì' | 'í' | 'î' | 'ï' | 'ī' | 'ı' => out.push('i'),
                'ł' => out.push('l'),
                'ñ' | 'ń' | 'ň' => out.push('n'),
                'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ő' => out.push('o'),
                'œ' => out.push_str("oe"),
                'ř' => out.push('r'),
                'ś' | 'š' | 'ş' => out.push('s'),
                'ß' => out.push_str("ss"),
                'ť' | 'ţ' => out.push('t'),
                'ù' | 'ú' | 'û' | 'ü' | 'ū' | 'ů' | 'ű' => out.push('u'),
                'ý' | 'ÿ' => out.push('y'),
                'ź' | 'ž' | 'ż' => out.push('z'),
                // Combining accents of text that was not precomposed.
                '\u{0300}'..='\u{036f}' => {}
                other => out.push(other),
            }
        }
    }
    out
}

/// Words only: punctuation becomes a space, apostrophes disappear ("don't" is "dont") and `&`
/// is "and".
fn clean_words(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_alphanumeric() {
            out.push(c);
        } else if matches!(c, '\'' | '’' | '‘' | '`') {
            // dropped
        } else if c == '&' {
            out.push_str(" and ");
        } else {
            out.push(' ');
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The text outside brackets (each bracket leaves a space) and the text inside each one.
fn split_brackets(text: &str) -> (String, Vec<String>) {
    let mut outside = String::new();
    let mut segments = Vec::new();
    let mut inside = String::new();
    let mut depth = 0usize;
    for c in text.chars() {
        match c {
            '(' | '[' | '{' => {
                if depth > 0 {
                    inside.push(c);
                } else {
                    outside.push(' ');
                }
                depth += 1;
            }
            ')' | ']' | '}' if depth > 0 => {
                depth -= 1;
                if depth == 0 {
                    segments.push(std::mem::take(&mut inside));
                } else {
                    inside.push(c);
                }
            }
            _ if depth > 0 => inside.push(c),
            _ => outside.push(c),
        }
    }
    // A bracket that never closed is just text.
    if depth > 0 {
        outside.push(' ');
        outside.push_str(&inside);
    }
    (outside, segments)
}

const FEAT_MARKERS: [&str; 5] = [" feat. ", " feat ", " ft. ", " ft ", " featuring "];

/// Cuts a trailing "feat. Someone" off a folded title.
fn strip_feat(text: &str) -> String {
    let padded = format!(" {text} ");
    let cut = FEAT_MARKERS
        .iter()
        .filter_map(|marker| padded.find(marker))
        .min()
        .unwrap_or(padded.len());
    padded[..cut].trim().to_string()
}

/// Things people add to titles that say nothing about which recording it is.
const NOISE_PHRASES: [&str; 17] = [
    "official video",
    "official music video",
    "official audio",
    "official lyric video",
    "official visualizer",
    "music video",
    "lyric video",
    "lyrics",
    "audio",
    "video",
    "video oficial",
    "audio oficial",
    "letra",
    "hd",
    "hq",
    "visualizer",
    "4k",
];

enum Piece {
    Tags(BTreeSet<VersionTag>),
    Noise,
    /// Not recognised: it stays in the title.
    Unknown(String),
}

/// What a bracketed or dash-separated piece of a title is.
fn classify(folded_piece: &str) -> Piece {
    let cleaned = clean_words(folded_piece);
    let words: Vec<&str> = cleaned.split(' ').filter(|word| !word.is_empty()).collect();
    if words.is_empty() {
        return Piece::Noise;
    }
    let has = |word: &str| words.contains(&word);
    let starts = |prefix: &str| words.iter().any(|word| word.starts_with(prefix));

    let mut tags = BTreeSet::new();
    if has("live") || has("vivo") || has("directo") || has("unplugged") {
        tags.insert(VersionTag::Live);
    }
    if has("acoustic") || has("acustico") || has("acustica") || has("unplugged") {
        tags.insert(VersionTag::Acoustic);
    }
    if has("remix") || has("rmx") || has("remixed") || (has("mix") && !has("original") && !has("radio")) {
        tags.insert(VersionTag::Remix);
    }
    if has("edit") || (has("radio") && (has("mix") || has("version"))) {
        tags.insert(VersionTag::RadioEdit);
    }
    if starts("remaster") {
        tags.insert(VersionTag::Remaster);
    }
    if has("instrumental") || has("karaoke") {
        tags.insert(VersionTag::Instrumental);
    }
    if starts("explicit") {
        tags.insert(VersionTag::Explicit);
    }
    if has("clean") {
        tags.insert(VersionTag::Clean);
    }
    if !tags.is_empty() {
        return Piece::Tags(tags);
    }

    // "Original Mix" names the plain song, not another version of it.
    if has("original") && has("mix") {
        return Piece::Noise;
    }

    let first = words[0];
    let is_credit = matches!(first, "feat" | "ft" | "featuring" | "with" | "con" | "prod" | "produced");
    let is_extra = matches!(first, "from" | "bonus" | "deluxe");
    let is_noise = NOISE_PHRASES.contains(&cleaned.as_str())
        || matches!(cleaned.as_str(), "album version" | "original version" | "single version");
    if is_credit || is_extra || is_noise {
        Piece::Noise
    } else {
        Piece::Unknown(cleaned)
    }
}

/// Splits a title into its base name and its version labels.
pub fn normalize_title(raw: &str) -> NormalizedTitle {
    let folded = fold(raw).replace(['–', '—'], "-");
    let (outside, mut pieces) = split_brackets(&folded);
    let mut parts = outside.split(" - ");
    let head = strip_feat(parts.next().unwrap_or_default());
    pieces.extend(parts.map(str::to_string));

    let mut base = clean_words(&head);
    let mut tags = BTreeSet::new();
    for piece in pieces {
        match classify(&piece) {
            Piece::Tags(found) => tags.extend(found),
            Piece::Noise => {}
            Piece::Unknown(words) => {
                if !base.is_empty() {
                    base.push(' ');
                }
                base.push_str(&words);
            }
        }
    }
    if base.is_empty() {
        base = clean_words(&folded);
    }
    NormalizedTitle { base, tags }
}

const ARTIST_SEPARATOR_WORDS: [&str; 12] = [
    " feat. ", " feat ", " ft. ", " ft ", " featuring ", " with ", " con ", " and ", " x ", " y ",
    " vs. ", " vs ",
];

/// The individual artists in a credit: "Ana & Beto feat. Cris" is `["ana", "beto", "cris"]`.
/// Lowercase, no accents, no leading "the".
pub fn artist_names(raw: &str) -> Vec<String> {
    let mut text = format!(" {} ", fold(raw));
    for separator in ARTIST_SEPARATOR_WORDS {
        text = text.replace(separator, "|");
    }
    let text: String = text
        .chars()
        .map(|c| if matches!(c, ',' | ';' | '/' | '&' | '+') { '|' } else { c })
        .collect();
    let mut names: Vec<String> = Vec::new();
    for part in text.split('|') {
        let cleaned = clean_words(part);
        let name = cleaned.strip_prefix("the ").unwrap_or(&cleaned).to_string();
        if !name.is_empty() && !names.contains(&name) {
            names.push(name);
        }
    }
    names
}

/// What to type in a provider's search box to find `track`: the base title and the first artist.
pub fn search_query(track: &Track) -> String {
    let title = normalize_title(&track.title).base;
    let artist = artist_names(&track.artist).into_iter().next().unwrap_or_default();
    format!("{title} {artist}").trim().to_string()
}

// ---------------------------------------------------------------- scoring

/// Dice coefficient over character pairs: 1 for equal strings, near 0 for unrelated ones.
fn similarity(a: &str, b: &str) -> f32 {
    if a == b {
        return 1.;
    }
    let pairs = |text: &str| {
        let chars: Vec<char> = text.chars().collect();
        let mut counts: HashMap<(char, char), u32> = HashMap::new();
        for pair in chars.windows(2) {
            *counts.entry((pair[0], pair[1])).or_default() += 1;
        }
        (counts, chars.len().saturating_sub(1) as u32)
    };
    let (left, left_total) = pairs(a);
    let (right, right_total) = pairs(b);
    if left_total == 0 || right_total == 0 {
        return 0.;
    }
    let shared: u32 = left
        .iter()
        .map(|(pair, count)| (*count).min(right.get(pair).copied().unwrap_or(0)))
        .sum();
    2. * shared as f32 / (left_total + right_total) as f32
}

/// How much of the shorter credit appears in the longer one, 0..=1. Guests that only one side
/// lists do not hurt; no artist in common gives 0.
fn artist_similarity(a: &str, b: &str) -> f32 {
    let left = artist_names(a);
    let right = artist_names(b);
    let (short, long) = if left.len() <= right.len() { (&left, &right) } else { (&right, &left) };
    if short.is_empty() {
        return 0.;
    }
    let shared = short
        .iter()
        .filter(|name| long.iter().any(|other| similarity(name, other) >= 0.85))
        .count();
    shared as f32 / short.len() as f32
}

fn duration_points(a: Option<Duration>, b: Option<Duration>) -> f32 {
    let known = |d: Option<Duration>| d.filter(|d| !d.is_zero());
    match (known(a), known(b)) {
        (Some(a), Some(b)) => {
            let gap = a.abs_diff(b);
            if gap <= CLOSE {
                DURATION_BONUS
            } else if gap <= NEAR {
                DURATION_NEUTRAL
            } else {
                DURATION_PENALTY
            }
        }
        _ => DURATION_NEUTRAL,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// The same recording: use it without asking.
    Auto,
    /// Probably, but not sure enough to act alone.
    Review,
    NoMatch,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Score {
    /// 0..=100.
    pub total: f32,
    pub verdict: Verdict,
}

impl Score {
    fn none() -> Self {
        Self { total: 0., verdict: Verdict::NoMatch }
    }
}

/// How likely `candidate` is the same recording as `source`.
///
/// Out of 100: title (40), artists (30) and length (30, or a penalty), minus a penalty for each
/// version label only one of them has. Titles or artists that do not resemble each other are
/// rejected outright.
pub fn score(source: &Track, candidate: &Track) -> Score {
    let wanted = normalize_title(&source.title);
    let offered = normalize_title(&candidate.title);
    let title = similarity(&wanted.base, &offered.base);
    if title < MIN_TITLE_SIMILARITY {
        return Score::none();
    }
    let artists = artist_similarity(&source.artist, &candidate.artist);
    if artists <= 0. {
        return Score::none();
    }
    let version_penalty: f32 = wanted
        .tags
        .symmetric_difference(&offered.tags)
        .map(|tag| tag.mismatch_penalty())
        .sum();

    let total = (TITLE_POINTS * title
        + ARTIST_POINTS * artists
        + duration_points(source.duration, candidate.duration)
        - version_penalty)
        .clamp(0., 100.);
    let verdict = if total >= AUTO_THRESHOLD && title >= AUTO_TITLE_SIMILARITY {
        Verdict::Auto
    } else if total >= REVIEW_THRESHOLD {
        Verdict::Review
    } else {
        Verdict::NoMatch
    };
    Score { total, verdict }
}

/// A candidate worth considering.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Match {
    /// Position in the slice that was searched.
    pub index: usize,
    pub score: Score,
}

/// Every candidate that is at least worth a look, best first (ties keep the provider's order).
pub fn rank(source: &Track, candidates: &[Track]) -> Vec<Match> {
    let mut found: Vec<Match> = candidates
        .iter()
        .enumerate()
        .map(|(index, candidate)| Match { index, score: score(source, candidate) })
        .filter(|found| found.score.verdict != Verdict::NoMatch)
        .collect();
    found.sort_by(|a, b| b.score.total.total_cmp(&a.score.total));
    found
}

/// The best candidate, only if it is good enough to use without asking.
pub fn best_auto(source: &Track, candidates: &[Track]) -> Option<Match> {
    rank(source, candidates)
        .into_iter()
        .next()
        .filter(|best| best.score.verdict == Verdict::Auto)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song(title: &str, artist: &str, secs: u64) -> Track {
        Track {
            id: title.into(),
            title: title.into(),
            artist: artist.into(),
            duration: Some(Duration::from_secs(secs)),
            ..Track::default()
        }
    }

    fn tags(title: &str) -> Vec<VersionTag> {
        normalize_title(title).tags.into_iter().collect()
    }

    // ------------------------------------------------------------ normalization

    #[test]
    fn titles_lose_case_accents_and_punctuation() {
        assert_eq!(normalize_title("  Canción de Amor!! ").base, "cancion de amor");
        assert_eq!(normalize_title("Don’t Stop Me Now").base, "dont stop me now");
        assert_eq!(normalize_title("Rock & Roll").base, "rock and roll");
        assert_eq!(normalize_title("Beyoncé – Halo").base, "beyonce halo");
        assert_eq!(normalize_title("Ñandú").base, "nandu");
        // Decomposed accents too.
        assert_eq!(normalize_title("Cafe\u{0301}").base, "cafe");
    }

    #[test]
    fn feat_and_noise_are_dropped() {
        assert_eq!(normalize_title("Song (feat. Someone)").base, "song");
        assert_eq!(normalize_title("Song [ft. Someone Else]").base, "song");
        assert_eq!(normalize_title("Song feat. Someone").base, "song");
        assert_eq!(normalize_title("Song ft Someone (Official Video)").base, "song");
        assert_eq!(normalize_title("Song (Official Audio)").base, "song");
        assert_eq!(normalize_title("Song (Deluxe Edition)").base, "song");
        assert_eq!(normalize_title("Song (Album Version)").base, "song");
        assert!(normalize_title("Song (feat. Someone)").tags.is_empty());
    }

    #[test]
    fn version_labels_are_kept_apart_from_the_title() {
        assert_eq!(tags("Yellow (Live)"), [VersionTag::Live]);
        assert_eq!(normalize_title("Yellow (Live)").base, "yellow");
        assert_eq!(tags("Yellow - Live at Wembley"), [VersionTag::Live]);
        assert_eq!(tags("Canción (En Vivo)"), [VersionTag::Live]);
        assert_eq!(tags("Song (Club Remix)"), [VersionTag::Remix]);
        assert_eq!(tags("Song - Extended Mix"), [VersionTag::Remix]);
        assert_eq!(tags("Song (Acoustic Version)"), [VersionTag::Acoustic]);
        assert_eq!(tags("Canción (Versión Acústica)"), [VersionTag::Acoustic]);
        assert_eq!(tags("Song - 2011 Remaster"), [VersionTag::Remaster]);
        assert_eq!(tags("Song (Remasterizado 2009)"), [VersionTag::Remaster]);
        assert_eq!(tags("Song (Radio Edit)"), [VersionTag::RadioEdit]);
        assert_eq!(tags("Song (Radio Mix)"), [VersionTag::RadioEdit]);
        assert_eq!(tags("Song (Instrumental)"), [VersionTag::Instrumental]);
        assert_eq!(tags("Song (Explicit)"), [VersionTag::Explicit]);
        assert_eq!(tags("Song (Clean)"), [VersionTag::Clean]);
        assert_eq!(tags("Song (Live) [Remastered]"), [VersionTag::Live, VersionTag::Remaster]);
        assert_eq!(tags("Song (Unplugged)"), [VersionTag::Live, VersionTag::Acoustic]);
        assert!(tags("Song (Original Mix)").is_empty());
    }

    #[test]
    fn an_original_mix_is_the_plain_song() {
        assert_eq!(normalize_title("Song (Original Mix)").base, "song");
        assert_eq!(normalize_title("Song - Original Mix").base, "song");
        let plain = song("Song", "Ana", 200);
        assert_eq!(score(&plain, &song("Song (Original Mix)", "Ana", 200)).verdict, Verdict::Auto);
    }

    #[test]
    fn words_that_look_like_labels_outside_brackets_are_just_the_title() {
        let title = normalize_title("Live Forever");
        assert_eq!(title.base, "live forever");
        assert!(title.tags.is_empty());
        assert!(normalize_title("Remix Culture").tags.is_empty());
    }

    #[test]
    fn unknown_brackets_stay_in_the_title() {
        assert_eq!(normalize_title("Love Story (Taylor's Version)").base, "love story taylors version");
        assert_eq!(normalize_title("Song - Part 2").base, "song part 2");
    }

    #[test]
    fn odd_titles_do_not_panic() {
        assert_eq!(normalize_title("").base, "");
        assert_eq!(normalize_title("(Live)").base, "live");
        assert_eq!(normalize_title("Song (unclosed").base, "song unclosed");
        assert_eq!(normalize_title("Song)").base, "song");
        assert_eq!(normalize_title("日本語の歌").base, "日本語の歌");
    }

    #[test]
    fn artists_are_split_and_cleaned() {
        assert_eq!(artist_names("Ana & Beto feat. Cris"), ["ana", "beto", "cris"]);
        assert_eq!(artist_names("The Beatles"), ["beatles"]);
        assert_eq!(artist_names("Sigur Rós, Björk"), ["sigur ros", "bjork"]);
        assert_eq!(artist_names("Ana, Ana"), ["ana"]);
        assert!(artist_names("  ").is_empty());
    }

    #[test]
    fn the_search_query_is_the_base_title_and_the_first_artist() {
        let track = song("Halo (Live at Wembley)", "Beyoncé feat. Jay", 200);
        assert_eq!(search_query(&track), "halo beyonce");
    }

    // ------------------------------------------------------------ scoring

    #[test]
    fn the_same_song_matches_automatically() {
        let a = song("Yellow", "Coldplay", 266);
        let b = song("Yellow", "Coldplay", 267);
        let score = score(&a, &b);
        assert_eq!(score.verdict, Verdict::Auto);
        assert_eq!(score.total, 100.);
    }

    #[test]
    fn cosmetic_differences_still_match() {
        let source = song("Don’t Stop Me Now", "Queen", 209);
        let candidate = song("Don't Stop Me Now (feat. Someone)", "Queen", 210);
        assert_eq!(score(&source, &candidate).verdict, Verdict::Auto);
        let accents = song("Canción de amor", "Los Éxitos", 180);
        let plain = song("Cancion de Amor", "Los Exitos", 181);
        assert_eq!(score(&accents, &plain).verdict, Verdict::Auto);
        let guests = song("Song", "Ana", 200);
        let with_guest = song("Song", "Ana feat. Beto", 200);
        assert_eq!(score(&guests, &with_guest).verdict, Verdict::Auto);
    }

    #[test]
    fn live_never_matches_the_studio_version() {
        let studio = song("Yellow", "Coldplay", 266);
        let live = song("Yellow (Live)", "Coldplay", 301);
        assert_eq!(score(&studio, &live).verdict, Verdict::NoMatch);
        // Not even when the length happens to agree.
        let same_length = song("Yellow - Live in Paris", "Coldplay", 266);
        assert_eq!(score(&studio, &same_length).verdict, Verdict::NoMatch);
        // And the other way around.
        assert_eq!(score(&live, &studio).verdict, Verdict::NoMatch);
    }

    #[test]
    fn remixes_acoustics_and_instrumentals_do_not_match_the_original() {
        let original = song("Levitating", "Dua Lipa", 203);
        for (title, secs) in [
            ("Levitating (Remix)", 203),
            ("Levitating (Acoustic)", 203),
            ("Levitating (Instrumental)", 203),
            ("Levitating - Radio Edit", 203),
            ("Levitating (Club Mix)", 330),
        ] {
            let other = song(title, "Dua Lipa", secs);
            assert_eq!(score(&original, &other).verdict, Verdict::NoMatch, "{title}");
        }
    }

    #[test]
    fn the_same_version_on_both_sides_matches() {
        let a = song("Yellow (Live)", "Coldplay", 301);
        let b = song("Yellow - Live", "Coldplay", 302);
        assert_eq!(score(&a, &b).verdict, Verdict::Auto);
    }

    #[test]
    fn a_remaster_is_a_light_penalty() {
        let original = song("Heroes", "David Bowie", 370);
        let remaster = song("Heroes (2017 Remaster)", "David Bowie", 371);
        let result = score(&original, &remaster);
        assert_eq!(result.verdict, Verdict::Auto);
        assert!(result.total < 100.);
        // With a looser length it drops to "review" instead of being accepted blindly.
        let off = song("Heroes (2017 Remaster)", "David Bowie", 374);
        assert_eq!(score(&original, &off).verdict, Verdict::Review);
    }

    #[test]
    fn explicit_versus_clean_is_nearly_free() {
        let a = song("Song (Explicit)", "Ana", 200);
        let b = song("Song", "Ana", 200);
        assert_eq!(score(&a, &b).verdict, Verdict::Auto);
    }

    #[test]
    fn length_decides_between_a_match_and_a_review() {
        let source = song("Song", "Ana", 200);
        assert_eq!(score(&source, &song("Song", "Ana", 203)).verdict, Verdict::Auto);
        assert_eq!(score(&source, &song("Song", "Ana", 197)).verdict, Verdict::Auto);
        // 4 s apart is neutral: as good as not knowing.
        assert_eq!(score(&source, &song("Song", "Ana", 204)).total, 85.);
        // More than 5 s apart is a strong penalty.
        let far = score(&source, &song("Song", "Ana", 215));
        assert_eq!(far.verdict, Verdict::NoMatch);
    }

    #[test]
    fn unknown_length_is_neutral() {
        let source = song("Song", "Ana", 200);
        let mut no_length = song("Song", "Ana", 0);
        no_length.duration = None;
        assert_eq!(score(&source, &no_length).total, 85.);
        assert_eq!(score(&source, &no_length).verdict, Verdict::Auto);
        let mut zero = song("Song", "Ana", 0);
        zero.duration = Some(Duration::ZERO);
        assert_eq!(score(&source, &zero).total, 85.);
    }

    #[test]
    fn different_artists_or_titles_never_match() {
        let source = song("Yellow", "Coldplay", 266);
        assert_eq!(score(&source, &song("Yellow", "Otra Banda", 266)).verdict, Verdict::NoMatch);
        assert_eq!(score(&source, &song("Clocks", "Coldplay", 307)).verdict, Verdict::NoMatch);
        assert_eq!(score(&source, &song("Yellow", "", 266)).verdict, Verdict::NoMatch);
        assert_eq!(score(&source, &song("Yellow Submarine", "Coldplay", 266)).verdict, Verdict::NoMatch);
    }

    #[test]
    fn a_close_but_not_equal_title_asks_for_review() {
        let source = song("Hold On", "Ana", 200);
        let other = song("Hold On Me", "Ana", 200);
        // Resembles it, but is not the same title: never automatic.
        assert_ne!(score(&source, &other).verdict, Verdict::Auto);
    }

    #[test]
    fn re_recordings_are_not_the_original() {
        let original = song("Love Story", "Taylor Swift", 235);
        let redo = song("Love Story (Taylor's Version)", "Taylor Swift", 235);
        assert_ne!(score(&original, &redo).verdict, Verdict::Auto);
    }

    #[test]
    fn best_auto_picks_the_best_and_only_if_sure() {
        let source = song("Yellow", "Coldplay", 266);
        let candidates = vec![
            song("Yellow (Live)", "Coldplay", 301),
            song("Yellow", "Coldplay", 280),
            song("Yellow", "Coldplay", 266),
        ];
        let best = best_auto(&source, &candidates).unwrap();
        assert_eq!(best.index, 2);

        let only_live = vec![song("Yellow (Live)", "Coldplay", 301)];
        assert_eq!(best_auto(&source, &only_live), None);
        assert_eq!(best_auto(&source, &[]), None);
    }

    #[test]
    fn rank_keeps_the_providers_order_on_ties() {
        let source = song("Song", "Ana", 200);
        let candidates = vec![song("Song", "Ana", 200), song("Song", "Ana", 200)];
        let ranked = rank(&source, &candidates);
        assert_eq!(ranked.iter().map(|m| m.index).collect::<Vec<_>>(), [0, 1]);
    }

    #[test]
    fn rank_puts_review_candidates_after_automatic_ones() {
        let source = song("Heroes", "David Bowie", 370);
        let candidates = vec![
            song("Heroes (Remastered)", "David Bowie", 374),
            song("Heroes", "David Bowie", 370),
        ];
        let ranked = rank(&source, &candidates);
        assert_eq!(ranked[0].index, 1);
        assert_eq!(ranked[0].score.verdict, Verdict::Auto);
        assert_eq!(ranked[1].score.verdict, Verdict::Review);
    }
}
