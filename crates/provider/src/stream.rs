//! A playable stream and where its bytes are.

use std::fmt;
use std::path::PathBuf;
use std::time::SystemTime;

use crate::quality::StreamFormat;

/// Where the audio bytes are.
#[derive(Clone, PartialEq)]
pub enum StreamLocation {
    /// A remote file. `url` and `headers` may carry tokens: never log them.
    Http {
        url: String,
        headers: Vec<(String, String)>,
        len: Option<u64>,
    },
    /// A file on this computer.
    File(PathBuf),
}

impl fmt::Debug for StreamLocation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StreamLocation::Http { headers, len, .. } => f
                .debug_struct("Http")
                .field("url", &"<redacted>")
                .field("headers", &format_args!("<{} redacted>", headers.len()))
                .field("len", len)
                .finish(),
            StreamLocation::File(path) => f.debug_tuple("File").field(path).finish(),
        }
    }
}

/// A playable stream, ready for the audio engine.
#[derive(Clone, PartialEq)]
pub struct StreamInfo {
    pub location: StreamLocation,
    /// Extra gain in dB for volume normalization.
    pub gain_db: f32,
    /// The highest sample of the song, 1.0 being full scale (the ReplayGain peak). With it the
    /// player keeps the gain from pushing the loudest sample past full scale. `None` when the
    /// provider does not know it.
    pub peak: Option<f32>,
    /// e.g. `audio/mp4; codecs="mp4a.40.2"`, for the logs.
    pub mime: Option<String>,
    /// Bits per second, for the logs.
    pub bitrate: Option<u32>,
    pub format: Option<StreamFormat>,
    /// When the url stops working. `None` means the provider did not say.
    pub expires_at: Option<SystemTime>,
}

impl StreamInfo {
    pub fn http(url: impl Into<String>) -> Self {
        Self::at(StreamLocation::Http { url: url.into(), headers: Vec::new(), len: None })
    }

    pub fn file(path: impl Into<PathBuf>) -> Self {
        Self::at(StreamLocation::File(path.into()))
    }

    fn at(location: StreamLocation) -> Self {
        Self { location, gain_db: 0., peak: None, mime: None, bitrate: None, format: None, expires_at: None }
    }

    pub fn url(&self) -> Option<&str> {
        match &self.location {
            StreamLocation::Http { url, .. } => Some(url),
            StreamLocation::File(_) => None,
        }
    }

    pub fn headers(&self) -> &[(String, String)] {
        match &self.location {
            StreamLocation::Http { headers, .. } => headers,
            StreamLocation::File(_) => &[],
        }
    }

    pub fn content_length(&self) -> Option<u64> {
        match &self.location {
            StreamLocation::Http { len, .. } => *len,
            StreamLocation::File(_) => None,
        }
    }
}

/// The url and the headers can carry tokens, so `Debug` (and therefore any `{:?}` in a log)
/// never prints them.
impl fmt::Debug for StreamInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StreamInfo")
            .field("location", &self.location)
            .field("gain_db", &self.gain_db)
            .field("peak", &self.peak)
            .field("mime", &self.mime)
            .field("bitrate", &self.bitrate)
            .field("format", &self.format)
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_never_prints_the_url_or_the_headers() {
        let mut info = StreamInfo::http("https://cdn.example/audio?token=SECRET123");
        if let StreamLocation::Http { headers, .. } = &mut info.location {
            headers.push(("Authorization".into(), "Bearer SECRET456".into()));
            headers.push(("Cookie".into(), "SID=SECRET789".into()));
        }
        let text = format!("{info:?} {:?}", info.location);
        assert!(!text.contains("SECRET"), "{text}");
        assert!(!text.contains("cdn.example"), "{text}");
        assert!(!text.contains("Authorization"), "{text}");
        assert!(text.contains("<redacted>"), "{text}");
        assert!(text.contains("<2 redacted>"), "{text}");
    }

    #[test]
    fn a_new_stream_has_no_peak() {
        assert_eq!(StreamInfo::http("https://x/y").peak, None);
        assert_eq!(StreamInfo::file("/music/a.flac").peak, None);
    }

    #[test]
    fn files_show_their_path() {
        let info = StreamInfo::file("/music/a.flac");
        assert!(format!("{info:?}").contains("/music/a.flac"));
        assert_eq!(info.url(), None);
        assert!(info.headers().is_empty());
    }

    #[test]
    fn accessors_read_the_http_location() {
        let mut info = StreamInfo::http("https://x/y");
        if let StreamLocation::Http { headers, len, .. } = &mut info.location {
            headers.push(("Range".into(), "bytes=0-".into()));
            *len = Some(1234);
        }
        assert_eq!(info.url(), Some("https://x/y"));
        assert_eq!(info.headers().len(), 1);
        assert_eq!(info.content_length(), Some(1234));
    }
}
