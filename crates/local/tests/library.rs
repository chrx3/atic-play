//! Scans, incremental updates, the index and the catalog, through the public API.

mod common;

use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};

use common::{Song, TempDir, bump_mtime, copy_fixture, open, scan, write_song};
use play_local::{LocalConfig, LocalError, LocalLibrary, ScanPhase, file_uri, path_from_file_uri};
use play_provider::{Card, Provider, ProviderError, ProviderStatus};

fn songs_of(library: &LocalLibrary) -> Vec<String> {
    library.liked_songs().unwrap().into_iter().map(|t| t.title).collect()
}

#[test]
fn a_scan_reads_songs_and_groups_them_into_albums_and_artists() {
    let music = TempDir::new();
    let state = TempDir::new();
    let base = Song::new("").artist("Ana").album("Primero").year(2020);
    write_song(&music.join("Ana/Primero/01.wav"), &Song { title: Some("Uno".into()), ..base.clone() }.track(1));
    write_song(&music.join("Ana/Primero/02.wav"), &Song { title: Some("Dos".into()), ..base.clone() }.track(2));
    write_song(&music.join("Beto/Solo.wav"), &Song::new("Suelta").artist("Beto"));

    let library = open(music.path(), &state);
    assert_eq!(library.stats().tracks, 0, "nothing is read until the first scan");
    let report = scan(&library);
    assert_eq!((report.added, report.updated, report.unchanged, report.removed), (3, 0, 0, 0));
    assert!(report.failed.is_empty() && !report.cancelled && report.index_error.is_none());

    let stats = library.stats();
    assert_eq!((stats.tracks, stats.albums, stats.artists), (3, 1, 2));

    let albums = library.library_albums().unwrap();
    assert_eq!(albums.len(), 1);
    assert_eq!((albums[0].title.as_str(), albums[0].artist.as_str(), albums[0].year), ("Primero", "Ana", Some(2020)));
    let detail = library.album(&albums[0].id).unwrap();
    let titles: Vec<_> = detail.tracks.iter().map(|t| t.title.as_str()).collect();
    assert_eq!(titles, ["Uno", "Dos"], "album tracks follow the track number");
    assert_eq!(detail.tracks[0].album_id.as_deref(), Some(albums[0].id.as_str()));
    assert_eq!(detail.tracks[0].artist, "Ana");

    let artists = library.library_artists().unwrap();
    let names: Vec<_> = artists.iter().map(|a| a.name.as_str()).collect();
    assert_eq!(names, ["Ana", "Beto"]);
    let ana = library.artist(&artists[0].id).unwrap();
    assert_eq!(ana.albums.len(), 1);
    assert_eq!(ana.top_songs.len(), 2);
    let beto = library.artist(&artists[1].id).unwrap();
    assert!(beto.albums.is_empty(), "a song with no album makes no album");
    assert_eq!(beto.top_songs[0].title, "Suelta");
}

#[test]
fn songs_without_tags_use_the_file_name_and_an_unknown_artist() {
    let music = TempDir::new();
    let state = TempDir::new();
    write_song(&music.join("sin etiquetas.wav"), &Song::new("x").untitled());
    let library = open(music.path(), &state);
    scan(&library);
    let songs = library.liked_songs().unwrap();
    assert_eq!(songs.len(), 1);
    assert_eq!(songs[0].title, "sin etiquetas");
    assert_eq!(songs[0].artist, "Artista desconocido");
    assert_eq!(songs[0].album, None);
    assert!(library.library_artists().unwrap().is_empty());
}

#[test]
fn rescans_read_only_what_changed() {
    let music = TempDir::new();
    let state = TempDir::new();
    write_song(&music.join("a.wav"), &Song::new("Alfa").artist("X"));
    write_song(&music.join("b.wav"), &Song::new("Beta").artist("X"));
    let library = open(music.path(), &state);
    assert_eq!(scan(&library).added, 2);

    let report = scan(&library);
    assert_eq!((report.added, report.updated, report.unchanged, report.removed), (0, 0, 2, 0));

    // Add one, change one (different tags and size), delete one.
    write_song(&music.join("c.wav"), &Song::new("Gamma").artist("X"));
    write_song(&music.join("a.wav"), &Song::new("Alfa Remasterizada").artist("X"));
    bump_mtime(&music.join("a.wav"));
    fs::remove_file(music.join("b.wav")).unwrap();
    let report = scan(&library);
    assert_eq!((report.added, report.updated, report.unchanged, report.removed), (1, 1, 0, 1));
    assert_eq!(songs_of(&library), ["Alfa Remasterizada", "Gamma"]);
    assert!(library.search("beta").unwrap().songs.is_empty());
}

#[test]
fn the_index_makes_the_next_open_instant_and_the_next_scan_a_no_op() {
    let music = TempDir::new();
    let state = TempDir::new();
    write_song(&music.join("a.wav"), &Song::new("Alfa").artist("X").isrc("ES-ABC-21-00001"));
    let first = open(music.path(), &state);
    scan(&first);
    let id = first.liked_songs().unwrap()[0].id.clone();

    let second = open(music.path(), &state);
    assert!(!second.index_was_rebuilt());
    assert_eq!(second.stats().tracks, 1, "served from the index with no scan");
    assert_eq!(second.liked_songs().unwrap()[0].id, id, "ids are stable across opens");
    let report = scan(&second);
    assert_eq!((report.added, report.updated, report.unchanged), (0, 0, 1));
}

#[test]
fn a_corrupt_or_outdated_index_is_rebuilt_not_fatal() {
    let music = TempDir::new();
    let state = TempDir::new();
    write_song(&music.join("a.wav"), &Song::new("Alfa").artist("X"));
    let index = state.join("index.json");

    for broken in ["{ this is not json", "", "{\"version\": 999, \"entries\": []}", "{\"version\":1,\"entries\":[{\"path\":5}]}"] {
        fs::write(&index, broken).unwrap();
        let library = open(music.path(), &state);
        assert!(library.index_was_rebuilt(), "{broken:?}");
        assert_eq!(library.stats().tracks, 0);
        let report = scan(&library);
        assert_eq!(report.added, 1, "{broken:?}");
        // The rebuilt index is valid again.
        let again = open(music.path(), &state);
        assert!(!again.index_was_rebuilt(), "{broken:?}");
        assert_eq!(again.stats().tracks, 1);
    }
}

#[test]
fn unreadable_files_are_reported_and_do_not_stop_the_scan() {
    let music = TempDir::new();
    let state = TempDir::new();
    write_song(&music.join("bien.wav"), &Song::new("Bien").artist("X"));
    fs::write(music.join("basura.mp3"), b"not an mp3 at all").unwrap();
    fs::write(music.join("vacio.flac"), b"").unwrap();
    let library = open(music.path(), &state);
    let report = scan(&library);
    assert_eq!(report.added, 1);
    assert_eq!(report.failed.len(), 2);
    assert!(report.failed.iter().all(|f| !f.reason.is_empty()));
    assert_eq!(songs_of(&library), ["Bien"]);
}

#[test]
fn hidden_and_unsupported_files_are_ignored() {
    let music = TempDir::new();
    let state = TempDir::new();
    write_song(&music.join("visible.wav"), &Song::new("Visible"));
    write_song(&music.join(".oculta.wav"), &Song::new("Oculta"));
    write_song(&music.join(".carpeta/dentro.wav"), &Song::new("Dentro"));
    write_song(&music.join("._visible.wav"), &Song::new("Metadatos de macOS"));
    fs::write(music.join("notas.txt"), "hola").unwrap();
    fs::write(music.join("portada.jpg"), [0u8; 4]).unwrap();
    let library = open(music.path(), &state);
    let report = scan(&library);
    assert_eq!(songs_of(&library), ["Visible"]);
    assert!(report.failed.is_empty(), "ignored files are not failures: {:?}", report.failed);
}

#[test]
fn search_ignores_case_and_diacritics_in_both_directions() {
    let music = TempDir::new();
    let state = TempDir::new();
    write_song(&music.join("1.wav"), &Song::new("Canción de cuna").artist("Ñandú Ensemble").album("Álbum Uno"));
    write_song(&music.join("2.wav"), &Song::new("Cancion triste").artist("Otro").album("Sin tildes"));
    write_song(&music.join("3.wav"), &Song::new("Nada que ver").artist("Alguien"));
    let library = open(music.path(), &state);
    scan(&library);

    let titles = |query: &str| -> Vec<String> {
        library.search(query).unwrap().songs.into_iter().map(|t| t.title).collect()
    };
    assert_eq!(titles("cancion"), ["Canción de cuna", "Cancion triste"]);
    assert_eq!(titles("CANCIÓN"), ["Canción de cuna", "Cancion triste"]);
    assert_eq!(titles("nandu"), ["Canción de cuna"], "by artist");
    assert_eq!(titles("album uno"), ["Canción de cuna"], "by album, several words");
    assert_eq!(titles("cuna cancion"), ["Canción de cuna"], "words in any order");
    assert!(titles("zzz").is_empty());
    assert!(titles("   ").is_empty());

    let results = library.search("ÑANDU").unwrap();
    assert_eq!(results.artists.len(), 1);
    assert_eq!(results.artists[0].name, "Ñandú Ensemble");
    assert_eq!(results.albums.len(), 1, "the album of that artist matches by its artist");
    assert_eq!(results.albums[0].title, "Álbum Uno");
    // A title that starts with the query ranks first.
    write_song(&music.join("4.wav"), &Song::new("La cancion").artist("Z"));
    scan(&library);
    assert_eq!(titles("cancion")[..2], ["Canción de cuna", "Cancion triste"]);
}

#[test]
fn album_grouping_rules() {
    let music = TempDir::new();
    let state = TempDir::new();
    // Same album written with different case, accents and spacing is one album.
    write_song(&music.join("a/1.wav"), &Song::new("A1").artist("Ana").album("Álbum  Uno").year(2000).track(1));
    write_song(&music.join("a/2.wav"), &Song::new("A2").artist("Ana").album("album uno").year(2000).track(2));
    // A track with no year joins the album it belongs to.
    write_song(&music.join("a/3.wav"), &Song::new("A3").artist("Ana").album("Álbum Uno").track(3));
    // A reissue (same name, another year) is another album.
    write_song(&music.join("r/1.wav"), &Song::new("R1").artist("Ana").album("Álbum Uno").year(2015).track(1));
    // A compilation: several artists in one folder, no album artist tag.
    write_song(&music.join("c/1.wav"), &Song::new("C1").artist("Uno").album("Recopilación").track(1));
    write_song(&music.join("c/2.wav"), &Song::new("C2").artist("Dos").album("Recopilación").track(2));
    // With an album artist tag the artists stay with the album artist.
    write_song(&music.join("d/1.wav"), &Song::new("D1").artist("Invitado").album_artist("Jefe").album("Con invitados").track(1));
    write_song(&music.join("d/2.wav"), &Song::new("D2").artist("Jefe").album_artist("Jefe").album("Con invitados").track(2));
    // Multi-disc: disc first, then track.
    write_song(&music.join("m/1.wav"), &Song::new("Disco2 Pista1").artist("Eme").album("Doble").disc(2).track(1));
    write_song(&music.join("m/2.wav"), &Song::new("Disco1 Pista2").artist("Eme").album("Doble").disc(1).track(2));
    write_song(&music.join("m/3.wav"), &Song::new("Disco1 Pista1").artist("Eme").album("Doble").disc(1).track(1));
    let library = open(music.path(), &state);
    scan(&library);

    let albums = library.library_albums().unwrap();
    let find = |title: &str, year: Option<u32>| {
        albums.iter().find(|a| a.title == title && a.year == year).unwrap_or_else(|| panic!("{title} {year:?}"))
    };
    let original = find("Álbum  Uno", Some(2000));
    assert_eq!(library.album(&original.id).unwrap().tracks.len(), 3);
    let reissue = find("Álbum Uno", Some(2015));
    assert_eq!(library.album(&reissue.id).unwrap().tracks.len(), 1);
    assert_ne!(original.id, reissue.id);

    let compilation = find("Recopilación", None);
    assert_eq!(compilation.artist, "Varios artistas");
    assert_eq!(library.album(&compilation.id).unwrap().tracks.len(), 2);

    let guests = find("Con invitados", None);
    assert_eq!(guests.artist, "Jefe");
    assert_eq!(library.album(&guests.id).unwrap().tracks.len(), 2);

    let double = find("Doble", None);
    let titles: Vec<_> =
        library.album(&double.id).unwrap().tracks.into_iter().map(|t| t.title).collect();
    assert_eq!(titles, ["Disco1 Pista1", "Disco1 Pista2", "Disco2 Pista1"]);

    // The guest is an artist with the album that has their song; the boss has it too.
    let artists = library.library_artists().unwrap();
    let guest = artists.iter().find(|a| a.name == "Invitado").unwrap();
    assert_eq!(library.artist(&guest.id).unwrap().albums.len(), 1);
    assert_eq!(albums.len(), 5);
}

#[test]
fn ids_are_stable_and_change_only_when_a_file_moves() {
    let music = TempDir::new();
    let state = TempDir::new();
    write_song(&music.join("sub/a.wav"), &Song::new("Alfa").artist("X").album("Y"));
    let library = open(music.path(), &state);
    scan(&library);
    let before = library.liked_songs().unwrap()[0].clone();

    // Retagging keeps the track id.
    write_song(&music.join("sub/a.wav"), &Song::new("Alfa v2").artist("X").album("Y"));
    bump_mtime(&music.join("sub/a.wav"));
    scan(&library);
    let retagged = library.liked_songs().unwrap()[0].clone();
    assert_eq!(retagged.id, before.id);
    assert_eq!(retagged.title, "Alfa v2");

    // Moving it gives a new id and the old one stops resolving (documented limitation).
    fs::create_dir_all(music.join("otra")).unwrap();
    fs::rename(music.join("sub/a.wav"), music.join("otra/a.wav")).unwrap();
    let report = scan(&library);
    assert_eq!((report.added, report.removed), (1, 1));
    let moved = library.liked_songs().unwrap()[0].clone();
    assert_ne!(moved.id, before.id);
    assert_eq!(moved.album_id, before.album_id, "album ids come from the names, so they survive moves");
    assert!(matches!(
        library.stream(&before.id, &Default::default()),
        Err(ProviderError::NotFound)
    ));
}

#[test]
fn unknown_and_mismatched_ids_are_not_found() {
    let music = TempDir::new();
    let state = TempDir::new();
    write_song(&music.join("a.wav"), &Song::new("Alfa").artist("X").album("Y"));
    let library = open(music.path(), &state);
    scan(&library);
    let track = library.liked_songs().unwrap()[0].clone();
    assert_eq!(library.album("nope"), Err(ProviderError::NotFound));
    assert_eq!(library.artist(""), Err(ProviderError::NotFound));
    assert_eq!(library.playlist("pffffffffffffffffffffffffffffffff"), Err(ProviderError::NotFound));
    assert_eq!(library.album(&track.id), Err(ProviderError::NotFound), "a track id is not an album id");
    assert_eq!(library.lyrics_lrc("nope"), Err(ProviderError::NotFound));
    assert!(library.cover_bytes("nope").is_none());
}

#[test]
fn cancelling_keeps_the_library_consistent() {
    let music = TempDir::new();
    let state = TempDir::new();
    for n in 0..6 {
        write_song(&music.join(&format!("{n}.wav")), &Song::new(&format!("Canción {n}")).artist("X"));
    }
    let library = open(music.path(), &state);

    // Cancelled before it starts: nothing changes.
    let report = library.rescan(&AtomicBool::new(true), &mut |_| {}).unwrap();
    assert!(report.cancelled);
    assert_eq!(library.stats().tracks, 0);

    // Cancelled while the fourth file (index 3) is announced: that file is still read, then the
    // scan stops before the fifth.
    let cancel = AtomicBool::new(false);
    let mut seen = Vec::new();
    let report = library
        .rescan(&cancel, &mut |progress| {
            if progress.phase == ScanPhase::Reading {
                seen.push((progress.done, progress.total));
                if progress.done == 3 {
                    cancel.store(true, Ordering::Relaxed);
                }
            }
        })
        .unwrap();
    assert!(report.cancelled);
    assert_eq!(report.added, 4);
    assert_eq!(library.stats().tracks, 4);
    assert_eq!(seen, [(0, 6), (1, 6), (2, 6), (3, 6)]);

    // The next full scan finishes the job and re-reads nothing it already has.
    let report = scan(&library);
    assert_eq!((report.added, report.unchanged, report.cancelled), (2, 4, false));
    assert_eq!(library.stats().tracks, 6);
}

#[test]
fn only_one_scan_runs_at_a_time() {
    let music = TempDir::new();
    let state = TempDir::new();
    write_song(&music.join("a.wav"), &Song::new("Alfa"));
    let library = open(music.path(), &state);
    let mut nested = None;
    library
        .rescan(&AtomicBool::new(false), &mut |_| {
            nested = Some(library.rescan(&AtomicBool::new(false), &mut |_| {}));
        })
        .unwrap();
    assert!(matches!(nested, Some(Err(LocalError::ScanInProgress))));
    assert_eq!(LocalError::ScanInProgress.to_string(), "Ya hay un escaneo de la biblioteca en curso");
}

#[test]
fn a_root_that_cannot_be_read_keeps_its_songs_and_a_removed_root_drops_them() {
    let music = TempDir::new();
    let other = TempDir::new();
    let state = TempDir::new();
    write_song(&music.join("a.wav"), &Song::new("Alfa"));
    write_song(&other.join("b.wav"), &Song::new("Beta"));
    let library = LocalLibrary::open(LocalConfig::new(
        vec![music.path().to_path_buf(), other.path().to_path_buf()],
        state.join("index.json"),
    ));
    assert_eq!(scan(&library).added, 2);

    // The "drive" goes away.
    let parked = music.join("../parked-root");
    fs::rename(other.path(), &parked).unwrap();
    let report = scan(&library);
    assert_eq!(report.unreadable_roots, [other.path().to_path_buf()]);
    assert_eq!(report.removed, 0);
    assert_eq!(songs_of(&library), ["Alfa", "Beta"], "songs stay in the library");
    let beta = library.liked_songs().unwrap().into_iter().find(|t| t.title == "Beta").unwrap();
    assert!(matches!(library.stream(&beta.id, &Default::default()), Err(ProviderError::Unavailable(_))));

    // It comes back.
    fs::rename(&parked, other.path()).unwrap();
    let report = scan(&library);
    assert!(report.unreadable_roots.is_empty());
    assert_eq!((report.unchanged, report.removed), (2, 0));

    // The user removes a folder from the list.
    library.set_roots(vec![music.path().to_path_buf()]);
    assert_eq!(library.roots(), [music.path().to_path_buf()]);
    let report = scan(&library);
    assert_eq!(report.removed, 1);
    assert_eq!(songs_of(&library), ["Alfa"]);
}

#[test]
fn nested_roots_do_not_duplicate_songs() {
    let music = TempDir::new();
    let state = TempDir::new();
    write_song(&music.join("rock/a.wav"), &Song::new("Alfa"));
    let library = LocalLibrary::open(LocalConfig::new(
        vec![music.path().to_path_buf(), music.join("rock"), music.join("rock/")],
        state.join("index.json"),
    ));
    assert_eq!(scan(&library).added, 1);
    assert_eq!(library.stats().tracks, 1);
}

#[cfg(unix)]
#[test]
fn a_symlink_loop_does_not_hang_the_scan() {
    let music = TempDir::new();
    let state = TempDir::new();
    write_song(&music.join("a/a.wav"), &Song::new("Alfa"));
    std::os::unix::fs::symlink(music.path(), music.join("a/arriba")).unwrap();
    let library = open(music.path(), &state);
    scan(&library);
    assert_eq!(songs_of(&library), ["Alfa"]);
}

#[test]
fn home_has_recent_and_random_shelves() {
    let music = TempDir::new();
    let state = TempDir::new();
    let library = open(music.path(), &state);
    scan(&library);
    assert!(library.home().unwrap().is_empty(), "an empty library has no shelves");

    for n in 0..3 {
        write_song(&music.join(&format!("{n}.wav")), &Song::new(&format!("T{n}")).artist("X").album(&format!("Álbum {n}")));
    }
    scan(&library);
    let shelves = library.home().unwrap();
    let titles: Vec<_> = shelves.iter().map(|s| s.title.as_str()).collect();
    assert_eq!(titles, ["Añadido recientemente", "Álbumes al azar"]);
    assert!(shelves.iter().all(|s| s.cards.len() == 3 && s.cards.iter().all(|c| matches!(c, Card::Album(_)))));
}

#[test]
fn recently_added_goes_by_modification_time() {
    let music = TempDir::new();
    let state = TempDir::new();
    write_song(&music.join("viejo.wav"), &Song::new("Viejo").artist("X").album("Antiguo"));
    write_song(&music.join("nuevo.wav"), &Song::new("Nuevo").artist("X").album("Reciente"));
    let long_ago = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
    common::set_mtime(&music.join("viejo.wav"), long_ago);
    let library = open(music.path(), &state);
    scan(&library);
    let shelves = library.home().unwrap();
    let Card::Album(first) = &shelves[0].cards[0] else { panic!("album card") };
    assert_eq!(first.title, "Reciente");
}

#[test]
fn info_and_status() {
    let music = TempDir::new();
    let state = TempDir::new();
    let library = open(music.path(), &state);
    let info = library.info();
    assert_eq!((info.id.as_str(), info.kind.as_str(), info.name.as_str()), ("local", "local", "Biblioteca local"));
    let caps = info.capabilities;
    assert!(caps.catalog && caps.library && caps.stream && caps.lyrics && caps.isrc_lookup);
    assert!(!caps.write && !caps.radio && !caps.history);
    assert_eq!(library.status(), ProviderStatus::Connected);
    library.set_roots(Vec::new());
    assert_eq!(library.status(), ProviderStatus::Unavailable);
    assert!(play_provider::ids::is_valid_provider_id(&info.id));
    assert_eq!(library.up_next("x"), Err(ProviderError::Unsupported));
    assert_eq!(library.set_liked("x", true), Err(ProviderError::Unsupported));
}

#[test]
fn file_uris_for_covers_round_trip() {
    let path = std::path::Path::new("/música/Mi álbum/cover.jpg");
    assert_eq!(path_from_file_uri(&file_uri(path)).as_deref(), Some(path));
}

#[test]
fn flac_fixture_through_the_whole_pipeline() {
    let music = TempDir::new();
    let state = TempDir::new();
    copy_fixture("tagged.flac", &music.join("Ñandú/Álbum Uno/03 Canción.flac"));
    copy_fixture("untagged.flac", &music.join("sueltas/pista.flac"));
    let library = open(music.path(), &state);
    let report = scan(&library);
    assert_eq!(report.added, 2, "{report:?}");
    let song = library.find_by_isrc("es-abc-21-00001").unwrap().expect("found by ISRC");
    assert_eq!(song.title, "Canción de Prueba");
    assert_eq!(song.isrc.as_deref(), Some("ESABC2100001"));
    assert_eq!(song.duration.map(|d| d.as_millis()).map(|ms| ms.abs_diff(250) < 10), Some(true));
    assert_eq!(song.format.as_ref().map(|f| f.badge()).as_deref(), Some("FLAC 16/8"));
    assert!(library.find_by_isrc("ZZ-000-00-00000").unwrap().is_none());
    assert_eq!(library.library_albums().unwrap().len(), 1);
    assert_eq!(library.search("sueltas").unwrap().songs.len(), 0, "folder names are not searched");
    assert_eq!(library.search("pista").unwrap().songs.len(), 1, "an untagged song is found by file name");
}
