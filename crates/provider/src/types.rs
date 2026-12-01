//! Provider-neutral music types.
//!
//! They mirror the ones the app already uses (`crates/app/src/source.rs`) so the switch is a
//! change of import. Inside a [`Provider`](crate::Provider) every id is native; the
//! [`Hub`](crate::Hub) turns them into composite ids (`provider:native`) on the way out.

use std::time::Duration;

use crate::quality::StreamFormat;

/// The signed-in account of a provider, as the UI shows it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AccountInfo {
    pub name: String,
    pub handle: Option<String>,
    pub photo: Option<String>,
}

/// One song the app can play.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Track {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub album: Option<String>,
    pub album_id: Option<String>,
    pub duration: Option<Duration>,
    /// Largest useful cover, before it is downloaded.
    pub thumbnail: Option<String>,
    /// International recording code; the most reliable way to find the same song elsewhere.
    pub isrc: Option<String>,
    /// What the provider will stream for this song, when it says so up front.
    pub format: Option<StreamFormat>,
}

impl Track {
    /// Seconds; 0 when the length is unknown.
    pub fn secs(&self) -> f32 {
        self.duration.map_or(0., |d| d.as_secs_f32())
    }

    /// "Artist · Album".
    pub fn subtitle(&self) -> String {
        match &self.album {
            Some(album) if !album.is_empty() => format!("{} · {}", self.artist, album),
            _ => self.artist.clone(),
        }
    }
}

/// An album as a card or a page header.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AlbumCard {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub year: Option<u32>,
    pub thumbnail: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ArtistCard {
    pub id: String,
    pub name: String,
    pub thumbnail: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PlaylistCard {
    pub id: String,
    pub title: String,
    pub author: Option<String>,
    pub thumbnail: Option<String>,
}

/// Anything the shelves can hold.
#[derive(Clone, Debug, PartialEq)]
pub enum Card {
    Song(Track),
    Album(AlbumCard),
    Artist(ArtistCard),
    Playlist(PlaylistCard),
}

impl Card {
    pub fn title(&self) -> &str {
        match self {
            Card::Song(t) => &t.title,
            Card::Album(a) => &a.title,
            Card::Artist(a) => &a.name,
            Card::Playlist(p) => &p.title,
        }
    }

    pub fn subtitle(&self) -> String {
        match self {
            Card::Song(t) => t.artist.clone(),
            Card::Album(a) => a.artist.clone(),
            Card::Artist(_) => "Artista".into(),
            Card::Playlist(p) => p.author.clone().unwrap_or_else(|| "Lista".into()),
        }
    }

    pub fn thumbnail(&self) -> Option<&str> {
        match self {
            Card::Song(t) => t.thumbnail.as_deref(),
            Card::Album(a) => a.thumbnail.as_deref(),
            Card::Artist(a) => a.thumbnail.as_deref(),
            Card::Playlist(p) => p.thumbnail.as_deref(),
        }
    }

    /// Stable key for the placeholder art and element ids.
    pub fn key(&self) -> String {
        match self {
            Card::Song(t) => t.id.clone(),
            Card::Album(a) => a.id.clone(),
            Card::Artist(a) => a.id.clone(),
            Card::Playlist(p) => p.id.clone(),
        }
    }
}

/// A titled row of the home page.
#[derive(Clone, Debug, PartialEq)]
pub struct Shelf {
    pub title: String,
    pub cards: Vec<Card>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SearchResults {
    pub songs: Vec<Track>,
    pub albums: Vec<AlbumCard>,
    pub artists: Vec<ArtistCard>,
    pub playlists: Vec<PlaylistCard>,
}

impl SearchResults {
    pub fn is_empty(&self) -> bool {
        self.songs.is_empty()
            && self.albums.is_empty()
            && self.artists.is_empty()
            && self.playlists.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct AlbumDetail {
    pub album: AlbumCard,
    pub tracks: Vec<Track>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ArtistDetail {
    pub artist: ArtistCard,
    pub top_songs: Vec<Track>,
    pub albums: Vec<AlbumCard>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subtitle_joins_artist_and_album() {
        let mut track = Track { artist: "Ana".into(), ..Track::default() };
        assert_eq!(track.subtitle(), "Ana");
        track.album = Some("Disco".into());
        assert_eq!(track.subtitle(), "Ana · Disco");
        track.album = Some(String::new());
        assert_eq!(track.subtitle(), "Ana");
    }

    #[test]
    fn cards_expose_their_parts() {
        let playlist = Card::Playlist(PlaylistCard { id: "p".into(), title: "Mix".into(), ..Default::default() });
        assert_eq!(playlist.title(), "Mix");
        assert_eq!(playlist.subtitle(), "Lista");
        assert_eq!(playlist.key(), "p");
        assert!(SearchResults::default().is_empty());
    }
}
