//! Unit tests with trimmed real archive.org answers (see `tests/fixtures/`).

use super::*;
use std::sync::atomic::AtomicBool;

fn test_ctx() -> Ctx {
    Ctx {
        config: Config { api_base: "http://127.0.0.1:9".into() },
        http: Http::new(),
        cancelled: Arc::new(AtomicBool::new(false)),
    }
}

fn fixture(name: &str) -> Value {
    let path = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    serde_json::from_str(&std::fs::read_to_string(path).expect("fixture exists")).expect("valid fixture")
}

#[test]
fn durations_parse_seconds_and_minutes() {
    assert_eq!(parse_duration_ms(Some("195.86")), Some(195_860));
    assert_eq!(parse_duration_ms(Some("3:25")), Some(205_000));
    assert_eq!(parse_duration_ms(Some("0")), None);
    assert_eq!(parse_duration_ms(Some("nonsense")), None);
    assert_eq!(parse_duration_ms(None), None);
}

#[test]
fn track_numbers_parse_plain_and_slashed() {
    assert_eq!(parse_track_no(Some("03")), Some(3));
    assert_eq!(parse_track_no(Some("3/12")), Some(3));
    assert_eq!(parse_track_no(Some("0")), None);
    assert_eq!(parse_track_no(None), None);
}

#[test]
fn license_labels_use_real_cc_urls() {
    assert_eq!(
        cc_short("http://creativecommons.org/licenses/by-nc-nd/3.0/").as_deref(),
        Some("CC BY-NC-ND 3.0")
    );
    assert_eq!(cc_short("http://creativecommons.org/licenses/by/2.5/").as_deref(), Some("CC BY 2.5"));
    assert_eq!(cc_short("https://example.org/all-rights"), None);
    assert_eq!(licensed_title("Song", None), "Song");
    assert_eq!(
        licensed_title("Song", Some("http://creativecommons.org/licenses/by/2.5/")),
        "Song [CC BY 2.5]"
    );
}

#[test]
fn queries_escape_special_characters() {
    let query = user_query("grateful \"dead\" (live)");
    assert!(query.contains("\\\"dead\\\""), "{query}");
    assert!(query.contains("mediatype:audio"), "{query}");
    assert_eq!(percent_encode("a b/c"), "a%20b%2Fc");
}

#[test]
fn search_docs_decode_trimmed_real_answers() {
    let json = fixture("advancedsearch.json");
    let docs = json["response"]["docs"].as_array().cloned().unwrap_or_default();
    let base = "https://archive.org";
    let first = album_card_of(base, &docs[0], false).expect("first doc is an album");
    assert_eq!(first["id"], "japanese-polydor-box");
    assert_eq!(first["artist"], "Shosabura Matsushima");
    assert_eq!(first["thumbnail"], "https://archive.org/services/img/japanese-polydor-box");
    // Missing creator falls back to the placeholder the host also uses.
    let third = album_card_of(base, &docs[2], false).expect("doc without creator");
    assert_eq!(third["artist"], "Artista desconocido");
    // The license shows in the title only when it is a known CC url.
    let licensed = album_card_of(base, &docs[1], true).expect("licensed doc");
    assert_eq!(licensed["title"], "Polka King Brothers live in Binghamton [CC BY-NC-ND 3.0]");
    let artists = artist_cards_of(&docs);
    assert!(artists.iter().any(|artist| artist["name"] == "King Brothers"));
}

#[test]
fn songs_group_formats_and_prefer_lossless_originals() {
    let metadata = fixture("metadata.json");
    let files = metadata["files"].as_array().cloned().unwrap_or_default();
    let songs = songs_of(&files);
    // Two stems: A (flac/mp3/wav/64kb) and B (flac/mp3); images and torrents are skipped.
    assert_eq!(songs.len(), 2);
    assert_eq!(songs[0].key, "Polydor_1342-A");
    let best = songs[0].best().expect("stem A has audio");
    assert_eq!(best.name, "Polydor_1342-A.flac");
    assert_eq!(best.codec, "flac");
    // The song title comes from the mp3 entry, which is the one carrying it.
    assert_eq!(songs[0].title(), "Ayatsuri Sanbasou part 3");
    assert_eq!(songs[0].duration_ms(), Some(195_860));
    let source = resolve_track("https://archive.org", "japanese-polydor-box", Some("Polydor_1342-A"), &metadata)
        .expect("resolves");
    assert_eq!(source["codec"], "flac");
    assert_eq!(source["contentLength"], 10_513_718);
    assert!(source["url"].as_str().unwrap_or_default().starts_with("https://archive.org/download/"));
}

#[test]
fn unknown_files_and_tracks_are_not_found() {
    let metadata = fixture("metadata.json");
    assert!(resolve_track("https://archive.org", "demo", Some("missing"), &metadata).is_err());
    let error = resolve_track("https://archive.org", "demo", Some("missing"), &metadata).unwrap_err();
    assert_eq!(error["code"], 1002);
    let empty = serde_json::json!({"metadata": {"title": "T"}, "files": []});
    assert_eq!(resolve_track("https://archive.org", "demo", None, &empty).unwrap_err()["code"], 1002);
}

#[test]
fn whole_item_resolve_picks_the_best_original() {
    let metadata = fixture("metadata.json");
    let source = resolve_track("https://archive.org", "japanese-polydor-box", None, &metadata).expect("resolves");
    assert_eq!(source["codec"], "flac");
}

#[test]
fn limits_cap_tracks_and_reject_long_urls() {
    let files: Vec<Value> =
        (0..600).map(|i| serde_json::json!({"name": format!("song{i:04}.mp3"), "format": "MP3", "size": "1000", "length": "60"})).collect();
    assert_eq!(songs_of(&files).len(), MAX_TRACKS);
    assert!(download_url("https://archive.org", "id", &format!("{}.mp3", "a".repeat(3000))).is_none());
}

#[test]
fn api_base_prefers_args_then_guarded_env() {
    assert_eq!(api_base_from(&["--api-base".to_string(), "http://127.0.0.1:1/".to_string()]), "http://127.0.0.1:1");
    // Without the test flag the environment is ignored, like in production.
    unsafe {
        std::env::set_var("ATIC_ADAPTER_API_BASE", "http://127.0.0.1:2");
        std::env::remove_var("ATIC_ADAPTER_TEST");
    }
    assert_eq!(api_base_from(&[]), DEFAULT_BASE);
    unsafe {
        std::env::set_var("ATIC_ADAPTER_TEST", "1");
    }
    assert_eq!(api_base_from(&[]), "http://127.0.0.1:2");
    unsafe {
        std::env::remove_var("ATIC_ADAPTER_API_BASE");
        std::env::remove_var("ATIC_ADAPTER_TEST");
    }
}

#[test]
fn offline_methods_answer_without_network() {
    let ctx = test_ctx();
    let hello = handle("initialize", &Value::Null, &ctx).expect("hello");
    assert_eq!(hello["providerId"], "archive");
    assert_eq!(hello["apiVersion"], "1.0");
    assert!(handle("catalog.search", &json!({"query": "   "}), &ctx).expect("empty search")["albums"].as_array().is_some());
    assert_eq!(handle("lyrics.get", &json!({"trackId": "x/y"}), &ctx).unwrap_err()["code"], 1006);
    assert_eq!(handle("auth.status", &Value::Null, &ctx).expect("no login needed")["signedIn"], true);
    assert_eq!(handle("catalog.lookupIsrc", &json!({"isrc": "ESXYZ1234567"}), &ctx).expect("null")["track"], Value::Null);
    assert_eq!(handle("catalog.album", &json!({}), &ctx).unwrap_err()["code"], -32602);
    assert_eq!(handle("no.such.method", &Value::Null, &ctx).unwrap_err()["code"], -32601);
}
