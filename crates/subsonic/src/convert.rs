//! From the server's objects to the neutral types of `play-provider`.

use std::time::Duration;

use play_provider::{
    AlbumCard, ArtistCard, Codec, PlaylistCard, StreamFormat, Track,
};

use crate::client::Client;
use crate::config::ReplayGainMode;
use crate::model::{Album, Artist, Playlist, Song};

/// Side of the covers we ask for, in pixels.
const COVER_SIZE: &str = "300";

/// The signed url of a cover. It carries the login token or the API key: never log it.
pub(crate) fn cover_url(client: &Client, cover_art: &str) -> String {
    client.url("getCoverArt", &[("id", cover_art), ("size", COVER_SIZE)])
}

fn thumbnail(client: &Client, cover_art: Option<&str>) -> Option<String> {
    cover_art.filter(|id| !id.is_empty()).map(|id| cover_url(client, id))
}

fn non_empty(text: Option<&str>) -> Option<&str> {
    text.map(str::trim).filter(|text| !text.is_empty())
}

pub(crate) fn track(client: &Client, song: &Song) -> Track {
    // `displayArtist` is the full credit ("A feat. B"); `artist` is only one name.
    let artist = non_empty(song.display_artist.as_deref())
        .or_else(|| non_empty(song.artist.as_deref()))
        .unwrap_or_default();
    Track {
        id: song.id.clone(),
        title: song.title.clone(),
        artist: artist.to_string(),
        album: non_empty(song.album.as_deref()).map(str::to_string),
        album_id: song.album_id.clone().filter(|id| !id.is_empty()),
        duration: song
            .duration
            .filter(|seconds| seconds.is_finite() && *seconds > 0.)
            .map(Duration::from_secs_f64),
        thumbnail: thumbnail(client, song.cover_art.as_deref()),
        isrc: song.isrc.iter().map(|code| code.trim()).find(|code| !code.is_empty()).map(str::to_string),
        format: format_of(song),
    }
}

pub(crate) fn album_card(client: &Client, album: &Album) -> AlbumCard {
    AlbumCard {
        id: album.id.clone(),
        title: album.name.clone(),
        artist: album.artist.clone().unwrap_or_default(),
        year: album.year.filter(|year| *year > 0),
        thumbnail: thumbnail(client, album.cover_art.as_deref()),
    }
}

/// The album as the header of its own page: the credit prefers `displayArtist`.
pub(crate) fn album_header(client: &Client, album: &Album) -> AlbumCard {
    let mut card = album_card(client, album);
    if let Some(credit) = non_empty(album.display_artist.as_deref()) {
        card.artist = credit.to_string();
    }
    card
}

pub(crate) fn artist_card(client: &Client, artist: &Artist) -> ArtistCard {
    ArtistCard {
        id: artist.id.clone(),
        name: artist.name.clone(),
        thumbnail: thumbnail(client, artist.cover_art.as_deref()),
    }
}

pub(crate) fn playlist_card(client: &Client, playlist: &Playlist) -> PlaylistCard {
    PlaylistCard {
        id: playlist.id.clone(),
        title: playlist.name.clone(),
        author: non_empty(playlist.owner.as_deref()).map(str::to_string),
        thumbnail: thumbnail(client, playlist.cover_art.as_deref()),
    }
}

/// What the file is, from the tags the server reports. `None` when it does not say.
pub(crate) fn format_of(song: &Song) -> Option<StreamFormat> {
    // 0 means "does not apply" (lossy files have no bit depth) or "unknown".
    let positive = |value: Option<u32>| value.filter(|value| *value > 0);
    let bit_depth = positive(song.bit_depth).and_then(|depth| u8::try_from(depth).ok());
    let codec = codec_of(song.suffix.as_deref(), song.content_type.as_deref(), bit_depth.is_some())?;
    let lossless = codec.lossless();
    Some(StreamFormat {
        // The bitrate of a lossless file is not a quality setting; the badge uses depth and rate.
        bitrate_kbps: if lossless { None } else { positive(song.bit_rate) },
        sample_rate: positive(song.sampling_rate),
        bit_depth,
        codec,
    })
}

/// The codec from the file extension, or from the content type when there is no extension.
/// `m4a` holds AAC or ALAC; only ALAC files report a bit depth.
fn codec_of(suffix: Option<&str>, content_type: Option<&str>, has_bit_depth: bool) -> Option<Codec> {
    let suffix = suffix.unwrap_or_default().trim().trim_start_matches('.').to_ascii_lowercase();
    let from_suffix = match suffix.as_str() {
        "mp3" => Some(Codec::Mp3),
        "flac" => Some(Codec::Flac),
        "m4a" | "mp4" | "m4b" if has_bit_depth => Some(Codec::Alac),
        "m4a" | "mp4" | "m4b" | "aac" => Some(Codec::Aac),
        "alac" => Some(Codec::Alac),
        "ogg" | "oga" => Some(Codec::Vorbis),
        "opus" => Some(Codec::Opus),
        "wav" | "wave" => Some(Codec::Wav),
        "" => None,
        other => Some(Codec::Other(other.to_string())),
    };
    if from_suffix.is_some() {
        return from_suffix;
    }
    let content_type = content_type?.split(';').next()?.trim().to_ascii_lowercase();
    match content_type.as_str() {
        "audio/mpeg" | "audio/mp3" => Some(Codec::Mp3),
        "audio/flac" | "audio/x-flac" => Some(Codec::Flac),
        "audio/mp4" | "audio/x-m4a" | "audio/m4a" if has_bit_depth => Some(Codec::Alac),
        "audio/mp4" | "audio/x-m4a" | "audio/m4a" | "audio/aac" => Some(Codec::Aac),
        "audio/ogg" | "audio/vorbis" => Some(Codec::Vorbis),
        "audio/opus" => Some(Codec::Opus),
        "audio/wav" | "audio/x-wav" | "audio/wave" => Some(Codec::Wav),
        _ => None,
    }
}

/// The ReplayGain to apply, in dB: the chosen kind first, then the other, then the server's
/// fallback.
pub(crate) fn gain_db(song: &Song, mode: ReplayGainMode) -> f32 {
    let Some(gain) = &song.replay_gain else { return 0. };
    let (first, second) = match mode {
        ReplayGainMode::Track => (gain.track_gain, gain.album_gain),
        ReplayGainMode::Album => (gain.album_gain, gain.track_gain),
    };
    first
        .or(second)
        .or(gain.fallback_gain)
        .filter(|value| value.is_finite())
        .map_or(0., |value| value as f32)
}

/// The peak that goes with the gain [`gain_db`] picks: the one of the same kind, so a track gain
/// is never limited by an album peak. `None` when the server sent no usable peak.
pub(crate) fn peak(song: &Song, mode: ReplayGainMode) -> Option<f32> {
    let gain = song.replay_gain.as_ref()?;
    let (first, second) = match mode {
        ReplayGainMode::Track => ((gain.track_gain, gain.track_peak), (gain.album_gain, gain.album_peak)),
        ReplayGainMode::Album => ((gain.album_gain, gain.album_peak), (gain.track_gain, gain.track_peak)),
    };
    let chosen = if first.0.is_some() { first.1 } else if second.0.is_some() { second.1 } else { first.1.or(second.1) };
    chosen.filter(|value| value.is_finite() && *value > 0.).map(|value| value as f32)
}
