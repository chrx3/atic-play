//! Lyrics from LRCLIB (https://lrclib.net), synced when possible.
//!
//! Blocking (`ureq`): call it from a background thread. The public API below is the contract the
//! app codes against; keep the names.

mod clean;
mod lrc;
mod lrclib;

use std::time::Duration;

#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    pub start: Duration,
    pub text: String,
    /// When the LRC carries word-level tags (`<mm:ss.xx>`, the "enhanced" format), the words
    /// of [`Line::text`] with the moment each one starts (absolute, with `[offset]` applied).
    /// Empty for plain LRC: the app then guesses the timing from the length of the line.
    pub words: Vec<WordTiming>,
}

/// One word of an enhanced-LRC line: when it starts to be sung.
#[derive(Clone, Debug, PartialEq)]
pub struct WordTiming {
    /// Absolute time since the start of the song.
    pub start: Duration,
    /// The word as sung (no surrounding whitespace).
    pub text: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Lyrics {
    /// Lines sorted by `start`.
    Synced(Vec<Line>),
    Plain(String),
    Instrumental,
}

impl Lyrics {
    /// Index of the line being sung at `position`, for synced lyrics.
    pub fn line_at(&self, position: Duration) -> Option<usize> {
        let Lyrics::Synced(lines) = self else {
            return None;
        };
        if lines.is_empty() {
            return None;
        }

        // The last line that already started: binary search over the sorted lines.
        let started = lines.partition_point(|line| line.start <= position);
        if started == 0 {
            None
        } else {
            Some(started - 1)
        }
    }
}

/// What we know about the song; `album` and `duration` make the match much better.
#[derive(Clone, Debug)]
pub struct Query<'a> {
    pub title: &'a str,
    pub artist: &'a str,
    pub album: Option<&'a str>,
    pub duration: Option<Duration>,
}

/// `Ok(None)` when LRCLIB has nothing for this song.
pub fn fetch(query: &Query) -> anyhow::Result<Option<Lyrics>> {
    lrclib::fetch(query).map_err(anyhow::Error::from)
}

/// Did `fetch` fail because LRCLIB is asking us to slow down (HTTP 429)?
///
/// The app can use this to say "try again in a moment" instead of a generic error.
pub fn is_rate_limited(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<lrclib::Error>(),
        Some(lrclib::Error::Api { status: 429, .. })
    )
}

/// Parses LRC text (`[mm:ss.xx]line`).
pub fn parse_lrc(text: &str) -> Vec<Line> {
    lrc::parse(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synced() -> Lyrics {
        Lyrics::Synced(vec![
            Line {
                start: Duration::from_secs(1),
                text: "First".to_string(),
                words: Vec::new(),
            },
            Line {
                start: Duration::from_secs(5),
                text: "Second".to_string(),
                words: Vec::new(),
            },
            Line {
                start: Duration::from_secs(9),
                text: "Third".to_string(),
                words: Vec::new(),
            },
        ])
    }

    #[test]
    fn before_the_first_line_there_is_none() {
        let lyrics = synced();
        assert_eq!(lyrics.line_at(Duration::from_secs(0)), None);
        assert_eq!(lyrics.line_at(Duration::from_millis(999)), None);
    }

    #[test]
    fn it_finds_the_line_being_sung() {
        let lyrics = synced();
        assert_eq!(lyrics.line_at(Duration::from_secs(1)), Some(0));
        assert_eq!(lyrics.line_at(Duration::from_secs(4)), Some(0));
        assert_eq!(lyrics.line_at(Duration::from_secs(5)), Some(1));
        assert_eq!(lyrics.line_at(Duration::from_secs(8)), Some(1));
        assert_eq!(lyrics.line_at(Duration::from_secs(9)), Some(2));
    }

    #[test]
    fn after_the_last_line_it_stays_there() {
        let lyrics = synced();
        assert_eq!(lyrics.line_at(Duration::from_secs(600)), Some(2));
    }

    #[test]
    fn plain_and_instrumental_have_no_lines() {
        assert_eq!(
            Lyrics::Plain("words".to_string()).line_at(Duration::from_secs(1)),
            None
        );
        assert_eq!(Lyrics::Instrumental.line_at(Duration::from_secs(1)), None);
        assert_eq!(
            Lyrics::Synced(Vec::new()).line_at(Duration::from_secs(1)),
            None
        );
    }

    #[test]
    fn it_recognizes_a_rate_limit_error() {
        let limited = anyhow::Error::from(lrclib::Error::Api {
            status: 429,
            message: "slow down".to_string(),
        });
        let other = anyhow::Error::from(lrclib::Error::Network("down".to_string()));
        assert!(is_rate_limited(&limited));
        assert!(!is_rate_limited(&other));
        assert!(!is_rate_limited(&anyhow::anyhow!("429")));
    }

    #[test]
    fn the_parser_is_part_of_the_public_api() {
        let lines = parse_lrc("[00:01.00]Hi\n[00:02.00]There");
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[1].text, "There");
    }
}
