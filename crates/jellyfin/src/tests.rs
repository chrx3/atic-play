//! Tests of the provider against the local fake server and the fixtures (trimmed answers of
//! the public Jellyfin demo). The network test against the public demo is in
//! `tests/network.rs`.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use play_provider::{Card, Codec, Provider, ProviderError, ProviderStatus, StreamRequest};

use crate::client::percent_encode;
use crate::config::{Auth, JellyfinConfig};
use crate::provider::JellyfinProvider;
use crate::testutil::{API_KEY, FakeServer, PASSWORD, Request, Response, TOKEN, USERNAME, USER_ID, closed_port_url};

const SONG_ID: &str = "a794b7c125d436df8dc2d870ad7b7e1e";
const LYRIC_SONG_ID: &str = "84f8c616561f3d3d5c82ae6796be204b";
const ALBUM_ID: &str = "f21ea9ece4e6e26ec26ebfb81b82ad78";
const ARTIST_ID: &str = "9ebcc113abb3ee375dbf1d68c9576ed5";
const PLAYLIST_ID: &str = "d970eee82134b487f1df37d753fab1f9";

fn password_config(url: &str) -> JellyfinConfig {
    JellyfinConfig::new(url, USERNAME, Auth::Password(PASSWORD.into()))
}

fn provider_for(url: &str) -> JellyfinProvider {
    JellyfinProvider::new("casa", "Mi servidor", password_config(url)).unwrap()
}

fn plain_server() -> FakeServer {
    FakeServer::jellyfin(|_| None)
}

// ------------------------------------------------------------------ login and session

#[test]
fn connect_reports_what_the_server_is() {
    let server = plain_server();
    let info = provider_for(&server.url).connect().unwrap();
    assert_eq!(info.name, "Stable Demo");
    assert_eq!(info.version.as_deref(), Some("12.4.0"));
}

#[test]
fn login_sends_the_user_and_password_as_json() {
    let server = plain_server();
    provider_for(&server.url).connect().unwrap();

    let logins: Vec<Request> = server.requests().into_iter().filter(|request| request.path == "/Users/AuthenticateByName").collect();
    assert_eq!(logins.len(), 1);
    let login = &logins[0];
    assert_eq!(login.method, "POST");
    // The client name travels in the header; the token is not there yet.
    assert!(login.header("authorization").is_none_or(|value| !value.contains("Token=")));
    let body = String::from_utf8_lossy(&login.body).to_string();
    assert!(body.contains(USERNAME) && body.contains(PASSWORD), "{body}");
}

#[test]
fn requests_carry_the_token_and_reuse_it() {
    let server = plain_server();
    let provider = provider_for(&server.url);
    provider.connect().unwrap();
    provider.search("thunder").unwrap();
    provider.liked_songs().unwrap();

    for request in server.requests() {
        if request.path == "/Users/AuthenticateByName" || request.path == "/System/Info/Public" {
            continue;
        }
        assert_eq!(request.token().as_deref(), Some(TOKEN), "{}", request.path);
    }
    let logins = server.requests().into_iter().filter(|request| request.path == "/Users/AuthenticateByName").count();
    assert_eq!(logins, 1);
}

#[test]
fn api_key_skips_the_login_call() {
    let server = plain_server();
    let config = JellyfinConfig::new(&server.url, USERNAME, Auth::ApiKey(API_KEY.into()));
    let provider = JellyfinProvider::new("casa", "Mi servidor", config).unwrap();
    let info = provider.connect().unwrap();
    assert_eq!(info.name, "Stable Demo");

    assert!(server.requests().iter().all(|request| request.path != "/Users/AuthenticateByName"));
    let me = &server.requests_to("/Users/Me")[0];
    assert_eq!(me.token().as_deref(), Some(API_KEY));
}

#[test]
fn a_wrong_password_is_signed_out_and_rejected() {
    let server = plain_server();
    let config = JellyfinConfig::new(&server.url, USERNAME, Auth::Password("otra-clave".into()));
    let provider = JellyfinProvider::new("casa", "Mi servidor", config).unwrap();
    assert_eq!(provider.search("x").unwrap_err(), ProviderError::SignedOut);
    assert_eq!(provider.connect().unwrap_err(), ProviderError::SignedOut);
    assert_eq!(provider.status(), ProviderStatus::Rejected);
}

#[test]
fn an_expired_token_logs_in_again_once() {
    let expired = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&expired);
    let server = FakeServer::jellyfin(move |request| {
        if request.path == format!("/Items/{ARTIST_ID}") && counter.fetch_add(1, Ordering::SeqCst) == 0 {
            return Some(Response::status(401));
        }
        None
    });
    let detail = provider_for(&server.url).artist(ARTIST_ID).unwrap();
    assert_eq!(detail.artist.name, "Binaerpilot");
    // The first login plus the single retry.
    let logins = server.requests().into_iter().filter(|request| request.path == "/Users/AuthenticateByName").count();
    assert_eq!(logins, 2);
}

#[test]
fn a_token_the_retry_cannot_fix_is_signed_out() {
    let server = FakeServer::jellyfin(|request| {
        (request.path == "/Items" || request.path.starts_with("/Items/")).then(|| Response::status(401))
    });
    assert_eq!(provider_for(&server.url).album(ALBUM_ID).unwrap_err(), ProviderError::SignedOut);
    // The first login plus one retry per failed call (the header and the tracks race).
    let logins = server.requests().into_iter().filter(|request| request.path == "/Users/AuthenticateByName").count();
    assert!(logins >= 2, "{logins}");
}

#[test]
fn status_is_connected_and_reuses_a_recent_check() {
    let server = plain_server();
    let provider = provider_for(&server.url);
    assert_eq!(provider.status(), ProviderStatus::Connected);
    assert_eq!(provider.status(), ProviderStatus::Connected);
    assert_eq!(server.requests_to("/Users/Me").len(), 1);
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
fn a_server_that_is_not_jellyfin_is_reported_as_unavailable() {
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
fn bad_instance_ids_and_addresses_are_refused_up_front() {
    assert!(JellyfinProvider::new("Casa Mía", "x", password_config("http://h")).is_err());
    assert!(JellyfinProvider::new("casa", "x", password_config("")).is_err());
    assert!(JellyfinProvider::new("casa", "x", password_config("ftp://h")).is_err());
}

// ------------------------------------------------------------------ secrets

#[test]
fn debug_output_never_has_the_secrets() {
    let server = FakeServer::jellyfin(stream_handler);
    for (auth, secret) in [(Auth::Password(PASSWORD.into()), PASSWORD), (Auth::ApiKey(API_KEY.into()), API_KEY)] {
        let config = JellyfinConfig::new(&server.url, USERNAME, auth.clone());
        let provider = JellyfinProvider::new("casa", "Mi servidor", config.clone()).unwrap();
        provider.connect().unwrap();
        let info = provider.stream(SONG_ID, &StreamRequest::default()).unwrap();
        let text = format!("{config:?} {:?} {provider:?} {info:?} {:?}", config.auth, info.location);
        assert!(!text.contains(secret), "{text}");
        assert!(!text.contains(TOKEN), "{text}");
        // The signed stream url is hidden by `StreamInfo` itself.
        assert!(!text.contains("stream?"), "{text}");
    }
}

#[test]
fn error_messages_never_carry_secrets() {
    let server = plain_server();
    let provider = provider_for(&server.url);
    // A missing song answers NotFound with a fixed text.
    let error = provider.stream("no-existe", &StreamRequest::default()).unwrap_err();
    assert_eq!(error, ProviderError::NotFound);
    // A dead server answers Network without the address or the secret.
    let bad = provider_for(&closed_port_url()).search("x").unwrap_err();
    let text = format!("{bad} {bad:?}");
    assert!(!text.contains(PASSWORD), "{text}");
    assert!(!text.contains("127.0.0.1"), "{text}");
}

// ------------------------------------------------------------------ catalog

#[test]
fn search_maps_songs_and_the_other_types() {
    let server = plain_server();
    let found = provider_for(&server.url).search("  thunder ").unwrap();
    assert_eq!(found.songs.len(), 1);
    assert_eq!(found.songs[0].title, "Thunderdays");
    assert_eq!(found.songs[0].id, "933e3a903b3ea327b4acfbeb46445b92");
    assert_eq!(found.songs[0].artist, "Binaerpilot");

    let kinds: Vec<String> =
        server.requests_to("/Items").iter().map(|request| request.param("includeItemTypes").unwrap().to_string()).collect();
    for kind in ["Audio", "MusicAlbum", "MusicArtist", "Playlist"] {
        assert!(kinds.iter().any(|known| known == kind), "{kind} in {kinds:?}");
    }
    for request in server.requests_to("/Items") {
        assert_eq!(request.param("searchTerm"), Some("thunder"));
    }
    let thumbnail = found.songs[0].thumbnail.as_deref().unwrap();
    assert!(thumbnail.contains("/Items/920673748d7c8a4aa03144614f1f947f/Images/Primary"), "{thumbnail}");
    assert!(thumbnail.contains("maxWidth=300"), "{thumbnail}");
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
    let suggestions = provider_for(&server.url).search_suggestions("thunder").unwrap();
    assert_eq!(suggestions, ["Binaerpilot"]);
    let mut lowered: Vec<String> = suggestions.iter().map(|name| name.to_lowercase()).collect();
    lowered.dedup();
    assert_eq!(lowered.len(), suggestions.len());
}

#[test]
fn album_has_its_tracks_with_native_ids() {
    let server = plain_server();
    let detail = provider_for(&server.url).album(ALBUM_ID).unwrap();
    assert_eq!(detail.album.id, ALBUM_ID);
    assert_eq!(detail.album.title, "You Can't Stop Da Funk");
    assert_eq!(detail.album.year, Some(2006));
    assert_eq!(detail.tracks.len(), 1);
    let first = &detail.tracks[0];
    assert_eq!(first.id, SONG_ID);
    assert_eq!(first.title, "Bend");
    assert_eq!(first.artist, "Binaerpilot");
    assert_eq!(first.album.as_deref(), Some("You Can't Stop Da Funk"));
    assert_eq!(first.album_id.as_deref(), Some(ALBUM_ID));
    assert_eq!(first.duration, Some(Duration::from_millis(267_546)));
    let format = first.format.as_ref().unwrap();
    assert_eq!(format.codec, Codec::Mp3);
    assert_eq!(format.bitrate_kbps, Some(192));
    assert_eq!(format.sample_rate, Some(44_100));
    assert_eq!(format.bit_depth, None);
    assert!(server.requests_to("/Items").iter().any(|request| request.param("parentId") == Some(ALBUM_ID)));
}

#[test]
fn album_tracks_come_back_in_disc_order() {
    let server = FakeServer::jellyfin(|request| {
        if request.path == "/Items" && request.param("parentId") == Some("album-orden") {
            return Some(Response::json(
                r#"{"Items":[
                    {"Id":"s2","Name":"B","Type":"Audio","IndexNumber":2,"Artists":["Ana"]},
                    {"Id":"s1","Name":"A","Type":"Audio","IndexNumber":1,"Artists":["Ana"]},
                    {"Id":"s3","Name":"C","Type":"Audio","ParentIndexNumber":2,"IndexNumber":1,"Artists":["Ana"]}
                ],"TotalRecordCount":3}"#,
            ));
        }
        None
    });
    let tracks = provider_for(&server.url).album_tracks("TOKEN", "album-orden").unwrap();
    assert_eq!(tracks.iter().map(|track| track.id.as_str()).collect::<Vec<_>>(), ["s1", "s2", "s3"]);
}

#[test]
fn a_non_album_id_is_not_an_album() {
    let server = plain_server();
    assert_eq!(provider_for(&server.url).album(ARTIST_ID).unwrap_err(), ProviderError::NotFound);
    assert_eq!(provider_for(&server.url).album("no-existe").unwrap_err(), ProviderError::NotFound);
}

#[test]
fn artist_has_albums_and_top_songs() {
    let server = plain_server();
    let detail = provider_for(&server.url).artist(ARTIST_ID).unwrap();
    assert_eq!(detail.artist.name, "Binaerpilot");
    assert!(!detail.albums.is_empty());
    assert!(detail.albums.iter().any(|album| album.id == ALBUM_ID));
    assert!(!detail.top_songs.is_empty());
    assert!(detail.top_songs.iter().any(|song| song.id == SONG_ID));
    // The top songs come from the play count, most played first.
    let top = server
        .requests_to("/Items")
        .into_iter()
        .find(|request| request.param("sortBy") == Some("PlayCount"))
        .expect("a top songs request");
    assert_eq!(top.param("artistIds"), Some(ARTIST_ID));
}

#[test]
fn a_top_songs_failure_does_not_break_the_artist_page() {
    let server = FakeServer::jellyfin(|request| {
        (request.param("sortBy") == Some("PlayCount")).then(|| Response::status(500))
    });
    let detail = provider_for(&server.url).artist(ARTIST_ID).unwrap();
    assert!(detail.top_songs.is_empty());
    assert!(!detail.albums.is_empty());
}

#[test]
fn playlists_and_their_tracks() {
    let server = plain_server();
    let provider = provider_for(&server.url);
    let lists = provider.library_playlists().unwrap();
    assert_eq!(lists.len(), 2);
    assert_eq!(lists[0].id, PLAYLIST_ID);
    assert_eq!(lists[0].title, "Binaerpilot");

    let tracks = provider.playlist(PLAYLIST_ID).unwrap();
    assert_eq!(tracks.len(), 4);
    assert_eq!(tracks[0].title, "Thunderdays");
    assert!(server.requests_to("/Playlists/d970eee82134b487f1df37d753fab1f9/Items")[0].param("userId").is_some());
}

#[test]
fn liked_songs_are_the_favorite_ones() {
    let server = plain_server();
    let liked = provider_for(&server.url).liked_songs().unwrap();
    assert_eq!(liked.len(), 5);
    assert!(liked.iter().all(|track| !track.id.is_empty() && !track.title.is_empty()));
    assert_eq!(server.requests_to("/Items")[0].param("isFavorite"), Some("true"));
}

#[test]
fn library_lists_artists_and_albums_with_paging() {
    let server = plain_server();
    let provider = provider_for(&server.url);
    let artists = provider.library_artists().unwrap();
    assert_eq!(artists.len(), 3);
    assert_eq!(artists[0].name, "Binaerpilot");
    let albums = provider.library_albums().unwrap();
    assert_eq!(albums.len(), 4);
    // Short pages stop the listing: a single request each.
    assert_eq!(server.requests_to("/Items").len(), 2);
}

#[test]
fn library_pages_until_a_short_page() {
    let server = FakeServer::jellyfin(|request| {
        if request.path == "/Items" && request.param("includeItemTypes") == Some("MusicArtist") {
            let start: usize = request.param("startIndex").and_then(|value| value.parse().ok()).unwrap_or(0);
            if start == 0 {
                let items: Vec<String> =
                    (0..200).map(|index| format!(r#"{{"Id":"a{index:03}","Name":"Artista {index:03}","Type":"MusicArtist"}}"#)).collect();
                return Some(Response::json(&format!(r#"{{"Items":[{}],"TotalRecordCount":250}}"#, items.join(","))));
            }
            return Some(Response::json(r#"{"Items":[],"TotalRecordCount":250}"#));
        }
        None
    });
    let artists = provider_for(&server.url).library_artists().unwrap();
    assert_eq!(artists.len(), 200);
    assert_eq!(artists[0].id, "a000");
    let requests = server.requests_to("/Items");
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].param("startIndex"), Some("0"));
    assert_eq!(requests[1].param("startIndex"), Some("200"));
}

#[test]
fn home_has_shelves_in_order_and_skips_the_empty_ones() {
    let server = plain_server();
    let shelves = provider_for(&server.url).home().unwrap();
    let titles: Vec<&str> = shelves.iter().map(|shelf| shelf.title.as_str()).collect();
    assert_eq!(titles, ["Agregados recientemente", "Escuchados hace poco", "Tus canciones favoritas", "Para descubrir"]);
    assert!(matches!(shelves[0].cards[0], Card::Album(_)));
    assert!(matches!(shelves[1].cards[0], Card::Song(_)));
}

#[test]
fn home_survives_one_failing_shelf_but_not_a_rejected_login() {
    let server = FakeServer::jellyfin(|request| {
        (request.param("sortBy") == Some("Random")).then(|| Response::status(500))
    });
    assert_eq!(provider_for(&server.url).home().unwrap().len(), 3);

    let all_down = FakeServer::start(|_| Response::status(503));
    assert!(matches!(provider_for(&all_down.url).home().unwrap_err(), ProviderError::Unavailable(_)));

    let wrong = plain_server();
    let config = JellyfinConfig::new(&wrong.url, USERNAME, Auth::Password("mala".into()));
    let provider = JellyfinProvider::new("casa", "x", config).unwrap();
    assert_eq!(provider.home().unwrap_err(), ProviderError::SignedOut);
}

#[test]
fn history_is_the_recently_played() {
    let server = plain_server();
    let history = provider_for(&server.url).history().unwrap();
    assert_eq!(history.len(), 5);
    assert_eq!(history[0].id, SONG_ID);
    let request = &server.requests_to("/Items")[0];
    assert_eq!(request.param("filters"), Some("IsPlayed"));
    assert_eq!(request.param("sortBy"), Some("DatePlayed"));
    assert_eq!(request.param("sortOrder"), Some("Descending"));
}

#[test]
fn up_next_starts_with_the_song_and_adds_the_similar_ones() {
    let server = plain_server();
    let next = provider_for(&server.url).up_next(SONG_ID).unwrap();
    assert_eq!(next[0].id, SONG_ID);
    assert_eq!(next.len(), 3);
    assert_eq!(next[1].title, "Thunderdays");
    let mut ids: Vec<&str> = next.iter().map(|track| track.id.as_str()).collect();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), next.len());
}

#[test]
fn up_next_of_something_without_similar_is_not_found() {
    let server = plain_server();
    assert_eq!(provider_for(&server.url).up_next(ALBUM_ID).unwrap_err(), ProviderError::NotFound);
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
    assert_eq!(id, PLAYLIST_ID);

    let liked: Vec<Request> = server.requests_to("/UserFavoriteItems/s1");
    assert_eq!(liked.len(), 2);
    assert_eq!(liked[0].method, "POST");
    assert_eq!(liked[1].method, "DELETE");
    assert!(liked.iter().all(|request| request.param("userId") == Some(USER_ID)));
    let update = &server.requests_to("/Playlists/p1/Items")[0];
    assert_eq!(update.method, "POST");
    assert_eq!(update.param("ids"), Some("s2"));
    let create = server.requests().into_iter().find(|request| request.path == "/Playlists").unwrap();
    assert_eq!(create.param("name"), Some("Mi lista & más"));
    assert_eq!(create.param("ids"), Some("s3"));
    assert_eq!(create.param("mediaType"), Some("Audio"));
}

#[test]
fn playback_reports_hit_the_session_endpoints() {
    let server = plain_server();
    let provider = provider_for(&server.url);
    provider.report_playing("s1").unwrap();
    provider.report_progress("s1", Duration::from_secs(83), false).unwrap();
    provider.report_stopped("s1", Duration::from_secs(200)).unwrap();

    let body_of = |path: &str| {
        let request = &server.requests_to(path)[0];
        assert_eq!(request.method, "POST");
        String::from_utf8_lossy(&request.body).to_string()
    };
    let playing = body_of("/Sessions/Playing");
    assert!(playing.contains("s1") && playing.contains("DirectPlay"), "{playing}");
    let progress = body_of("/Sessions/Playing/Progress");
    assert!(progress.contains("83000") && progress.contains("IsPaused"), "{progress}");
    let stopped = body_of("/Sessions/Playing/Stopped");
    assert!(stopped.contains("200000"), "{stopped}");
}

#[test]
fn account_names_the_signed_in_user() {
    let server = plain_server();
    let account = provider_for(&server.url).account().unwrap();
    assert_eq!(account.name, "demo");
}

// ------------------------------------------------------------------ lyrics

#[test]
fn synced_lyrics_come_back_as_lrc() {
    let server = plain_server();
    let lrc = provider_for(&server.url).lyrics_lrc(LYRIC_SONG_ID).unwrap();
    assert!(lrc.contains("[01:23.00]Silent a coiled demon\n"), "{lrc}");
    assert!(lrc.starts_with("[00:00.00](Instrumental)\n"), "{lrc}");
}

#[test]
fn songs_without_lyrics_do_not_even_ask_for_them() {
    let server = plain_server();
    assert_eq!(provider_for(&server.url).lyrics_lrc(SONG_ID).unwrap_err(), ProviderError::NotFound);
    assert!(server.requests().iter().all(|request| !request.path.ends_with("/Lyrics")));
}

#[test]
fn an_old_server_without_the_lyrics_endpoint_loses_the_capability() {
    let server = FakeServer::jellyfin(|request| {
        request.path.ends_with("/Lyrics").then(|| Response::status(404))
    });
    let provider = provider_for(&server.url);
    assert!(provider.info().capabilities.lyrics, "claimed until the server says otherwise");
    assert_eq!(provider.lyrics_lrc(LYRIC_SONG_ID).unwrap_err(), ProviderError::NotFound);
    assert!(!provider.info().capabilities.lyrics);
}

// ------------------------------------------------------------------ info

#[test]
fn capabilities_are_honest() {
    let provider = provider_for("http://127.0.0.1:9");
    let info = provider.info();
    assert_eq!((info.id.as_str(), info.kind.as_str(), info.name.as_str()), ("casa", "jellyfin", "Mi servidor"));
    let caps = info.capabilities;
    assert!(caps.catalog && caps.library && caps.stream && caps.write && caps.lyrics && caps.history);
    // `Similar` answers one short list, not a radio that keeps going.
    assert!(!caps.radio && !caps.isrc_lookup);
    assert_eq!(provider.find_by_isrc("X").unwrap_err(), ProviderError::Unsupported);
}

#[test]
fn ids_with_weird_characters_travel_encoded() {
    let server = plain_server();
    let error = provider_for(&server.url).album("a/b c&?").unwrap_err();
    assert_eq!(error, ProviderError::NotFound);
    let item = server.requests().into_iter().find(|request| request.path.starts_with("/Items/")).expect("the item call");
    assert_eq!(item.path, "/Items/a%2Fb%20c%26%3F");
}

#[test]
fn percent_encoding_keeps_only_unreserved_characters() {
    assert_eq!(percent_encode("AZaz09-._~"), "AZaz09-._~");
    assert_eq!(percent_encode("a b&c=d/é"), "a%20b%26c%3Dd%2F%C3%A9");
}

#[test]
fn isrc_and_the_full_credit_come_from_the_song() {
    let song: crate::model::BaseItem = serde_json::from_str(
        r#"{"Id": "42", "Name": "T", "Artists": ["Ana"], "ArtistItems": [{"Name": "Ana feat. Beto", "Id": "7"}],
            "Album": "Disco", "AlbumId": "9", "ProviderIds": {"ISRC": "ESXYZ1234567"},
            "RunTimeTicks": 0, "NormalizationGain": -6.5,
            "MediaSources": [{"Container": "flac", "Size": 100, "Bitrate": 900000,
              "MediaStreams": [{"Type": "Audio", "Codec": "flac", "BitRate": 900000, "SampleRate": 96000, "BitDepth": 24}]}]}"#,
    )
    .unwrap();
    let client = crate::client::Client::new(&password_config("http://127.0.0.1:1")).unwrap();
    let token = "TOKEN";
    let track = crate::convert::track(&client, token, &song);
    assert_eq!(track.id, "42");
    assert_eq!(track.artist, "Ana feat. Beto");
    assert_eq!(track.isrc.as_deref(), Some("ESXYZ1234567"));
    assert_eq!(track.duration, None);
    assert_eq!(track.thumbnail.as_deref(), Some("http://127.0.0.1:1/Items/9/Images/Primary?maxWidth=300&api_key=TOKEN"));
    let format = track.format.unwrap();
    assert_eq!(format.codec, Codec::Flac);
    assert_eq!(format.badge(), "FLAC 24/96");
    assert_eq!(format.bitrate_kbps, None);
    assert_eq!(crate::convert::gain_db(&song), -6.5);
}

// ------------------------------------------------------------------ stream

fn stream_handler(request: &Request) -> Option<Response> {
    let segments = request.segments();
    (segments.len() == 3 && segments[0] == "Audio" && segments[2] == "stream").then(|| {
        Response::audio(206, b"\xFF").header("Accept-Ranges", "bytes").header("Content-Range", "bytes 0-0/6429605")
    })
}

#[test]
fn stream_asks_for_the_original_file_and_checks_ranges() {
    let server = FakeServer::jellyfin(stream_handler);
    let info = provider_for(&server.url).stream(SONG_ID, &StreamRequest::default()).unwrap();

    let url = info.url().unwrap();
    assert!(url.contains("/Audio/") && url.ends_with("/stream?static=true"), "{url}");
    assert!(!url.contains("TOKEN") && !url.contains("api_key"), "{url}");
    assert_eq!(info.content_length(), Some(6_429_605));
    assert_eq!(info.mime.as_deref(), Some("audio/mpeg"));
    assert_eq!(info.bitrate, Some(192_254));
    assert_eq!(info.expires_at, None);
    assert!((info.gain_db - -6.6f32).abs() < 0.001);
    assert_eq!(info.peak, None);
    assert_eq!(info.format.as_ref().unwrap().codec, Codec::Mp3);

    // The token travels in a header, never in the url.
    let headers = info.headers();
    assert_eq!(headers.len(), 1);
    assert_eq!(headers[0].0, "Authorization");
    assert!(headers[0].1.contains(TOKEN));

    let probes: Vec<Request> =
        server.requests().into_iter().filter(|request| request.path.ends_with("/stream")).collect();
    assert_eq!(probes.len(), 1);
    assert_eq!(probes[0].header("range"), Some("bytes=0-0"));
}

#[test]
fn stream_refuses_a_server_that_cannot_seek() {
    let server = FakeServer::jellyfin(|request| {
        let segments = request.segments();
        (segments.len() == 3 && segments[0] == "Audio" && segments[2] == "stream")
            .then(|| Response::audio(200, b"abcdef"))
    });
    let error = provider_for(&server.url).stream(SONG_ID, &StreamRequest::default()).unwrap_err();
    assert_eq!(error, ProviderError::Unavailable("el servidor no permite saltar en la canción…".into()));
}

#[test]
fn stream_takes_a_200_that_declares_ranges_and_length() {
    let server = FakeServer::jellyfin(|request| {
        let segments = request.segments();
        (segments.len() == 3 && segments[0] == "Audio" && segments[2] == "stream")
            .then(|| Response::audio(200, b"abcdef").header("Accept-Ranges", "bytes"))
    });
    let info = provider_for(&server.url).stream(SONG_ID, &StreamRequest::default()).unwrap();
    assert_eq!(info.content_length(), Some(6));
}

#[test]
fn stream_falls_back_to_the_song_size_without_content_range() {
    let server = FakeServer::jellyfin(|request| {
        let segments = request.segments();
        (segments.len() == 3 && segments[0] == "Audio" && segments[2] == "stream")
            .then(|| Response::audio(206, b"a").header("Accept-Ranges", "bytes"))
    });
    let info = provider_for(&server.url).stream(SONG_ID, &StreamRequest::default()).unwrap();
    assert_eq!(info.content_length(), Some(6_429_605));
}

#[test]
fn stream_http_failures_are_mapped() {
    for (status, expected) in [(401, "signed_out"), (404, "not_found"), (503, "unavailable")] {
        let server = FakeServer::jellyfin(move |request| {
            let segments = request.segments();
            (segments.len() == 3 && segments[0] == "Audio" && segments[2] == "stream").then(|| Response::status(status))
        });
        let error = provider_for(&server.url).stream(SONG_ID, &StreamRequest::default()).unwrap_err();
        match expected {
            "signed_out" => assert_eq!(error, ProviderError::SignedOut),
            "not_found" => assert_eq!(error, ProviderError::NotFound),
            _ => assert!(matches!(error, ProviderError::Unavailable(_)), "{error:?}"),
        }
    }
    assert_eq!(provider_for(&plain_server().url).stream("no-existe", &StreamRequest::default()).unwrap_err(), ProviderError::NotFound);
}

