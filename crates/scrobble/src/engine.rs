//! The background scrobbler: it watches what plays and reports it to both services.
//!
//! The app only calls [`Scrobbler::now_playing`], [`Scrobbler::track_started`],
//! [`Scrobbler::track_finished`] and [`Scrobbler::scrobble`]; everything else happens in a
//! background thread, so the UI never waits for the network:
//!
//! * `track_started` sends `playing_now` to both services (best effort, never queued) and
//!   remembers the play.
//! * `track_finished` registers the scrobble when the standard rule holds (the song lasts at
//!   least 30 s and was heard for at least half of it or four minutes, whichever comes first).
//!   Calling it twice for the same play reports once: repeats start with a new
//!   `track_started`, which is what counts as a new play.
//! * Finished plays wait in a persistent queue (`scrobble-queue.json` next to the data the app
//!   hands over) and are sent in batches, retrying with exponential backoff. Scrobbles older
//!   than 14 days and queues longer than 1000 entries per service are trimmed.
//!
//! Everything is blocking inside the worker thread: the public methods only post messages.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use crate::error::ScrobbleError;
use crate::lastfm::LastFmClient;
use crate::listenbrainz::{self, ListenBrainzClient};
use crate::queue::{Destination, QueueStore, QueuedScrobble};
use crate::retry::backoff_delay;
use crate::types::{
    DestinationState, DestinationStatuses, LastFmConfig, ListenBrainzConfig, ScrobbleConfig,
    TrackInfo, should_scrobble,
};

/// How often the worker retries the queues on its own.
const FLUSH_INTERVAL: Duration = Duration::from_secs(30);

/// What the UI thread asks the worker to do.
enum Message {
    /// Announce what is sounding, without touching the current play.
    NowPlaying(TrackInfo),
    /// A new play started: remember it and announce it.
    TrackStarted(TrackInfo),
    /// The current play ended after this many heard seconds.
    TrackFinished {
        played_secs: u64,
    },
    /// Register this play explicitly (e.g. the app already did the accounting).
    ScrobbleExplicit(TrackInfo, u64),
    /// Try to send the queues now, ignoring the backoff.
    Flush,
    /// Save the queues and stop the thread.
    Shutdown,
}

/// The play the worker is watching.
struct CurrentTrack {
    track: TrackInfo,
    scrobbled: bool,
}

/// The worker state: clients, queues, statuses and retry timers.
pub(crate) struct Engine {
    lb: Option<ListenBrainzClient>,
    lfm: Option<EngineLastFm>,
    queue: QueueStore,
    statuses: Arc<Mutex<DestinationStatuses>>,
    current: Option<CurrentTrack>,
    last_notified: Option<(String, Instant)>,
    lb_failures: u32,
    lfm_failures: u32,
    lb_next: Instant,
    lfm_next: Instant,
}

pub(crate) struct EngineLastFm {
    client: LastFmClient,
    session_key: String,
}

impl Engine {
    pub(crate) fn new(config: &ScrobbleConfig, dir: &Path) -> Self {
        Self::with_clients(
            QueueStore::open(dir),
            lb_client(config),
            lfm_client(config),
            Arc::new(Mutex::new(DestinationStatuses {
                listenbrainz: initial_state(config.listenbrainz.as_ref().map(ListenBrainzConfig::is_active).unwrap_or(false)),
                lastfm: initial_state(config.lastfm.as_ref().map(LastFmConfig::is_active).unwrap_or(false)),
            })),
        )
    }

    pub(crate) fn with_clients(
        queue: QueueStore,
        lb: Option<ListenBrainzClient>,
        lfm: Option<EngineLastFm>,
        statuses: Arc<Mutex<DestinationStatuses>>,
    ) -> Self {
        Self {
            lb,
            lfm,
            queue,
            statuses,
            current: None,
            last_notified: None,
            lb_failures: 0,
            lfm_failures: 0,
            lb_next: Instant::now(),
            lfm_next: Instant::now(),
        }
    }

    fn handle(&mut self, message: Message) {
        match message {
            Message::NowPlaying(track) => {
                if track.is_valid() {
                    self.send_now_playing(&track);
                }
            }
            Message::TrackStarted(track) => self.on_track_started(track),
            Message::TrackFinished { played_secs } => {
                self.on_track_finished(played_secs, listenbrainz::now_unix_secs());
            }
            Message::ScrobbleExplicit(track, played_secs) => {
                if track.is_valid() && should_scrobble(track.duration_ms, played_secs) {
                    self.enqueue(track, listenbrainz::now_unix_secs());
                }
            }
            Message::Flush => self.flush(true),
            Message::Shutdown => {}
        }
    }

    /// A new play started: remember it and announce it.
    fn on_track_started(&mut self, track: TrackInfo) {
        if !track.is_valid() {
            return;
        }
        self.current = Some(CurrentTrack { track: track.clone(), scrobbled: false });
        // A new play always announces itself, even when it is the same song on repeat.
        self.last_notified = None;
        self.send_now_playing(&track);
    }

    /// The current play ended: queue the scrobble when the rule holds, exactly once per play.
    fn on_track_finished(&mut self, played_secs: u64, now_secs: i64) {
        let Some(current) = self.current.as_mut() else {
            return;
        };
        if current.scrobbled {
            return;
        }
        current.scrobbled = true;
        if !should_scrobble(current.track.duration_ms, played_secs) {
            return;
        }
        let track = current.track.clone();
        self.enqueue(track, now_secs);
    }

    /// Adds a finished play to every active queue and tries to send them.
    fn enqueue(&mut self, track: TrackInfo, now_secs: i64) {
        let entry = QueuedScrobble::new(track, now_secs);
        if self.lb.is_some() {
            self.queue.push(Destination::ListenBrainz, entry.clone(), now_secs);
        }
        if self.lfm.is_some() {
            self.queue.push(Destination::LastFm, entry, now_secs);
        }
        self.flush(false);
    }

    /// Tells both services what is sounding. Best effort: failures only show in the status.
    fn send_now_playing(&mut self, track: &TrackInfo) {
        // The app may call `now_playing` and `track_started` for the same song: announce it
        // once every 30 seconds at most.
        let now = Instant::now();
        if self
            .last_notified
            .as_ref()
            .is_some_and(|(fingerprint, at)| *fingerprint == track.fingerprint() && now - *at < Duration::from_secs(30))
        {
            return;
        }
        self.last_notified = Some((track.fingerprint(), now));

        if let Some(lb) = &self.lb {
            self.set_status(Destination::ListenBrainz, match lb.submit_playing_now(track) {
                Ok(()) => DestinationState::Connected,
                Err(error) => status_for(&error),
            });
        }
        if let Some(lfm) = &self.lfm {
            self.set_status(Destination::LastFm, match lfm
                .client
                .update_now_playing(&lfm.session_key, track)
            {
                Ok(()) => DestinationState::Connected,
                Err(error) => status_for(&error),
            });
        }
    }

    /// Sends every queue whose backoff already expired (`force` skips the wait).
    pub(crate) fn flush(&mut self, force: bool) {
        self.queue.prune_all(listenbrainz::now_unix_secs());
        self.flush_destination(Destination::ListenBrainz, force);
        self.flush_destination(Destination::LastFm, force);
    }

    fn flush_destination(&mut self, destination: Destination, force: bool) {
        let active = match destination {
            Destination::ListenBrainz => self.lb.is_some(),
            Destination::LastFm => self.lfm.is_some(),
        };
        if !active || self.queue.len(destination) == 0 {
            return;
        }
        let next = match destination {
            Destination::ListenBrainz => self.lb_next,
            Destination::LastFm => self.lfm_next,
        };
        if !force && Instant::now() < next {
            return;
        }
        let batch = match destination {
            Destination::ListenBrainz => listenbrainz::MAX_BATCH,
            Destination::LastFm => crate::lastfm::MAX_BATCH,
        };
        loop {
            let pending: Vec<QueuedScrobble> = self.queue.pending(destination).to_vec();
            if pending.is_empty() {
                self.succeed(destination);
                break;
            }
            let result = match destination {
                Destination::ListenBrainz => self
                    .lb
                    .as_ref()
                    .expect("checked above")
                    .submit_scrobbles(&pending),
                Destination::LastFm => {
                    let lfm = self.lfm.as_ref().expect("checked above");
                    lfm.client.scrobble_batch(&lfm.session_key, &pending)
                }
            };
            match result {
                Ok(()) => {
                    let count = pending.len();
                    self.queue.remove_sent(destination, count);
                    self.succeed(destination);
                    break;
                }
                Err(ScrobbleError::Api { .. }) => {
                    // The server refuses this batch for good (a malformed listen): drop it so
                    // one poisoned entry cannot block the whole queue, then try the rest.
                    log::warn!(
                        "el servicio rechazó un grupo de scrobbles y se descarta; se sigue con el resto"
                    );
                    self.queue.remove_sent(destination, batch.min(pending.len()));
                    self.fail(destination, &ScrobbleError::Temporary {
                        service: match destination {
                            Destination::ListenBrainz => crate::error::Service::ListenBrainz,
                            Destination::LastFm => crate::error::Service::LastFm,
                        },
                        detail: "rechazado".to_string(),
                    });
                }
                Err(error) => {
                    self.fail(destination, &error);
                    break;
                }
            }
        }
    }

    fn succeed(&mut self, destination: Destination) {
        match destination {
            Destination::ListenBrainz => {
                self.lb_failures = 0;
                self.lb_next = Instant::now();
            }
            Destination::LastFm => {
                self.lfm_failures = 0;
                self.lfm_next = Instant::now();
            }
        }
        self.set_status(destination, DestinationState::Connected);
    }

    fn fail(&mut self, destination: Destination, error: &ScrobbleError) {
        let wait = match error {
            ScrobbleError::RateLimited { retry_after_secs, .. } => {
                Duration::from_secs((*retry_after_secs).clamp(1, 3_600))
            }
            _ => backoff_delay(self.failures(destination)),
        };
        match destination {
            Destination::ListenBrainz => {
                self.lb_failures = self.lb_failures.saturating_add(1);
                self.lb_next = Instant::now() + wait;
            }
            Destination::LastFm => {
                self.lfm_failures = self.lfm_failures.saturating_add(1);
                self.lfm_next = Instant::now() + wait;
            }
        }
        self.set_status(destination, status_for(error));
    }

    fn failures(&self, destination: Destination) -> u32 {
        match destination {
            Destination::ListenBrainz => self.lb_failures,
            Destination::LastFm => self.lfm_failures,
        }
    }

    fn set_status(&self, destination: Destination, state: DestinationState) {
        if let Ok(mut statuses) = self.statuses.lock() {
            match destination {
                Destination::ListenBrainz => statuses.listenbrainz = state,
                Destination::LastFm => statuses.lastfm = state,
            }
        }
    }
}

/// The state of a destination that was never tried yet.
fn initial_state(active: bool) -> DestinationState {
    if active { DestinationState::Offline } else { DestinationState::Disabled }
}

/// Builds the ListenBrainz client when the configuration can be used.
fn lb_client(config: &ScrobbleConfig) -> Option<ListenBrainzClient> {
    config
        .listenbrainz
        .as_ref()
        .filter(|lb| lb.is_active())
        .map(ListenBrainzClient::new)
}

/// Builds the Last.fm client when the configuration can be used.
fn lfm_client(config: &ScrobbleConfig) -> Option<EngineLastFm> {
    config
        .lastfm
        .as_ref()
        .filter(|lfm| lfm.is_active())
        .map(|lfm| EngineLastFm {
            client: LastFmClient::new(lfm),
            session_key: lfm.session_key.clone().unwrap_or_default(),
        })
}

/// What the UI shows after a request failed.
fn status_for(error: &ScrobbleError) -> DestinationState {
    if error.needs_login() {
        DestinationState::NeedsLogin
    } else {
        DestinationState::Offline
    }
}

/// Runs the scrobbler in the background: the app posts plays, the worker reports them.
///
/// Dropping the scrobbler stops the thread. The queues are saved on every change, so no
/// scrobble is lost when it closes; whatever is still pending is sent when a new scrobbler
/// opens the same directory.
pub struct Scrobbler {
    sender: mpsc::Sender<Message>,
    handle: Option<std::thread::JoinHandle<()>>,
    statuses: Arc<Mutex<DestinationStatuses>>,
    dir: PathBuf,
}

impl Scrobbler {
    /// Starts the background thread with this configuration and data directory.
    ///
    /// Call it once, from any thread; the methods below never block on the network.
    pub fn start(config: ScrobbleConfig, dir: PathBuf) -> Self {
        let engine = Engine::new(&config, &dir);
        let statuses = Arc::clone(&engine.statuses);
        let (sender, receiver) = mpsc::channel::<Message>();
        let handle = std::thread::Builder::new()
            .name("scrobbler".to_string())
            .spawn(move || run(engine, receiver))
            .expect("the scrobbler thread starts");
        Self { sender, handle: Some(handle), statuses, dir }
    }

    /// Where the queue file lives.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Announces what is sounding, without touching the current play.
    pub fn now_playing(&self, track: TrackInfo) {
        let _ = self.sender.send(Message::NowPlaying(track));
    }

    /// A new play started: from here the worker counts one play until `track_finished`.
    pub fn track_started(&self, track: TrackInfo) {
        let _ = self.sender.send(Message::TrackStarted(track));
    }

    /// The current play ended after this many heard seconds.
    ///
    /// It registers at most one scrobble per play: repeats start with a new `track_started`.
    pub fn track_finished(&self, played_secs: u64) {
        let _ = self.sender.send(Message::TrackFinished { played_secs });
    }

    /// Registers this play explicitly when the app already did the accounting.
    pub fn scrobble(&self, track: TrackInfo, played_secs: u64) {
        let _ = self.sender.send(Message::ScrobbleExplicit(track, played_secs));
    }

    /// Tries to send the queues now, skipping the backoff after a failure.
    pub fn flush(&self) {
        let _ = self.sender.send(Message::Flush);
    }

    /// The state of both destinations, for the UI to show.
    pub fn statuses(&self) -> DestinationStatuses {
        self.statuses.lock().map(|statuses| *statuses).unwrap_or_default()
    }
}

impl Drop for Scrobbler {
    fn drop(&mut self) {
        let _ = self.sender.send(Message::Shutdown);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// The worker loop: handles messages and retries the queues every [`FLUSH_INTERVAL`].
fn run(mut engine: Engine, receiver: mpsc::Receiver<Message>) {
    loop {
        match receiver.recv_timeout(FLUSH_INTERVAL) {
            Ok(Message::Shutdown) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Ok(message) => engine.handle(message),
            Err(mpsc::RecvTimeoutError::Timeout) => engine.flush(false),
        }
    }
    engine.queue.save();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("atic-scrobble-eng-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn now_unix() -> i64 {
        listenbrainz::now_unix_secs()
    }

    fn track_secs(secs: u64) -> TrackInfo {
        TrackInfo {
            title: "Canción".into(),
            artist: "Artista".into(),
            album: Some("Disco".into()),
            duration_ms: Some(secs * 1_000),
            isrc: None,
            mbid: None,
        }
    }

    /// How a scripted local server answers one connection.
    struct Script {
        status: u16,
        headers: &'static str,
        body: &'static str,
    }

    /// Serves the script on a local port and counts the requests it saw.
    fn serve(
        script: Vec<Script>,
        hits: Arc<Mutex<usize>>,
    ) -> (String, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a free local port");
        let url = format!("http://{}", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            for step in script {
                let (mut stream, _) = listener.accept().expect("a connection");
                *hits.lock().unwrap() += 1;
                let mut buffer = [0u8; 8192];
                let _ = stream.read(&mut buffer);
                let reply = format!(
                    "HTTP/1.1 {status} X\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    step.body.len(),
                    status = step.status,
                    headers = step.headers,
                    body = step.body,
                );
                let _ = stream.write_all(reply.as_bytes());
            }
        });
        (url, handle)
    }

    fn counter() -> Arc<Mutex<usize>> {
        Arc::new(Mutex::new(0))
    }

    fn hits(count: &Arc<Mutex<usize>>) -> usize {
        *count.lock().unwrap()
    }

    fn engine_with_lb(url: &str, dir: &Path) -> Engine {
        let client =
            ListenBrainzClient::with_base_url(url, "token-hunter2".into(), "ua".into())
                .with_no_rate_limit();
        let mut engine = Engine::new(&ScrobbleConfig::default(), dir);
        engine.lb = Some(client);
        engine.statuses = Arc::new(Mutex::new(DestinationStatuses {
            listenbrainz: DestinationState::Offline,
            lastfm: DestinationState::Disabled,
        }));
        engine
    }

    #[test]
    fn short_plays_are_not_queued() {
        let dir = temp_dir("short");
        let seen = counter();
        let (url, server) = serve(
            vec![Script { status: 200, headers: "", body: r#"{"status":"ok"}"# }],
            Arc::clone(&seen),
        );
        let mut engine = engine_with_lb(&url, &dir);
        // `playing_now` takes the only scripted reply; the finished play must send nothing.
        engine.on_track_started(track_secs(200));
        engine.on_track_finished(10, now_unix());
        assert_eq!(hits(&seen), 1);
        assert!(engine.queue.is_empty());
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_finished_play_is_sent_and_not_repeated() {
        let dir = temp_dir("once");
        let seen = counter();
        let (url, server) = serve(
            vec![
                Script { status: 200, headers: "", body: r#"{"status":"ok"}"# },
                Script { status: 200, headers: "", body: r#"{"status":"ok"}"# },
            ],
            Arc::clone(&seen),
        );
        let mut engine = engine_with_lb(&url, &dir);
        engine.on_track_started(track_secs(200));
        engine.on_track_finished(120, now_unix());
        // A second `track_finished` for the same play reports nothing new.
        engine.on_track_finished(200, now_unix());
        assert_eq!(hits(&seen), 2, "playing_now plus one submit");
        assert!(engine.queue.is_empty());
        assert_eq!(
            engine.statuses.lock().unwrap().listenbrainz,
            DestinationState::Connected
        );
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_repeat_is_a_new_play() {
        let dir = temp_dir("repeat");
        let seen = counter();
        let (url, server) = serve(
            vec![
                Script { status: 200, headers: "", body: r#"{"status":"ok"}"# },
                Script { status: 200, headers: "", body: r#"{"status":"ok"}"# },
                Script { status: 200, headers: "", body: r#"{"status":"ok"}"# },
                Script { status: 200, headers: "", body: r#"{"status":"ok"}"# },
            ],
            Arc::clone(&seen),
        );
        let mut engine = engine_with_lb(&url, &dir);
        for _ in 0..2 {
            engine.on_track_started(track_secs(200));
            engine.on_track_finished(120, now_unix());
        }
        assert_eq!(hits(&seen), 4);
        assert!(engine.queue.is_empty());
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failures_stay_queued_and_flush_retries_them() {
        let dir = temp_dir("retry");
        let seen = counter();
        let (url, server) = serve(
            vec![
                Script { status: 200, headers: "", body: r#"{"status":"ok"}"# },
                Script { status: 500, headers: "", body: "boom" },
                Script { status: 200, headers: "", body: r#"{"status":"ok"}"# },
            ],
            Arc::clone(&seen),
        );
        let mut engine = engine_with_lb(&url, &dir);
        engine.on_track_started(track_secs(200));
        engine.on_track_finished(120, now_unix());
        // `playing_now` + a failed submit: the scrobble stays queued and we are offline.
        assert_eq!(hits(&seen), 2);
        assert_eq!(engine.queue.len(Destination::ListenBrainz), 1);
        assert_eq!(
            engine.statuses.lock().unwrap().listenbrainz,
            DestinationState::Offline
        );
        // The backoff would wait; an explicit flush skips it and sends the rest.
        engine.flush(true);
        assert!(engine.queue.is_empty());
        assert_eq!(
            engine.statuses.lock().unwrap().listenbrainz,
            DestinationState::Connected
        );
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejected_credentials_ask_for_a_new_login() {
        let dir = temp_dir("login");
        let seen = counter();
        let (url, server) = serve(
            vec![
                Script { status: 200, headers: "", body: r#"{"status":"ok"}"# },
                Script { status: 401, headers: "", body: r#"{"code":401,"error":"bad token"}"# },
            ],
            Arc::clone(&seen),
        );
        let mut engine = engine_with_lb(&url, &dir);
        engine.on_track_started(track_secs(200));
        engine.on_track_finished(120, now_unix());
        assert_eq!(engine.queue.len(Destination::ListenBrainz), 1);
        assert_eq!(
            engine.statuses.lock().unwrap().listenbrainz,
            DestinationState::NeedsLogin
        );
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pending_scrobbles_are_sent_when_it_opens() {
        let dir = temp_dir("reopen");
        // Fill the queue with a first engine whose server only takes `playing_now`.
        let seen = counter();
        let (url, server) = serve(vec![Script { status: 500, headers: "", body: "down" }], Arc::clone(&seen));
        let mut first = engine_with_lb(&url, &dir);
        // Skip `playing_now` (it would consume the scripted reply): queue directly.
        first.enqueue(track_secs(200), now_unix());
        assert_eq!(first.queue.len(Destination::ListenBrainz), 1);
        drop(first);
        server.join().unwrap();

        // A new engine over the same directory picks the pending scrobble up.
        let seen2 = counter();
        let (url2, server2) = serve(
            vec![Script { status: 200, headers: "", body: r#"{"status":"ok"}"# }],
            Arc::clone(&seen2),
        );
        let mut second = engine_with_lb(&url2, &dir);
        assert_eq!(second.queue.len(Destination::ListenBrainz), 1);
        second.flush(true);
        assert!(second.queue.is_empty());
        assert_eq!(hits(&seen2), 1);
        server2.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn blank_tracks_are_ignored() {
        let dir = temp_dir("blank");
        let mut engine = Engine::new(&ScrobbleConfig::default(), &dir);
        engine.on_track_started(TrackInfo::new("", ""));
        engine.on_track_finished(500, now_unix());
        assert!(engine.queue.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
