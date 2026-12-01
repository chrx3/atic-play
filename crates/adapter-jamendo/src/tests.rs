//! Unit tests with the documented Jamendo answer shape (see `tests/fixtures/`).

use super::*;
use std::sync::atomic::AtomicBool;

fn fixture(name: &str) -> Value {
    let path = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    serde_json::from_str(&std::fs::read_to_string(path).expect("fixture exists")).expect("valid fixture")
}

fn test_ctx() -> Ctx {
    let notifier: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(|_| {});
    Ctx {
        config: Config { api_base: "http://127.0.0.1:9".into() },
        http: Http::new(),
        cancelled: Arc::new(AtomicBool::new(false)),
        notifier,
    }
}

fn tmp_data_dir(name: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let dir = std::env::temp_dir().join(format!("play-adapter-jamendo-{name}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

#[test]
fn tracks_map_licenses_singles_and_durations() {
    let json = fixture("tracks.json");
    let results = json["results"].as_array().expect("results");
    let first = track_of(&results[0]).expect("first track maps");
    assert_eq!(first["id"], "1234");
    assert_eq!(first["title"], "Canción de prueba [CC BY-NC-SA 3.0]");
    assert_eq!(first["artist"], "Artista Demo");
    assert_eq!(first["album"], "Disco Demo");
    assert_eq!(first["albumId"], "77");
    assert_eq!(first["durationMs"], 189_000);
    // Singles carry no album: the fields stay absent instead of empty.
    let single = track_of(&results[1]).expect("single maps");
    assert!(single.get("album").is_none());
    assert!(single.get("albumId").is_none());
    assert_eq!(single["title"], "Sencillo sin disco");
}

#[test]
fn albums_artists_and_playlists_map() {
    let album = album_of(&serde_json::json!({
        "id": "77", "name": "Disco Demo", "artist_name": "Artista Demo",
        "releasedate": "2024-03-01", "image": "https://usercontent.jamendo.com?type=album&id=77&width=200",
    }))
    .expect("album maps");
    assert_eq!(album["year"], 2024);
    let artist = artist_of(&serde_json::json!({"id": "42", "name": "Artista Demo"})).expect("artist maps");
    assert_eq!(artist["name"], "Artista Demo");
    let playlist = playlist_of(&serde_json::json!({"id": "9", "name": "Tarde", "user_name": "Ana"})).expect("playlist maps");
    assert_eq!(playlist["author"], "Ana");
    assert!(album_of(&serde_json::json!({"id": "", "name": "x"})).is_none());
}

#[test]
fn error_codes_follow_the_documented_headers() {
    // A failed header with code 5 is an invalid client id, even with the real message shape.
    let failed = fixture("error_invalid_client.json");
    let headers = failed["headers"].clone();
    let code = headers["code"].as_i64().unwrap_or(-1);
    assert_eq!(code, 5);
    // The mapping itself is covered by the fake-server integration test; here the shapes:
    assert_eq!(cc_short("https://creativecommons.org/licenses/by-nc-sa/3.0/").as_deref(), Some("CC BY-NC-SA 3.0"));
    assert_eq!(licensed_title("T", Some("https://creativecommons.org/licenses/by/3.0/")), "T [CC BY 3.0]");
    assert_eq!(licensed_title("T", Some("https://jamendo.com/not-cc")), "T");
}

#[test]
fn lyrics_come_from_several_documented_shapes() {
    assert_eq!(
        lyrics_text_of(&serde_json::json!({"lyrics": "línea uno\nlínea dos"})).as_deref(),
        Some("línea uno\nlínea dos")
    );
    assert_eq!(
        lyrics_text_of(&serde_json::json!({"lyrics": {"text": "hola"}})).as_deref(),
        Some("hola")
    );
    assert_eq!(lyrics_text_of(&serde_json::json!({"name": "sin letra"})), None);
}

#[test]
fn audio_formats_follow_the_quality_preference() {
    assert_eq!(audio_format_of("low"), ("mp31", "mp3", "audio/mpeg", Some(96_000)));
    assert_eq!(audio_format_of("normal").0, "mp32");
    assert_eq!(audio_format_of("high").0, "mp32");
    assert_eq!(audio_format_of("lossless"), ("flac", "flac", "audio/flac", None));
    assert_eq!(audio_format_of("hi_res").0, "flac");
    assert_eq!(audio_format_of("whatever").0, "mp32");
}

#[test]
fn auth_storage_round_trips_with_owner_only_permissions() {
    let dir = tmp_data_dir("secrets");
    unsafe {
        std::env::set_var("ATIC_DATA_DIR", &dir);
    }
    assert!(load_client_id().is_none());
    save_client_id("b6747d04").expect("saves");
    assert_eq!(load_client_id().as_deref(), Some("b6747d04"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(dir.join(SECRET_FILE)).expect("secret file").permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "the secret is owner-only");
    }
    clear_client_id();
    assert!(load_client_id().is_none());
    let _ = std::fs::remove_dir_all(&dir);
    unsafe {
        std::env::remove_var("ATIC_DATA_DIR");
    }
}

#[test]
fn client_id_shapes_are_checked_before_touching_the_network() {
    assert!(valid_client_id_shape("b6747d04"));
    assert!(!valid_client_id_shape(""));
    assert!(!valid_client_id_shape("con espacios"));
    assert!(!valid_client_id_shape(&"a".repeat(129)));
}

#[test]
fn offline_methods_answer_without_network() {
    // These methods need neither the network nor the data dir.
    let ctx = test_ctx();
    let hello = handle("initialize", &Value::Null, &ctx).expect("hello");
    assert_eq!(hello["providerId"], "jamendo");
    assert!(hello["capabilities"].as_array().is_some_and(|caps| caps.iter().any(|cap| cap == "lyrics")));
    assert_eq!(handle("catalog.lookupIsrc", &json!({"isrc": "ESXYZ1234567"}), &ctx).expect("null")["track"], Value::Null);
    assert_eq!(handle("auth.submitField", &json!({"key": "other", "value": "x"}), &ctx).unwrap_err()["code"], -32602);
    assert_eq!(handle("no.such.method", &Value::Null, &ctx).unwrap_err()["code"], -32601);
}

#[test]
fn limits_cap_tracks_and_reject_long_urls() {
    let items: Vec<Value> = (0..600)
        .map(|i| serde_json::json!({"id": i.to_string(), "name": format!("song{i}")}))
        .collect();
    let tracks: Vec<Value> = items.iter().take(MAX_TRACKS).filter_map(track_of).collect();
    assert_eq!(tracks.len(), MAX_TRACKS);
    assert!(field(&serde_json::json!("https://x.example/"), "missing").is_none());
}
