//! A seekable source that downloads the file in byte ranges.
//!
//! Symphonia wants a `MediaSource`: something it can read and seek. We give it one that fetches
//! 512 KiB at a time with `Range: bytes=a-b`, keeps a prefetch thread running ahead of the
//! reader, and can jump to any offset without downloading what is in between.

use std::io::{self, Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread;
use std::time::{Duration, Instant};

use symphonia::core::io::MediaSource;

/// How many bytes we ask for in each range request.
pub const CHUNK: u64 = 512 * 1024;

/// How much we like to have downloaded ahead of the reader.
const PREFETCH_TARGET: usize = 1024 * 1024;

/// How many times we try again when the network hiccups.
const RETRIES: u32 = 3;

/// How long a request may take before we give up on it.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// How long the reader waits for data before the download is declared stuck.
pub const STALL_TIMEOUT: Duration = Duration::from_secs(15);

/// When this many consumed bytes are at the front of the buffer, they are dropped: the decoder
/// reads through the file, and keeping what it already played would end up holding the whole song.
const COMPACT_AT: usize = 1024 * 1024;

/// The `Range` header we send for `[start, end]`.
pub fn range_header(start: u64, end: u64) -> String {
    format!("bytes={start}-{end}")
}

/// `true` for the status codes a retry can fix: rate limits and server-side hiccups.
fn is_transient_status(code: u16) -> bool {
    matches!(code, 408 | 425 | 429) || (500..=599).contains(&code)
}

/// The agent every track downloads with: a new one per song would pay a new TLS handshake each
/// time and throw away its connections. `ureq::Agent` is cheap to clone (it shares the pool).
fn shared_agent() -> ureq::Agent {
    static AGENT: std::sync::OnceLock<ureq::Agent> = std::sync::OnceLock::new();
    AGENT
        .get_or_init(|| {
            ureq::Agent::config_builder()
                .http_status_as_error(false)
                .timeout_global(Some(REQUEST_TIMEOUT))
                .user_agent("atic-play/0.1")
                .build()
                .new_agent()
        })
        .clone()
}

/// The last byte of the range we ask for, clamped to the size of the file when we know it.
pub fn range_end(start: u64, total: Option<u64>) -> u64 {
    match total {
        Some(total) if total > 0 => start.saturating_add(CHUNK - 1).min(total - 1),
        _ => start.saturating_add(CHUNK - 1),
    }
}

/// Pulls the total size out of a `Content-Range` header (`bytes 0-1023/4096`).
pub fn total_from_content_range(value: &str) -> Option<u64> {
    let (_, total) = value.split_once('/')?;
    let total = total.trim();
    if total == "*" {
        return None;
    }
    total.parse().ok()
}

/// Pulls the total size out of a `Content-Length` header.
pub fn total_from_content_length(value: &str) -> Option<u64> {
    value.trim().parse().ok()
}

/// Why a download did not work out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FetchError {
    /// The server said no. Trying again will not help.
    Fatal(String),
    /// The network stumbled. Trying again might help.
    Transient(String),
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FetchError::Fatal(msg) | FetchError::Transient(msg) => f.write_str(msg),
        }
    }
}

/// The state of the download.
#[derive(Debug)]
struct State {
    /// Absolute offset of `buf[0]`.
    start: u64,
    /// The bytes we have downloaded.
    buf: Vec<u8>,
    /// Where the reader is inside `buf`.
    pos: usize,
    /// The offset of the next range request.
    next: u64,
    /// Last byte of the contiguous data already here or being downloaded: everything between
    /// `start` and here will be in `buf` when the ranges finish, so a seek into it can wait
    /// instead of throwing the download away.
    fill_end: u64,
    /// Set when the server refused or the network died.
    error: Option<String>,
    /// Set when there is nothing left to download.
    eof: bool,
    /// Bumped on every seek; downloads from an older epoch are dropped.
    epoch: u64,
}

/// A callback that is called when new data arrives.
struct OnData(Box<dyn Fn() + Send + Sync>);

impl OnData {
    fn call(&self) {
        (self.0)();
    }
}

impl std::fmt::Debug for OnData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OnData")
    }
}

#[derive(Debug)]
struct Inner {
    url: String,
    headers: Vec<(String, String)>,
    agent: ureq::Agent,
    state: Mutex<State>,
    /// Wakes the reader and the prefetcher up.
    signal: Condvar,
    /// The size of the file, 0 when we do not know it yet.
    total: AtomicU64,
    /// Set when nobody wants the data anymore.
    cancelled: AtomicBool,
    /// Called when new data arrives, so the engine knows the load is moving forward.
    on_data: OnData,
}

/// A file we read over HTTP, in ranges.
#[derive(Debug)]
pub struct HttpSource {
    inner: Arc<Inner>,
}

impl HttpSource {
    /// Opens `url` for reading.
    ///
    /// When the size is not known yet, the first range is fetched right away: the MP4 demuxer
    /// needs the total length to allow seeking.
    pub fn new(
        url: &str,
        headers: &[(String, String)],
        content_length: Option<u64>,
        on_data: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self, FetchError> {
        let agent = shared_agent();

        let inner = Arc::new(Inner {
            url: url.to_string(),
            headers: headers.to_vec(),
            agent,
            state: Mutex::new(State {
                start: 0,
                buf: Vec::new(),
                pos: 0,
                next: 0,
                fill_end: 0,
                error: None,
                eof: false,
                epoch: 0,
            }),
            signal: Condvar::new(),
            total: AtomicU64::new(content_length.unwrap_or(0)),
            cancelled: AtomicBool::new(false),
            on_data: OnData(Box::new(on_data)),
        });

        if content_length.is_none() {
            // Learn how big the file is before anybody asks.
            let end = range_end(0, None);
            let received = fetch_into(&inner, 0, end, 0)?;
            let mut state = inner.state.lock().unwrap_or_else(|err| err.into_inner());
            state.next = received;
            state.fill_end = received.saturating_sub(1);
            // A range that came short means the file ended: asking for more would only fail.
            if received < end.saturating_add(1) {
                state.eof = true;
            }
            drop(state);
            inner.on_data.call();
        }

        let weak = Arc::downgrade(&inner);
        thread::Builder::new()
            .name("atic-audio-fetch".into())
            .spawn(move || prefetch_loop(weak))
            .map_err(|err| FetchError::Fatal(format!("no se pudo iniciar la descarga: {err}")))?;

        Ok(HttpSource { inner })
    }

    /// The size of the file, when we know it.
    pub fn total_len(&self) -> Option<u64> {
        match self.inner.total.load(Ordering::Relaxed) {
            0 => None,
            total => Some(total),
        }
    }

    /// A handle that can stop the download from anywhere.
    pub fn cancel_handle(&self) -> CancelHandle {
        CancelHandle {
            inner: Arc::clone(&self.inner),
        }
    }
}

/// Stops a download that is still running.
#[derive(Clone, Debug)]
pub struct CancelHandle {
    inner: Arc<Inner>,
}

impl CancelHandle {
    /// Why the download failed, if it did. The demuxer often loses the reason (a probe that cannot
    /// read just says it found no format), so the decoder asks here.
    pub fn failure(&self) -> Option<String> {
        self.inner.state.lock().unwrap_or_else(|err| err.into_inner()).error.clone()
    }

    /// Asks the prefetcher to stop.
    pub fn cancel(&self) {
        self.inner.cancelled.store(true, Ordering::Relaxed);
        self.inner.signal.notify_all();
    }
}

/// Downloads `start..=end`, appending every piece to the buffer as it arrives so the reader (the
/// decoder) can start before the whole range is here, and retrying only what is left when the
/// network stumbles.
fn fetch_into(inner: &Inner, start: u64, end: u64, epoch: u64) -> Result<u64, FetchError> {
    if start > end {
        return Ok(0);
    }
    let mut appended = 0;
    let mut last = None;
    for attempt in 0..RETRIES {
        let from = start + appended;
        if from > end {
            break;
        }
        match fetch_piece(inner, from, end, epoch, &mut appended) {
            Ok(()) => return Ok(appended),
            Err(FetchError::Fatal(msg)) => return Err(FetchError::Fatal(msg)),
            Err(FetchError::Transient(msg)) => {
                last = Some(msg);
                if attempt + 1 < RETRIES {
                    thread::sleep(Duration::from_millis(250 * (attempt as u64 + 1)));
                }
            }
        }
    }
    if appended > 0 && start + appended > end {
        return Ok(appended);
    }
    Err(FetchError::Transient(
        last.unwrap_or_else(|| "la descarga falló".into()),
    ))
}

/// One range request, streamed into the buffer. `appended` counts what this range has added so far
/// (including earlier attempts), so a retry asks for the rest.
fn fetch_piece(
    inner: &Inner,
    start: u64,
    end: u64,
    epoch: u64,
    appended: &mut u64,
) -> Result<(), FetchError> {
    let requested = Instant::now();
    let mut request = inner
        .agent
        .get(&inner.url)
        .header("Range", range_header(start, end));
    for (name, value) in &inner.headers {
        request = request.header(name.as_str(), value.as_str());
    }

    let mut response = request.call().map_err(|err| match err {
        ureq::Error::StatusCode(code) => FetchError::Fatal(format!("HTTP {code}")),
        other => FetchError::Transient(other.to_string()),
    })?;

    let status = response.status().as_u16();
    let content_range = response
        .headers()
        .get("content-range")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let content_length = response
        .headers()
        .get("content-length")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);

    match status {
        200 | 206 => {}
        // The signed URLs of the stream stop working after a while: the app has to ask for a new
        // one, so these get the message `crate::is_source_expired` recognises.
        401 | 403 | 410 => {
            log::debug!("range {start}-{end}: HTTP {status}, the URL looks expired");
            return Err(FetchError::Fatal(crate::SOURCE_EXPIRED_MESSAGE.into()));
        }
        416 => return Ok(()),
        code if is_transient_status(code) => {
            return Err(FetchError::Transient(format!("HTTP {code}")));
        }
        code => return Err(FetchError::Fatal(format!("HTTP {code}"))),
    }

    if status == 200 && start != 0 {
        return Err(FetchError::Fatal(
            "el servidor no respeta los rangos pedidos".into(),
        ));
    }

    // Learn the size of the file if we can.
    let total = content_range
        .as_deref()
        .and_then(total_from_content_range)
        .or_else(|| {
            if status == 200 {
                content_length
                    .as_deref()
                    .and_then(total_from_content_length)
            } else {
                None
            }
        });
    if let Some(total) = total {
        inner.total.store(total, Ordering::Relaxed);
    }

    let mut piece = vec![0u8; 32 * 1024];
    let mut left = end.saturating_sub(start).saturating_add(1);
    let mut reader = response.body_mut().as_reader();
    let mut first = true;
    while left > 0 {
        let want = piece.len().min(left as usize);
        let read = reader
            .read(&mut piece[..want])
            .map_err(|err| FetchError::Transient(err.to_string()))?;
        if read == 0 {
            break;
        }
        {
            let mut state = inner.state.lock().unwrap_or_else(|err| err.into_inner());
            // The reader jumped while this range was on its way: throw it away.
            if state.epoch != epoch {
                return Ok(());
            }
            state.buf.extend_from_slice(&piece[..read]);
            state.next = start + *appended + read as u64;
        }
        *appended += read as u64;
        left -= read as u64;
        if first {
            log::debug!(
                "range {start}-{end}: first {read} bytes after {:?}",
                requested.elapsed()
            );
            first = false;
        }
        inner.on_data.call();
        inner.signal.notify_all();
    }
    log::debug!(
        "range {start}-{end}: complete after {:?}",
        requested.elapsed()
    );
    Ok(())
}

/// Keeps the download ahead of the reader.
///
/// The thread lives as long as the source does: when the file ends it waits for the reader to
/// jump somewhere else instead of quitting, otherwise the next seek would wait forever for data
/// that nobody is going to download.
fn prefetch_loop(weak: Weak<Inner>) {
    loop {
        let Some(inner) = weak.upgrade() else { return };
        if inner.cancelled.load(Ordering::Relaxed) {
            return;
        }

        let (start, end, epoch, total) = {
            let mut state = inner.state.lock().unwrap_or_else(|err| err.into_inner());
            loop {
                if inner.cancelled.load(Ordering::Relaxed) {
                    return;
                }
                if state.error.is_some() {
                    return;
                }
                let buffered = state.buf.len().saturating_sub(state.pos);
                // At the end of the file there is nothing to download: wait for a seek.
                if !state.eof && buffered < PREFETCH_TARGET {
                    break;
                }
                let (guard, _) = inner
                    .signal
                    .wait_timeout(state, Duration::from_millis(100))
                    .unwrap_or_else(|err| err.into_inner());
                state = guard;
            }
            let total = match inner.total.load(Ordering::Relaxed) {
                0 => None,
                total => Some(total),
            };
            let end = range_end(state.next, total);
            state.fill_end = state.fill_end.max(end);
            (state.next, end, state.epoch, total)
        };

        if matches!(total, Some(total) if start >= total) {
            let mut state = inner.state.lock().unwrap_or_else(|err| err.into_inner());
            state.eof = true;
            drop(state);
            inner.signal.notify_all();
            continue;
        }

        let received = match fetch_into(&inner, start, end, epoch) {
            Ok(received) => received,
            Err(err) => {
                if let Some(inner) = weak.upgrade() {
                    let mut state = inner.state.lock().unwrap_or_else(|err| err.into_inner());
                    if state.epoch == epoch && state.error.is_none() {
                        state.error = Some(err.to_string());
                    }
                    inner.signal.notify_all();
                }
                return;
            }
        };

        let Some(inner) = weak.upgrade() else { return };
        let mut state = inner.state.lock().unwrap_or_else(|err| err.into_inner());
        if state.epoch != epoch {
            // The reader jumped somewhere else while we were downloading: throw this away.
            continue;
        }
        state.next = start + received;
        let total = inner.total.load(Ordering::Relaxed);
        if received == 0 || (total > 0 && state.next >= total) || received < end - start + 1 {
            state.eof = true;
        }
        drop(state);
        inner.on_data.call();
        inner.signal.notify_all();
    }
}

impl Read for HttpSource {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let waiting_since = Instant::now();
        loop {
            if state.pos >= COMPACT_AT && state.pos <= state.buf.len() {
                // Everything before `pos` has been read: drop it and move the window.
                let used = state.pos;
                state.buf.drain(..used);
                state.start += used as u64;
                state.pos = 0;
            }
            if state.pos < state.buf.len() {
                let count = (state.buf.len() - state.pos).min(buf.len());
                buf[..count].copy_from_slice(&state.buf[state.pos..state.pos + count]);
                state.pos += count;
                self.inner.signal.notify_all();
                return Ok(count);
            }
            if let Some(error) = state.error.clone() {
                return Err(io::Error::other(error));
            }
            if state.eof {
                return Ok(0);
            }
            if self.inner.cancelled.load(Ordering::Relaxed) {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "descarga cancelada",
                ));
            }
            if waiting_since.elapsed() > STALL_TIMEOUT {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "la descarga se estancó: el servidor no mandó más datos",
                ));
            }
            let (guard, _) = self
                .inner
                .signal
                .wait_timeout(state, Duration::from_millis(100))
                .unwrap_or_else(|err| err.into_inner());
            state = guard;
        }
    }
}

impl Seek for HttpSource {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let target = match pos {
            SeekFrom::Start(offset) => offset,
            SeekFrom::Current(delta) => {
                let current = state.start + state.pos as u64;
                if delta < 0 {
                    current.saturating_sub(delta.unsigned_abs())
                } else {
                    current.saturating_add(delta as u64)
                }
            }
            SeekFrom::End(delta) => {
                let total = self.inner.total.load(Ordering::Relaxed);
                if total == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "tamaño desconocido",
                    ));
                }
                let total = total as i64;
                (total + delta).max(0) as u64
            }
        };

        log::debug!("source: seek to {target}");
        let total = self.inner.total.load(Ordering::Relaxed);
        if total > 0 && target >= total {
            // The demuxer (and the app's timeline) can ask for the end: that is EOF, not a range
            // request that fails. A new epoch drops whatever range was on its way.
            state.epoch = state.epoch.wrapping_add(1);
            state.buf.clear();
            state.start = total;
            state.pos = 0;
            state.next = total;
            state.fill_end = total;
            state.eof = true;
            self.inner.signal.notify_all();
            return Ok(target);
        }

        // The bytes may already be here: moving the cursor is much cheaper than asking the
        // server for them again.
        let buffered_end = state.start + state.buf.len() as u64;
        if target >= state.start && target < buffered_end {
            state.pos = (target - state.start) as usize;
            self.inner.signal.notify_all();
            return Ok(target);
        }

        // The byte is in the span the downloader already asked for: the data will arrive right
        // here. Waiting for it is what keeps the fragmented MP4 demuxer (which moves forward
        // fragment by fragment) from cancelling and re-requesting the whole range each time.
        if target >= state.start && target <= state.fill_end {
            state.pos = (target - state.start) as usize;
            self.inner.signal.notify_all();
            return Ok(target);
        }

        state.epoch = state.epoch.wrapping_add(1);
        state.buf.clear();
        state.pos = 0;
        state.start = target;
        state.next = target;
        state.fill_end = target;
        state.eof = false;
        self.inner.signal.notify_all();
        Ok(target)
    }
}

impl MediaSource for HttpSource {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        self.total_len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_range_header_is_the_one_the_server_expects() {
        assert_eq!(range_header(0, 524_287), "bytes=0-524287");
        assert_eq!(range_header(1_000_000, 1_524_287), "bytes=1000000-1524287");
    }

    #[test]
    fn ranges_are_512_kib_big() {
        assert_eq!(range_end(0, None), 512 * 1024 - 1);
        assert_eq!(range_end(4096, None), 4096 + 512 * 1024 - 1);
    }

    #[test]
    fn the_last_range_stops_at_the_end_of_the_file() {
        assert_eq!(range_end(0, Some(1000)), 999);
        assert_eq!(range_end(900, Some(1000)), 999);
        assert_eq!(range_end(1000, Some(1000)), 999);
    }

    #[test]
    fn the_size_comes_from_the_content_range() {
        assert_eq!(
            total_from_content_range("bytes 0-524287/1234567"),
            Some(1_234_567)
        );
        assert_eq!(total_from_content_range("bytes 100-199/200"), Some(200));
        assert_eq!(total_from_content_range("bytes 0-1/*"), None);
        assert_eq!(total_from_content_range("nonsense"), None);
    }

    #[test]
    fn only_rate_limits_and_server_errors_are_worth_retrying() {
        assert!(is_transient_status(429));
        assert!(is_transient_status(503));
        assert!(is_transient_status(500));
        assert!(!is_transient_status(403));
        assert!(!is_transient_status(404));
        assert!(!is_transient_status(410));
    }

    #[test]
    fn the_size_comes_from_the_content_length() {
        assert_eq!(total_from_content_length("4096"), Some(4096));
        assert_eq!(total_from_content_length("nope"), None);
    }
}

#[cfg(test)]
mod network_tests {
    use super::*;
    use crate::testing;
    use std::io::Write;

    /// Reads a file over HTTP using range requests.
    ///
    /// It needs a socket, so it is ignored by default. Run it by hand with
    /// `cargo test -p play-audio -- --ignored`.
    #[test]
    #[ignore]
    fn reads_ranges_over_http() {
        // A file of 1000 bytes, served with range support.
        let body: Vec<u8> = (0..1000u32).map(|value| (value % 251) as u8).collect();
        let server = testing::serve(body.clone());

        let mut source =
            HttpSource::new(&server.url, &[], None, || {}).expect("the download starts");
        assert_eq!(source.total_len(), Some(1000));

        // Reading from the start gives the whole file.
        let mut all = Vec::new();
        source.read_to_end(&mut all).expect("the file arrives");
        assert_eq!(all, body);

        // Seeking jumps to another range without downloading what is in between.
        let mut source =
            HttpSource::new(&server.url, &[], Some(1000), || {}).expect("the download starts");
        source.seek(SeekFrom::Start(500)).expect("the seek works");
        let mut tail = Vec::new();
        source.read_to_end(&mut tail).expect("the tail arrives");
        assert_eq!(tail, body[500..]);
    }

    /// A URL that stops working while the file is being downloaded ends the read with the
    /// message the app recognises as "expired".
    #[test]
    #[ignore]
    fn a_refused_range_mid_download_reads_as_an_expired_url() {
        // Bigger than what the download keeps ahead, so more requests are needed.
        let body = vec![7u8; 3 * 1024 * 1024];
        let server = testing::serve(body);
        let mut source =
            HttpSource::new(&server.url, &[], None, || {}).expect("the download starts");
        let mut some = vec![0u8; 100 * 1024];
        source.read_exact(&mut some).expect("the first bytes arrive");

        server.set_status(403);
        let mut rest = Vec::new();
        let err = source.read_to_end(&mut rest).expect_err("the download is refused");
        assert!(crate::is_source_expired(&err.to_string()), "{err}");
    }

    #[test]
    #[ignore]
    fn a_refused_first_range_is_an_expired_url() {
        let server = testing::serve(vec![0u8; 1000]);
        server.set_status(403);
        let err = HttpSource::new(&server.url, &[], None, || {}).expect_err("refused");
        assert!(crate::is_source_expired(&err.to_string()), "{err}");
        assert!(matches!(err, FetchError::Fatal(_)));
    }

    /// The download may not die when the file ends: a seek back has to work.
    ///
    /// This is what kept the engine in `Loading` forever: the download stopped at the end of the
    /// file and nobody was left to fetch the bytes the demuxer asked for after the jump.
    #[test]
    #[ignore]
    fn the_download_survives_a_jump_back_to_the_beginning() {
        let body: Vec<u8> = (0..1000u32).map(|value| (value % 251) as u8).collect();
        let server = testing::serve(body.clone());

        let mut source =
            HttpSource::new(&server.url, &[], Some(1000), || {}).expect("the download starts");

        // Read the whole file: the download reaches the end.
        let mut all = Vec::new();
        source.read_to_end(&mut all).expect("the file arrives");
        assert_eq!(all, body);

        // Jump back to the beginning: the bytes have to arrive again.
        source.seek(SeekFrom::Start(0)).expect("the seek works");
        let mut again = Vec::new();
        source
            .read_to_end(&mut again)
            .expect("the file arrives again");
        assert_eq!(again, body);
    }

    /// A seek to the end of the file is EOF, not a failed download.
    #[test]
    #[ignore]
    fn a_seek_to_the_end_is_the_end() {
        let body: Vec<u8> = (0..1000u32).map(|value| (value % 251) as u8).collect();
        let server = testing::serve(body.clone());
        let mut source =
            HttpSource::new(&server.url, &[], Some(1000), || {}).expect("the download starts");
        source.seek(SeekFrom::Start(1000)).expect("the seek works");
        let mut rest = Vec::new();
        source.read_to_end(&mut rest).expect("EOF is fine");
        assert!(rest.is_empty());
    }

    /// The buffer drops what was already read: a long song is not kept in memory.
    #[test]
    #[ignore]
    fn the_buffer_does_not_keep_the_whole_file() {
        let body: Vec<u8> = (0..3_000_000u32).map(|value| (value % 251) as u8).collect();
        let server = testing::serve(body.clone());
        let mut source = HttpSource::new(
            &server.url,
            &[],
            Some(body.len() as u64),
            || {},
        )
        .expect("the download starts");
        let mut all = Vec::new();
        source.read_to_end(&mut all).expect("the file arrives");
        assert_eq!(all, body);
        let buffered = source
            .inner
            .state
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .buf
            .len();
        assert!(
            buffered < 2 * COMPACT_AT + CHUNK as usize,
            "the buffer kept {buffered} bytes"
        );
    }

    /// A jump into the range that is on its way waits for it instead of cancelling it and asking
    /// for the same bytes again: the MP4 demuxer moves forward fragment by fragment at the start.
    #[test]
    #[ignore]
    fn a_forward_seek_into_the_arriving_range_does_not_start_over() {
        let body: Vec<u8> = (0..2_000_000u32).map(|value| (value % 251) as u8).collect();
        let server = testing::serve(body.clone());

        let mut source = HttpSource::new(&server.url, &[], Some(body.len() as u64), || {})
            .expect("the download starts");

        // Time for the prefetcher to claim the first range (512 KiB).
        std::thread::sleep(Duration::from_millis(30));
        source
            .seek(SeekFrom::Start(100_000))
            .expect("the seek works");

        let mut chunk = vec![0u8; 1_000];
        source.read_exact(&mut chunk).expect("the bytes arrive");
        assert_eq!(chunk, body[100_000..101_000]);
        // One range, or two if the first was already complete: never one per jump.
        let requests = server.requests();
        assert!(
            requests <= 2,
            "the download started over: {requests} requests"
        );
    }

    /// The bytes that are already downloaded are not asked for again.
    #[test]
    #[ignore]
    fn a_jump_inside_the_buffer_does_not_download_again() {
        let body: Vec<u8> = (0..1000u32).map(|value| (value % 251) as u8).collect();
        let server = testing::serve(body.clone());

        let mut source =
            HttpSource::new(&server.url, &[], Some(1000), || {}).expect("the download starts");

        // Read the first bytes: the download goes on in the background.
        let mut head = Vec::new();
        source.read_to_end(&mut head).expect("the file arrives");
        assert_eq!(head, body);

        let before = server.requests();

        // Jump inside the downloaded data: no new request is needed.
        source.seek(SeekFrom::Start(10)).expect("the seek works");
        let mut middle = vec![0u8; 100];
        source.read_exact(&mut middle).expect("the bytes arrive");
        assert_eq!(middle, body[10..110]);
        assert_eq!(
            server.requests(),
            before,
            "no hace falta descargar otra vez"
        );
    }

    /// A reader that waits too long gives up with an error instead of hanging.
    #[test]
    #[ignore]
    fn a_stalled_download_gives_up() {
        // A server that promises a thousand bytes, sends ten and then goes quiet.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("the socket opens");
        let address = listener.local_addr().expect("the socket has an address");
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut buffer = [0u8; 1024];
                let _ = stream.read(&mut buffer);
                let head = "HTTP/1.1 206 Partial Content\r\n\
                            Content-Range: bytes 0-1023/1024\r\n\
                            Content-Length: 1024\r\n\
                            Connection: close\r\n\r\n";
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&[0u8; 10]);
                let _ = stream.flush();
                // And then nothing: the reader waits for the rest of the file.
                thread::sleep(Duration::from_secs(60));
            }
        });

        let url = format!("http://{address}/audio.m4a");
        let mut source =
            HttpSource::new(&url, &[], Some(1024), || {}).expect("the download starts");

        let mut buf = [0u8; 16];
        let started = Instant::now();
        let result = loop {
            match source.read(&mut buf) {
                Ok(0) => break Ok(0),
                Ok(_) => continue,
                Err(err) => break Err(err),
            }
        };
        let elapsed = started.elapsed();

        let err = result.expect_err("la descarga should've fallen");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(
            elapsed >= STALL_TIMEOUT,
            "falló demasiado pronto: {elapsed:?}"
        );
    }
}
