//! Cleaning of the titles and artist names we get from YouTube Music.
//!
//! Video titles are noisy: `(feat. Someone)`, `(Remastered 2011)`, `[Official Video]`,
//! `- Topic`, `VEVO`… LRCLIB stores plain names, so we take that noise away before asking it.

/// Words that mark a bracketed group as noise wherever they appear: `(feat. X)`,
/// `(Remastered 2011)`…
const NOISE_WORDS: &[&str] = &[
    "feat",
    "ft",
    "featuring",
    "remaster",
    "remastered",
    "remasterizado",
    "remasterizada",
];

/// Words that are noise only when the whole group is made of them: `[Official HD Video]`, `(Audio)`.
/// A group like `(Audio Slave)` keeps its words, because they belong to the title.
const PURE_NOISE_WORDS: &[&str] = &[
    "official",
    "oficial",
    "video",
    "audio",
    "lyric",
    "lyrics",
    "letra",
    "hd",
    "hq",
    "4k",
    "mv",
    "visualizer",
    "vevo",
    "topic",
];

/// Noise that only shows up as more than one word, matched on whole words.
/// `Live`, `Acoustic` and `Remix` are not here on purpose: they tell versions apart.
const NOISE_PHRASES: &[&str] = &[
    "official video",
    "official music video",
    "official audio",
    "official lyric video",
    "official visualizer",
    "lyric video",
    "lyrics video",
    "music video",
    "radio edit",
    "sped up",
    "speed up",
    "slowed",
    "video oficial",
    "audio oficial",
    "video musical",
    "letra oficial",
];

/// Noise that is safe to cut from the end of a title even without brackets or a dash.
const TRAILING_NOISE: &[&str] = &[
    "official music video",
    "official lyric video",
    "official video",
    "official audio",
    "video oficial",
    "audio oficial",
    "radio edit",
    "sped up",
];

/// Separators that YouTube uses between the name and the noise: `Song - Official Video`.
const DASH_SEPARATORS: &[&str] = &[" - ", " – ", " — "];

/// Cleans a song title: drops noise groups, `feat.` without brackets, noise after a dash or at
/// the end, and squeezes the spaces.
pub(crate) fn title(raw: &str) -> String {
    let without_groups = strip_noise_groups(raw);
    let without_feature = strip_inline_feature(&without_groups);
    let without_suffix = drop_noise_suffix(&without_feature);
    let without_trailing = strip_trailing_noise(&without_suffix);
    squeeze(&without_trailing)
}

/// Cleans an artist name: same as [`title`], plus the `- Topic` and `VEVO` leftovers YouTube adds.
pub(crate) fn artist(raw: &str) -> String {
    let without_groups = strip_noise_groups(raw);
    let without_suffix = drop_noise_suffix(&without_groups);
    let without_vevo = strip_vevo(&without_suffix);
    squeeze(&without_vevo)
}

/// Cleans an album name: noise groups and the `- Topic` suffix, nothing else.
pub(crate) fn album(raw: &str) -> String {
    let without_groups = strip_noise_groups(raw);
    let without_suffix = drop_noise_suffix(&without_groups);
    squeeze(&without_suffix)
}

/// The first artist of a list: `A, B`, `A & B` and `A feat. B` are all `A`.
pub(crate) fn first_artist(raw: &str) -> &str {
    let head = match cut_at_feature(raw) {
        Some((head, _)) => head,
        None => raw,
    };
    head.split([',', '&']).next().unwrap_or(head).trim()
}

/// The artist names worth asking LRCLIB about, in order: the whole name first (`Tyler, The
/// Creator`, `Simon & Garfunkel`) and then the first artist alone (`A, B` is `A`). Never more
/// than two, and never the same name twice.
pub(crate) fn artist_candidates(cleaned: &str) -> Vec<&str> {
    let whole = match cut_at_feature(cleaned) {
        Some((head, _)) => head.trim(),
        None => cleaned.trim(),
    };
    let first = first_artist(cleaned);
    let mut candidates = Vec::with_capacity(2);
    if !whole.is_empty() {
        candidates.push(whole);
    }
    if !first.is_empty() && !candidates.contains(&first) {
        candidates.push(first);
    }
    candidates
}

/// Removes bracketed groups that only hold noise: `(feat. X)`, `[Official Video]`…
fn strip_noise_groups(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut index = 0;

    while index < chars.len() {
        let current = chars[index];
        if let Some(closing) = closing_bracket(current)
            && let Some(end) = find_closing(&chars, index + 1, closing)
        {
            let inner: String = chars[index + 1..end].iter().collect();
            if is_noise(&inner) {
                while out.ends_with(' ') {
                    out.pop();
                }
                index = end + 1;
                continue;
            }
        }
        out.push(current);
        index += 1;
    }

    out
}

/// Drops a trailing noise segment: `Song - Official Video` becomes `Song`.
fn drop_noise_suffix(text: &str) -> String {
    let mut end = text.len();
    while let Some((index, separator)) = last_separator(&text[..end]) {
        let tail = &text[index + separator.len()..end];
        if !is_noise(tail) {
            break;
        }
        end = index;
    }
    text[..end].trim_end().to_string()
}

/// The last dash separator of the text, with its length.
fn last_separator(text: &str) -> Option<(usize, &'static str)> {
    DASH_SEPARATORS
        .iter()
        .filter_map(|separator| text.rfind(separator).map(|index| (index, *separator)))
        .max_by_key(|(index, _)| *index)
}

/// Removes the `VEVO` mark YouTube puts in some channel names: `ArtistVEVO` is `Artist`.
fn strip_vevo(text: &str) -> String {
    let trimmed = text.trim_end();
    let mark: String = trimmed
        .chars()
        .rev()
        .take(4)
        .collect::<Vec<char>>()
        .into_iter()
        .rev()
        .collect();
    if !mark.eq_ignore_ascii_case("vevo") {
        return trimmed.to_string();
    }
    let head: String = trimmed
        .chars()
        .take(trimmed.chars().count() - mark.chars().count())
        .collect();
    head.trim_end().to_string()
}

/// Cuts `Song feat. Someone` down to `Song`, keeping what comes after the guest when a dash or
/// a bracket closes it: `Song feat. Someone - Live` becomes `Song - Live`.
fn strip_inline_feature(text: &str) -> String {
    let Some((head, guest)) = cut_at_feature(text) else {
        return text.to_string();
    };
    let guest_end = DASH_SEPARATORS
        .iter()
        .filter_map(|separator| guest.find(separator))
        .chain(guest.find(['(', '[', '{']))
        .min();
    match guest_end {
        Some(end) => format!("{} {}", head.trim_end(), guest[end..].trim_start()),
        None => head.trim_end().to_string(),
    }
}

/// Cuts noise that sits at the very end of a title with no dash: `Song Official Video`.
fn strip_trailing_noise(text: &str) -> String {
    let trimmed = text.trim_end();
    let lower = trimmed.to_lowercase();
    for phrase in TRAILING_NOISE {
        let Some(head_len) = lower.strip_suffix(phrase).map(str::len) else {
            continue;
        };
        // Lowercasing can change byte lengths for some scripts; only cut on a clean boundary.
        if lower.len() != trimmed.len() || !trimmed.is_char_boundary(head_len) {
            continue;
        }
        let head = &trimmed[..head_len];
        if head.ends_with(' ') && !head.trim().is_empty() {
            return head.trim_end().to_string();
        }
    }
    trimmed.to_string()
}

/// Cuts `Artist feat. Someone` right before the feature marker.
fn cut_at_feature(text: &str) -> Option<(&str, &str)> {
    const MARKERS: &[&str] = &[" feat. ", " feat ", " ft. ", " ft ", " featuring "];
    MARKERS
        .iter()
        .filter_map(|marker| find_ci(text, marker).map(|index| (index, *marker)))
        .min_by_key(|(index, _)| *index)
        .map(|(index, marker)| (&text[..index], &text[index + marker.len()..]))
}

/// Is this bracketed content something we should throw away?
fn is_noise(inner: &str) -> bool {
    let lower = inner.to_lowercase();
    let words: Vec<&str> = lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    if words.is_empty() {
        return false;
    }
    if NOISE_WORDS.iter().any(|word| words.contains(word)) {
        return true;
    }
    // Phrases are matched on whole words, so `slowed` never matches inside another word.
    let padded = format!(" {} ", words.join(" "));
    if NOISE_PHRASES
        .iter()
        .any(|phrase| padded.contains(&format!(" {phrase} ")))
    {
        return true;
    }
    words.iter().all(|word| PURE_NOISE_WORDS.contains(word))
}

/// Collapses the spaces and trims the edges.
fn squeeze(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The bracket that closes this one, if any.
fn closing_bracket(open: char) -> Option<char> {
    match open {
        '(' => Some(')'),
        '[' => Some(']'),
        '{' => Some('}'),
        _ => None,
    }
}

/// Index of the bracket that closes the one we are inside of.
fn find_closing(chars: &[char], from: usize, closing: char) -> Option<usize> {
    (from..chars.len()).find(|&index| chars[index] == closing)
}

/// Case-insensitive search that keeps the byte offsets of the original string.
fn find_ci(haystack: &str, needle: &str) -> Option<usize> {
    let hay: Vec<char> = haystack.chars().collect();
    let pat: Vec<char> = needle.chars().map(|c| c.to_ascii_lowercase()).collect();
    if pat.is_empty() || hay.len() < pat.len() {
        return None;
    }
    let match_at = (0..=hay.len() - pat.len()).find(|&index| {
        hay[index..index + pat.len()]
            .iter()
            .zip(pat.iter())
            .all(|(left, right)| left.to_ascii_lowercase() == *right)
    })?;
    haystack
        .char_indices()
        .nth(match_at)
        .map(|(index, _)| index)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_drops_feature_and_remaster() {
        assert_eq!(title("Song Name (feat. Someone Else)"), "Song Name");
        assert_eq!(title("Song Name (Remastered 2011)"), "Song Name");
        assert_eq!(title("Song Name [Official Video]"), "Song Name");
        assert_eq!(title("Song Name (Official Music Video)"), "Song Name");
        assert_eq!(title("Song Name [Lyrics]"), "Song Name");
    }

    #[test]
    fn title_drops_noise_after_a_dash() {
        assert_eq!(title("Song Name - Official Video"), "Song Name");
        assert_eq!(title("Song Name - Topic"), "Song Name");
        assert_eq!(title("Song Name - Lyrics"), "Song Name");
    }

    #[test]
    fn title_keeps_meaningful_words() {
        assert_eq!(title("Song Name (Acoustic)"), "Song Name (Acoustic)");
        assert_eq!(title("Song Name"), "Song Name");
        assert_eq!(title("  Song   Name  "), "Song Name");
    }

    #[test]
    fn artist_drops_topic_and_vevo() {
        assert_eq!(artist("Queen - Topic"), "Queen");
        assert_eq!(artist("ArtistVEVO"), "Artist");
        assert_eq!(artist("Artist (Official)"), "Artist");
        assert_eq!(artist("Artist - Topic"), "Artist");
    }

    #[test]
    fn first_artist_takes_the_first_name() {
        assert_eq!(first_artist("A, B"), "A");
        assert_eq!(first_artist("A & B"), "A");
        assert_eq!(first_artist("A feat. B"), "A");
        assert_eq!(first_artist("A ft. B"), "A");
        assert_eq!(first_artist("A featuring B"), "A");
        assert_eq!(first_artist("Solo"), "Solo");
    }

    #[test]
    fn album_drops_noise() {
        assert_eq!(album("Album Name - Topic"), "Album Name");
        assert_eq!(album("Album Name (Deluxe)"), "Album Name (Deluxe)");
    }

    #[test]
    fn it_handles_the_titles_youtube_music_gives() {
        // The shapes YouTube Music uses for the same song, over and over.
        assert_eq!(
            title("Bohemian Rhapsody - Remastered 2011"),
            "Bohemian Rhapsody"
        );
        assert_eq!(
            title("Bohemian Rhapsody (Remastered 2011)"),
            "Bohemian Rhapsody"
        );
        assert_eq!(
            title("Bohemian Rhapsody - Official Video (Remastered 2011)"),
            "Bohemian Rhapsody"
        );
        assert_eq!(
            title("Nothing Else Matters (Official Video)"),
            "Nothing Else Matters"
        );
        assert_eq!(artist("Queen - Topic"), "Queen");
        assert_eq!(artist("Beyoncé"), "Beyoncé");
    }

    #[test]
    fn a_title_with_a_dash_that_is_not_noise_is_kept() {
        assert_eq!(
            title("Would You Please Stay - Interlude"),
            "Would You Please Stay - Interlude"
        );
        assert_eq!(title("A - B"), "A - B");
    }

    #[test]
    fn artist_candidates_try_the_whole_name_first() {
        assert_eq!(
            artist_candidates("Tyler, The Creator"),
            vec!["Tyler, The Creator", "Tyler"]
        );
        assert_eq!(
            artist_candidates("Earth, Wind & Fire"),
            vec!["Earth, Wind & Fire", "Earth"]
        );
        assert_eq!(
            artist_candidates("Simon & Garfunkel"),
            vec!["Simon & Garfunkel", "Simon"]
        );
    }

    #[test]
    fn artist_candidates_never_repeat_or_exceed_two() {
        assert_eq!(artist_candidates("Queen"), vec!["Queen"]);
        assert_eq!(artist_candidates("A feat. B"), vec!["A"]);
        assert_eq!(artist_candidates("A, B feat. C"), vec!["A, B", "A"]);
        assert!(artist_candidates("").is_empty());
    }

    #[test]
    fn title_drops_the_noise_youtube_music_adds() {
        assert_eq!(title("Song Name - Radio Edit"), "Song Name");
        assert_eq!(title("Song Name (Radio Edit)"), "Song Name");
        assert_eq!(title("Song Name (Sped Up)"), "Song Name");
        assert_eq!(title("Song Name (Slowed + Reverb)"), "Song Name");
        assert_eq!(title("Song Name [Slowed]"), "Song Name");
        assert_eq!(title("Song Name (Video oficial)"), "Song Name");
        assert_eq!(title("Song Name - Video Oficial"), "Song Name");
        assert_eq!(title("Song Name Official Video"), "Song Name");
        assert_eq!(title("Song Name (Audio)"), "Song Name");
        assert_eq!(title("Song Name [Official HD Video]"), "Song Name");
    }

    #[test]
    fn title_drops_feat_without_brackets() {
        assert_eq!(title("Song Name feat. Someone Else"), "Song Name");
        assert_eq!(title("Song Name ft. Someone"), "Song Name");
        assert_eq!(title("Song Name featuring Someone"), "Song Name");
        assert_eq!(
            title("Song Name feat. Someone - Live"),
            "Song Name - Live"
        );
        assert_eq!(
            title("Song Name feat. Someone (Acoustic)"),
            "Song Name (Acoustic)"
        );
    }

    #[test]
    fn title_keeps_the_words_that_tell_versions_apart() {
        assert_eq!(title("Song Name (Live)"), "Song Name (Live)");
        assert_eq!(title("Song Name - Live"), "Song Name - Live");
        assert_eq!(title("Song Name (Acoustic)"), "Song Name (Acoustic)");
        assert_eq!(title("Song Name (Remix)"), "Song Name (Remix)");
        assert_eq!(title("Song Name (Live at Wembley)"), "Song Name (Live at Wembley)");
        assert_eq!(title("Song Name (Official Remix)"), "Song Name (Official Remix)");
    }

    #[test]
    fn title_keeps_audio_and_hd_when_they_belong_to_the_title() {
        assert_eq!(title("Audio Slave"), "Audio Slave");
        assert_eq!(title("Audio"), "Audio");
        assert_eq!(title("HD"), "HD");
        assert_eq!(title("Song Name (Audio Slave)"), "Song Name (Audio Slave)");
        assert_eq!(title("Song Name - HD Remix"), "Song Name - HD Remix");
        assert_eq!(title("Fast Slowed Down Song"), "Fast Slowed Down Song");
    }
}
