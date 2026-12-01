//! `play_provider::Provider` for the local library.

use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use play_provider::{
    AlbumCard, AlbumDetail, ArtistCard, ArtistDetail, Capabilities, Card, Codec, PlaylistCard, Provider,
    ProviderError, ProviderInfo, ProviderStatus, SearchResults, Shelf, StreamFormat, StreamInfo,
    StreamRequest, Track,
};

use crate::catalog::{Catalog, display_artist, display_title};
use crate::config::GainMode;
use crate::entry::{AudioInfo, Tags};
use crate::ids::{self, Kind};
use crate::library::LocalLibrary;
use crate::playlist;
use crate::probe;
use crate::text;

const SHELF_LEN: usize = 20;
const MAX_SONGS_FOUND: usize = 50;
const MAX_CARDS_FOUND: usize = 20;
const ARTIST_TOP_SONGS: usize = 20;

impl Provider for LocalLibrary {
    fn info(&self) -> ProviderInfo {
        ProviderInfo {
            id: self.id.clone(),
            kind: "local".into(),
            name: self.name.clone(),
            capabilities: Capabilities {
                catalog: true,
                library: true,
                stream: true,
                write: false,
                lyrics: true,
                isrc_lookup: true,
                radio: false,
                history: false,
            },
        }
    }

    /// Connected as soon as there is a folder to read from.
    fn status(&self) -> ProviderStatus {
        if self.roots().is_empty() { ProviderStatus::Unavailable } else { ProviderStatus::Connected }
    }

    fn home(&self) -> Result<Vec<Shelf>, ProviderError> {
        let catalog = self.catalog();
        let mut shelves = Vec::new();

        let mut recent: Vec<usize> = (0..catalog.albums.len()).collect();
        recent.sort_by_key(|&a| std::cmp::Reverse(catalog.albums[a].added_secs));
        recent.truncate(SHELF_LEN);
        if !recent.is_empty() {
            shelves.push(Shelf {
                title: "Añadido recientemente".into(),
                cards: recent.iter().map(|&a| Card::Album(album_card(&catalog, a))).collect(),
            });
        }

        let mut random: Vec<usize> = (0..catalog.albums.len()).collect();
        shuffle(&mut random);
        random.truncate(SHELF_LEN);
        if !random.is_empty() {
            shelves.push(Shelf {
                title: "Álbumes al azar".into(),
                cards: random.iter().map(|&a| Card::Album(album_card(&catalog, a))).collect(),
            });
        }
        Ok(shelves)
    }

    /// Every word of `query` must appear (ignoring case and diacritics) in the title, artist or
    /// album of a song, in the title and artist of an album, or in the name of an artist or a
    /// playlist. Songs whose title starts with the query come first.
    fn search(&self, query: &str) -> Result<SearchResults, ProviderError> {
        let catalog = self.catalog();
        let query = text::fold(query);
        if query.is_empty() {
            return Ok(SearchResults::default());
        }
        let words: Vec<&str> = query.split(' ').collect();
        let matches = |haystack: &str| words.iter().all(|word| haystack.contains(word));

        let mut songs: Vec<(u8, usize)> = catalog
            .songs_in_order
            .iter()
            .filter(|&&i| matches(&catalog.tracks[i].search))
            .map(|&i| {
                let title = &catalog.tracks[i].title_key;
                let rank = if title.starts_with(&query) { 0 } else if title.contains(&query) { 1 } else { 2 };
                (rank, i)
            })
            .collect();
        songs.sort_by_key(|&(rank, _)| rank);

        let albums = catalog
            .albums
            .iter()
            .enumerate()
            .filter(|(_, album)| matches(&text::fold(&format!("{} {}", album.title, album.artist))))
            .take(MAX_CARDS_FOUND)
            .map(|(a, _)| album_card(&catalog, a))
            .collect();
        let artists = catalog
            .artists
            .iter()
            .enumerate()
            .filter(|(_, artist)| matches(&text::fold(&artist.name)))
            .take(MAX_CARDS_FOUND)
            .map(|(r, _)| artist_card(&catalog, r))
            .collect();
        let playlists = catalog
            .playlists
            .iter()
            .enumerate()
            .filter(|(_, list)| matches(&text::fold(&list.title)))
            .take(MAX_CARDS_FOUND)
            .map(|(p, _)| playlist_card(&catalog, p))
            .collect();

        Ok(SearchResults {
            songs: songs.into_iter().take(MAX_SONGS_FOUND).map(|(_, i)| track_of(&catalog, i)).collect(),
            albums,
            artists,
            playlists,
        })
    }

    fn album(&self, album_id: &str) -> Result<AlbumDetail, ProviderError> {
        let catalog = self.catalog();
        let a = known(ids::kind_of(album_id), Kind::Album).then(|| catalog.album_index(album_id)).flatten();
        let a = a.ok_or(ProviderError::NotFound)?;
        Ok(AlbumDetail {
            album: album_card(&catalog, a),
            tracks: catalog.albums[a].tracks.iter().map(|&i| track_of(&catalog, i)).collect(),
        })
    }

    /// `top_songs` has no play counts to go by, so it is the first songs by album order.
    fn artist(&self, artist_id: &str) -> Result<ArtistDetail, ProviderError> {
        let catalog = self.catalog();
        let r = known(ids::kind_of(artist_id), Kind::Artist).then(|| catalog.artist_index(artist_id)).flatten();
        let r = r.ok_or(ProviderError::NotFound)?;
        let artist = &catalog.artists[r];
        Ok(ArtistDetail {
            artist: artist_card(&catalog, r),
            top_songs: artist.tracks.iter().take(ARTIST_TOP_SONGS).map(|&i| track_of(&catalog, i)).collect(),
            albums: artist.albums.iter().map(|&a| album_card(&catalog, a)).collect(),
        })
    }

    /// The songs of an `.m3u` / `.m3u8` file that are in the library. Lines that point outside
    /// the library or to missing files are skipped.
    fn playlist(&self, playlist_id: &str) -> Result<Vec<Track>, ProviderError> {
        let catalog = self.catalog();
        let p = known(ids::kind_of(playlist_id), Kind::Playlist).then(|| catalog.playlist_index(playlist_id)).flatten();
        let file = &catalog.playlists[p.ok_or(ProviderError::NotFound)?].file;
        let bytes = fs::read(&file.path).map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => ProviderError::NotFound,
            _ => ProviderError::Unavailable("no se pudo leer la lista".into()),
        })?;
        let folder = Path::new(&file.path).parent().unwrap_or(Path::new(""));
        let songs = playlist::parse(&playlist::decode(&bytes), folder);
        Ok(songs
            .iter()
            .filter_map(|variants| {
                variants.iter().find_map(|path| catalog.track_by_path.get(path.to_str()?).copied())
            })
            .map(|i| track_of(&catalog, i))
            .collect())
    }

    /// The reference to a file that is still there. The quality limit is ignored: a local file
    /// has no bandwidth to save and cannot be converted, so `format` tells what it really is.
    fn stream(&self, native_id: &str, _request: &StreamRequest) -> Result<StreamInfo, ProviderError> {
        let catalog = self.catalog();
        let i = catalog.track_index(native_id).ok_or(ProviderError::NotFound)?;
        let entry = &catalog.entries[i];
        let path = Path::new(&entry.path);
        if !path.is_file() {
            return Err(if Path::new(&entry.root).is_dir() {
                ProviderError::NotFound
            } else {
                ProviderError::Unavailable("la carpeta de música no está disponible".into())
            });
        }
        let mut info = StreamInfo::file(path);
        let mode = self.gain_mode();
        info.gain_db = gain_db(&entry.tags, mode);
        info.peak = peak(&entry.tags, mode);
        info.mime = mime_of(&entry.audio);
        info.bitrate = entry.audio.bitrate_kbps.map(|kbps| kbps.saturating_mul(1000));
        info.format = Some(stream_format(&entry.audio));
        Ok(info)
    }

    fn find_by_isrc(&self, isrc: &str) -> Result<Option<Track>, ProviderError> {
        let catalog = self.catalog();
        let isrc = text::normalize_isrc(isrc);
        Ok(catalog.track_by_isrc(&isrc).map(|i| track_of(&catalog, i)))
    }

    /// A `.lrc` file with the same name next to the song, or else synced lyrics (LRC text) in
    /// its tags. Plain unsynced lyrics are not returned: they are not LRC.
    fn lyrics_lrc(&self, native_id: &str) -> Result<String, ProviderError> {
        let catalog = self.catalog();
        let i = catalog.track_index(native_id).ok_or(ProviderError::NotFound)?;
        let entry = &catalog.entries[i];
        let path = Path::new(&entry.path);

        for extension in ["lrc", "LRC"] {
            if let Ok(bytes) = fs::read(path.with_extension(extension)) {
                let lrc = playlist::decode(&bytes);
                if !lrc.trim().is_empty() {
                    return Ok(lrc);
                }
            }
        }
        if let Ok(probed) = probe::probe_file(path, entry.size)
            && let Some(lyrics) = probed.lyrics.filter(|lyrics| looks_like_lrc(lyrics))
        {
            return Ok(lyrics);
        }
        Err(ProviderError::NotFound)
    }

    /// A local library has no likes: this is every song, by artist, album and track number.
    fn liked_songs(&self) -> Result<Vec<Track>, ProviderError> {
        let catalog = self.catalog();
        Ok(catalog.songs_in_order.iter().map(|&i| track_of(&catalog, i)).collect())
    }

    fn library_playlists(&self) -> Result<Vec<PlaylistCard>, ProviderError> {
        let catalog = self.catalog();
        Ok((0..catalog.playlists.len()).map(|p| playlist_card(&catalog, p)).collect())
    }

    /// By artist, then year.
    fn library_albums(&self) -> Result<Vec<AlbumCard>, ProviderError> {
        let catalog = self.catalog();
        Ok((0..catalog.albums.len()).map(|a| album_card(&catalog, a)).collect())
    }

    fn library_artists(&self) -> Result<Vec<ArtistCard>, ProviderError> {
        let catalog = self.catalog();
        Ok((0..catalog.artists.len()).map(|r| artist_card(&catalog, r)).collect())
    }
}

fn known(found: Option<Kind>, wanted: Kind) -> bool {
    found == Some(wanted)
}

fn track_of(catalog: &Catalog, i: usize) -> Track {
    let entry = &catalog.entries[i];
    let record = &catalog.tracks[i];
    Track {
        id: record.id.clone(),
        title: display_title(entry),
        artist: display_artist(entry),
        album: entry.tags.album.clone(),
        album_id: record.album.map(|a| catalog.albums[a].id.clone()),
        duration: entry.audio.duration_ms.map(Duration::from_millis),
        thumbnail: record.thumbnail.clone(),
        isrc: entry.tags.isrc.clone(),
        format: Some(stream_format(&entry.audio)),
    }
}

fn album_card(catalog: &Catalog, a: usize) -> AlbumCard {
    let album = &catalog.albums[a];
    AlbumCard {
        id: album.id.clone(),
        title: album.title.clone(),
        artist: album.artist.clone(),
        year: album.year,
        thumbnail: album.thumbnail.clone(),
    }
}

fn artist_card(catalog: &Catalog, r: usize) -> ArtistCard {
    let artist = &catalog.artists[r];
    ArtistCard { id: artist.id.clone(), name: artist.name.clone(), thumbnail: artist.thumbnail.clone() }
}

fn playlist_card(catalog: &Catalog, p: usize) -> PlaylistCard {
    let list = &catalog.playlists[p];
    PlaylistCard { id: list.id.clone(), title: list.title.clone(), author: None, thumbnail: None }
}

/// The peak (linear, 1.0 is full scale) that goes with the gain `gain_db` picks: the same kind,
/// so an album gain is not limited by a track peak. `None` without gain, or with a peak that
/// makes no sense.
fn peak(tags: &Tags, mode: GainMode) -> Option<f32> {
    let (first, second) = match mode {
        GainMode::Off => return None,
        GainMode::Track => (
            (tags.replaygain_track_gain, tags.replaygain_track_peak),
            (tags.replaygain_album_gain, tags.replaygain_album_peak),
        ),
        GainMode::Album => (
            (tags.replaygain_album_gain, tags.replaygain_album_peak),
            (tags.replaygain_track_gain, tags.replaygain_track_peak),
        ),
    };
    let chosen = if first.0.is_some() { first.1 } else if second.0.is_some() { second.1 } else { first.1.or(second.1) };
    chosen.filter(|value| value.is_finite() && *value > 0.)
}

/// ReplayGain in dB for the mode, falling back to the other kind when the chosen one is
/// missing. Clamped, since a bad tag should not blow up the volume.
fn gain_db(tags: &Tags, mode: GainMode) -> f32 {
    let gain = match mode {
        GainMode::Off => None,
        GainMode::Track => tags.replaygain_track_gain.or(tags.replaygain_album_gain),
        GainMode::Album => tags.replaygain_album_gain.or(tags.replaygain_track_gain),
    };
    gain.unwrap_or(0.).clamp(-30., 30.)
}

/// What the file really is. PCM is [`Codec::Aiff`] or [`Codec::Wav`] depending on the container.
fn stream_format(audio: &AudioInfo) -> StreamFormat {
    let codec = match audio.codec.as_str() {
        "flac" => Codec::Flac,
        "alac" => Codec::Alac,
        "aac" => Codec::Aac,
        "mp3" => Codec::Mp3,
        "vorbis" => Codec::Vorbis,
        "opus" => Codec::Opus,
        "pcm" if audio.container == "aiff" => Codec::Aiff,
        "pcm" => Codec::Wav,
        other => Codec::Other(other.trim_start_matches("other:").to_string()),
    };
    let lossless = codec.lossless();
    StreamFormat {
        codec,
        bitrate_kbps: audio.bitrate_kbps,
        sample_rate: audio.sample_rate,
        bit_depth: if lossless { audio.bits_per_sample.and_then(|bits| u8::try_from(bits).ok()) } else { None },
    }
}

fn mime_of(audio: &AudioInfo) -> Option<String> {
    let mime = match (audio.codec.as_str(), audio.container.as_str()) {
        ("flac", _) => "audio/flac",
        ("mp3", _) => "audio/mpeg",
        ("alac" | "aac", _) => "audio/mp4",
        ("vorbis", _) => "audio/ogg",
        ("opus", _) => "audio/ogg; codecs=opus",
        ("pcm", "aiff") => "audio/aiff",
        ("pcm", _) => "audio/wav",
        _ => return None,
    };
    Some(mime.to_string())
}

/// At least one line that starts with a `[mm:ss` timestamp.
fn looks_like_lrc(text: &str) -> bool {
    text.lines().any(|line| {
        let Some(rest) = line.trim_start().strip_prefix('[') else { return false };
        let digits = rest.chars().take_while(char::is_ascii_digit).count();
        digits > 0 && rest[digits..].starts_with(':')
    })
}

/// Shuffles with a clock-seeded xorshift: the random shelf only needs to differ between visits.
fn shuffle(items: &mut [usize]) {
    let mut state = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0x9E37_79B9, |d| d.as_nanos() as u64) | 1;
    for i in (1..items.len()).rev() {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        items.swap(i, (state % (i as u64 + 1)) as usize);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pcm(container: &str) -> AudioInfo {
        AudioInfo {
            codec: "pcm".into(),
            container: container.into(),
            sample_rate: Some(44_100),
            bits_per_sample: Some(16),
            ..AudioInfo::default()
        }
    }

    #[test]
    fn aiff_pcm_is_reported_as_aiff_and_keeps_its_mime() {
        let audio = pcm("aiff");
        let format = stream_format(&audio);
        assert_eq!(format.codec, Codec::Aiff);
        assert_eq!(format.bit_depth, Some(16));
        assert_eq!(mime_of(&audio).as_deref(), Some("audio/aiff"));
    }

    #[test]
    fn wav_pcm_stays_wav() {
        let audio = pcm("wav");
        assert_eq!(stream_format(&audio).codec, Codec::Wav);
        assert_eq!(mime_of(&audio).as_deref(), Some("audio/wav"));
    }
}
