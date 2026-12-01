//! Streams, ReplayGain, lyrics, playlists and covers, through the `Provider` trait.

mod common;

use std::fs;
use std::path::Path;

use common::{Song, TempDir, copy_fixture, open, scan, write_pcm_wav, write_song};
use play_local::{GainMode, LocalConfig, LocalLibrary, file_uri, path_from_file_uri};
use play_provider::{Codec, Provider, ProviderError, Quality, StreamLocation, StreamRequest};

fn first_id(library: &LocalLibrary) -> String {
    library.liked_songs().unwrap()[0].id.clone()
}

fn id_of(library: &LocalLibrary, title: &str) -> String {
    library.liked_songs().unwrap().into_iter().find(|t| t.title == title).unwrap().id
}

fn library_with(music: &Path, state: &TempDir, gain_mode: GainMode) -> LocalLibrary {
    let mut config = LocalConfig::new(vec![music.to_path_buf()], state.join("index.json"));
    config.gain_mode = gain_mode;
    LocalLibrary::open(config)
}

// ------------------------------------------------------------------ stream

#[test]
fn stream_gives_the_file_its_real_format_and_track_gain() {
    let music = TempDir::new();
    let state = TempDir::new();
    let path = music.join("Álbum/03 Canción.flac");
    copy_fixture("tagged.flac", &path);
    let library = open(music.path(), &state);
    scan(&library);

    let info = library.stream(&first_id(&library), &StreamRequest::default()).unwrap();
    assert_eq!(info.location, StreamLocation::File(path));
    assert_eq!(info.gain_db, -6.5, "track gain by default");
    assert_eq!(info.mime.as_deref(), Some("audio/flac"));
    assert_eq!(info.expires_at, None);
    assert!(info.bitrate.is_some_and(|bps| bps > 0));
    let format = info.format.clone().expect("format");
    assert_eq!(format.codec, Codec::Flac);
    assert_eq!((format.sample_rate, format.bit_depth), (Some(8000), Some(16)));
    assert_eq!(format.quality(), Quality::Lossless);
    assert_eq!(info.url(), None);
}

#[test]
fn the_quality_limit_does_not_change_a_local_file() {
    let music = TempDir::new();
    let state = TempDir::new();
    copy_fixture("tagged.flac", &music.join("a.flac"));
    let library = open(music.path(), &state);
    scan(&library);
    let id = first_id(&library);
    let free = library.stream(&id, &StreamRequest::new(Quality::HiRes)).unwrap();
    let capped = library.stream(&id, &StreamRequest::new(Quality::Low)).unwrap();
    assert_eq!(free, capped);
}

#[test]
fn replaygain_mode_picks_track_album_or_nothing() {
    let music = TempDir::new();
    copy_fixture("tagged.flac", &music.join("rg.flac"));
    write_song(&music.join("only-album.wav"), &Song { gain_album: Some(-3.0), ..Song::new("Solo album") });
    write_song(&music.join("none.wav"), &Song::new("Sin ganancia"));
    write_song(&music.join("loud.wav"), &Song::new("Descontrolada").gain(120.0, 120.0));

    let gains = |mode: GainMode| -> Vec<(String, f32)> {
        let state = TempDir::new();
        let library = library_with(music.path(), &state, mode);
        scan(&library);
        let mut out: Vec<_> = library
            .liked_songs()
            .unwrap()
            .into_iter()
            .map(|t| (t.title, library.stream(&t.id, &StreamRequest::default()).unwrap().gain_db))
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    };
    let track = gains(GainMode::Track);
    assert_eq!(
        track,
        [
            ("Canción de Prueba".to_string(), -6.5),
            ("Descontrolada".to_string(), 30.0), // clamped
            ("Sin ganancia".to_string(), 0.0),
            ("Solo album".to_string(), -3.0), // falls back to the album gain
        ]
    );
    let album = gains(GainMode::Album);
    assert_eq!(album[0], ("Canción de Prueba".to_string(), -7.2));
    assert!(gains(GainMode::Off).iter().all(|(_, gain)| *gain == 0.0));
}

#[test]
fn replaygain_peak_follows_the_mode_and_the_mode_can_change_live() {
    let music = TempDir::new();
    let state = TempDir::new();
    copy_fixture("tagged.flac", &music.join("rg.flac"));
    write_song(&music.join("none.wav"), &Song::new("Sin ganancia"));
    let library = library_with(music.path(), &state, GainMode::Track);
    scan(&library);
    let tagged = id_of(&library, "Canción de Prueba");
    let plain = id_of(&library, "Sin ganancia");
    let stream = |id: &str| library.stream(id, &StreamRequest::default()).unwrap();
    assert_eq!(stream(&tagged).peak, Some(0.977));
    assert_eq!(stream(&plain).peak, None);

    library.set_gain_mode(GainMode::Album);
    let album = stream(&tagged);
    assert_eq!((album.gain_db, album.peak), (-7.2, Some(0.99)));

    library.set_gain_mode(GainMode::Off);
    let off = stream(&tagged);
    assert_eq!((off.gain_db, off.peak), (0.0, None));
}

#[test]
fn every_format_maps_to_the_provider_codec_and_a_mime() {
    let music = TempDir::new();
    let state = TempDir::new();
    let cases = [
        ("tagged.flac", Codec::Flac, "audio/flac"),
        ("tagged.mp3", Codec::Mp3, "audio/mpeg"),
        ("tagged.m4a", Codec::Alac, "audio/mp4"),
        ("tagged-aac.m4a", Codec::Aac, "audio/mp4"),
        ("tagged.ogg", Codec::Vorbis, "audio/ogg"),
        ("tagged.opus", Codec::Opus, "audio/ogg; codecs=opus"),
        ("tagged.wav", Codec::Wav, "audio/wav"),
        ("tagged.aiff", Codec::Aiff, "audio/aiff"),
    ];
    for (name, _, _) in &cases {
        copy_fixture(name, &music.join(name));
    }
    let library = open(music.path(), &state);
    let report = scan(&library);
    assert_eq!(report.added, cases.len(), "{report:?}");
    for (name, codec, mime) in cases {
        // Most files share the same tags, so find each one through its stream location.
        let found = library.liked_songs().unwrap().into_iter().find(|t| {
            let info = library.stream(&t.id, &StreamRequest::default()).unwrap();
            matches!(&info.location, StreamLocation::File(p) if p.file_name().is_some_and(|f| f == name))
        });
        let track = found.unwrap_or_else(|| panic!("{name} not in the library"));
        let info = library.stream(&track.id, &StreamRequest::default()).unwrap();
        assert_eq!(info.format.as_ref().unwrap().codec, codec, "{name}");
        assert_eq!(info.mime.as_deref(), Some(mime), "{name}");
        assert_eq!(track.format, info.format, "the track announces what stream gives: {name}");
    }
}

#[test]
fn hi_res_pcm_is_reported_as_such() {
    let music = TempDir::new();
    let state = TempDir::new();
    write_pcm_wav(&music.join("hires.wav"), 96_000, 24, 20);
    write_pcm_wav(&music.join("cd.wav"), 44_100, 16, 20);
    let library = open(music.path(), &state);
    scan(&library);
    let format_of = |title: &str| {
        let info = library.stream(&id_of(&library, title), &StreamRequest::default()).unwrap();
        info.format.unwrap()
    };
    let hi_res = format_of("hires");
    assert_eq!(hi_res.badge(), "WAV 24/96");
    assert_eq!(hi_res.quality(), Quality::HiRes);
    let cd = format_of("cd");
    assert_eq!(cd.badge(), "WAV 16/44.1");
    assert_eq!(cd.quality(), Quality::Lossless);
}

#[test]
fn lossy_formats_report_a_bitrate_and_no_bit_depth() {
    let music = TempDir::new();
    let state = TempDir::new();
    copy_fixture("cbr-noxing.mp3", &music.join("cbr.mp3"));
    let library = open(music.path(), &state);
    scan(&library);
    let info = library.stream(&id_of(&library, "cbr"), &StreamRequest::default()).unwrap();
    let format = info.format.unwrap();
    assert_eq!(format.codec, Codec::Mp3);
    assert_eq!(format.bit_depth, None);
    assert!(format.bitrate_kbps.is_some_and(|kbps| (28..=36).contains(&kbps)), "{format:?}");
    assert_eq!(format.quality(), Quality::Low);
}

#[test]
fn a_file_deleted_after_the_scan_is_not_found() {
    let music = TempDir::new();
    let state = TempDir::new();
    write_song(&music.join("a.wav"), &Song::new("Alfa"));
    let library = open(music.path(), &state);
    scan(&library);
    let id = first_id(&library);
    assert!(library.stream(&id, &StreamRequest::default()).is_ok());
    fs::remove_file(music.join("a.wav")).unwrap();
    assert_eq!(library.stream(&id, &StreamRequest::default()), Err(ProviderError::NotFound));
    assert_eq!(library.stream("unknown", &StreamRequest::default()), Err(ProviderError::NotFound));
}

// ------------------------------------------------------------------ lyrics

#[test]
fn lyrics_come_from_a_lrc_next_to_the_song() {
    let music = TempDir::new();
    let state = TempDir::new();
    write_song(&music.join("a.wav"), &Song::new("Alfa"));
    write_song(&music.join("b.wav"), &Song::new("Beta"));
    fs::write(music.join("a.lrc"), "\u{feff}[00:01.00]primera\n[00:02.00]segunda\n").unwrap();
    fs::write(music.join("b.lrc"), "  \n").unwrap();
    let library = open(music.path(), &state);
    scan(&library);
    assert_eq!(library.lyrics_lrc(&id_of(&library, "Alfa")).unwrap(), "[00:01.00]primera\n[00:02.00]segunda\n");
    assert_eq!(library.lyrics_lrc(&id_of(&library, "Beta")), Err(ProviderError::NotFound), "empty .lrc");
}

#[test]
fn lyrics_come_from_synced_lyrics_in_the_tags_but_not_from_plain_ones() {
    let music = TempDir::new();
    let state = TempDir::new();
    write_song(&music.join("synced.wav"), &Song::new("Sincronizada").lyrics("[00:00.50]hola\n[00:01.00]chao"));
    write_song(&music.join("plain.wav"), &Song::new("Plana").lyrics("Solo texto\nsin tiempos"));
    write_song(&music.join("both.wav"), &Song::new("Ambas").lyrics("[00:00.50]de la etiqueta"));
    fs::write(music.join("both.lrc"), "[00:00.10]del archivo").unwrap();
    write_song(&music.join("none.wav"), &Song::new("Ninguna"));
    copy_fixture("tagged.flac", &music.join("fixture.flac"));
    let library = open(music.path(), &state);
    scan(&library);
    assert_eq!(library.lyrics_lrc(&id_of(&library, "Sincronizada")).unwrap(), "[00:00.50]hola\n[00:01.00]chao");
    assert_eq!(library.lyrics_lrc(&id_of(&library, "Plana")), Err(ProviderError::NotFound));
    assert_eq!(library.lyrics_lrc(&id_of(&library, "Ambas")).unwrap(), "[00:00.10]del archivo", "the .lrc wins");
    assert_eq!(library.lyrics_lrc(&id_of(&library, "Ninguna")), Err(ProviderError::NotFound));
    assert_eq!(library.lyrics_lrc(&id_of(&library, "Canción de Prueba")).unwrap(), "[00:00.50]hola");
}

// ------------------------------------------------------------------ playlists

#[test]
fn m3u_playlists_list_their_songs_that_are_in_the_library() {
    let music = TempDir::new();
    let state = TempDir::new();
    write_song(&music.join("Ana/uno.wav"), &Song::new("Uno").artist("Ana"));
    write_song(&music.join("Ana/dos.wav"), &Song::new("Dos").artist("Ana"));
    write_song(&music.join("Beto/tres.wav"), &Song::new("Tres").artist("Beto"));
    let absolute = music.join("Beto/tres.wav");
    fs::write(
        music.join("Mi lista.m3u"),
        format!(
            "#EXTM3U\n#EXTINF:1,Dos\nAna/dos.wav\nAna\\uno.wav\nfaltante.mp3\n../fuera.mp3\n{}\nAna/dos.wav\n",
            absolute.display()
        ),
    )
    .unwrap();
    fs::create_dir_all(music.join("listas")).unwrap();
    fs::write(music.join("listas/Relativa.m3u8"), "../Ana/uno.wav\n").unwrap();
    let library = open(music.path(), &state);
    let report = scan(&library);
    assert_eq!(report.added, 3);
    assert_eq!(library.stats().playlists, 2);

    let cards = library.library_playlists().unwrap();
    let titles: Vec<_> = cards.iter().map(|c| c.title.as_str()).collect();
    assert_eq!(titles, ["Mi lista", "Relativa"]);
    let titles_of = |id: &str| -> Vec<String> {
        library.playlist(id).unwrap().into_iter().map(|t| t.title).collect()
    };
    assert_eq!(titles_of(&cards[0].id), ["Dos", "Uno", "Tres", "Dos"], "order and repeats are kept, missing lines skipped");
    assert_eq!(titles_of(&cards[1].id), ["Uno"], "paths are relative to the playlist folder");
    assert_eq!(library.search("mi lista").unwrap().playlists.len(), 1);

    fs::remove_file(music.join("Mi lista.m3u")).unwrap();
    assert_eq!(library.playlist(&cards[0].id), Err(ProviderError::NotFound));
    scan(&library);
    assert_eq!(library.stats().playlists, 1);
}

// ------------------------------------------------------------------ covers

#[test]
fn a_cover_file_next_to_the_songs_is_the_thumbnail() {
    let music = TempDir::new();
    let state = TempDir::new();
    write_song(&music.join("A/1.wav"), &Song::new("Uno").artist("Ana").album("Disco"));
    write_song(&music.join("A/2.wav"), &Song::new("Dos").artist("Ana").album("Disco"));
    write_song(&music.join("B/1.wav"), &Song::new("Sin portada").artist("Beto").album("Otro"));
    let jpeg = [0xFF, 0xD8, 0xFF, 0xE0, 1, 2, 3];
    fs::write(music.join("A/Folder.PNG"), [0x89, b'P', b'N', b'G']).unwrap();
    fs::write(music.join("A/cover.jpg"), jpeg).unwrap();
    let library = open(music.path(), &state);
    scan(&library);

    let uri = file_uri(&music.join("A/cover.jpg"));
    let songs = library.liked_songs().unwrap();
    let uno = songs.iter().find(|t| t.title == "Uno").unwrap();
    assert_eq!(uno.thumbnail.as_deref(), Some(uri.as_str()), "cover.jpg beats Folder.PNG");
    assert_eq!(path_from_file_uri(&uri), Some(music.join("A/cover.jpg")));
    let albums = library.library_albums().unwrap();
    assert_eq!(albums.iter().find(|a| a.title == "Disco").unwrap().thumbnail.as_deref(), Some(uri.as_str()));
    let artists = library.library_artists().unwrap();
    assert_eq!(artists.iter().find(|a| a.name == "Ana").unwrap().thumbnail.as_deref(), Some(uri.as_str()));

    let cover = library.cover_bytes(&uno.id).unwrap();
    assert_eq!((cover.mime.as_str(), cover.bytes.as_slice()), ("image/jpeg", &jpeg[..]));
    let album = albums.iter().find(|a| a.title == "Disco").unwrap();
    assert_eq!(library.cover_bytes(&album.id), Some(cover.clone()));
    assert_eq!(library.cover_bytes(&artists[0].id), Some(cover));

    let none = songs.iter().find(|t| t.title == "Sin portada").unwrap();
    assert_eq!(none.thumbnail, None);
    assert!(library.cover_bytes(&none.id).is_none());
    let other = albums.iter().find(|a| a.title == "Otro").unwrap();
    assert!(other.thumbnail.is_none() && library.cover_bytes(&other.id).is_none());
}

#[test]
fn an_embedded_cover_becomes_a_file_the_app_can_load() {
    let music = TempDir::new();
    let state = TempDir::new();
    copy_fixture("tagged.flac", &music.join("a.flac"));
    let png = fs::read(common::fixture("cover.png")).unwrap();
    // A folder cover is there too: the embedded one wins for its own song.
    fs::write(music.join("cover.jpg"), [1, 2, 3]).unwrap();
    let library = open(music.path(), &state);
    scan(&library);

    let track = library.liked_songs().unwrap().remove(0);
    let thumbnail = track.thumbnail.clone().expect("thumbnail");
    assert!(thumbnail.starts_with("file://"), "{thumbnail}");
    let extracted = path_from_file_uri(&thumbnail).unwrap();
    assert!(extracted.starts_with(state.join("index-covers")), "{extracted:?}");
    assert_eq!(fs::read(&extracted).unwrap(), png);

    let cover = library.cover_bytes(&track.id).unwrap();
    assert_eq!((cover.mime.as_str(), cover.bytes.as_slice()), ("image/png", png.as_slice()));
    let album_id = track.album_id.unwrap();
    assert_eq!(library.cover_bytes(&album_id).unwrap().bytes, png);

    // If the extracted copy disappears, bytes still come from the song, and the next scan restores it.
    fs::remove_file(&extracted).unwrap();
    assert_eq!(library.cover_bytes(&track.id).unwrap().bytes, png);
    let report = scan(&library);
    assert_eq!((report.updated, report.unchanged), (1, 0));
    assert!(extracted.is_file());

    // Extracted covers nobody uses are cleaned up.
    fs::remove_file(music.join("a.flac")).unwrap();
    scan(&library);
    assert!(!extracted.exists());
}
