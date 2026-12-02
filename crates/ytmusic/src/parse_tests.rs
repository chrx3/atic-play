//! Parser tests against small, real captures of the live endpoints (`tests/fixtures`).

use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::Item;

use super::*;

fn fixture(name: &str) -> Value {
    let raw = match name {
        "search" => include_str!("../tests/fixtures/search.json"),
        "home" => include_str!("../tests/fixtures/home.json"),
        "album" => include_str!("../tests/fixtures/album.json"),
        "artist" => include_str!("../tests/fixtures/artist.json"),
        "playlist" => include_str!("../tests/fixtures/playlist.json"),
        "next" => include_str!("../tests/fixtures/next.json"),
        "player" => include_str!("../tests/fixtures/player.json"),
        "suggestions" => include_str!("../tests/fixtures/suggestions.json"),
        "account" => include_str!("../tests/fixtures/account.json"),
        "library_songs" => include_str!("../tests/fixtures/library_songs.json"),
        "library_songs_next" => include_str!("../tests/fixtures/library_songs_next.json"),
        "library_playlists" => include_str!("../tests/fixtures/library_playlists.json"),
        "library_albums" => include_str!("../tests/fixtures/library_albums.json"),
        "library_artists" => include_str!("../tests/fixtures/library_artists.json"),
        "history" => include_str!("../tests/fixtures/history.json"),
        "library_signed_out" => include_str!("../tests/fixtures/library_signed_out.json"),
        "library_empty" => include_str!("../tests/fixtures/library_empty.json"),
        "playlist_long_page1" => include_str!("../tests/fixtures/playlist_long_page1.json"),
        "playlist_long_page2" => include_str!("../tests/fixtures/playlist_long_page2.json"),
        "playlist_long_page3" => include_str!("../tests/fixtures/playlist_long_page3.json"),
        "album_live" => include_str!("../tests/fixtures/album_live.json"),
        "playlist_related_only" => {
            include_str!("../tests/fixtures/playlist_related_only.json")
        }
        other => panic!("unknown fixture {other}"),
    };
    serde_json::from_str(raw).expect("fixture is valid JSON")
}

// --- helpers --------------------------------------------------------------------------------

#[test]
fn duration_text_is_read_as_seconds() {
    assert_eq!(parse_duration("4:36"), Some(Duration::from_secs(276)));
    assert_eq!(parse_duration("1:02:03"), Some(Duration::from_secs(3723)));
    assert_eq!(parse_duration("0:07"), Some(Duration::from_secs(7)));
    assert_eq!(parse_duration(" 2:54 "), Some(Duration::from_secs(174)));
    assert_eq!(parse_duration("90:00"), Some(Duration::from_secs(5400)));
    assert_eq!(parse_duration("123:45"), Some(Duration::from_secs(7425)));
    assert_eq!(parse_duration("1921"), None);
    assert_eq!(parse_duration("3:99"), None);
    assert_eq!(parse_duration("1:02:99"), None);
    assert_eq!(parse_duration("1:99:00"), None);
    assert_eq!(parse_duration("Daft Punk"), None);
    assert_eq!(parse_duration(""), None);
}

#[test]
fn query_parameters_are_read_without_a_url_crate() {
    let url = "https://rr1---sn-x.googlevideo.com/videoplayback?expire=1&clen=5983881&itag=140";
    assert_eq!(query_param(url, "clen"), Some("5983881"));
    assert_eq!(query_param(url, "itag"), Some("140"));
    assert_eq!(query_param(url, "nope"), None);
    assert_eq!(
        query_param("https://example.com/videoplayback", "clen"),
        None
    );
}

#[test]
fn artists_are_split_out_of_a_plain_byline() {
    let runs = vec![Run {
        text: "Daft Punk, Pharrell Williams y Nile Rodgers".to_string(),
        nav: None,
    }];
    let names: Vec<String> = artists_from_text(&runs)
        .into_iter()
        .map(|a| a.name)
        .collect();
    assert_eq!(names, ["Daft Punk", "Pharrell Williams", "Nile Rodgers"]);
}

#[test]
fn a_leading_type_marker_is_not_an_artist() {
    let runs = vec![
        Run {
            text: "Canción".to_string(),
            nav: None,
        },
        Run {
            text: " • ".to_string(),
            nav: None,
        },
        Run {
            text: "Daft Punk".to_string(),
            nav: None,
        },
        Run {
            text: " • ".to_string(),
            nav: None,
        },
        Run {
            text: "2:54".to_string(),
            nav: None,
        },
    ];
    let names: Vec<String> = artists_from_text(&runs)
        .into_iter()
        .map(|a| a.name)
        .collect();
    assert_eq!(names, ["Daft Punk"]);
}

// --- search ---------------------------------------------------------------------------------

#[test]
fn search_returns_songs_albums_artists_and_playlists() {
    let results = search_results(&fixture("search"));

    assert_eq!(
        results.songs.len(),
        3,
        "two songs from the card and one from the list"
    );
    assert_eq!(results.albums.len(), 1);
    assert_eq!(
        results.artists.len(),
        2,
        "the card artist and the list artist"
    );
    assert_eq!(results.playlists.len(), 1);

    let teachers = &results.songs[0];
    assert_eq!(teachers.video_id, "tuoSS5o4CSI");
    assert_eq!(teachers.title, "Teachers");
    assert_eq!(teachers.duration, Some(Duration::from_secs(174)));
    assert_eq!(teachers.thumbnails.len(), 2);
    assert_eq!(teachers.thumbnails[0].width, 60);
    assert!(teachers.thumbnails[1].width > teachers.thumbnails[0].width);
    assert!(teachers.artists.is_empty(), "the card song has no byline");

    let one_more_time = results
        .songs
        .iter()
        .find(|song| song.video_id == "wU26xVT_vBU")
        .expect("the list song is there");
    assert_eq!(one_more_time.artists.len(), 1);
    assert_eq!(one_more_time.artists[0].name, "Daft Punk");
    assert_eq!(
        one_more_time.artists[0].id.as_deref(),
        Some("UCRr1xG_2WIDs18a6cIiCxeA")
    );

    let album = &results.albums[0];
    assert_eq!(album.browse_id, "MPREb_K8qWMWVqXGi");
    assert_eq!(album.title, "Random Access Memories");
    assert_eq!(album.year, Some(2013));
    assert_eq!(album.artists.len(), 1);
    assert_eq!(album.artists[0].name, "Daft Punk");
    assert_eq!(album.thumbnails.len(), 4);

    let artist = &results.artists[0];
    assert_eq!(artist.browse_id, "UCRr1xG_2WIDs18a6cIiCxeA");
    assert_eq!(artist.name, "Daft Punk");

    let playlist = &results.playlists[0];
    assert_eq!(playlist.id, "PLGfGJFH5ltY8", "the VL prefix is stripped");
    assert_eq!(playlist.title, "daft punk");
    assert_eq!(playlist.author.as_deref(), Some("Rośliniarz"));
}

#[test]
fn suggestions_keep_their_order() {
    let suggestions = suggestions(&fixture("suggestions"));
    assert_eq!(suggestions.len(), 3);
    assert_eq!(suggestions[0], "daft punk");
}

// --- home -----------------------------------------------------------------------------------

#[test]
fn home_returns_titled_shelves_with_items() {
    let shelves = home_shelves(&fixture("home"));
    assert_eq!(shelves.len(), 2);
    assert_eq!(shelves[0].title, "Melodías alegres");
    assert_eq!(shelves[0].items.len(), 3);
    assert_eq!(shelves[1].title, "Sube el volumen");

    match &shelves[0].items[0] {
        Item::Playlist(playlist) => {
            assert_eq!(playlist.title, "Pop Alegre de Hoy");
            assert_eq!(playlist.id, "RDCLAK5uy_la_vISXt1T4mKZhhaYKuLiig6JC21JvqY");
            assert_eq!(playlist.thumbnails.len(), 2);
        }
        other => panic!("expected a playlist, got {other:?}"),
    }
}

// --- album ----------------------------------------------------------------------------------

#[test]
fn album_page_reads_header_and_tracks() {
    let page = album_page(&fixture("album"), "MPREb_K8qWMWVqXGi").expect("album parses");

    assert_eq!(page.album.title, "Random Access Memories");
    assert_eq!(page.album.browse_id, "MPREb_K8qWMWVqXGi");
    assert_eq!(page.album.year, Some(2013));
    assert_eq!(page.album.artists.len(), 1);
    assert_eq!(page.album.artists[0].name, "Daft Punk");
    assert_eq!(
        page.album.artists[0].id.as_deref(),
        Some("UCRr1xG_2WIDs18a6cIiCxeA")
    );
    assert_eq!(page.album.thumbnails.len(), 4);

    assert_eq!(page.tracks.len(), 4, "the related carousel is not a track");
    let first = &page.tracks[0];
    assert_eq!(first.video_id, "IluRBvnYMoY");
    assert_eq!(first.title, "Give Life Back to Music");
    assert_eq!(first.duration, Some(Duration::from_secs(276)));
    assert_eq!(first.artists[0].name, "Daft Punk");
    assert_eq!(
        first.artists[0].id.as_deref(),
        Some("UCRr1xG_2WIDs18a6cIiCxeA")
    );
    assert!(!first.explicit);
}

// --- artist ---------------------------------------------------------------------------------

#[test]
fn artist_page_reads_header_top_songs_and_albums() {
    let page = artist_page(&fixture("artist"), "UCRr1xG_2WIDs18a6cIiCxeA").expect("artist parses");

    assert_eq!(page.artist.name, "Daft Punk");
    assert_eq!(page.artist.browse_id, "UCRr1xG_2WIDs18a6cIiCxeA");
    assert_eq!(page.artist.thumbnails.len(), 3);

    assert_eq!(page.top_songs.len(), 3);
    let song = &page.top_songs[0];
    assert_eq!(song.title, "Instant Crush (feat. Julian Casablancas)");
    assert_eq!(song.video_id, "khnokW3Mw24");
    assert_eq!(song.artists.len(), 2);
    assert_eq!(song.artists[1].name, "Julian Casablancas");
    assert_eq!(
        song.album.as_ref().map(|album| album.id.as_str()),
        Some("MPREb_K8qWMWVqXGi")
    );

    assert_eq!(page.albums.len(), 2);
    let album = &page.albums[0];
    assert_eq!(album.title, "GLBTM (Studio Outtakes)");
    assert_eq!(album.browse_id, "MPREb_X1DQ1j0PPrX");
    assert_eq!(album.year, Some(2023));
    assert!(
        album.artists.is_empty(),
        "the subtitle only has 'Single • 2023'"
    );
}

// --- playlist -------------------------------------------------------------------------------

#[test]
fn playlist_page_returns_its_tracks() {
    let songs: Vec<Song> = playlist_tracks(&fixture("playlist"))
        .into_iter()
        .map(|track| track.song)
        .collect();
    assert_eq!(songs.len(), 3);
    assert_eq!(songs[0].title, "Instant Crush (feat. Julian Casablancas)");
    assert_eq!(songs[0].duration, Some(Duration::from_secs(338)));
    assert_eq!(songs[0].artists.len(), 2);
    assert_eq!(songs[0].artists[0].name, "Daft Punk");
    assert_eq!(
        songs[0].album.as_ref().map(|album| album.title.as_str()),
        Some("Random Access Memories")
    );
    assert_eq!(songs[2].title, "Voyager");
}

fn playlist_item(video_id: &str, title: &str, set_video_id: Option<&str>) -> Value {
    let mut item = json!({
        "flexColumns": [{
            "musicResponsiveListItemFlexColumnRenderer": {
                "text": { "runs": [{
                    "text": title,
                    "navigationEndpoint": { "watchEndpoint": { "videoId": video_id } }
                }] }
            }
        }],
        "playlistItemData": { "videoId": video_id }
    });
    if let Some(set_video_id) = set_video_id {
        item["playlistItemData"]["playlistSetVideoId"] = json!(set_video_id);
    }
    json!({ "musicResponsiveListItemRenderer": item })
}

fn playlist_page(items: Vec<Value>) -> Value {
    json!({ "contents": { "musicPlaylistShelfRenderer": { "contents": items } } })
}

#[test]
fn playlist_tracks_without_slot_ids_have_none() {
    let tracks = playlist_tracks(&fixture("playlist"));
    assert_eq!(tracks.len(), 3);
    assert!(tracks.iter().all(|track| track.set_video_id.is_none()));
}

#[test]
fn playlist_tracks_carry_the_slot_id_of_their_entry() {
    let tracks = playlist_tracks(&fixture("playlist_long_page3"));
    assert!(!tracks.is_empty());
    for track in &tracks {
        let slot = track.set_video_id.as_deref().expect("a slot id");
        assert!(!slot.is_empty());
        assert_ne!(slot, track.song.video_id);
    }
}

#[test]
fn a_video_listed_twice_keeps_both_entries() {
    let page = playlist_page(vec![
        playlist_item("aaaaaaaaaaa", "Same song", Some("SLOT1")),
        playlist_item("aaaaaaaaaaa", "Same song", Some("SLOT2")),
        playlist_item("bbbbbbbbbbb", "Other", Some("SLOT3")),
    ]);
    let tracks = playlist_tracks(&page);
    let slots: Vec<_> = tracks
        .iter()
        .map(|track| track.set_video_id.as_deref())
        .collect();
    assert_eq!(slots, [Some("SLOT1"), Some("SLOT2"), Some("SLOT3")]);
}

#[test]
fn entries_without_slot_ids_are_deduplicated_by_video() {
    let page = playlist_page(vec![
        playlist_item("aaaaaaaaaaa", "Same song", None),
        playlist_item("aaaaaaaaaaa", "Same song", None),
    ]);
    assert_eq!(playlist_tracks(&page).len(), 1);
}

#[test]
fn a_video_id_from_a_menu_is_not_the_song_of_the_row() {
    // The only `videoId` in the subtree belongs to a preview/menu action: it must not be
    // attributed to the row itself.
    let item = json!({
        "flexColumns": [
            { "musicResponsiveListItemFlexColumnRenderer": {
                "text": { "runs": [{ "text": "Song Without An Id" }] }
            } },
            { "musicResponsiveListItemFlexColumnRenderer": {
                "text": { "runs": [{ "text": "Some Artist" }] }
            } }
        ],
        "menu": { "menuRenderer": { "items": [
            { "menuNavigationItemRenderer": {
                "navigationEndpoint": { "watchEndpoint": { "videoId": "menuvideo00" } }
            } }
        ] } }
    });
    assert!(song_from_list_item(&item).is_none());

    let queue = json!({
        "title": { "runs": [{ "text": "Queued Song" }] },
        "menu": { "menuRenderer": { "items": [
            { "menuNavigationItemRenderer": {
                "navigationEndpoint": { "watchEndpoint": { "videoId": "menuvideo00" } }
            } }
        ] } }
    });
    assert!(song_from_queue_item(&queue).is_none());
}

#[test]
fn a_continuation_answer_without_a_shelf_still_yields_its_songs() {
    let answer = json!({ "onResponseReceivedActions": [{
        "appendContinuationItemsAction": { "continuationItems": [
            playlist_item("aaaaaaaaaaa", "One", Some("S1")),
            playlist_item("bbbbbbbbbbb", "Two", Some("S2")),
        ] }
    }] });
    let tracks = playlist_tracks(&answer);
    assert_eq!(tracks.len(), 2);
    assert_eq!(tracks[1].set_video_id.as_deref(), Some("S2"));
}

#[test]
fn playlist_continuation_reads_the_shelf_token() {
    let first = playlist_continuation(&fixture("playlist_long_page1"));
    let second = playlist_continuation(&fixture("playlist_long_page2"));
    assert!(first.is_some());
    assert!(second.is_some());
    assert_ne!(first, second);
    assert_eq!(playlist_continuation(&fixture("playlist_long_page3")), None);
}

#[test]
fn playlist_continuation_ignores_the_related_sections_token() {
    let page = fixture("playlist_related_only");
    // The generic reader would pick that token up; the playlist reader must not.
    assert!(continuation(&page).is_some());
    assert_eq!(playlist_continuation(&page), None);
    // Nor are the related carousels read as tracks.
    assert_eq!(playlist_tracks(&page).len(), 3);
}

#[test]
fn playlist_continuation_understands_the_older_shape() {
    let answer = json!({ "continuationContents": { "musicPlaylistShelfContinuation": {
        "contents": [],
        "continuations": [{ "nextContinuationData": { "continuation": "OLD-TOKEN" } }]
    } } });
    assert_eq!(playlist_continuation(&answer).as_deref(), Some("OLD-TOKEN"));
}

#[test]
fn playlist_header_of_a_user_playlist_has_author_and_count() {
    let header = playlist_header(&fixture("playlist_long_page1")).expect("a header");
    assert!(!header.title.is_empty());
    assert_eq!(header.author.as_deref(), Some("Quill Lyrics"));
    assert_eq!(header.track_count, Some(205));
    assert!(!header.thumbnails.is_empty());
}

#[test]
fn playlist_header_does_not_mistake_the_year_for_the_author() {
    let header = playlist_header(&fixture("playlist")).expect("a header");
    assert_eq!(header.title, "daft punk");
    assert_eq!(header.author, None);
    assert_eq!(header.track_count, None);
}

#[test]
fn a_page_without_a_header_has_no_playlist_header() {
    assert_eq!(playlist_header(&json!({})), None);
}

fn runs_of(texts: &[&str]) -> Vec<Run> {
    texts
        .iter()
        .map(|text| Run {
            text: text.to_string(),
            nav: None,
        })
        .collect()
}

#[test]
fn track_counts_are_read_from_the_header_runs() {
    let count = |texts: &[&str]| track_count_from_runs(&runs_of(texts));
    assert_eq!(
        count(&["893\u{a0}K visualizaciones", " • ", "205 pistas"]),
        Some(205)
    );
    assert_eq!(count(&["1 canción", " • ", "3 minutos"]), Some(1));
    assert_eq!(count(&["12 tracks"]), Some(12));
    assert_eq!(count(&["1.234 pistas"]), Some(1234));
    assert_eq!(count(&["1\u{a0}234 songs"]), Some(1234));
    // Unknown words, views and durations are not counts.
    assert_eq!(
        count(&["22\u{a0}M de visualizaciones", "5 horas y 56 minutos"]),
        None
    );
    assert_eq!(count(&["pistas"]), None);
    assert_eq!(count(&["10 melodías"]), None);
    assert_eq!(count(&[]), None);
}

#[test]
fn the_album_audio_playlist_is_found_in_the_album_header() {
    // The page also lists another album (OLAK5uy_nYL9…) that must not be picked.
    let page = fixture("album_live");
    assert_eq!(
        album_audio_playlist_id(&page).as_deref(),
        Some("OLAK5uy_kNhM2yaBTOVwrcZJepB1C9P3-n5_Sfy5c")
    );
    assert!(album_audio_playlist_id(&json!({})).is_none());
}

// --- queue ----------------------------------------------------------------------------------

#[test]
fn queue_keeps_the_order_and_reads_the_byline() {
    let songs = queue_songs(&fixture("next"));
    assert_eq!(songs.len(), 3);
    assert_eq!(songs[0].video_id, "4D7u5KF7SP8");
    assert_eq!(
        songs[0].title,
        "Get Lucky (feat. Pharrell Williams and Nile Rodgers)"
    );
    assert_eq!(songs[0].duration, Some(Duration::from_secs(370)));
    assert_eq!(songs[0].artists.len(), 3);
    assert_eq!(songs[0].artists[0].name, "Daft Punk");
    assert_eq!(
        songs[0].artists[0].id.as_deref(),
        Some("UCRr1xG_2WIDs18a6cIiCxeA")
    );
    assert_eq!(
        songs[0].album.as_ref().map(|album| album.title.as_str()),
        Some("Random Access Memories")
    );
    assert_eq!(songs[2].video_id, "dJqxQzxLbHM");
}

// --- stream ---------------------------------------------------------------------------------

#[test]
fn stream_picks_the_best_aac_track() {
    let stream =
        stream_from_player(&fixture("player"), "test-agent").expect("the player response plays");

    assert!(stream.url.starts_with("https://"));
    assert!(stream.url.contains("itag=140"));
    assert_eq!(stream.mime_type, r#"audio/mp4; codecs="mp4a.40.2""#);
    assert_eq!(stream.bitrate, 137_064);
    assert_eq!(stream.content_length, Some(5_983_881));
    assert_eq!(stream.duration, Some(Duration::from_secs(370)));
    let loudness = stream.loudness_db.expect("loudness is there");
    assert!((loudness - 3.1).abs() < 0.05, "got {loudness}");
    assert_eq!(
        stream.headers,
        [("User-Agent".to_string(), "test-agent".to_string())]
    );
    assert!(stream.expires_at > Instant::now());
}

#[test]
fn a_login_required_answer_is_not_playable() {
    let answer = json!({
        "playabilityStatus": {
            "status": "LOGIN_REQUIRED",
            "reason": "Sign in to confirm you are not a bot"
        }
    });
    let reason = stream_from_player(&answer, "test-agent").unwrap_err();
    assert_eq!(reason, "Sign in to confirm you are not a bot");
}

#[test]
fn a_ciphered_answer_is_not_playable() {
    let answer = json!({
        "playabilityStatus": {"status": "OK"},
        "streamingData": {
            "adaptiveFormats": [
                {"itag": 140, "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"", "bitrate": 1,
                 "signatureCipher": "s=abc&url=https%3A%2F%2Fexample.com"}
            ]
        }
    });
    let reason = stream_from_player(&answer, "test-agent").unwrap_err();
    assert!(reason.contains("ciphered"), "got: {reason}");
}

#[test]
fn opus_only_audio_is_rejected_for_now() {
    let answer = json!({
        "playabilityStatus": {"status": "OK"},
        "streamingData": {
            "adaptiveFormats": [
                {"itag": 251, "mimeType": "audio/webm; codecs=\"opus\"", "bitrate": 146460,
                 "url": "https://example.com/audio?itag=251"}
            ]
        }
    });
    let reason = stream_from_player(&answer, "test-agent").unwrap_err();
    assert!(reason.contains("AAC"), "got: {reason}");
}

#[test]
fn auto_dubbed_tracks_are_skipped() {
    let answer = json!({
        "playabilityStatus": {"status": "OK"},
        "streamingData": {
            "adaptiveFormats": [
                {"itag": 139, "mimeType": "audio/mp4; codecs=\"mp4a.40.5\"", "bitrate": 50_000,
                 "url": "https://example.com/audio?itag=139",
                 "audioTrack": {"audioIsDefault": false, "id": "es-US"}},
                {"itag": 140, "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"", "bitrate": 137_000,
                 "url": "https://example.com/audio?itag=140",
                 "audioTrack": {"audioIsDefault": true, "id": "en-US"}}
            ]
        }
    });
    let stream = stream_from_player(&answer, "test-agent").expect("the original plays");
    assert_eq!(stream.bitrate, 137_000);
}

#[test]
fn content_length_can_come_from_the_url() {
    let answer = json!({
        "playabilityStatus": {"status": "OK"},
        "streamingData": {
            "adaptiveFormats": [
                {"itag": 140, "mimeType": "audio/mp4", "bitrate": 137_000,
                 "url": "https://example.com/audio?clen=123456&itag=140"}
            ]
        }
    });
    let stream = stream_from_player(&answer, "test-agent").expect("the format plays");
    assert_eq!(stream.content_length, Some(123_456));
}

#[test]
fn an_absurd_expiry_is_capped_at_a_day() {
    let answer = json!({
        "playabilityStatus": {"status": "OK"},
        "streamingData": {
            "expiresInSeconds": 999_999_999u64,
            "adaptiveFormats": [
                {"itag": 140, "mimeType": "audio/mp4", "bitrate": 137_000,
                 "url": "https://example.com/audio?itag=140"}
            ]
        }
    });
    let stream = stream_from_player(&answer, "test-agent").expect("the format plays");
    let ttl = stream.expires_at.saturating_duration_since(Instant::now());
    assert!(ttl <= Duration::from_secs(24 * 60 * 60), "got {ttl:?}");
    assert!(ttl > Duration::from_secs(23 * 60 * 60), "got {ttl:?}");
}

// --- account and library ---------------------------------------------------------------------

#[test]
fn the_account_is_read_from_the_menu() {
    let account = account(&fixture("account")).expect("the menu has an account");

    assert_eq!(account.name, "Cuenta de Prueba");
    assert_eq!(account.handle.as_deref(), Some("@cuenta-de-prueba"));
    assert_eq!(account.photo.len(), 2);
    assert_eq!(account.photo[1].width, 176);
}

#[test]
fn a_signed_out_account_menu_has_no_account() {
    let root = json!({
        "actions": [
            { "openPopupAction": { "popup": { "multiPageMenuRenderer": { "sections": [] } } } }
        ]
    });
    assert!(account(&root).is_none());
}

#[test]
fn the_account_handle_falls_back_to_the_byline() {
    let root = json!({
        "actions": [
            {
                "openPopupAction": {
                    "popup": {
                        "multiPageMenuRenderer": {
                            "header": {
                                "activeAccountHeaderRenderer": {
                                    "accountName": { "simpleText": "Cuenta" },
                                    "accountByline": {
                                        "runs": [{ "text": "anon@example.com" }]
                                    }
                                }
                            }
                        }
                    }
                }
            }
        ]
    });

    let account = account(&root).expect("the account is there");
    assert_eq!(account.handle.as_deref(), Some("anon@example.com"));
    assert!(account.photo.is_empty());
}

#[test]
fn the_liked_songs_page_lists_songs_and_its_continuation() {
    let root = fixture("library_songs");
    let songs = songs_in_page(&root);

    assert_eq!(songs.len(), 2);
    assert_eq!(songs[0].video_id, "liked000001");
    assert_eq!(songs[0].title, "Canción de Prueba");
    assert_eq!(songs[0].artists[0].name, "Artista de Prueba");
    assert_eq!(
        songs[0].album.as_ref().map(|album| album.id.as_str()),
        Some("MPREb_testalbum0000001")
    );
    assert_eq!(songs[0].duration, Some(Duration::from_secs(201)));
    assert_eq!(
        continuation(&root).as_deref(),
        Some("ANON_LIKED_SONGS_PAGE_2")
    );
    assert!(!needs_sign_in(&root));
}

#[test]
fn a_continuation_page_lists_its_songs_and_the_next_token() {
    let root = fixture("library_songs_next");
    let songs = songs_in_page(&root);

    assert_eq!(songs.len(), 1);
    assert_eq!(songs[0].video_id, "liked000003");
    assert_eq!(songs[0].title, "Tercera Canción");
    assert_eq!(
        continuation(&root).as_deref(),
        Some("ANON_LIKED_SONGS_PAGE_3")
    );
}

#[test]
fn library_playlists_are_read_without_the_vl_prefix() {
    let root = fixture("library_playlists");
    let playlists = playlists_in_page(&root);

    assert_eq!(playlists.len(), 2);
    assert_eq!(playlists[0].id, "PLtest00000000000000000000001");
    assert_eq!(playlists[0].title, "Lista de Prueba");
    assert_eq!(playlists[0].author.as_deref(), Some("Tú"));
    assert_eq!(
        continuation(&root).as_deref(),
        Some("ANON_PLAYLISTS_PAGE_2")
    );
}

#[test]
fn library_albums_are_read_with_year_and_artist() {
    let albums = albums_in_page(&fixture("library_albums"));

    assert_eq!(albums.len(), 2);
    assert_eq!(albums[0].browse_id, "MPREb_testalbum0000001");
    assert_eq!(albums[0].title, "Álbum de Prueba");
    assert_eq!(albums[0].year, Some(2021));
    assert_eq!(albums[0].artists[0].name, "Artista de Prueba");
}

#[test]
fn library_artists_are_read() {
    let artists = artists_in_page(&fixture("library_artists"));

    assert_eq!(artists.len(), 2);
    assert_eq!(artists[0].browse_id, "UCartist0000000000000001");
    assert_eq!(artists[0].name, "Artista de Prueba");
    assert_eq!(artists[0].thumbnails.len(), 1);
}

#[test]
fn a_list_item_can_take_its_page_from_the_title_run() {
    let item = json!({
        "flexColumns": [
            {
                "musicResponsiveListItemFlexColumnRenderer": {
                    "text": {
                        "runs": [
                            {
                                "text": "Artista de Prueba",
                                "navigationEndpoint": {
                                    "browseEndpoint": {
                                        "browseId": "UCfromtitlerun",
                                        "browseEndpointContextSupportedConfigs": {
                                            "browseEndpointContextMusicConfig": {
                                                "pageType": "MUSIC_PAGE_TYPE_ARTIST"
                                            }
                                        }
                                    }
                                }
                            }
                        ]
                    }
                }
            },
            {
                "musicResponsiveListItemFlexColumnRenderer": {
                    "text": { "runs": [{ "text": "Artista" }] }
                }
            }
        ]
    });

    let artist = artist_from_list_item(&item).expect("the title run names the page");
    assert_eq!(artist.browse_id, "UCfromtitlerun");
    assert_eq!(artist.name, "Artista de Prueba");
}

#[test]
fn history_keeps_the_shelf_order() {
    let songs = songs_in_page(&fixture("history"));
    let ids: Vec<&str> = songs.iter().map(|song| song.video_id.as_str()).collect();

    assert_eq!(ids, ["history0001", "history0002"]);
    assert_eq!(songs[0].duration, Some(Duration::from_secs(185)));
}

#[test]
fn a_signed_out_library_page_asks_for_a_session() {
    let root = fixture("library_signed_out");

    assert!(needs_sign_in(&root));
    assert!(!has_library_shelf(&root));
    assert!(songs_in_page(&root).is_empty());
    assert!(page_items(&root).is_empty());
}

#[test]
fn an_empty_library_has_a_shelf_but_no_songs() {
    // Its chrome carries a stray sign-in button, so the raw scan fires: only the missing shelf
    // tells it apart from a signed-out page.
    let root = fixture("library_empty");

    assert!(needs_sign_in(&root));
    assert!(has_library_shelf(&root));
    assert!(songs_in_page(&root).is_empty());
}

#[test]
fn a_library_page_has_a_shelf_but_a_bare_answer_does_not() {
    assert!(has_library_shelf(&fixture("library_songs")));
    assert!(has_library_shelf(&fixture("library_playlists")));
    assert!(!has_library_shelf(&json!({})));
}

#[test]
fn an_answer_without_the_account_menu_is_not_a_signed_out_session() {
    assert!(has_account_menu(&fixture("account")));
    assert!(!has_account_menu(&json!({})));
    // A signed-out menu is still a menu, just without an account in it.
    let signed_out = json!({
        "actions": [
            { "openPopupAction": { "popup": { "multiPageMenuRenderer": { "sections": [] } } } }
        ]
    });
    assert!(has_account_menu(&signed_out));
    assert!(account(&signed_out).is_none());
}

#[test]
fn created_playlists_and_edit_statuses_are_read() {
    assert_eq!(
        created_playlist_id(&json!({ "playlistId": "VLPLanon" })).unwrap(),
        "PLanon"
    );
    assert_eq!(
        created_playlist_id(&json!({ "playlistId": "PLanon" })).unwrap(),
        "PLanon"
    );
    assert!(created_playlist_id(&json!({})).is_err());
    assert!(created_playlist_id(&json!({ "playlistId": "" })).is_err());

    assert!(playlist_edit_status(&json!({ "status": "STATUS_SUCCEEDED" })).is_ok());
    assert!(playlist_edit_status(&json!({})).is_ok());
    assert!(playlist_edit_status(&json!({ "status": "STATUS_FAILED" })).is_err());
}

#[test]
fn the_tracking_url_comes_from_the_player_response() {
    let answer = serde_json::json!({
        "playbackTracking": {
            "videostatsPlaybackUrl": { "baseUrl": "https://s.youtube.com/api/stats/playback?ns=yt&docid=abc" }
        }
    });
    assert_eq!(
        playback_tracking_url(&answer).as_deref(),
        Some("https://s.youtube.com/api/stats/playback?ns=yt&docid=abc")
    );
    assert_eq!(playback_tracking_url(&serde_json::json!({})), None);
    assert_eq!(
        playback_tracking_url(&serde_json::json!({"playbackTracking": {"videostatsPlaybackUrl": {"baseUrl": ""}}})),
        None
    );
}

#[test]
fn the_ping_only_goes_to_youtube_over_https() {
    assert!(is_youtube_https("https://s.youtube.com/api/stats/playback?ns=yt"));
    assert!(is_youtube_https("https://youtube.com/x"));
    assert!(!is_youtube_https("http://s.youtube.com/api"), "plain http would leak the cookies");
    assert!(!is_youtube_https("https://evil.example/s.youtube.com"));
    assert!(!is_youtube_https("https://notyoutube.com/x"));
    assert!(!is_youtube_https("https://s.youtube.com@evil.example/x"));
    assert!(!is_youtube_https("https://youtube.com.evil.example/x"));
    assert!(!is_youtube_https(""));
}

#[test]
fn the_ping_url_gets_the_web_players_parameters() {
    assert_eq!(
        playback_ping_url("https://s.youtube.com/api/stats/playback?ns=yt", "ABCDEFGHIJKLMNOP"),
        "https://s.youtube.com/api/stats/playback?ns=yt&cpn=ABCDEFGHIJKLMNOP&ver=2&c=WEB_REMIX"
    );
    assert_eq!(
        playback_ping_url("https://s.youtube.com/api/stats/playback", "ABCDEFGHIJKLMNOP"),
        "https://s.youtube.com/api/stats/playback?cpn=ABCDEFGHIJKLMNOP&ver=2&c=WEB_REMIX"
    );
}

#[test]
fn a_playback_nonce_is_sixteen_url_safe_characters_and_never_repeats() {
    let first = random_cpn();
    let second = random_cpn();
    assert_eq!(first.len(), 16);
    assert!(first.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
    assert_ne!(first, second);
}
