//! Composite ids: `provider:native_id`.
//!
//! The app handles one kind of id; the prefix says which provider owns the item. The native id
//! is whatever the provider uses and may itself contain `:` (file paths, urns), so the id is
//! cut at the FIRST colon only.

/// A provider id is lowercase ascii letters, digits, `_` and `-`: nothing that could be confused
/// with the separator.
pub fn is_valid_provider_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'))
}

/// `compose("ytm", "abc")` is `"ytm:abc"`. `provider` must satisfy [`is_valid_provider_id`];
/// otherwise [`split`] will refuse the result.
pub fn compose(provider: &str, native_id: &str) -> String {
    format!("{provider}:{native_id}")
}

/// The provider and the native id, or `None` when `id` is not composite (an old id without
/// prefix, an empty native id, or a prefix that is not a valid provider id).
pub fn split(id: &str) -> Option<(&str, &str)> {
    let (provider, native_id) = id.split_once(':')?;
    (is_valid_provider_id(provider) && !native_id.is_empty()).then_some((provider, native_id))
}

/// Just the owner of the id.
pub fn provider_of(id: &str) -> Option<&str> {
    split(id).map(|(provider, _)| provider)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compose_and_split_round_trip() {
        for (provider, native) in [
            ("ytm", "dQw4w9WgXcQ"),
            ("subsonic-home", "al-42"),
            ("local", "C:\\Music\\a.flac"),
            ("jellyfin_1", "urn:li:track:9"),
            ("a", ":leading-colon"),
            ("x", "trailing:"),
        ] {
            let id = compose(provider, native);
            assert_eq!(split(&id), Some((provider, native)), "{id}");
        }
    }

    #[test]
    fn split_cuts_at_the_first_colon() {
        assert_eq!(split("local:/Music/a:b.mp3"), Some(("local", "/Music/a:b.mp3")));
    }

    #[test]
    fn ids_without_a_valid_prefix_are_not_composite() {
        assert_eq!(split("dQw4w9WgXcQ"), None);
        assert_eq!(split(""), None);
        assert_eq!(split(":abc"), None);
        assert_eq!(split("ytm:"), None);
        assert_eq!(split("YTM:abc"), None);
        assert_eq!(split("yt music:abc"), None);
        assert_eq!(split("C:\\Music\\a.flac"), None);
    }

    #[test]
    fn provider_ids_are_restricted() {
        assert!(is_valid_provider_id("ytm"));
        assert!(is_valid_provider_id("my-server_2"));
        assert!(!is_valid_provider_id(""));
        assert!(!is_valid_provider_id("Mi Servidor"));
        assert!(!is_valid_provider_id("a:b"));
        assert!(!is_valid_provider_id("ñandú"));
        assert_eq!(provider_of("ytm:abc"), Some("ytm"));
        assert_eq!(provider_of("abc"), None);
    }
}
