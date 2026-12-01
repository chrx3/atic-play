//! A scripted provider for tests. Behind the `testing` feature outside this crate.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::sync::PoisonError;
use std::time::{Duration, SystemTime};

use crate::error::ProviderError;
use crate::provider::{Capabilities, Provider, ProviderInfo, ProviderStatus};
use crate::quality::{Codec, Quality, StreamFormat, StreamRequest};
use crate::stream::StreamInfo;
use crate::types::{SearchResults, Shelf, Track, Card};

/// Every capability on.
pub fn full_caps() -> Capabilities {
    Capabilities {
        catalog: true,
        library: true,
        stream: true,
        write: true,
        lyrics: true,
        isrc_lookup: true,
        radio: true,
        history: true,
    }
}

/// Plays and can be searched, nothing else.
pub fn catalog_caps() -> Capabilities {
    Capabilities { catalog: true, stream: true, ..Capabilities::default() }
}

/// A song with a native id.
pub fn track(id: &str, title: &str, artist: &str, secs: u64) -> Track {
    Track {
        id: id.into(),
        title: title.into(),
        artist: artist.into(),
        duration: Some(Duration::from_secs(secs)),
        ..Track::default()
    }
}

pub fn with_isrc(mut track: Track, isrc: &str) -> Track {
    track.isrc = Some(isrc.into());
    track
}

/// What the fake streams for each quality cap.
pub fn format_for(quality: Quality) -> StreamFormat {
    match quality {
        Quality::Low => StreamFormat::lossy(Codec::Aac, 64),
        Quality::Normal => StreamFormat::lossy(Codec::Aac, 128),
        Quality::High => StreamFormat::lossy(Codec::Aac, 256),
        Quality::Lossless => StreamFormat::lossless_pcm(Codec::Flac, 16, 44_100),
        Quality::HiRes => StreamFormat::lossless_pcm(Codec::Flac, 24, 96_000),
    }
}

#[derive(Default)]
struct State {
    status: Option<ProviderStatus>,
    /// Operation name (`"stream"`, `"search"`, `"isrc"`) -> error it always answers.
    failures: HashMap<&'static str, ProviderError>,
    /// Native id -> what the next `stream` calls for it answer, in order.
    stream_script: HashMap<String, VecDeque<Result<StreamInfo, ProviderError>>>,
    calls: Vec<String>,
}

/// A provider that answers from a list of songs and a script, and remembers every call.
///
/// Calls are logged as `search:<query>`, `isrc:<code>` and `stream:<native id>:<max quality>`.
pub struct FakeProvider {
    info: ProviderInfo,
    tracks: Vec<Track>,
    ceiling: Quality,
    stream_ttl: Option<Duration>,
    state: Mutex<State>,
}

impl FakeProvider {
    pub fn new(id: &str, capabilities: Capabilities) -> Self {
        Self {
            info: ProviderInfo {
                id: id.into(),
                kind: "fake".into(),
                name: id.to_uppercase(),
                capabilities,
            },
            tracks: Vec::new(),
            ceiling: Quality::HiRes,
            stream_ttl: None,
            state: Mutex::default(),
        }
    }

    /// The catalog: searched, looked up by ISRC and streamed.
    pub fn with_tracks(mut self, tracks: Vec<Track>) -> Self {
        self.tracks = tracks;
        self
    }

    /// The best quality it really has: asking for more still gives this.
    pub fn with_ceiling(mut self, ceiling: Quality) -> Self {
        self.ceiling = ceiling;
        self
    }

    /// Default streams expire this long after they are made.
    pub fn with_stream_ttl(mut self, ttl: Duration) -> Self {
        self.stream_ttl = Some(ttl);
        self
    }

    pub fn set_status(&self, status: ProviderStatus) {
        self.state().status = Some(status);
    }

    /// Makes `operation` (`"stream"`, `"search"` or `"isrc"`) answer `error` from now on.
    pub fn fail(&self, operation: &'static str, error: ProviderError) {
        self.state().failures.insert(operation, error);
    }

    pub fn heal(&self, operation: &'static str) {
        self.state().failures.remove(operation);
    }

    /// The next `stream` call for `native_id` answers `result`.
    pub fn queue_stream(&self, native_id: &str, result: Result<StreamInfo, ProviderError>) {
        self.state().stream_script.entry(native_id.into()).or_default().push_back(result);
    }

    pub fn calls(&self) -> Vec<String> {
        self.state().calls.clone()
    }

    pub fn calls_starting_with(&self, prefix: &str) -> Vec<String> {
        self.calls().into_iter().filter(|call| call.starts_with(prefix)).collect()
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn record(&self, call: String) -> Result<(), ProviderError> {
        let mut state = self.state();
        state.calls.push(call);
        Ok(())
    }

    fn failure(&self, operation: &'static str) -> Result<(), ProviderError> {
        match self.state().failures.get(operation) {
            Some(error) => Err(error.clone()),
            None => Ok(()),
        }
    }

    fn need(&self, allowed: bool) -> Result<(), ProviderError> {
        if allowed { Ok(()) } else { Err(ProviderError::Unsupported) }
    }

    fn default_stream(&self, native_id: &str, request: &StreamRequest) -> StreamInfo {
        let given = request.max.min(self.ceiling);
        let mut info = StreamInfo::http(format!("https://fake/{}/{native_id}", self.info.id));
        info.format = Some(format_for(given));
        info.expires_at = self.stream_ttl.map(|ttl| SystemTime::now() + ttl);
        info
    }
}

impl Provider for FakeProvider {
    fn info(&self) -> ProviderInfo {
        self.info.clone()
    }

    fn status(&self) -> ProviderStatus {
        self.state().status.unwrap_or(ProviderStatus::Connected)
    }

    fn home(&self) -> Result<Vec<Shelf>, ProviderError> {
        self.need(self.info.capabilities.catalog)?;
        Ok(vec![Shelf {
            title: "Para ti".into(),
            cards: self.tracks.iter().cloned().map(Card::Song).collect(),
        }])
    }

    fn search(&self, query: &str) -> Result<SearchResults, ProviderError> {
        self.need(self.info.capabilities.catalog)?;
        self.record(format!("search:{query}"))?;
        self.failure("search")?;
        let words: Vec<String> = query.to_lowercase().split_whitespace().map(str::to_string).collect();
        let songs = self
            .tracks
            .iter()
            .filter(|track| {
                let haystack = format!("{} {}", track.title, track.artist).to_lowercase();
                words.iter().any(|word| haystack.contains(word.as_str()))
            })
            .cloned()
            .collect();
        Ok(SearchResults { songs, ..SearchResults::default() })
    }

    fn find_by_isrc(&self, isrc: &str) -> Result<Option<Track>, ProviderError> {
        self.need(self.info.capabilities.isrc_lookup)?;
        self.record(format!("isrc:{isrc}"))?;
        self.failure("isrc")?;
        Ok(self.tracks.iter().find(|track| track.isrc.as_deref() == Some(isrc)).cloned())
    }

    fn stream(&self, native_id: &str, request: &StreamRequest) -> Result<StreamInfo, ProviderError> {
        self.need(self.info.capabilities.stream)?;
        self.record(format!("stream:{native_id}:{:?}", request.max))?;
        self.failure("stream")?;
        let scripted = self
            .state()
            .stream_script
            .get_mut(native_id)
            .and_then(VecDeque::pop_front);
        if let Some(result) = scripted {
            return result;
        }
        if self.tracks.iter().any(|track| track.id == native_id) {
            Ok(self.default_stream(native_id, request))
        } else {
            Err(ProviderError::NotFound)
        }
    }

    fn liked_songs(&self) -> Result<Vec<Track>, ProviderError> {
        self.need(self.info.capabilities.library)?;
        Ok(self.tracks.clone())
    }

    fn set_liked(&self, _native_id: &str, _liked: bool) -> Result<(), ProviderError> {
        self.need(self.info.capabilities.write)
    }

    fn add_to_playlist(&self, _playlist_id: &str, _native_id: &str) -> Result<(), ProviderError> {
        self.need(self.info.capabilities.write)
    }

    fn create_playlist(&self, _title: &str, _native_id: &str) -> Result<String, ProviderError> {
        self.need(self.info.capabilities.write)?;
        Ok("new-playlist".into())
    }
}
