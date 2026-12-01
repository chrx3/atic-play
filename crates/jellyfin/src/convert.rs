//! From the server's objects to the neutral types of `play-provider`.

use std::time::Duration;

use play_provider::{AlbumCard, ArtistCard, Codec, PlaylistCard, StreamFormat, Track};

use crate::client::Client;
use crate::model::{BaseItem, LyricDto};

/// The signed url of a cover: 300 px wide, enough for the UI. It carries the login token:
/// never log it.
pub(crate) fn cover_url(client: &Client, token: &str, item_id: &str) -> String {
    client.cover_url(token, item_id)
}

/// The cover of an item: its own `Primary` image when it has one.
fn own_cover(client: &Client, token: &str, item: &BaseItem) -> Option<String> {
    item.image_tags.contains_key("Primary").then(|| cover_url(client, token, &item.id))
}

/// The cover of a song: songs rarely carry their own image, so the album one is used.
fn song_cover(client: &Client, token: &str, song: &BaseItem) -> Option<String> {
    if let Some(album_id) = song.album_id.as_deref().filter(|id| !id.is_empty()) {
        return Some(cover_url(client, token, album_id));
    }
    own_cover(client, token, song)
}

fn non_empty(text: Option<&str>) -> Option<&str> {
    text.map(str::trim).filter(|text| !text.is_empty())
}

/// The display artist of a song: the full credit (`ArtistItems`) first, then the plain list.
pub(crate) fn artist_name(song: &BaseItem) -> String {
    let credited: Vec<&str> =
        song.artist_items.iter().map(|artist| artist.name.trim()).filter(|name| !name.is_empty()).collect();
    if !credited.is_empty() {
        return credited.join(", ");
    }
    let plain: Vec<&str> = song.artists.iter().map(|name| name.trim()).filter(|name| !name.is_empty()).collect();
    plain.join(", ")
}

/// The display artist of an album or its header.
fn album_artist(item: &BaseItem) -> String {
    let credited: Vec<&str> =
        item.album_artists.iter().map(|artist| artist.name.trim()).filter(|name| !name.is_empty()).collect();
    if !credited.is_empty() {
        return credited.join(", ");
    }
    non_empty(item.album_artist.as_deref()).unwrap_or_default().to_string()
}

/// 100 ns .NET ticks to whole milliseconds.
pub(crate) fn ticks_to_ms(ticks: i64) -> i64 {
    ticks / 10_000
}

fn duration_of(ticks: Option<i64>) -> Option<Duration> {
    ticks
        .filter(|ticks| *ticks > 0)
        .map(ticks_to_ms)
        .filter(|ms| *ms > 0)
        .map(|ms| Duration::from_millis(ms as u64))
}

pub(crate) fn track(client: &Client, token: &str, song: &BaseItem) -> Track {
    Track {
        id: song.id.clone(),
        title: song.name.clone(),
        artist: artist_name(song),
        album: non_empty(song.album.as_deref()).map(str::to_string),
        album_id: song.album_id.clone().filter(|id| !id.is_empty()),
        duration: duration_of(song.run_time_ticks.or_else(|| song.media_sources.first().and_then(|source| source.run_time_ticks))),
        thumbnail: song_cover(client, token, song),
        isrc: song.provider_ids.get("ISRC").map(|code| code.trim()).filter(|code| !code.is_empty()).map(str::to_string),
        format: format_of(song),
    }
}

pub(crate) fn album_card(client: &Client, token: &str, album: &BaseItem) -> AlbumCard {
    AlbumCard {
        id: album.id.clone(),
        title: album.name.clone(),
        artist: album_artist(album),
        year: album.production_year.filter(|year| *year > 0),
        thumbnail: own_cover(client, token, album),
    }
}

pub(crate) fn artist_card(client: &Client, token: &str, artist: &BaseItem) -> ArtistCard {
    ArtistCard {
        id: artist.id.clone(),
        name: artist.name.clone(),
        thumbnail: own_cover(client, token, artist),
    }
}

pub(crate) fn playlist_card(client: &Client, token: &str, playlist: &BaseItem) -> PlaylistCard {
    PlaylistCard {
        id: playlist.id.clone(),
        title: playlist.name.clone(),
        // Jellyfin playlists have no author; the count is not shown either.
        author: None,
        thumbnail: own_cover(client, token, playlist),
    }
}

/// What the file is, from the first audio stream of its first source. `None` when the server
/// says nothing usable.
pub(crate) fn format_of(item: &BaseItem) -> Option<StreamFormat> {
    let source = item.media_sources.first()?;
    let stream = source.media_streams.iter().find(|stream| stream.kind.eq_ignore_ascii_case("Audio")).or_else(|| source.media_streams.first())?;
    let codec = codec_of(stream.codec.as_deref())?;
    Some(StreamFormat {
        // The bitrate of a lossless file is not a quality setting; the badge uses depth and rate.
        bitrate_kbps: if codec.lossless() {
            None
        } else {
            stream.bit_rate.or(source.bitrate).filter(|bitrate| *bitrate > 0).map(|bitrate| bitrate / 1000).filter(|kbps| *kbps > 0)
        },
        sample_rate: stream.sample_rate.filter(|rate| *rate > 0),
        bit_depth: stream.bit_depth.filter(|depth| *depth > 0).and_then(|depth| u8::try_from(depth).ok()),
        codec,
    })
}

fn codec_of(name: Option<&str>) -> Option<Codec> {
    match name.unwrap_or_default().trim().to_ascii_lowercase().as_str() {
        "mp3" => Some(Codec::Mp3),
        "aac" => Some(Codec::Aac),
        "flac" => Some(Codec::Flac),
        "alac" => Some(Codec::Alac),
        "vorbis" => Some(Codec::Vorbis),
        "opus" => Some(Codec::Opus),
        "wav" | "wave" | "pcm" => Some(Codec::Wav),
        "aiff" => Some(Codec::Aiff),
        "" => None,
        other => Some(Codec::Other(other.to_string())),
    }
}

/// The gain to even out the volume, in dB: what the server computed for this song, if any.
pub(crate) fn gain_db(song: &BaseItem) -> f32 {
    song.normalization_gain.filter(|gain| gain.is_finite()).map_or(0., |gain| gain as f32)
}

/// The synced lyrics as LRC (`[mm:ss.cc]line`), or `None` when the server only has plain text
/// or nothing. Lines without a start time are skipped; `Start` is in 100 ns ticks.
pub(crate) fn synced_lrc(lyrics: &LyricDto) -> Option<String> {
    let mut out = String::new();
    for line in &lyrics.lyrics {
        let Some(start) = line.start else { continue };
        let millis = ticks_to_ms(start).max(0);
        let centis = millis / 10;
        let text = line.text.split_whitespace().collect::<Vec<_>>().join(" ");
        out.push_str(&format!("[{:02}:{:02}.{:02}]{text}\n", centis / 6000, centis / 100 % 60, centis % 100));
    }
    (!out.is_empty()).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ticks_become_milliseconds() {
        assert_eq!(ticks_to_ms(0), 0);
        assert_eq!(ticks_to_ms(10_000), 1);
        // A real line of the demo: 83 s in.
        assert_eq!(ticks_to_ms(830_000_000), 83_000);
        assert_eq!(duration_of(Some(2_675_461_220)), Some(Duration::from_millis(267_546)));
        assert_eq!(duration_of(Some(0)), None);
        assert_eq!(duration_of(Some(-5)), None);
        assert_eq!(duration_of(None), None);
    }

    #[test]
    fn synced_lyrics_come_back_as_lrc() {
        let lyrics: LyricDto = serde_json::from_str(
            r#"{"Lyrics":[
                {"Text":"(Instrumental)","Start":0},
                {"Text":"  Silent a coiled   demon ","Start":830000000},
                {"Text":"no time"}]}"#,
        )
        .unwrap();
        assert_eq!(synced_lrc(&lyrics).unwrap(), "[00:00.00](Instrumental)\n[01:23.00]Silent a coiled demon\n");
    }

    #[test]
    fn plain_lyrics_do_not_count() {
        let plain: LyricDto = serde_json::from_str(r#"{"Lyrics":[{"Text":"sin tiempos"}]}"#).unwrap();
        assert_eq!(synced_lrc(&plain), None);
        assert_eq!(synced_lrc(&LyricDto::default()), None);
    }
}
