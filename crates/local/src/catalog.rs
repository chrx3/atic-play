//! The in-memory view of the index: tracks, albums and artists, built once per scan or open.
//!
//! How songs are grouped:
//!
//! * An album is (album artist, album, year) with names compared without case or diacritics.
//!   The album artist is the `album artist` tag, or else the track artist. Songs of one folder
//!   that share an album name but have different artists and no album artist tag are one
//!   "Varios artistas" album instead of one album per artist.
//! * Within one (album artist, album), tracks that carry different years are separate albums
//!   (a reissue next to the original), and tracks with no year join the most common year.
//! * An artist is a track artist (or album artist) name compared the same way.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::entry::{FileEntry, PlaylistFile};
use crate::ids;
use crate::index::Index;
use crate::text;
use crate::uri;

pub(crate) const UNKNOWN_ARTIST: &str = "Artista desconocido";
const VARIOUS_ARTISTS: &str = "Varios artistas";

pub(crate) struct TrackRec {
    pub id: String,
    pub album: Option<usize>,
    pub artist_key: String,
    pub thumbnail: Option<String>,
    pub title_key: String,
    /// Folded title, artist and album, for searching.
    pub search: String,
}

pub(crate) struct AlbumRec {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub artist_key: String,
    pub year: Option<u32>,
    /// Indexes into [`Catalog::entries`], in disc and track order.
    pub tracks: Vec<usize>,
    /// Newest modification time of its files: when it was "added".
    pub added_secs: i64,
    pub thumbnail: Option<String>,
}

pub(crate) struct ArtistRec {
    pub id: String,
    pub name: String,
    pub tracks: Vec<usize>,
    pub albums: Vec<usize>,
    pub thumbnail: Option<String>,
}

pub(crate) struct PlaylistRec {
    pub id: String,
    pub title: String,
    pub file: PlaylistFile,
}

#[derive(Default)]
pub(crate) struct Catalog {
    /// One per audio file, sorted by path. `tracks[i]` describes `entries[i]`.
    pub entries: Vec<FileEntry>,
    pub tracks: Vec<TrackRec>,
    pub albums: Vec<AlbumRec>,
    pub artists: Vec<ArtistRec>,
    pub playlists: Vec<PlaylistRec>,
    /// Every song, ordered by artist, album, disc and track number.
    pub songs_in_order: Vec<usize>,
    track_by_id: HashMap<String, usize>,
    pub track_by_path: HashMap<String, usize>,
    album_by_id: HashMap<String, usize>,
    artist_by_id: HashMap<String, usize>,
    playlist_by_id: HashMap<String, usize>,
    track_by_isrc: HashMap<String, usize>,
    folder_covers: HashMap<String, PathBuf>,
}

/// Title for the UI: the tag, or the file name without extension.
pub(crate) fn display_title(entry: &FileEntry) -> String {
    entry.tags.title.clone().unwrap_or_else(|| {
        let name = entry.rel.rsplit('/').next().unwrap_or(&entry.rel);
        Path::new(name).file_stem().map_or_else(|| name.to_string(), |s| s.to_string_lossy().into_owned())
    })
}

/// Track artist for the UI: the tag, else the album artist, else "Artista desconocido".
pub(crate) fn display_artist(entry: &FileEntry) -> String {
    entry
        .tags
        .artist
        .clone()
        .or_else(|| entry.tags.album_artist.clone())
        .unwrap_or_else(|| UNKNOWN_ARTIST.to_string())
}

fn parent_dir(entry: &FileEntry) -> &str {
    Path::new(&entry.path).parent().and_then(Path::to_str).unwrap_or_default()
}

impl Catalog {
    pub(crate) fn build(index: Index) -> Catalog {
        let Index { entries, playlists } = index;
        let mut catalog = Catalog { entries, ..Catalog::default() };
        catalog.find_folder_covers();
        catalog.make_tracks();
        catalog.group_albums();
        catalog.group_artists();
        catalog.finish(playlists);
        catalog
    }

    fn find_folder_covers(&mut self) {
        let folders: HashSet<&str> = self.entries.iter().map(parent_dir).collect();
        for folder in folders {
            if let Some(cover) = find_folder_cover(Path::new(folder)) {
                self.folder_covers.insert(folder.to_string(), cover);
            }
        }
    }

    pub(crate) fn folder_cover(&self, entry: &FileEntry) -> Option<&Path> {
        self.folder_covers.get(parent_dir(entry)).map(PathBuf::as_path)
    }

    fn make_tracks(&mut self) {
        let mut tracks = Vec::with_capacity(self.entries.len());
        for entry in &self.entries {
            let title = display_title(entry);
            let artist = display_artist(entry);
            let album = entry.tags.album.clone().unwrap_or_default();
            let artist_key = match entry.tags.artist.as_ref().or(entry.tags.album_artist.as_ref()) {
                Some(name) => text::fold(name),
                None => String::new(),
            };
            let thumbnail = entry
                .cover_file
                .as_deref()
                .map(|path| uri::file_uri(Path::new(path)))
                .or_else(|| self.folder_cover(entry).map(uri::file_uri));
            tracks.push(TrackRec {
                id: ids::track_id(&entry.root, &entry.rel),
                album: None,
                artist_key,
                thumbnail,
                title_key: text::fold(&title),
                search: text::fold(&format!(
                    "{title} {artist} {album} {}",
                    entry.tags.album_artist.as_deref().unwrap_or_default()
                )),
            });
        }
        self.tracks = tracks;
    }

    fn group_albums(&mut self) {
        // Songs by folder and album name that have no album artist: if several artists share
        // them it is a compilation.
        let mut artists_in_folder: HashMap<(&str, String), HashSet<String>> = HashMap::new();
        for (entry, track) in self.entries.iter().zip(&self.tracks) {
            if let (Some(album), None) = (&entry.tags.album, &entry.tags.album_artist) {
                artists_in_folder
                    .entry((parent_dir(entry), text::fold(album)))
                    .or_default()
                    .insert(track.artist_key.clone());
            }
        }

        // (album artist key, album key) -> songs, with the album artist as shown.
        let mut groups: BTreeMap<(String, String), (String, Vec<usize>)> = BTreeMap::new();
        for (i, entry) in self.entries.iter().enumerate() {
            let Some(album) = &entry.tags.album else { continue };
            let album_key = text::fold(album);
            let (artist_key, artist) = match &entry.tags.album_artist {
                Some(name) => (text::fold(name), name.clone()),
                None => {
                    let several = artists_in_folder
                        .get(&(parent_dir(entry), album_key.clone()))
                        .is_some_and(|artists| artists.len() > 1);
                    if several {
                        (format!("various:{}", parent_dir(entry)), VARIOUS_ARTISTS.to_string())
                    } else {
                        (self.tracks[i].artist_key.clone(), display_artist(entry))
                    }
                }
            };
            groups.entry((artist_key, album_key)).or_insert_with(|| (artist, Vec::new())).1.push(i);
        }

        let mut albums = Vec::new();
        for ((artist_key, album_key), (artist, members)) in groups {
            for (year, tracks) in split_by_year(&self.entries, members) {
                let id = ids::album_id(&artist_key, &album_key, year);
                let title = self.entries[tracks[0]].tags.album.clone().unwrap_or_default();
                albums.push(AlbumRec {
                    id,
                    title,
                    artist: artist.clone(),
                    artist_key: artist_key.clone(),
                    year,
                    added_secs: tracks.iter().map(|&i| self.entries[i].mtime_secs).max().unwrap_or(0),
                    thumbnail: None,
                    tracks,
                });
            }
        }

        for album in &mut albums {
            album.tracks.sort_by_key(|&i| self.track_order_key(i));
            album.thumbnail = album.tracks.iter().find_map(|&i| self.tracks[i].thumbnail.clone());
        }
        albums.sort_by_cached_key(|a| (text::fold(&a.artist), a.year, text::fold(&a.title), a.id.clone()));
        for (position, album) in albums.iter().enumerate() {
            for &i in &album.tracks {
                self.tracks[i].album = Some(position);
            }
        }
        self.albums = albums;
    }

    /// Disc, then track number (songs without one go last), then title and path.
    fn track_order_key(&self, i: usize) -> (u32, u32, String, String) {
        let entry = &self.entries[i];
        (
            entry.tags.disc_number.unwrap_or(1),
            entry.tags.track_number.unwrap_or(u32::MAX),
            self.tracks[i].title_key.clone(),
            entry.rel.clone(),
        )
    }

    fn group_artists(&mut self) {
        let mut by_key: BTreeMap<String, ArtistRec> = BTreeMap::new();
        for (i, track) in self.tracks.iter().enumerate() {
            if track.artist_key.is_empty() {
                continue;
            }
            let entry = &self.entries[i];
            let name = entry.tags.artist.clone().or_else(|| entry.tags.album_artist.clone()).unwrap_or_default();
            by_key.entry(track.artist_key.clone()).or_insert_with(|| new_artist(&track.artist_key, name)).tracks.push(i);
        }
        for (position, album) in self.albums.iter().enumerate() {
            if album.artist_key.is_empty() || album.artist_key.starts_with("various:") {
                continue;
            }
            by_key
                .entry(album.artist_key.clone())
                .or_insert_with(|| new_artist(&album.artist_key, album.artist.clone()))
                .albums
                .push(position);
        }
        // An artist also has the albums that hold some of their songs (guest appearances).
        for artist in by_key.values_mut() {
            for &i in &artist.tracks {
                if let Some(album) = self.tracks[i].album
                    && !artist.albums.contains(&album)
                {
                    artist.albums.push(album);
                }
            }
            artist.albums.sort_by_cached_key(|&a| (self.albums[a].year, text::fold(&self.albums[a].title)));
            artist.tracks.sort_by_cached_key(|&i| {
                let album = self.tracks[i].album.map(|a| text::fold(&self.albums[a].title));
                (album, self.track_order_key(i))
            });
            artist.thumbnail = artist.albums.iter().find_map(|&a| self.albums[a].thumbnail.clone());
        }
        self.artists = by_key.into_values().collect();
    }

    fn finish(&mut self, playlist_files: Vec<PlaylistFile>) {
        self.playlists = playlist_files
            .into_iter()
            .map(|file| PlaylistRec {
                id: ids::playlist_id(&file.root, &file.rel),
                title: Path::new(&file.rel)
                    .file_stem()
                    .map_or_else(|| file.rel.clone(), |stem| stem.to_string_lossy().into_owned()),
                file,
            })
            .collect();
        self.playlists.sort_by_cached_key(|p| text::fold(&p.title));

        let mut order: Vec<usize> = (0..self.entries.len()).collect();
        order.sort_by_cached_key(|&i| {
            let album = self.tracks[i].album.map(|a| text::fold(&self.albums[a].title));
            (self.tracks[i].artist_key.clone(), album, self.track_order_key(i))
        });
        self.songs_in_order = order;

        for (i, track) in self.tracks.iter().enumerate() {
            self.track_by_id.insert(track.id.clone(), i);
            self.track_by_path.insert(self.entries[i].path.clone(), i);
            if let Some(isrc) = &self.entries[i].tags.isrc {
                self.track_by_isrc.entry(isrc.clone()).or_insert(i);
            }
        }
        for (i, album) in self.albums.iter().enumerate() {
            self.album_by_id.insert(album.id.clone(), i);
        }
        for (i, artist) in self.artists.iter().enumerate() {
            self.artist_by_id.insert(artist.id.clone(), i);
        }
        for (i, playlist) in self.playlists.iter().enumerate() {
            self.playlist_by_id.insert(playlist.id.clone(), i);
        }
    }

    pub(crate) fn track_index(&self, id: &str) -> Option<usize> {
        self.track_by_id.get(id).copied()
    }

    pub(crate) fn album_index(&self, id: &str) -> Option<usize> {
        self.album_by_id.get(id).copied()
    }

    pub(crate) fn artist_index(&self, id: &str) -> Option<usize> {
        self.artist_by_id.get(id).copied()
    }

    pub(crate) fn playlist_index(&self, id: &str) -> Option<usize> {
        self.playlist_by_id.get(id).copied()
    }

    pub(crate) fn track_by_isrc(&self, normalized_isrc: &str) -> Option<usize> {
        self.track_by_isrc.get(normalized_isrc).copied()
    }
}

fn new_artist(key: &str, name: String) -> ArtistRec {
    ArtistRec { id: ids::artist_id(key), name, tracks: Vec::new(), albums: Vec::new(), thumbnail: None }
}

/// Splits the songs of one (album artist, album) by year. Songs without a year join the most
/// common one (the lowest on a tie).
fn split_by_year(entries: &[FileEntry], members: Vec<usize>) -> Vec<(Option<u32>, Vec<usize>)> {
    let mut counts: BTreeMap<u32, usize> = BTreeMap::new();
    for &i in &members {
        if let Some(year) = entries[i].tags.year {
            *counts.entry(year).or_default() += 1;
        }
    }
    let Some((&common, _)) = counts.iter().max_by_key(|&(year, count)| (*count, std::cmp::Reverse(*year))) else {
        return vec![(None, members)];
    };
    let mut by_year: BTreeMap<u32, Vec<usize>> = BTreeMap::new();
    for i in members {
        by_year.entry(entries[i].tags.year.unwrap_or(common)).or_default().push(i);
    }
    by_year.into_iter().map(|(year, tracks)| (Some(year), tracks)).collect()
}

/// `cover`, `folder` or `front` as `.jpg`, `.jpeg` or `.png` (any case) next to the songs.
fn find_folder_cover(folder: &Path) -> Option<PathBuf> {
    const STEMS: [&str; 3] = ["cover", "folder", "front"];
    const EXTENSIONS: [&str; 3] = ["jpg", "jpeg", "png"];
    let mut best: Option<(usize, PathBuf)> = None;
    for item in std::fs::read_dir(folder).ok()?.flatten() {
        let Some(name) = item.file_name().to_str().map(str::to_ascii_lowercase) else { continue };
        let Some((stem, extension)) = name.rsplit_once('.') else { continue };
        let (Some(stem_rank), Some(extension_rank)) =
            (STEMS.iter().position(|s| *s == stem), EXTENSIONS.iter().position(|e| *e == extension))
        else {
            continue;
        };
        let rank = stem_rank * EXTENSIONS.len() + extension_rank;
        let path = item.path();
        if best.as_ref().is_none_or(|(best_rank, _)| rank < *best_rank) && path.is_file() {
            best = Some((rank, path));
        }
    }
    best.map(|(_, path)| path)
}
