//! The cookies of the web view that identify the account, and the `Cookie` header we build.

/// The cookies we keep from the web view.
///
/// The web view asks Google for a lot of cookies; the ones below are the ones that say who the
/// user is. The rest (preferences, experiment flags…) are of no use to us and do not fit in the
/// keyring.
pub const KEPT: &[&str] = &[
    "SAPISID",
    "__Secure-3PAPISID",
    "__Secure-1PAPISID",
    "SID",
    "HSID",
    "SSID",
    "APISID",
    "__Secure-1PSID",
    "__Secure-3PSID",
    "LOGIN_INFO",
    "SIDCC",
    "__Secure-1PSIDTS",
    "__Secure-3PSIDTS",
    "PREF",
];

/// The cookie that proves the account is signed in.
pub const ACCOUNT_COOKIE: &str = "SAPISID";

/// The other cookie that proves the account is signed in.
pub const ACCOUNT_COOKIE_SECURE: &str = "__Secure-3PAPISID";

/// The third cookie that proves it: Google signs some sessions with this one instead.
pub const ACCOUNT_COOKIE_SECURE_1: &str = "__Secure-1PAPISID";

/// One cookie of the web view.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Cookie {
    pub name: String,
    pub value: String,
    /// The domain of the cookie, when the web view tells it.
    pub domain: Option<String>,
}

impl Cookie {
    pub fn new(name: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            value: value.into(),
            domain: None,
        }
    }

    /// The same cookie, with its domain.
    pub fn with_domain(mut self, domain: impl Into<String>) -> Self {
        self.domain = Some(domain.into());
        self
    }
}

/// `true` when the cookie is one of the ones we need to identify the account.
pub fn is_kept(name: &str) -> bool {
    KEPT.contains(&name)
}

/// The cookies we need, one value per name, in the order of [`KEPT`].
///
/// The web view can hold the same cookie for more than one domain (`.youtube.com` and
/// `music.youtube.com`, or a copy under `.google.com` with the same name and another value), and
/// a header with two values for one name makes YouTube reject the session. Cookies from outside
/// YouTube are dropped, and of the rest the one that fits `music.youtube.com` best wins (the
/// later one when two fit the same, as a cookie jar would).
///
/// The order is fixed so the same session always gives the same header.
pub fn filter(cookies: &[Cookie]) -> Vec<Cookie> {
    let mut kept: Vec<Cookie> = Vec::new();
    for cookie in cookies
        .iter()
        .filter(|cookie| is_kept(&cookie.name) && belongs_to_youtube(cookie.domain.as_deref()))
    {
        match kept.iter_mut().find(|kept| kept.name == cookie.name) {
            Some(existing)
                if domain_fit(cookie.domain.as_deref())
                    < domain_fit(existing.domain.as_deref()) => {}
            Some(existing) => *existing = cookie.clone(),
            None => kept.push(cookie.clone()),
        }
    }

    kept.sort_by_key(|cookie| {
        KEPT.iter()
            .position(|name| *name == cookie.name)
            .unwrap_or(usize::MAX)
    });

    kept
}

/// `true` when the cookie belongs to YouTube (or when the web view did not say: fixtures and the
/// platforms that do not report domains).
fn belongs_to_youtube(domain: Option<&str>) -> bool {
    match domain {
        None => true,
        Some(domain) => {
            let domain = domain.trim().trim_start_matches('.').to_ascii_lowercase();
            domain == "youtube.com" || domain.ends_with(".youtube.com")
        }
    }
}

/// How well the cookie's domain fits `music.youtube.com`: a host of its own beats the parent
/// domain; unknown domains fit the least.
fn domain_fit(domain: Option<&str>) -> usize {
    match domain {
        None => 0,
        Some(domain) => {
            let domain = domain.trim().trim_start_matches('.').to_ascii_lowercase();
            if domain == "music.youtube.com" {
                2
            } else if domain.ends_with(".youtube.com") || domain == "youtube.com" {
                1
            } else {
                0
            }
        }
    }
}

/// Cookies a session needs before it can sign requests: one of the SAPISID secrets, and the SID
/// family YouTube checks the session against. The login window waits for all of them, so a cookie
/// jar that is still being written is never saved.
pub fn has_complete_session(cookies: &[Cookie]) -> bool {
    const CHECKS: [&str; 4] = ["SID", "HSID", "SSID", "APISID"];
    has_account(cookies)
        && CHECKS.iter().all(|name| {
            cookies
                .iter()
                .any(|cookie| cookie.name == *name && !cookie.value.is_empty())
        })
}

/// The value of the `Cookie` header for these cookies: `name=value; name=value`.
pub fn header(cookies: &[Cookie]) -> String {
    cookies
        .iter()
        .map(|cookie| format!("{}={}", cookie.name, cookie.value))
        .collect::<Vec<_>>()
        .join("; ")
}

/// `true` when the cookies say that an account is signed in.
pub fn has_account(cookies: &[Cookie]) -> bool {
    cookies.iter().any(|cookie| {
        (cookie.name == ACCOUNT_COOKIE
            || cookie.name == ACCOUNT_COOKIE_SECURE
            || cookie.name == ACCOUNT_COOKIE_SECURE_1)
            && !cookie.value.trim().is_empty()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cookies() -> Vec<Cookie> {
        vec![
            Cookie::new("PREF", "f1=1"),
            Cookie::new("SID", "s-value"),
            Cookie::new("HSID", "h-value"),
            Cookie::new("SAPISID", "the-account"),
            Cookie::new("NID", "not-ours"),
            Cookie::new("SSID", "ss-value"),
            Cookie::new("LOGIN_INFO", "encoded"),
        ]
    }

    #[test]
    fn it_keeps_only_the_cookies_we_need() {
        let kept = filter(&cookies());
        let names: Vec<&str> = kept.iter().map(|cookie| cookie.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["SAPISID", "SID", "HSID", "SSID", "LOGIN_INFO", "PREF",]
        );
    }

    #[test]
    fn the_order_does_not_depend_on_the_web_view() {
        let mut mixed = cookies();
        mixed.reverse();
        let kept = filter(&mixed);
        let names: Vec<&str> = kept.iter().map(|cookie| cookie.name.as_str()).collect();
        assert_eq!(names[0], "SAPISID");
        assert_eq!(names[1], "SID");
        assert_eq!(names.len(), 6);
    }

    #[test]
    fn the_header_looks_like_a_cookie_header() {
        assert_eq!(
            header(&filter(&cookies())),
            "SAPISID=the-account; SID=s-value; HSID=h-value; SSID=ss-value; \
             LOGIN_INFO=encoded; PREF=f1=1"
        );
    }

    #[test]
    fn an_empty_list_gives_an_empty_header() {
        assert_eq!(header(&[]), "");
    }

    #[test]
    fn the_account_needs_one_of_the_three_cookies() {
        assert!(has_account(&[Cookie::new("SAPISID", "x")]));
        assert!(has_account(&[Cookie::new("__Secure-3PAPISID", "x")]));
        assert!(has_account(&[Cookie::new("__Secure-1PAPISID", "x")]));
        assert!(!has_account(&[Cookie::new("SID", "x")]));
        assert!(!has_account(&[]));
    }

    #[test]
    fn a_cookie_of_another_domain_is_not_ours() {
        assert!(is_kept("SAPISID"));
        assert!(!is_kept("NID"));
        assert!(!is_kept("sapisid"));
    }

    #[test]
    fn google_cookies_with_the_same_name_are_dropped() {
        let mixed = vec![
            Cookie::new("SAPISID", "google").with_domain(".google.com"),
            Cookie::new("SAPISID", "youtube").with_domain(".youtube.com"),
        ];
        let kept = filter(&mixed);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].value, "youtube");

        let google_only = vec![Cookie::new("SAPISID", "google").with_domain(".google.com")];
        assert!(filter(&google_only).is_empty());
    }

    #[test]
    fn the_most_specific_domain_wins() {
        let mixed = vec![
            Cookie::new("SAPISID", "parent").with_domain(".youtube.com"),
            Cookie::new("SAPISID", "music").with_domain("music.youtube.com"),
        ];
        let kept = filter(&mixed);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].value, "music");
    }

    #[test]
    fn two_cookies_for_the_same_domain_keep_the_later_one() {
        let mixed = vec![
            Cookie::new("SAPISID", "first").with_domain(".youtube.com"),
            Cookie::new("SAPISID", "second").with_domain(".youtube.com"),
        ];
        assert_eq!(filter(&mixed)[0].value, "second");
    }

    #[test]
    fn one_value_per_name_is_kept_even_with_three_copies() {
        let mixed = vec![
            Cookie::new("SAPISID", "google").with_domain(".google.com"),
            Cookie::new("SAPISID", "parent").with_domain(".youtube.com"),
            Cookie::new("SAPISID", "music").with_domain("music.youtube.com"),
            Cookie::new("SID", "s").with_domain(".youtube.com"),
        ];
        let kept = filter(&mixed);
        let names: Vec<&str> = kept.iter().map(|cookie| cookie.name.as_str()).collect();
        assert_eq!(names, vec!["SAPISID", "SID"]);
        assert_eq!(kept[0].value, "music");
    }

    #[test]
    fn a_session_is_complete_only_with_the_sid_family() {
        let mut session = vec![
            Cookie::new("SAPISID", "secret"),
            Cookie::new("SID", "s"),
            Cookie::new("HSID", "h"),
            Cookie::new("SSID", "ss"),
        ];
        assert!(!has_complete_session(&session), "APISID is missing");
        session.push(Cookie::new("APISID", "a"));
        assert!(has_complete_session(&session));
        assert!(!has_complete_session(&[Cookie::new("SID", "s")]));
    }
}
