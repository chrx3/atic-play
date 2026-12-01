//! Text helpers: cleaning tag values and folding text for searching and grouping.

/// Trims a tag value and drops control characters (NULs are common in badly written tags).
/// Returns `None` when nothing is left.
pub(crate) fn clean(raw: &str) -> Option<String> {
    let text: String = raw.chars().filter(|c| !c.is_control() || c.is_whitespace()).collect();
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// Lowercases, removes diacritics and collapses whitespace, so "Ñandú  Ensemble" and
/// "nandu ensemble" compare equal.
///
/// Diacritics are removed for the Latin letters (Latin-1 and Latin Extended-A) plus any
/// combining mark; other scripts are only lowercased. This is not full Unicode normalization on
/// purpose: it needs no tables and covers the names people actually search for.
pub(crate) fn fold(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending_space = false;
    for c in text.chars() {
        if c.is_whitespace() {
            pending_space = !out.is_empty();
            continue;
        }
        if is_combining_mark(c) {
            continue;
        }
        if pending_space {
            out.push(' ');
            pending_space = false;
        }
        for lower in c.to_lowercase() {
            push_folded(&mut out, lower);
        }
    }
    out
}

fn is_combining_mark(c: char) -> bool {
    matches!(c, '\u{0300}'..='\u{036F}' | '\u{1AB0}'..='\u{1AFF}' | '\u{20D0}'..='\u{20FF}')
}

fn push_folded(out: &mut String, c: char) {
    let plain = match c {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' => 'a',
        'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' => 'c',
        'ď' | 'đ' => 'd',
        'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' => 'e',
        'ĝ' | 'ğ' | 'ġ' | 'ģ' => 'g',
        'ĥ' | 'ħ' => 'h',
        'ì' | 'í' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' => 'i',
        'ĵ' => 'j',
        'ķ' => 'k',
        'ĺ' | 'ļ' | 'ľ' | 'ŀ' | 'ł' => 'l',
        'ñ' | 'ń' | 'ņ' | 'ň' | 'ŉ' => 'n',
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ŏ' | 'ő' => 'o',
        'ŕ' | 'ŗ' | 'ř' => 'r',
        'ś' | 'ŝ' | 'ş' | 'š' => 's',
        'ţ' | 'ť' | 'ŧ' => 't',
        'ù' | 'ú' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' => 'u',
        'ŵ' => 'w',
        'ý' | 'ÿ' | 'ŷ' => 'y',
        'ź' | 'ż' | 'ž' => 'z',
        'ß' => {
            out.push_str("ss");
            return;
        }
        'æ' => {
            out.push_str("ae");
            return;
        }
        'œ' => {
            out.push_str("oe");
            return;
        }
        other => other,
    };
    out.push(plain);
}

/// A leading number out of "3", "3/10" or " 03 ": the part before any `/`.
pub(crate) fn leading_number(text: &str) -> Option<u32> {
    let head = text.split('/').next()?.trim();
    let digits: String = head.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

/// The number after the `/` in "3/10".
pub(crate) fn number_after_slash(text: &str) -> Option<u32> {
    let (_, total) = text.split_once('/')?;
    leading_number(total)
}

/// The year out of "2021", "2021-05-03" or "2021-05-03T10:00:00Z".
pub(crate) fn parse_year(text: &str) -> Option<u32> {
    let digits: String = text.trim().chars().take_while(char::is_ascii_digit).collect();
    if digits.len() < 4 {
        return None;
    }
    let year: u32 = digits[..4].parse().ok()?;
    (year >= 1000).then_some(year)
}

/// A ReplayGain value such as "-6.50 dB", "+3.2dB" or "0.977" as a number.
pub(crate) fn parse_replaygain(text: &str) -> Option<f32> {
    let trimmed = text.trim();
    let number = trimmed
        .strip_suffix("dB")
        .or_else(|| trimmed.strip_suffix("db"))
        .or_else(|| trimmed.strip_suffix("DB"))
        .unwrap_or(trimmed)
        .trim();
    let value: f32 = number.replace(',', ".").parse().ok()?;
    value.is_finite().then_some(value)
}

/// ISRC without hyphens or spaces, uppercase ("ES-ABC-21-00001" becomes "ESABC2100001").
pub(crate) fn normalize_isrc(text: &str) -> String {
    text.chars().filter(char::is_ascii_alphanumeric).map(|c| c.to_ascii_uppercase()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_trims_and_drops_nuls() {
        assert_eq!(clean("  Hola\0 "), Some("Hola".into()));
        assert_eq!(clean("\0\0"), None);
        assert_eq!(clean("   "), None);
    }

    #[test]
    fn fold_removes_diacritics_case_and_extra_spaces() {
        assert_eq!(fold("Ñandú  Ensemble"), "nandu ensemble");
        assert_eq!(fold("  Canción de CUNA "), "cancion de cuna");
        assert_eq!(fold("Björk"), "bjork");
        assert_eq!(fold("Straße Œuvre"), "strasse oeuvre");
        // Decomposed "é" (e + combining acute) folds like the composed one.
        assert_eq!(fold("Cafe\u{301}"), "cafe");
        assert_eq!(fold("ÁÉÍÓÚ"), "aeiou");
    }

    #[test]
    fn numbers_and_years_are_parsed_leniently() {
        assert_eq!(leading_number("3/10"), Some(3));
        assert_eq!(leading_number(" 07 "), Some(7));
        assert_eq!(leading_number("x"), None);
        assert_eq!(number_after_slash("3/10"), Some(10));
        assert_eq!(number_after_slash("3"), None);
        assert_eq!(parse_year("2021-05-03"), Some(2021));
        assert_eq!(parse_year("1999"), Some(1999));
        assert_eq!(parse_year("99"), None);
        assert_eq!(parse_year("0000"), None);
    }

    #[test]
    fn replaygain_values_accept_units_and_commas() {
        assert_eq!(parse_replaygain("-6.50 dB"), Some(-6.5));
        assert_eq!(parse_replaygain("+3.2dB"), Some(3.2));
        assert_eq!(parse_replaygain("0,977"), Some(0.977));
        assert_eq!(parse_replaygain("loud"), None);
        assert_eq!(parse_replaygain("NaN"), None);
    }

    #[test]
    fn isrc_is_normalized() {
        assert_eq!(normalize_isrc("es-abc-21-00001 "), "ESABC2100001");
    }
}
