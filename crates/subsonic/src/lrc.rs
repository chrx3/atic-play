//! OpenSubsonic structured lyrics to LRC text.

use crate::model::{LyricsList, StructuredLyrics};

/// The first synced lyrics of the main layer as LRC (`[mm:ss.xx]line`), or `None` when the
/// server only has plain text or nothing.
pub(crate) fn synced_lrc(lyrics: &LyricsList) -> Option<String> {
    let entry = lyrics.structured_lyrics.iter().find(|entry| {
        entry.synced
            && entry.kind.as_deref().is_none_or(|kind| kind.eq_ignore_ascii_case("main"))
            && entry.line.iter().any(|line| line.start.is_some())
    })?;
    Some(to_lrc(entry))
}

fn to_lrc(entry: &StructuredLyrics) -> String {
    // A positive offset means the lyrics appear sooner, so the times move back.
    let offset = entry.offset.unwrap_or(0);
    let mut out = String::new();
    for line in &entry.line {
        let Some(start) = line.start else { continue };
        let millis = (start - offset).max(0);
        let centis = millis / 10;
        let text = line.value.split_whitespace().collect::<Vec<_>>().join(" ");
        out.push_str(&format!("[{:02}:{:02}.{:02}]{text}\n", centis / 6000, centis / 100 % 60, centis % 100));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::LyricLine;

    fn line(start: Option<i64>, value: &str) -> LyricLine {
        LyricLine { start, value: value.into() }
    }

    #[test]
    fn writes_minutes_seconds_and_centiseconds() {
        let list = LyricsList {
            structured_lyrics: vec![StructuredLyrics {
                synced: true,
                line: vec![line(Some(0), "Primera"), line(Some(61_230), "  Segunda   línea "), line(Some(3_725_009), "")],
                ..Default::default()
            }],
        };
        assert_eq!(synced_lrc(&list).unwrap(), "[00:00.00]Primera\n[01:01.23]Segunda línea\n[62:05.00]\n");
    }

    #[test]
    fn the_offset_moves_the_times_back_and_never_below_zero() {
        let list = LyricsList {
            structured_lyrics: vec![StructuredLyrics {
                synced: true,
                offset: Some(500),
                line: vec![line(Some(300), "a"), line(Some(2_000), "b")],
                ..Default::default()
            }],
        };
        assert_eq!(synced_lrc(&list).unwrap(), "[00:00.00]a\n[00:01.50]b\n");
    }

    #[test]
    fn plain_or_translated_lyrics_do_not_count() {
        let plain = LyricsList {
            structured_lyrics: vec![StructuredLyrics { synced: false, line: vec![line(None, "sin tiempos")], ..Default::default() }],
        };
        assert_eq!(synced_lrc(&plain), None);
        let translation = LyricsList {
            structured_lyrics: vec![StructuredLyrics {
                synced: true,
                kind: Some("translation".into()),
                line: vec![line(Some(1), "x")],
                ..Default::default()
            }],
        };
        assert_eq!(synced_lrc(&translation), None);
        assert_eq!(synced_lrc(&LyricsList::default()), None);
    }
}
