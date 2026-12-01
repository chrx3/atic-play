//! The LRC parser: `[mm:ss.xx]line`.
//!
//! LRCLIB hands us plain LRC: one or more time tags per line, some metadata tags at the top and
//! the occasional empty line that means "nobody is singing right now".

use std::time::Duration;

use crate::{Line, WordTiming};

/// Parses LRC text into lines sorted by `start`.
pub(crate) fn parse(text: &str) -> Vec<Line> {
    let offset = find_offset(text);
    let mut lines: Vec<Line> = Vec::new();

    for raw in text.lines() {
        let raw = raw.trim_end_matches('\r');
        let mut rest = raw.trim_start();
        let mut stamps: Vec<u64> = Vec::new();

        // A line can carry several time tags: `[00:12.00][01:30.00]Same words`.
        while let Some(after_bracket) = rest.strip_prefix('[') {
            let Some(end) = after_bracket.find(']') else {
                break;
            };
            let Some(ms) = timestamp_ms(&after_bracket[..end]) else {
                break; // a metadata tag such as `[ar:Someone]`: not a time.
            };
            stamps.push(ms);
            rest = after_bracket[end + 1..].trim_start();
        }

        if stamps.is_empty() {
            continue; // metadata or a line without time: nothing to sing.
        }

        let content = rest;
        for ms in stamps {
            let at = Duration::from_millis(shift(ms, offset));
            lines.push(Line {
                start: at,
                text: plain_text(content),
                words: word_timings(content, ms, offset),
            });
        }
    }

    // `sort_by_key` is stable, so lines with the same time keep the order they came in.
    lines.sort_by_key(|line| line.start);
    lines
}

/// The global shift asked for by `[offset:+500]`, in milliseconds.
fn find_offset(text: &str) -> i64 {
    for raw in text.lines() {
        let line = raw.trim();
        let Some(after_bracket) = line.strip_prefix('[') else {
            continue;
        };
        let Some(end) = after_bracket.find(']') else {
            continue;
        };
        let inner = after_bracket[..end].trim().to_ascii_lowercase();
        let Some(value) = inner.strip_prefix("offset:") else {
            continue;
        };
        if let Ok(offset) = value.trim().parse::<i64>() {
            return offset;
        }
    }
    0
}

/// Applies the offset: a positive one makes the words show up sooner, as the LRC spec asks.
fn shift(ms: u64, offset: i64) -> u64 {
    let shifted = ms as i64 - offset;
    if shifted < 0 { 0 } else { shifted as u64 }
}

/// `[mm:ss.xx]`, `[mm:ss.xxx]` or `[mm:ss]`: how many milliseconds since the start.
fn timestamp_ms(inner: &str) -> Option<u64> {
    let inner = inner.trim();
    let mut parts = inner.split(':');
    let first = parts.next()?;
    let second = parts.next()?;
    let third = parts.next();
    if parts.next().is_some() {
        return None;
    }

    // `[hh:mm:ss.xx]` is rare but legal.
    let (hours, minutes, seconds) = match third {
        Some(seconds) => (
            first.parse::<u64>().ok()?,
            second.parse::<u64>().ok()?,
            seconds,
        ),
        None => (0, first.parse::<u64>().ok()?, second),
    };

    let (whole, fraction) = match seconds.split_once('.') {
        Some((whole, fraction)) => (whole, Some(fraction)),
        None => (seconds, None),
    };
    let whole = whole.trim().parse::<u64>().ok()?;

    // `.5` is half a second, `.50` is also half a second and `.500` too.
    let millis = match fraction {
        None => 0,
        Some(fraction) => {
            let digits: String = fraction.chars().filter(char::is_ascii_digit).collect();
            if digits.len() > 3 {
                return None;
            }
            let padded = format!("{digits:0<3}");
            padded.parse::<u64>().ok()?
        }
    };

    Some(((hours * 60 + minutes) * 60 + whole) * 1000 + millis)
}

/// The line as the listener reads it: the word tags of the enhanced LRC (`<00:12.00>`) are
/// not words, so they go away and what is left is trimmed.
fn plain_text(text: &str) -> String {
    strip_word_tags(text).trim().to_string()
}

/// When each word of an enhanced-LRC line (`<mm:ss.xx>word`) starts, absolute since the song
/// began (with `[offset]` applied). The word tags of a repeated line (`[t1][t2]words`) belong
/// to its first time tag; the other copies carry the same words shifted by their own start.
fn word_timings(text: &str, line_ms: u64, offset: i64) -> Vec<WordTiming> {
    // The pieces of the line: the text before the first tag (usually empty, sung with the
    // line) and one piece per word tag.
    let mut pieces: Vec<(Option<u64>, &str)> = Vec::new();
    let mut rest = text;
    let mut head = Some(0);
    while let Some(start) = rest.find('<') {
        let Some(close) = rest[start..].find('>') else {
            break;
        };
        let close = start + close;
        if timestamp_ms(&rest[start + 1..close]).is_none() {
            // Not a time tag (`<3` in "a <3 b"): plain text, keep looking past it.
            rest = &rest[close + 1..];
            continue;
        }
        if let Some(from) = head.take() {
            pieces.push((None, &text[from..text.len() - rest.len() + start]));
        }
        let ms = timestamp_ms(&rest[start + 1..close]).unwrap_or(0);
        let after = close + 1;
        let tail = rest[after..]
            .find('<')
            .map(|next| after + next)
            .unwrap_or(rest.len());
        pieces.push((Some(ms), &rest[after..tail]));
        rest = &rest[tail..];
        head = None;
    }
    if pieces.is_empty() {
        return Vec::new(); // plain LRC: no word tags.
    }
    // The tags belong to the first time tag of a repeated line (`[t1][t2]words`): any other
    // copy shifts them by its own start. Times before the line starts (a tag the writer meant
    // relative, or a stray one) sing with the line instead of going negative.
    let min_tag = pieces
        .iter()
        .filter_map(|(ms, _)| *ms)
        .min()
        .unwrap_or(line_ms);
    let max_tag = pieces
        .iter()
        .filter_map(|(ms, _)| *ms)
        .max()
        .unwrap_or(line_ms);
    let shift_by = if line_ms > max_tag {
        line_ms - min_tag
    } else {
        0
    };
    let mut words = Vec::new();
    for (at, piece) in pieces {
        let at = match at {
            Some(at) if shift_by > 0 => at + shift_by,
            Some(at) => at.max(line_ms),
            // Text before the first tag (usually nothing) is sung with the line.
            None => line_ms,
        };
        let start = Duration::from_millis(shift(at, offset));
        for word in piece.split_whitespace() {
            words.push(WordTiming {
                start,
                text: word.to_string(),
            });
        }
    }
    words
}

/// Removes the word-level tags of the enhanced LRC: `<00:12.00>`.
fn strip_word_tags(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('<') {
        let Some(end) = rest[start..].find('>') else {
            break;
        };
        let end = start + end;
        out.push_str(&rest[..start]);
        if timestamp_ms(&rest[start + 1..end]).is_none() {
            out.push_str(&rest[start..=end]);
        }
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    #[test]
    fn reads_a_simple_file() {
        let lines = parse("[00:12.00]Hello\n[00:15.50]World");
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].start, secs(12_000));
        assert_eq!(lines[0].text, "Hello");
        assert_eq!(lines[1].start, secs(15_500));
        assert_eq!(lines[1].text, "World");
    }

    #[test]
    fn reads_the_fixture() {
        let lines = parse(include_str!("../tests/fixtures/sample.lrc"));
        assert_eq!(lines.len(), 7);

        assert_eq!(lines[0].start, secs(1_000));
        assert_eq!(lines[0].text, "First line");
        assert_eq!(lines[1].start, secs(2_500));
        assert_eq!(lines[1].text, "Second line");
        assert_eq!(lines[2].start, secs(4_000));
        assert_eq!(lines[2].text, ""); // a pause
        assert_eq!(lines[3].start, secs(4_000));
        assert_eq!(lines[3].text, "Same words twice");
        assert_eq!(lines[4].start, secs(6_000));
        assert_eq!(lines[4].text, "Repeated words");
        assert_eq!(lines[5].start, secs(6_000));
        assert_eq!(lines[5].text, "Repeated words");
        assert_eq!(lines[6].start, secs(9_000));
        assert_eq!(lines[6].text, "Last line");
    }

    #[test]
    fn ignores_metadata_tags() {
        let lines = parse("[ar:Someone]\n[ti:A Song]\n[00:03.00]Words");
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].text, "Words");
    }

    #[test]
    fn applies_the_offset() {
        // `[offset:+500]` makes the words show up 500 ms sooner.
        let lines = parse("[offset:+500]\n[00:10.00]Words");
        assert_eq!(lines[0].start, secs(9_500));

        let lines = parse("[offset:-500]\n[00:10.00]Words");
        assert_eq!(lines[0].start, secs(10_500));
    }

    #[test]
    fn reads_three_decimals() {
        let lines = parse("[00:12.345]Words");
        assert_eq!(lines[0].start, secs(12_345));
    }

    #[test]
    fn sorts_by_time() {
        let lines = parse("[00:20.00]Later\n[00:10.00]Sooner");
        assert_eq!(lines[0].text, "Sooner");
        assert_eq!(lines[1].text, "Later");
    }

    #[test]
    fn drops_the_word_tags_of_enhanced_lrc() {
        let lines = parse("[00:12.00]<00:12.00>Hello <00:12.50>world");
        assert_eq!(lines[0].text, "Hello world");
    }

    #[test]
    fn enhanced_lrc_keeps_when_each_word_starts() {
        let lines = parse("[00:12.00]<00:12.00>Hello <00:12.50>world");
        assert_eq!(lines.len(), 1);
        let words = &lines[0].words;
        assert_eq!(words.len(), 2);
        assert_eq!(words[0].text, "Hello");
        assert_eq!(words[0].start, secs(12_000));
        assert_eq!(words[1].text, "world");
        assert_eq!(words[1].start, secs(12_500));
    }

    #[test]
    fn plain_lines_carry_no_word_times() {
        let lines = parse("[00:12.00]Hello world\n[00:15.00]Again");
        assert!(lines.iter().all(|line| line.words.is_empty()));
    }

    #[test]
    fn word_tags_before_the_line_start_sing_with_it() {
        // A stray tag the writer meant relative to the line: it must not go negative.
        let lines = parse("[00:12.00]<00:11.00>Hello <00:12.50>world");
        let words = &lines[0].words;
        assert_eq!(words[0].start, secs(12_000));
        assert_eq!(words[1].start, secs(12_500));
    }

    #[test]
    fn a_repeated_line_shifts_the_word_times_to_each_start() {
        let lines = parse("[00:12.00][00:20.00]<00:12.00>Hello <00:12.50>world");
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].words[1].start, secs(12_500));
        assert_eq!(lines[1].start, secs(20_000));
        assert_eq!(lines[1].words[0].start, secs(20_000));
        assert_eq!(lines[1].words[1].start, secs(20_500));
    }

    #[test]
    fn the_offset_moves_the_word_times_too() {
        let lines = parse("[offset:+500]\n[00:10.00]<00:10.00>Hi <00:10.50>there");
        assert_eq!(lines[0].start, secs(9_500));
        assert_eq!(lines[0].words[0].start, secs(9_500));
        assert_eq!(lines[0].words[1].start, secs(10_000));
    }

    #[test]
    fn angle_brackets_that_are_not_tags_stay_plain() {
        // `<3 b <00:12.50>` is one literal chunk for the text, so no word can be timed in it.
        let lines = parse("[00:12.00]a <3 b <00:12.50>c");
        assert_eq!(lines[0].text, "a <3 b <00:12.50>c");
        assert!(lines[0].words.is_empty());
    }

    #[test]
    fn reads_the_enhanced_fixture() {
        let lines = parse(include_str!("../tests/fixtures/enhanced.lrc"));
        assert_eq!(lines.len(), 4);
        // Metadata is ignored; the first line carries three word times.
        assert_eq!(lines[0].text, "Esta noche canta");
        assert_eq!(
            lines[0]
                .words
                .iter()
                .map(|word| word.text.as_str())
                .collect::<Vec<_>>(),
            ["Esta", "noche", "canta"]
        );
        assert_eq!(lines[0].words[0].start, secs(1_000));
        assert_eq!(lines[0].words[2].start, secs(2_100));
        // A plain line between enhanced ones carries no word times.
        assert_eq!(lines[2].text, "Una línea sin marcas por palabra");
        assert!(lines[2].words.is_empty());
        // A single word is timed too.
        assert_eq!(lines[3].words.len(), 1);
        assert_eq!(lines[3].words[0].text, "Oh");
    }

    #[test]
    fn an_empty_file_gives_no_lines() {
        assert!(parse("").is_empty());
        assert!(parse("just some words").is_empty());
    }
}
