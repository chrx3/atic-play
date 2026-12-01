//! Tests of the provider against the local fake server and the fixtures (trimmed answers of a
//! real Navidrome 0.65 demo). The network test against the public demo is in `tests/network.rs`.

use std::time::Duration;

use play_provider::{Card, Codec, Provider, ProviderError, ProviderStatus, Quality, StreamRequest};

use crate::client::{percent_encode, token};
use crate::config::{Auth, ReplayGainMode, SubsonicConfig};
use crate::provider::SubsonicProvider;
use crate::testutil::{API_KEY, FakeServer, PASSWORD, Request, Response, USERNAME, closed_port_url};

const SONG_ID: &str = "12CyVV6UsF1YXW0YbJQiRe";
const ALBUM_ID: &str = "4QZO6nBGty9odiq7pUok5n";

fn password_config(url: &str) -> SubsonicConfig {
    SubsonicConfig::new(url, USERNAME, Auth::Password(PASSWORD.into()))
}

fn provider_for(url: &str) -> SubsonicProvider {
    SubsonicProvider::new("casa", "Mi servidor", password_config(url)).unwrap()
}

fn plain_server() -> FakeServer {
    FakeServer::navidrome(|_| None)
}

// ------------------------------------------------------------------ login and urls

#[test]
fn known_token_from_the_protocol_docs() {
    assert_eq!(token("sesame", "c19b2d"), "26719a1196d2a940705a59634eb18eab");
}

/// The RFC 1321 test suite, checked through the `md5` crate that builds the token.
#[test]
fn md5_matches_the_rfc_1321_test_suite() {
    let vectors: [(&str, &str); 7] = [
        ("", "d41d8cd98f00b204e9800998ecf8427e"),
        ("a", "0cc175b9c0f1b6a831c399e269772661"),
        ("abc", "900150983cd24fb0d6963f7d28e17f72"),
        ("message digest", "f96b697d7cb7938d525a2f31aaf161d0"),
        ("abcdefghijklmnopqrstuvwxyz", "c3fcd3d76192e4007dfb496cca67e13b"),
        (
            "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789",
            "d174ab98d277d9f5a5611c2c9f419d9f",
        ),
        (
            "12345678901234567890123456789012345678901234567890123456789012345678901234567890",
            "57edf4a22be3c955ac49da2e2107b67a",
        ),
    ];
    for (input, expected) in vectors {
        assert_eq!(format!("{:x}", md5::compute(input.as_bytes())), expected, "md5({input:?})");
    }
}

#[test]
fn md5_padding_boundaries_do_not_break() {
    // 55, 56 and 64 bytes straddle the point where the length no longer fits the block.
    assert_eq!(format!("{:x}", md5::compute([b'a'; 55])), "ef1772b6dff9a122358552954ad0df65");
    assert_eq!(format!("{:x}", md5::compute([b'a'; 56])), "3b0c8ac703f828b04c6c197006d17218");
    assert_eq!(format!("{:x}", md5::compute([b'a'; 64])), "014842d480b571495a4a0363793f7367");
}

#[test]
fn percent_encoding_keeps_only_unreserved_characters() {
    assert_eq!(percent_encode("AZaz09-._~"), "AZaz09-._~");
    assert_eq!(percent_encode("a b&c=d/é"), "a%20b%26c%3Dd%2F%C3%A9");
}

#[test]
fn requests_are_signed_with_a_token_and_never_with_the_password() {
    let server = plain_server();
    let provider = provider_for(&server.url);
    provider.connect().unwrap();

    for request in server.requests_to("ping") {
        assert_eq!(request.param("u"), Some(USERNAME));
        let salt = request.param("s").unwrap();
        assert!(salt.len() >= 6 && salt.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)), "{salt}");
        assert_eq!(request.param("t"), Some(token(PASSWORD, salt).as_str()));
        assert_eq!(request.param("v"), Some("1.16.1"));
        assert_eq!(request.param("c"), Some("atic-play"));
        assert_eq!(request.param("f"), Some("json"));
        assert!(request.param("p").is_none());
        assert!(!format!("{request:?}").contains(PASSWORD));
    }
}

#[test]
fn the_same_cover_has_the_same_url_every_time() {
    let server = plain_server();
    let provider = provider_for(&server.url);
    let first = provider.search("nine").unwrap().songs[0].thumbnail.clone().unwrap();
    let second = provider.search("nine").unwrap().songs[0].thumbnail.clone().unwrap();
    assert_eq!(first, second);
}

#[test]
fn api_key_replaces_the_user_and_the_token() {
    let server = plain_server();
    let config = SubsonicConfig::new(&server.url, USERNAME, Auth::ApiKey(API_KEY.into()));
    let provider = SubsonicProvider::new("casa", "Mi servidor", config).unwrap();
    let info = provider.connect().unwrap();
    assert!(info.supports("apiKeyAuthentication"));

    let ping = &server.requests_to("ping")[0];
    assert_eq!(ping.param("apiKey"), Some(API_KEY));
    assert!(ping.param("u").is_none() && ping.param("t").is_none() && ping.param("s").is_none());

    // The extensions list is asked without any credential.
    assert!(!server.requests_to("getOpenSubsonicExtensions")[0].has_secret_params());
}

#[test]
fn an_api_key_is_never_sent_to_a_server_that_does_not_take_it() {
    let server = FakeServer::navidrome(|request| {
        (request.endpoint() == "getOpenSubsonicExtensions").then(|| {
            Response::json(r#"{"subsonic-response":{"status":"ok","version":"1.16.1","openSubsonic":true,"openSubsonicExtensions":[{"name":"songLyrics","versions":[1]}]}}"#)
        })
    });
    let config = SubsonicConfig::new(&server.url, USERNAME, Auth::ApiKey(API_KEY.into()));
    let provider = SubsonicProvider::new("casa", "Mi servidor", config).unwrap();
    let error = provider.search("nine").unwrap_err();
    assert!(matches!(error, ProviderError::Other(_)), "{error:?}");
    assert!(!error.to_string().contains(API_KEY));
    assert!(server.requests().iter().all(|request| !request.has_secret_params()));
}

// ------------------------------------------------------------------ connection and errors

#[test]
fn connect_reports_what_the_server_is() {
    let server = plain_server();
    let info = provider_for(&server.url).connect().unwrap();
    assert_eq!(info.server_type.as_deref(), Some("navidrome"));
    assert_eq!(info.server_version.as_deref(), Some("0.65.0 (b2debbb3)"));
    assert_eq!(info.api_version.as_deref(), Some("1.16.1"));
    assert!(info.open_subsonic);
    assert!(info.supports("songLyrics") && info.supports("transcoding"));
    assert!(!info.supports("nope"));
}

#[test]
fn a_wrong_password_is_signed_out_and_rejected() {
    let server = plain_server();
    let config = SubsonicConfig::new(&server.url, USERNAME, Auth::Password("otra-clave".into()));
    let provider = SubsonicProvider::new("casa", "Mi servidor", config).unwrap();
    assert_eq!(provider.search("x").unwrap_err(), ProviderError::SignedOut);
    assert_eq!(provider.connect().unwrap_err(), ProviderError::SignedOut);
    assert_eq!(provider.status(), ProviderStatus::Rejected);
}

#[test]
fn credential_error_codes_mean_signed_out_and_the_rest_map_as_documented() {
    for (code, expected) in [(40, "signed_out"), (41, "signed_out"), (42, "signed_out"), (44, "signed_out"), (70, "not_found"), (50, "other"), (0, "other")] {
        let body = format!(r#"{{"subsonic-response":{{"status":"failed","version":"1.16.1","error":{{"code":{code},"message":"SECRET-MESSAGE"}}}}}}"#);
        let server = FakeServer::navidrome(move |request| (request.endpoint() == "getAlbum").then(|| Response::json(&body)));
        let error = provider_for(&server.url).album(ALBUM_ID).unwrap_err();
        match expected {
            "signed_out" => assert_eq!(error, ProviderError::SignedOut, "code {code}"),
            "not_found" => assert_eq!(error, ProviderError::NotFound, "code {code}"),
            _ => assert!(matches!(error, ProviderError::Other(_)), "code {code}: {error:?}"),
        }
        assert!(!error.to_string().contains("SECRET-MESSAGE"));
    }
}

#[test]
fn a_server_that_is_not_subsonic_is_reported_as_unavailable() {
    let server = FakeServer::start(|_| Response { status: 200, headers: vec![], body: b"<html>hola</html>".to_vec() });
    let error = provider_for(&server.url).search("x").unwrap_err();
    assert!(matches!(error, ProviderError::Unavailable(_)), "{error:?}");
    assert!(error.is_transient());

    let down = FakeServer::start(|_| Response::status(503));
    assert!(matches!(provider_for(&down.url).search("x").unwrap_err(), ProviderError::Unavailable(_)));
    let forbidden = FakeServer::start(|_| Response::status(401));
    assert_eq!(provider_for(&forbidden.url).search("x").unwrap_err(), ProviderError::SignedOut);
}

#[test]
fn a_dead_server_is_a_network_error_without_the_address() {
    let url = closed_port_url();
    let provider = provider_for(&url);
    let error = provider.search("x").unwrap_err();
    assert!(matches!(error, ProviderError::Network(_)), "{error:?}");
    let text = format!("{error} {error:?}");
    assert!(!text.contains("127.0.0.1") && !text.contains(PASSWORD), "{text}");
    assert_eq!(provider.status(), ProviderStatus::Unavailable);
}

#[test]
fn status_is_connected_and_reuses_a_recent_ping() {
    let server = plain_server();
    let provider = provider_for(&server.url);
    assert_eq!(provider.status(), ProviderStatus::Connected);
    assert_eq!(provider.status(), ProviderStatus::Connected);
    assert_eq!(server.requests_to("ping").len(), 1);
}

#[test]
fn bad_instance_ids_and_addresses_are_refused_up_front() {
    assert!(SubsonicProvider::new("Casa Mía", "x", password_config("http://h")).is_err());
    assert!(SubsonicProvider::new("casa", "x", password_config("")).is_err());
    assert!(SubsonicProvider::new("casa", "x", password_config("ftp://h")).is_err());
}

// ------------------------------------------------------------------ secrets

#[test]
fn debug_output_never_has_the_secrets() {
    let server = FakeServer::navidrome(stream_handler);
    for (auth, secret) in [(Auth::Password(PASSWORD.into()), PASSWORD), (Auth::ApiKey(API_KEY.into()), API_KEY)] {
        let config = SubsonicConfig::new(&server.url, USERNAME, auth);
        let provider = SubsonicProvider::new("casa", "Mi servidor", config.clone()).unwrap();
        provider.connect().unwrap();
        let info = provider.stream(SONG_ID, &StreamRequest::default()).unwrap();
        let text = format!("{config:?} {:?} {provider:?} {info:?} {:?}", config.auth, info.location);
        assert!(!text.contains(secret), "{text}");
        // The signed stream url is hidden by `StreamInfo` itself.
        assert!(!text.contains("stream.view"), "{text}");
    }
}

// ------------------------------------------------------------------ catalog

#[test]
fn search_maps_songs_albums_and_artists() {
    let server = plain_server();
    let found = provider_for(&server.url).search("  nine ").unwrap();
    assert_eq!(found.artists.len(), 1);
    assert_eq!(found.artists[0].name, "Nine Inch Nails");
    assert_eq!(found.albums[0].title, "Ghosts V: Together");
    assert_eq!(found.albums[0].id, "3eQTMlSmKBB63P4U2fEELP");
    assert_eq!(found.songs[0].title, "Apart");
    assert_eq!(found.songs[0].id, "3D8arQZwKyxzE51KE7os0V");
    assert_eq!(found.songs[0].artist, "Nine Inch Nails");
    assert!(found.playlists.is_empty());

    let request = &server.requests_to("search3")[0];
    assert_eq!(request.param("query"), Some("nine"));
    let thumbnail = found.songs[0].thumbnail.as_deref().unwrap();
    assert!(thumbnail.contains("/rest/getCoverArt.view?") && thumbnail.contains("size=300") && thumbnail.contains("&t="), "{thumbnail}");
    assert!(!thumbnail.contains("&p="));
}

#[test]
fn an_empty_search_does_not_ask_the_server() {
    let server = plain_server();
    let provider = provider_for(&server.url);
    assert!(provider.search("   ").unwrap().is_empty());
    assert!(provider.search_suggestions("").unwrap().is_empty());
    assert!(server.requests().is_empty());
}

#[test]
fn suggestions_are_the_distinct_names_of_a_short_search() {
    let server = plain_server();
    let suggestions = provider_for(&server.url).search_suggestions("nine").unwrap();
    assert_eq!(suggestions[0], "Nine Inch Nails");
    assert!(suggestions.contains(&"Ghosts V: Together".to_string()) && suggestions.contains(&"Apart".to_string()));
    let mut lowered: Vec<String> = suggestions.iter().map(|name| name.to_lowercase()).collect();
    lowered.dedup();
    assert_eq!(lowered.len(), suggestions.len());
    assert_eq!(server.requests_to("search3")[0].param("songCount"), Some("5"));
}

#[test]
fn album_has_its_tracks_with_native_ids() {
    let server = plain_server();
    let detail = provider_for(&server.url).album(ALBUM_ID).unwrap();
    assert_eq!(detail.album.id, ALBUM_ID);
    assert_eq!(detail.album.title, "Love (All I Was Able To Say)");
    assert_eq!(detail.album.artist, "Back On Earth");
    assert_eq!(detail.album.year, Some(2010));
    assert_eq!(detail.tracks.len(), 2);
    let first = &detail.tracks[0];
    assert_eq!(first.id, SONG_ID);
    assert_eq!(first.title, "Love");
    assert_eq!(first.album.as_deref(), Some("Love (All I Was Able To Say)"));
    assert_eq!(first.album_id.as_deref(), Some(ALBUM_ID));
    assert_eq!(first.duration, Some(Duration::from_secs(189)));
    assert_eq!(first.isrc, None);
    let format = first.format.as_ref().unwrap();
    assert_eq!(format.codec, Codec::Mp3);
    assert_eq!(format.bitrate_kbps, Some(188));
    assert_eq!(format.sample_rate, Some(44_100));
    assert_eq!(format.bit_depth, None);
    assert_eq!(format.quality(), Quality::Normal);
}

#[test]
fn artist_has_albums_and_degrades_when_there_are_no_top_songs() {
    let server = plain_server();
    let detail = provider_for(&server.url).artist("04HrSORpypcLGNUdQp37gn").unwrap();
    assert_eq!(detail.artist.name, "Back On Earth");
    assert_eq!(detail.albums.len(), 2);
    assert!(detail.top_songs.is_empty());
    // Navidrome announces topSongsByArtistId, so the id is used.
    assert_eq!(server.requests_to("getTopSongs")[0].param("id"), Some("04HrSORpypcLGNUdQp37gn"));
}

#[test]
fn a_top_songs_failure_does_not_break_the_artist_page() {
    let server = FakeServer::navidrome(|request| {
        (request.endpoint() == "getTopSongs").then(|| Response::status(500))
    });
    assert!(provider_for(&server.url).artist("a").unwrap().top_songs.is_empty());
}

#[test]
fn a_missing_item_is_not_found() {
    let server = FakeServer::navidrome(|request| {
        (request.endpoint() == "getAlbum").then(|| {
            Response::json(r#"{"subsonic-response":{"status":"failed","version":"1.16.1","error":{"code":70,"message":"Album not found"}}}"#)
        })
    });
    assert_eq!(provider_for(&server.url).album("nope").unwrap_err(), ProviderError::NotFound);
}

#[test]
fn playlists_and_their_tracks() {
    let server = plain_server();
    let provider = provider_for(&server.url);
    let lists = provider.library_playlists().unwrap();
    assert_eq!(lists.len(), 3);
    assert_eq!(lists[0].id, "70cJRT96Gk57fkgGBIKZ7s");
    assert_eq!(lists[0].title, "2026-11-25");
    assert_eq!(lists[0].author.as_deref(), Some("demo"));
    assert!(lists[0].thumbnail.is_some() && lists[2].thumbnail.is_none());

    let tracks = provider.playlist("1R0c15sOvVcQw6CpJ0Uzlq").unwrap();
    assert_eq!(tracks.len(), 1);
    assert_eq!(tracks[0].title, "1/2 player game");
}

#[test]
fn liked_songs_are_the_starred_ones() {
    let server = plain_server();
    let liked = provider_for(&server.url).liked_songs().unwrap();
    assert_eq!(liked.len(), 2);
    assert!(liked.iter().all(|track| !track.id.is_empty() && !track.title.is_empty()));
}

#[test]
fn library_lists_artists_and_albums() {
    let server = plain_server();
    let provider = provider_for(&server.url);
    let artists = provider.library_artists().unwrap();
    assert_eq!(artists.len(), 3);
    assert_eq!(artists[0].name, "2 Mello");
    let albums = provider.library_albums().unwrap();
    assert_eq!(albums.len(), 2);
    let request = &server.requests_to("getAlbumList2")[0];
    assert_eq!(request.param("type"), Some("alphabeticalByName"));
    assert_eq!(request.param("offset"), Some("0"));
    // A short page is the last one.
    assert_eq!(server.requests_to("getAlbumList2").len(), 1);
}

#[test]
fn home_has_shelves_in_order_and_skips_the_empty_ones() {
    let server = FakeServer::navidrome(|request| {
        (request.endpoint() == "getAlbumList2" && request.param("type") == Some("recent")).then(|| {
            Response::json(r#"{"subsonic-response":{"status":"ok","version":"1.16.1","albumList2":{}}}"#)
        })
    });
    let shelves = provider_for(&server.url).home().unwrap();
    let titles: Vec<&str> = shelves.iter().map(|shelf| shelf.title.as_str()).collect();
    assert_eq!(titles, ["Agregados recientemente", "Tus más escuchados", "Tus canciones favoritas", "Para descubrir"]);
    assert!(matches!(shelves[0].cards[0], Card::Album(_)));
    assert!(matches!(shelves[2].cards[0], Card::Song(_)));
    let kinds: Vec<String> = server
        .requests_to("getAlbumList2")
        .iter()
        .map(|request| request.param("type").unwrap().to_string())
        .collect();
    for kind in ["newest", "recent", "frequent", "random"] {
        assert!(kinds.iter().any(|known| known == kind), "{kind} in {kinds:?}");
    }
}

#[test]
fn home_survives_one_failing_shelf_but_not_a_rejected_login() {
    let server = FakeServer::navidrome(|request| {
        (request.endpoint() == "getStarred2").then(|| Response::status(500))
    });
    assert_eq!(provider_for(&server.url).home().unwrap().len(), 4);

    let all_down = FakeServer::start(|_| Response::status(503));
    assert!(matches!(provider_for(&all_down.url).home().unwrap_err(), ProviderError::Unavailable(_)));

    let wrong = plain_server();
    let config = SubsonicConfig::new(&wrong.url, USERNAME, Auth::Password("mala".into()));
    let provider = SubsonicProvider::new("casa", "x", config).unwrap();
    assert_eq!(provider.home().unwrap_err(), ProviderError::SignedOut);
}

// ------------------------------------------------------------------ write

#[test]
fn liking_and_playlist_edits_hit_the_right_endpoints() {
    let server = plain_server();
    let provider = provider_for(&server.url);
    provider.set_liked("s1", true).unwrap();
    provider.set_liked("s1", false).unwrap();
    provider.add_to_playlist("p1", "s2").unwrap();
    let id = provider.create_playlist("Mi lista & más", "s3").unwrap();
    assert_eq!(id, "1R0c15sOvVcQw6CpJ0Uzlq");

    assert_eq!(server.requests_to("star")[0].param("id"), Some("s1"));
    assert_eq!(server.requests_to("unstar")[0].param("id"), Some("s1"));
    let update = &server.requests_to("updatePlaylist")[0];
    assert_eq!((update.param("playlistId"), update.param("songIdToAdd")), (Some("p1"), Some("s2")));
    let create = &server.requests_to("createPlaylist")[0];
    assert_eq!((create.param("name"), create.param("songId")), (Some("Mi lista & más"), Some("s3")));
}

#[test]
fn scrobble_is_an_explicit_call_and_stream_is_not_a_play() {
    let server = plain_server();
    let provider = provider_for(&server.url);
    provider.scrobble("s1").unwrap();
    let request = &server.requests_to("scrobble")[0];
    assert_eq!((request.param("id"), request.param("submission")), (Some("s1"), Some("true")));
}

// ------------------------------------------------------------------ lyrics

const SYNCED_LYRICS: &str = r#"{"subsonic-response":{"status":"ok","version":"1.16.1","openSubsonic":true,"lyricsList":{"structuredLyrics":[
 {"lang":"und","synced":false,"line":[{"value":"solo texto"}]},
 {"lang":"es","synced":true,"offset":0,"line":[{"start":1500,"value":"Hola"},{"start":65430,"value":"Adiós"}]}]}}}"#;

#[test]
fn empty_lyrics_are_not_found() {
    let server = plain_server();
    assert_eq!(provider_for(&server.url).lyrics_lrc(SONG_ID).unwrap_err(), ProviderError::NotFound);
    assert_eq!(server.requests_to("getLyricsBySongId")[0].param("id"), Some(SONG_ID));
}

#[test]
fn synced_lyrics_come_back_as_lrc() {
    let server = FakeServer::navidrome(|request| (request.endpoint() == "getLyricsBySongId").then(|| Response::json(SYNCED_LYRICS)));
    assert_eq!(provider_for(&server.url).lyrics_lrc(SONG_ID).unwrap(), "[00:01.50]Hola\n[01:05.43]Adiós\n");
}

#[test]
fn without_the_extension_lyrics_are_not_even_requested() {
    let server = FakeServer::navidrome(|request| {
        (request.endpoint() == "getOpenSubsonicExtensions").then(|| {
            Response::json(r#"{"subsonic-response":{"status":"ok","version":"1.16.1","openSubsonic":true,"openSubsonicExtensions":[]}}"#)
        })
    });
    let provider = provider_for(&server.url);
    assert!(provider.info().capabilities.lyrics, "claimed until the server says otherwise");
    assert_eq!(provider.lyrics_lrc(SONG_ID).unwrap_err(), ProviderError::NotFound);
    assert!(server.requests_to("getLyricsBySongId").is_empty());
    assert!(!provider.info().capabilities.lyrics);
}

// ------------------------------------------------------------------ info

#[test]
fn capabilities_are_honest() {
    let provider = provider_for("http://127.0.0.1:9");
    let info = provider.info();
    assert_eq!((info.id.as_str(), info.kind.as_str(), info.name.as_str()), ("casa", "subsonic", "Mi servidor"));
    let caps = info.capabilities;
    assert!(caps.catalog && caps.library && caps.stream && caps.write && caps.lyrics);
    assert!(!caps.isrc_lookup && !caps.radio && !caps.history);
    assert_eq!(provider.history().unwrap_err(), ProviderError::Unsupported);
    assert_eq!(provider.up_next("x").unwrap_err(), ProviderError::Unsupported);
    assert_eq!(provider.find_by_isrc("X").unwrap_err(), ProviderError::Unsupported);
}

#[test]
fn isrc_and_the_full_credit_come_from_the_song() {
    let song: crate::model::Song = serde_json::from_str(
        r#"{"id": 42, "title": "T", "artist": "Ana", "displayArtist": "Ana feat. Beto", "isrc": ["", "ESXYZ1234567", "OTRO"],
            "albumId": 7, "coverArt": "mf-42", "duration": 0, "suffix": "m4a", "bitDepth": 24, "samplingRate": 96000, "bitRate": 2000}"#,
    )
    .unwrap();
    let client = crate::client::Client::new(&password_config("http://127.0.0.1:1")).unwrap();
    let track = crate::convert::track(&client, &song);
    assert_eq!(track.id, "42");
    assert_eq!(track.artist, "Ana feat. Beto");
    assert_eq!(track.isrc.as_deref(), Some("ESXYZ1234567"));
    assert_eq!(track.album_id.as_deref(), Some("7"));
    assert_eq!(track.duration, None);
    let format = track.format.unwrap();
    assert_eq!(format.codec, Codec::Alac);
    assert_eq!(format.badge(), "ALAC 24/96");
    assert_eq!(format.bitrate_kbps, None);
}

#[test]
fn replay_gain_follows_the_configured_mode_with_fallbacks() {
    let song = |json: &str| serde_json::from_str::<crate::model::Song>(json).unwrap();
    let both = song(r#"{"replayGain":{"trackGain":-6.5,"albumGain":-3.25}}"#);
    assert_eq!(crate::convert::gain_db(&both, ReplayGainMode::Track), -6.5);
    assert_eq!(crate::convert::gain_db(&both, ReplayGainMode::Album), -3.25);
    let only_track = song(r#"{"replayGain":{"trackGain":-2}}"#);
    assert_eq!(crate::convert::gain_db(&only_track, ReplayGainMode::Album), -2.);
    assert_eq!(crate::convert::gain_db(&song(r#"{}"#), ReplayGainMode::Track), 0.);
}

#[test]
fn replay_gain_peak_is_the_one_of_the_kind_that_is_used() {
    let song = |json: &str| serde_json::from_str::<crate::model::Song>(json).unwrap();
    let both = song(r#"{"replayGain":{"trackGain":-6.5,"albumGain":-3.25,"trackPeak":0.98,"albumPeak":1.2}}"#);
    assert_eq!(crate::convert::peak(&both, ReplayGainMode::Track), Some(0.98));
    assert_eq!(crate::convert::peak(&both, ReplayGainMode::Album), Some(1.2));
    // The gain falls back to the album, and so does the peak.
    let only_album = song(r#"{"replayGain":{"albumGain":-3,"albumPeak":0.9,"trackPeak":0.5}}"#);
    assert_eq!(crate::convert::peak(&only_album, ReplayGainMode::Track), Some(0.9));
    // Nonsense or missing peaks are none.
    let bad = song(r#"{"replayGain":{"trackGain":-1,"trackPeak":0}}"#);
    assert_eq!(crate::convert::peak(&bad, ReplayGainMode::Track), None);
    assert_eq!(crate::convert::peak(&song(r#"{}"#), ReplayGainMode::Track), None);
}

// ------------------------------------------------------------------ stream

fn stream_handler(request: &Request) -> Option<Response> {
    (request.endpoint() == "stream").then(|| {
        Response::audio(206, b"\xFF")
            .header("Accept-Ranges", "bytes")
            .header("Content-Range", "bytes 0-0/4459520")
    })
}

#[test]
fn stream_asks_for_the_raw_file_and_checks_ranges() {
    let server = FakeServer::navidrome(stream_handler);
    let info = provider_for(&server.url).stream(SONG_ID, &StreamRequest::default()).unwrap();

    let url = info.url().unwrap();
    assert!(url.contains("/rest/stream.view?") && url.contains("&format=raw") && url.contains(&format!("&id={SONG_ID}")), "{url}");
    assert!(!url.contains("maxBitRate") && !url.contains(PASSWORD));
    assert_eq!(info.content_length(), Some(4_459_520));
    assert!(info.headers().is_empty());
    assert_eq!(info.expires_at, None);
    assert_eq!(info.mime.as_deref(), Some("audio/mpeg"));
    assert_eq!(info.bitrate, Some(188_000));
    assert_eq!(info.gain_db, 0.);
    assert_eq!(info.format.as_ref().unwrap().codec, Codec::Mp3);

    let probes = server.requests_to("stream");
    assert_eq!(probes.len(), 1);
    assert_eq!(probes[0].header("range"), Some("bytes=0-0"));
    assert_eq!(probes[0].param("format"), Some("raw"));
    // The probe is the only request that must not count as a play.
    assert!(server.requests_to("scrobble").is_empty());
}

#[test]
fn stream_refuses_a_server_that_cannot_seek() {
    let server = FakeServer::navidrome(|request| {
        (request.endpoint() == "stream").then(|| Response::audio(200, b"abcdef"))
    });
    let error = provider_for(&server.url).stream(SONG_ID, &StreamRequest::default()).unwrap_err();
    assert_eq!(
        error,
        ProviderError::Unavailable("el servidor no permite saltar en la canción; desactiva la transcodificación forzada".into())
    );
}

#[test]
fn stream_takes_a_200_that_declares_ranges_and_length() {
    let server = FakeServer::navidrome(|request| {
        (request.endpoint() == "stream").then(|| Response::audio(200, b"abcdef").header("Accept-Ranges", "bytes"))
    });
    let info = provider_for(&server.url).stream(SONG_ID, &StreamRequest::default()).unwrap();
    assert_eq!(info.content_length(), Some(6));
}

#[test]
fn stream_falls_back_to_the_song_size_without_content_range() {
    let server = FakeServer::navidrome(|request| {
        (request.endpoint() == "stream").then(|| Response::audio(206, b"a").header("Accept-Ranges", "bytes"))
    });
    let info = provider_for(&server.url).stream(SONG_ID, &StreamRequest::default()).unwrap();
    assert_eq!(info.content_length(), Some(4_459_520));
}

#[test]
fn stream_errors_inside_a_200_are_mapped() {
    for (code, expected) in [(70, ProviderError::NotFound), (40, ProviderError::SignedOut)] {
        let body = format!(r#"{{"subsonic-response":{{"status":"failed","version":"1.16.1","error":{{"code":{code},"message":"x"}}}}}}"#);
        let server = FakeServer::navidrome(move |request| (request.endpoint() == "stream").then(|| Response::json(&body)));
        assert_eq!(provider_for(&server.url).stream(SONG_ID, &StreamRequest::default()).unwrap_err(), expected);
    }
    let gone = FakeServer::navidrome(|request| (request.endpoint() == "getSong").then(|| {
        Response::json(r#"{"subsonic-response":{"status":"failed","version":"1.16.1","error":{"code":70,"message":"x"}}}"#)
    }));
    assert_eq!(provider_for(&gone.url).stream("nope", &StreamRequest::default()).unwrap_err(), ProviderError::NotFound);
}

#[test]
fn stream_http_failures_are_mapped() {
    for (status, expected) in [(401, "signed_out"), (404, "not_found"), (503, "unavailable")] {
        let server = FakeServer::navidrome(move |request| (request.endpoint() == "stream").then(|| Response::status(status)));
        let error = provider_for(&server.url).stream(SONG_ID, &StreamRequest::default()).unwrap_err();
        match expected {
            "signed_out" => assert_eq!(error, ProviderError::SignedOut),
            "not_found" => assert_eq!(error, ProviderError::NotFound),
            _ => assert!(matches!(error, ProviderError::Unavailable(_)), "{error:?}"),
        }
    }
}

#[test]
fn the_quality_cap_only_matters_when_transcoding_is_allowed() {
    // Off by default: still the raw file, even when the player asks for the lowest quality.
    let server = FakeServer::navidrome(stream_handler);
    let info = provider_for(&server.url).stream(SONG_ID, &StreamRequest::new(Quality::Low)).unwrap();
    assert!(info.url().unwrap().contains("format=raw"));
    assert_eq!(info.content_length(), Some(4_459_520));

    // On: the song (188 kbps, tier Normal) is above the cap, so the server transcodes. No length,
    // no ranges, and no probe, because the probe would fail by design.
    let mut config = password_config(&server.url);
    config.allow_transcoding = true;
    let provider = SubsonicProvider::new("casa", "x", config).unwrap();
    let before = server.requests_to("stream").len();
    let info = provider.stream(SONG_ID, &StreamRequest::new(Quality::Low)).unwrap();
    let url = info.url().unwrap();
    assert!(url.contains("maxBitRate=96") && !url.contains("format=raw"), "{url}");
    assert_eq!(info.content_length(), None);
    assert_eq!(info.bitrate, Some(96_000));
    assert_eq!(server.requests_to("stream").len(), before);

    // At or above the song's own tier the raw file is kept.
    let info = provider.stream(SONG_ID, &StreamRequest::new(Quality::Normal)).unwrap();
    assert!(info.url().unwrap().contains("format=raw"));
}

#[test]
fn stream_applies_the_album_gain_when_configured() {
    let with_gain = |request: &Request| match request.endpoint() {
        "getSong" => Some(Response::json(
            r#"{"subsonic-response":{"status":"ok","version":"1.16.1","song":{"id":"s","title":"t","size":10,"suffix":"flac","contentType":"audio/flac","bitDepth":16,"samplingRate":44100,"bitRate":900,"replayGain":{"trackGain":-7.5,"albumGain":-4.0,"trackPeak":0.95,"albumPeak":1.1}}}}"#,
        )),
        _ => stream_handler(request),
    };
    let server = FakeServer::navidrome(with_gain);
    let track_mode = provider_for(&server.url).stream("s", &StreamRequest::default()).unwrap();
    assert_eq!(track_mode.gain_db, -7.5);
    assert_eq!(track_mode.peak, Some(0.95));
    let format = track_mode.format.unwrap();
    assert_eq!((format.codec, format.bit_depth, format.sample_rate, format.bitrate_kbps), (Codec::Flac, Some(16), Some(44_100), None));

    let mut config = password_config(&server.url);
    config.replay_gain = ReplayGainMode::Album;
    let album_mode = SubsonicProvider::new("casa", "x", config).unwrap().stream("s", &StreamRequest::default()).unwrap();
    assert_eq!(album_mode.gain_db, -4.0);
    assert_eq!(album_mode.peak, Some(1.1));

    // The mode can change on a provider that is already in use.
    let live = provider_for(&server.url);
    live.set_replay_gain(ReplayGainMode::Album);
    assert_eq!(live.stream("s", &StreamRequest::default()).unwrap().gain_db, -4.0);
    live.set_replay_gain(ReplayGainMode::Track);
    assert_eq!(live.stream("s", &StreamRequest::default()).unwrap().gain_db, -7.5);
}
