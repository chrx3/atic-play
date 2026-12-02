//! From the user's Tidal account into the neutral [`ImportedLibrary`](play_import::ImportedLibrary).
//!
//! Only what matching needs is kept (titles, artists, album, length, ISRC, origin uri):
//! no play counts, no analytics, no audio. The audio keeps playing from the user's other
//! sources: the resolver of `play-provider` pairs each imported song by ISRC or metadata.

use std::sync::atomic::AtomicBool;

use play_import::{ImportError, ImportSource, ImportedLibrary, ImportedPlaylist};

use crate::client::{Progress, Quality, TidalClient, has_atmos, quality_from_tags, stage};

/// The metadata the ISRC filter returns: enough to complete a track of another source.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrackMeta {
    pub title: String,
    pub artists: Vec<String>,
    pub album: Option<String>,
    pub duration_ms: Option<u64>,
    pub isrc: Option<String>,
    /// `mediaTags` as Tidal sent them (`HIRES_LOSSLESS`, …); empty when the field is absent.
    pub media_tags: Vec<String>,
}

impl TrackMeta {
    /// Best advertised quality, `None` when Tidal sent no tags.
    pub fn quality(&self) -> Option<Quality> {
        quality_from_tags(&self.media_tags)
    }

    pub fn atmos(&self) -> bool {
        has_atmos(&self.media_tags)
    }
}

/// Everything: liked songs, playlists with items, saved albums and followed artists.
///
/// Playlists the service refuses (foreign or collaborative without access) are kept as
/// metadata-only instead of aborting the import.
pub fn import_library(
    client: &TidalClient,
    on_progress: &dyn Fn(Progress),
    cancel: &AtomicBool,
) -> Result<ImportedLibrary, ImportError> {
    check_cancelled(cancel)?;
    let liked = client.liked_tracks(cancel, on_progress)?;

    check_cancelled(cancel)?;
    let metas = client.playlists(cancel)?;
    on_progress(Progress { stage: stage::PLAYLISTS, done: metas.len(), total: Some(metas.len()) });
    let mut playlists = Vec::with_capacity(metas.len());
    for (index, meta) in metas.iter().enumerate() {
        check_cancelled(cancel)?;
        let items = client.playlist_items(&meta.id, cancel)?;
        on_progress(Progress { stage: stage::ITEMS, done: index + 1, total: Some(metas.len()) });
        playlists.push(ImportedPlaylist {
            id: meta.id.clone(),
            name: meta.name.clone(),
            snapshot_id: None,
            metadata_only: items.metadata_only,
            tracks: items.tracks,
        });
    }

    check_cancelled(cancel)?;
    let albums = client.saved_albums(cancel, on_progress)?;

    check_cancelled(cancel)?;
    let artists = client.followed_artists(cancel, on_progress)?;

    Ok(ImportedLibrary {
        version: play_import::FORMAT_VERSION,
        source: ImportSource::TidalApi,
        imported_at: play_import::now_secs(),
        playlists,
        liked,
        albums,
        artists,
    })
}

/// The first track behind an ISRC (`GET /tracks?filter[isrc]=…&countryCode=…`, read-only;
/// no audio, no manifest). `None` when Tidal knows no track with that code.
pub fn lookup_isrc(
    client: &TidalClient,
    isrc: &str,
    country: Option<&str>,
) -> Result<Option<TrackMeta>, ImportError> {
    let code = normalize_isrc(isrc);
    if code.is_empty() {
        return Err(ImportError::Config("el ISRC está vacío".into()));
    }
    let tracks = client.tracks_with_tags_by_isrc(&code, country)?;
    Ok(tracks.into_iter().next().map(|(track, media_tags)| TrackMeta {
        title: track.title,
        artists: track.artists,
        album: track.album,
        duration_ms: track.duration_ms,
        isrc: track.isrc,
        media_tags,
    }))
}

/// Looks up raw tracks without wrapping them; [`lookup_isrc`] picks the first one.
pub(crate) fn normalize_isrc(raw: &str) -> String {
    raw.chars().filter(|c| c.is_ascii_alphanumeric()).flat_map(|c| c.to_uppercase()).collect()
}

fn check_cancelled(cancel: &AtomicBool) -> Result<(), ImportError> {
    if cancel.load(std::sync::atomic::Ordering::Relaxed) { Err(ImportError::Cancelled) } else { Ok(()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::tests::{TRACKS_ISRC, serve};
    use std::sync::atomic::AtomicBool;

    const LIKED_P1: &str = include_str!("../tests/fixtures/liked_p1.json");
    const LIKED_P2: &str = include_str!("../tests/fixtures/liked_p2.json");
    const PLAYLIST_ITEMS: &str = include_str!("../tests/fixtures/playlist_items.json");

    fn json(status: u16, body: &str) -> (u16, Vec<(String, String)>, String) {
        (status, Vec::new(), body.to_string())
    }

    #[test]
    fn import_library_marks_a_refused_playlist_and_keeps_going() {
        // liked p1 + liked p2 + playlists + items of "pl-1" + items of "pl-ajena" (403) +
        // albums + artists = 7 requests.
        let (base, worker, _) = serve(7, |_, target, _| {
            if target.contains("userCollectionTracks") && target.contains("page") {
                return json(200, LIKED_P2);
            }
            if target.contains("userCollectionTracks") {
                return json(200, LIKED_P1);
            }
            if target.contains("/playlists/pl-ajena/") {
                return json(403, r#"{"errors":[{"status":"403","detail":"forbidden"}]}"#);
            }
            if target.contains("/playlists/pl-1/") {
                return json(200, PLAYLIST_ITEMS);
            }
            if target.starts_with("/playlists") {
                return json(
                    200,
                    &serde_json::json!({
                        "data": [
                            {"type": "playlists", "id": "pl-1"},
                            {"type": "playlists", "id": "pl-ajena"},
                        ],
                        "included": [
                            {"type": "playlists", "id": "pl-1",
                             "attributes": {"name": "Mía", "accessType": "PRIVATE", "playlistType": "USER"}},
                            {"type": "playlists", "id": "pl-ajena",
                             "attributes": {"name": "Ajena", "accessType": "PUBLIC", "playlistType": "USER"}},
                        ],
                        "links": {},
                    })
                    .to_string(),
                );
            }
            if target.contains("userCollectionAlbums") {
                return json(
                    200,
                    &serde_json::json!({
                        "data": [{"type": "albums", "id": "al1"}],
                        "included": [
                            {"type": "albums", "id": "al1",
                             "attributes": {"title": "Parachutes", "duration": "PT41M39S"},
                             "relationships": {"artists": {"data": [{"type": "artists", "id": "a1"}]}}},
                            {"type": "artists", "id": "a1", "attributes": {"name": "Coldplay"}},
                        ],
                        "links": {},
                    })
                    .to_string(),
                );
            }
            if target.contains("userCollectionArtists") {
                return json(
                    200,
                    &serde_json::json!({
                        "data": [{"type": "artists", "id": "a1"}],
                        "included": [
                            {"type": "artists", "id": "a1", "attributes": {"name": "Coldplay"}},
                        ],
                        "links": {},
                    })
                    .to_string(),
                );
            }
            json(404, r#"{"errors":[{"status":"404","detail":"lost"}]}"#)
        });
        let client = TidalClient::with_base("token", &base);
        let cancel = AtomicBool::new(false);
        let stages = std::sync::Mutex::new(Vec::new());
        let library = import_library(&client, &|progress| stages.lock().unwrap().push(progress.stage), &cancel).unwrap();
        assert_eq!(library.source, ImportSource::TidalApi);
        assert_eq!(library.liked.len(), 3);
        assert_eq!(library.playlists.len(), 2);
        assert_eq!(library.playlists[0].name, "Mía");
        assert!(!library.playlists[0].metadata_only);
        assert_eq!(library.playlists[0].tracks.len(), 1);
        assert!(library.playlists[1].metadata_only);
        assert!(library.playlists[1].tracks.is_empty());
        assert_eq!(library.albums.len(), 1);
        assert_eq!(library.albums[0].title, "Parachutes");
        assert_eq!(library.artists.len(), 1);
        let stages = stages.lock().unwrap();
        assert!(stages.contains(&crate::client::stage::LIKED));
        assert!(stages.contains(&crate::client::stage::ITEMS));
        assert!(stages.contains(&crate::client::stage::ALBUMS));
        assert!(stages.contains(&crate::client::stage::ARTISTS));
        worker.join().unwrap();
    }

    #[test]
    fn lookup_isrc_returns_metadata_and_none_when_unknown() {
        let (base, worker, seen) = serve(2, |_, target, _| {
            if target.contains("UNKNOWN0000000") {
                json(200, r#"{"data": [], "links": {}}"#)
            } else {
                json(200, TRACKS_ISRC)
            }
        });
        let client = TidalClient::with_base("token", &base);
        let found = lookup_isrc(&client, "gbaye-0000001", Some("CL")).unwrap().unwrap();
        assert_eq!(found.title, "Yellow (Remastered)");
        assert_eq!(found.artists, ["Coldplay"]);
        assert_eq!(found.album.as_deref(), Some("Parachutes"));
        assert_eq!(found.duration_ms, Some(266_000));
        assert_eq!(found.isrc.as_deref(), Some("GBAYE0000001"));
        assert_eq!(found.media_tags, ["LOSSLESS", "HIRES_LOSSLESS", "DOLBY_ATMOS"]);
        assert_eq!(found.quality(), Some(Quality::HiRes));
        assert!(found.atmos());
        assert!(seen.lock().unwrap()[0].contains("countryCode=CL"));

        let missing = lookup_isrc(&client, "UNKNOWN0000000", None).unwrap();
        assert!(missing.is_none());
        worker.join().unwrap();

        assert!(matches!(lookup_isrc(&client, "  ", None), Err(ImportError::Config(_))));
    }

    #[test]
    fn an_imported_song_resolves_by_isrc_in_another_source() {
        use play_import::{ImportedArtist, ImportedPlaylist, ImportedTrack};
        use play_provider::testing::{FakeProvider, full_caps, track as fake_track, with_isrc};
        use play_provider::{Hub, Prefs, resolve};
        use std::sync::Arc;

        let library = ImportedLibrary {
            version: play_import::FORMAT_VERSION,
            source: ImportSource::TidalApi,
            imported_at: 1_700_000_000,
            playlists: vec![ImportedPlaylist {
                id: "tidal-playlist-id-con-guiones-0001".into(),
                name: "Mía".into(),
                snapshot_id: None,
                metadata_only: false,
                tracks: vec![ImportedTrack {
                    title: "Yellow".into(),
                    artists: vec!["Coldplay".into()],
                    album: Some("Parachutes".into()),
                    duration_ms: Some(266_000),
                    isrc: Some("GBAYE0000001".into()),
                    mbid: None,
                    source_uri: Some("tidal:track:111".into()),
                }],
            }],
            liked: Vec::new(),
            albums: Vec::new(),
            artists: vec![ImportedArtist { id: "a1".into(), name: "Coldplay".into() }],
        };
        let imported: Arc<dyn play_provider::Provider> =
            Arc::new(play_import::ImportedProvider::new("imported", "Importadas", library).unwrap());
        let casa = Arc::new(
            FakeProvider::new("casa", full_caps())
                .with_tracks(vec![with_isrc(fake_track("s1", "Yellow", "Coldplay", 266), "GBAYE0000001")]),
        );
        let hub = Hub::new(vec![imported, casa]);
        let playlists = hub.library_playlists("imported").unwrap();
        assert_eq!(playlists.len(), 1);
        let songs = hub.playlist(&playlists[0].id).unwrap();
        assert_eq!(songs.len(), 1);
        assert_eq!(songs[0].isrc.as_deref(), Some("GBAYE0000001"));
        let resolved = resolve(&hub, &songs[0], &Prefs::default(), &play_provider::ResolveCache::new()).unwrap();
        assert_eq!(resolved.provider, "casa");
        assert_eq!(resolved.native_id, "s1");
        assert_eq!(resolved.matched, play_provider::MatchKind::Isrc);
    }
}

