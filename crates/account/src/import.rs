//! The way out when Google does not let the login window in: the user pastes the cookies of a
//! browser where they are already signed in.
//!
//! Three shapes are accepted, so the user can copy them from wherever is easiest:
//!
//! - a `Cookie` header (`Cookie: a=b; c=d`, as the network tab of a browser shows it),
//! - a Netscape `cookies.txt` file (the export of most command line tools and extensions),
//! - the JSON that cookie extensions export (a list of objects with `name`, `value`, `domain`).
//!
//! The cookies go through the same filter as the ones of the login window (YouTube domains only,
//! one value per name) and the session has to be complete before it is saved. The values are
//! secrets: they are never written in a log or in an error message.

use std::time::SystemTime;

use anyhow::bail;

use crate::cookies::{self, Cookie};
use crate::{Session, Store};

/// The most text we read. A real export is a few kilobytes; this only stops a pasted file that is
/// not cookies at all.
const MAX_INPUT_BYTES: usize = 2 * 1024 * 1024;

/// The cookies the SID family check needs besides the account cookie (see
/// [`cookies::has_complete_session`]).
const SESSION_CHECKS: [&str; 4] = ["SID", "HSID", "SSID", "APISID"];

/// Reads the pasted text, checks it and saves the session in the default store (the keyring, or
/// the private file on macOS). Blocking, like the rest of the crate.
///
/// The errors are in Spanish, ready for the user, and never hold a cookie value.
pub fn import_cookies(text: &str) -> anyhow::Result<Session> {
    import_cookies_with(&Store::default(), text)
}

/// Like [`import_cookies`], with the store of your choice.
pub fn import_cookies_with(store: &Store, text: &str) -> anyhow::Result<Session> {
    let session = parse_cookie_import(text)?;
    store
        .save(&session)
        .map_err(|_| anyhow::anyhow!("No se pudo guardar la sesión en este equipo"))?;
    Ok(session)
}

/// Reads and checks the pasted text, without saving anything.
///
/// The session it gives back is what [`import_cookies`] would save: only the cookies of the
/// account, one value per name, in a fixed order.
pub fn parse_cookie_import(text: &str) -> anyhow::Result<Session> {
    if text.len() > MAX_INPUT_BYTES {
        bail!("El texto es demasiado largo para ser cookies. Pega solo las cookies de YouTube Music");
    }
    let text = text.trim_start_matches('\u{feff}').trim();
    if text.is_empty() {
        bail!("No hay nada que importar. Pega aquí las cookies de music.youtube.com");
    }

    let mut parsed = if text.starts_with('[') || text.starts_with('{') {
        parse_json(text)?
    } else if let Some(netscape) = parse_netscape(text) {
        netscape
    } else {
        parse_header(text)
    };
    // A cookie without a value says nothing, and must not hide the one that has it.
    parsed.retain(|cookie| !cookie.name.is_empty() && !cookie.value.trim().is_empty());
    if parsed.is_empty() {
        bail!(
            "No se encontró ninguna cookie en el texto. Pega una cabecera `Cookie:`, un archivo \
             cookies.txt o el JSON de una extensión de cookies"
        );
    }

    let kept = cookies::filter(&parsed);
    if kept.is_empty() {
        bail!(
            "Esas cookies no son de music.youtube.com. Copia las cookies de \
             music.youtube.com con la sesión iniciada"
        );
    }
    if !cookies::has_complete_session(&kept) {
        bail!(
            "La sesión está incompleta: faltan las cookies {}. Copia todas las cookies de \
             music.youtube.com con la sesión iniciada",
            missing_names(&kept).join(", ")
        );
    }
    if kept.iter().any(|cookie| !is_safe_value(&cookie.value)) {
        bail!("Alguna cookie tiene caracteres que no son válidos. Vuelve a copiarlas completas");
    }

    Ok(Session {
        cookies: cookies::header(&kept),
        saved_at: SystemTime::now(),
    })
}

/// The names (never the values) of the cookies a complete session still needs.
fn missing_names(kept: &[Cookie]) -> Vec<&'static str> {
    let has = |name: &str| {
        kept.iter()
            .any(|cookie| cookie.name == name && !cookie.value.is_empty())
    };
    let mut missing = Vec::new();
    if !has(cookies::ACCOUNT_COOKIE)
        && !has(cookies::ACCOUNT_COOKIE_SECURE)
        && !has(cookies::ACCOUNT_COOKIE_SECURE_1)
    {
        missing.push(cookies::ACCOUNT_COOKIE);
    }
    missing.extend(SESSION_CHECKS.into_iter().filter(|name| !has(name)));
    missing
}

/// A value that can travel in a `Cookie` header without breaking it: no control characters, no
/// `;` (which would start another cookie) and nothing outside ASCII.
fn is_safe_value(value: &str) -> bool {
    value
        .chars()
        .all(|c| c.is_ascii() && !c.is_ascii_control() && c != ';')
}

/// `Cookie: a=b; c=d`, with or without the `Cookie:` prefix, on one line or several.
fn parse_header(text: &str) -> Vec<Cookie> {
    let mut found = Vec::new();
    for line in text.lines() {
        let line = line.trim().trim_matches(['\'', '"']).trim();
        let line = strip_prefix_ignore_case(line, "cookie:").unwrap_or(line);
        for pair in line.split(';') {
            if let Some((name, value)) = pair.split_once('=') {
                found.push(Cookie::new(name.trim(), value.trim()));
            }
        }
    }
    found
}

fn strip_prefix_ignore_case<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| text[prefix.len()..].trim_start())
}

/// A Netscape `cookies.txt` file. `None` when no line looks like one of its cookie lines, so the
/// text is something else.
fn parse_netscape(text: &str) -> Option<Vec<Cookie>> {
    let found: Vec<Cookie> = text.lines().filter_map(netscape_line).collect();
    (!found.is_empty()).then_some(found)
}

/// One line of the file: `domain  include-subdomains  path  secure  expires  name  value`.
///
/// Lines of `#HttpOnly_` cookies are real cookies; other `#` lines are comments. The flags are
/// checked so a `Cookie` header with many cookies is never mistaken for this format.
fn netscape_line(line: &str) -> Option<Cookie> {
    let line = line.trim_end_matches(['\r', '\n']);
    let line = line.strip_prefix("#HttpOnly_").unwrap_or(line);
    if line.trim().is_empty() || line.trim_start().starts_with('#') {
        return None;
    }

    let fields: Vec<&str> = if line.contains('\t') {
        line.split('\t').collect()
    } else {
        line.split_whitespace().collect()
    };
    if fields.len() < 7 {
        return None;
    }
    let is_flag = |field: &str| field.eq_ignore_ascii_case("true") || field.eq_ignore_ascii_case("false");
    if !is_flag(fields[1]) || !is_flag(fields[3]) || fields[4].parse::<i64>().is_err() {
        return None;
    }

    Some(Cookie::new(fields[5].trim(), fields[6..].join(" ").trim()).with_domain(fields[0].trim()))
}

/// The JSON of a cookie extension: a list of objects, or an object with a `cookies` list (the
/// storage state of some tools).
fn parse_json(text: &str) -> anyhow::Result<Vec<Cookie>> {
    // The parser's own message can quote part of the text, so it is not passed on.
    let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
        bail!("El JSON de las cookies no se pudo leer. Vuelve a exportarlo y pégalo completo");
    };
    let list = match &value {
        serde_json::Value::Array(list) => list,
        serde_json::Value::Object(object) => match object.get("cookies") {
            Some(serde_json::Value::Array(list)) => list,
            _ => bail!("El JSON no tiene el formato de una lista de cookies"),
        },
        _ => bail!("El JSON no tiene el formato de una lista de cookies"),
    };

    let text_of = |item: &serde_json::Value, key: &str| {
        item.get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
    };
    Ok(list
        .iter()
        .filter_map(|item| {
            let name = text_of(item, "name")?;
            let value = text_of(item, "value")?;
            let domain = text_of(item, "domain").or_else(|| text_of(item, "host"));
            Some(Cookie {
                name,
                value,
                domain: domain.filter(|domain| !domain.trim().is_empty()),
            })
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Synthetic values: none of these is a real cookie.
    const HEADER: &str = "SAPISID=sapisid-secret; SID=sid-secret; HSID=hsid-secret; \
                          SSID=ssid-secret; APISID=apisid-secret; NID=not-ours; \
                          PREF=f1=50000000&tz=Etc.UTC";

    const EXPECTED: &str = "SAPISID=sapisid-secret; SID=sid-secret; HSID=hsid-secret; \
                            SSID=ssid-secret; APISID=apisid-secret; PREF=f1=50000000&tz=Etc.UTC";

    fn netscape() -> String {
        [
            "# Netscape HTTP Cookie File",
            "# This is a generated file!  Do not edit.",
            "",
            ".google.com\tTRUE\t/\tTRUE\t1893456000\tSAPISID\tgoogle-copy-secret",
            "#HttpOnly_.youtube.com\tTRUE\t/\tTRUE\t1893456000\tSID\tsid-secret",
            ".youtube.com\tTRUE\t/\tTRUE\t1893456000\tSAPISID\tsapisid-secret",
            ".youtube.com\tTRUE\t/\tTRUE\t0\tHSID\thsid-secret",
            ".youtube.com\tTRUE\t/\tTRUE\t0\tSSID\tssid-secret",
            ".youtube.com\tTRUE\t/\tTRUE\t0\tAPISID\tapisid-secret",
            ".youtube.com\tTRUE\t/\tFALSE\t0\tNID\tnot-ours",
            "",
        ]
        .join("\r\n")
    }

    fn json() -> String {
        r#"[
            {"domain": ".google.com", "name": "SAPISID", "value": "google-copy-secret", "path": "/", "secure": true},
            {"domain": ".youtube.com", "name": "SAPISID", "value": "sapisid-secret", "httpOnly": false},
            {"domain": ".youtube.com", "name": "SID", "value": "sid-secret"},
            {"domain": ".youtube.com", "name": "HSID", "value": "hsid-secret"},
            {"domain": ".youtube.com", "name": "SSID", "value": "ssid-secret"},
            {"domain": ".youtube.com", "name": "APISID", "value": "apisid-secret"},
            {"domain": ".youtube.com", "name": "NID", "value": "not-ours"},
            {"name": "broken-entry"}
        ]"#
        .to_string()
    }

    fn cookie_header_of(text: &str) -> String {
        parse_cookie_import(text)
            .expect("the text should be accepted")
            .cookies
    }

    #[test]
    fn a_cookie_header_is_accepted() {
        assert_eq!(cookie_header_of(HEADER), EXPECTED);
    }

    #[test]
    fn the_cookie_prefix_and_quotes_are_optional() {
        assert_eq!(cookie_header_of(&format!("Cookie: {HEADER}")), EXPECTED);
        assert_eq!(cookie_header_of(&format!("cookie:{HEADER}")), EXPECTED);
        assert_eq!(cookie_header_of(&format!("'Cookie: {HEADER}'\n")), EXPECTED);
        assert_eq!(cookie_header_of(&format!("\u{feff}  {HEADER}  \r\n")), EXPECTED);
    }

    #[test]
    fn the_header_can_be_split_in_lines() {
        let text = HEADER.replace("; ", ";\n");
        assert_eq!(cookie_header_of(&text), EXPECTED);
    }

    #[test]
    fn a_netscape_file_is_accepted() {
        // The copy for `.google.com` is dropped; the `#HttpOnly_` line is a real cookie.
        assert_eq!(
            cookie_header_of(&netscape()),
            "SAPISID=sapisid-secret; SID=sid-secret; HSID=hsid-secret; SSID=ssid-secret; \
             APISID=apisid-secret"
        );
    }

    #[test]
    fn a_netscape_file_with_spaces_instead_of_tabs_is_accepted() {
        let text = netscape().replace('\t', " ");
        assert!(parse_cookie_import(&text).is_ok());
    }

    #[test]
    fn extension_json_is_accepted() {
        assert_eq!(
            cookie_header_of(&json()),
            "SAPISID=sapisid-secret; SID=sid-secret; HSID=hsid-secret; SSID=ssid-secret; \
             APISID=apisid-secret"
        );
    }

    #[test]
    fn json_with_a_cookies_list_is_accepted() {
        let wrapped = format!(r#"{{"cookies": {}, "origins": []}}"#, json());
        assert!(parse_cookie_import(&wrapped).is_ok());
    }

    #[test]
    fn a_long_header_is_not_mistaken_for_a_netscape_file() {
        // Seven or more whitespace separated words, but not a cookies.txt line.
        let text = format!("Cookie: {HEADER}");
        assert!(parse_netscape(&text).is_none());
    }

    #[test]
    fn the_same_filter_as_the_login_window_applies() {
        // Two values for one name: the one of the more specific domain wins.
        let json = r#"[
            {"domain": ".youtube.com", "name": "SAPISID", "value": "parent"},
            {"domain": "music.youtube.com", "name": "SAPISID", "value": "music"},
            {"domain": ".youtube.com", "name": "SID", "value": "s"},
            {"domain": ".youtube.com", "name": "HSID", "value": "h"},
            {"domain": ".youtube.com", "name": "SSID", "value": "ss"},
            {"domain": ".youtube.com", "name": "APISID", "value": "a"}
        ]"#;
        assert_eq!(
            cookie_header_of(json),
            "SAPISID=music; SID=s; HSID=h; SSID=ss; APISID=a"
        );
    }

    #[test]
    fn only_google_cookies_are_rejected_with_a_clear_message() {
        let json = r#"[{"domain": ".google.com", "name": "SAPISID", "value": "google-copy-secret"}]"#;
        let message = parse_cookie_import(json).unwrap_err().to_string();
        assert!(message.contains("no son de music.youtube.com"), "unexpected: {message}");
        assert!(!message.contains("google-copy-secret"));
    }

    #[test]
    fn an_incomplete_session_names_what_is_missing_but_never_the_values() {
        let message = parse_cookie_import("SAPISID=sapisid-secret; SID=sid-secret")
            .unwrap_err()
            .to_string();
        assert!(message.contains("HSID"), "unexpected: {message}");
        assert!(message.contains("SSID"));
        assert!(message.contains("APISID"));
        assert!(!message.contains("SAPISID,"), "SAPISID is there: {message}");
        assert!(!message.contains("secret"), "a value leaked: {message}");
    }

    #[test]
    fn the_third_sapisid_cookie_also_proves_the_account() {
        let header = HEADER.replace("SAPISID=sapisid-secret", "__Secure-1PAPISID=sapisid-secret");
        let kept = cookie_header_of(&header);
        assert!(kept.starts_with("__Secure-1PAPISID=sapisid-secret"), "got: {kept}");

        // And it is no longer reported as missing.
        let message = parse_cookie_import("__Secure-1PAPISID=s; SID=s")
            .unwrap_err()
            .to_string();
        assert!(!message.contains("SAPISID"), "unexpected: {message}");
        assert!(message.contains("HSID"), "unexpected: {message}");
    }

    #[test]
    fn no_error_leaks_a_value() {
        let inputs = [
            "SAPISID=leak-me; SID=leak-me",
            r#"[{"name":"SAPISID","value":"leak-me"}"#,
            r#"{"cookies": "leak-me"}"#,
            r#"[{"domain":".google.com","name":"SAPISID","value":"leak-me"}]"#,
            "just some words with leak-me inside",
        ];
        for input in inputs {
            let message = format!("{:#}", parse_cookie_import(input).unwrap_err());
            assert!(!message.contains("leak-me"), "a value leaked in: {message}");
        }
    }

    #[test]
    fn values_that_could_break_the_header_are_rejected() {
        let json = r#"[
            {"domain": ".youtube.com", "name": "SAPISID", "value": "ok"},
            {"domain": ".youtube.com", "name": "SID", "value": "bad\r\nX-Injected: 1"},
            {"domain": ".youtube.com", "name": "HSID", "value": "h"},
            {"domain": ".youtube.com", "name": "SSID", "value": "ss"},
            {"domain": ".youtube.com", "name": "APISID", "value": "a"}
        ]"#;
        let message = parse_cookie_import(json).unwrap_err().to_string();
        assert!(message.contains("no son válidos"), "unexpected: {message}");
        assert!(!message.contains("Injected"));
    }

    #[test]
    fn empty_and_unreadable_texts_are_errors() {
        assert!(parse_cookie_import("").is_err());
        assert!(parse_cookie_import("   \n ").is_err());
        assert!(parse_cookie_import("no cookies here").is_err());
        assert!(parse_cookie_import("[1, 2, 3]").is_err());
        assert!(parse_cookie_import("{\"a\": 1}").is_err());
        assert!(parse_cookie_import("[{").is_err());
        let huge = "a=b; ".repeat(MAX_INPUT_BYTES / 4);
        assert!(parse_cookie_import(&huge).is_err());
    }

    #[test]
    fn an_empty_value_does_not_hide_the_real_one() {
        let text = "SAPISID=; SAPISID=sapisid-secret; SID=s; HSID=h; SSID=ss; APISID=a";
        assert_eq!(
            cookie_header_of(text),
            "SAPISID=sapisid-secret; SID=s; HSID=h; SSID=ss; APISID=a"
        );
    }

    #[test]
    fn the_session_it_builds_passes_the_same_check_as_the_login_window() {
        let session = parse_cookie_import(HEADER).unwrap();
        let parsed = parse_header(&session.cookies);
        assert!(cookies::has_complete_session(&parsed));
        assert!(!format!("{session:?}").contains("secret"));
    }
}
